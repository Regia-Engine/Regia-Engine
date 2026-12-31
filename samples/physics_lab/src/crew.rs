// SPDX-License-Identifier: MIT-0
//! A crew in simulated clothes: every member walks on the spot in a jacket and trousers cooked in memory
//! ([`crew_garment`]), one of them goes limp and falls, and the last one stands too far from the camera to be
//! worth simulating.
//!
//! The garment has two layers, trousers under a jacket. Their upper edges are pinned to the skinned pose; the
//! rest moves under the XPBD solver and rests on capsules ([`ClothBodyProxy`]) that follow the joints. The file
//! names no learned model, so no graphics card is needed. A garment with a trained model uses the same component:
//! set [`GarmentSource::model`] and [`GarmentSolverChoice::Auto`].
//!
//! [`build_crew`] makes the headless app, [`run_crew`] steps it and reports. Equal runs give equal digests.

use std::collections::BTreeMap;
use std::f32::consts::TAU;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use regia_animation::components::spawn_skeleton;
use regia_animation::demo_rig::{DemoGait, DemoRig, demo_humanoid, demo_in_place, demo_locomotion};
use regia_animation::{AnimationClip, AnimationPlugin, Animator, Skeleton};
use regia_app::prelude::*;
use regia_core::math::{Affine3A, Vec3, det};
use regia_ecs::ecs::message::Messages;
use regia_framework::cloth::garment::{ClothFallbackChanged, GarmentSim, GarmentState};
use regia_framework::cloth::{ClothBodyProxy, ClothBudget, ClothGluePlugin, ProxyShape};
use regia_framework::ragdoll::{Ragdoll, RagdollMode, RagdollPlugin, RagdollProfile};
use regia_framework::state_hash::fnv1a;
use regia_physics::cloth::asset::{MapData, MeshRef, SimMeshInput};
use regia_physics::cloth::garment::lod::{GarmentAsset, GarmentLayerMesh, GarmentMeshes};
use regia_physics::cloth::garment::{
    GARMENT_FORMAT_VERSION, GarmentCollision, GarmentError, GarmentLayerSource, GarmentSolverChoice,
    GarmentSource, LearnedClothParams, PatternRestKind, RestDihedralMode, default_xpbd_fallback,
};
use regia_physics::cloth::preview::GarmentLevel;
use regia_physics::{Collider, ColliderShape, PhysicsPlugin, RigidBody};
use regia_render::Camera;
use regia_scene::{GlobalTransform, ScenePlugin, Transform};

/// Vertices around every ring of the clothes.
const AROUND: u32 = 12;
/// The crew member that falls.
pub const FALLS: usize = 1;
/// Distance of the last crew member from the camera, meters: past the 60 m where simulation ends.
pub const FAR_AWAY: f32 = 80.0;

/// What to run.
#[derive(Clone, Debug, PartialEq)]
pub struct CrewConfig {
    /// Crew members, 3 or more.
    pub members: usize,
    /// Fixed 60 Hz steps.
    pub steps: u32,
    /// The step at which member [`FALLS`] goes limp.
    pub falls_at: u32,
    /// Most cloth particles all garments may simulate in one step; `None` keeps the engine's limit.
    pub particle_budget: Option<usize>,
}

impl Default for CrewConfig {
    fn default() -> Self {
        Self {
            members: 5,
            steps: 240,
            falls_at: 90,
            particle_budget: None,
        }
    }
}

/// Why the crew could not be made.
#[derive(Debug)]
pub enum CrewError {
    /// The demo skeleton or its clips are missing.
    Rig,
    /// The garment does not cook.
    Garment(GarmentError),
}

impl fmt::Display for CrewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rig => f.write_str("the demo humanoid has no walk clip"),
            Self::Garment(error) => write!(f, "the crew garment: {error}"),
        }
    }
}

impl std::error::Error for CrewError {}

impl From<GarmentError> for CrewError {
    fn from(error: GarmentError) -> Self {
        Self::Garment(error)
    }
}

/// What the run left one crew member's clothes in.
#[derive(Clone, Debug, PartialEq)]
pub struct MemberReport {
    /// What moves the garment.
    pub level: GarmentLevel,
    /// Why it is below the solver the garment asks for.
    pub reason: Option<&'static str>,
    /// The farthest any garment vertex ever was from the nearest joint of its wearer, meters.
    pub stray: f32,
    /// Path length of the garment vertices over the run, meters (mean).
    pub travel: f32,
    /// Height of the garment's highest vertex at the end, meters.
    pub top: f32,
    /// Steps the solver reset itself for a value that was not finite.
    pub faults: u64,
}

/// What the crew run saw.
#[derive(Clone, Debug, PartialEq)]
pub struct CrewReport {
    /// One entry per crew member, in the order they stand.
    pub members: Vec<MemberReport>,
    /// Every change of level: member, from, to and the reason.
    pub changes: Vec<(usize, GarmentLevel, GarmentLevel, &'static str)>,
    /// Covers the position of every garment vertex at the end.
    pub digest: u64,
}

/// The entities of the crew.
#[derive(Clone, Debug)]
pub struct CrewEntities {
    /// The character of every member.
    pub characters: Vec<Entity>,
    /// The garment of every member.
    pub garments: Vec<Entity>,
}

/// Adds a tube of `rows` rings around the vertical through `center`, top to bottom, to `mesh`. `ring` gives the
/// height, the two radii and the skinning of the ring a fraction down the tube.
fn tube(
    mesh: &mut SimMeshInput,
    center: Vec3,
    rows: u32,
    ring: impl Fn(f32) -> (f32, [f32; 2], [u16; 4], [f32; 4]),
) {
    let base = mesh.positions.len() as u32;
    for row in 0..rows {
        let (height, [wide, deep], joints, weights) = ring(row as f32 / (rows - 1) as f32);
        for column in 0..AROUND {
            let angle = TAU * column as f32 / AROUND as f32;
            mesh.positions.push(Vec3::new(
                center.x + wide * det::cos(angle),
                height,
                center.z + deep * det::sin(angle),
            ));
            mesh.joints.push(joints);
            mesh.weights.push(weights);
        }
    }
    for row in 0..rows - 1 {
        for column in 0..AROUND {
            let next = (column + 1) % AROUND;
            let at = |row: u32, column: u32| base + row * AROUND + column;
            mesh.triangles
                .push([at(row, column), at(row, next), at(row + 1, column)]);
            mesh.triangles
                .push([at(row, next), at(row + 1, next), at(row + 1, column)]);
        }
    }
}

/// Index of a joint of the demo skeleton.
fn joint(skeleton: &Skeleton, name: &str) -> Result<u16, CrewError> {
    skeleton
        .joint_names
        .iter()
        .position(|joint| joint == name)
        .and_then(|index| u16::try_from(index).ok())
        .ok_or(CrewError::Rig)
}

/// How much of a vertex at `height` follows the joint above a seam at `seam`, over 12 cm.
fn above(height: f32, seam: f32) -> f32 {
    ((height - seam) / 0.12 + 0.5).clamp(0.0, 1.0)
}

/// Two trouser legs, belt to ankle.
fn trousers(skeleton: &Skeleton) -> Result<SimMeshInput, CrewError> {
    let mut mesh = SimMeshInput::default();
    for (side, thigh, calf) in [
        (-0.1, "left_thigh", "left_calf"),
        (0.1, "right_thigh", "right_calf"),
    ] {
        let joints = [joint(skeleton, thigh)?, joint(skeleton, calf)?, 0, 0];
        tube(&mut mesh, Vec3::new(side, 0.0, 0.0), 9, |down| {
            let height = 0.92 - 0.8 * down;
            let upper = above(height, 0.52);
            (height, [0.09, 0.1], joints, [upper, 1.0 - upper, 0.0, 0.0])
        });
    }
    Ok(mesh)
}

/// A sleeveless jacket, shoulders to hips, wider at the hem.
fn jacket(skeleton: &Skeleton) -> Result<SimMeshInput, CrewError> {
    let mut mesh = SimMeshInput::default();
    let joints = [joint(skeleton, "chest")?, joint(skeleton, "hips")?, 0, 0];
    tube(&mut mesh, Vec3::ZERO, 8, |down| {
        let height = 1.42 - 0.6 * down;
        let upper = above(height, 1.15);
        let flare = 0.04 * down;
        (
            height,
            [0.23 + flare, 0.17 + flare],
            joints,
            [upper, 1.0 - upper, 0.0, 0.0],
        )
    });
    Ok(mesh)
}

/// A layer of the garment whose vertices `pinned` keep to the skinned pose.
fn layer(name: &str, layer_index: u8, pinned: impl Iterator<Item = u32>) -> GarmentLayerSource {
    GarmentLayerSource {
        name: name.to_owned(),
        layer_index,
        sim_mesh: MeshRef {
            source: "crew.glb".to_owned(),
            node: name.to_owned(),
        },
        render_mesh: None,
        layer_gap: 0.004,
        pattern_rest: PatternRestKind::RestMesh3d,
        rest_dihedrals: RestDihedralMode::FromRestMesh,
        maps: BTreeMap::from([(
            "pin".to_owned(),
            MapData::Sparse {
                default: 0.0,
                entries: pinned.map(|vertex| (vertex, 1.0)).collect(),
            },
        )]),
        attach_slack: 0.0,
        attach_damping: 0.0,
        joint_pins: Vec::new(),
    }
}

/// The clothes of the crew, cooked for the demo skeleton.
///
/// # Errors
/// [`CrewError`] when the skeleton is not the demo humanoid or the garment does not cook.
pub fn crew_garment(skeleton: &Skeleton) -> Result<GarmentAsset, CrewError> {
    let trousers = trousers(skeleton)?;
    let leg = trousers.positions.len() as u32 / 2;
    let source = GarmentSource {
        format_version: GARMENT_FORMAT_VERSION,
        name: "crew".to_owned(),
        skeleton: None,
        solver: GarmentSolverChoice::Xpbd,
        model: None,
        layers: vec![
            layer("trousers", 0, (0..AROUND).chain(leg..leg + AROUND)),
            layer("jacket", 1, 0..2 * AROUND),
        ],
        stitches: Vec::new(),
        tets: None,
        collision: GarmentCollision::default(),
        learned_params: LearnedClothParams::default(),
        xpbd_fallback: default_xpbd_fallback(),
        lods: Vec::new(),
    };
    let meshes = GarmentMeshes {
        layers: [trousers, jacket(skeleton)?]
            .map(|sim| GarmentLayerMesh { sim, render: None })
            .into(),
        ..GarmentMeshes::default()
    };
    Ok(GarmentAsset::cook(&source, &meshes, None)?)
}

/// The capsules the clothes rest on: joint, ends in the joint's space and radius.
fn body() -> [(&'static str, Vec3, Vec3, f32); 6] {
    let down = |from: f32, to: f32| (Vec3::new(0.0, -from, 0.0), Vec3::new(0.0, -to, 0.0));
    let (thigh_a, thigh_b) = down(0.1, 0.42);
    let (calf_a, calf_b) = down(0.02, 0.4);
    let across = Vec3::new(0.07, 0.0, 0.0);
    [
        ("chest", -across, across, 0.13),
        ("spine", -across, across, 0.12),
        ("left_thigh", thigh_a, thigh_b, 0.065),
        ("right_thigh", thigh_a, thigh_b, 0.065),
        ("left_calf", calf_a, calf_b, 0.055),
        ("right_calf", calf_a, calf_b, 0.055),
    ]
}

/// The demo humanoid and its walk on the spot.
fn walker() -> Result<(Arc<Skeleton>, AnimationClip), CrewError> {
    let skeleton = demo_humanoid(&DemoRig::default()).ok_or(CrewError::Rig)?;
    let walk = demo_locomotion(&skeleton, &DemoGait::standard())
        .into_iter()
        .find(|clip| clip.name == "walk")
        .ok_or(CrewError::Rig)?;
    Ok((Arc::new(skeleton), demo_in_place(&walk)))
}

/// Builds the headless app with the crew in a row in front of the camera, the last member [`FAR_AWAY`].
///
/// # Errors
/// [`CrewError`] when the demo character or its garment cannot be made.
pub fn build_crew(config: &CrewConfig) -> Result<(App, CrewEntities), CrewError> {
    build_crew_with(config, |_| {})
}

/// [`build_crew`] with `prepare` run on the new app first (an agent test adds its plugins there).
///
/// # Errors
/// As [`build_crew`].
pub fn build_crew_with(
    config: &CrewConfig,
    prepare: impl FnOnce(&mut App),
) -> Result<(App, CrewEntities), CrewError> {
    let (skeleton, walk) = walker()?;
    let clothes = Arc::new(crew_garment(&skeleton)?);

    let mut app = App::new();
    prepare(&mut app);
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )))
    .insert_resource(fixed)
    .add_plugins((ScenePlugin, PhysicsPlugin))
    .add_plugins((AnimationPlugin, RagdollPlugin, ClothGluePlugin));
    if let Some(max_particles_per_step) = config.particle_budget {
        app.insert_resource(ClothBudget {
            max_particles_per_step,
        });
    }

    let world = app.world_mut();
    world.spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(100.0, 0.5, 100.0),
            },
            ..Collider::default()
        },
    ));
    let eye = Vec3::new(0.0, 1.6, 0.0);
    world.spawn((
        Camera::default(),
        Transform::from_translation(eye),
        GlobalTransform(Affine3A::from_translation(eye)),
    ));

    let mut crew = CrewEntities {
        characters: Vec::new(),
        garments: Vec::new(),
    };
    for member in 0..config.members {
        let away = if member + 1 == config.members {
            FAR_AWAY
        } else {
            3.0 + 2.0 * member as f32
        };
        let binding = spawn_skeleton(world, Arc::clone(&skeleton));
        let joints = binding.joints.clone();
        for (name, a, b, radius) in body() {
            let Some(on) = binding.joint_entity(name) else {
                return Err(CrewError::Rig);
            };
            world.spawn((
                Name::new(format!("crew-{member}-{name}")),
                ClothBodyProxy {
                    name: name.to_owned(),
                    shape: ProxyShape::Capsule { a, b, radius },
                    friction: 0.4,
                },
                Transform::IDENTITY,
                ChildOf(on),
            ));
        }
        let character = world
            .spawn((
                Name::new(format!("crew-{member}")),
                Transform::from_translation(Vec3::new(0.0, 0.0, -away)),
                binding,
                Animator::single(walk.clone(), true),
                Ragdoll::new(RagdollProfile::humanoid(&skeleton, 70.0)),
            ))
            .id();
        // The joints hang under each other and the root under the character, as in an imported scene.
        for (joint, parent) in joints.iter().zip(&skeleton.parents) {
            let under = parent
                .and_then(|parent| joints.get(parent as usize).copied())
                .unwrap_or(character);
            world.entity_mut(*joint).insert(ChildOf(under));
        }
        let mut sim = GarmentSim::new(Arc::clone(&clothes));
        sim.skinned_mesh = Some(character);
        let garment = world
            .spawn((
                Name::new(format!("crew-{member}-clothes")),
                sim,
                Transform::IDENTITY,
            ))
            .id();
        crew.characters.push(character);
        crew.garments.push(garment);
    }
    Ok((app, crew))
}

/// World positions of the garment on `entity` after the last fixed step.
fn worn(app: &App, entity: Entity) -> Vec<Vec3> {
    app.world()
        .get::<GarmentState>(entity)
        .map(|state| state.output().iter().map(|vertex| vertex.position).collect())
        .unwrap_or_default()
}

/// The largest distance of `points` to the nearest joint of `character`.
fn stray(app: &App, character: Entity, points: &[Vec3]) -> f32 {
    let Some(mesh) = app.world().get::<regia_animation::SkinnedMesh>(character) else {
        return f32::INFINITY;
    };
    let joints: Vec<Vec3> = mesh
        .joints
        .iter()
        .filter_map(|joint| app.world().get::<GlobalTransform>(*joint))
        .map(|world| world.0.translation.into())
        .collect();
    points
        .iter()
        .map(|point| {
            joints
                .iter()
                .map(|joint| joint.distance(*point))
                .fold(f32::INFINITY, f32::min)
        })
        .fold(0.0, f32::max)
}

/// Steps the crew `config.steps` times and reports.
///
/// # Errors
/// As [`build_crew`].
pub fn run_crew(config: &CrewConfig) -> Result<CrewReport, CrewError> {
    let (mut app, crew) = build_crew(config)?;
    let mut changes = Vec::new();
    let mut strays = vec![0.0_f32; crew.garments.len()];
    let mut travel = vec![0.0_f32; crew.garments.len()];
    let mut last: Vec<Vec<Vec3>> = vec![Vec::new(); crew.garments.len()];
    for step in 0..config.steps {
        if step == config.falls_at
            && let Some(mut ragdoll) = crew
                .characters
                .get(FALLS)
                .and_then(|character| app.world_mut().get_mut::<Ragdoll>(*character))
        {
            ragdoll.mode = RagdollMode::Limp;
        }
        app.update();
        let new: Vec<ClothFallbackChanged> = app
            .world_mut()
            .resource_mut::<Messages<ClothFallbackChanged>>()
            .drain()
            .collect();
        for change in new {
            if let Some(member) = crew.garments.iter().position(|e| *e == change.entity) {
                changes.push((member, change.from, change.to, change.reason));
            }
        }
        for (member, garment) in crew.garments.iter().enumerate() {
            let points = worn(&app, *garment);
            strays[member] = strays[member].max(stray(&app, crew.characters[member], &points));
            if last[member].len() == points.len() && !points.is_empty() {
                let moved: f32 = points
                    .iter()
                    .zip(&last[member])
                    .map(|(a, b)| a.distance(*b))
                    .sum();
                travel[member] += moved / points.len() as f32;
            }
            last[member] = points;
        }
    }

    let mut bytes = Vec::new();
    let mut members = Vec::with_capacity(crew.garments.len());
    for (member, garment) in crew.garments.iter().enumerate() {
        let Some(state) = app.world().get::<GarmentState>(*garment) else {
            continue;
        };
        for position in &last[member] {
            for value in position.to_array() {
                bytes.extend_from_slice(&value.to_bits().to_le_bytes());
            }
        }
        members.push(MemberReport {
            level: state.level(),
            reason: state.fallback_reason(),
            stray: strays[member],
            travel: travel[member],
            top: last[member]
                .iter()
                .map(|position| position.y)
                .fold(f32::NEG_INFINITY, f32::max),
            faults: state.faults(),
        });
    }
    Ok(CrewReport {
        members,
        changes,
        digest: fnv1a(&bytes),
    })
}
