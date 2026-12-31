// SPDX-License-Identifier: MPL-2.0
//! Surface placement in the viewport (`docs/specs/19-editor.md` § 3, ADR-2696): vertex snap (hold
//! `V` while translating) and drop-to-floor (`End`), with the "align to surface normal" option.
//!
//! **Vertex snap.** A ray through the pointer finds the surface under it with the selection's own
//! meshes left out ([`vertex_snap_at`]); of the hit triangle's three vertices the one nearest the
//! hit point is the target, and the entity's pivot moves onto it. While a translate gizmo drag runs
//! with `V` held the viewport replaces the gizmo's translation with that target; a drag is one undo
//! step like any gizmo drag.
//!
//! **Drop to floor.** [`drop_to_floor`] moves each selected entity (its top-level ones, each on its
//! own) straight down until its lowest point rests on the first surface below it. The drop distance
//! is the smallest gap measured over the entity's lowest vertices and a grid of columns across its
//! world bounds: for a column, a ray up from below finds the entity's underside and a ray down from
//! its middle height finds the surface. The rays start inside the entity's bounds, so one sunk into
//! the floor comes back up. Surfaces are the meshes and terrains the viewport draws, without the
//! selection; a collider with no mesh is not a surface, because the edit world steps no physics.
//!
//! **Align to surface normal.** With the option on, the entity first turns so its local up is the
//! normal of the surface below its center, then slides straight down until its lowest point along
//! that normal lies in the surface's plane.
//!
//! **Vertex snap modes.** In pivot mode the gizmo pivot (with its temporary offset) lands on the
//! target vertex; in vertex mode the selection's vertex nearest the target lands on it, the
//! selection moving rigidly. With the collider option on, collision-shape outline vertices are
//! targets (those near the pointer on screen) and moving points too ([`vertex_target_at`],
//! [`snap_source_points`]).
//!
//! **Slide to contact.** [`slide_to_contact`] moves the selection along a direction (the last
//! translate drag's, or one an agent names) until its collision shape, or its mesh when it has
//! none, touches a drawn mesh or terrain: rays from the outline points (or vertices) along the
//! direction find the smallest gap, and every top-level entity moves by it in one undo step.
//!
//! The placement methods include `editor.vertex_snap`, `editor.surface_snap_stroke`,
//! `editor.drop_to_floor`, `editor.slide_to_contact` and `editor.placement_options`.

use std::collections::HashSet;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Mat4, Quat, Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_render::{MeshRenderer, SkinJoints};
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

use crate::command::{CommandGroup, EditorCommand, SetTransform, UndoStack};
use crate::data_panels::{opt_bool, opt_f32};
use crate::hierarchy_ops::{top_level, world_affine};
use crate::mesh_brush::{self, BrushRay};
use crate::mesh_source::pick_owner;
use crate::outliner::subtree_of;
use crate::picking::{FaceCull, PickHit, mesh_entities_of, raycast_entity};
use crate::selection::Selection;
use crate::viewport_agent::Handler;
use crate::views::ViewCamera;

/// Vertices sampled per entity: the lowest ones decide a drop onto something flat.
const LOWEST_VERTICES: usize = 32;
/// Further vertices sampled evenly, for surfaces that are not flat.
const SPREAD_VERTICES: usize = 16;
/// Columns per side of the bounds grid.
const GRID_SIDE: usize = 5;
/// How far down a ray looks for terrain, metres.
const MAX_DROP: f32 = 100_000.0;
/// Rays start this far above the height they test, metres.
const RAY_START_LIFT: f32 = 1.0e-3;
/// Half the distance between the samples that give a terrain its normal, metres.
const TERRAIN_NORMAL_STEP: f32 = 0.25;
/// How far above the pivot the ray for [`rest_offset`] starts, meters.
const REST_RAY_LIFT: f32 = 0.05;
/// Below this upward component a surface is a wall: an aligned entity moves along the normal.
const MIN_UP_NORMAL: f32 = 0.05;
/// An entity this close to where a drop would put it (metres, radians) already rests there.
const RESTED: f32 = 1.0e-5;

/// Collider outline points this far from the pointer (pane pixels) are vertex snap targets, for
/// callers with no UI style to size it from.
pub const VERTEX_SNAP_RADIUS_PX: f32 = 18.0;
/// Candidates whose distances to the pointer differ by less than this (pane pixels) tie on screen.
const SCREEN_TIE_PX: f32 = 1.0e-3;
/// Moving points closer than this (meters) count as one when vertex-to-vertex snapping.
const SOURCE_MERGE: f32 = 1.0e-5;

/// Which point of the moving selection a vertex snap lands on the target vertex.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VertexSnapMode {
    /// The gizmo pivot (with its temporary offset) moves onto the target vertex.
    #[default]
    PivotToVertex,
    /// The selection's vertex nearest the target moves onto it; the selection moves rigidly.
    VertexToVertex,
}

impl VertexSnapMode {
    /// The wire name: `pivot` or `vertex`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::PivotToVertex => "pivot",
            Self::VertexToVertex => "vertex",
        }
    }

    /// The mode a wire name names.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "pivot" => Some(Self::PivotToVertex),
            "vertex" => Some(Self::VertexToVertex),
            _ => None,
        }
    }

    /// The other mode (the palette's cycle).
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::PivotToVertex => Self::VertexToVertex,
            Self::VertexToVertex => Self::PivotToVertex,
        }
    }
}

/// The placement options of the viewport toolbar.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlacementOptions {
    /// Drop-to-floor also turns the entity's up onto the surface normal.
    pub align_to_normal: bool,
    /// Vertex snap stays on without holding its key (the palette's toggle).
    pub vertex_snap: bool,
    /// Which point of the selection vertex snap moves onto the target.
    pub vertex_mode: VertexSnapMode,
    /// Vertex snap also uses collision-shape outline vertices, as targets and as moving points.
    pub vertex_colliders: bool,
}

/// Surface snapping during a translate drag (ADR-7756): while it is on, the gizmo's pivot slides on
/// the mesh or terrain under the pointer (the moving entities left out), optionally turning the
/// active entity's up onto the surface normal, and lifted `offset` meters along that normal.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq)]
pub struct SurfaceSnap {
    /// Snap to the surface under the pointer while translating.
    pub enabled: bool,
    /// Also turn the active entity's up onto the surface normal.
    pub align: bool,
    /// Distance along the normal from the surface to the pivot, meters.
    pub offset: f32,
    /// Keep the pose the active entity has on the surface below it when the drag starts: the same
    /// height along the normal and the same turn against it ([`surface_rest_pose`]). Takes the
    /// place of `align`.
    pub rest: bool,
}

/// How an entity sits on the surface below it: what [`SurfaceSnap::rest`] keeps during a drag.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RestOffset {
    /// Unit normal of the surface below the pivot.
    pub normal: Vec3,
    /// Distance along that normal from the surface to the pivot, meters.
    pub height: f32,
}

/// The surface point under a pane pixel that [`surface_at`] found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfacePoint {
    /// World position of the hit.
    pub position: Vec3,
    /// Unit normal there, facing the camera.
    pub normal: Vec3,
    /// The level entity hit (a model's owner, or the terrain).
    pub entity: Entity,
}

/// The first drawn mesh or terrain under the pixel `pointer` of a `size` pane seen through `view`,
/// with the subtrees of `moving` left out. `None` when the ray meets neither.
#[must_use]
pub fn surface_at(
    world: &World,
    view: &ViewCamera,
    size: Vec2,
    pointer: Vec2,
    moving: &[Entity],
) -> Option<SurfacePoint> {
    let _span = tracing::info_span!(target: "regia_editor", "surface_at").entered();
    let ray = BrushRay::at_pixel(view, size, pointer)?;
    let ignored = subtrees(world, moving);
    surface_on_ray(world, ray, &ignored)
}

pub(crate) fn surface_on_ray(
    world: &World,
    ray: BrushRay,
    ignored: &HashSet<Entity>,
) -> Option<SurfacePoint> {
    let (origin, direction) = ray.parts();
    let hit = ray.pick_drawn(world, FaceCull::None, &|e| {
        !ignored.contains(&pick_owner(world, e))
    });
    let limit = hit.as_ref().map_or(MAX_DROP, |h| h.distance);
    if let Some(ground) = regia_pick::raycast_terrain(world, origin, direction, limit)
        && !ignored.contains(&ground.entity)
    {
        let above = Vec3::new(
            ground.point.x,
            ground.point.y.max(origin.y) + MAX_DROP * 1.0e-3,
            ground.point.z,
        );
        return Some(SurfacePoint {
            position: ground.point,
            normal: terrain_normal(world, above, ground.point),
            entity: ground.entity,
        });
    }
    let hit = hit?;
    // The normal that matters faces the camera.
    let normal = if hit.normal.dot(direction) > 0.0 {
        -hit.normal
    } else {
        hit.normal
    };
    Some(SurfacePoint {
        position: hit.position,
        normal: normal.normalize_or_zero(),
        entity: hit.owner,
    })
}

/// How the gizmo frame `frame` (its world pose) sits on the mesh or terrain straight below its pivot,
/// with the subtrees of `moving` left out. `None` with nothing below.
#[must_use]
pub fn rest_offset(world: &World, frame: &Transform, moving: &[Entity]) -> Option<RestOffset> {
    let ignored = subtrees(world, moving);
    // A pivot on the prop's base touches the surface: start the ray a little above it.
    let origin = frame.translation + Vec3::Y * REST_RAY_LIFT;
    let below = surface_below(world, origin, &ignored)?;
    let normal = below.normal.try_normalize()?;
    Some(RestOffset {
        normal,
        height: (frame.translation - below.position).dot(normal),
    })
}

/// The world pose that puts `frame`, which sits on its surface as `rest` says, on `hit` the same way:
/// turned by the shortest arc between the two normals, and `rest.height` plus `options.offset`
/// along the new one. `frame` is the pose the drag started from, so a long path adds no drift.
#[must_use]
pub fn surface_rest_pose(
    frame: &Transform,
    rest: &RestOffset,
    hit: &SurfacePoint,
    options: &SurfaceSnap,
) -> Transform {
    let offset = if options.offset.is_finite() {
        options.offset
    } else {
        0.0
    };
    let normal = hit.normal.try_normalize().unwrap_or(rest.normal);
    Transform {
        translation: hit.position + normal * (rest.height + offset),
        rotation: (Quat::from_rotation_arc(rest.normal, normal) * frame.rotation).normalize(),
        ..*frame
    }
}

/// The world pose a surface snap gives the gizmo frame `frame` (its world pose) on `hit`: the pivot
/// on the surface, `options.offset` along the normal, and with `options.align` the frame's up
/// turned onto the normal by the shortest arc.
#[must_use]
pub fn surface_snap_pose(frame: &Transform, hit: &SurfacePoint, options: &SurfaceSnap) -> Transform {
    let offset = if options.offset.is_finite() {
        options.offset
    } else {
        0.0
    };
    let rotation = if options.align && hit.normal != Vec3::ZERO {
        (Quat::from_rotation_arc((frame.rotation * Vec3::Y).normalize(), hit.normal) * frame.rotation)
            .normalize()
    } else {
        frame.rotation
    };
    Transform {
        translation: hit.position + hit.normal * offset,
        rotation,
        scale: frame.scale,
    }
}

/// The vertex a [`vertex_snap_at`] found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VertexSnap {
    /// World position of the vertex.
    pub position: Vec3,
    /// Its index in the hit mesh's vertex list.
    pub vertex: u32,
    /// The surface hit whose triangle it belongs to.
    pub hit: PickHit,
}

/// The vertex of `hit`'s triangle nearest the hit point: its index and world position (skinned
/// meshes through their current palette, like the ray cast). `None` when the mesh changed under the
/// hit.
#[must_use]
pub fn nearest_triangle_vertex(world: &World, hit: &PickHit) -> Option<(u32, Vec3)> {
    let renderer = world.get::<MeshRenderer>(hit.entity)?;
    let model = crate::mesh_source::world_matrix(world, hit.entity).unwrap_or(Mat4::IDENTITY);
    let palette = world
        .get::<SkinJoints>(hit.entity)
        .map_or(&[][..], |s| s.palette.as_slice());
    let mut best: Option<(u32, Vec3, f32)> = None;
    for index in hit.indices {
        let vertex = renderer.mesh.vertices.get(index as usize)?;
        let position = crate::handles::vertex_world_position(vertex, model, palette);
        let distance = position.distance_squared(hit.position);
        if best.is_none_or(|(_, _, held)| distance < held) {
            best = Some((index, position, distance));
        }
    }
    best.map(|(index, position, _)| (index, position))
}

/// Every entity of the subtrees of `roots`.
fn subtrees(world: &World, roots: &[Entity]) -> HashSet<Entity> {
    roots.iter().flat_map(|e| subtree_of(world, *e)).collect()
}

/// The vertex under the pixel `pointer` of a `size` pane seen through `view`, ignoring the subtrees
/// of `moving` (the entities being placed). `None` when the ray meets no drawn mesh, or terrain
/// hides what it meets.
#[must_use]
pub fn vertex_snap_at(
    world: &World,
    view: &ViewCamera,
    size: Vec2,
    pointer: Vec2,
    moving: &[Entity],
) -> Option<VertexSnap> {
    let _span = tracing::info_span!(target: "regia_editor", "vertex_snap").entered();
    let ray = BrushRay::at_pixel(view, size, pointer)?;
    let (origin, direction) = ray.parts();
    let ignored = subtrees(world, moving);
    let hit = ray.pick_drawn(world, FaceCull::None, &|e| {
        !ignored.contains(&pick_owner(world, e))
    })?;
    if crate::picking::pick_terrain(world, origin, direction, hit.distance).is_some() {
        return None;
    }
    let (vertex, position) = nearest_triangle_vertex(world, &hit)?;
    Some(VertexSnap {
        position,
        vertex,
        hit,
    })
}

/// The world positions of `hit`'s triangle's vertices (skinned meshes through their palette).
fn triangle_vertices(world: &World, hit: &PickHit) -> Vec<Vec3> {
    let Some(renderer) = world.get::<MeshRenderer>(hit.entity) else {
        return Vec::new();
    };
    let model = crate::mesh_source::world_matrix(world, hit.entity).unwrap_or(Mat4::IDENTITY);
    let palette = world
        .get::<SkinJoints>(hit.entity)
        .map_or(&[][..], |s| s.palette.as_slice());
    hit.indices
        .iter()
        .filter_map(|index| renderer.mesh.vertices.get(*index as usize))
        .map(|vertex| crate::handles::vertex_world_position(vertex, model, palette))
        .collect()
}

/// What [`vertex_target_at`] found: the vertex a snap lands on and the candidates it chose from.
#[derive(Debug, Clone, PartialEq)]
pub struct VertexTarget {
    /// World position of the chosen vertex.
    pub position: Vec3,
    /// The level entity that owns it (a model's owner, or the collider's entity).
    pub owner: Entity,
    /// The mesh vertex, when the target is one; `None` for a collider outline vertex.
    pub mesh: Option<VertexSnap>,
    /// Every candidate the viewport marks: the hit triangle's vertices and, with colliders on, the
    /// outline vertices near the pointer.
    pub candidates: Vec<Vec3>,
}

/// The vertex snap target under the pixel `pointer`: the mesh vertex [`vertex_snap_at`] finds and,
/// with `colliders`, the collision-shape outline vertices of entities outside `moving` that lie
/// within `radius_px` of the pointer on screen. Of those, the one nearest the pointer on screen
/// wins, then the one nearer the camera. `None` when there is no candidate.
#[must_use]
pub fn vertex_target_at(
    world: &World,
    view: &ViewCamera,
    size: Vec2,
    pointer: Vec2,
    moving: &[Entity],
    colliders: bool,
    radius_px: f32,
) -> Option<VertexTarget> {
    let _span = tracing::info_span!(target: "regia_editor", "vertex_target").entered();
    let mesh = vertex_snap_at(world, view, size, pointer, moving);
    let mut candidates = mesh
        .as_ref()
        .map(|m| triangle_vertices(world, &m.hit))
        .unwrap_or_default();
    let on_screen = |p: Vec3| view.project(p, size).map(|px| px.distance(pointer));
    let depth = |p: Vec3| (p - view.eye).dot(view.forward());
    let mut best = mesh
        .as_ref()
        .map(|m| (on_screen(m.position).unwrap_or(f32::MAX), m.position, m.hit.owner));
    if colliders && let Some(mut query) = world.try_query::<(Entity, &regia::physics::Collider)>() {
        let ignored = subtrees(world, moving);
        for (entity, _) in query.iter(world) {
            if ignored.contains(&entity) {
                continue;
            }
            for point in crate::collider_handles::collider_outline_points(world, entity) {
                let Some(distance) = on_screen(point).filter(|d| *d <= radius_px) else {
                    continue;
                };
                if !candidates
                    .iter()
                    .any(|c| c.distance_squared(point) < SOURCE_MERGE * SOURCE_MERGE)
                {
                    candidates.push(point);
                }
                // Points that meet on screen (an orthographic view lines up a box's front and
                // back corners): the one nearer the camera wins.
                let nearer = |held: f32, at: Vec3| {
                    distance < held - SCREEN_TIE_PX
                        || (distance <= held + SCREEN_TIE_PX && depth(point) < depth(at))
                };
                if best.is_none_or(|(held, at, _)| nearer(held, at)) {
                    best = Some((distance, point, entity));
                }
            }
        }
    }
    let (_, position, owner) = best?;
    let mesh = mesh.filter(|m| m.position == position);
    Some(VertexTarget {
        position,
        owner,
        mesh,
        candidates,
    })
}

/// The world points of `entities`' subtrees a vertex-to-vertex snap can land on a target: every
/// mesh vertex, plus the collision-shape outline vertices with `colliders`; the pivot of each
/// entity when that leaves none. Points closer than a hundredth of a millimeter are merged.
#[must_use]
pub fn snap_source_points(world: &World, entities: &[Entity], colliders: bool) -> Vec<Vec3> {
    let _span = tracing::info_span!(target: "regia_editor", "snap_source_points").entered();
    let mut points = Vec::new();
    for entity in top_level(world, entities) {
        let members = subtree_of(world, entity);
        let mut meshes: Vec<Entity> = members.iter().flat_map(|m| mesh_entities_of(world, *m)).collect();
        meshes.sort_by_key(|e| e.to_bits());
        meshes.dedup();
        for mesh in &meshes {
            let Some(renderer) = world.get::<MeshRenderer>(*mesh) else {
                continue;
            };
            let model = crate::mesh_source::world_matrix(world, *mesh).unwrap_or(Mat4::IDENTITY);
            let palette = world
                .get::<SkinJoints>(*mesh)
                .map_or(&[][..], |s| s.palette.as_slice());
            points.extend(
                renderer
                    .mesh
                    .vertices
                    .iter()
                    .map(|v| crate::handles::vertex_world_position(v, model, palette)),
            );
        }
        if colliders {
            points.extend(
                members
                    .iter()
                    .flat_map(|m| crate::collider_handles::collider_outline_points(world, *m)),
            );
        }
    }
    points.retain(|p| p.is_finite());
    if points.is_empty() {
        points.extend(
            top_level(world, entities)
                .into_iter()
                .map(|e| Vec3::from(world_affine(world, e).translation)),
        );
    }
    // Split vertices (one position per normal or UV seam) repeat: merge them once, so the
    // per-frame nearest search scans each position once.
    let cell = |p: &Vec3| (*p / SOURCE_MERGE).round().to_array().map(|c| c as i64);
    points.sort_by_cached_key(cell);
    points.dedup_by(|a, b| cell(a) == cell(b));
    points
}

/// The offset (moving point minus gizmo pivot) whose point, with the pivot at `pivot`, lies nearest
/// `target`: the pivot then goes to `target - offset`. `None` for no offsets.
#[must_use]
pub fn nearest_source_offset(offsets: &[Vec3], pivot: Vec3, target: Vec3) -> Option<Vec3> {
    let _span = tracing::info_span!(target: "regia_editor", "nearest_source_offset").entered();
    offsets.iter().copied().min_by(|a, b| {
        (pivot + *a)
            .distance_squared(target)
            .total_cmp(&(pivot + *b).distance_squared(target))
    })
}

/// The inverse of `entity`'s parent's world matrix (identity for a root). `None` when the parent
/// has a zero scale axis.
fn parent_inverse(world: &World, entity: Entity) -> Option<regia_core::math::Affine3A> {
    let Some(parent) = world.get::<ChildOf>(entity).map(ChildOf::parent) else {
        return Some(regia_core::math::Affine3A::IDENTITY);
    };
    let affine = world_affine(world, parent);
    (affine.matrix3.determinant().abs() > 1e-12).then(|| affine.inverse())
}

/// The local `Transform.translation` that puts `entity`'s pivot at the world point `target`.
/// `None` when the parent cannot be inverted.
#[must_use]
pub fn local_translation_for(world: &World, entity: Entity, target: Vec3) -> Option<Vec3> {
    let inverse = parent_inverse(world, entity)?;
    Some(inverse.transform_point3(target)).filter(|t| t.is_finite())
}

/// Brings `GlobalTransform`s and the hidden part entities up to date: an agent can edit and place
/// within one frame, and the ray casts read them.
pub(crate) fn refresh_world_state(world: &mut World) {
    regia_scene::propagate::propagate_transforms(world);
    crate::mesh_source::resolve_mesh_sources(world);
}

/// A surface met going straight down.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Surface {
    position: Vec3,
    /// Unit normal, facing the ray.
    normal: Vec3,
    entity: Entity,
}

/// The first drawn mesh or terrain straight below `origin`, leaving out `ignored`.
fn surface_below(world: &World, origin: Vec3, ignored: &HashSet<Entity>) -> Option<Surface> {
    let hit = BrushRay::new(origin, Vec3::NEG_Y)?.pick_drawn(world, FaceCull::None, &|e| {
        !ignored.contains(&pick_owner(world, e))
    });
    let limit = hit.as_ref().map_or(MAX_DROP, |h| h.distance);
    if let Some(ground) = regia_pick::raycast_terrain(world, origin, Vec3::NEG_Y, limit)
        && !ignored.contains(&ground.entity)
    {
        return Some(Surface {
            position: ground.point,
            normal: terrain_normal(world, origin, ground.point),
            entity: ground.entity,
        });
    }
    let hit = hit?;
    // A ray can meet a triangle's back: the normal that matters faces the ray.
    let normal = if hit.normal.y < 0.0 {
        -hit.normal
    } else {
        hit.normal
    };
    Some(Surface {
        position: hit.position,
        normal,
        // The level entity: a model's hidden part means nothing to the caller.
        entity: hit.owner,
    })
}

/// A terrain's normal at `at`, from the ground around it (the pick reports no normal). Straight up
/// when a neighbor sample leaves the terrain.
fn terrain_normal(world: &World, origin: Vec3, at: Vec3) -> Vec3 {
    let sample = |dx: f32, dz: f32| {
        regia_pick::raycast_terrain(
            world,
            Vec3::new(at.x + dx, origin.y, at.z + dz),
            Vec3::NEG_Y,
            MAX_DROP,
        )
        .map(|hit| hit.point)
    };
    let step = TERRAIN_NORMAL_STEP;
    let (Some(west), Some(east), Some(north), Some(south)) = (
        sample(-step, 0.0),
        sample(step, 0.0),
        sample(0.0, -step),
        sample(0.0, step),
    ) else {
        return Vec3::Y;
    };
    let normal = (south - north).cross(east - west).normalize_or_zero();
    if normal.y > 0.0 { normal } else { Vec3::Y }
}

/// The points of an entity subtree a drop measures.
struct Body {
    /// World points that can touch the floor: every mesh vertex, else the collider's outline, else
    /// the pivot.
    points: Vec<Vec3>,
    /// The mesh entities that draw it.
    meshes: Vec<Entity>,
    lo: Vec3,
    hi: Vec3,
}

fn body_of(world: &World, entity: Entity) -> Body {
    let members = subtree_of(world, entity);
    let mut meshes: Vec<Entity> = members.iter().flat_map(|m| mesh_entities_of(world, *m)).collect();
    meshes.sort_by_key(|e| e.to_bits());
    meshes.dedup();
    let mut points = Vec::new();
    for mesh in &meshes {
        let Some(renderer) = world.get::<MeshRenderer>(*mesh) else {
            continue;
        };
        let model = crate::mesh_source::world_matrix(world, *mesh).unwrap_or(Mat4::IDENTITY);
        let palette = world
            .get::<SkinJoints>(*mesh)
            .map_or(&[][..], |s| s.palette.as_slice());
        points.extend(
            renderer
                .mesh
                .vertices
                .iter()
                .map(|v| crate::handles::vertex_world_position(v, model, palette))
                .filter(|p| p.is_finite()),
        );
    }
    if points.is_empty() {
        points.extend(
            members
                .iter()
                .flat_map(|m| crate::collider_handles::collider_outline_points(world, *m)),
        );
    }
    if points.is_empty() {
        points.push(world_affine(world, entity).translation.into());
    }
    let (mut lo, mut hi) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
    for p in &points {
        lo = lo.min(*p);
        hi = hi.max(*p);
    }
    Body {
        points,
        meshes,
        lo,
        hi,
    }
}

/// The world points whose gaps to the surface below decide the drop: the lowest vertices, an even
/// spread of the others and the underside of each column of a grid over the bounds.
fn drop_samples(world: &World, body: &Body) -> Vec<Vec3> {
    let mut by_height: Vec<Vec3> = body.points.clone();
    by_height.sort_by(|a, b| a.y.total_cmp(&b.y));
    let mut samples: Vec<Vec3> = by_height.iter().copied().take(LOWEST_VERTICES).collect();
    let rest = by_height.get(LOWEST_VERTICES..).unwrap_or(&[]);
    samples.extend(
        rest.iter()
            .step_by(rest.len().div_ceil(SPREAD_VERTICES).max(1))
            .copied(),
    );
    let extent = body.hi - body.lo;
    if body.meshes.is_empty() || (extent.x <= 0.0 && extent.z <= 0.0) {
        return samples;
    }
    // Just inside the bounds, so a column on the outline still meets the entity.
    let inset = extent * 1.0e-3;
    let below = body.lo.y - extent.y.max(1.0);
    for ix in 0..GRID_SIDE {
        for iz in 0..GRID_SIDE {
            let fx = ix as f32 / (GRID_SIDE - 1) as f32;
            let fz = iz as f32 / (GRID_SIDE - 1) as f32;
            let x = body.lo.x + inset.x + (extent.x - inset.x * 2.0) * fx;
            let z = body.lo.z + inset.z + (extent.z - inset.z * 2.0) * fz;
            let origin = Vec3::new(x, below, z);
            let underside = body
                .meshes
                .iter()
                .filter_map(|m| raycast_entity(world, *m, origin, Vec3::Y, FaceCull::None))
                .min_by(|a, b| a.distance.total_cmp(&b.distance));
            if let Some(hit) = underside {
                samples.push(hit.position);
            }
        }
    }
    samples
}

/// One entity a drop placed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DroppedEntity {
    /// The entity.
    pub entity: Entity,
    /// World position of its pivot before.
    pub from: Vec3,
    /// World position of its pivot after.
    pub to: Vec3,
    /// The surface it rests on.
    pub surface: Entity,
    /// That surface's unit normal.
    pub normal: Vec3,
    /// Its local transform after.
    pub transform: Transform,
}

/// What [`drop_to_floor`] did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DropReport {
    /// The entities it placed.
    pub placed: Vec<DroppedEntity>,
    /// The entities with no surface below them, or that cannot be moved (left where they are).
    pub missed: Vec<Entity>,
    /// Whether an undo entry was pushed (none when every entity already rested).
    pub undoable: bool,
}

/// Where one entity goes.
fn placement_of(
    world: &World,
    entity: Entity,
    ignored: &HashSet<Entity>,
    align: bool,
) -> Option<DroppedEntity> {
    let current = *world.get::<Transform>(entity)?;
    if world.get::<regia_scene::prelude::FeedOwned>(entity).is_some() {
        return None;
    }
    let inverse = parent_inverse(world, entity)?;
    let body = body_of(world, entity);
    let center = (body.lo + body.hi) * 0.5;
    // The rays start inside the bounds, so an entity sunk into the floor comes back up.
    let start = |at: Vec3| at.y.max(center.y) + RAY_START_LIFT;
    let mut gap = f32::MAX;
    let mut contact: Option<Surface> = None;
    for sample in drop_samples(world, &body) {
        let origin = Vec3::new(sample.x, start(sample), sample.z);
        if let Some(surface) = surface_below(world, origin, ignored) {
            let here = sample.y - surface.position.y;
            if here < gap {
                gap = here;
                contact = Some(surface);
            }
        }
    }
    let contact = contact?;
    let affine = world_affine(world, entity);
    let pivot: Vec3 = affine.translation.into();
    let (to, rotation, normal) = if align {
        let (_, world_rotation, _) = affine.to_scale_rotation_translation();
        let parent_rotation = inverse.to_scale_rotation_translation().1;
        let middle = Vec3::new(center.x, start(center), center.z);
        let surface = surface_below(world, middle, ignored).unwrap_or(contact);
        let turn = Quat::from_rotation_arc(world_rotation * Vec3::Y, surface.normal);
        // The lowest point along the normal, once turned about the pivot, reaches the plane.
        let distance = body
            .points
            .iter()
            .map(|p| (pivot + turn * (*p - pivot) - surface.position).dot(surface.normal))
            .fold(f32::MAX, f32::min);
        let to = if surface.normal.y >= MIN_UP_NORMAL {
            pivot - Vec3::Y * (distance / surface.normal.y)
        } else {
            pivot - surface.normal * distance
        };
        (
            to,
            (parent_rotation * turn * world_rotation).normalize(),
            surface.normal,
        )
    } else {
        // Only the translation changes: a world rotation read back from a sheared matrix (a turned
        // child of a non-uniformly scaled parent) would not be the local one.
        (pivot - Vec3::Y * gap, current.rotation, contact.normal)
    };
    let transform = Transform {
        translation: inverse.transform_point3(to),
        rotation,
        scale: current.scale,
    };
    (transform.translation.is_finite() && transform.rotation.is_finite()).then_some(DroppedEntity {
        entity,
        from: pivot,
        to,
        surface: contact.entity,
        normal,
        transform,
    })
}

/// Moves the top-level entities of `entities` down onto the first surface below each (none of the
/// listed entities count as surfaces), as one undo step. With `align`, each also turns its up onto
/// the surface normal.
pub fn drop_to_floor(world: &mut World, entities: &[Entity], align: bool) -> DropReport {
    let _span = tracing::info_span!(target: "regia_editor", "drop_to_floor").entered();
    refresh_world_state(world);
    let top = top_level(world, entities);
    let ignored = subtrees(world, &top);
    let mut report = DropReport::default();
    for entity in top {
        match placement_of(world, entity, &ignored, align) {
            Some(placed) => report.placed.push(placed),
            None => report.missed.push(entity),
        }
    }
    let mut group = CommandGroup::new("Drop to floor");
    for placed in &report.placed {
        let rested = world.get::<Transform>(placed.entity).is_some_and(|current| {
            current.translation.distance(placed.transform.translation) < RESTED
                && current.rotation.angle_between(placed.transform.rotation) < RESTED
        });
        if rested {
            continue;
        }
        let command = SetTransform::capture(world, placed.entity, placed.transform);
        crate::command::apply_next(world, &mut group.commands, Box::new(command));
    }
    if !group.commands.is_empty() {
        report.undoable = true;
        world
            .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
            .push(Box::new(group));
        refresh_world_state(world);
    }
    report
}

/// The `End` key and the palette's `selection.drop_to_floor`: the selection with the toolbar's
/// option. Returns a status line.
pub fn drop_selection(world: &mut World) -> String {
    let selected = world
        .get_resource::<Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default();
    if selected.is_empty() {
        return "Nothing selected to drop".to_owned();
    }
    let align = world
        .get_resource::<PlacementOptions>()
        .is_some_and(|o| o.align_to_normal);
    let report = drop_to_floor(world, &selected, align);
    match (report.placed.len(), report.missed.len()) {
        (0, _) => "No surface below the selection".to_owned(),
        (n, 0) => format!("Dropped {n} to the floor"),
        (n, missed) => format!("Dropped {n} to the floor; {missed} had no surface below"),
    }
}

/// The direction of the last translate drag that moved the selection (world space, unit length):
/// what the palette's slide to contact moves along. View state, not part of the document.
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct SlideDirection(pub Vec3);

/// How far [`slide_selection`] looks for a surface, meters.
pub const SLIDE_MAX_DISTANCE: f32 = 1_000.0;
/// Pieces each collider outline edge is cut into for slide samples: a box's corners alone would
/// pass a thin post that meets the middle of an edge.
const SLIDE_EDGE_PIECES: usize = 4;
/// A hit whose normal is this close to perpendicular to the slide is grazing: a face the samples
/// slide along, not one they run into.
const GRAZING: f32 = 0.05;

/// Why [`slide_to_contact`] moved nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlideError {
    /// No entity to move.
    NoSelection,
    /// The direction is zero or not finite.
    BadDirection,
    /// No surface within the distance along the direction.
    NoContact,
}

/// What [`slide_to_contact`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct SlideReport {
    /// The top-level entities moved, with their local transforms after.
    pub moved: Vec<(Entity, Transform)>,
    /// How far they moved, meters.
    pub distance: f32,
    /// The unit direction they moved along.
    pub direction: Vec3,
    /// The level entity they touched (a model's owner, or the terrain).
    pub contact: Entity,
    /// Whether an undo entry was pushed (none when they already touched).
    pub undoable: bool,
}

/// The world points of `entity`'s subtree that lead a slide: its collision-shape outlines (each
/// edge cut into pieces), else its mesh vertices, else its pivot.
fn slide_samples(world: &World, entity: Entity) -> Vec<Vec3> {
    let members = subtree_of(world, entity);
    let mut points = Vec::new();
    for member in &members {
        let outline = crate::collider_handles::collider_outline_points(world, *member);
        for &[a, b] in outline.as_chunks::<2>().0 {
            points.extend((0..=SLIDE_EDGE_PIECES).map(|i| a.lerp(b, i as f32 / SLIDE_EDGE_PIECES as f32)));
        }
    }
    if points.is_empty() {
        points = body_of(world, entity).points;
    }
    points.retain(|p| p.is_finite());
    points
}

/// The nearest drawn mesh or terrain along `direction` from `origin` within `limit` that faces
/// the move, leaving out `ignored` and grazing hits: its distance and level entity. Back faces
/// are culled, so a sample touching a surface behind the move (the ray starts a little behind
/// it) does not stop the slide at once.
fn surface_along(
    world: &World,
    origin: Vec3,
    direction: Vec3,
    limit: f32,
    ignored: &HashSet<Entity>,
) -> Option<(f32, Entity)> {
    let mesh = BrushRay::new(origin, direction)?
        .pick_drawn(world, FaceCull::Back, &|e| {
            !ignored.contains(&pick_owner(world, e))
        })
        .filter(|hit| hit.distance <= limit && hit.normal.normalize_or_zero().dot(direction) <= -GRAZING)
        .map(|hit| (hit.distance, hit.owner));
    let ground = regia_pick::raycast_terrain(world, origin, direction, mesh.map_or(limit, |(d, _)| d))
        .filter(|ground| !ignored.contains(&ground.entity) && ground.normal.dot(direction) < 0.0)
        .map(|ground| (ground.point.distance(origin), ground.entity));
    match (mesh, ground) {
        (Some(m), Some(g)) => Some(if g.0 < m.0 { g } else { m }),
        (m, g) => m.or(g),
    }
}

/// Moves the top-level entities of `entities` together along `direction` until the first of
/// their collision shapes (their mesh vertices when they have none) touches a drawn mesh or
/// terrain, at most `max_distance` meters, as one undo step. The surfaces leave the moved
/// subtrees out; a collider with no mesh is not a surface, because the edit world steps no
/// physics.
pub fn slide_to_contact(
    world: &mut World,
    entities: &[Entity],
    direction: Vec3,
    max_distance: f32,
) -> Result<SlideReport, SlideError> {
    let _span = tracing::info_span!(target: "regia_editor", "slide_to_contact").entered();
    let direction = direction.normalize_or_zero();
    if direction == Vec3::ZERO || !direction.is_finite() {
        return Err(SlideError::BadDirection);
    }
    refresh_world_state(world);
    let top: Vec<Entity> = top_level(world, entities)
        .into_iter()
        .filter(|e| {
            world.get::<Transform>(*e).is_some() && world.get::<regia_scene::prelude::FeedOwned>(*e).is_none()
        })
        .collect();
    if top.is_empty() {
        return Err(SlideError::NoSelection);
    }
    let ignored = subtrees(world, &top);
    let limit = if max_distance.is_finite() && max_distance > 0.0 {
        max_distance
    } else {
        SLIDE_MAX_DISTANCE
    };
    let mut best: Option<(f32, Entity)> = None;
    for entity in &top {
        for sample in slide_samples(world, *entity) {
            // Start a little behind the point, so one already touching a surface meets it.
            let origin = sample - direction * RAY_START_LIFT;
            if let Some((distance, owner)) =
                surface_along(world, origin, direction, limit + RAY_START_LIFT, &ignored)
            {
                let gap = (distance - RAY_START_LIFT).max(0.0);
                if best.is_none_or(|(held, _)| gap < held) {
                    best = Some((gap, owner));
                }
            }
        }
    }
    let (distance, contact) = best.ok_or(SlideError::NoContact)?;
    let mut moved = Vec::new();
    let mut group = CommandGroup::new("Slide to contact");
    for entity in &top {
        let (Some(current), Some(inverse)) = (
            world.get::<Transform>(*entity).copied(),
            parent_inverse(world, *entity),
        ) else {
            continue;
        };
        let pivot = Vec3::from(world_affine(world, *entity).translation);
        let translation = inverse.transform_point3(pivot + direction * distance);
        if !translation.is_finite() {
            continue;
        }
        let after = Transform {
            translation,
            ..current
        };
        moved.push((*entity, after));
        if distance < RESTED {
            continue;
        }
        let command = SetTransform::capture(world, *entity, after);
        crate::command::apply_next(world, &mut group.commands, Box::new(command));
    }
    let undoable = !group.commands.is_empty();
    if undoable {
        world
            .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
            .push(Box::new(group));
        refresh_world_state(world);
    }
    Ok(SlideReport {
        moved,
        distance,
        direction,
        contact,
        undoable,
    })
}

/// The palette's `selection.slide_to_contact`: the selection along the last translate drag's
/// direction, or the editor camera's forward when there was none. Returns a status line.
pub fn slide_selection(world: &mut World) -> String {
    let camera = world
        .get_resource::<crate::viewport::EditorCamera>()
        .cloned()
        .unwrap_or_default();
    let forward = ViewCamera::of(crate::views::ViewKind::Perspective, &camera).forward();
    let selected = world
        .get_resource::<Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default();
    let direction = world.get_resource::<SlideDirection>().map_or(forward, |d| d.0);
    match slide_to_contact(world, &selected, direction, SLIDE_MAX_DISTANCE) {
        Ok(report) => format!(
            "Slid {} m to contact",
            (report.distance * 1000.0).round() / 1000.0
        ),
        Err(SlideError::NoSelection) => "Nothing selected to slide".to_owned(),
        Err(SlideError::BadDirection) => "No direction to slide along".to_owned(),
        Err(SlideError::NoContact) => "No surface along the slide direction".to_owned(),
    }
}

// ---------------------------------------------------------------------------------------------
// Agent protocol
// ---------------------------------------------------------------------------------------------

fn refused(reason: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, reason, message, hint)
}

fn selection_or_param(world: &World, params: &Value) -> Result<Vec<Entity>, RpcError> {
    if let Some(list) = params.get("entities").and_then(Value::as_array) {
        return list
            .iter()
            .map(|bits| {
                bits.as_u64()
                    .and_then(|bits| crate::command::resolve_entity(world, bits))
                    .ok_or_else(|| {
                        RpcError::not_found(
                            format!("{bits} is not a live entity"),
                            "use scene.query_entities",
                        )
                    })
            })
            .collect();
    }
    Ok(world
        .get_resource::<Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default())
}

/// `editor.vertex_snap`.
fn vertex_snap_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = if params.get("entity").is_some() {
        crate::undo_agent::live_entity(world, params, "entity")?
    } else {
        world
            .get_resource::<Selection>()
            .and_then(Selection::primary)
            .ok_or_else(|| {
                refused(
                    "vertex_snap_no_entity",
                    "name `entity` or select one",
                    "editor.select",
                )
            })?
    };
    let coord = |name: &str| {
        params
            .get(name)
            .and_then(Value::as_f64)
            .map(|v| v as f32)
            .ok_or_else(|| RpcError::invalid_params(format!("`{name}` (pixels) is required")))
    };
    let pointer = Vec2::new(coord("x")?, coord("y")?);
    let options = world
        .get_resource::<PlacementOptions>()
        .copied()
        .unwrap_or_default();
    let mode = match params.get("mode").and_then(Value::as_str) {
        None => options.vertex_mode,
        Some(name) => VertexSnapMode::from_name(name).ok_or_else(|| {
            refused(
                "vertex_snap_mode_unknown",
                format!("unknown vertex snap mode `{name}`"),
                "use pivot or vertex",
            )
        })?,
    };
    let colliders = opt_bool(params, "colliders")?.unwrap_or(options.vertex_colliders);
    refresh_world_state(world);
    let (view, size) = crate::handles::pane_view(world, params)?;
    let Some(snap) = vertex_target_at(
        world,
        &view,
        size,
        pointer,
        &[entity],
        colliders,
        VERTEX_SNAP_RADIUS_PX,
    ) else {
        return Ok(json!({ "snapped": false, "entity": entity.to_bits(), "mode": mode.name() }));
    };
    let pivot = Vec3::from(world_affine(world, entity).translation);
    // Vertex to vertex: the entity's point nearest the target lands on it, so the pivot moves by
    // the same rigid offset.
    let source = match mode {
        VertexSnapMode::PivotToVertex => pivot,
        VertexSnapMode::VertexToVertex => {
            let offsets: Vec<Vec3> = snap_source_points(world, &[entity], colliders)
                .into_iter()
                .map(|p| p - pivot)
                .collect();
            pivot + nearest_source_offset(&offsets, pivot, snap.position).unwrap_or(Vec3::ZERO)
        }
    };
    let apply = params.get("apply").and_then(Value::as_bool).unwrap_or(true);
    let mut out = json!({
        "snapped": true,
        "entity": entity.to_bits(),
        "mode": mode.name(),
        "position": snap.position.to_array(),
        "source": source.to_array(),
        "collider": snap.mesh.is_none(),
        "candidates": snap.candidates.iter().map(|c| c.to_array()).collect::<Vec<_>>(),
        "target_owner": snap.owner.to_bits(),
        "applied": false,
    });
    if let Some(mesh) = &snap.mesh {
        out["vertex"] = json!(mesh.vertex);
        out["triangle"] = json!(mesh.hit.triangle);
        out["target"] = json!(mesh.hit.entity.to_bits());
    } else {
        out["target"] = json!(snap.owner.to_bits());
    }
    if !apply {
        return Ok(out);
    }
    let Some(current) = world.get::<Transform>(entity).copied() else {
        return Err(refused(
            "vertex_snap_no_transform",
            "the entity has no Transform",
            "add one, or snap another entity",
        ));
    };
    let Some(translation) = local_translation_for(world, entity, pivot + (snap.position - source)) else {
        return Err(refused(
            "vertex_snap_bad_parent",
            "the entity's parent has a zero scale",
            "fix the parent's scale",
        ));
    };
    let mut command = SetTransform::capture(
        world,
        entity,
        Transform {
            translation,
            ..current
        },
    );
    command.apply_or_unwind(world);
    let mut group = CommandGroup::new("Vertex snap");
    group.push(Box::new(command));
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(group));
    refresh_world_state(world);
    out["applied"] = json!(true);
    out["translation"] = json!(translation.to_array());
    Ok(out)
}

fn surface_snap_stroke_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "surface_snap_stroke").entered();
    let points = mesh_brush::rpc_points::<2>(params, "points", |error| {
        RpcError::invalid_params(error.to_string())
    })?;
    let entity = if params.get("entity").is_some() {
        crate::undo_agent::live_entity(world, params, "entity")?
    } else {
        world
            .get_resource::<Selection>()
            .and_then(Selection::primary)
            .ok_or_else(|| {
                refused(
                    "surface_snap_no_entity",
                    "name `entity` or select one",
                    "editor.select",
                )
            })?
    };
    let before = world.get::<Transform>(entity).copied().ok_or_else(|| {
        refused(
            "surface_snap_no_transform",
            "the entity has no Transform",
            "choose another entity",
        )
    })?;
    let options = world.get_resource::<SurfaceSnap>().copied().unwrap_or_default();
    let options = SurfaceSnap {
        align: opt_bool(params, "align")?.unwrap_or(options.align),
        offset: opt_f32(params, "offset")?.unwrap_or(options.offset),
        rest: opt_bool(params, "rest")?.unwrap_or(options.rest),
        ..options
    };
    refresh_world_state(world);
    let (view, size) = crate::handles::pane_view(world, params)?;
    let ignored = subtrees(world, &[entity]);
    let mut pose = None;
    let mut hits = Vec::with_capacity(points.len());
    let parent = crate::viewport_ops::parent_affine(world, entity);
    let bad_parent = || {
        refused(
            "surface_snap_bad_parent",
            "cannot resolve the parent pose",
            "check the parent's transform",
        )
    };
    let determinant = parent.matrix3.determinant();
    if !determinant.is_finite() || determinant.abs() <= 1.0e-12 {
        return Err(bad_parent());
    }
    let start = crate::viewport_ops::to_world(parent, &before);
    let rest = if options.rest {
        rest_offset(world, &start, &[entity])
    } else {
        None
    };
    for hit in mesh_brush::pick_path(&view, size, &points, |ray| surface_on_ray(world, ray, &ignored)) {
        hits.push(hit.map(|hit| {
            pose = Some(match &rest {
                Some(rest) => surface_rest_pose(&start, rest, &hit, &options),
                None => surface_snap_pose(&pose.unwrap_or(start), &hit, &options),
            });
            json!({
                "entity": hit.entity.to_bits(),
                "position": hit.position.to_array(),
                "normal": hit.normal.to_array(),
            })
        }));
    }
    let mut applied = false;
    if let Some(pose) = pose {
        let mut after = crate::viewport_ops::to_parent(parent, &pose).ok_or_else(bad_parent)?;
        after.scale = before.scale;
        if !options.align && rest.is_none() {
            after.rotation = before.rotation;
        }
        if before != after {
            let command = SetTransform::capture(world, entity, after);
            mesh_brush::commit_stroke(world, command);
            refresh_world_state(world);
            applied = true;
        }
    }
    Ok(json!({ "entity": entity.to_bits(), "hits": hits, "applied": applied }))
}

/// `editor.drop_to_floor`.
fn drop_to_floor_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entities = selection_or_param(world, params)?;
    if entities.is_empty() {
        return Err(refused(
            "drop_no_selection",
            "nothing to drop: name `entities` or select some",
            "editor.select",
        ));
    }
    let align = params.get("align").and_then(Value::as_bool).unwrap_or_else(|| {
        world
            .get_resource::<PlacementOptions>()
            .is_some_and(|o| o.align_to_normal)
    });
    let report = drop_to_floor(world, &entities, align);
    if report.placed.is_empty() {
        return Err(refused(
            "drop_no_surface",
            "no mesh or terrain below the entities, or they cannot move",
            "move them over a surface; a collider with no mesh is not a surface",
        ));
    }
    Ok(json!({
        "placed": report.placed.iter().map(|p| json!({
            "entity": p.entity.to_bits(),
            "from": p.from.to_array(),
            "to": p.to.to_array(),
            "surface": p.surface.to_bits(),
            "normal": p.normal.to_array(),
            "translation": p.transform.translation.to_array(),
            "rotation": p.transform.rotation.to_array(),
        })).collect::<Vec<_>>(),
        "missed": report.missed.iter().map(|e| e.to_bits()).collect::<Vec<_>>(),
        "align": align,
        "undoable": report.undoable,
    }))
}

/// `editor.slide_to_contact`.
fn slide_to_contact_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entities = selection_or_param(world, params)?;
    let direction = match params.get("direction").filter(|v| !v.is_null()) {
        Some(value) => {
            let parts: Option<Vec<f32>> = value
                .as_array()
                .filter(|a| a.len() == 3)
                .map(|a| a.iter().filter_map(Value::as_f64).map(|v| v as f32).collect());
            match parts.as_deref() {
                Some(&[x, y, z]) => Vec3::new(x, y, z),
                _ => {
                    return Err(refused(
                        "slide_bad_direction",
                        "`direction` must be [x, y, z] numbers",
                        "pass a nonzero world direction such as [1, 0, 0]",
                    ));
                }
            }
        }
        None => world
            .get_resource::<SlideDirection>()
            .map(|d| d.0)
            .ok_or_else(|| {
                refused(
                    "slide_bad_direction",
                    "no `direction` and no translate drag to take one from",
                    "pass a nonzero world direction such as [1, 0, 0]",
                )
            })?,
    };
    let max_distance = opt_f32(params, "max_distance")?.unwrap_or(SLIDE_MAX_DISTANCE);
    match slide_to_contact(world, &entities, direction, max_distance) {
        Ok(report) => Ok(json!({
            "moved": report.moved.iter().map(|(entity, transform)| json!({
                "entity": entity.to_bits(),
                "translation": transform.translation.to_array(),
            })).collect::<Vec<_>>(),
            "distance": report.distance,
            "direction": report.direction.to_array(),
            "contact": report.contact.to_bits(),
            "undoable": report.undoable,
        })),
        Err(SlideError::NoSelection) => Err(refused(
            "slide_no_selection",
            "nothing to slide: name `entities` or select some with a Transform",
            "editor.select",
        )),
        Err(SlideError::BadDirection) => Err(refused(
            "slide_bad_direction",
            "`direction` is zero or not finite",
            "pass a nonzero world direction such as [1, 0, 0]",
        )),
        Err(SlideError::NoContact) => Err(refused(
            "slide_no_contact",
            "no mesh or terrain along the direction within max_distance",
            "turn the direction toward a surface or raise max_distance; a collider with no mesh is not a surface",
        )),
    }
}

/// `editor.placement_options`.
fn placement_options_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut options = world
        .get_resource::<PlacementOptions>()
        .copied()
        .unwrap_or_default();
    if let Some(on) = params.get("align_to_normal").and_then(Value::as_bool) {
        options.align_to_normal = on;
    }
    if let Some(on) = params.get("vertex_snap").and_then(Value::as_bool) {
        options.vertex_snap = on;
    }
    if let Some(name) = params.get("vertex_mode").and_then(Value::as_str) {
        options.vertex_mode = VertexSnapMode::from_name(name).ok_or_else(|| {
            refused(
                "vertex_snap_mode_unknown",
                format!("unknown vertex snap mode `{name}`"),
                "use pivot or vertex",
            )
        })?;
    }
    if let Some(on) = params.get("vertex_colliders").and_then(Value::as_bool) {
        options.vertex_colliders = on;
    }
    // Surface snapping while dragging (ADR-7756).
    let mut surface = world.get_resource::<SurfaceSnap>().copied().unwrap_or_default();
    if let Some(offset) = params.get("surface_offset").filter(|v| !v.is_null()) {
        surface.offset = offset
            .as_f64()
            .map(|v| v as f32)
            .filter(|v| v.is_finite())
            .ok_or_else(|| RpcError::invalid_params("`surface_offset` must be a finite number of meters"))?;
    }
    if let Some(on) = params.get("surface_snap").and_then(Value::as_bool) {
        surface.enabled = on;
    }
    if let Some(on) = params.get("surface_align").and_then(Value::as_bool) {
        surface.align = on;
    }
    if let Some(on) = params.get("surface_rest").and_then(Value::as_bool) {
        surface.rest = on;
    }
    world.insert_resource(options);
    world.insert_resource(surface);
    Ok(json!({
        "align_to_normal": options.align_to_normal,
        "vertex_snap": options.vertex_snap,
        "vertex_mode": options.vertex_mode.name(),
        "vertex_colliders": options.vertex_colliders,
        "surface_snap": surface.enabled,
        "surface_align": surface.align,
        "surface_offset": surface.offset,
        "surface_rest": surface.rest,
    }))
}

/// The placement agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.vertex_snap",
                tool: "vertex_snap",
                description: "Vertex snap: casts a ray through a pane pixel with the entity's own meshes left out and takes the vertex of the hit triangle nearest the hit; with colliders, collision-shape outline vertices near the pixel compete and the one nearest the pixel on screen wins. In pivot mode the entity's pivot moves onto it, in vertex mode the entity's nearest vertex does (one undo step). snapped is false when there is no candidate.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: false,
                        description: "The entity to move. Default: the primary selection.",
                    },
                    ParamSchema {
                        name: "x",
                        kind: "number",
                        required: true,
                        description: "Pointer pixel x in the width×height pane.",
                    },
                    ParamSchema {
                        name: "y",
                        kind: "number",
                        required: true,
                        description: "Pointer pixel y.",
                    },
                    ParamSchema {
                        name: "apply",
                        kind: "boolean",
                        required: false,
                        description: "Move the entity (default true); false only reports the vertex.",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "pivot or vertex. Default: the placement option.",
                    },
                    ParamSchema {
                        name: "colliders",
                        kind: "boolean",
                        required: false,
                        description: "Include collision-shape outline vertices (within 18 px of the pixel as targets). Default: the placement option.",
                    },
                    ParamSchema {
                        name: "width",
                        kind: "number",
                        required: false,
                        description: "Pane width in pixels. Default 640.",
                    },
                    ParamSchema {
                        name: "height",
                        kind: "number",
                        required: false,
                        description: "Pane height in pixels. Default 480.",
                    },
                    ParamSchema {
                        name: "view",
                        kind: "string",
                        required: false,
                        description: "Pane camera: perspective (default), top, front or side.",
                    },
                ],
                result: "{ snapped, entity, mode, position?, source?, collider?, candidates?, vertex?, triangle?, target?, target_owner?, applied?, translation? }",
                mutating: true,
                permission: Permission::EditScene,
            },
            vertex_snap_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.surface_snap_stroke",
                tool: "surface_snap_stroke",
                description: "Replays a surface-snap drag along pane pixels, excluding the moving entity's subtree. Applies the final pose in one undo step.",
                params: &[
                    ParamSchema {
                        name: "points",
                        kind: "array",
                        required: true,
                        description: "Ordered pane pixels [[x, y], ...].",
                    },
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: false,
                        description: "Entity to move. Defaults to the primary selection.",
                    },
                    ParamSchema {
                        name: "align",
                        kind: "boolean",
                        required: false,
                        description: "Turn local up onto the hit normal. Defaults to the current surface-snap option.",
                    },
                    ParamSchema {
                        name: "offset",
                        kind: "number",
                        required: false,
                        description: "Distance along the surface normal in meters. Defaults to the current surface-snap option.",
                    },
                    ParamSchema {
                        name: "rest",
                        kind: "boolean",
                        required: false,
                        description: "Keep the height and turn the entity has on the surface below it, in place of align. Defaults to the current surface-snap option.",
                    },
                    ParamSchema {
                        name: "width",
                        kind: "number",
                        required: false,
                        description: "Pane width in pixels. Default 640.",
                    },
                    ParamSchema {
                        name: "height",
                        kind: "number",
                        required: false,
                        description: "Pane height in pixels. Default 480.",
                    },
                    ParamSchema {
                        name: "view",
                        kind: "string",
                        required: false,
                        description: "Pane camera. Default perspective.",
                    },
                ],
                result: "{ entity, hits: [{ entity, position, normal } | null], applied }",
                mutating: true,
                permission: Permission::EditScene,
            },
            surface_snap_stroke_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.drop_to_floor",
                tool: "drop_to_floor",
                description: "Moves entities straight down onto the first mesh or terrain below each, using their bounds and vertices, as one undo step. With align, each also turns its up onto the surface normal.",
                params: &[
                    ParamSchema {
                        name: "entities",
                        kind: "array",
                        required: false,
                        description: "Entity ids. Default: the selection.",
                    },
                    ParamSchema {
                        name: "align",
                        kind: "boolean",
                        required: false,
                        description: "Align up to the surface normal. Default: the placement option.",
                    },
                ],
                result: "{ placed: [{ entity, from, to, surface, normal, translation, rotation }], missed, align, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            drop_to_floor_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.slide_to_contact",
                tool: "slide_to_contact",
                description: "Moves entities together along a world direction until the first of their collision shapes (their mesh vertices when they have none) touches a mesh or terrain, as one undo step.",
                params: &[
                    ParamSchema {
                        name: "entities",
                        kind: "array",
                        required: false,
                        description: "Entity ids. Default: the selection.",
                    },
                    ParamSchema {
                        name: "direction",
                        kind: "array",
                        required: false,
                        description: "World direction [x, y, z]. Default: the last translate drag's direction.",
                    },
                    ParamSchema {
                        name: "max_distance",
                        kind: "number",
                        required: false,
                        description: "How far to look for a surface, meters. Default 1000.",
                    },
                ],
                result: "{ moved: [{ entity, translation }], distance, direction, contact, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            slide_to_contact_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.placement_options",
                tool: "placement_options",
                description: "Reads or sets the viewport's placement options: align drop-to-floor to the surface normal, vertex snap left on without holding its key, and surface snapping while dragging (with normal alignment and an offset along the normal).",
                params: &[
                    ParamSchema {
                        name: "align_to_normal",
                        kind: "boolean",
                        required: false,
                        description: "Drop-to-floor aligns to the surface normal.",
                    },
                    ParamSchema {
                        name: "vertex_snap",
                        kind: "boolean",
                        required: false,
                        description: "Vertex snap stays on while translating.",
                    },
                    ParamSchema {
                        name: "vertex_mode",
                        kind: "string",
                        required: false,
                        description: "Vertex snap mode: pivot (the pivot lands on the target vertex) or vertex (the selection's nearest vertex lands on it).",
                    },
                    ParamSchema {
                        name: "vertex_colliders",
                        kind: "boolean",
                        required: false,
                        description: "Vertex snap also uses collision-shape outline vertices, as targets and as moving points.",
                    },
                    ParamSchema {
                        name: "surface_snap",
                        kind: "boolean",
                        required: false,
                        description: "While translating, the pivot slides on the mesh or terrain under the pointer.",
                    },
                    ParamSchema {
                        name: "surface_align",
                        kind: "boolean",
                        required: false,
                        description: "Surface snap also turns the active entity's up onto the surface normal.",
                    },
                    ParamSchema {
                        name: "surface_offset",
                        kind: "number",
                        required: false,
                        description: "Surface snap lifts the pivot this many meters along the normal.",
                    },
                    ParamSchema {
                        name: "surface_rest",
                        kind: "boolean",
                        required: false,
                        description: "Surface snap keeps the height and turn the active entity has on the surface below it when the drag starts, in place of surface_align.",
                    },
                ],
                result: "{ align_to_normal, vertex_snap, vertex_mode, vertex_colliders, surface_snap, surface_align, surface_offset, surface_rest }",
                mutating: false,
                permission: Permission::Read,
            },
            placement_options_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    use std::sync::Arc;

    use regia_render::{CpuMesh, LabMaterial};
    use regia_scene::GlobalTransform;

    fn spawn_box(world: &mut World, half: [f32; 3], transform: Transform) -> Entity {
        let (vertices, indices) = regia_render::box_mesh(half);
        world
            .spawn((
                transform,
                GlobalTransform(transform.compute_affine()),
                MeshRenderer::new(
                    Arc::new(CpuMesh { vertices, indices }),
                    Arc::new(LabMaterial::default()),
                ),
            ))
            .id()
    }

    #[test]
    fn f10_surface_snap_stroke_picks_and_undoes_once() {
        let mut world = World::new();
        world.init_resource::<regia_app::Time>();
        let surface = spawn_box(&mut world, [2.0; 3], Transform::IDENTITY);
        let before = Transform::from_translation(Vec3::new(0.0, 0.0, 5.0));
        let moved = spawn_box(&mut world, [2.0; 3], before);
        let (view, size) = crate::handles::pane_view(&world, &json!({ "view": "front" })).expect("pane");
        let pixels = [-1.0, 0.0, 1.0].map(|x| {
            view.project(Vec3::new(x, 0.0, 2.0), size)
                .expect("projected")
                .to_array()
        });
        crate::agent_ext::install(&mut world);
        world
            .resource::<regia_ecs::reflect::AppTypeRegistry>()
            .write()
            .register::<Transform>();
        let call = |world: &mut World, method, params| {
            let regia_agent::LocalReply::Done(result) = regia_agent::call_local(world, method, params, None)
            else {
                panic!("{method} must reply in the request")
            };
            result.expect("agent reply succeeds")
        };
        let result = call(
            &mut world,
            "editor.surface_snap_stroke",
            json!({ "entity": moved.to_bits(), "view": "front", "points": pixels }),
        );
        assert_eq!(result["hits"].as_array().map(Vec::len), Some(3));
        assert_eq!(result["hits"][2]["entity"], json!(surface.to_bits()));
        assert!(
            world
                .get::<Transform>(moved)
                .expect("transform")
                .translation
                .abs_diff_eq(Vec3::new(1.0, 0.0, 2.0), 1e-4,)
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
        let assertion = call(
            &mut world,
            "play.expect",
            json!({ "assertions": [{ "condition": {
                "entity": moved.to_bits(), "component": "Transform", "path": "translation.z",
                "op": "gte", "value": 1.99
            } }] }),
        );
        assert_eq!(assertion["pass"], true, "{assertion}");
        let miss = call(
            &mut world,
            "editor.surface_snap_stroke",
            json!({ "entity": moved.to_bits(), "view": "front", "points": [[-1, 0], [0, -1]] }),
        );
        assert_eq!(miss["hits"], json!([null, null]));
        assert_eq!(miss["applied"], false);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
        assert_eq!(call(&mut world, "editor.undo", json!({}))["undone"], true);
        assert_eq!(world.get::<Transform>(moved), Some(&before));
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
        assert_eq!(call(&mut world, "editor.redo", json!({}))["redone"], true);
        assert!(
            world
                .get::<Transform>(moved)
                .expect("transform")
                .translation
                .abs_diff_eq(Vec3::new(1.0, 0.0, 2.0), 1e-4,)
        );
    }

    #[test]
    fn a_surface_snap_pose_sits_on_the_hit_lifted_and_optionally_aligned() {
        let normal = Quat::from_rotation_z(0.3) * Vec3::Y;
        let hit = SurfacePoint {
            position: Vec3::new(1.0, 2.0, 3.0),
            normal,
            entity: Entity::PLACEHOLDER,
        };
        let frame = Transform {
            translation: Vec3::new(9.0, 9.0, 9.0),
            rotation: Quat::from_rotation_y(0.5),
            scale: Vec3::splat(2.0),
        };
        let plain = surface_snap_pose(
            &frame,
            &hit,
            &SurfaceSnap {
                enabled: true,
                align: false,
                offset: 0.0,
                rest: false,
            },
        );
        assert_eq!(plain.translation, hit.position);
        assert_eq!(plain.rotation, frame.rotation);
        assert_eq!(plain.scale, frame.scale);
        let lifted = surface_snap_pose(
            &frame,
            &hit,
            &SurfaceSnap {
                enabled: true,
                align: true,
                offset: 0.5,
                rest: false,
            },
        );
        assert!((lifted.translation - (hit.position + normal * 0.5)).length() < 1e-6);
        assert!((lifted.rotation * Vec3::Y - normal).length() < 1e-5);
        // The turn is the shortest arc: the heading about the normal is kept.
        assert!((lifted.rotation * Vec3::Z).dot(frame.rotation * Vec3::Z) > 0.9);
    }

    #[test]
    fn a_surface_rest_pose_keeps_the_height_and_the_turn_against_the_normal() {
        let normal = Quat::from_rotation_x(0.4) * Vec3::Y;
        let hit = SurfacePoint {
            position: Vec3::new(1.0, 2.0, 3.0),
            normal,
            entity: Entity::PLACEHOLDER,
        };
        // A crate lying on its side, half a meter up.
        let frame = Transform {
            translation: Vec3::new(9.0, 0.5, 9.0),
            rotation: Quat::from_rotation_y(0.7) * Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            scale: Vec3::splat(2.0),
        };
        let rest = RestOffset {
            normal: Vec3::Y,
            height: 0.5,
        };
        let options = SurfaceSnap {
            enabled: true,
            align: true,
            offset: 0.25,
            rest: true,
        };
        let posed = surface_rest_pose(&frame, &rest, &hit, &options);
        assert!((posed.translation - (hit.position + normal * 0.75)).length() < 1e-6);
        // The side that was up is along the new normal: lying down stays lying down.
        let up = frame.rotation.inverse() * Vec3::Y;
        assert!((posed.rotation * up - normal).length() < 1e-5);
        assert_eq!(posed.scale, frame.scale);
        // Back on a surface like the first one it has the first pose.
        let level = SurfacePoint {
            position: Vec3::new(9.0, 0.0, 9.0),
            normal: Vec3::Y,
            ..hit
        };
        let options = SurfaceSnap {
            offset: 0.0,
            ..options
        };
        let back = surface_rest_pose(&frame, &rest, &level, &options);
        assert!(back.translation.abs_diff_eq(frame.translation, 1e-6));
        assert!(back.rotation.abs_diff_eq(frame.rotation, 1e-6));
    }

    #[test]
    fn the_triangle_vertex_nearest_the_hit_wins() {
        let mut world = World::new();
        let moved = Transform {
            translation: Vec3::new(10.0, 0.0, 0.0),
            ..Transform::IDENTITY
        };
        let target = spawn_box(&mut world, [1.0, 1.0, 1.0], moved);
        let hit = raycast_entity(
            &world,
            target,
            Vec3::new(10.9, 0.95, 5.0),
            Vec3::NEG_Z,
            FaceCull::None,
        )
        .unwrap();
        let (_, position) = nearest_triangle_vertex(&world, &hit).unwrap();
        assert_eq!(position, Vec3::new(11.0, 1.0, 1.0));
    }

    #[test]
    fn a_parent_moves_the_local_translation() {
        let mut world = World::new();
        let parent = world
            .spawn(Transform {
                translation: Vec3::new(1.0, 2.0, 3.0),
                rotation: Quat::IDENTITY,
                scale: Vec3::splat(2.0),
            })
            .id();
        let child = world.spawn((Transform::IDENTITY, ChildOf(parent))).id();
        assert_eq!(
            local_translation_for(&world, child, Vec3::new(3.0, 2.0, 3.0)),
            Some(Vec3::new(1.0, 0.0, 0.0))
        );
        world.entity_mut(parent).insert(Transform {
            scale: Vec3::ZERO,
            ..Transform::IDENTITY
        });
        assert_eq!(local_translation_for(&world, child, Vec3::ONE), None);
    }

    #[test]
    fn a_body_without_meshes_or_colliders_drops_its_pivot() {
        let mut world = World::new();
        spawn_box(
            &mut world,
            [5.0, 0.5, 5.0],
            Transform {
                translation: Vec3::new(0.0, -0.5, 0.0),
                ..Transform::IDENTITY
            },
        );
        let marker = world
            .spawn(Transform {
                translation: Vec3::new(0.5, 3.0, 0.5),
                ..Transform::IDENTITY
            })
            .id();
        let report = drop_to_floor(&mut world, &[marker], false);
        assert_eq!(report.placed.len(), 1);
        assert!(world.get::<Transform>(marker).unwrap().translation.y.abs() < 1e-3);
    }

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

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
        let regia_agent::LocalReply::Done(result) = regia_agent::call_local(world, method, params, None)
        else {
            panic!("{method} must reply in the request")
        };
        result.map_err(|error| {
            error
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                .map_or_else(|| error.message.clone(), str::to_owned)
        })
    }

    fn spawn_collider_box(world: &mut World, half: Vec3, transform: Transform) -> Entity {
        world
            .spawn((
                transform,
                GlobalTransform(transform.compute_affine()),
                regia_physics::Collider {
                    shape: regia_physics::ColliderShape::Box { half_extents: half },
                    ..regia_physics::Collider::default()
                },
            ))
            .id()
    }

    fn vec(value: &Value) -> Vec3 {
        let a: Vec<f32> = value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap() as f32)
            .collect();
        Vec3::new(a[0], a[1], a[2])
    }

    #[test]
    fn giz_12_vertex_to_vertex_lands_the_nearest_vertex_and_collider_vertices_are_targets() {
        let mut world = agent_world();
        spawn_box(&mut world, [1.0; 3], Transform::IDENTITY);
        let before = Transform::from_translation(Vec3::new(0.0, 0.0, 5.0));
        let moved = spawn_box(&mut world, [0.5; 3], before);
        let (view, size) = crate::handles::pane_view(&world, &json!({ "view": "front" })).unwrap();
        let px = view.project(Vec3::new(0.9, 0.9, 1.0), size).unwrap();

        // Pivot to vertex: the pivot lands on the corner; the hit triangle's three vertices are
        // the candidates.
        let pivot = call(
            &mut world,
            "editor.vertex_snap",
            json!({ "entity": moved.to_bits(), "view": "front", "x": px.x, "y": px.y, "apply": false, "mode": "pivot" }),
        )
        .unwrap();
        assert_eq!(pivot["mode"], "pivot");
        assert!(vec(&pivot["position"]).abs_diff_eq(Vec3::ONE, 1e-5), "{pivot}");
        assert!(
            vec(&pivot["source"]).abs_diff_eq(before.translation, 1e-5),
            "{pivot}"
        );
        assert_eq!(pivot["candidates"].as_array().map(Vec::len), Some(3), "{pivot}");
        assert_eq!(pivot["collider"], false);

        // Vertex to vertex: the moving box's corner nearest the target lands on it.
        let snapped = call(
            &mut world,
            "editor.vertex_snap",
            json!({ "entity": moved.to_bits(), "view": "front", "x": px.x, "y": px.y, "mode": "vertex" }),
        )
        .unwrap();
        assert!(
            vec(&snapped["source"]).abs_diff_eq(Vec3::new(0.5, 0.5, 4.5), 1e-5),
            "{snapped}"
        );
        let after = world.get::<Transform>(moved).unwrap().translation;
        assert!(after.abs_diff_eq(Vec3::new(0.5, 0.5, 1.5), 1e-4), "{after}");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
        assert_eq!(
            call(&mut world, "editor.undo", json!({})).unwrap()["undone"],
            true
        );
        assert_eq!(world.get::<Transform>(moved), Some(&before));

        // Collision-shape vertices: off the mesh, a collider corner a few pixels away is a target
        // only with the option on.
        let post = spawn_collider_box(
            &mut world,
            Vec3::splat(0.5),
            Transform::from_translation(Vec3::new(-3.0, 0.0, 0.0)),
        );
        let corner = Vec3::new(-2.5, 0.5, 0.5);
        let near = view.project(corner, size).unwrap() + Vec2::new(3.0, -2.0);
        let params = |colliders: bool| {
            json!({ "entity": moved.to_bits(), "view": "front", "x": near.x, "y": near.y, "apply": false,
                    "mode": "pivot", "colliders": colliders })
        };
        let off = call(&mut world, "editor.vertex_snap", params(false)).unwrap();
        assert_eq!(off["snapped"], false, "{off}");
        let on = call(&mut world, "editor.vertex_snap", params(true)).unwrap();
        assert_eq!(on["snapped"], true, "{on}");
        assert_eq!(on["collider"], true);
        assert_eq!(on["target"], json!(post.to_bits()));
        assert!(vec(&on["position"]).abs_diff_eq(corner, 1e-5), "{on}");
        assert!(on["candidates"].as_array().is_some_and(|c| !c.is_empty()));

        // The moving entity's own collider is a moving point in vertex mode, never a target.
        world.entity_mut(moved).insert(regia_physics::Collider {
            shape: regia_physics::ColliderShape::Box {
                half_extents: Vec3::splat(2.0),
            },
            ..regia_physics::Collider::default()
        });
        let points = snap_source_points(&world, &[moved], true);
        assert!(
            points
                .iter()
                .any(|p| p.abs_diff_eq(Vec3::new(2.0, 2.0, 7.0), 1e-5))
        );
        assert!(
            !snap_source_points(&world, &[moved], false)
                .iter()
                .any(|p| p.x > 1.0)
        );

        assert_eq!(
            call(
                &mut world,
                "editor.vertex_snap",
                json!({ "entity": moved.to_bits(), "x": 1, "y": 1, "mode": "edge" })
            ),
            Err("vertex_snap_mode_unknown".to_owned())
        );
        let options = call(
            &mut world,
            "editor.placement_options",
            json!({ "vertex_mode": "vertex", "vertex_colliders": true }),
        )
        .unwrap();
        assert_eq!(options["vertex_mode"], "vertex");
        assert_eq!(options["vertex_colliders"], true);
        let placement = *world.resource::<PlacementOptions>();
        assert_eq!(placement.vertex_mode, VertexSnapMode::VertexToVertex);
        // Settings stay off the undo stack.
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    }

    #[test]
    fn giz_12_vertex_to_vertex_is_the_same_move_with_a_pivot_offset() {
        let mut world = World::new();
        let moved = spawn_box(
            &mut world,
            [0.5; 3],
            Transform::from_translation(Vec3::new(0.0, 0.0, 5.0)),
        );
        let points = snap_source_points(&world, &[moved], false);
        assert_eq!(points.len(), 8, "split vertices merge to the eight corners");
        let target = Vec3::new(1.0, 1.0, 1.0);
        let landed = |pivot: Vec3| {
            let offsets: Vec<Vec3> = points.iter().map(|p| *p - pivot).collect();
            let offset = nearest_source_offset(&offsets, pivot, target).unwrap();
            // The gizmo pivot goes to target - offset; the entity moves by the same delta.
            (target - offset) - pivot
        };
        let plain = landed(Vec3::new(0.0, 0.0, 5.0));
        let offset = landed(Vec3::new(3.0, -2.0, 4.0));
        assert!(plain.abs_diff_eq(Vec3::new(0.5, 0.5, -3.5), 1e-5), "{plain}");
        assert!(plain.abs_diff_eq(offset, 1e-5), "{plain} vs {offset}");
        assert_eq!(
            VertexSnapMode::PivotToVertex.next(),
            VertexSnapMode::VertexToVertex
        );
        assert_eq!(
            VertexSnapMode::from_name("vertex"),
            Some(VertexSnapMode::VertexToVertex)
        );
    }

    #[test]
    fn giz_20_slide_to_contact_stops_at_the_wall_in_one_undo_step() {
        let mut world = agent_world();
        let wall = spawn_box(
            &mut world,
            [0.5, 2.0, 2.0],
            Transform::from_translation(Vec3::new(5.0, 0.0, 0.0)),
        );
        let before = Transform::from_translation(Vec3::ZERO);
        let moved = spawn_box(&mut world, [0.5; 3], before);
        let result = call(
            &mut world,
            "editor.slide_to_contact",
            json!({ "entities": [moved.to_bits()], "direction": [2, 0, 0] }),
        )
        .unwrap();
        assert!(
            (result["distance"].as_f64().unwrap() - 4.0).abs() < 1e-3,
            "{result}"
        );
        assert_eq!(result["contact"], json!(wall.to_bits()));
        assert_eq!(result["undoable"], true);
        let after = world.get::<Transform>(moved).unwrap().translation;
        assert!(after.abs_diff_eq(Vec3::new(4.0, 0.0, 0.0), 1e-3), "{after}");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
        assert_eq!(
            call(&mut world, "editor.undo", json!({})).unwrap()["undone"],
            true
        );
        assert_eq!(world.get::<Transform>(moved), Some(&before));
        assert_eq!(
            call(&mut world, "editor.redo", json!({})).unwrap()["redone"],
            true
        );
        assert!(
            world
                .get::<Transform>(moved)
                .unwrap()
                .translation
                .abs_diff_eq(Vec3::new(4.0, 0.0, 0.0), 1e-3)
        );

        // A collider leads the slide: a wider shape on the moving entity touches sooner.
        call(&mut world, "editor.undo", json!({})).unwrap();
        world.entity_mut(moved).insert(regia_physics::Collider {
            shape: regia_physics::ColliderShape::Box {
                half_extents: Vec3::new(1.5, 0.5, 0.5),
            },
            ..regia_physics::Collider::default()
        });
        // The palette path: the last drag's direction.
        world.insert_resource(Selection::default());
        world.resource_mut::<Selection>().select_only(&[moved]);
        world.insert_resource(SlideDirection(Vec3::X));
        let status = slide_selection(&mut world);
        assert_eq!(status, "Slid 3 m to contact");
        assert!(
            world
                .get::<Transform>(moved)
                .unwrap()
                .translation
                .abs_diff_eq(Vec3::new(3.0, 0.0, 0.0), 1e-3)
        );

        assert_eq!(
            call(
                &mut world,
                "editor.slide_to_contact",
                json!({ "entities": [moved.to_bits()], "direction": [0, 0, 0] })
            ),
            Err("slide_bad_direction".to_owned())
        );
        assert_eq!(
            call(
                &mut world,
                "editor.slide_to_contact",
                json!({ "entities": [moved.to_bits()], "direction": [-1, 0, 0], "max_distance": 50 })
            ),
            Err("slide_no_contact".to_owned())
        );
        assert_eq!(
            call(
                &mut world,
                "editor.slide_to_contact",
                json!({ "entities": [], "direction": [1, 0, 0] })
            ),
            Err("slide_no_selection".to_owned())
        );
    }
}
