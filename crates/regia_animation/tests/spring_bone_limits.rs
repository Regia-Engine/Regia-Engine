// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for `.spring.ron` v2 per-joint cone and twist angle limits (ADR-15980).

use std::f32::consts::PI;

use regia_animation::prelude::*;
use regia_animation::skeleton::LocalBind;
use regia_animation::spring::{SpringChain, SpringCollider, SpringJointLimit};
use regia_animation::twist::swing_twist;
use regia_animation::{ColliderShape, SPRING_FORMAT_VERSION};
use regia_core::math::{Quat, Vec3, det};
use regia_scene::Transform;

/// `anchor` -> `c0` -> `c1` -> `c2` -> `c3`, each 1 m along +X.
fn rope_skeleton() -> Skeleton {
    let names: Vec<String> = ["anchor", "c0", "c1", "c2", "c3"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let parents = vec![None, Some(0), Some(1), Some(2), Some(3)];
    let binds = (0..5)
        .map(|i| LocalBind {
            translation: if i == 0 { Vec3::ZERO } else { Vec3::X },
            ..LocalBind::default()
        })
        .collect();
    Skeleton::from_local_bind(names, parents, binds).expect("valid rope skeleton")
}

fn fnv1a_pose_and_chain_hash(pose: &Pose, positions: &[Vec3]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bits: u32| {
        for b in bits.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for q in &pose.rotations {
        mix(q.x.to_bits());
        mix(q.y.to_bits());
        mix(q.z.to_bits());
        mix(q.w.to_bits());
    }
    for p in positions {
        mix(p.x.to_bits());
        mix(p.y.to_bits());
        mix(p.z.to_bits());
    }
    h
}

/// Under strong gravity and oscillating 3D wind for 600 steps, no joint with a `cone_half_angle`
/// deviates from its animated rest direction in parent space by more than `half_angle + 0.5 deg`.
#[test]
fn cone_limit_holds_under_strong_gravity_and_wind_for_600_steps() {
    let skeleton = rope_skeleton();
    let limits = [
        ("c0", 30.0_f32.to_radians()),
        ("c1", 20.0_f32.to_radians()),
        ("c2", 15.0_f32.to_radians()),
    ];
    let setup = SpringBoneSetup {
        format_version: SPRING_FORMAT_VERSION,
        step_hz: 60.0,
        chains: vec![SpringChain {
            name: "ponytail".into(),
            joints: vec!["c0".into(), "c1".into(), "c2".into(), "c3".into()],
            stiffness: 0.04,
            damping: 0.08,
            gravity_dir: Vec3::NEG_Y,
            gravity_power: 25.0,
            joint_limits: limits
                .iter()
                .map(|&(joint, cone)| SpringJointLimit {
                    joint: joint.into(),
                    cone_half_angle: Some(cone),
                    twist_min: None,
                    twist_max: None,
                })
                .collect(),
            ..SpringChain::default()
        }],
        ..SpringBoneSetup::default()
    };

    let mut springs = SpringBones::new(setup);
    let tolerance = 0.5_f32.to_radians();
    let dt = 1.0_f32 / 60.0;
    let mut max_seen = [0.0_f32; 3];

    for step in 0..600_u32 {
        let t = step as f32;
        // Strong gravity (-25 m/s^2 Y) plus gusting 3D wind in X and Z.
        let wind_x = 22.0 * det::sin(t * 0.13);
        let wind_z = 24.0 * det::cos(t * 0.17);
        let force = Vec3::new(wind_x, -25.0, wind_z);
        let mag = force.length();
        {
            let chain = &mut springs.setup_mut().chains[0];
            chain.gravity_dir = force / mag;
            chain.gravity_power = mag;
        }

        let mut pose = skeleton.bind_pose_pose();
        let rest_rotations = pose.rotations.clone();
        springs.update(&skeleton, &mut pose, &Transform::default(), dt, None);

        for (idx, &(joint_name, half_angle)) in limits.iter().enumerate() {
            let j = skeleton.joint_index(joint_name).expect("joint") as usize;
            let rest_dir = (rest_rotations[j] * Vec3::X).normalize();
            let sim_dir = (pose.rotations[j] * Vec3::X).normalize();
            let angle = det::acos(rest_dir.dot(sim_dir).clamp(-1.0, 1.0));
            max_seen[idx] = max_seen[idx].max(angle);
            assert!(
                angle <= half_angle + tolerance,
                "step {step} joint {joint_name}: cone angle {:.3} deg exceeded limit {:.3} + 0.5 deg",
                angle.to_degrees(),
                half_angle.to_degrees(),
            );
        }

        // Bone lengths stay preserved.
        let pos = springs.chain_positions("ponytail");
        assert_eq!(pos.len(), 4);
        for w in pos.windows(2) {
            assert!(
                ((w[1] - w[0]).length() - 1.0).abs() < 1e-3,
                "step {step}: bone length drifted to {}",
                (w[1] - w[0]).length()
            );
        }
    }

    // Confirm the chain actually moved significantly into the cone rather than freezing at rest.
    for (idx, &(joint_name, half_angle)) in limits.iter().enumerate() {
        assert!(
            max_seen[idx] > half_angle * 0.5,
            "joint {joint_name} barely moved ({:.3} deg vs half-angle {:.3} deg)",
            max_seen[idx].to_degrees(),
            half_angle.to_degrees(),
        );
    }
}

/// Twist about each limited joint's bone axis stays inside `[twist_min, twist_max] + 0.5 deg`,
/// covering symmetric, asymmetric, and animated/holonomy twist cases over 600 steps.
#[test]
fn twist_limit_stays_inside_bounds_with_tolerance() {
    let skeleton = rope_skeleton();
    let tolerance = 0.5_f32.to_radians();
    let c0_min = -0.25_f32;
    let c0_max = 0.25_f32;
    let c1_min = 0.10_f32;
    let c1_max = 0.40_f32;
    let c2_min = -0.35_f32;
    let c2_max = -0.05_f32;

    let setup = SpringBoneSetup {
        format_version: SPRING_FORMAT_VERSION,
        step_hz: 60.0,
        chains: vec![SpringChain {
            name: "tail".into(),
            joints: vec!["c0".into(), "c1".into(), "c2".into(), "c3".into()],
            stiffness: 0.08,
            damping: 0.1,
            gravity_dir: Vec3::new(0.2, -1.0, 0.6).normalize(),
            gravity_power: 18.0,
            joint_limits: vec![
                SpringJointLimit {
                    joint: "c0".into(),
                    cone_half_angle: Some(0.7),
                    twist_min: Some(c0_min),
                    twist_max: Some(c0_max),
                },
                SpringJointLimit {
                    joint: "c1".into(),
                    cone_half_angle: None,
                    twist_min: Some(c1_min),
                    twist_max: Some(c1_max),
                },
                SpringJointLimit {
                    joint: "c2".into(),
                    cone_half_angle: Some(0.8),
                    twist_min: Some(c2_min),
                    twist_max: Some(c2_max),
                },
            ],
            ..SpringChain::default()
        }],
        ..SpringBoneSetup::default()
    };

    let mut springs = SpringBones::new(setup);
    let dt = 1.0_f32 / 60.0;
    let bounds = [
        ("c0", c0_min, c0_max),
        ("c1", c1_min, c1_max),
        ("c2", c2_min, c2_max),
    ];

    for step in 0..600_u32 {
        let t = step as f32;
        let mut pose = skeleton.bind_pose_pose();
        // Drive large oscillating animated twists (+/- 1.2 rad) plus bend to trigger holonomy.
        let c0 = skeleton.joint_index("c0").expect("c0") as usize;
        let c1 = skeleton.joint_index("c1").expect("c1") as usize;
        let c2 = skeleton.joint_index("c2").expect("c2") as usize;
        pose.rotations[c0] = det::quat_from_axis_angle(Vec3::Z, 0.5 * det::sin(t * 0.07))
            * det::quat_from_axis_angle(Vec3::X, 1.2 * det::sin(t * 0.11));
        pose.rotations[c1] = det::quat_from_axis_angle(Vec3::X, -det::cos(t * 0.09));
        pose.rotations[c2] = det::quat_from_axis_angle(Vec3::X, 1.1 * det::sin(t * 0.15));

        springs.update(&skeleton, &mut pose, &Transform::default(), dt, None);

        for &(joint_name, min_t, max_t) in &bounds {
            let j = skeleton.joint_index(joint_name).expect("joint") as usize;
            let bind_local = skeleton.bind_pose[j].rotation;
            let offset = (bind_local.inverse() * pose.rotations[j]).normalize();
            let (_, twist_angle) = swing_twist(offset, Vec3::X);
            assert!(
                twist_angle >= min_t - tolerance && twist_angle <= max_t + tolerance,
                "step {step} joint {joint_name}: twist {:.3} deg outside [{:.3}, {:.3}] +/- 0.5 deg",
                twist_angle.to_degrees(),
                min_t.to_degrees(),
                max_t.to_degrees(),
            );
        }

        // Bone lengths remain preserved after twist clamping.
        let pos = springs.chain_positions("tail");
        for w in pos.windows(2) {
            assert!(
                ((w[1] - w[0]).length() - 1.0).abs() < 1e-3,
                "step {step}: bone length drifted to {}",
                (w[1] - w[0]).length()
            );
        }
    }
}

/// A `.spring.ron` v1 fixture (no `joint_limits`) simulates bit-identically to the base solver.
#[test]
fn v1_fixture_simulates_bit_identically_to_base() {
    let v1_text = r#"(
        format_version: 1,
        step_hz: 60.0,
        chains: [(
            name: "rope",
            joints: ["c0", "c1", "c2", "c3"],
            stiffness: 0.15,
            damping: 0.1,
            gravity_dir: (0.0, -1.0, 0.0),
            gravity_power: 9.81,
            hit_radius: 0.05,
            colliders: ["ball", "post"],
            enabled: true,
        )],
        colliders: [
            (name: "ball", joint: "anchor", offset: (1.0, -1.2, 0.1), shape: Sphere(radius: 0.35)),
            (name: "post", joint: "anchor", offset: (1.0, -2.0, -0.15), shape: Capsule(radius: 0.18, tail: (1.0, -3.0, -0.15))),
        ],
    )"#;
    let setup = SpringBoneSetup::from_ron_str(v1_text).expect("v1 fixture parses");
    assert!(setup.chains[0].joint_limits.is_empty());

    let skeleton = rope_skeleton();
    let mut springs = SpringBones::new(setup);
    let mut rig = Transform::default();
    let mut pose = skeleton.bind_pose_pose();
    for frame in 0..180_u32 {
        rig.translation.z = (frame as f32) * 0.02;
        pose = skeleton.bind_pose_pose();
        let lead = if frame == 0 { 0.5 / 60.0 } else { 0.0 };
        springs.update(&skeleton, &mut pose, &rig, 1.0 / 60.0 + lead, None);
    }

    let hash = fnv1a_pose_and_chain_hash(&pose, &springs.chain_positions("rope"));
    // Pinned v1 reference pose hash (must stay bit-identical when no joint limits are authored).
    // One value per math path (ADR-5176): the first is glam's SIMD path, the second its scalar path
    // (`cross-platform-determinism`). Each is what the solver without limits (before ADR-15980) gives.
    const PINNED_BASE_V1_HASH: u64 = if cfg!(not(feature = "cross-platform-determinism")) {
        0x5bc2_a935_24cf_5c2e
    } else {
        0xba70_8d5f_d4d1_bd6e
    };
    assert_eq!(
        hash, PINNED_BASE_V1_HASH,
        "v1 simulation pose hash changed! got 0x{hash:016x}"
    );
}

/// Deterministic fixed-step evaluation with limits: stepping directly in larger frame chunks or
/// replaying from reset to step N matches playing 1 step at a time bit-for-bit, and the limits
/// measurably change the pose compared to an unconstrained chain.
#[test]
fn seek_determinism_with_limits_matches_play_to_n() {
    let skeleton = rope_skeleton();
    let make_setup = |with_limits: bool| SpringBoneSetup {
        format_version: SPRING_FORMAT_VERSION,
        step_hz: 60.0,
        chains: vec![SpringChain {
            name: "tail".into(),
            joints: vec!["c0".into(), "c1".into(), "c2".into(), "c3".into()],
            stiffness: 0.08,
            damping: 0.12,
            gravity_dir: Vec3::new(0.15, -1.0, 0.35).normalize(),
            gravity_power: 16.0,
            hit_radius: 0.04,
            colliders: vec!["body".into()],
            enabled: true,
            joint_limits: if with_limits {
                vec![
                    SpringJointLimit {
                        joint: "c0".into(),
                        cone_half_angle: Some(0.45),
                        twist_min: Some(-0.2),
                        twist_max: Some(0.2),
                    },
                    SpringJointLimit {
                        joint: "c1".into(),
                        cone_half_angle: Some(0.35),
                        twist_min: Some(-0.15),
                        twist_max: Some(0.15),
                    },
                ]
            } else {
                Vec::new()
            },
            ..SpringChain::default()
        }],
        colliders: vec![SpringCollider {
            name: "body".into(),
            joint: "anchor".into(),
            offset: Vec3::new(1.0, -1.5, 0.0),
            shape: ColliderShape::Sphere { radius: 0.3 },
        }],
        ..SpringBoneSetup::default()
    };

    let run_fixed = |setup: SpringBoneSetup, fps: f32| -> (Pose, Vec<Vec3>) {
        let mut springs = SpringBones::new(setup);
        let frames = (2.0 * fps).round() as u32; // N = 120 steps at 60 Hz
        let mut pose = skeleton.bind_pose_pose();
        for frame in 0..frames {
            pose = skeleton.bind_pose_pose();
            let c0 = skeleton.joint_index("c0").expect("c0") as usize;
            pose.rotations[c0] = det::quat_from_axis_angle(Vec3::X, 0.9);
            let lead = if frame == 0 { 0.5 / 60.0 } else { 0.0 };
            springs.update(
                &skeleton,
                &mut pose,
                &Transform::default(),
                1.0 / fps + lead,
                None,
            );
        }
        (pose, springs.chain_positions("tail"))
    };

    let (play_pose, play_pos) = run_fixed(make_setup(true), 60.0);
    let (seek_30_pose, seek_30_pos) = run_fixed(make_setup(true), 30.0);
    let (seek_120_pose, seek_120_pos) = run_fixed(make_setup(true), 120.0);

    // Reset + replay to N = 120 on the same component matches bit-for-bit.
    let mut reused = SpringBones::new(make_setup(true));
    for _ in 0..45 {
        let mut p = skeleton.bind_pose_pose();
        reused.update(&skeleton, &mut p, &Transform::default(), 1.0 / 60.0, None);
    }
    reused.reset();
    let mut replay_pose = skeleton.bind_pose_pose();
    for frame in 0..120_u32 {
        replay_pose = skeleton.bind_pose_pose();
        let c0 = skeleton.joint_index("c0").expect("c0") as usize;
        replay_pose.rotations[c0] = det::quat_from_axis_angle(Vec3::X, 0.9);
        let lead = if frame == 0 { 0.5 / 60.0 } else { 0.0 };
        reused.update(
            &skeleton,
            &mut replay_pose,
            &Transform::default(),
            1.0 / 60.0 + lead,
            None,
        );
    }
    let replay_pos = reused.chain_positions("tail");

    assert_eq!(
        play_pose.rotations, seek_30_pose.rotations,
        "30 fps must equal 60 fps"
    );
    assert_eq!(play_pos, seek_30_pos);
    assert_eq!(
        play_pose.rotations, seek_120_pose.rotations,
        "120 fps must equal 60 fps"
    );
    assert_eq!(play_pos, seek_120_pos);
    assert_eq!(
        play_pose.rotations, replay_pose.rotations,
        "reset+seek must equal play"
    );
    assert_eq!(play_pos, replay_pos);

    // Prove the limits actually constrained the chain (pose differs from unconstrained).
    let (free_pose, _) = run_fixed(make_setup(false), 60.0);
    let c0 = skeleton.joint_index("c0").expect("c0") as usize;
    assert!(
        play_pose.rotations[c0].angle_between(free_pose.rotations[c0]) > 0.1,
        "limits had no effect on c0 rotation ({:?} vs {:?})",
        play_pose.rotations[c0],
        free_pose.rotations[c0],
    );

    // Zero cone half-angle locks the joint to its rest direction even under extreme gravity.
    let locked_setup = SpringBoneSetup {
        format_version: SPRING_FORMAT_VERSION,
        step_hz: 60.0,
        chains: vec![SpringChain {
            name: "rigid".into(),
            joints: vec!["c0".into(), "c1".into()],
            stiffness: 0.0,
            damping: 0.0,
            gravity_dir: Vec3::NEG_Y,
            gravity_power: 50.0,
            joint_limits: vec![SpringJointLimit {
                joint: "c0".into(),
                cone_half_angle: Some(0.0),
                twist_min: Some(0.0),
                twist_max: Some(0.0),
            }],
            ..SpringChain::default()
        }],
        ..SpringBoneSetup::default()
    };
    let mut locked = SpringBones::new(locked_setup);
    let mut locked_pose = skeleton.bind_pose_pose();
    for _ in 0..60 {
        locked_pose = skeleton.bind_pose_pose();
        locked.update(
            &skeleton,
            &mut locked_pose,
            &Transform::default(),
            1.0 / 60.0,
            None,
        );
    }
    assert!(
        locked_pose.rotations[c0].angle_between(Quat::IDENTITY) < 1e-4,
        "zero cone + zero twist should keep c0 at identity, got {:?}",
        locked_pose.rotations[c0]
    );
    let _ = PI;
}
