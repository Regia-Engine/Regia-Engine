// SPDX-License-Identifier: MPL-2.0
//! Spring-bone tuning by frequency and damping ratio, bone stretch, root travel and impulses.
//!
//! The reference motion is the closed-form solution of `x'' + 2ζω x' + ω² x = 0`, evaluated here
//! independently of the solver.

use std::f64::consts::TAU;

use regia_animation::pose::Pose;
use regia_animation::skeleton::LocalBind;
use regia_animation::spring::{MAX_SPRING_IMPULSE, MAX_SPRING_STRETCH};
use regia_animation::{
    SPRING_FORMAT_VERSION, Skeleton, SpringBoneSetup, SpringBones, SpringChain, SpringJointLimit, SpringLod,
    SpringTuning, migrate_spring, spring_migration_sources,
};
use regia_core::math::{Mat4, Quat, Vec3};
use regia_scene::Transform;

const HZ: f32 = 60.0;

/// anchor (origin) -> c0 -> c1 -> c2, each 1 m along +X of its parent.
fn rope() -> Skeleton {
    let bind = |translation| LocalBind {
        translation,
        ..LocalBind::default()
    };
    Skeleton::from_local_bind(
        ["anchor", "c0", "c1", "c2"].map(String::from).to_vec(),
        vec![None, Some(0), Some(1), Some(2)],
        vec![bind(Vec3::ZERO), bind(Vec3::X), bind(Vec3::X), bind(Vec3::X)],
    )
    .expect("skeleton")
}

fn one_bone() -> SpringChain {
    SpringChain {
        name: "bone".into(),
        joints: vec!["c0".into(), "c1".into()],
        ..SpringChain::default()
    }
}

fn tuned(frequency_hz: f32, damping_ratio: f32) -> SpringChain {
    SpringChain {
        tuning: Some(SpringTuning {
            frequency_hz,
            damping_ratio,
        }),
        ..one_bone()
    }
}

fn springs(chain: SpringChain, step_hz: f32) -> SpringBones {
    SpringBones::new(SpringBoneSetup {
        step_hz,
        chains: vec![chain],
        ..SpringBoneSetup::default()
    })
}

/// One frame over the bind pose; returns the written pose.
fn frame(springs: &mut SpringBones, skeleton: &Skeleton, rig: &Transform, delta: f32) -> Pose {
    let mut pose = skeleton.bind_pose_pose();
    springs.update(skeleton, &mut pose, rig, delta, None);
    pose
}

/// Seeds the chains and leaves half a step in the accumulator, so that every following frame of
/// whole steps runs exactly that many.
fn seed(springs: &mut SpringBones, skeleton: &Skeleton, rig: &Transform) {
    frame(springs, skeleton, rig, 0.5 / springs.setup().step_hz);
    assert_eq!(springs.steps_last_frame(), 0);
}

/// Displacement at `t` of a damped oscillator that starts at rest position with speed `v`.
fn oscillator(v: f64, hz: f64, ratio: f64, t: f64) -> f64 {
    let w = TAU * hz;
    let decay = (-ratio * w * t).exp();
    let d = 1.0 - ratio * ratio;
    if d.abs() < 1e-9 {
        v * t * decay
    } else if d > 0.0 {
        let wd = w * d.sqrt();
        v * decay * (wd * t).sin() / wd
    } else {
        let wd = w * (-d).sqrt();
        v * decay * (wd * t).sinh() / wd
    }
}

#[test]
fn a_chain_without_the_new_fields_runs_the_per_step_recurrence_bit_for_bit() {
    let skeleton = rope();
    let chain = SpringChain {
        stiffness: 0.13,
        damping: 0.07,
        gravity_power: 9.81,
        ..one_bone()
    };
    let mut springs = springs(chain, HZ);
    seed(&mut springs, &skeleton, &Transform::default());
    let dt = (1.0 / 60.0_f64) as f32;
    let (head, target) = (Vec3::X, Vec3::X * 2.0);
    let (mut cur, mut prev) = (target, target);
    let constrain = |p: Vec3| {
        let d = p - head;
        head + d * (1.0 / d.length())
    };
    for i in 0..200 {
        let pose = frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
        let free = cur + (cur - prev) * (1.0 - 0.07) + Vec3::NEG_Y * 9.81 * (dt * dt);
        let next = constrain(constrain(free.lerp(target, 0.13)));
        prev = cur;
        cur = next;
        assert_eq!(springs.chain_positions("bone")[1], cur, "step {i}");
        assert_eq!(
            pose.translations,
            skeleton.bind_pose_pose().translations,
            "step {i}"
        );
    }
}

#[test]
fn a_tuned_joint_follows_the_damped_oscillator() {
    let skeleton = rope();
    for (hz, ratio) in [
        (2.0, 0.0),
        (2.0, 0.2),
        (5.0, 0.6),
        (3.0, 1.0),
        (3.0, 1.0001),
        (2.0, 3.0),
    ] {
        let mut springs = springs(tuned(hz, ratio), HZ);
        seed(&mut springs, &skeleton, &Transform::default());
        let v = 0.05;
        assert_eq!(springs.apply_impulse(None, Vec3::Y * v), 1);
        let peak = f64::from(v) / (TAU * f64::from(hz));
        for n in 1..=90 {
            frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
            let y = f64::from(springs.chain_positions("bone")[1].y);
            let expected = oscillator(v.into(), hz.into(), ratio.into(), f64::from(n) / 60.0);
            assert!(
                (y - expected).abs() < 0.01 * peak,
                "{hz} Hz ratio {ratio} step {n}: {y} vs {expected}"
            );
        }
    }
}

#[test]
fn tuned_motion_is_the_same_at_every_step_rate_and_in_the_reduced_tier() {
    let skeleton = rope();
    let v = 0.05_f32;
    let run = |step_hz: f32, reduced: bool| {
        let mut springs = SpringBones::new(SpringBoneSetup {
            step_hz,
            lod: SpringLod {
                reduced_distance: 10.0,
                reduced_step_hz: 30.0,
                freeze_distance: 0.0,
            },
            chains: vec![tuned(2.0, 0.2)],
            ..SpringBoneSetup::default()
        });
        let distance = if reduced { 20.0 } else { 1.0 };
        let tick = |springs: &mut SpringBones, delta: f32| {
            let mut pose = skeleton.bind_pose_pose();
            springs.update(&skeleton, &mut pose, &Transform::default(), delta, Some(distance));
        };
        tick(&mut springs, 0.002);
        assert_eq!(springs.apply_impulse(Some("bone"), Vec3::Y * v), 1);
        (0..15)
            .map(|_| {
                tick(&mut springs, 1.0 / 15.0);
                assert_eq!(springs.reduced(), reduced);
                springs.chain_positions("bone")[1].y
            })
            .collect::<Vec<f32>>()
    };
    let reference = run(60.0, false);
    let peak = v / (std::f32::consts::TAU * 2.0);
    for (step_hz, reduced) in [(120.0, false), (30.0, false), (60.0, true)] {
        for (i, (a, b)) in run(step_hz, reduced).iter().zip(&reference).enumerate() {
            assert!(
                (a - b).abs() < 0.02 * peak,
                "{step_hz} Hz reduced {reduced} sample {i}: {a} vs {b}"
            );
        }
    }
}

#[test]
fn a_tuned_joint_sags_by_gravity_over_omega_squared() {
    let skeleton = rope();
    let chain = SpringChain {
        gravity_power: 0.5,
        ..tuned(5.0, 1.0)
    };
    let mut springs = springs(chain, HZ);
    for _ in 0..240 {
        frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
    }
    let sag = -springs.chain_positions("bone")[1].y;
    let expected = 0.5 / (std::f32::consts::TAU * 5.0).powi(2);
    assert!((sag / expected - 1.0).abs() < 0.01, "{sag} vs {expected}");
}

#[test]
fn stretch_lets_a_bone_change_length_inside_its_band() {
    let skeleton = rope();
    let v = 0.05_f32;
    let mut soft = springs(
        SpringChain {
            stretch: 0.2,
            ..tuned(2.0, 0.2)
        },
        HZ,
    );
    seed(&mut soft, &skeleton, &Transform::default());
    assert_eq!(soft.apply_impulse(None, Vec3::X * v), 1);
    let peak = f64::from(v) / (TAU * 2.0);
    for n in 1..=90 {
        let pose = frame(&mut soft, &skeleton, &Transform::default(), 1.0 / HZ);
        let expected = oscillator(v.into(), 2.0, 0.2_f32.into(), f64::from(n) / 60.0);
        let written = f64::from(pose.translations[2].x) - 1.0;
        assert!(
            (written - expected).abs() < 0.01 * peak,
            "step {n}: {written} vs {expected}"
        );
        assert_eq!(pose.translations[1], Vec3::X, "the root stays");
    }

    // A hard hit stays inside the band, in both parametrizations.
    for tuning in [None, tuned(1.0, 0.1).tuning] {
        for direction in [Vec3::X, Vec3::NEG_X] {
            let mut hit = springs(
                SpringChain {
                    stretch: 0.2,
                    tuning,
                    ..one_bone()
                },
                HZ,
            );
            seed(&mut hit, &skeleton, &Transform::default());
            hit.apply_impulse(None, direction * 40.0);
            let mut extreme = 0.0_f32;
            for _ in 0..60 {
                let pose = frame(&mut hit, &skeleton, &Transform::default(), 1.0 / HZ);
                let change = pose.translations[2].length() - 1.0;
                assert!(change.abs() <= 0.2 + 1e-5, "{change}");
                extreme = extreme.max(change.abs());
            }
            assert!(extreme > 0.19, "the hit uses the band: {extreme}");
        }
    }
}

#[test]
fn a_rigid_chain_never_writes_translations() {
    let skeleton = rope();
    let mut springs = springs(tuned(2.0, 0.1), HZ);
    seed(&mut springs, &skeleton, &Transform::default());
    springs.apply_impulse(None, Vec3::new(3.0, 5.0, -2.0));
    for i in 0..60 {
        let rig = Transform::from_translation(Vec3::X * (i as f32 * 0.05));
        let pose = frame(&mut springs, &skeleton, &rig, 1.0 / HZ);
        assert_eq!(pose.translations, skeleton.bind_pose_pose().translations);
        assert_ne!(pose.rotations[1], Quat::IDENTITY);
    }
}

#[test]
fn the_written_pose_puts_the_joints_where_the_simulation_has_them() {
    let skeleton = rope();
    let chain = SpringChain {
        name: "bone".into(),
        joints: vec!["c0".into(), "c1".into(), "c2".into()],
        stretch: 0.3,
        root_travel: 0.4,
        gravity_power: 9.81,
        ..tuned(1.5, 0.2)
    };
    let mut springs = springs(chain, HZ);
    let turn = Quat::from_rotation_z(0.7) * Quat::from_rotation_y(-0.4);
    let mut moved = false;
    for i in 0..90 {
        let rig = Transform {
            translation: Vec3::new((i as f32 * 0.1).sin(), 2.0, i as f32 * 0.02),
            rotation: turn,
            scale: Vec3::splat(2.0),
        };
        let mut pose = skeleton.bind_pose_pose();
        pose.rotations[0] = Quat::from_rotation_x(0.9);
        pose.scales[0] = Vec3::splat(0.5);
        let animated = pose.clone();
        springs.update(&skeleton, &mut pose, &rig, 1.0 / HZ + 1e-4, None);
        if i == 20 {
            springs.apply_impulse(None, Vec3::new(1.0, 4.0, -2.0));
        }
        let world = Mat4::from_scale_rotation_translation(rig.scale, rig.rotation, rig.translation);
        let globals = skeleton.globals(&pose, None);
        for (joint, simulated) in (1..4).zip(springs.chain_positions("bone")) {
            let written = world.transform_point3(globals[joint].w_axis.truncate());
            assert!(
                (written - simulated).length() < 2e-4,
                "frame {i} joint {joint}: {written} vs {simulated}"
            );
        }
        moved |= (pose.translations[1] - animated.translations[1]).length() > 0.02
            && (pose.translations[2].length() - 1.0).abs() > 0.02;
    }
    assert!(moved, "the root and the bones moved");
}

#[test]
fn a_travelling_root_reacts_to_velocity_changes_and_not_to_steady_motion() {
    let skeleton = rope();
    for fps in [30.0_f32, 60.0, 144.0] {
        let chain = SpringChain {
            root_travel: 0.5,
            ..tuned(2.75, 0.0)
        };
        let mut springs = springs(chain, HZ);
        let speed = 3.0_f32;
        let offset = |springs: &mut SpringBones, x: f32| {
            let rig = Transform::from_translation(Vec3::X * x);
            let pose = frame(springs, &skeleton, &rig, 1.0 / fps);
            pose.translations[1].x - 1.0
        };
        let frames = (fps * 2.0) as u32;
        for i in 0..frames {
            let lag = offset(&mut springs, i as f32 * speed / fps);
            assert!(
                lag.abs() < 1e-3,
                "{fps} fps frame {i}: steady motion moved the root by {lag}"
            );
        }
        // The rig stops: the root swings on by v / ω.
        let x = (frames - 1) as f32 * speed / fps;
        let peak = (0..frames)
            .map(|_| offset(&mut springs, x))
            .fold(f32::NEG_INFINITY, f32::max);
        let expected = speed / (std::f32::consts::TAU * 2.75);
        assert!(
            (peak / expected - 1.0).abs() < 0.03,
            "{fps} fps: {peak} vs {expected}"
        );
    }
}

#[test]
fn root_travel_is_a_hard_bound() {
    let skeleton = rope();
    let chain = SpringChain {
        root_travel: 0.05,
        ..tuned(2.0, 0.3)
    };
    let mut springs = springs(chain, HZ);
    seed(&mut springs, &skeleton, &Transform::default());
    assert_eq!(springs.apply_impulse(None, Vec3::Y * 20.0), 2, "root and tip");
    let mut extreme = 0.0_f32;
    for _ in 0..240 {
        frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
        let offset = (springs.chain_positions("bone")[0] - Vec3::X).length();
        assert!(offset <= 0.05 + 1e-5, "{offset}");
        extreme = extreme.max(offset);
    }
    assert!(extreme > 0.049, "{extreme}");
    let rest = springs.chain_positions("bone")[0];
    assert!(
        (rest - Vec3::X).length() < 1e-3,
        "settles at the animation: {rest}"
    );
}

#[test]
fn rebinding_shared_joints_keeps_impulses_on_the_named_chain() {
    let skeleton = rope();
    let rig = Transform::default();
    let mut springs = springs(tuned(2.0, 0.2), HZ);
    let mut second = springs.setup_mut().chains[0].clone();
    second.name = "second".into();
    springs.setup_mut().chains.push(second);
    seed(&mut springs, &skeleton, &rig);
    assert_eq!(springs.apply_impulse(Some("second"), Vec3::Y), 1);
    springs.setup_mut().chains.reverse();
    frame(&mut springs, &skeleton, &rig, 1.0 / HZ);
    assert!(springs.chain_positions("second")[1].y > 0.0);
    assert_eq!(springs.chain_positions("bone")[1].y, 0.0);
}

#[test]
fn an_impulse_waits_for_the_next_step_and_acts_once() {
    let skeleton = rope();
    let rig = Transform::default();
    let kick = Vec3::Y * 0.5;
    let mut paused = springs(tuned(2.0, 0.2), HZ);
    let mut hitch = springs(tuned(2.0, 0.2), HZ);
    let mut steady = springs(tuned(2.0, 0.2), HZ);
    for s in [&mut paused, &mut hitch, &mut steady] {
        seed(s, &skeleton, &rig);
        assert_eq!(s.apply_impulse(None, kick), 1);
    }
    // Zero-length frames neither apply nor lose it, and neither does a tuning change.
    for _ in 0..3 {
        frame(&mut paused, &skeleton, &rig, 0.0);
        assert_eq!(paused.chain_positions("bone")[1], Vec3::X * 2.0);
    }
    paused.setup_mut().chains[0].hit_radius = 0.01;
    for _ in 0..4 {
        frame(&mut paused, &skeleton, &rig, 1.0 / HZ);
        frame(&mut steady, &skeleton, &rig, 1.0 / HZ);
    }
    frame(&mut hitch, &skeleton, &rig, 4.0 / HZ);
    assert_eq!(hitch.steps_last_frame(), 4);
    let reference = steady.chain_positions("bone");
    assert!(reference[1].y > 0.02);
    assert_eq!(paused.chain_positions("bone"), reference);
    assert_eq!(hitch.chain_positions("bone"), reference);
}

#[test]
fn an_impulse_moves_a_chain_that_uses_stiffness_and_damping() {
    let skeleton = rope();
    let mut springs = springs(one_bone(), HZ);
    seed(&mut springs, &skeleton, &Transform::default());
    assert_eq!(springs.apply_impulse(None, Vec3::Y), 1);
    frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
    // One step of free motion, less the default stiffness of 0.2.
    let y = springs.chain_positions("bone")[1].y;
    assert!((y - 0.8 / 60.0).abs() < 1e-5, "{y}");
}

#[test]
fn a_point_impulse_falls_off_to_its_radius() {
    let skeleton = rope();
    let mut springs = springs(
        SpringChain {
            joints: vec!["c0".into(), "c1".into(), "c2".into()],
            ..tuned(2.0, 0.2)
        },
        HZ,
    );
    seed(&mut springs, &skeleton, &Transform::default());
    // c1 is at x = 2, c2 at x = 3.
    let at = Vec3::X * 1.75;
    assert_eq!(springs.apply_impulse_at(None, at, 0.5, Vec3::Y), 1);
    frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
    let half = springs.chain_positions("bone")[1].y;
    springs.reset();
    seed(&mut springs, &skeleton, &Transform::default());
    springs.apply_impulse(None, Vec3::Y * 0.5);
    frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
    assert!(half > 0.0 && (half - springs.chain_positions("bone")[1].y).abs() < 1e-6);
}

#[test]
fn impulses_that_cannot_act_report_zero_joints() {
    let skeleton = rope();
    let mut springs = springs(tuned(2.0, 0.2), HZ);
    assert_eq!(springs.apply_impulse(None, Vec3::Y), 0, "before the first update");
    seed(&mut springs, &skeleton, &Transform::default());
    assert_eq!(springs.apply_impulse(Some("nope"), Vec3::Y), 0);
    assert_eq!(springs.apply_impulse(None, Vec3::ZERO), 0);
    assert_eq!(springs.apply_impulse(None, Vec3::NAN), 0);
    assert_eq!(springs.apply_impulse(None, Vec3::INFINITY), 0);
    for (center, radius) in [
        (Vec3::NAN, 1.0),
        (Vec3::X * 2.0, 0.0),
        (Vec3::X * 2.0, -1.0),
        (Vec3::X * 2.0, f32::NAN),
        (Vec3::X * 2.0, f32::INFINITY),
        (Vec3::Y * 50.0, 1.0),
    ] {
        assert_eq!(
            springs.apply_impulse_at(None, center, radius, Vec3::Y),
            0,
            "{center} {radius}"
        );
    }
    springs.setup_mut().chains[0].enabled = false;
    frame(&mut springs, &skeleton, &Transform::default(), 0.0);
    assert_eq!(springs.apply_impulse(None, Vec3::Y), 0, "disabled chain");
    springs.setup_mut().chains[0].enabled = true;
    springs.enabled = false;
    assert_eq!(springs.apply_impulse(None, Vec3::Y), 0, "disabled component");
    springs.enabled = true;
    frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
    assert_eq!(springs.chain_positions("bone")[1], Vec3::X * 2.0, "nothing moved");
}

#[test]
fn impulses_are_capped_and_a_reset_drops_them() {
    let skeleton = rope();
    let chain = SpringChain {
        stretch: MAX_SPRING_STRETCH,
        root_travel: 1.0,
        ..tuned(2.0, 0.2)
    };
    let mut springs = springs(chain, HZ);
    seed(&mut springs, &skeleton, &Transform::default());
    for _ in 0..4 {
        assert_eq!(springs.apply_impulse(None, Vec3::splat(f32::MAX)), 2);
        assert_eq!(springs.apply_impulse(None, Vec3::splat(MAX_SPRING_IMPULSE)), 2);
    }
    for _ in 0..120 {
        let pose = frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
        assert!(pose.translations.iter().all(|t| t.is_finite()));
        assert!(springs.chain_positions("bone").iter().all(|p| p.is_finite()));
    }
    springs.reset();
    seed(&mut springs, &skeleton, &Transform::default());
    springs.apply_impulse(None, Vec3::Y);
    springs.reset();
    frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
    frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
    assert_eq!(springs.chain_positions("bone"), vec![Vec3::X, Vec3::X * 2.0]);
}

#[test]
fn a_teleport_moves_nothing() {
    let skeleton = rope();
    let chain = SpringChain {
        stretch: 0.3,
        root_travel: 0.3,
        ..tuned(2.0, 0.2)
    };
    let mut springs = springs(chain, HZ);
    seed(&mut springs, &skeleton, &Transform::default());
    for i in 0..60 {
        let x = if i < 10 { 0.0 } else { 500.0 };
        let rig = Transform::from_translation(Vec3::X * x);
        let pose = frame(&mut springs, &skeleton, &rig, 1.0 / HZ);
        for (written, animated) in pose
            .translations
            .iter()
            .zip(&skeleton.bind_pose_pose().translations)
        {
            assert!((*written - *animated).length() < 1e-3, "frame {i}: {written}");
        }
    }
}

#[test]
fn bad_numbers_set_from_code_do_not_reach_the_pose() {
    let skeleton = rope();
    let bad = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, 0.0, f32::MAX];
    for value in bad {
        let chain = SpringChain {
            stretch: value,
            root_travel: value,
            gravity_power: 9.81,
            ..tuned(value, value)
        };
        let mut springs = springs(chain, HZ);
        for i in 0..60 {
            let rig = Transform::from_translation(Vec3::X * (i as f32 * 0.1).sin());
            let pose = frame(&mut springs, &skeleton, &rig, 1.0 / HZ);
            springs.apply_impulse(None, Vec3::Y);
            assert!(
                pose.translations.iter().all(|t| t.is_finite())
                    && pose.rotations.iter().all(|q| q.is_finite()),
                "{value} frame {i}: {pose:?}"
            );
        }
    }
}

#[test]
fn version_1_documents_migrate_and_the_new_fields_round_trip() {
    let v1 = r#"(
        format_version: 1,
        chains: [(name: "hair", joints: ["a", "b"], stiffness: 0.5)],
    )"#;
    let migrated = migrate_spring(v1).expect("migrates");
    assert!(
        migrated.contains(&format!("format_version: {SPRING_FORMAT_VERSION}")),
        "{migrated}"
    );
    let setup = SpringBoneSetup::from_ron_str(&migrated).expect("parses");
    assert_eq!(setup, SpringBoneSetup::from_ron_str(v1).expect("v1 loads"));
    let chain = &setup.chains[0];
    assert_eq!((chain.tuning, chain.stretch, chain.root_travel), (None, 0.0, 0.0));
    assert_eq!(
        spring_migration_sources(),
        (1..SPRING_FORMAT_VERSION).collect::<Vec<u32>>()
    );

    let document = |version: u32, fields: &str| {
        SpringBoneSetup::from_ron_str(&format!(
            r#"(format_version: {version}, chains: [(name: "x", joints: ["a", "b"], {fields})])"#
        ))
    };
    let fields = "tuning: Some((frequency_hz: 2.5, damping_ratio: 0.3)), stretch: 0.1, root_travel: 0.04";
    let setup = document(SPRING_FORMAT_VERSION, fields).expect("current version");
    assert_eq!(setup.chains[0].tuning, tuned(2.5, 0.3).tuning);
    let again = SpringBoneSetup::from_ron_str(&setup.to_ron_string().expect("writes")).expect("reparses");
    assert_eq!(setup, again);
    for field in [
        fields,
        "tuning: Some((frequency_hz: 2.5, damping_ratio: 0.3))",
        "stretch: 0.1",
        "root_travel: 0.04",
    ] {
        assert!(document(1, field).is_err(), "{field} in a v1 document");
    }
    for bad in [
        "tuning: Some((frequency_hz: 0.0, damping_ratio: 0.3))",
        "tuning: Some((frequency_hz: inf, damping_ratio: 0.3))",
        "tuning: Some((frequency_hz: 2.0, damping_ratio: -0.1))",
        "tuning: Some((frequency_hz: 2.0, damping_ratio: 101.0))",
        "tuning: Some((frequency_hz: 2.0, damping_ratio: NaN))",
        "stretch: 0.95",
        "stretch: -0.1",
        "stretch: NaN",
        "root_travel: -0.1",
        "root_travel: inf",
    ] {
        assert!(document(SPRING_FORMAT_VERSION, bad).is_err(), "{bad}");
    }
}

/// Every bone of a chain that both stretches and has cone limits keeps to its cone and to its
/// length band, and the limit does not undo the stretch.
#[test]
fn cone_limits_and_stretch_hold_together() {
    const HALF_ANGLE: f32 = 0.35;
    const STRETCH: f32 = 0.2;
    let skeleton = rope();
    let chain = SpringChain {
        joints: vec!["c0".into(), "c1".into(), "c2".into()],
        gravity_power: 9.81,
        stretch: STRETCH,
        joint_limits: ["c0", "c1"]
            .map(|joint| SpringJointLimit {
                joint: joint.into(),
                cone_half_angle: Some(HALF_ANGLE),
                ..SpringJointLimit::default()
            })
            .to_vec(),
        ..tuned(1.0, 0.1)
    };
    let mut springs = springs(chain, HZ);
    seed(&mut springs, &skeleton, &Transform::default());
    let (mut widest, mut longest, mut shortest) = (0.0_f32, 1.0_f32, 1.0_f32);
    for i in 0..300 {
        // Alternately along the chain and against it: a sideways kick held by the cone only
        // lengthens a bone, so the short end of the band needs a kick towards the root.
        if i % 60 == 0 {
            let along = if i % 120 == 0 { 8.0 } else { -8.0 };
            springs.apply_impulse(None, Vec3::new(along, 6.0, -4.0));
        }
        frame(&mut springs, &skeleton, &Transform::default(), 1.0 / HZ);
        let points = springs.chain_positions("bone");
        let mut parent = Vec3::X;
        for bone in points.windows(2) {
            let offset = bone[1] - bone[0];
            let angle = offset.angle_between(parent);
            assert!(angle <= HALF_ANGLE + 1e-3, "frame {i}: {angle}");
            assert!(
                (offset.length() - 1.0).abs() <= STRETCH + 1e-4,
                "frame {i}: {offset}"
            );
            widest = widest.max(angle);
            longest = longest.max(offset.length());
            shortest = shortest.min(offset.length());
            parent = offset;
        }
    }
    assert!(widest > HALF_ANGLE - 1e-2, "the cone was never reached: {widest}");
    assert!(
        longest > 1.05 && shortest < 0.95,
        "no stretch: {shortest}..{longest}"
    );
}
