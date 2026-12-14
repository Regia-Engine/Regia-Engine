// SPDX-License-Identifier: MPL-2.0
//! Mount tests: frames, limits, caps, controllers, stabilization, lead, hooks, the state codec and
//! replay.

use super::*;
use crate::det_math::{PinnedLibm, PortableTrig};
use crate::float::det_max;
use crate::state::{restore, snapshot};

const DT: f32 = 1.0 / 60.0;

fn providers() -> [&'static dyn DetMath; 2] {
    [&PinnedLibm, &PortableTrig]
}

fn near(a: f32, b: f32, tol: f32) -> bool {
    let d = a - b;
    d <= tol && -d <= tol
}

fn near_v(a: Vec3, b: Vec3, tol: f32) -> bool {
    near(a.x, b.x, tol) && near(a.y, b.y, tol) && near(a.z, b.z, tol)
}

fn yaw_pose(m: &dyn DetMath, p: Vec3, yaw: f32) -> Transform {
    Transform::new(p, axis_quat(m, Vec3::Y, yaw))
}

fn forward(t: Transform) -> Vec3 {
    t.q.rotate(Vec3::new(0.0, 0.0, -1.0))
}

#[test]
fn wrap_pi_lands_in_half_open_range() {
    for i in -2000..=2000 {
        let x = i as f32 * 0.01;
        let r = wrap_pi(x);
        assert!((-PI..PI).contains(&r), "wrap_pi({x}) = {r}");
        let turns = (x - r) / TAU;
        assert!(
            near(turns, (turns + 0.5).floor(), 1e-3),
            "wrap_pi({x}) moved by a non-turn"
        );
    }
    assert_eq!(wrap_pi(PI), -PI);
    assert_eq!(wrap_pi(0.0), 0.0);
}

#[test]
fn axis_conventions_positive_yaw_turns_left_positive_pitch_raises() {
    for m in providers() {
        let s = MountSettings::default();
        let d = s.direction_of(m, PI / 2.0, 0.0);
        assert!(near_v(d, Vec3::new(-1.0, 0.0, 0.0), 1e-6), "{}: {d:?}", m.name());
        let d = s.direction_of(m, 0.0, PI / 2.0);
        assert!(near_v(d, Vec3::new(0.0, 1.0, 0.0), 1e-6), "{}: {d:?}", m.name());
    }
}

#[test]
fn angles_of_inverts_direction_of_for_both_orders() {
    for m in providers() {
        for order in [JointOrder::YawThenPitch, JointOrder::PitchThenYaw] {
            let s = MountSettings {
                order,
                ..MountSettings::default()
            };
            for iy in -7..=7 {
                for ip in -3..=3 {
                    let (yaw, pitch) = (iy as f32 * 0.4, ip as f32 * 0.45);
                    let d = s.direction_of(m, yaw, pitch);
                    let (y2, p2) = s.angles_of(m, d.scale(3.0), 0.0, 0.0);
                    assert!(
                        near_v(s.direction_of(m, y2, p2), d, 2e-6),
                        "{} {order:?} ({yaw}, {pitch}) -> ({y2}, {p2})",
                        m.name()
                    );
                }
            }
        }
    }
}

#[test]
fn gimbal_point_keeps_the_outer_angle() {
    let s = MountSettings::default();
    let (y, p) = s.angles_of(&PinnedLibm, Vec3::new(0.0, 1.0, 0.0), 0.7, 0.0);
    assert_eq!(y, 0.7);
    assert!(near(p, PI / 2.0, 1e-6));
    let s = MountSettings {
        order: JointOrder::PitchThenYaw,
        ..MountSettings::default()
    };
    let (y, p) = s.angles_of(&PinnedLibm, Vec3::new(-1.0, 0.0, 0.0), 0.0, -0.3);
    assert_eq!(p, -0.3);
    assert!(near(y, PI / 2.0, 1e-6));
}

#[test]
fn muzzle_transform_chains_parent_base_outer_and_inner() {
    let m = &PinnedLibm;
    let s = MountSettings {
        base: Transform::new(Vec3::new(0.0, 1.0, 0.0), Quaternion::IDENTITY),
        inner_offset: Vec3::new(0.0, 0.5, 0.0),
        muzzle_offset: Vec3::new(0.0, 0.0, -2.0),
        ..MountSettings::default()
    };
    let parent = Transform::new(Vec3::new(10.0, 0.0, 0.0), Quaternion::IDENTITY);
    // Yaw a quarter turn: the barrel points down -X from the pitch pivot at height 1.5.
    let t = s.muzzle(m, parent, PI / 2.0, 0.0);
    assert!(near_v(t.p, Vec3::new(8.0, 1.5, 0.0), 1e-5), "{:?}", t.p);
    assert!(near_v(forward(t), Vec3::new(-1.0, 0.0, 0.0), 1e-6));
    // Pitch up a quarter turn: the barrel points up from the pivot.
    let t = s.muzzle(m, parent, 0.0, PI / 2.0);
    assert!(near_v(t.p, Vec3::new(10.0, 3.5, 0.0), 1e-5), "{:?}", t.p);
    // A parent turned a quarter turn about Y turns the muzzle with it.
    let parent = yaw_pose(m, Vec3::ZERO, PI / 2.0);
    let t = s.muzzle(m, parent, 0.0, 0.0);
    assert!(near_v(forward(t), Vec3::new(-1.0, 0.0, 0.0), 1e-6));
}

#[test]
fn limits_symmetric_asymmetric_and_hook_clamp_targets_and_angles() {
    let m = &PortableTrig;
    let s = MountSettings {
        yaw: AxisSettings {
            limit: AngleLimit::Symmetric { half_range: 1.0 },
            ..AxisSettings::default()
        },
        pitch: AxisSettings {
            limit: AngleLimit::Asymmetric { min: -0.1, max: 0.5 },
            ..AxisSettings::default()
        },
        tracking: Tracking::Snap,
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    let parent = ParentPoses::fixed(Transform::IDENTITY);
    s.step(
        &mut st,
        m,
        &mut NoHooks,
        parent,
        &Aim::Angles {
            yaw: 2.0,
            pitch: -1.0,
        },
        DT,
    )
    .expect("step");
    assert_eq!((st.target_yaw, st.target_pitch), (1.0, -0.1));
    assert_eq!((st.yaw, st.pitch), (1.0, -0.1));
    s.step(
        &mut st,
        m,
        &mut NoHooks,
        parent,
        &Aim::Angles {
            yaw: -2.0,
            pitch: 1.0,
        },
        DT,
    )
    .expect("step");
    assert_eq!((st.yaw, st.pitch), (-1.0, 0.5));

    // A hook range: pitch may only go below 0 when the yaw is past 0.5 (a deck-edge clearance).
    struct Deck;
    impl MountHooks for Deck {
        fn limit_range(&mut self, axis: Axis, yaw: f32, _pitch: f32) -> (f32, f32) {
            match axis {
                Axis::Yaw => (-2.0, 2.0),
                Axis::Pitch if yaw > 0.5 => (-0.3, 1.0),
                Axis::Pitch => (0.0, 1.0),
            }
        }
    }
    let s = MountSettings {
        yaw: AxisSettings {
            limit: AngleLimit::Hook,
            ..AxisSettings::default()
        },
        pitch: AxisSettings {
            limit: AngleLimit::Hook,
            ..AxisSettings::default()
        },
        tracking: Tracking::Snap,
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    s.step(
        &mut st,
        m,
        &mut Deck,
        parent,
        &Aim::Angles {
            yaw: 1.0,
            pitch: -0.5,
        },
        DT,
    )
    .expect("step");
    assert_eq!(
        (st.yaw, st.pitch),
        (1.0, 0.0),
        "range read at the start of the step"
    );
    s.step(
        &mut st,
        m,
        &mut Deck,
        parent,
        &Aim::Angles {
            yaw: 1.0,
            pitch: -0.5,
        },
        DT,
    )
    .expect("step");
    assert_eq!(st.pitch, -0.3);
}

#[test]
fn hitting_a_stop_zeroes_the_rate_and_flags_the_axis() {
    let m = &PinnedLibm;
    let s = MountSettings {
        yaw: AxisSettings {
            limit: AngleLimit::Asymmetric { min: -0.2, max: 0.2 },
            ..AxisSettings::default()
        },
        tracking: Tracking::Pd { kp: 400.0, kd: 0.0 },
        ..MountSettings::default()
    };
    // The target is inside the range; an undamped servo overshoots into the stop.
    let mut st = MountState::default();
    let parent = ParentPoses::fixed(Transform::IDENTITY);
    let mut hit = false;
    for _ in 0..120 {
        let r = s
            .step(
                &mut st,
                m,
                &mut NoHooks,
                parent,
                &Aim::Angles {
                    yaw: 0.19,
                    pitch: 0.0,
                },
                DT,
            )
            .expect("step");
        assert!((-0.2..=0.2).contains(&st.yaw));
        if r.yaw_at_limit {
            hit = true;
            assert_eq!(st.yaw_rate, 0.0);
        }
    }
    assert!(hit, "the overshoot should have reached the stop");
}

#[test]
fn nearest_target_goes_the_long_way_round_a_stop() {
    let lo = -1.0;
    let hi = 5.0;
    assert_eq!(select_target(TargetRule::Nearest, 3.0, 0.0, lo, hi), 3.0);
    let t = select_target(TargetRule::Nearest, -2.0, 0.0, lo, hi);
    assert!(near(t, -2.0 + TAU, 1e-6), "{t}");
    // No equivalent of 3 in [-1, 1]: the end nearer by angle is +1.
    assert_eq!(select_target(TargetRule::Nearest, 3.0, 0.0, -1.0, 1.0), 1.0);
    assert_eq!(select_target(TargetRule::Direct, 7.0, 0.0, lo, hi), 5.0);
    // Unlimited: the short way, across ±π.
    let t = select_target(TargetRule::Nearest, -3.0, 3.0, f32::NEG_INFINITY, f32::INFINITY);
    assert!(near(t, TAU - 3.0, 1e-6), "{t}");
}

#[test]
fn rate_cap_holds_every_step_and_arrives() {
    let m = &PinnedLibm;
    let s = MountSettings {
        yaw: AxisSettings {
            max_rate: Some(1.0),
            ..AxisSettings::default()
        },
        pitch: AxisSettings {
            max_rate: Some(0.5),
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    let parent = ParentPoses::fixed(Transform::IDENTITY);
    let aim = Aim::Angles { yaw: 1.0, pitch: 0.4 };
    let mut prev = st;
    for i in 0..120 {
        s.step(&mut st, m, &mut NoHooks, parent, &aim, DT).expect("step");
        assert!(st.yaw_rate <= 1.0 && st.pitch_rate <= 0.5, "step {i}: {st:?}");
        assert!(st.yaw - prev.yaw <= 1.0 * DT * 1.0001);
        assert!(st.pitch - prev.pitch <= 0.5 * DT * 1.0001);
        prev = st;
    }
    assert!(near(st.yaw, 1.0, 1e-5) && near(st.pitch, 0.4, 1e-5), "{st:?}");
}

#[test]
fn accel_cap_ramps_and_brakes_without_overshoot() {
    let m = &PortableTrig;
    let s = MountSettings {
        yaw: AxisSettings {
            max_rate: Some(2.0),
            max_accel: Some(4.0),
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    let parent = ParentPoses::fixed(Transform::IDENTITY);
    let aim = Aim::Angles { yaw: 1.5, pitch: 0.0 };
    let mut peak = 0.0f32;
    for i in 0..240 {
        let before = st.yaw_rate;
        let r = s.step(&mut st, m, &mut NoHooks, parent, &aim, DT).expect("step");
        assert!(near(st.yaw_rate - before, r.yaw_accel * DT, 1e-6));
        assert!(
            r.yaw_accel <= 4.0 * 1.0001 && r.yaw_accel >= -4.0 * 1.0001,
            "step {i}: {r:?}"
        );
        assert!(st.yaw <= 1.5 + 1e-4, "overshoot at step {i}: {}", st.yaw);
        peak = det_max(peak, st.yaw_rate);
    }
    assert!(near(peak, 2.0, 1e-6), "cruise at the rate cap: {peak}");
    assert!(near(st.yaw, 1.5, 1e-4), "{st:?}");
}

#[test]
fn pd_and_snap_and_hook_controllers() {
    let m = &PinnedLibm;
    let parent = ParentPoses::fixed(Transform::IDENTITY);
    let aim = Aim::Angles {
        yaw: 0.8,
        pitch: -0.2,
    };

    let pd = MountSettings {
        tracking: Tracking::Pd { kp: 100.0, kd: 20.0 },
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    for _ in 0..300 {
        pd.step(&mut st, m, &mut NoHooks, parent, &aim, DT).expect("step");
    }
    assert!(near(st.yaw, 0.8, 1e-3) && near(st.pitch, -0.2, 1e-3), "{st:?}");

    let snap = MountSettings {
        tracking: Tracking::Snap,
        yaw: AxisSettings {
            max_rate: Some(0.01),
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    snap.step(&mut st, m, &mut NoHooks, parent, &aim, DT)
        .expect("step");
    assert_eq!((st.yaw, st.pitch), (0.8, -0.2), "snap skips the caps");
    assert!(near(st.yaw_rate, 0.8 / DT, 1e-3));

    struct Half(u32);
    impl MountHooks for Half {
        fn track(&mut self, input: &TrackInput) -> f32 {
            self.0 += 1;
            0.5 * input.error / input.dt
        }
    }
    let hooked = MountSettings {
        tracking: Tracking::Hook,
        pitch: AxisSettings {
            max_rate: Some(1.0),
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    let mut h = Half(0);
    hooked.step(&mut st, m, &mut h, parent, &aim, DT).expect("step");
    assert_eq!(h.0, 2, "one call per axis");
    assert!(near(st.yaw, 0.4, 1e-6));
    assert!(near(st.pitch, -DT, 1e-6), "hook rate then the cap: {}", st.pitch);
}

#[test]
fn world_stabilization_holds_direction_on_yawing_parent_after_step_sample() {
    // Parent sample: AfterStep. The parent turns 0.5 rad/s about world Y and the mount holds its aim.
    for m in providers() {
        let s = MountSettings {
            stabilization: Stabilization::World,
            parent_sample: ParentSample::AfterStep,
            yaw: AxisSettings {
                max_rate: Some(3.0),
                ..AxisSettings::default()
            },
            ..MountSettings::default()
        };
        let mut st = MountState::at(0.3, 0.2);
        let mut heading = 0.0f32;
        // The first step has no stored frame, so it carries nothing and stores the frame it samples:
        // the held direction is the one at the first step's after pose.
        let start = s.muzzle(m, yaw_pose(m, Vec3::ZERO, 0.5 * DT), st.yaw, st.pitch);
        for i in 0..240 {
            let before = yaw_pose(m, Vec3::new(i as f32 * 0.1, 0.0, 0.0), heading);
            heading += 0.5 * DT;
            let after = yaw_pose(m, Vec3::new((i + 1) as f32 * 0.1, 0.0, 0.0), heading);
            let r = s
                .step(
                    &mut st,
                    m,
                    &mut NoHooks,
                    ParentPoses { before, after },
                    &Aim::Hold,
                    DT,
                )
                .expect("step");
            assert!(
                near_v(forward(r.muzzle), forward(start), 1e-4),
                "{} step {i}: {:?} vs {:?}",
                m.name(),
                forward(r.muzzle),
                forward(start)
            );
        }
        assert!(
            near(wrap_pi(st.yaw - (0.3 - 0.5 * 239.0 * DT)), 0.0, 1e-3),
            "{st:?}"
        );
    }
}

#[test]
fn world_stabilization_before_step_sample_lags_the_after_pose_by_one_tick() {
    // Parent sample: BeforeStep. The mount reads the pose before the body step, so the muzzle it
    // reports is held at that pose; seen at the after pose it trails by one tick of parent motion.
    let m = &PinnedLibm;
    let s = MountSettings {
        stabilization: Stabilization::World,
        parent_sample: ParentSample::BeforeStep,
        ..MountSettings::default()
    };
    let mut st = MountState::at(0.0, 0.0);
    let mut heading = 0.0f32;
    let rate = 0.5f32;
    for _ in 0..60 {
        let before = yaw_pose(m, Vec3::ZERO, heading);
        heading += rate * DT;
        let after = yaw_pose(m, Vec3::ZERO, heading);
        let r = s
            .step(
                &mut st,
                m,
                &mut NoHooks,
                ParentPoses { before, after },
                &Aim::Hold,
                DT,
            )
            .expect("step");
        assert!(near_v(forward(r.muzzle), Vec3::new(0.0, 0.0, -1.0), 1e-4));
        let seen = s.muzzle(m, after, st.yaw, st.pitch);
        let lag = s.angles_of(m, forward(seen), 0.0, 0.0).0;
        assert!(near(lag, rate * DT, 1e-4), "{lag}");
    }
}

#[test]
fn parent_stabilization_turns_with_the_parent() {
    let m = &PortableTrig;
    let s = MountSettings::default();
    let mut st = MountState::at(0.0, 0.0);
    let mut heading = 0.0f32;
    for _ in 0..30 {
        heading += 0.5 * DT;
        let pose = yaw_pose(m, Vec3::ZERO, heading);
        s.step(&mut st, m, &mut NoHooks, ParentPoses::fixed(pose), &Aim::Hold, DT)
            .expect("step");
    }
    assert_eq!((st.yaw, st.pitch), (0.0, 0.0));
}

#[test]
fn world_stabilization_respects_the_yaw_stop() {
    let m = &PinnedLibm;
    let s = MountSettings {
        stabilization: Stabilization::World,
        yaw: AxisSettings {
            limit: AngleLimit::Symmetric { half_range: 0.2 },
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::at(0.0, 0.0);
    let mut heading = 0.0f32;
    for _ in 0..120 {
        heading += 1.0 * DT;
        let pose = yaw_pose(m, Vec3::ZERO, heading);
        s.step(&mut st, m, &mut NoHooks, ParentPoses::fixed(pose), &Aim::Hold, DT)
            .expect("step");
        assert!((-0.2..=0.2).contains(&st.yaw));
    }
    assert_eq!(st.yaw, -0.2);
}

#[test]
fn point_aim_with_linear_lead_points_at_the_intercept() {
    for m in providers() {
        let speed = 50.0;
        let s = MountSettings {
            tracking: Tracking::Snap,
            lead: LeadRule::Linear {
                projectile_speed: speed,
                iterations: 16,
            },
            ..MountSettings::default()
        };
        let target = TargetState {
            position: Vec3::new(20.0, 5.0, -40.0),
            velocity: Vec3::new(-8.0, 0.0, 3.0),
            acceleration: Vec3::new(0.0, -1.0, 0.0),
        };
        let mut st = MountState::default();
        let r = s
            .step(
                &mut st,
                m,
                &mut NoHooks,
                ParentPoses::fixed(Transform::IDENTITY),
                &Aim::Point(target),
                DT,
            )
            .expect("step");
        // The intercept: a time t where the projectile from the origin meets the target.
        let mut t = 0.0f32;
        for _ in 0..64 {
            let p = target.position + target.velocity.scale(t) + target.acceleration.scale(0.5 * t * t);
            t = DetMath::sqrt(m, p.length_squared()) / speed;
        }
        let p = target.position + target.velocity.scale(t) + target.acceleration.scale(0.5 * t * t);
        let want = p.scale(1.0 / DetMath::sqrt(m, p.length_squared()));
        assert!(
            near_v(forward(r.muzzle), want, 1e-4),
            "{}: {:?} vs {want:?}",
            m.name(),
            forward(r.muzzle)
        );

        // Direct lead aims at the position itself.
        let s = MountSettings {
            lead: LeadRule::Direct,
            ..s
        };
        let r = s
            .step(
                &mut st,
                m,
                &mut NoHooks,
                ParentPoses::fixed(Transform::IDENTITY),
                &Aim::Point(target),
                DT,
            )
            .expect("step");
        let pos = target.position;
        let want = pos.scale(1.0 / DetMath::sqrt(m, pos.length_squared()));
        assert!(near_v(forward(r.muzzle), want, 1e-5));
    }
}

#[test]
fn lead_hook_and_adjust_hook_are_called() {
    struct Lead {
        seen_muzzle: Option<Vec3>,
        adjusted: u32,
    }
    impl MountHooks for Lead {
        fn lead_aim(&mut self, muzzle: Vec3, target: &TargetState) -> Vec3 {
            self.seen_muzzle = Some(muzzle);
            target.position + Vec3::new(0.0, 10.0, 0.0)
        }
        fn adjust(&mut self, state: &mut MountState, _dt: f32) {
            self.adjusted += 1;
            state.yaw_rate = 0.0;
        }
    }
    let m = &PinnedLibm;
    let s = MountSettings {
        tracking: Tracking::Snap,
        lead: LeadRule::Hook,
        muzzle_offset: Vec3::new(0.0, 0.0, -1.0),
        ..MountSettings::default()
    };
    let mut h = Lead {
        seen_muzzle: None,
        adjusted: 0,
    };
    let mut st = MountState::default();
    let target = TargetState {
        position: Vec3::new(0.0, 0.0, -10.0),
        ..TargetState::default()
    };
    s.step(
        &mut st,
        m,
        &mut h,
        ParentPoses::fixed(Transform::IDENTITY),
        &Aim::Point(target),
        DT,
    )
    .expect("step");
    assert_eq!(h.seen_muzzle, Some(Vec3::new(0.0, 0.0, -1.0)));
    assert!(near(st.pitch, PI / 4.0, 1e-6), "{}", st.pitch);
    assert_eq!(h.adjusted, 1);
    assert_eq!(st.yaw_rate, 0.0);
}

#[test]
fn reaction_torque_opposes_the_drive_acceleration() {
    let m = &PinnedLibm;
    let s = MountSettings {
        yaw: AxisSettings {
            max_accel: Some(3.0),
            inertia: 2.0,
            ..AxisSettings::default()
        },
        pitch: AxisSettings {
            inertia: 1.0,
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    let r = s
        .step(
            &mut st,
            m,
            &mut NoHooks,
            ParentPoses::fixed(Transform::IDENTITY),
            &Aim::Angles { yaw: 1.0, pitch: 0.0 },
            DT,
        )
        .expect("step");
    assert!(near(r.yaw_accel, 3.0, 1e-4), "{r:?}");
    assert!(
        near_v(r.reaction_torque, Vec3::new(0.0, -6.0, 0.0), 1e-3),
        "{r:?}"
    );
}

#[test]
fn recoil_pushes_back_along_the_barrel() {
    let m = &PinnedLibm;
    let s = MountSettings::default();
    let t = s.muzzle(m, Transform::IDENTITY, PI / 2.0, 0.0);
    assert!(near_v(recoil_impulse(t, 3.0), Vec3::new(3.0, 0.0, 0.0), 1e-5));
}

#[test]
fn validate_refuses_bad_constants() {
    assert!(MountSettings::default().validate().is_ok());
    let bad = [
        MountSettings {
            yaw: AxisSettings {
                max_rate: Some(0.0),
                ..AxisSettings::default()
            },
            ..MountSettings::default()
        },
        MountSettings {
            pitch: AxisSettings {
                limit: AngleLimit::Asymmetric { min: 1.0, max: -1.0 },
                ..AxisSettings::default()
            },
            ..MountSettings::default()
        },
        MountSettings {
            tracking: Tracking::Pd { kp: -1.0, kd: 0.0 },
            ..MountSettings::default()
        },
        MountSettings {
            lead: LeadRule::Linear {
                projectile_speed: 10.0,
                iterations: MAX_LEAD_ITERATIONS + 1,
            },
            ..MountSettings::default()
        },
        MountSettings {
            muzzle_offset: Vec3::new(f32::NAN, 0.0, 0.0),
            ..MountSettings::default()
        },
    ];
    let fields: Vec<&str> = bad
        .iter()
        .filter_map(|s| s.validate().err())
        .map(|e| e.field)
        .collect();
    assert_eq!(
        fields,
        [
            "yaw.max_rate",
            "pitch.limit",
            "tracking.kp",
            "lead.iterations",
            "muzzle_offset"
        ]
    );
}

fn scenario() -> (MountSettings, Vec<(ParentPoses, Aim)>) {
    let m = &PinnedLibm;
    let s = MountSettings {
        stabilization: Stabilization::World,
        yaw: AxisSettings {
            max_rate: Some(1.5),
            max_accel: Some(6.0),
            inertia: 3.0,
            ..AxisSettings::default()
        },
        pitch: AxisSettings {
            limit: AngleLimit::Asymmetric { min: -0.15, max: 1.1 },
            max_rate: Some(1.0),
            max_accel: Some(4.0),
            inertia: 1.0,
            ..AxisSettings::default()
        },
        lead: LeadRule::Linear {
            projectile_speed: 80.0,
            iterations: 4,
        },
        inner_offset: Vec3::new(0.0, 0.4, 0.0),
        muzzle_offset: Vec3::new(0.0, 0.0, -2.5),
        ..MountSettings::default()
    };
    let mut ticks = Vec::new();
    let mut heading = 0.0f32;
    for i in 0..300 {
        let before = yaw_pose(m, Vec3::new(i as f32 * 0.05, 0.0, 0.0), heading);
        heading += 0.3 * DT;
        let after = yaw_pose(m, Vec3::new((i + 1) as f32 * 0.05, 0.0, 0.0), heading);
        let aim = if i % 100 < 70 {
            Aim::Point(TargetState {
                position: Vec3::new(30.0 - i as f32 * 0.2, 3.0, -25.0),
                velocity: Vec3::new(-12.0, 0.0, 0.0),
                acceleration: Vec3::ZERO,
            })
        } else {
            Aim::Hold
        };
        ticks.push((ParentPoses { before, after }, aim));
    }
    (s, ticks)
}

#[test]
fn restore_then_step_equals_the_straight_run() {
    let (s, ticks) = scenario();
    for m in providers() {
        let mut straight = MountState::default();
        let mut saved = Vec::new();
        for (i, (poses, aim)) in ticks.iter().enumerate() {
            if i == 137 {
                saved = snapshot(&straight, i as u64).expect("snapshot");
            }
            s.step(&mut straight, m, &mut NoHooks, *poses, aim, DT)
                .expect("step");
        }
        let (tick, mut resumed) = restore::<MountState>(&saved).expect("restore");
        assert_eq!(tick, 137);
        for (poses, aim) in &ticks[137..] {
            s.step(&mut resumed, m, &mut NoHooks, *poses, aim, DT)
                .expect("step");
        }
        assert_eq!(resumed.state_hash(), straight.state_hash(), "{}", m.name());
        assert_eq!(
            snapshot(&resumed, 0).expect("snapshot"),
            snapshot(&straight, 0).expect("snapshot")
        );
    }
}

#[test]
fn load_refuses_a_non_finite_state() {
    let st = MountState {
        yaw: f32::NAN,
        ..MountState::default()
    };
    let bytes = snapshot(&st, 1).expect("snapshot");
    let err = restore::<MountState>(&bytes).expect_err("non-finite refused");
    assert_eq!(err.code(), "bad_value");
}

#[test]
fn state_hash_sees_every_field() {
    let base = MountState::default();
    let variants = [
        MountState { yaw: 1.0, ..base },
        MountState { pitch: 1.0, ..base },
        MountState {
            yaw_rate: 1.0,
            ..base
        },
        MountState {
            pitch_rate: 1.0,
            ..base
        },
        MountState {
            target_yaw: 1.0,
            ..base
        },
        MountState {
            target_pitch: 1.0,
            ..base
        },
        MountState {
            last_frame_q: Quaternion::new(Vec3::X, 0.0),
            ..base
        },
        MountState {
            frame_valid: true,
            ..base
        },
    ];
    for v in variants {
        assert_ne!(v.state_hash(), base.state_hash(), "{v:?}");
    }
}

#[test]
fn wrap_crosses_seam_with_hold_without_extra_turn() {
    let m = &PinnedLibm;
    let s = MountSettings {
        yaw: AxisSettings {
            max_rate: Some(2.0),
            wrap: AngleWrap::Wrap,
            target_rule: TargetRule::Nearest,
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let parent = ParentPoses::fixed(Transform::IDENTITY);
    let mut st = MountState::at(3.0, 0.0);
    // Tick 1 sets a target across the +π/-π seam (+0.283 rad away); remaining ticks hold it.
    s.step(
        &mut st,
        m,
        &mut NoHooks,
        parent,
        &Aim::Angles {
            yaw: -3.0,
            pitch: 0.0,
        },
        DT,
    )
    .expect("step");
    for _ in 0..60 {
        s.step(&mut st, m, &mut NoHooks, parent, &Aim::Hold, DT)
            .expect("step");
    }
    assert!(near(st.yaw, -3.0, 1e-4), "arrived across seam: {st:?}");
    assert!(near(st.yaw_rate, 0.0, 1e-5), "stopped after crossing: {st:?}");
}

#[test]
fn world_stabilization_holds_direction_across_full_turn_with_wrap() {
    let m = &PortableTrig;
    let s = MountSettings {
        stabilization: Stabilization::World,
        parent_sample: ParentSample::AfterStep,
        yaw: AxisSettings {
            max_rate: Some(4.0),
            wrap: AngleWrap::Wrap,
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::at(0.3, 0.15);
    let mut heading = 0.0f32;
    let spin = 1.5f32;
    let start = s.muzzle(m, yaw_pose(m, Vec3::ZERO, spin * DT), st.yaw, st.pitch);
    // 400 ticks at 1.5 rad/s = 10 rad (> 1.5 full revolutions), crossing ±π more than once.
    for i in 0..400 {
        let before = yaw_pose(m, Vec3::ZERO, heading);
        heading += spin * DT;
        let after = yaw_pose(m, Vec3::ZERO, heading);
        let r = s
            .step(
                &mut st,
                m,
                &mut NoHooks,
                ParentPoses { before, after },
                &Aim::Hold,
                DT,
            )
            .expect("step");
        assert!(
            near_v(forward(r.muzzle), forward(start), 5e-4),
            "step {i}: {:?} vs {:?}",
            forward(r.muzzle),
            forward(start)
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Turn reduction, the finite contract, the aim threshold and the stop flags.
// ---------------------------------------------------------------------------------------------

/// Exact expected reductions modulo the f32 `TAU`: `(x bits, wrap_pi(x) bits)`. The pairs come from
/// exact rational arithmetic (`x - TAU·floor(x/TAU + 1/2)`, `TAU` the f32 constant; every result is an
/// exactly representable `f32`): `±π` and their neighbours, `±TAU` and its neighbours, powers of two,
/// `1.0e30`, `1.0e38`, `f32::MAX`, random patterns over every exponent, tiny remainders and
/// remainders next to `±π`.
const WRAP_VECTORS: [(u32, u32); 111] = [
    (0x00000000, 0x00000000),
    (0x80000000, 0x80000000),
    (0x3f800000, 0x3f800000),
    (0xbf800000, 0xbf800000),
    (0x40490fdb, 0xc0490fdb),
    (0xc0490fdb, 0xc0490fdb),
    (0x40490fda, 0x40490fda),
    (0xc0490fda, 0xc0490fda),
    (0x40490fdc, 0xc0490fda),
    (0xc0490fdc, 0x40490fda),
    (0x40c90fdb, 0x00000000),
    (0xc0c90fdb, 0x80000000),
    (0x40c90fda, 0xb5000000),
    (0xc0c90fda, 0x35000000),
    (0x40c90fdc, 0x35000000),
    (0xc0c90fdc, 0xb5000000),
    (0x3fc90fdb, 0x3fc90fdb),
    (0xbfc90fdb, 0xbfc90fdb),
    (0x4377f000, 0x40392b46),
    (0xc377f000, 0xc0392b46),
    (0x42c80000, 0xbf07ed80),
    (0xc2c80000, 0x3f07ed80),
    (0x7149f2ca, 0x3ea10130),
    (0xf149f2ca, 0xbea10130),
    (0x7e967699, 0x3f87c46c),
    (0xfe967699, 0xbf87c46c),
    (0x7f7fffff, 0x3fddb0f8),
    (0xff7fffff, 0xbfddb0f8),
    (0x73000000, 0xc039ba02),
    (0xf3000000, 0x4039ba02),
    (0x7e800000, 0xbf824dc4),
    (0xfe800000, 0x3f824dc4),
    (0x4b800000, 0xbfae2fec),
    (0x4b7fffff, 0xc01717f6),
    (0x4b000001, 0xc0349bd6),
    (0x4e6e6b28, 0xc0078372),
    (0x501502f9, 0xc014c352),
    (0x4f000000, 0x3fdef9d0),
    (0x4e000000, 0x3edef9d0),
    (0xdaeb8ebd, 0x4040d1c0),
    (0x685bd851, 0xbf55f738),
    (0xdd9af44c, 0xc01a6d7c),
    (0xd1ea2fa4, 0x402c312c),
    (0x6b82bddd, 0xbf98b1c4),
    (0x7b17a39e, 0xc00282fc),
    (0x4f7580cd, 0xbfb116ac),
    (0xc8b045b9, 0x3f6c7e80),
    (0xc351e0a7, 0xc022134a),
    (0xceca0ca0, 0x3f3687d8),
    (0x584df3c8, 0x40161962),
    (0xe0b6e30f, 0xc03de05a),
    (0x68219521, 0xbf089238),
    (0xf9011314, 0x3fc1d988),
    (0x65be34ae, 0xc0287b38),
    (0x6568525f, 0x3fa637d8),
    (0x7426b628, 0xc038fce2),
    (0xe61c980e, 0x4028cdbe),
    (0xf330a10b, 0xbeecbe00),
    (0x553d574d, 0x3eff1a50),
    (0xd0d3aac1, 0x3fac49cc),
    (0x5800058a, 0x400e8b14),
    (0xcb88bb30, 0xbfc26330),
    (0xe2b445a3, 0x3f9aac60),
    (0x42381838, 0x4002a586),
    (0xc112b40f, 0xc038b086),
    (0x475b2af9, 0xbfefd558),
    (0xcc27fdba, 0x40377608),
    (0x5f952dda, 0xbe4dbb20),
    (0xc764b044, 0x401d3a84),
    (0x6354374e, 0xc001fff6),
    (0x5192725a, 0x3e6a2c20),
    (0x5a015063, 0xbff4e59c),
    (0xccd9e666, 0x403ee5b2),
    (0x47500cf7, 0xbfcc9b3c),
    (0xc3e6acee, 0xc02b6c1a),
    (0xeaa54832, 0xbf97271c),
    (0x64c1c89a, 0xbf8bb9f8),
    (0xc5c3c0b6, 0x3e7cfce0),
    (0x6f738d74, 0xbec0e720),
    (0xd34440ff, 0xbfb50414),
    (0xd3f73e92, 0xc038209a),
    (0xd379bb36, 0x3dd5afc0),
    (0xfa0b9fbc, 0x401fff96),
    (0xdc931e17, 0x3fc1ea30),
    (0x720f86bf, 0xbfe12598),
    (0xd73f0b44, 0x3e0d6a80),
    (0xd923dd6b, 0x4011a344),
    (0x4304b698, 0x3f443048),
    (0xd2e3d818, 0xbf0216e0),
    (0xd38ae9a8, 0xbf627fc8),
    (0x7508bb12, 0xbfba1244),
    (0x483b9e4a, 0x3e466aa0),
    (0x56f288bf, 0xc02c8b06),
    (0xcd388e7c, 0xc017fd4c),
    (0x657db3a2, 0x3fd8333c),
    (0xe4cf9933, 0x3a1ae000),
    (0xc79d5fc9, 0x39a20000),
    (0x5229bee2, 0x3a17e000),
    (0xf9b032a7, 0x3a10c000),
    (0x728a9cf8, 0x3a344000),
    (0x50473344, 0x3a316000),
    (0xc1c90de9, 0x3a790000),
    (0xf9f3ad0b, 0xb8ee0000),
    (0xcd816f04, 0x40490fca),
    (0x66c73cb5, 0x40490fd6),
    (0x792f61f6, 0xc0490fca),
    (0xfcffa38a, 0xc0490fce),
    (0xc30d5f26, 0x40490fda),
    (0xeffce0d3, 0xc0490fb4),
    (0xc0490ff0, 0x40490fc6),
    (0x57ed0370, 0xc0490fd0),
];

struct Xor(u64);

impl Xor {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[test]
fn wrap_pi_reduces_every_finite_angle_exactly() {
    for (xb, rb) in WRAP_VECTORS {
        let x = f32::from_bits(xb);
        let r = wrap_pi(x);
        assert_eq!(r.to_bits(), rb, "wrap_pi({x:e}, bits {xb:#010x})");
        assert!(
            (-PI..PI).contains(&r),
            "wrap_pi({x:e}) = {r:e} is outside [-π, π)"
        );
        // `wrap_pi(π) = -π` and `wrap_pi(-π) = -π`, the one pair where the reduction is not odd.
        if x.abs() != PI {
            assert_eq!(
                wrap_pi(-x).to_bits(),
                rb ^ 0x8000_0000,
                "wrap_pi({:e}): the sign of the input is applied last",
                -x
            );
        }
    }
}

/// An independent reference below `2^28`: `TAU` and `x` are exact in `f64`, the quotient `x / TAU`
/// rounds once and is at least `1 / (2 · 0xC90FDB)` from every half-integer (its numerator
/// `2m·2^e - (2j+1)·0xC90FDB` is a nonzero integer), so `k` is right, `k · TAU` is exact below
/// `2^29`, and the difference is the exact `f32` result.
fn wrap_reference(x: f32) -> f32 {
    let (x, tau) = (f64::from(x), f64::from(TAU));
    let k = (x / tau + 0.5).floor();
    (x - k * tau) as f32
}

#[test]
fn wrap_pi_matches_an_f64_reference_below_2_to_28() {
    let mut g = Xor(0x9e37_79b9_7f4a_7c15);
    // `x = m · 2^e` with a 24-bit `m` is below `2^(e+24)`, so `e ≤ 4` keeps `x` below `2^28`.
    for e in -22..=4 {
        for _ in 0..4000 {
            let bits = (((150 + e) as u32) << 23) | ((g.next() & 0x007F_FFFF) as u32);
            let x = f32::from_bits(bits);
            let x = if g.next() & 1 == 1 { -x } else { x };
            assert_eq!(
                wrap_pi(x).to_bits(),
                wrap_reference(x).to_bits(),
                "wrap_pi({x:e})"
            );
        }
    }
}

#[test]
fn wrap_pi_domain_identity_and_turn_count() {
    assert!(wrap_pi(f32::NAN).is_nan());
    assert!(wrap_pi(f32::INFINITY).is_nan());
    assert!(wrap_pi(f32::NEG_INFINITY).is_nan());
    // Every angle of [-π, π) is its own reduction, signed zeros included.
    for i in -3000..=3000 {
        let x = i as f32 * 0.001;
        assert_eq!(wrap_pi(x).to_bits(), x.to_bits(), "{x:e}");
    }
    assert_eq!(wrap_pi(-PI).to_bits(), (-PI).to_bits());
    assert_eq!(wrap_pi(-0.0).to_bits(), (-0.0f32).to_bits());
    // The reduction is modulo the significand of the f32 constant.
    assert_eq!(TAU.to_bits() & 0x007F_FFFF | 0x0080_0000, 0x00C9_0FDB);
    assert_eq!(turns_cover(0.0), 0.0);
    assert_eq!(turns_cover(-0.0), 0.0);
    assert_eq!(turns_cover(TAU), 1.0);
    assert_eq!(turns_cover(3.0 * TAU + 0.5), 4.0);
    assert_eq!(turns_cover(3.0 * TAU - 0.5), 3.0);
    assert!(turns_cover(f32::MAX).is_finite());
    for i in 1..4000 {
        let d = i as f32 * 0.01;
        let want = (-((-(d as f64 / TAU as f64)).floor())) as f32;
        assert_eq!(turns_cover(d), want, "{d}");
    }
}

#[test]
fn nearest_target_of_a_huge_raw_angle_stays_inside_the_range() {
    let unlimited = (f32::NEG_INFINITY, f32::INFINITY);
    let huge = [
        1.0e30f32,
        -1.0e30,
        f32::from_bits(0x7300_0000),
        f32::from_bits(0x7F7F_FFFF),
        -f32::from_bits(0x7F7F_FFFF),
    ];
    for raw in huge {
        let t = select_target(TargetRule::Nearest, raw, 0.0, unlimited.0, unlimited.1);
        assert_eq!(t.to_bits(), wrap_pi(raw).to_bits(), "raw {raw:e}");
        let t = select_target(TargetRule::Nearest, raw, 0.3, unlimited.0, unlimited.1);
        assert_eq!(t, 0.3 + wrap_pi(raw - 0.3), "raw {raw:e}");
        assert_eq!(
            select_target(TargetRule::Direct, raw, 0.0, unlimited.0, unlimited.1),
            raw
        );
        for (lo, hi) in [
            (-1.0f32, 1.0f32),
            (-5.0, 5.0),
            (-1.0e30, 1.0),
            (-1.0, 1.0e30),
            (0.0, 1.0),
        ] {
            for current in [0.0f32, 0.3, -2.9, 7.0] {
                let t = select_target(TargetRule::Nearest, raw, current, lo, hi);
                assert!(
                    t.is_finite() && (lo..=hi).contains(&t),
                    "Nearest raw {raw:e} current {current} in [{lo}, {hi}] gave {t:e}"
                );
                let t = select_target(TargetRule::Direct, raw, current, lo, hi);
                assert!(
                    (lo..=hi).contains(&t),
                    "Direct raw {raw:e} in [{lo}, {hi}] gave {t:e}"
                );
            }
        }
    }
    // The endpoints of the half-open interval and their neighbours, both target rules, negative turns.
    let (pi_down, pi_up) = (f32::from_bits(0x4049_0FDA), f32::from_bits(0x4049_0FDC));
    for raw in [-pi_up, -PI, -pi_down, pi_down, PI, pi_up] {
        for current in [0.0f32, 0.5, -0.5] {
            let t = select_target(TargetRule::Nearest, raw, current, unlimited.0, unlimited.1);
            assert_eq!(t, current + wrap_pi(raw - current), "raw {raw:e}");
            for (lo, hi) in [(-1.0f32, 1.0f32), (0.0, PI), (-PI, PI)] {
                let t = select_target(TargetRule::Nearest, raw, current, lo, hi);
                assert!((lo..=hi).contains(&t), "raw {raw:e} in [{lo}, {hi}] gave {t:e}");
                let t = select_target(TargetRule::Direct, raw, current, lo, hi);
                assert!((lo..=hi).contains(&t), "raw {raw:e} in [{lo}, {hi}] gave {t:e}");
            }
        }
    }
    // `π` and `-π` are the same direction to a range that holds both.
    assert_eq!(select_target(TargetRule::Nearest, PI, 0.0, -PI, PI), -PI);
    assert_eq!(select_target(TargetRule::Direct, PI, 0.0, -PI, PI), PI);
}

#[test]
fn a_huge_finite_target_angle_ends_inside_the_half_open_range() {
    let parent = ParentPoses::fixed(Transform::IDENTITY);
    for m in providers() {
        for (tracking, rule) in [
            (Tracking::RateLimited, TargetRule::Nearest),
            (Tracking::Snap, TargetRule::Nearest),
            (Tracking::RateLimited, TargetRule::Direct),
            (Tracking::Snap, TargetRule::Direct),
        ] {
            let s = MountSettings {
                tracking,
                yaw: AxisSettings {
                    target_rule: rule,
                    ..AxisSettings::default()
                },
                pitch: AxisSettings {
                    target_rule: rule,
                    ..AxisSettings::default()
                },
                ..MountSettings::default()
            };
            let mut st = MountState::default();
            s.step(
                &mut st,
                m,
                &mut NoHooks,
                parent,
                &Aim::Angles {
                    yaw: 1.0e30,
                    pitch: -1.0e30,
                },
                1.0,
            )
            .expect("step");
            assert!(
                (-PI..PI).contains(&st.yaw) && (-PI..PI).contains(&st.pitch),
                "{} {tracking:?} {rule:?}: {st:?}",
                m.name()
            );
            // The stored target moved with the angle: the error is zero and the next step holds.
            assert_eq!(st.target_yaw, st.yaw, "{} {tracking:?} {rule:?}", m.name());
            assert_eq!(st.target_pitch, st.pitch, "{} {tracking:?} {rule:?}", m.name());
            let held = st;
            s.step(&mut st, m, &mut NoHooks, parent, &Aim::Hold, 1.0)
                .expect("step");
            assert_eq!((st.yaw, st.pitch), (held.yaw, held.pitch));
        }
    }
}

#[test]
fn wrap_keeps_the_clamped_angle_when_the_joint_range_wins() {
    let m = &PinnedLibm;
    let parent = ParentPoses::fixed(Transform::IDENTITY);
    let stop_at_pi = AxisSettings {
        limit: AngleLimit::Asymmetric { min: 0.0, max: PI },
        target_rule: TargetRule::Direct,
        ..AxisSettings::default()
    };
    // Both axes: `+π` is the stop, and `-π` is outside the range, so the stop stays.
    let s = MountSettings {
        tracking: Tracking::Snap,
        yaw: stop_at_pi,
        pitch: stop_at_pi,
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    let r = s
        .step(
            &mut st,
            m,
            &mut NoHooks,
            parent,
            &Aim::Angles { yaw: PI, pitch: PI },
            DT,
        )
        .expect("step");
    assert_eq!((st.yaw, st.pitch), (PI, PI), "{st:?}");
    assert!(!r.yaw_at_limit && !r.pitch_at_limit);
    // With `-π` in the range the stop wraps to it.
    let s = MountSettings {
        tracking: Tracking::Snap,
        yaw: AxisSettings {
            limit: AngleLimit::Symmetric { half_range: PI },
            target_rule: TargetRule::Direct,
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    s.step(
        &mut st,
        m,
        &mut NoHooks,
        parent,
        &Aim::Angles {
            yaw: 10.0,
            pitch: 0.0,
        },
        DT,
    )
    .expect("step");
    assert_eq!((st.yaw, st.target_yaw), (-PI, -PI), "{st:?}");
    // A range that spans the half-open interval wraps into it.
    let s = MountSettings {
        tracking: Tracking::Snap,
        yaw: AxisSettings {
            limit: AngleLimit::Asymmetric { min: -4.0, max: 4.0 },
            target_rule: TargetRule::Direct,
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    s.step(
        &mut st,
        m,
        &mut NoHooks,
        parent,
        &Aim::Angles { yaw: 3.5, pitch: 0.0 },
        DT,
    )
    .expect("step");
    assert_eq!((st.yaw, st.target_yaw), (wrap_pi(3.5), wrap_pi(3.5)), "{st:?}");
}

#[test]
fn wrap_keeps_the_angle_inside_a_hook_range_that_leaves_the_half_open_interval() {
    let m = &PinnedLibm;
    let parent = ParentPoses::fixed(Transform::IDENTITY);
    struct Deck;
    impl MountHooks for Deck {
        fn limit_range(&mut self, axis: Axis, _yaw: f32, _pitch: f32) -> (f32, f32) {
            match axis {
                Axis::Yaw => (0.0, f32::INFINITY),
                Axis::Pitch => (-4.0, 4.0),
            }
        }
    }
    let s = MountSettings {
        tracking: Tracking::Snap,
        yaw: AxisSettings {
            limit: AngleLimit::Hook,
            target_rule: TargetRule::Direct,
            ..AxisSettings::default()
        },
        pitch: AxisSettings {
            limit: AngleLimit::Hook,
            target_rule: TargetRule::Direct,
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::default();
    s.step(
        &mut st,
        m,
        &mut Deck,
        parent,
        &Aim::Angles {
            yaw: 3.5,
            pitch: -3.5,
        },
        DT,
    )
    .expect("step");
    // Yaw: no equivalent of 3.5 lies in [0, +∞], so the driven angle stays (the range wins).
    // Pitch: -2.78 lies in [-4, 4], so the driven angle is reduced.
    assert_eq!(
        (st.yaw, st.pitch, st.target_yaw, st.target_pitch),
        (3.5, wrap_pi(-3.5), 3.5, wrap_pi(-3.5)),
        "{st:?}"
    );
}

#[test]
fn a_stabilization_clamp_sets_the_stop_flag() {
    let m = &PinnedLibm;
    let s = MountSettings {
        stabilization: Stabilization::World,
        yaw: AxisSettings {
            limit: AngleLimit::Symmetric { half_range: 0.2 },
            ..AxisSettings::default()
        },
        pitch: AxisSettings {
            limit: AngleLimit::Symmetric { half_range: 0.2 },
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::at(0.0, 0.0);
    // The first step only stores the frame.
    let r = s
        .step(
            &mut st,
            m,
            &mut NoHooks,
            ParentPoses::fixed(Transform::IDENTITY),
            &Aim::Hold,
            DT,
        )
        .expect("step");
    assert!(!r.yaw_at_limit && !r.pitch_at_limit, "{r:?}");
    assert!(st.frame_valid);
    // The parent turns away by more than the yaw stop: the carried yaw and its held target are
    // clamped in stage 2, the drive then has nothing to clamp, and the flag must still be set.
    let turned = yaw_pose(m, Vec3::ZERO, -0.5);
    let r = s
        .step(
            &mut st,
            m,
            &mut NoHooks,
            ParentPoses::fixed(turned),
            &Aim::Hold,
            DT,
        )
        .expect("step");
    assert_eq!((st.yaw, st.target_yaw), (0.2, 0.2), "{st:?}");
    assert!(r.yaw_at_limit, "{r:?}");
    assert!(!r.pitch_at_limit, "{r:?}");
    // The same for pitch: the parent pitches up, the mount pitches down onto its lower stop.
    let tilted = Transform::new(Vec3::ZERO, axis_quat(m, Vec3::X, 0.5));
    let r = s
        .step(
            &mut st,
            m,
            &mut NoHooks,
            ParentPoses::fixed(tilted),
            &Aim::Hold,
            DT,
        )
        .expect("step");
    assert!(st.pitch <= -0.2 + 1.0e-6, "{st:?}");
    assert!(r.pitch_at_limit, "{r:?}");
}

#[test]
fn step_refuses_what_is_not_finite_and_leaves_the_state() {
    let m = &PinnedLibm;
    let s = MountSettings::default();
    let fixed = ParentPoses::fixed(Transform::IDENTITY);
    let bad_point = |v: Vec3| {
        Aim::Point(TargetState {
            position: v,
            velocity: Vec3::new(f32::NAN, 0.0, 0.0),
            acceleration: Vec3::new(0.0, f32::NAN, 0.0),
        })
    };
    let nan_q = Quaternion::new(Vec3::X, f32::NAN);
    let cases: Vec<(MountState, ParentPoses, Aim, f32, &str)> = vec![
        (
            MountState::default(),
            fixed,
            Aim::Angles {
                yaw: f32::NAN,
                pitch: 0.0,
            },
            DT,
            "aim.yaw",
        ),
        (
            MountState::default(),
            fixed,
            Aim::Angles {
                yaw: 0.0,
                pitch: f32::INFINITY,
            },
            DT,
            "aim.pitch",
        ),
        (
            MountState::default(),
            fixed,
            bad_point(Vec3::new(1.0, f32::NEG_INFINITY, 1.0)),
            DT,
            "aim.position",
        ),
        (
            MountState::default(),
            fixed,
            Aim::Point(TargetState {
                velocity: Vec3::new(f32::NAN, 0.0, 0.0),
                ..TargetState::default()
            }),
            DT,
            "aim.velocity",
        ),
        (
            MountState::default(),
            fixed,
            Aim::Point(TargetState {
                acceleration: Vec3::new(0.0, f32::NAN, 0.0),
                ..TargetState::default()
            }),
            DT,
            "aim.acceleration",
        ),
        (
            MountState {
                pitch_rate: f32::NAN,
                ..MountState::default()
            },
            fixed,
            Aim::Hold,
            DT,
            "state.pitch_rate",
        ),
        (
            MountState {
                last_frame_q: nan_q,
                ..MountState::default()
            },
            fixed,
            Aim::Hold,
            DT,
            "state.frame_rotation",
        ),
        (
            MountState::default(),
            ParentPoses {
                before: Transform::new(Vec3::new(f32::NEG_INFINITY, 0.0, 0.0), Quaternion::IDENTITY),
                after: Transform::IDENTITY,
            },
            Aim::Hold,
            DT,
            "parent.before",
        ),
        (
            MountState::default(),
            ParentPoses {
                before: Transform::IDENTITY,
                after: Transform::new(Vec3::ZERO, Quaternion::new(Vec3::X, f32::INFINITY)),
            },
            Aim::Hold,
            DT,
            "parent.after",
        ),
        (MountState::default(), fixed, Aim::Hold, 0.0, "dt"),
        (MountState::default(), fixed, Aim::Hold, -DT, "dt"),
        (MountState::default(), fixed, Aim::Hold, f32::NAN, "dt"),
        (MountState::default(), fixed, Aim::Hold, f32::INFINITY, "dt"),
    ];
    for (i, (st, parent, aim, dt, field)) in cases.into_iter().enumerate() {
        let mut st = st;
        let before = st;
        let e = s
            .step(&mut st, m, &mut NoHooks, parent, &aim, dt)
            .expect_err("refused");
        assert_eq!(e.field, field, "case {i}");
        assert_eq!(
            state_bits(&st),
            state_bits(&before),
            "case {i}: a refused step leaves the state"
        );
    }
    // A NaN raw target used to pick the upper range end (infinity when unlimited).
    let mut st = MountState::default();
    assert!(
        s.step(
            &mut st,
            m,
            &mut NoHooks,
            fixed,
            &Aim::Angles {
                yaw: f32::NAN,
                pitch: 0.0
            },
            DT
        )
        .is_err()
    );
    assert_eq!(st, MountState::default());
}

#[test]
fn step_refuses_a_hook_answer_that_is_not_finite() {
    let m = &PinnedLibm;
    let fixed = ParentPoses::fixed(Transform::IDENTITY);
    let hooked_limit = MountSettings {
        yaw: AxisSettings {
            limit: AngleLimit::Hook,
            ..AxisSettings::default()
        },
        pitch: AxisSettings {
            limit: AngleLimit::Hook,
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    struct NanRange;
    impl MountHooks for NanRange {
        fn limit_range(&mut self, _axis: Axis, _yaw: f32, _pitch: f32) -> (f32, f32) {
            (f32::NAN, 1.0)
        }
    }
    let mut st = MountState::default();
    let e = s_err(&hooked_limit, &mut st, m, &mut NanRange, fixed, DT);
    assert_eq!((e.field, st), ("yaw.limit", MountState::default()));
    struct TurnedRange;
    impl MountHooks for TurnedRange {
        fn limit_range(&mut self, _axis: Axis, _yaw: f32, _pitch: f32) -> (f32, f32) {
            (1.0, -1.0)
        }
    }
    let e = s_err(&hooked_limit, &mut st, m, &mut TurnedRange, fixed, DT);
    assert_eq!(e.field, "yaw.limit");
    struct NanTrack;
    impl MountHooks for NanTrack {
        fn track(&mut self, _input: &TrackInput) -> f32 {
            f32::NAN
        }
    }
    let e = s_err(
        &MountSettings {
            tracking: Tracking::Hook,
            ..MountSettings::default()
        },
        &mut st,
        m,
        &mut NanTrack,
        fixed,
        DT,
    );
    assert_eq!((e.field, st), ("hooks.track", MountState::default()));
    struct InfLead;
    impl MountHooks for InfLead {
        fn lead_aim(&mut self, _muzzle: Vec3, target: &TargetState) -> Vec3 {
            Vec3::new(f32::INFINITY, 0.0, 0.0) + target.position
        }
    }
    // The lead hook answers only for a point target.
    let e = MountSettings {
        lead: LeadRule::Hook,
        ..MountSettings::default()
    }
    .step(
        &mut st,
        m,
        &mut InfLead,
        fixed,
        &Aim::Point(TargetState {
            position: Vec3::new(0.0, 0.0, -10.0),
            ..TargetState::default()
        }),
        DT,
    )
    .expect_err("refused");
    assert_eq!((e.field, st), ("hooks.lead_aim", MountState::default()));
    struct BadAdjust;
    impl MountHooks for BadAdjust {
        fn adjust(&mut self, state: &mut MountState, _dt: f32) {
            state.target_yaw = f32::NEG_INFINITY;
        }
    }
    let e = s_err(&MountSettings::default(), &mut st, m, &mut BadAdjust, fixed, DT);
    assert_eq!((e.field, st), ("state.target_yaw", MountState::default()));
}

/// Every field of a state as its bit pattern, so a NaN field compares equal to itself.
fn state_bits(st: &MountState) -> ([u32; 10], bool) {
    let q = st.last_frame_q;
    (
        [
            st.yaw,
            st.pitch,
            st.yaw_rate,
            st.pitch_rate,
            st.target_yaw,
            st.target_pitch,
            q.v.x,
            q.v.y,
            q.v.z,
            q.s,
        ]
        .map(f32::to_bits),
        st.frame_valid,
    )
}

fn s_err<M: DetMath + ?Sized, H: MountHooks + ?Sized>(
    s: &MountSettings,
    st: &mut MountState,
    m: &M,
    hooks: &mut H,
    parent: ParentPoses,
    dt: f32,
) -> MountError {
    s.step(st, m, hooks, parent, &Aim::Angles { yaw: 1.0, pitch: 1.0 }, dt)
        .expect_err("refused")
}

#[test]
fn step_refuses_an_overflow_and_leaves_the_state() {
    let m = &PinnedLibm;
    // `TargetRule::Direct` keeps the `1e30` rad target unreduced, so `e / dt = 1e60` overflows `f32`:
    // the snap rate would be infinite. (The default nearest-turn rule reduces the target to at most
    // half a turn, which keeps the rate finite.)
    let s = MountSettings {
        tracking: Tracking::Snap,
        yaw: AxisSettings {
            target_rule: TargetRule::Direct,
            ..AxisSettings::default()
        },
        ..MountSettings::default()
    };
    let mut st = MountState::at(0.25, -0.25);
    let e = s
        .step(
            &mut st,
            m,
            &mut NoHooks,
            ParentPoses::fixed(Transform::IDENTITY),
            &Aim::Angles {
                yaw: 1.0e30,
                pitch: 0.0,
            },
            1.0e-30,
        )
        .expect_err("overflow refused");
    assert_eq!(e.field, "state.yaw_rate");
    assert_eq!(st, MountState::at(0.25, -0.25));
    // The same angles with a step length that keeps the arithmetic finite are accepted.
    s.step(
        &mut st,
        m,
        &mut NoHooks,
        ParentPoses::fixed(Transform::IDENTITY),
        &Aim::Angles {
            yaw: 1.0e30,
            pitch: 0.0,
        },
        1.0,
    )
    .expect("step");
}

#[test]
fn aim_degenerate_threshold_is_a_setting() {
    let parent = ParentPoses::fixed(Transform::IDENTITY);
    // At an identity frame the aim direction of a point `1e-18` m along `+X` is `(1e-18, 0, 0)`.
    let l2 = Vec3::new(1.0e-18, 0.0, 0.0).length_squared();
    let below = f32::from_bits(l2.to_bits() - 1);
    let target = TargetState {
        position: Vec3::new(1.0e-18, 0.0, 0.0),
        ..TargetState::default()
    };
    for m in providers() {
        let at = |aim_degenerate_sq: f32| {
            let s = MountSettings {
                tracking: Tracking::Snap,
                gimbal_epsilon: 0.0,
                aim_degenerate_sq,
                ..MountSettings::default()
            };
            let mut st = MountState::default();
            s.step(&mut st, m, &mut NoHooks, parent, &Aim::Point(target), DT)
                .expect("step");
            (st.yaw, st.pitch)
        };
        // Regia's default keeps the stored targets for this direction.
        assert_eq!(
            at(MountSettings::default().aim_degenerate_sq),
            (0.0, 0.0),
            "{}",
            m.name()
        );
        // At most the threshold keeps them; one bit below solves the point.
        assert_eq!(at(l2), (0.0, 0.0), "{}", m.name());
        let (yaw, pitch) = at(below);
        assert!(
            near(yaw, -PI / 2.0, 1.0e-6) && pitch == 0.0,
            "{}: ({yaw}, {pitch})",
            m.name()
        );
        // `0.0` solves every nonzero direction; validate refuses a negative threshold.
        assert_eq!(at(0.0), (yaw, pitch), "{}", m.name());
        let bad = MountSettings {
            aim_degenerate_sq: -1.0,
            ..MountSettings::default()
        };
        assert_eq!(bad.validate().err().map(|e| e.field), Some("aim_degenerate_sq"));
        assert!(
            MountSettings {
                aim_degenerate_sq: f32::NAN,
                ..MountSettings::default()
            }
            .validate()
            .is_err()
        );
    }
}
