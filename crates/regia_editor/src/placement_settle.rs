// SPDX-License-Identifier: MPL-2.0
//! Physics placement for set dressing: settle props where they fall and push overlapping props apart.
//!
//! The edit world never runs physics. [`settle`] copies the scene's solid colliders and the props
//! into a temporary world, steps that one until the props are at rest, writes the resting poses back
//! as one undo step and drops the temporary world. [`separate`] builds the same kind of world to
//! measure overlaps and never steps the props.
//!
//! Both are deterministic: bodies are added in entity index order, the step is the strict
//! single-threaded one at 60 Hz, and nothing reads the clock. The same scene gives the same bits on
//! one platform, whatever order the props are named in.
//!
//! Agent methods: `editor.placement_settle` and `editor.placement_separate`.

use std::collections::HashMap;
use std::time::Duration;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_asset::AssetServer;
use regia_core::math::{Affine3A, Vec3};
use regia_ecs::prelude::*;
use regia_framework::terrain_collider::{DEFAULT_TERRAIN_COLLIDER_CHUNK_CELLS, TerrainColliderChunk};
use regia_physics::convex_decomposition::convex_hull_of_points;
use regia_physics::{
    AuthoredCollision, Collider, ColliderRole, ColliderShape, ContactQueryOptions, Mass, MeshCollider,
    PhysicsExecution, PhysicsLayers, PhysicsMaterialRef, PhysicsMaterials, PhysicsPlugin, PhysicsPose,
    PhysicsSettings, PhysicsWorld, QueryFilter, RigidBody, Velocity, WorldQueries, authored_collision,
    mesh_collider,
};
use regia_scene::layers::LayerParked;
use regia_scene::level::LevelSettings;
use regia_scene::prelude::{FeedOwned, Transform};
use regia_terrain::Terrain;
use serde_json::{Value, json};

use crate::command::{CommandGroup, EditorCommand, SetTransform, UndoStack};
use crate::data_panels::opt_f32;
use crate::hierarchy_ops::{top_level, world_affine};
use crate::outliner::subtree_of;
use crate::selection::Selection;
use crate::viewport_agent::Handler;
use crate::viewport_ops::{parent_affine, to_parent};

/// Rate of the temporary world's fixed step.
const STEP_HZ: f64 = 60.0;
/// Steps in a row every prop must stay below the rest speed: one slow step is also what the top of
/// a bounce or the balance point of a topple looks like.
const REST_STEPS: u32 = 15;
/// Most steps one settle may ask for (100 simulated seconds).
pub const MAX_SETTLE_STEPS: u32 = 6_000;
/// Fastest rest speed one settle may ask for.
const MAX_REST_SPEED: f32 = 10.0;
/// Fewest solver iterations of the temporary world. Stacks rest closer than a game's step leaves
/// them, and nothing here has a frame budget.
const MIN_SOLVER_ITERATIONS: usize = 8;
/// Damping of a settling prop (1/s). It ends the slow rolling and rocking that a round prop would
/// otherwise keep up long after it stopped looking like it moves.
const LINEAR_DAMPING: f32 = 0.05;
const ANGULAR_DAMPING: f32 = 1.0;
/// Frames in a row that may run no step before the loop gives up: a clock that never reaches the
/// next step must not hang the editor.
const MAX_IDLE_FRAMES: u32 = 8;
/// Terrain within this distance of the props (X and Z) becomes a collider, meters.
const TERRAIN_REACH: f32 = 64.0;

/// Passes over all pairs before [`separate`] gives up.
const MAX_SEPARATE_PASSES: u32 = 256;
/// Overlap that counts as none, meters.
const SEPARATE_TOLERANCE: f32 = 1.0e-5;
/// Gap left between two separated props, meters, so rounding cannot leave them touching.
const SEPARATE_SKIN: f32 = 1.0e-4;
/// Passes, tolerance and largest correction of the clean-up after a settle: the solver lets resting
/// contacts sink a little, and a set-dressing pose should not keep that.
const REST_PASSES: u32 = 64;
const REST_TOLERANCE: f32 = 1.0e-4;
const REST_MAX_CORRECTION: f32 = 0.02;

/// When a settle ends.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettleOptions {
    /// Physics steps before the settle gives up, `1..=`[`MAX_SETTLE_STEPS`].
    pub max_steps: u32,
    /// Linear (m/s) and angular (rad/s) speed below which a prop counts as at rest.
    pub rest_speed: f32,
}

impl Default for SettleOptions {
    fn default() -> Self {
        Self {
            max_steps: 1_200,
            rest_speed: 0.02,
        }
    }
}

/// One prop a placement moved, with its local transforms.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MovedProp {
    /// The prop.
    pub entity: Entity,
    /// Its `Transform` before.
    pub before: Transform,
    /// Its `Transform` after.
    pub after: Transform,
}

/// What a settle did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SettleReport {
    /// The props whose transform changed, in entity index order.
    pub moved: Vec<MovedProp>,
    /// Physics steps the temporary world ran.
    pub steps: u32,
    /// Whether every prop came to rest.
    pub settled: bool,
}

/// What a separation did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SeparateReport {
    /// The props whose transform changed, in entity index order.
    pub moved: Vec<MovedProp>,
    /// Passes over all pairs.
    pub iterations: u32,
    /// Whether no two props overlap any more.
    pub separated: bool,
}

/// Why a placement moved nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum PlacementError {
    /// No entity to place.
    NoEntities,
    /// These props have no solid collider that can move.
    NoCollider(Vec<Entity>),
    /// This prop's parent has no invertible transform, or the pose is not finite.
    BadPose(Entity),
    /// The step cap was reached first. The report holds where the props were by then.
    NotSettled(SettleReport),
}

/// One solid convex or static shape at its world pose.
#[derive(Clone)]
struct Part {
    collider: Collider,
    material: Option<PhysicsMaterialRef>,
    /// World translation and rotation; colliders ignore scale.
    pose: Transform,
}

struct Prop {
    entity: Entity,
    pose: Transform,
    scale: Vec3,
    parts: Vec<Part>,
    body: RigidBody,
    mass: Option<Mass>,
}

/// The solid colliders of the scene, split into the props and everything else.
struct Scenery {
    props: Vec<Prop>,
    statics: Vec<Part>,
}

/// Where an entity's collider comes from.
enum Source {
    Shape(Collider),
    Authored(String),
    Mesh(String),
}

/// `outer` applied after `inner`, both without scale.
fn compose(outer: &Transform, inner: &Transform) -> Transform {
    Transform {
        translation: outer.translation + outer.rotation * inner.translation,
        rotation: (outer.rotation * inner.rotation).normalize(),
        scale: Vec3::ONE,
    }
}

/// `pose` seen from `frame`, both without scale.
fn relative(frame: &Transform, pose: &Transform) -> Transform {
    let inverse = frame.rotation.inverse();
    Transform {
        translation: inverse * (pose.translation - frame.translation),
        rotation: (inverse * pose.rotation).normalize(),
        scale: Vec3::ONE,
    }
}

fn rigid_pose(affine: Affine3A) -> Transform {
    let (_, rotation, translation) = affine.to_scale_rotation_translation();
    Transform {
        translation,
        rotation,
        scale: Vec3::ONE,
    }
}

/// Entity order that does not depend on how the caller found the entities. `Entity`'s own order is
/// not index order.
fn order_key(entity: Entity) -> (u32, u64) {
    (entity.index().index(), entity.to_bits())
}

/// Splits `collider` into single shapes at world poses. A `movable` triangle mesh becomes its convex
/// hull, and shapes that cannot move (height fields, flat meshes) are left out.
fn push_parts(
    out: &mut Vec<Part>,
    collider: &Collider,
    material: Option<&PhysicsMaterialRef>,
    pose: &Transform,
    movable: bool,
) {
    let shape = match &collider.shape {
        ColliderShape::Compound { shapes } => {
            for (offset, shape) in shapes {
                let child = Collider {
                    shape: shape.clone(),
                    ..collider.clone()
                };
                push_parts(out, &child, material, &compose(pose, offset), movable);
            }
            return;
        }
        ColliderShape::TriMesh { vertices, .. } if movable => match convex_hull_of_points(vertices, 0) {
            Some(hull) => hull.to_collider_shape(),
            None => return,
        },
        ColliderShape::HeightField { .. } if movable => return,
        shape => shape.clone(),
    };
    out.push(Part {
        collider: Collider {
            shape,
            offset: Transform::IDENTITY,
            query_shape: None,
            ..collider.clone()
        },
        material: material.cloned(),
        pose: *pose,
    });
}

/// The collider `source` stands for; `None` when its asset cannot be read or holds no collision.
fn resolve_source(
    source: Source,
    server: Option<&mut AssetServer>,
    movable: bool,
    entity: Entity,
) -> Option<Collider> {
    let loaded = match (source, server) {
        (Source::Shape(collider), _) => return Some(collider),
        (Source::Authored(mesh), Some(server)) => authored_collision::load_authored_collision(server, &mesh)
            .map(|set| set.and_then(|set| authored_collision::collider_from_set(&set, movable)))
            .map(|found| found.map(|(collider, _)| collider)),
        (Source::Mesh(mesh), Some(server)) => mesh_collider::load_mesh_collider(server, &mesh)
            .map(|triangles| Some(mesh_collider::collider_from_triangles(&triangles, movable).0)),
        (_, None) => Err(("no_asset_server", "the scene has no asset server".to_owned())),
    };
    loaded.unwrap_or_else(|(code, message)| {
        tracing::warn!(
            target: "regia_editor",
            entity = entity.to_bits(),
            code,
            "placement: collider left out: {message}"
        );
        None
    })
}

/// The props named by `entities` and, with `with_statics`, every other solid collider of the scene.
fn gather(world: &mut World, entities: &[Entity], with_statics: bool) -> Result<Scenery, PlacementError> {
    let mut roots: Vec<Entity> = top_level(world, entities)
        .into_iter()
        .filter(|e| world.get_entity(*e).is_ok() && world.get::<FeedOwned>(*e).is_none())
        .collect();
    if roots.is_empty() {
        return Err(PlacementError::NoEntities);
    }
    roots.sort_by_key(|e| order_key(*e));

    let mut owner: HashMap<Entity, usize> = HashMap::new();
    let mut props = Vec::with_capacity(roots.len());
    for (index, &entity) in roots.iter().enumerate() {
        for member in subtree_of(world, entity) {
            owner.insert(member, index);
        }
        let affine = world_affine(world, entity);
        let (scale, ..) = affine.to_scale_rotation_translation();
        let pose = rigid_pose(affine);
        if !(pose.translation.is_finite() && pose.rotation.is_finite()) {
            return Err(PlacementError::BadPose(entity));
        }
        let authored = world.get::<RigidBody>(entity);
        props.push(Prop {
            entity,
            pose,
            scale,
            parts: Vec::new(),
            body: RigidBody {
                locked_axes: authored.map(|b| b.locked_axes).unwrap_or_default(),
                linear_damping: LINEAR_DAMPING,
                angular_damping: ANGULAR_DAMPING,
                can_sleep: false,
                ..RigidBody::dynamic()
            },
            mass: world.get::<Mass>(entity).cloned(),
        });
    }

    type HasCollider = Or<(With<Collider>, With<MeshCollider>, With<AuthoredCollision>)>;
    let mut holders: Vec<Entity> = world
        .query_filtered::<Entity, (HasCollider, Without<LayerParked>)>()
        .iter(world)
        .filter(|e| with_statics || owner.contains_key(e))
        .collect();
    holders.sort_by_key(|e| order_key(*e));

    let mut statics = Vec::new();
    for entity in holders {
        let source = if let Some(collider) = world.get::<Collider>(entity) {
            Source::Shape(collider.clone())
        } else if let Some(authored) = world.get::<AuthoredCollision>(entity) {
            Source::Authored(authored.mesh.clone())
        } else if let Some(mesh) = world.get::<MeshCollider>(entity) {
            Source::Mesh(mesh.mesh.clone())
        } else {
            continue;
        };
        let prop = owner.get(&entity).copied();
        let affine = world_affine(world, entity);
        let material = world.get::<PhysicsMaterialRef>(entity).cloned();
        let mut server = world.get_resource_mut::<AssetServer>();
        let Some(collider) = resolve_source(source, server.as_deref_mut(), prop.is_some(), entity) else {
            continue;
        };
        if collider.effective_role() != Some(ColliderRole::Solid) {
            continue;
        }
        let pose = rigid_pose(affine * collider.offset.compute_affine());
        if !(pose.translation.is_finite() && pose.rotation.is_finite()) {
            continue;
        }
        let out = match prop {
            Some(index) => &mut props[index].parts,
            None => &mut statics,
        };
        push_parts(out, &collider, material.as_ref(), &pose, prop.is_some());
    }

    let bare: Vec<Entity> = props
        .iter()
        .filter(|p| p.parts.is_empty())
        .map(|p| p.entity)
        .collect();
    if !bare.is_empty() {
        return Err(PlacementError::NoCollider(bare));
    }
    if with_statics {
        push_terrain(world, &props, &mut statics);
    }
    Ok(Scenery { props, statics })
}

/// Height field colliders of the terrain near the props. A world whose terrain already has collider
/// chunks brought them in with the other colliders.
fn push_terrain(world: &mut World, props: &[Prop], statics: &mut Vec<Part>) {
    if world
        .query::<&TerrainColliderChunk>()
        .iter(world)
        .next()
        .is_some()
    {
        return;
    }
    let mut terrains: Vec<Entity> = world
        .query_filtered::<Entity, With<Terrain>>()
        .iter(world)
        .collect();
    terrains.sort_by_key(|e| order_key(*e));
    let origin = world
        .get_resource::<regia_scene::streaming::OriginOffset>()
        .map_or(Vec3::ZERO, |o| Vec3::from_array(o.0.map(|axis| axis as f32)));
    let (mut lo, mut hi) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
    for prop in props {
        lo = lo.min(prop.pose.translation);
        hi = hi.max(prop.pose.translation);
    }
    for entity in terrains {
        let holes = crate::terrain_tool::current_holes(world, entity);
        let Some(terrain) = world.get::<Terrain>(entity) else {
            continue;
        };
        let field = terrain.map.collision_heightfield(Some(&holes));
        let [columns, rows] = field.chunk_grid(DEFAULT_TERRAIN_COLLIDER_CHUNK_CELLS);
        for z in 0..rows {
            for x in 0..columns {
                let Some(chunk) = field.chunk(DEFAULT_TERRAIN_COLLIDER_CHUNK_CELLS, [x, z]) else {
                    continue;
                };
                let center = Vec3::from_array(chunk.center) - origin;
                let scale = Vec3::from_array(chunk.scale);
                let reach = scale * 0.5 + Vec3::splat(TERRAIN_REACH);
                if center.x + reach.x < lo.x
                    || center.x - reach.x > hi.x
                    || center.z + reach.z < lo.z
                    || center.z - reach.z > hi.z
                {
                    continue;
                }
                statics.push(Part {
                    collider: Collider {
                        shape: ColliderShape::HeightField {
                            nx: chunk.nx,
                            nz: chunk.nz,
                            heights: chunk.heights,
                            scale,
                        },
                        ..Collider::default()
                    },
                    material: None,
                    pose: Transform::from_translation(center),
                });
            }
        }
    }
}

/// An empty physics world with the edit world's gravity, layers and materials.
fn temporary_app(world: &World) -> App {
    let settings = world
        .get_resource::<PhysicsSettings>()
        .cloned()
        .unwrap_or_default();
    let gravity = world
        .get_resource::<LevelSettings>()
        .map_or(settings.gravity, |level| level.gravity);
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / STEP_HZ,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = STEP_HZ;
    app.insert_resource(fixed);
    app.insert_resource(PhysicsSettings {
        gravity,
        solver_iterations: settings.solver_iterations.max(MIN_SOLVER_ITERATIONS),
        step_policy: None,
        execution: PhysicsExecution::default(),
        ..settings
    });
    if let Some(layers) = world.get_resource::<PhysicsLayers>() {
        app.insert_resource(layers.clone());
    }
    if let Some(materials) = world.get_resource::<PhysicsMaterials>() {
        app.insert_resource(materials.clone());
    }
    app.add_plugins(PhysicsPlugin);
    app
}

fn spawn_static(app: &mut App, part: &Part) -> Entity {
    let mut entity = app
        .world_mut()
        .spawn((part.pose, RigidBody::static_body(), part.collider.clone()));
    if let Some(material) = &part.material {
        entity.insert(material.clone());
    }
    entity.id()
}

/// One dynamic body with a child collider per part.
fn spawn_prop(app: &mut App, prop: &Prop) -> Entity {
    let mut body = app
        .world_mut()
        .spawn((prop.pose, prop.body.clone(), Velocity::default()));
    if let Some(mass) = &prop.mass {
        body.insert(mass.clone());
    }
    let body = body.id();
    let explicit = matches!(prop.mass, Some(Mass::Explicit { .. }));
    for part in &prop.parts {
        let mut collider = part.collider.clone();
        collider.offset = relative(&prop.pose, &part.pose);
        // A massless collider is fine on a static body, but a body of nothing else cannot fall.
        if !explicit && (collider.density.is_nan() || collider.density <= 0.0) {
            collider.density = Collider::default().density;
        }
        let mut child = app
            .world_mut()
            .spawn((Transform::IDENTITY, collider, ChildOf(body)));
        if let Some(material) = &part.material {
            child.insert(material.clone());
        }
    }
    body
}

/// Steps `bodies` until all are at rest or `options.max_steps` ran: the steps and whether they rest.
fn run_to_rest(app: &mut App, bodies: &[Entity], options: SettleOptions) -> (u32, bool) {
    let (mut steps, mut calm, mut idle) = (0_u32, 0_u32, 0_u32);
    while steps < options.max_steps && idle < MAX_IDLE_FRAMES {
        let before = app.world().resource::<PhysicsWorld>().step_count();
        app.update();
        let ran = app.world().resource::<PhysicsWorld>().step_count() - before;
        if ran == 0 {
            idle += 1;
            continue;
        }
        idle = 0;
        steps = steps.saturating_add(u32::try_from(ran).unwrap_or(u32::MAX));
        let resting = bodies.iter().all(|body| {
            app.world().get::<Velocity>(*body).is_some_and(|v| {
                v.linear.length() < options.rest_speed && v.angular.length() < options.rest_speed
            })
        });
        calm = if resting { calm + 1 } else { 0 };
        if calm >= REST_STEPS {
            return (steps, true);
        }
    }
    (steps, false)
}

/// Radius around a part's pose that holds its shape.
fn bounding_radius(shape: &ColliderShape) -> f32 {
    match shape {
        ColliderShape::Box { half_extents } => half_extents.length(),
        ColliderShape::Sphere { radius } => *radius,
        ColliderShape::Capsule {
            half_height, radius, ..
        } => half_height + radius,
        ColliderShape::Cylinder {
            half_height, radius, ..
        }
        | ColliderShape::Cone {
            half_height, radius, ..
        } => half_height.hypot(*radius),
        ColliderShape::ConvexHull { points } => points.iter().map(|p| p.length()).fold(0.0, f32::max),
        _ => f32::INFINITY,
    }
}

/// How far [`push_apart`] goes.
struct PushLimits {
    passes: u32,
    tolerance: f32,
    skin: f32,
}

/// Translations that take the overlaps between `props`, and between them and `statics`, away.
///
/// Every pass visits the pairs in order and moves each overlapping one apart along its deepest
/// contact normal right away: half each for two props, all of it for a prop against a static. The
/// colliders stay where they were built, so a pair is measured with its relative offset.
fn push_apart(
    world: &World,
    props: &[Vec<Part>],
    statics: &[Part],
    limits: &PushLimits,
) -> (Vec<Vec3>, u32, bool) {
    let mut app = temporary_app(world);
    let mut group_of: HashMap<Entity, usize> = HashMap::new();
    for (index, parts) in props.iter().enumerate() {
        for part in parts {
            group_of.insert(spawn_static(&mut app, part), index);
        }
    }
    // All statics share one group behind the props.
    let fixed = props.len();
    for part in statics {
        group_of.insert(spawn_static(&mut app, part), fixed);
    }
    // The first frame may run no step; colliders join the world in a step.
    for _ in 0..MAX_IDLE_FRAMES {
        app.update();
        if app.world().resource::<PhysicsWorld>().step_count() > 0 {
            break;
        }
    }
    let queries = WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        // Overlap is about space, not about which layers collide in the game.
        layers: None,
    };
    let radii: Vec<Vec<f32>> = props
        .iter()
        .map(|parts| parts.iter().map(|p| bounding_radius(&p.collider.shape)).collect())
        .collect();
    let near = |a: usize, b: usize, shift: Vec3| {
        props[a].iter().zip(&radii[a]).any(|(pa, ra)| {
            props[b].iter().zip(&radii[b]).any(|(pb, rb)| {
                (pa.pose.translation + shift).distance_squared(pb.pose.translation) <= (ra + rb) * (ra + rb)
            })
        })
    };
    // The deepest overlap of prop `a`, moved by `shift`, with group `b`: its normal and depth.
    let deepest = |a: usize, b: usize, shift: Vec3| {
        let in_group = |entity: Entity| group_of.get(&entity) == Some(&b);
        let mut worst: Option<(Vec3, f32)> = None;
        for part in &props[a] {
            let pose = Transform {
                translation: part.pose.translation + shift,
                ..part.pose
            };
            let filter = QueryFilter::new().predicate(&in_group);
            let found =
                queries.overlap_contacts(&part.collider.shape, pose, ContactQueryOptions::default(), filter);
            let manifolds = match found {
                Ok(manifolds) => manifolds,
                Err(error) => {
                    tracing::warn!(target: "regia_editor", ?error, "placement: overlap query failed");
                    continue;
                }
            };
            for manifold in &manifolds {
                let depth = -manifold.min_separation();
                if depth.is_finite() && worst.is_none_or(|(_, d)| depth > d) {
                    worst = Some((manifold.normal, depth));
                }
            }
        }
        worst.filter(|(_, depth)| *depth > limits.tolerance)
    };

    let mut offsets = vec![Vec3::ZERO; props.len()];
    for pass in 0..limits.passes {
        let mut clear = true;
        for a in 0..props.len() {
            for b in a + 1..=fixed {
                let other = offsets.get(b).copied().unwrap_or(Vec3::ZERO);
                let shift = offsets[a] - other;
                if b == fixed && statics.is_empty() || b < fixed && !near(a, b, shift) {
                    continue;
                }
                let Some((normal, depth)) = deepest(a, b, shift) else {
                    continue;
                };
                clear = false;
                // Shapes with one center have no direction of least overlap: any will do.
                let normal = normal.try_normalize().unwrap_or(Vec3::X);
                let push = normal * (depth + limits.skin);
                if b == fixed {
                    offsets[a] -= push;
                } else {
                    offsets[a] -= push * 0.5;
                    offsets[b] += push * 0.5;
                }
            }
        }
        if clear {
            return (offsets, pass, true);
        }
    }
    (offsets, limits.passes, false)
}

/// Writes `moved` as one undo step named `name`; nothing when it is empty.
fn commit(world: &mut World, name: &str, moved: &[MovedProp]) {
    if moved.is_empty() {
        return;
    }
    let mut group = CommandGroup::new(name);
    for prop in moved {
        let mut command = SetTransform::capture(world, prop.entity, prop.after);
        command.apply(world);
        group.push(Box::new(command));
    }
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(group));
    crate::surface_tools::refresh_world_state(world);
}

fn local_transform(world: &World, entity: Entity) -> Transform {
    world
        .get::<Transform>(entity)
        .copied()
        .unwrap_or(Transform::IDENTITY)
}

/// Lets `entities` fall and settle on the scene's solid colliders, the terrain and each other, as one
/// undo step. Nothing else moves: other dynamic bodies count as fixed obstacles.
///
/// Runs to the end before it returns. The cost grows with the scene's colliders, the props and the
/// steps.
///
/// # Errors
///
/// [`PlacementError`]; the scene is unchanged then, also for [`PlacementError::NotSettled`].
pub fn settle(
    world: &mut World,
    entities: &[Entity],
    options: SettleOptions,
) -> Result<SettleReport, PlacementError> {
    let _span = tracing::info_span!(target: "regia_editor", "placement_settle").entered();
    let Scenery { props, statics } = gather(world, entities, true)?;
    let mut app = temporary_app(world);
    for part in &statics {
        spawn_static(&mut app, part);
    }
    let bodies: Vec<Entity> = props.iter().map(|prop| spawn_prop(&mut app, prop)).collect();
    let (steps, settled) = run_to_rest(&mut app, &bodies, options);
    let mut poses: Vec<Transform> = props
        .iter()
        .zip(&bodies)
        .map(|(prop, body)| {
            app.world()
                .get::<PhysicsPose>(*body)
                .map_or(prop.pose, |pose| Transform {
                    translation: pose.translation,
                    rotation: pose.rotation,
                    scale: Vec3::ONE,
                })
        })
        .collect();
    drop(app);

    if settled {
        let resting: Vec<Vec<Part>> = props
            .iter()
            .zip(&poses)
            .map(|(prop, pose)| {
                prop.parts
                    .iter()
                    .map(|part| Part {
                        pose: compose(pose, &relative(&prop.pose, &part.pose)),
                        ..part.clone()
                    })
                    .collect()
            })
            .collect();
        let limits = PushLimits {
            passes: REST_PASSES,
            tolerance: REST_TOLERANCE,
            skin: 0.0,
        };
        let (offsets, ..) = push_apart(world, &resting, &statics, &limits);
        // A larger correction means the props rest inside something: moving them would guess.
        if offsets.iter().all(|o| o.length() <= REST_MAX_CORRECTION) {
            for (pose, offset) in poses.iter_mut().zip(&offsets) {
                pose.translation += *offset;
            }
        }
    }

    let mut moved = Vec::with_capacity(props.len());
    for (prop, pose) in props.iter().zip(&poses) {
        if pose.translation == prop.pose.translation && pose.rotation == prop.pose.rotation {
            continue;
        }
        let before = local_transform(world, prop.entity);
        let target = Transform {
            scale: prop.scale,
            ..*pose
        };
        let after = to_parent(parent_affine(world, prop.entity), &target)
            .ok_or(PlacementError::BadPose(prop.entity))?;
        moved.push(MovedProp {
            entity: prop.entity,
            before,
            after: Transform {
                scale: before.scale,
                ..after
            },
        });
    }
    let report = SettleReport {
        moved,
        steps,
        settled,
    };
    if !settled {
        return Err(PlacementError::NotSettled(report));
    }
    commit(world, "Settle props", &report.moved);
    Ok(report)
}

/// Moves overlapping `entities` apart by the shortest way out, without turning them, as one undo
/// step. Only overlaps between the named props count.
///
/// When the pass limit is reached first, the props keep what was gained and
/// [`SeparateReport::separated`] is `false`.
///
/// # Errors
///
/// [`PlacementError`]; the scene is unchanged then.
pub fn separate(world: &mut World, entities: &[Entity]) -> Result<SeparateReport, PlacementError> {
    let _span = tracing::info_span!(target: "regia_editor", "placement_separate").entered();
    let Scenery { props, .. } = gather(world, entities, false)?;
    let parts: Vec<Vec<Part>> = props.iter().map(|p| p.parts.clone()).collect();
    let limits = PushLimits {
        passes: MAX_SEPARATE_PASSES,
        tolerance: SEPARATE_TOLERANCE,
        skin: SEPARATE_SKIN,
    };
    let (offsets, iterations, separated) = push_apart(world, &parts, &[], &limits);
    let mut moved = Vec::new();
    for (prop, offset) in props.iter().zip(offsets) {
        if offset == Vec3::ZERO {
            continue;
        }
        let parent = parent_affine(world, prop.entity);
        if parent.matrix3.determinant().abs() <= 1.0e-12 {
            return Err(PlacementError::BadPose(prop.entity));
        }
        let before = local_transform(world, prop.entity);
        let after = Transform {
            translation: before.translation + parent.inverse().transform_vector3(offset),
            ..before
        };
        if !after.translation.is_finite() {
            return Err(PlacementError::BadPose(prop.entity));
        }
        moved.push(MovedProp {
            entity: prop.entity,
            before,
            after,
        });
    }
    commit(world, "Separate props", &moved);
    Ok(SeparateReport {
        moved,
        iterations,
        separated,
    })
}

fn selected(world: &World) -> Vec<Entity> {
    world
        .get_resource::<Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default()
}

fn failure_line(error: &PlacementError) -> String {
    match error {
        PlacementError::NoEntities => "Nothing selected to place".to_owned(),
        PlacementError::NoCollider(bare) => {
            format!("{} selected without a solid collider: nothing moved", bare.len())
        }
        PlacementError::BadPose(_) => "A selected entity's parent transform cannot be inverted".to_owned(),
        PlacementError::NotSettled(report) => {
            format!("Not at rest after {} steps: nothing moved", report.steps)
        }
    }
}

/// The palette's and the Tools menu's Settle: the selection with the default options. Returns a
/// status line.
pub fn settle_selection(world: &mut World) -> String {
    match settle(world, &selected(world), SettleOptions::default()) {
        Ok(report) => format!("Settled {} in {} steps", report.moved.len(), report.steps),
        Err(error) => failure_line(&error),
    }
}

/// The palette's and the Tools menu's Separate: the selection. Returns a status line.
pub fn separate_selection(world: &mut World) -> String {
    match separate(world, &selected(world)) {
        Ok(report) if report.moved.is_empty() => "No overlap in the selection".to_owned(),
        Ok(report) if report.separated => format!("Separated {}", report.moved.len()),
        Ok(report) => format!("Moved {} apart; some still overlap", report.moved.len()),
        Err(error) => failure_line(&error),
    }
}

fn transform_json(t: &Transform) -> Value {
    json!({
        "translation": t.translation.to_array(),
        "rotation": t.rotation.to_array(),
        "scale": t.scale.to_array(),
    })
}

fn moved_json(moved: &[MovedProp]) -> Value {
    moved
        .iter()
        .map(|m| {
            json!({
                "entity": m.entity.to_bits(),
                "before": transform_json(&m.before),
                "after": transform_json(&m.after),
            })
        })
        .collect()
}

/// `error` with `extra`'s keys added to its `data`.
fn with_data(mut error: RpcError, extra: Value) -> RpcError {
    if let (Some(Value::Object(data)), Value::Object(extra)) = (error.data.as_mut(), extra) {
        data.extend(extra);
    }
    error
}

fn rpc_error(error: PlacementError) -> RpcError {
    match error {
        PlacementError::NoEntities => RpcError::new(
            INVALID_PARAMS,
            "placement_no_entities",
            "nothing to place: name `entities` or select some",
            "editor.select",
        ),
        PlacementError::NoCollider(bare) => with_data(
            RpcError::new(
                INVALID_PARAMS,
                "placement_no_collider",
                format!(
                    "{} of the entities have no solid collider that can move",
                    bare.len()
                ),
                "add a Collider to each entity in `data.entities`, or leave them out",
            ),
            json!({ "entities": bare.iter().map(|e| e.to_bits()).collect::<Vec<_>>() }),
        ),
        PlacementError::BadPose(entity) => RpcError::invalid_params(format!(
            "entity {} has a parent transform that cannot be inverted, or a pose that is not finite",
            entity.to_bits()
        )),
        PlacementError::NotSettled(report) => with_data(
            RpcError::new(
                INVALID_PARAMS,
                "placement_not_settled",
                format!("not at rest after {} steps; the scene is unchanged", report.steps),
                "raise `max_steps` or `rest_speed`, or put a collider below the props",
            ),
            json!({
                "moved": moved_json(&report.moved),
                "steps": report.steps,
                "settled": false,
            }),
        ),
    }
}

/// The `entities` parameter, else the selection.
fn entities_param(world: &World, params: &Value) -> Result<Vec<Entity>, RpcError> {
    let list = match params.get("entities") {
        None | Some(Value::Null) => return Ok(selected(world)),
        Some(Value::Array(list)) => list,
        Some(_) => return Err(RpcError::wrong_type("entities", "an array of entity ids")),
    };
    list.iter()
        .map(|bits| {
            bits.as_u64()
                .and_then(|bits| crate::command::resolve_entity(world, bits))
                .ok_or_else(|| {
                    RpcError::not_found(format!("{bits} is not a live entity"), "use scene.query_entities")
                })
        })
        .collect()
}

/// `editor.placement_settle`.
fn settle_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entities = entities_param(world, params)?;
    let mut options = SettleOptions::default();
    if let Some(steps) = params.get("max_steps").filter(|v| !v.is_null()) {
        options.max_steps = steps
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (1..=MAX_SETTLE_STEPS).contains(n))
            .ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "`max_steps` must be a whole number from 1 to {MAX_SETTLE_STEPS}"
                ))
            })?;
    }
    if let Some(speed) = opt_f32(params, "rest_speed")? {
        if speed <= 0.0 || speed > MAX_REST_SPEED {
            return Err(RpcError::invalid_params(format!(
                "`rest_speed` must be above 0 and at most {MAX_REST_SPEED}"
            )));
        }
        options.rest_speed = speed;
    }
    let report = settle(world, &entities, options).map_err(rpc_error)?;
    Ok(json!({
        "moved": moved_json(&report.moved),
        "steps": report.steps,
        "settled": report.settled,
    }))
}

/// `editor.placement_separate`.
fn separate_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entities = entities_param(world, params)?;
    let report = separate(world, &entities).map_err(rpc_error)?;
    Ok(json!({
        "moved": moved_json(&report.moved),
        "iterations": report.iterations,
        "separated": report.separated,
    }))
}

/// The physics placement agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    const ENTITIES: ParamSchema = ParamSchema {
        name: "entities",
        kind: "u64[]",
        required: false,
        description: "entity ids; the selection when left out. A child of another named entity moves with it",
    };
    vec![
        (
            MethodSchema {
                name: "editor.placement_settle",
                tool: "editor_placement_settle",
                description: "Drop props and let them settle on the scene's solid colliders, the terrain and each other (one undo step). A temporary physics world does the work: the edit world never steps physics and nothing else moves. Same scene, same result.",
                params: &[
                    ENTITIES,
                    ParamSchema {
                        name: "max_steps",
                        kind: "u32",
                        required: false,
                        description: "physics steps (60 per second) before giving up, 1 to 6000; default 1200",
                    },
                    ParamSchema {
                        name: "rest_speed",
                        kind: "f32",
                        required: false,
                        description: "speed below which a prop is at rest, m/s and rad/s, above 0 and at most 10; default 0.02",
                    },
                ],
                result: "{ moved: [{ entity, before, after }], steps, settled }; before and after are local { translation, rotation, scale }",
                mutating: true,
                permission: Permission::EditScene,
            },
            settle_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.placement_separate",
                tool: "editor_placement_separate",
                description: "Push overlapping props apart by the shortest way out, without turning them (one undo step). Only overlaps between the named props count.",
                params: &[ENTITIES],
                result: "{ moved: [{ entity, before, after }], iterations, separated }; separated is false when some still overlap at the pass limit",
                mutating: true,
                permission: Permission::EditScene,
            },
            separate_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use regia_core::math::{Quat, Vec3};
    use regia_ecs::prelude::*;
    use regia_physics::{Collider, ColliderShape, PhysicsWorld, RigidBody};
    use regia_scene::prelude::{GlobalTransform, Transform};
    use serde_json::{Value, json};

    fn agent_world() -> World {
        let mut world = World::new();
        world.init_resource::<regia_app::Time>();
        crate::agent_ext::install(&mut world);
        world
            .resource::<regia_ecs::reflect::AppTypeRegistry>()
            .write()
            .register::<Transform>();
        world
    }

    fn reply(
        world: &mut World,
        method: &str,
        params: Value,
    ) -> Result<Value, regia_agent::protocol::RpcError> {
        let regia_agent::LocalReply::Done(result) = regia_agent::call_local(world, method, params, None)
        else {
            panic!("{method} must reply in the request")
        };
        result
    }

    /// The reply, or the error's stable code.
    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
        reply(world, method, params).map_err(|error| {
            error
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                .map_or_else(|| error.message.clone(), str::to_owned)
        })
    }

    fn spawn(world: &mut World, shape: ColliderShape, transform: Transform) -> Entity {
        world
            .spawn((
                transform,
                GlobalTransform(transform.compute_affine()),
                Collider {
                    shape,
                    ..Collider::default()
                },
            ))
            .id()
    }

    fn turned(x: f32, y: f32, z: f32, rotation: Quat) -> Transform {
        Transform {
            translation: Vec3::new(x, y, z),
            rotation,
            ..Transform::IDENTITY
        }
    }

    fn at(x: f32, y: f32, z: f32) -> Transform {
        Transform::from_translation(Vec3::new(x, y, z))
    }

    fn cuboid(half: Vec3) -> ColliderShape {
        ColliderShape::Box { half_extents: half }
    }

    fn floor(world: &mut World) -> Entity {
        spawn(world, cuboid(Vec3::new(20.0, 0.5, 20.0)), at(0.0, -0.5, 0.0))
    }

    fn pose(world: &World, entity: Entity) -> Transform {
        *world.get::<Transform>(entity).expect("transform")
    }

    fn bits(t: Transform) -> [u32; 10] {
        let (p, q, s) = (t.translation, t.rotation, t.scale);
        [p.x, p.y, p.z, q.x, q.y, q.z, q.w, s.x, s.y, s.z].map(f32::to_bits)
    }

    fn corners(t: &Transform, half: Vec3) -> Vec<Vec3> {
        (0..8)
            .map(|i| {
                let sign = |bit: i32| if i & bit == 0 { -1.0 } else { 1.0 };
                t.translation + t.rotation * (half * Vec3::new(sign(1), sign(2), sign(4)))
            })
            .collect()
    }

    #[test]
    fn settle_box_on_slope_comes_to_rest() {
        let mut world = agent_world();
        let slope = Quat::from_rotation_z(20.0_f32.to_radians());
        let ramp_half = Vec3::new(10.0, 0.5, 10.0);
        spawn(&mut world, cuboid(ramp_half), Transform::from_rotation(slope));
        let half = Vec3::new(0.5, 0.25, 0.5);
        let prop = spawn(&mut world, cuboid(half), at(0.0, 2.0, 0.0));
        let result = call(
            &mut world,
            "editor.placement_settle",
            json!({ "entities": [prop.to_bits()] }),
        )
        .expect("settles");
        assert_eq!(result["settled"], json!(true));
        assert!(result["steps"].as_u64().is_some_and(|n| n > 0));
        assert_eq!(result["moved"].as_array().map(Vec::len), Some(1));
        let normal = slope * Vec3::Y;
        let gaps: Vec<f32> = corners(&pose(&world, prop), half)
            .into_iter()
            .map(|p| p.dot(normal) - ramp_half.y)
            .collect();
        let lowest = gaps.iter().copied().fold(f32::MAX, f32::min);
        let touching = gaps.iter().filter(|gap| **gap < 0.005).count();
        assert!(lowest > -0.001, "penetrates by {} m", -lowest);
        assert_eq!(touching, 4, "rests on a face: {gaps:?}");
    }

    fn three_crates(world: &mut World) -> [Entity; 3] {
        floor(world);
        [0.0_f32, 1.0, 2.0].map(|i| {
            spawn(
                world,
                cuboid(Vec3::splat(0.4)),
                turned(
                    0.05 * i,
                    0.6 + 0.95 * i,
                    -0.03 * i,
                    Quat::from_rotation_y(0.2 * i),
                ),
            )
        })
    }

    #[test]
    fn settle_stack_is_deterministic() {
        let run = || {
            let mut world = agent_world();
            let crates = three_crates(&mut world);
            call(
                &mut world,
                "editor.placement_settle",
                json!({ "entities": crates.map(Entity::to_bits) }),
            )
            .expect("settles");
            crates.map(|e| bits(pose(&world, e)))
        };
        let first = run();
        assert_eq!(first, run());

        // The same world again after an undo: neither the order entities are named in nor what the
        // first settle left behind may show.
        let mut world = agent_world();
        let crates = three_crates(&mut world);
        for order in [[0, 1, 2], [2, 0, 1]] {
            call(
                &mut world,
                "editor.placement_settle",
                json!({ "entities": order.map(|i: usize| crates[i].to_bits()) }),
            )
            .expect("settles");
            assert_eq!(crates.map(|e| bits(pose(&world, e))), first);
            call(&mut world, "editor.undo", json!({})).expect("undo");
        }
    }

    #[test]
    fn settle_is_one_undo_step() {
        let mut world = agent_world();
        let crates = three_crates(&mut world);
        let loose = spawn(&mut world, cuboid(Vec3::splat(0.4)), at(5.0, 3.0, 0.0));
        world.entity_mut(loose).insert(RigidBody::dynamic());
        let all: Vec<Entity> = world
            .query_filtered::<Entity, With<Transform>>()
            .iter(&world)
            .collect();
        let before: Vec<_> = all.iter().map(|e| bits(pose(&world, *e))).collect();
        call(
            &mut world,
            "editor.placement_settle",
            json!({ "entities": crates.map(Entity::to_bits) }),
        )
        .expect("settles");
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 1);
        for (entity, was) in all.iter().zip(&before) {
            assert_eq!(
                bits(pose(&world, *entity)) != *was,
                crates.contains(entity),
                "only the named props move"
            );
        }
        call(&mut world, "editor.undo", json!({})).expect("undo");
        let after: Vec<_> = all.iter().map(|e| bits(pose(&world, *e))).collect();
        assert_eq!(after, before);
    }

    #[test]
    fn separate_overlapping_pair() {
        let mut world = agent_world();
        let tilt = Quat::from_rotation_x(0.3);
        let place = |x: f32| turned(x, 1.0, 0.0, tilt);
        let sphere = || ColliderShape::Sphere { radius: 0.5 };
        let a = spawn(&mut world, sphere(), place(0.0));
        let b = spawn(&mut world, sphere(), place(0.6));
        let before = [a, b].map(|e| bits(pose(&world, e)));
        let result = call(
            &mut world,
            "editor.placement_separate",
            json!({ "entities": [a.to_bits(), b.to_bits()] }),
        )
        .expect("separates");
        assert_eq!(result["separated"], json!(true));
        let (pa, pb) = (pose(&world, a), pose(&world, b));
        let distance = pa.translation.distance(pb.translation);
        assert!(distance >= 1.0, "still overlap: {distance}");
        assert!(distance < 1.002, "moved further than needed: {distance}");
        assert_eq!([pa.rotation, pb.rotation], [tilt; 2]);
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 1);
        call(&mut world, "editor.undo", json!({})).expect("undo");
        assert_eq!([a, b].map(|e| bits(pose(&world, e))), before);
    }

    #[test]
    fn edit_world_never_steps_physics() {
        let mut world = agent_world();
        let crates = three_crates(&mut world);
        let params = json!({ "entities": crates.map(Entity::to_bits) });
        call(&mut world, "editor.placement_settle", params.clone()).expect("settles");
        assert!(
            !world.contains_resource::<PhysicsWorld>(),
            "the edit world gains no physics world"
        );
        call(&mut world, "editor.undo", json!({})).expect("undo");
        // An edit world that has one keeps it unstepped and empty.
        world.init_resource::<PhysicsWorld>();
        call(&mut world, "editor.placement_settle", params).expect("settles");
        let physics = world.resource::<PhysicsWorld>();
        assert_eq!(physics.step_count(), 0);
        assert_eq!(physics.stats().bodies, 0);
        assert!(crates.iter().all(|e| !world.entity(*e).contains::<RigidBody>()));
    }

    #[test]
    fn placement_no_entities_is_refused() {
        let mut world = agent_world();
        for method in ["editor.placement_settle", "editor.placement_separate"] {
            assert_eq!(
                call(&mut world, method, json!({ "entities": [] })),
                Err("placement_no_entities".to_owned()),
                "{method}"
            );
        }
    }

    #[test]
    fn placement_no_collider_is_refused_and_moves_nothing() {
        let mut world = agent_world();
        floor(&mut world);
        let good = spawn(&mut world, cuboid(Vec3::splat(0.4)), at(0.0, 2.0, 0.0));
        let bare = world.spawn(at(3.0, 2.0, 0.0)).id();
        for method in ["editor.placement_settle", "editor.placement_separate"] {
            let error = reply(
                &mut world,
                method,
                json!({ "entities": [good.to_bits(), bare.to_bits()] }),
            )
            .expect_err(method);
            let data = error.data.expect("data");
            assert_eq!(data["code"], json!("placement_no_collider"), "{method}");
            assert_eq!(data["entities"], json!([bare.to_bits()]), "{method}");
        }
        assert_eq!(pose(&world, good).translation.y, 2.0);
    }

    #[test]
    fn placement_not_settled_returns_the_partial_result() {
        let mut world = agent_world();
        floor(&mut world);
        let prop = spawn(&mut world, cuboid(Vec3::splat(0.4)), at(0.0, 10.0, 0.0));
        let error = reply(
            &mut world,
            "editor.placement_settle",
            json!({ "entities": [prop.to_bits()], "max_steps": 10 }),
        )
        .expect_err("ten steps end in the air");
        let data = error.data.expect("data");
        assert_eq!(data["code"], json!("placement_not_settled"));
        assert_eq!(data["settled"], json!(false));
        assert_eq!(data["steps"], json!(10));
        let reached = data["moved"][0]["after"]["translation"][1].as_f64().expect("y");
        assert!(reached < 10.0 && reached > 9.0, "{reached}");
        assert_eq!(
            pose(&world, prop).translation.y,
            10.0,
            "an unsettled run writes nothing"
        );
    }
}
