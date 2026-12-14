// SPDX-License-Identifier: MPL-2.0
//! Ragdoll authoring, drive transitions, and World joint lifecycle regressions.

use regia_phys_core::body::{BodyDef, BodyType, ShapeDef};
use regia_phys_core::det_math::PinnedLibm;
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::hash::StateHash;
use regia_phys_core::joint::{JointProfile, WeldJointDef};
use regia_phys_core::linalg::{Transform, Vec3};
use regia_phys_core::ragdoll::{
    AdditionalConstraintDef, CoreSkeletonPose, RagdollJointLimits, RagdollSettings,
};
use regia_phys_core::state::{DetState, DetWriter, SnapshotKind, frame, restore};
use regia_phys_core::world::{BodyId, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn suspended_body() -> (World, BodyId, regia_phys_core::joint::JointId) {
    let mut world = World::new(WorldDef::default());
    let shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1));
    let anchor = world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::Y, shape.clone()))
        .expect("anchor");
    let body = world
        .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::Y, shape))
        .expect("body");
    let joint = world
        .create_weld_joint(anchor, body, &WeldJointDef::default())
        .expect("weld");
    for _ in 0..600 {
        world.step(DT);
        if !world.is_awake(body) {
            break;
        }
    }
    assert!(!world.is_awake(body), "fixture must sleep while suspended");
    world.validate().expect("sleep invariants");
    (world, body, joint)
}

#[test]
fn removing_sleeping_support_wakes_and_releases_body() {
    for destroy in [false, true] {
        let (mut world, body, joint) = suspended_body();
        let before = world.position(body).y;
        if destroy {
            world.destroy_joint(joint).expect("destroy");
        } else {
            world.set_joint_enabled(joint, false).expect("disable");
        }
        assert!(
            world.is_awake(body),
            "support removal must wake the suspended body"
        );
        for _ in 0..60 {
            world.step(DT);
            world.validate().expect("release invariants");
        }
        assert!(
            world.position(body).y < before - 0.5,
            "body must fall without support"
        );
    }
}

#[test]
fn threshold_events_expire_when_last_joint_leaves_solver() {
    let (mut world, body, old_joint) = suspended_body();
    world.destroy_joint(old_joint).expect("old joint");
    world.wake_body(body);
    let shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1));
    let anchor = world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::Y, shape))
        .expect("anchor");
    let mut def = WeldJointDef::default();
    def.base.force_threshold = 0.0;
    let joint = world.create_weld_joint(anchor, body, &def).expect("event joint");
    world.step(DT);
    assert!(
        !world.joint_events().is_empty(),
        "fixture must emit a threshold event"
    );
    world.set_joint_enabled(joint, false).expect("disable");
    world.step(DT);
    assert!(world.joint_events().is_empty(), "last step had no enabled joint");
}

fn settings() -> RagdollSettings {
    RagdollSettings::from_arrays(
        &[-1, 0],
        &[
            Transform::from_translation(Vec3::Y),
            Transform::from_translation(Vec3::Y),
        ],
        &[Shape::sphere(Vec3::ZERO, 0.1), Shape::sphere(Vec3::ZERO, 0.1)],
        &[0.0, 1.0],
        &[
            None,
            Some(RagdollJointLimits {
                anchor: Vec3::Y,
                ..RagdollJointLimits::default()
            }),
        ],
        JointProfile::JOINT_HEAVY,
    )
    .expect("settings")
}

#[test]
fn rejected_ragdoll_creation_preserves_world() {
    let mut cases = Vec::new();
    let mut bad_body = settings();
    bad_body.parts[1].body.position.x = f32::NAN;
    cases.push(bad_body);
    let mut bad_joint = settings();
    bad_joint.parts[1]
        .to_parent
        .as_mut()
        .expect("joint")
        .twist_min_angle = 1.0;
    bad_joint.parts[1]
        .to_parent
        .as_mut()
        .expect("joint")
        .twist_max_angle = -1.0;
    cases.push(bad_joint);
    let mut bad_override = settings();
    bad_override.parts[1].mass_override.as_mut().expect("mass").mass = f32::NAN;
    cases.push(bad_override);
    let mut bad_index = settings();
    bad_index
        .additional_constraints
        .push(AdditionalConstraintDef::filter(0, 2));
    cases.push(bad_index);
    for settings in cases {
        let mut world = World::new(WorldDef::default());
        let before = world.state_hash();
        assert!(
            settings.create_ragdoll(&mut world, 0).is_err(),
            "invalid definition must fail"
        );
        assert_eq!(world.state_hash(), before, "failed spawn must be atomic");
        assert_eq!(world.body_count(), 0);
        assert_eq!(world.joint_count(), 0);
    }
}

#[test]
fn ragdoll_group_ids_do_not_wrap_or_alias() {
    let mut settings = settings();
    settings.self_collision = false;
    for group in [i32::MAX as u32, 0x8000_0000, u32::MAX] {
        let mut world = World::new(WorldDef::default());
        assert!(settings.create_ragdoll(&mut world, group).is_err());
        assert_eq!(world.body_count(), 0);
    }
}

#[test]
fn individual_motor_strength_wakes_sleeping_ragdoll() {
    let settings = settings();
    let mut world = World::new(WorldDef::default());
    let mut ragdoll = settings.create_ragdoll(&mut world, 0).expect("ragdoll");
    for _ in 0..600 {
        world.step(DT);
        if !ragdoll.is_active(&world) {
            break;
        }
    }
    assert!(!ragdoll.is_active(&world), "fixture sleeps");
    ragdoll.set_part_strength(&mut world, 1, 1.0);
    assert!(ragdoll.is_active(&world), "a motor command must wake its island");
}

#[test]
fn kinematic_drive_and_get_up_reach_actual_body_poses() {
    let settings = RagdollSettings::from_arrays(
        &[-1],
        &[Transform::from_translation(Vec3::new(0.0, 3.0, 0.0))],
        &[Shape::sphere(Vec3::ZERO, 0.1)],
        &[1.0],
        &[None],
        JointProfile::JOINT_HEAVY,
    )
    .expect("settings");
    let mut world = World::new(WorldDef::default());
    let mut ragdoll = settings.create_ragdoll(&mut world, 0).expect("ragdoll");
    let id = ragdoll.body_id(0);
    let target = Transform::from_translation(Vec3::new(0.4, 4.0, 0.0));
    let dt = 1.0 / 30.0;
    ragdoll.drive_to_pose_using_kinematics(&mut world, Vec3::ZERO, &[target], dt);
    assert_eq!(world.body_type(id), BodyType::Kinematic);
    world.step(dt);
    assert!((world.position(id) - target.p).length() < 1.0e-5);
    ragdoll.set_full_ragdoll(&mut world);
    assert_eq!(world.body_type(id), BodyType::Dynamic);
    let start = world.position(id);
    world.set_linear_velocity(id, Vec3::ZERO);
    world.step(dt);
    assert!(world.position(id).y < start.y, "full mode restores gravity");

    let pose = CoreSkeletonPose::from_world_poses(&settings.skeleton, &[target]);
    ragdoll.start_get_up(&world, 1.0);
    for _ in 0..60 {
        ragdoll.step_get_up(&mut world, &pose, DT);
        world.step_with_math(DT, &PinnedLibm);
    }
    assert!(
        (world.position(id) - target.p).length() < 1.0e-4,
        "measure real body, not returned interpolation"
    );
}

#[test]
fn previous_world_snapshot_layout_is_rejected_by_version() {
    let world = World::new(WorldDef::default());
    let mut writer = DetWriter::new();
    world.save(&mut writer);
    let bytes = frame(SnapshotKind::State, World::STATE_TAG, 1, 0, writer).expect("old frame");
    let err = restore::<World>(&bytes).expect_err("old world layout must be rejected");
    assert_eq!(err.code(), "bad_version");
}

#[test]
fn splitting_a_joint_chain_keeps_contact_and_joint_components() {
    let mut world = World::new(WorldDef::default());
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("ground");
    let mut bodies = Vec::new();
    for x in [-3.0, -1.0, 1.0, 3.0] {
        bodies.push(
            world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(x, 0.5, 0.0),
                    ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
                ))
                .expect("body"),
        );
    }
    let mut joints = Vec::new();
    for pair in bodies.windows(2) {
        let mut def = WeldJointDef::default();
        def.base.local_frame_a.p = Vec3::new(2.0, 0.0, 0.0);
        joints.push(world.create_weld_joint(pair[0], pair[1], &def).expect("joint"));
    }
    for _ in 0..600 {
        world.step(DT);
    }
    assert!(bodies.iter().all(|&b| !world.is_awake(b)));
    world.destroy_joint(joints[1]).expect("cut middle");
    for _ in 0..600 {
        world.step(DT);
        world.validate().expect("split invariants");
    }
    assert_eq!(
        world.island_count(),
        2,
        "the floor must not join the disconnected halves"
    );
    world.set_linear_velocity(bodies[0], Vec3::X);
    assert!(world.is_awake(bodies[0]));
    assert!(world.is_awake(bodies[1]), "remaining joint propagates wake");
    assert!(!world.is_awake(bodies[2]));
    assert!(!world.is_awake(bodies[3]));
}

#[test]
fn collision_suppression_survives_one_of_two_joints_being_destroyed() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5));
    let a = world
        .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::ZERO, shape.clone()))
        .expect("a");
    let b = world
        .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::ZERO, shape))
        .expect("b");
    let j1 = world
        .create_filter_joint(a, b, &Default::default())
        .expect("first filter");
    let j2 = world
        .create_filter_joint(a, b, &Default::default())
        .expect("second filter");
    world.step(0.0);
    assert_eq!(world.contact_count(), 0);
    world.destroy_joint(j1).expect("destroy one");
    world.step(0.0);
    assert_eq!(
        world.contact_count(),
        0,
        "remaining filter still suppresses collision"
    );
    world.destroy_joint(j2).expect("destroy last");
    world.step(0.0);
    assert!(world.touching_contact_count() > 0);
}

#[test]
fn parent_principal_moments_are_raised_to_the_child_bound() {
    let mut settings = RagdollSettings::from_arrays(
        &[-1, 0],
        &[Transform::IDENTITY; 2],
        &[
            Shape::capsule(Vec3::new(0.0, -0.1, 0.0), Vec3::new(0.0, 0.1, 0.0), 0.01),
            Shape::sphere(Vec3::ZERO, 1.0),
        ],
        &[1.0; 2],
        &[None; 2],
        JointProfile::JOINT_HEAVY,
    )
    .expect("settings");
    let before = settings.parts[0].mass_override.expect("mass").inertia;
    let (_, diagonal) =
        regia_phys_core::ragdoll::inertia::decompose_principal_moments(before).expect("diagonal");
    let minimum = 2.0 * diagonal.x;
    assert!(settings.stabilize());
    let (_, after) = regia_phys_core::ragdoll::inertia::decompose_principal_moments(
        settings.parts[0].mass_override.expect("mass").inertia,
    )
    .expect("conditioned");
    for moment in [after.x, after.y, after.z] {
        assert!(
            (moment - minimum).abs() < 1e-7,
            "expected capped child bound {minimum}, got {moment}"
        );
    }
}

#[test]
fn invalid_inertia_and_stabilization_parameters_are_rejected() {
    let mut settings = settings();
    settings.parts[1].mass_override.as_mut().expect("mass").inertia =
        regia_phys_core::linalg::Mat3::diagonal(-1.0, -1.0, 1.0);
    let mut world = World::new(WorldDef::default());
    assert!(
        settings.create_ragdoll(&mut world, 0).is_err(),
        "positive determinant alone does not make inertia positive definite"
    );
    assert_eq!(world.body_count(), 0);
    let before = settings.clone();
    let invalid = regia_phys_core::ragdoll::StabilizeSettings {
        min_mass_ratio: f32::NAN,
        ..Default::default()
    };
    assert!(!settings.stabilize_with(invalid));
    assert_eq!(settings, before, "invalid parameters must not redistribute mass");
}

#[test]
fn kinematic_snapshot_restores_original_dynamics_and_mass() {
    let settings = RagdollSettings::humanoid(Vec3::new(0.0, 4.0, 0.0), RagdollSettings::RAGDOLL_PROFILE);
    let mut world = World::new(WorldDef::default());
    let mut ragdoll = settings.create_ragdoll(&mut world, 0).expect("spawn");
    let masses = ragdoll
        .body_ids()
        .iter()
        .map(|&id| (world.mass(id), world.local_inertia(id)))
        .collect::<Vec<_>>();
    let target_poses = ragdoll.world_poses(&world);
    ragdoll.drive_to_pose_using_kinematics(&mut world, Vec3::ZERO, &target_poses, DT);
    world.step(DT);
    let world_bytes = regia_phys_core::state::snapshot(&world, 1).expect("world snapshot");
    let ragdoll_bytes = regia_phys_core::state::snapshot(&ragdoll, 1).expect("ragdoll snapshot");
    let (_, mut loaded_world) = restore::<World>(&world_bytes).expect("world restore");
    let (_, mut loaded_ragdoll) =
        restore::<regia_phys_core::ragdoll::Ragdoll>(&ragdoll_bytes).expect("ragdoll restore");
    ragdoll.set_full_ragdoll(&mut world);
    loaded_ragdoll.set_full_ragdoll(&mut loaded_world);
    for _ in 0..60 {
        world.step(DT);
        loaded_world.step(DT);
        assert_eq!(world.state_hash(), loaded_world.state_hash());
        world.validate().expect("restored dynamic invariants");
    }
    for (&id, &(mass, inertia)) in ragdoll.body_ids().iter().zip(&masses) {
        assert_eq!(world.body_type(id), BodyType::Dynamic);
        assert_eq!(world.mass(id), mass);
        assert_eq!(world.local_inertia(id), inertia);
    }
}

#[test]
fn thin_limb_below_static_root_receives_the_inertia_floor() {
    let mut settings = RagdollSettings::from_arrays(
        &[-1, 0],
        &[Transform::IDENTITY; 2],
        &[
            Shape::sphere(Vec3::ZERO, 0.1),
            Shape::capsule(Vec3::new(0.0, -0.2, 0.0), Vec3::new(0.0, 0.2, 0.0), 0.01),
        ],
        &[0.0, 1.0],
        &[None, Some(RagdollJointLimits::default())],
        JointProfile::JOINT_HEAVY,
    )
    .expect("settings");
    let mass = settings.parts[1].mass_override.expect("mass").mass;
    assert!(settings.stabilize());
    let after = settings.parts[1].mass_override.expect("mass");
    assert_eq!(after.mass, mass, "a singleton chain cannot redistribute mass");
    let (_, diagonal) =
        regia_phys_core::ragdoll::inertia::decompose_principal_moments(after.inertia).expect("inertia");
    assert!(
        diagonal.z >= 0.4 * diagonal.x - 1e-7,
        "thin limb inertia floor was skipped: {diagonal:?}"
    );
}

#[test]
fn per_part_strength_after_kinematic_mode_restores_all_recorded_motors() {
    let settings = RagdollSettings::humanoid(Vec3::new(0.0, 4.0, 0.0), RagdollSettings::RAGDOLL_PROFILE);
    let mut world = World::new(WorldDef::default());
    let mut ragdoll = settings.create_ragdoll(&mut world, 0).expect("ragdoll");
    ragdoll.set_strength_all(&mut world, 0.6);
    ragdoll.set_kinematic(&mut world);
    let mut other_world = world.clone();
    let mut other_ragdoll = ragdoll.clone();
    ragdoll.set_part_strength(&mut world, 5, 0.6);
    other_ragdoll.set_strength_all(&mut other_world, 0.6);
    assert_eq!(
        world.state_hash(),
        other_world.state_hash(),
        "all recorded positive strengths resume after leaving kinematic mode"
    );
    assert_eq!(ragdoll.state_hash(), other_ragdoll.state_hash());
}

fn sleeping_overlap() -> (World, BodyId, BodyId) {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let floor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("floor");
    let body = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.25, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ))
        .expect("body");
    (world, floor, body)
}

#[test]
fn changing_a_static_collision_group_refreshes_sleeping_pairs() {
    let (mut world, floor, body) = sleeping_overlap();
    world.set_collision_group(floor, -1);
    world.set_collision_group(body, -1);
    for _ in 0..120 {
        world.step(DT);
    }
    assert!(!world.is_awake(body));
    assert_eq!(world.touching_contact_count(), 0);
    world.set_collision_group(floor, 0);
    world.step(DT);
    assert!(
        world.touching_contact_count() > 0,
        "a static filter edit must reconsider its sleeping overlaps"
    );
}

#[test]
fn removing_a_filter_joint_refreshes_sleeping_pairs() {
    let (mut world, floor, body) = sleeping_overlap();
    let filter = world
        .create_filter_joint(floor, body, &Default::default())
        .expect("filter");
    for _ in 0..120 {
        world.step(DT);
    }
    assert!(!world.is_awake(body));
    world.destroy_joint(filter).expect("remove filter");
    world.step(DT);
    assert!(
        world.touching_contact_count() > 0,
        "removing a filter must reconsider sleeping overlaps"
    );
}

#[test]
fn creating_a_filter_joint_wakes_a_body_that_loses_contact_support() {
    let mut world = World::new(WorldDef::default());
    let floor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("floor");
    let body = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.5, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ))
        .expect("body");
    for _ in 0..600 {
        world.step(DT);
    }
    assert!(!world.is_awake(body));
    world
        .create_filter_joint(floor, body, &Default::default())
        .expect("filter");
    assert!(
        world.is_awake(body),
        "removing the floor contact must wake the body"
    );
    for _ in 0..60 {
        world.step(DT);
    }
    assert!(
        world.position(body).y < 0.0,
        "filtered floor must no longer support the body"
    );
}
