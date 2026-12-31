// SPDX-License-Identifier: MPL-2.0
//! Garments on characters (spec 55 §§ 11.6, 11.7): the physics digest never sees them, the fallback chain steps
//! down for every reason and leaves its neighbors alone, a teleport carries the garment without motion, a garment
//! follows every ragdoll mode, and a preview outside the world gives the same positions as the component. The
//! learned solver runs on its CPU reference. Fixed steps only, no wall clock.
#![cfg(feature = "client")]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use regia_animation::components::spawn_skeleton;
use regia_animation::pose::translated;
use regia_animation::{AnimationClip, AnimationPlugin, Animator, Skeleton, SkinnedMesh};
use regia_app::prelude::*;
use regia_core::math::{Affine3A, Isometry, Quat, Vec3};
use regia_framework::cloth::garment::level::{
    CHARACTER_CAP, DEVICE_UNSUPPORTED, DISTANCE, GPU_BUDGET, OUTSIDE_MODEL_DOMAIN,
};
use regia_framework::cloth::garment::{
    ClothFallbackChanged, GarmentSim, GarmentState, LearnedClothBackend, LearnedClothBudget,
};
use regia_framework::cloth::{ClothGluePlugin, ClothTeleported};
use regia_framework::ragdoll::{
    Ragdoll, RagdollBodies, RagdollBone, RagdollMode, RagdollPlugin, RagdollProfile, RagdollShape,
};
use regia_physics::cloth::asset::{MapData, MeshRef, SimMeshInput};
use regia_physics::cloth::fabric_by_name;
use regia_physics::cloth::garment::build::{BodyPose, ModelDomain};
use regia_physics::cloth::garment::learned_drive::LearnedDevice;
use regia_physics::cloth::garment::lod::{GarmentAsset, GarmentLayerMesh, GarmentMeshes};
use regia_physics::cloth::garment::{
    GARMENT_FORMAT_VERSION, GarmentCollision, GarmentLayerSource, GarmentSolverChoice, GarmentSource,
    LearnedClothParams, ModelRef, PatternRestKind, RestDihedralMode, default_xpbd_fallback,
};
use regia_physics::cloth::learned::weights::ClothNetWeights;
use regia_physics::cloth::preview::{ClothPreview, GarmentLevel, PreviewBody};
use regia_physics::{Collider, ColliderShape, PhysicsPose, PhysicsWorld, RigidBody, Teleport};
use regia_render::Camera;
use regia_scene::{GlobalTransform, Transform};

const HZ: f64 = 62.5;
const DT: f32 = 1.0 / 62.5;
const MODEL: &str = "models/test.clothnet.bin";

/// The trained model the test garment names.
fn model_ref() -> ModelRef {
    ModelRef {
        path: MODEL.to_owned(),
        blake3: "0".repeat(64),
    }
}
/// Vertices per side of the test cape.
const SIDE: u32 = 4;

/// Weights that never move the cloth: every output of the network is zero.
fn still_weights() -> Arc<ClothNetWeights> {
    let seeded = ClothNetWeights::seeded_random(1);
    let zeros = vec![0.0; seeded.parameter_count()];
    Arc::new(ClothNetWeights::new(zeros, seeded.meta().clone()).expect("weights of the right size"))
}

/// A cape of [`SIDE`] by [`SIDE`] vertices behind the back, its upper edge at `top`, skinned to `joint`.
fn cape_mesh(top: f32, joint: u16) -> SimMeshInput {
    let mut mesh = SimMeshInput::default();
    let step = 0.3 / (SIDE - 1) as f32;
    for row in 0..SIDE {
        for column in 0..SIDE {
            mesh.positions.push(Vec3::new(
                column as f32 * step - 0.15,
                top - row as f32 * step,
                0.3,
            ));
        }
    }
    for row in 0..SIDE - 1 {
        for column in 0..SIDE - 1 {
            let at = row * SIDE + column;
            mesh.triangles.push([at, at + SIDE, at + 1]);
            mesh.triangles.push([at + 1, at + SIDE, at + SIDE + 1]);
        }
    }
    let vertices = mesh.positions.len();
    mesh.joints = vec![[joint, 0, 0, 0]; vertices];
    mesh.weights = vec![[1.0, 0.0, 0.0, 0.0]; vertices];
    mesh
}

/// A one-layer garment whose upper edge is pinned to the skinned pose. Gravity is off on the learned solver, so
/// that with [`still_weights`] it stays where it is.
fn cape_source(gravity: f32) -> GarmentSource {
    GarmentSource {
        format_version: GARMENT_FORMAT_VERSION,
        name: "cape".to_owned(),
        skeleton: None,
        solver: GarmentSolverChoice::Auto,
        model: Some(model_ref()),
        layers: vec![GarmentLayerSource {
            name: "cape".to_owned(),
            layer_index: 0,
            sim_mesh: MeshRef {
                source: "cape.glb".to_owned(),
                node: "Cape".to_owned(),
            },
            render_mesh: None,
            layer_gap: 0.004,
            pattern_rest: PatternRestKind::RestMesh3d,
            rest_dihedrals: RestDihedralMode::Flat,
            maps: BTreeMap::from([(
                "pin".to_owned(),
                MapData::Sparse {
                    default: 0.0,
                    entries: (0..SIDE).map(|vertex| (vertex, 1.0)).collect(),
                },
            )]),
            attach_slack: 0.0,
            attach_damping: 0.0,
            joint_pins: Vec::new(),
        }],
        stitches: Vec::new(),
        tets: None,
        collision: GarmentCollision::default(),
        learned_params: LearnedClothParams {
            dt: DT,
            substeps: 1,
            iterations: 2,
            min_iterations: 1,
            gravity_scale: gravity,
            ..LearnedClothParams::default()
        },
        xpbd_fallback: default_xpbd_fallback(),
        lods: Vec::new(),
    }
}

fn cook(source: &GarmentSource, mesh: SimMeshInput) -> Arc<GarmentAsset> {
    let meshes = GarmentMeshes {
        layers: vec![GarmentLayerMesh {
            sim: mesh,
            render: None,
        }],
        ..GarmentMeshes::default()
    };
    Arc::new(GarmentAsset::cook(source, &meshes, None).expect("the cape cooks"))
}

/// A cape without a skeleton, hanging from its entity.
fn banner(gravity: f32) -> Arc<GarmentAsset> {
    let mut mesh = cape_mesh(0.0, 0);
    mesh.joints.clear();
    mesh.weights.clear();
    cook(&cape_source(gravity), mesh)
}

fn app(rigid: bool) -> App {
    let mut app = App::new();
    let mut fixed = FixedTime::default();
    fixed.hz = HZ;
    app.add_plugins(MinimalPlugins)
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / HZ,
        )))
        .insert_resource(fixed);
    if rigid {
        // The scene plugin propagates transforms: the tests read a joint's place in the world.
        app.add_plugins((regia_scene::ScenePlugin, regia_physics::PhysicsPlugin))
            .add_plugins((AnimationPlugin, RagdollPlugin));
    }
    app.add_plugins(ClothGluePlugin);
    app
}

/// Puts the learned solver on the CPU reference with `weights`.
fn with_model(app: &mut App, weights: Arc<ClothNetWeights>) {
    let mut backend = app.world_mut().resource_mut::<LearnedClothBackend>();
    backend.set_device(Some(LearnedDevice::Reference));
    backend.insert_model(&model_ref(), weights);
    backend.ms_per_iteration = Some(0.1);
}

/// Every fallback message of `frames` updates.
fn run(app: &mut App, frames: usize) -> Vec<ClothFallbackChanged> {
    let mut seen = Vec::new();
    for _ in 0..frames {
        app.update();
        seen.extend(
            app.world_mut()
                .resource_mut::<Messages<ClothFallbackChanged>>()
                .drain(),
        );
    }
    seen
}

fn at(position: Vec3) -> (Transform, GlobalTransform) {
    (
        Transform::from_translation(position),
        GlobalTransform(Affine3A::from_translation(position)),
    )
}

fn hang(app: &mut App, asset: &Arc<GarmentAsset>, position: Vec3) -> Entity {
    app.world_mut()
        .spawn((GarmentSim::new(Arc::clone(asset)), at(position)))
        .id()
}

fn look_from(app: &mut App, position: Vec3) -> Entity {
    app.world_mut().spawn((Camera::default(), at(position))).id()
}

fn place(app: &mut App, entity: Entity, position: Vec3) {
    app.world_mut().entity_mut(entity).insert(at(position));
}

fn state(app: &App, entity: Entity) -> &GarmentState {
    app.world().get::<GarmentState>(entity).expect("garment state")
}

fn positions(app: &App, entity: Entity) -> Vec<Vec3> {
    state(app, entity)
        .output()
        .iter()
        .map(|vertex| vertex.position)
        .collect()
}

fn sim(app: &mut App, entity: Entity) -> Mut<'_, GarmentSim> {
    app.world_mut().get_mut::<GarmentSim>(entity).expect("garment")
}

/// `(entity, from, to, reason)` of every message.
fn moves(changes: &[ClothFallbackChanged]) -> Vec<(Entity, GarmentLevel, GarmentLevel, &'static str)> {
    changes
        .iter()
        .map(|c| (c.entity, c.from, c.to, c.reason))
        .collect()
}

// -------------------------------------------------------------------------------------------------------------
// The fallback chain
// -------------------------------------------------------------------------------------------------------------

#[test]
fn garment_fallback_chain_distance_steps_down_with_hysteresis() {
    let mut app = app(false);
    with_model(&mut app, still_weights());
    let asset = banner(0.0);
    let camera = look_from(&mut app, Vec3::ZERO);
    let near = hang(&mut app, &asset, Vec3::new(0.0, 0.0, -2.0));
    let far = hang(&mut app, &asset, Vec3::new(0.0, 0.0, -10.0));
    run(&mut app, 3);
    assert_eq!(state(&app, near).level(), GarmentLevel::LearnedGpu);
    assert_eq!(state(&app, far).level(), GarmentLevel::LearnedGpu);

    // 15 m is the limit; inside the tenth past it nothing changes.
    place(&mut app, far, Vec3::new(0.0, 0.0, -16.0));
    assert!(run(&mut app, 3).is_empty());
    place(&mut app, far, Vec3::new(0.0, 0.0, -17.0));
    assert_eq!(
        moves(&run(&mut app, 3)),
        [(far, GarmentLevel::LearnedGpu, GarmentLevel::XpbdLod, DISTANCE)]
    );
    assert_eq!(state(&app, far).fallback_reason(), Some(DISTANCE));
    place(&mut app, far, Vec3::new(0.0, 0.0, -14.5));
    assert!(run(&mut app, 3).is_empty(), "back only a tenth inside the limit");

    // Past the last distance the garment follows its pose.
    place(&mut app, far, Vec3::new(0.0, 0.0, -80.0));
    assert_eq!(
        moves(&run(&mut app, 3)),
        [(far, GarmentLevel::XpbdLod, GarmentLevel::Skinned, DISTANCE)]
    );
    place(&mut app, far, Vec3::new(0.0, 0.0, -5.0));
    run(&mut app, 3);
    assert_eq!(state(&app, far).level(), GarmentLevel::LearnedGpu);
    assert_eq!(state(&app, far).fallback_reason(), None);
    assert_eq!(state(&app, near).level(), GarmentLevel::LearnedGpu);
    assert!(app.world_mut().despawn(camera));
}

#[test]
fn garment_fallback_chain_cap_keeps_the_nearest_characters() {
    let mut app = app(false);
    with_model(&mut app, still_weights());
    let asset = banner(0.0);
    look_from(&mut app, Vec3::ZERO);
    let garments = [3.0, 1.0, 2.0].map(|z| hang(&mut app, &asset, Vec3::new(0.0, 0.0, -z)));
    run(&mut app, 3);
    app.world_mut()
        .resource_mut::<LearnedClothBudget>()
        .max_learned_characters = 2;
    assert_eq!(
        moves(&run(&mut app, 3)),
        [(
            garments[0],
            GarmentLevel::LearnedGpu,
            GarmentLevel::XpbdLod,
            CHARACTER_CAP
        )]
    );
    assert_eq!(
        garments.map(|garment| state(&app, garment).level()),
        [
            GarmentLevel::XpbdLod,
            GarmentLevel::LearnedGpu,
            GarmentLevel::LearnedGpu
        ]
    );
}

#[test]
fn garment_fallback_chain_budget_demotes_the_farthest_first() {
    let mut app = app(false);
    with_model(&mut app, still_weights());
    let asset = banner(0.0);
    look_from(&mut app, Vec3::ZERO);
    let near = hang(&mut app, &asset, Vec3::new(0.0, 0.0, -1.0));
    let far = hang(&mut app, &asset, Vec3::new(0.0, 0.0, -4.0));
    run(&mut app, 3);
    // Two garments at one iteration each still need more than this.
    app.world_mut()
        .resource_mut::<LearnedClothBackend>()
        .ms_per_iteration = Some(1.5);
    let changes = run(&mut app, 90);
    assert_eq!(
        moves(&changes),
        [(far, GarmentLevel::LearnedGpu, GarmentLevel::XpbdLod, GPU_BUDGET)]
    );
    assert_eq!(state(&app, near).level(), GarmentLevel::LearnedGpu);

    // A budget of zero turns the learned solver off.
    app.world_mut().resource_mut::<LearnedClothBudget>().max_gpu_ms = 0.0;
    run(&mut app, 90);
    assert_eq!(state(&app, near).level(), GarmentLevel::XpbdLod);
    assert_eq!(state(&app, near).fallback_reason(), Some(GPU_BUDGET));
}

#[test]
fn garment_fallback_chain_capability_off_runs_xpbd() {
    // No device at all.
    let mut app = app(false);
    let garment = hang(&mut app, &banner(1.0), Vec3::ZERO);
    let changes = run(&mut app, 5);
    assert_eq!(state(&app, garment).level(), GarmentLevel::XpbdLod);
    assert_eq!(state(&app, garment).fallback_reason(), Some(DEVICE_UNSUPPORTED));
    assert!(state(&app, garment).steps() >= 3, "XPBD steps it");
    assert_eq!(
        moves(&changes),
        [(
            garment,
            GarmentLevel::LearnedGpu,
            GarmentLevel::XpbdLod,
            DEVICE_UNSUPPORTED
        )]
    );
}

#[test]
fn garment_fallback_chain_fault_leaves_the_sibling_alone() {
    let mut app = app(false);
    with_model(&mut app, still_weights());
    let asset = banner(0.0);
    let broken = hang(&mut app, &asset, Vec3::ZERO);
    let sibling = hang(&mut app, &asset, Vec3::X);
    run(&mut app, 3);
    let before = positions(&app, sibling);
    app.world_mut()
        .get_mut::<GarmentState>(broken)
        .expect("state")
        .inject_fault()
        .expect("runs on the learned solver");
    let changes = run(&mut app, 4);
    assert_eq!(changes.len(), 1, "one message for one fault: {changes:?}");
    assert_eq!(
        (changes[0].entity, changes[0].from, changes[0].to),
        (broken, GarmentLevel::LearnedGpu, GarmentLevel::XpbdLod)
    );
    assert_eq!(state(&app, broken).faults(), 1);
    assert_eq!(state(&app, sibling).level(), GarmentLevel::LearnedGpu);
    assert_eq!(state(&app, sibling).faults(), 0);
    assert_eq!(positions(&app, sibling), before, "the sibling did not move");
    assert!(positions(&app, broken).iter().all(|p| p.is_finite()));

    // It stays down until it is reset.
    assert!(run(&mut app, 60).is_empty());
    app.world_mut()
        .get_mut::<GarmentState>(broken)
        .expect("state")
        .request_reset();
    run(&mut app, 3);
    assert_eq!(state(&app, broken).level(), GarmentLevel::LearnedGpu);
}

#[test]
fn garment_fallback_chain_outside_the_domain_runs_xpbd_unless_asked_by_name() {
    let mut app = app(false);
    with_model(&mut app, still_weights());
    app.world_mut().resource_mut::<LearnedClothBackend>().domain = ModelDomain {
        attach_stiffness: [0.0, 1.0],
        ..ModelDomain::default()
    };
    // The cape is held by its pins only, so what counts is the value the solver would run with.
    let mut source = cape_source(0.0);
    source.layers[0].maps.insert(
        "attach".to_owned(),
        MapData::Sparse {
            default: 0.5,
            entries: Vec::new(),
        },
    );
    let mut mesh = cape_mesh(0.0, 0);
    mesh.joints.clear();
    mesh.weights.clear();
    let garment = hang(&mut app, &cook(&source, mesh), Vec3::ZERO);
    run(&mut app, 3);
    assert_eq!(state(&app, garment).level(), GarmentLevel::XpbdLod);
    assert_eq!(state(&app, garment).fallback_reason(), Some(OUTSIDE_MODEL_DOMAIN));
    // A solver built again for the same garment is outside the range as before.
    sim(&mut app, garment).dat = Some(true);
    run(&mut app, 3);
    assert_eq!(state(&app, garment).level(), GarmentLevel::XpbdLod);
    assert_eq!(state(&app, garment).fallback_reason(), Some(OUTSIDE_MODEL_DOMAIN));
    sim(&mut app, garment).solver = Some(GarmentSolverChoice::LearnedGpu);
    run(&mut app, 3);
    assert_eq!(state(&app, garment).level(), GarmentLevel::LearnedGpu);
}

// -------------------------------------------------------------------------------------------------------------
// Teleports
// -------------------------------------------------------------------------------------------------------------

#[test]
fn garment_teleport_snaps_and_settles() {
    for learned in [false, true] {
        let mut app = app(false);
        if learned {
            with_model(&mut app, still_weights());
        }
        let garment = hang(&mut app, &banner(1.0), Vec3::ZERO);
        run(&mut app, 30);
        let rest = {
            // The pose is the rest mesh at the entity.
            let mesh = cape_mesh(0.0, 0);
            move |to: Vec3| mesh.positions.iter().map(|p| *p + to).collect::<Vec<_>>()
        };

        // A short jump with the marker: the garment is in its pose the same frame, without stretch.
        let to = Vec3::new(1.0, 0.0, 0.5);
        place(&mut app, garment, to);
        app.world_mut().entity_mut(garment).insert(Teleport);
        run(&mut app, 1);
        for (got, want) in positions(&app, garment).iter().zip(rest(to)) {
            assert!(
                got.distance(want) < 1e-4,
                "learned {learned}: {got} is not at {want}"
            );
        }

        // A jump farther than `teleport_distance` needs no marker.
        app.world_mut().entity_mut(garment).remove::<Teleport>();
        run(&mut app, 30);
        app.world_mut()
            .resource_mut::<Messages<ClothTeleported>>()
            .clear();
        let to = Vec3::new(50.0, 0.0, 0.0);
        place(&mut app, garment, to);
        run(&mut app, 1);
        assert_eq!(app.world().resource::<Messages<ClothTeleported>>().len(), 1);
        run(&mut app, 60);
        for (got, want) in positions(&app, garment).iter().zip(rest(to)) {
            assert!(got.distance(want) < 0.35, "learned {learned}: {got} left {want}");
        }
        assert_eq!(state(&app, garment).faults(), 0);
    }
}

// -------------------------------------------------------------------------------------------------------------
// Characters
// -------------------------------------------------------------------------------------------------------------

fn torso_skeleton() -> Skeleton {
    Skeleton::from_local_bind(
        ["pelvis", "spine", "head"].map(str::to_owned).to_vec(),
        vec![None, Some(0), Some(1)],
        vec![
            translated(Vec3::new(0.0, 0.95, 0.0)),
            translated(Vec3::new(0.0, 0.2, 0.0)),
            translated(Vec3::new(0.0, 0.4, 0.0)),
        ],
    )
    .expect("a valid skeleton")
}

fn torso_profile() -> RagdollProfile {
    let bone = |joint: &str, mass| RagdollBone {
        joint: joint.into(),
        radius: 0.1,
        mass,
        length: None,
        limits: None,
        shape: RagdollShape::Capsule,
    };
    RagdollProfile {
        bones: vec![bone("pelvis", 10.0), bone("spine", 20.0)],
        ..RagdollProfile::default()
    }
}

/// A character with a ragdoll half a meter above a floor, wearing a cape on its spine when `asset` is given.
fn dressed(app: &mut App, asset: Option<&Arc<GarmentAsset>>) -> (Entity, Option<Entity>) {
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(20.0, 0.5, 20.0),
            },
            ..Collider::default()
        },
    ));
    let binding = spawn_skeleton(app.world_mut(), Arc::new(torso_skeleton()));
    let joints = binding.joints.clone();
    let rig = app
        .world_mut()
        .spawn((
            Transform {
                translation: Vec3::new(0.0, 0.5, 0.0),
                rotation: Quat::from_rotation_z(0.3),
                scale: Vec3::ONE,
            },
            binding,
            Animator::single(AnimationClip::empty("idle", 1.0), true),
            Ragdoll::new(torso_profile()),
        ))
        .id();
    // The joints of an imported character hang under each other, the first one under the rig.
    let mut parent = rig;
    for joint in joints {
        app.world_mut().entity_mut(joint).insert(ChildOf(parent));
        parent = joint;
    }
    let garment = asset.map(|asset| {
        let mut sim = GarmentSim::new(Arc::clone(asset));
        sim.skinned_mesh = Some(rig);
        app.world_mut().spawn((sim, Transform::default())).id()
    });
    (rig, garment)
}

fn set_mode(app: &mut App, rig: Entity, mode: RagdollMode) {
    app.world_mut().get_mut::<Ragdoll>(rig).expect("ragdoll").mode = mode;
}

/// Where the pinned edge of the cape belongs for the pose the spine has now.
fn pinned_edge(spine: Affine3A) -> Vec<Vec3> {
    let inverse_bind = Affine3A::from_mat4(torso_skeleton().inverse_bind_matrices[1]);
    cape_mesh(1.45, 1).positions[..SIDE as usize]
        .iter()
        .map(|p| (spine * inverse_bind).transform_point3(*p))
        .collect()
}

/// Transforms of a character that was just spawned are propagated at the end of the frame, after the fixed step that
/// built the solver of its garment.
#[test]
fn a_garment_starts_where_a_character_spawned_in_the_same_frame_stands() {
    let mut app = app(true);
    let asset = cook(&cape_source(1.0), cape_mesh(1.45, 1));
    let (rig, garment) = dressed(&mut app, Some(&asset));
    let garment = garment.expect("dressed");
    // Nearer than `teleport_distance`, so the solver would simulate the way from the origin.
    let away = Vec3::new(1.5, 0.5, 0.0);
    app.world_mut()
        .get_mut::<Transform>(rig)
        .expect("placed")
        .translation = away;
    let spine = app.world().get::<SkinnedMesh>(rig).expect("skinned").joints[1];
    for frame in 0..60 {
        run(&mut app, 1);
        let joint = app.world().get::<GlobalTransform>(spine).expect("joint").0;
        let inverse_bind = Affine3A::from_mat4(torso_skeleton().inverse_bind_matrices[1]);
        for (vertex, (got, rest)) in positions(&app, garment)
            .iter()
            .zip(cape_mesh(1.45, 1).positions)
            .enumerate()
        {
            let want = (joint * inverse_bind).transform_point3(rest);
            // The first frame shows the pose itself; later the free part swings below its pinned edge.
            let most = if frame == 0 { 1e-4 } else { 0.35 };
            assert!(
                got.distance(want) < most,
                "frame {frame}, vertex {vertex}: {got} is not at {want}"
            );
        }
    }
    assert!(app.world().resource::<Messages<ClothTeleported>>().is_empty());
}

#[test]
fn garment_follows_ragdoll_modes() {
    let mut app = app(true);
    let asset = cook(&cape_source(1.0), cape_mesh(1.45, 1));
    let (rig, garment) = dressed(&mut app, Some(&asset));
    let garment = garment.expect("dressed");
    let spine = app.world().get::<SkinnedMesh>(rig).expect("skinned").joints[1];
    let edge_error = |app: &App, spine: Affine3A| {
        positions(app, garment)
            .iter()
            .zip(pinned_edge(spine))
            .map(|(got, want)| got.distance(want))
            .fold(0.0_f32, f32::max)
    };
    let joint = |app: &App| app.world().get::<GlobalTransform>(spine).expect("joint").0;

    // Animated: the pinned edge is on the joint the last frame showed.
    run(&mut app, 10);
    let shown = joint(&app);
    run(&mut app, 1);
    assert!(
        edge_error(&app, shown) < 1e-3,
        "kinematic: {}",
        edge_error(&app, shown)
    );

    // Powered: physics and animation share the joints.
    set_mode(&mut app, rig, RagdollMode::Powered);
    for _ in 0..40 {
        let shown = joint(&app);
        run(&mut app, 1);
        assert!(
            edge_error(&app, shown) < 1e-3,
            "powered: {}",
            edge_error(&app, shown)
        );
    }

    // Limp: the garment is on the bodies of this very fixed step.
    set_mode(&mut app, rig, RagdollMode::Limp);
    run(&mut app, 2);
    let start = joint(&app);
    for _ in 0..80 {
        run(&mut app, 1);
        let bodies = app.world().get::<RagdollBodies>(rig).expect("ragdoll built");
        let index = bodies
            .bodies
            .iter()
            .position(|b| b.joint == 1)
            .expect("spine body");
        if bodies.bone_weight(index) < 1.0 {
            continue;
        }
        let pose = app
            .world()
            .get::<PhysicsPose>(bodies.bodies[index].entity)
            .expect("body pose");
        let body = Affine3A::from_rotation_translation(pose.rotation, pose.translation);
        assert!(edge_error(&app, body) < 1e-3, "limp: {}", edge_error(&app, body));
    }
    assert!(
        joint(&app).translation.distance(start.translation) > 0.2,
        "it fell"
    );

    // Getting up: the blend back to animation is continuous, so the garment is not placed again.
    app.world_mut()
        .resource_mut::<Messages<ClothTeleported>>()
        .clear();
    set_mode(&mut app, rig, RagdollMode::Kinematic);
    let mut teleports = 0;
    for _ in 0..90 {
        let shown = joint(&app);
        run(&mut app, 1);
        teleports += app
            .world_mut()
            .resource_mut::<Messages<ClothTeleported>>()
            .drain()
            .count();
        assert!(
            edge_error(&app, shown) < 1e-3,
            "get-up: {}",
            edge_error(&app, shown)
        );
    }
    assert_eq!(teleports, 0);
    assert_eq!(state(&app, garment).faults(), 0);
    assert!(positions(&app, garment).iter().all(|p| p.is_finite()));
}

#[test]
fn a_garment_taken_off_leaves_no_solver_behind() {
    let mut app = app(false);
    let asset = banner(1.0);
    let entity = hang(&mut app, &asset, Vec3::ZERO);
    run(&mut app, 20);
    assert!(state(&app, entity).steps() > 0);

    app.world_mut().entity_mut(entity).remove::<GarmentSim>();
    run(&mut app, 1);
    assert!(app.world().get::<GarmentState>(entity).is_none());

    // Put on again, it starts from its pose and not from where it hung.
    app.world_mut()
        .entity_mut(entity)
        .insert(GarmentSim::new(Arc::clone(&asset)));
    run(&mut app, 2);
    assert!(state(&app, entity).steps() <= 2);

    // The entity can go together with its garment.
    app.world_mut().entity_mut(entity).despawn();
    run(&mut app, 1);
}

#[test]
fn a_fabric_put_on_while_the_garment_runs_keeps_its_motion() {
    let mut app = app(false);
    let asset = banner(1.0);
    let garment = hang(&mut app, &asset, Vec3::ZERO);
    sim(&mut app, garment).solver = Some(GarmentSolverChoice::Xpbd);
    run(&mut app, 45);
    let before = positions(&app, garment);

    let denim = fabric_by_name("denim").expect("a row").fabric;
    sim(&mut app, garment).fabrics = vec![("cape".to_owned(), denim.into())];
    run(&mut app, 1);
    let mass = |app: &App| {
        let running = state(app, garment).preview().expect("running");
        running
            .garment()
            .layer_masses()
            .map(|(_, mass)| mass)
            .sum::<f32>()
    };
    // 0.09 m2 of 400 g/m2.
    assert!((mass(&app) - 0.036).abs() < 1e-5, "{}", mass(&app));
    assert!(state(&app, garment).problem().is_none());
    for (a, b) in before.iter().zip(positions(&app, garment)) {
        assert!(a.distance(b) < 0.05, "one step moves a vertex from {a} to {b}");
    }

    // A layer the garment does not have is a problem, and the garment runs on as it was.
    sim(&mut app, garment).fabrics = vec![("hood".to_owned(), denim.into())];
    run(&mut app, 2);
    let problem = state(&app, garment).problem().expect("a problem");
    assert_eq!(problem.code, "garment_asset_invalid");
    assert!((mass(&app) - 0.036).abs() < 1e-5);
}

#[test]
fn garment_never_changes_the_physics_digest() {
    let build = |solver: Option<GarmentSolverChoice>| {
        let mut app = app(true);
        with_model(&mut app, Arc::new(ClothNetWeights::seeded_random(3)));
        let asset = cook(&cape_source(1.0), cape_mesh(1.45, 1));
        let (rig, garment) = dressed(&mut app, solver.is_some().then_some(&asset));
        if let Some(garment) = garment {
            sim(&mut app, garment).solver = solver;
        }
        (app, rig, garment)
    };
    let (mut bare, bare_rig, _) = build(None);
    let mut dressed = [GarmentSolverChoice::LearnedGpu, GarmentSolverChoice::Xpbd].map(|s| build(Some(s)));
    let digest = |app: &App| app.world().resource::<PhysicsWorld>().state_digest();
    let mut learned_steps = 0;
    for step in 0..100 {
        if step == 10 {
            set_mode(&mut bare, bare_rig, RagdollMode::Limp);
            for (app, rig, _) in &mut dressed {
                set_mode(app, *rig, RagdollMode::Limp);
            }
        }
        run(&mut bare, 1);
        for (app, _, garment) in &mut dressed {
            run(app, 1);
            assert_eq!(digest(app), digest(&bare), "step {step}");
            let state = state(app, garment.expect("dressed"));
            learned_steps += u32::from(state.level() == GarmentLevel::LearnedGpu);
        }
    }
    assert!(learned_steps > 0, "the learned solver ran");
}

/// No garment component can reach a replicated or saved world: the state is not in the type registry, which is
/// where both look up what to write.
#[test]
fn garment_state_is_in_no_snapshot_or_save() {
    let mut app = app(false);
    let garment = hang(&mut app, &banner(1.0), Vec3::ZERO);
    run(&mut app, 2);
    assert!(state(&app, garment).steps() > 0);
    let registry = app.world().resource::<AppTypeRegistry>().read();
    for kind in [
        std::any::TypeId::of::<GarmentState>(),
        std::any::TypeId::of::<GarmentSim>(),
    ] {
        assert!(registry.get(kind).is_none());
    }
}

// -------------------------------------------------------------------------------------------------------------
// The preview outside the world
// -------------------------------------------------------------------------------------------------------------

#[test]
fn garment_preview_learned_step_matches_component_step() {
    for choice in [GarmentSolverChoice::LearnedGpu, GarmentSolverChoice::Xpbd] {
        let weights = Arc::new(ClothNetWeights::seeded_random(5));
        let mut app = app(false);
        with_model(&mut app, Arc::clone(&weights));
        let asset = banner(1.0);
        let garment = hang(&mut app, &asset, Vec3::ZERO);
        sim(&mut app, garment).solver = Some(choice);

        let cooked = asset.lods()[0].garment.clone().expect("simulated");
        let mut preview = ClothPreview::with_time_step(cooked, PreviewBody::default(), DT).expect("binds");
        if choice == GarmentSolverChoice::LearnedGpu {
            preview
                .enable_learned(&weights, &LearnedDevice::Reference)
                .expect("the reference runs anywhere");
            preview.set_level(GarmentLevel::LearnedGpu).expect("learned");
        }
        let mut alone = vec![Vec3::ZERO; preview.particle_count()];
        let mut learned_steps = 0;
        for frame in 0..120 {
            let root = Vec3::new((frame as f32 * 0.1).sin() * 0.2, 0.0, 0.0);
            place(&mut app, garment, root);
            run(&mut app, 1);
            preview
                .set_pose(&BodyPose {
                    root: Isometry::from_translation(root),
                    joints: Vec::new(),
                })
                .expect("a finite pose");
            preview.step(DT).expect("steps");
            preview.positions(&mut alone).expect("the right length");
            let in_world = positions(&app, garment);
            for (vertex, (a, b)) in alone.iter().zip(&in_world).enumerate() {
                assert_eq!(
                    a.to_array().map(f32::to_bits),
                    b.to_array().map(f32::to_bits),
                    "{choice:?}, frame {frame}, vertex {vertex}: {a} and {b}"
                );
            }
            // A pinned vertex is on its pose in every frame.
            assert!(alone[0].distance(root + cape_mesh(0.0, 0).positions[0]) < 1e-5);
            learned_steps += u32::from(state(&app, garment).level() == GarmentLevel::LearnedGpu);
        }
        assert_eq!(learned_steps > 0, choice == GarmentSolverChoice::LearnedGpu);
    }
}
