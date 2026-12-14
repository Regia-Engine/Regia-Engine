// SPDX-License-Identifier: MPL-2.0
//! Tests for the `regia_physics::ragdoll_v2` skeleton bridge, editor-free RON asset, and
//! animation blending (ADR-14307).

use glam::{Mat4, Quat, Vec3};
use regia_animation::Pose;
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_phys_core::det_math::PinnedLibm;
use regia_physics::ragdoll_v2::{
    RagdollV2Asset, RagdollV2Error, RagdollV2LimitsAsset, RagdollV2Mode, RagdollV2PartAsset,
    RagdollV2ShapeAsset, RagdollV2World, anim_pose_to_core_ragdoll_pose, build_ragdoll_from_skeleton,
    core_ragdoll_to_anim_pose,
};

fn test_skeleton() -> Skeleton {
    // 6-bone skeleton: pelvis -> spine_mid (unsimulated) -> chest -> head -> hat (unsimulated),
    // plus pelvis -> thigh_l.
    let joint_names = vec![
        "pelvis".into(),
        "spine_mid".into(),
        "chest".into(),
        "head".into(),
        "hat".into(),
        "thigh_l".into(),
    ];
    let parents = vec![None, Some(0), Some(1), Some(2), Some(3), Some(0)];
    let bind_pose = vec![
        LocalBind {
            translation: Vec3::new(0.0, 1.0, 0.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        },
        LocalBind {
            translation: Vec3::new(0.0, 0.25, 0.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        },
        LocalBind {
            translation: Vec3::new(0.0, 0.25, 0.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        },
        LocalBind {
            translation: Vec3::new(0.0, 0.30, 0.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        },
        LocalBind {
            translation: Vec3::new(0.0, 0.18, 0.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        },
        LocalBind {
            translation: Vec3::new(-0.12, -0.30, 0.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        },
    ];
    Skeleton {
        joint_names,
        parents,
        bind_pose,
        inverse_bind_matrices: vec![Mat4::IDENTITY; 6],
        sockets: Vec::new(),
    }
}

fn test_asset() -> RagdollV2Asset {
    RagdollV2Asset {
        parts: vec![
            RagdollV2PartAsset {
                bone: "pelvis".into(),
                shape: RagdollV2ShapeAsset::Capsule {
                    half_length: 0.08,
                    radius: 0.10,
                    axis: [1.0, 0.0, 0.0],
                },
                mass: 12.0,
                limits: None,
            },
            // Out of topological order on purpose to verify sorting by skeleton index.
            RagdollV2PartAsset {
                bone: "head".into(),
                shape: RagdollV2ShapeAsset::Sphere { radius: 0.11 },
                mass: 4.0,
                limits: Some(RagdollV2LimitsAsset::default()),
            },
            RagdollV2PartAsset {
                bone: "chest".into(),
                shape: RagdollV2ShapeAsset::Box {
                    half_extents: [0.14, 0.14, 0.10],
                },
                mass: 10.0,
                limits: Some(RagdollV2LimitsAsset::default()),
            },
            RagdollV2PartAsset {
                bone: "thigh_l".into(),
                shape: RagdollV2ShapeAsset::Capsule {
                    half_length: 0.14,
                    radius: 0.07,
                    axis: [0.0, 1.0, 0.0],
                },
                mass: 7.0,
                limits: Some(RagdollV2LimitsAsset {
                    twist_axis: [0.0, -1.0, 0.0],
                    plane_axis: [1.0, 0.0, 0.0],
                    ..RagdollV2LimitsAsset::default()
                }),
            },
        ],
        ..RagdollV2Asset::default()
    }
}

#[test]
fn asset_ron_round_trip_and_validation() {
    let asset = test_asset();
    let text = asset.to_ron_string().expect("serialize RON");
    let decoded = RagdollV2Asset::from_ron_str(&text).expect("deserialize RON");
    assert_eq!(decoded, asset);

    let bad_ver = text.replace("format_version: 1", "format_version: 99");
    assert_eq!(
        RagdollV2Asset::from_ron_str(&bad_ver),
        Err(RagdollV2Error::UnsupportedVersion(99))
    );

    let skel = test_skeleton();
    let mut bad_bone = asset.clone();
    bad_bone.parts[1].bone = "missing_bone".into();
    assert_eq!(
        build_ragdoll_from_skeleton(&skel, &bad_bone, Vec3::ZERO).expect_err("unknown bone"),
        RagdollV2Error::UnknownBone("missing_bone".into())
    );
}

#[test]
fn skeleton_bridge_maps_chains_and_blends_with_animation() {
    let skel = test_skeleton();
    let asset = test_asset();
    let rig = build_ragdoll_from_skeleton(&skel, &asset, Vec3::new(0.0, 1.0, 0.0)).expect("rig");

    // Topological order: pelvis(0), chest(1), head(2), thigh_l(3).
    assert_eq!(rig.part_names, vec!["pelvis", "chest", "head", "thigh_l"]);
    // `chest` skips unsimulated `spine_mid` and attaches to `pelvis` (part 0).
    assert_eq!(rig.ragdoll_settings.skeleton.joints[1].parent_index, 0);
    assert_eq!(rig.ragdoll_settings.skeleton.joints[2].parent_index, 1);
    assert_eq!(rig.ragdoll_settings.skeleton.joints[3].parent_index, 0);
    // `spine_mid` forms a 1-chain between pelvis and chest; `hat` is unmapped.
    assert_eq!(rig.mapper.chains.len(), 1);
    assert_eq!(rig.mapper.unmapped.len(), 1);

    let mut world = regia_phys_core::World::new(regia_phys_core::WorldDef::default());
    let mut ragdoll = rig.ragdoll_settings.create_ragdoll(&mut world, 0).expect("spawn");

    let mut anim_pose = Pose::from_identity(skel.len());
    for i in 0..skel.len() {
        anim_pose.translations[i] = skel.bind_pose[i].translation;
        anim_pose.rotations[i] = skel.bind_pose[i].rotation;
    }
    anim_pose.rotations[2] = Quat::from_rotation_x(0.3);

    let target_core = anim_pose_to_core_ragdoll_pose(&rig, &skel, &anim_pose, Vec3::new(0.0, 1.0, 0.0));
    ragdoll.set_strength_all(&mut world, 0.8);
    ragdoll.drive_to_pose_using_motors(&mut world, &target_core);
    for _ in 0..20 {
        world.step_with_math(1.0 / 60.0, &PinnedLibm);
    }

    // Blend weight 0 returns exact animation pose; weight 1 maps physics back onto full skeleton.
    let pure_anim = core_ragdoll_to_anim_pose(&rig, &world, &ragdoll, &skel, &anim_pose, 0.0);
    assert_eq!(pure_anim, anim_pose);
    let pure_phys = core_ragdoll_to_anim_pose(&rig, &world, &ragdoll, &skel, &anim_pose, 1.0);
    assert_eq!(pure_phys.len(), skel.len());
    for t in &pure_phys.translations {
        assert!(t.is_finite());
    }
}

#[test]
fn ragdoll_v2_world_spawn_strength_step_and_poses() {
    let skel = test_skeleton();
    let asset = RagdollV2Asset::from_skeleton_defaults(&skel);

    let mut w1 = RagdollV2World::default();
    let id1 = w1
        .spawn_from_skeleton(&skel, &asset, Vec3::new(0.0, 1.5, 0.0))
        .expect("spawn 1");
    w1.set_strength(
        id1,
        Some(0.5),
        &[("head".into(), 1.0)],
        Some(RagdollV2Mode::Powered),
    )
    .expect("set strength");
    assert_eq!(w1.mode_name(id1).expect("mode"), "powered");
    for _ in 0..30 {
        w1.step(1.0 / 60.0);
    }
    let poses1 = w1.part_poses(id1).expect("poses");
    assert_eq!(poses1.len(), skel.len());
    let head = poses1.iter().find(|p| p.name == "head").expect("head");
    assert!((head.strength - 1.0).abs() < 1e-6);

    // Determinism check: second independent RagdollV2World matches hash bit-for-bit.
    let mut w2 = RagdollV2World::default();
    let id2 = w2
        .spawn_from_skeleton(&skel, &asset, Vec3::new(0.0, 1.5, 0.0))
        .expect("spawn 2");
    w2.set_strength(
        id2,
        Some(0.5),
        &[("head".into(), 1.0)],
        Some(RagdollV2Mode::Powered),
    )
    .expect("set strength 2");
    for _ in 0..30 {
        w2.step(1.0 / 60.0);
    }
    assert_eq!(w1.state_hash(), w2.state_hash());
}

#[test]
fn failed_spawn_preserves_world_and_next_id() {
    let skeleton = test_skeleton();
    let mut asset = test_asset();
    let mut world = RagdollV2World::default();
    let before = world.state_hash();
    let limits = asset.parts[1].limits.as_mut().expect("head limits");
    limits.twist_min_deg = 45.0;
    limits.twist_max_deg = -45.0;
    assert!(world.spawn_from_skeleton(&skeleton, &asset, Vec3::ZERO).is_err());
    assert_eq!(
        world.state_hash(),
        before,
        "failed spawn must leave no bodies or joints"
    );
    let id = world
        .spawn_from_skeleton(&skeleton, &test_asset(), Vec3::ZERO)
        .expect("valid spawn");
    assert_eq!(id, 1, "failed spawns must not consume ids");
}

#[test]
fn bridge_rejects_malformed_skeleton_before_mapping() {
    let mut skeleton = test_skeleton();
    skeleton.parents[1] = Some(1);
    assert!(matches!(
        build_ragdoll_from_skeleton(&skeleton, &test_asset(), Vec3::ZERO),
        Err(RagdollV2Error::InvalidSkeleton(_))
    ));
}

#[test]
fn facade_kinematic_mode_holds_pose_with_actual_step_duration() {
    let skeleton = test_skeleton();
    let mut world = RagdollV2World::default();
    let id = world
        .spawn_from_skeleton(&skeleton, &test_asset(), Vec3::new(0.0, 4.0, 0.0))
        .expect("spawn");
    let initial = world.part_poses(id).expect("initial");
    world
        .set_strength(id, Some(1.0), &[], Some(RagdollV2Mode::Kinematic))
        .expect("kinematic");
    for _ in 0..30 {
        for dt in [1.0 / 30.0, 1.0 / 120.0] {
            world.step(dt);
            let poses = world.part_poses(id).expect("poses");
            for (actual, expected) in poses.iter().zip(&initial) {
                let delta = Vec3::from_array(actual.position) - Vec3::from_array(expected.position);
                assert!(
                    delta.length() < 1.0e-4,
                    "kinematic {} drifted: {delta:?}",
                    actual.name
                );
            }
        }
    }
    world
        .set_strength(id, None, &[], Some(RagdollV2Mode::Full))
        .expect("full");
    for _ in 0..30 {
        world.step(1.0 / 60.0);
    }
    let after = world.part_poses(id).expect("falling");
    assert!(after[0].position[1] < initial[0].position[1] - 0.1);
}

#[test]
fn short_animation_channels_fall_back_to_bind_pose() {
    let skeleton = test_skeleton();
    let rig = build_ragdoll_from_skeleton(&skeleton, &test_asset(), Vec3::ZERO).expect("rig");
    let mut world = regia_phys_core::World::new(Default::default());
    let ragdoll = rig
        .ragdoll_settings
        .create_ragdoll(&mut world, 0)
        .expect("ragdoll");
    let short = Pose {
        translations: vec![Vec3::new(0.0, 1.0, 0.0)],
        rotations: Vec::new(),
        scales: Vec::new(),
    };
    let target = anim_pose_to_core_ragdoll_pose(&rig, &skeleton, &short, Vec3::ZERO);
    assert_eq!(target.joints.len(), rig.ragdoll_settings.parts.len());
    let mapped = core_ragdoll_to_anim_pose(&rig, &world, &ragdoll, &skeleton, &short, 1.0);
    assert_eq!(mapped.len(), skeleton.len());
    assert_eq!(mapped.rotations.len(), skeleton.len());
    assert_eq!(mapped.scales.len(), skeleton.len());
    assert!(mapped.translations.iter().all(|v| v.is_finite()));
    assert!(mapped.rotations.iter().all(|q| q.is_finite()));
}

#[test]
fn authored_substeps_must_match_the_shared_world() {
    let skeleton = test_skeleton();
    let mut asset = test_asset();
    let mut bridge = RagdollV2World::default();
    let before = bridge.state_hash();
    asset.substeps = 1;
    assert!(bridge.spawn_from_skeleton(&skeleton, &asset, Vec3::ZERO).is_err());
    assert_eq!(bridge.state_hash(), before, "mismatch must not mutate the world");
    asset.substeps = 0;
    assert!(bridge.spawn_from_skeleton(&skeleton, &asset, Vec3::ZERO).is_err());
    assert_eq!(bridge.state_hash(), before);
    bridge.world = regia_phys_core::World::new(regia_phys_core::WorldDef {
        substeps: 1,
        ..regia_phys_core::WorldDef::default()
    });
    asset.substeps = 1;
    assert_eq!(
        bridge
            .spawn_from_skeleton(&skeleton, &asset, Vec3::ZERO)
            .expect("matching count"),
        1
    );
    assert_eq!(bridge.world.def().substeps, 1);
}

#[test]
fn fixed_root_ragdoll_accepts_joint_substeps_and_preserves_omitted_settings() {
    use regia_phys_core::solver::schedule::SubstepMultiplier;
    let skeleton = test_skeleton();
    let mut asset = RagdollV2Asset::from_skeleton_defaults(&skeleton);
    asset.parts[0].mass = 0.0;
    let mut world = RagdollV2World::default();
    let id = world
        .spawn_from_skeleton(&skeleton, &asset, Vec3::ZERO)
        .expect("fixed root");
    assert_eq!(
        world
            .solver_schedule(id)
            .expect("default readback")
            .substep_multiplier,
        SubstepMultiplier::One
    );
    world
        .set_solver_schedule(id, Some(SubstepMultiplier::Four), Some(true))
        .expect("joint requests");
    world.step(1.0 / 60.0);
    let scheduled = world.solver_schedule(id).expect("readback");
    assert_eq!(scheduled.substep_multiplier, SubstepMultiplier::Four);
    assert_eq!(scheduled.effective_multiplier, SubstepMultiplier::Four);
    let before = world.state_hash();
    world.set_solver_schedule(id, None, None).expect("preserve");
    assert_eq!(world.state_hash(), before);
    world
        .set_solver_schedule(id, None, Some(false))
        .expect("clear priorities only");
    let state = world.solver_schedule(id).expect("separate controls");
    assert_eq!(state.substep_multiplier, SubstepMultiplier::Four);
    assert!(state.joint_priorities.iter().all(|&p| p == 0));
}
