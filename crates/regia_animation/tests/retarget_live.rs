// SPDX-License-Identifier: MPL-2.0
//! Whole-body retargeting, foot planting on retargeted clips and live retargeting
//! (`docs/specs/85-retarget-crowds.md` § 2.6).

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "fixtures/retarget_rigs.rs"]
mod rigs;

use regia_animation::clip::AnimationClip;
use regia_animation::pose::Pose;
use regia_animation::retarget::{RetargetOptions, RetargetProfile, RetargetSolver, Retargeter};
use regia_animation::retarget_live::{LivePose, LiveRetargetSettings, LiveRetargeter};
use regia_animation::skeleton::Skeleton;
use regia_core::math::{Quat, Vec3};
use rigs::{DUTY, FEET, PERIOD, RATE, SOURCE, TARGET, flat_distance, foot_phase, pose_at, position};

/// The slide authored into every stance of the stepping clip, meters.
const SLIDE: f32 = 0.05;
/// The default release time of a pinned foot, seconds.
const RELEASE: f32 = 0.15;

fn retargeter(source: &Skeleton, target: &Skeleton, solver: RetargetSolver, foot_plant: bool) -> Retargeter {
    let options = RetargetOptions {
        solver,
        foot_plant,
        ..RetargetOptions::default()
    };
    Retargeter::with_options(
        source,
        &RetargetProfile::guess_humanoid(source),
        target,
        &RetargetProfile::guess_humanoid(target),
        &options,
    )
    .expect("pairs")
}

/// The stepping clip on its own skeleton, without and with foot planting.
fn planted_pair() -> (Skeleton, AnimationClip, AnimationClip) {
    let source = rigs::rig(&SOURCE);
    let clip = rigs::stepping_clip(&SOURCE, &source, 3, SLIDE);
    let plain = retargeter(&source, &source, RetargetSolver::Transfer, false).retarget_clip(&clip);
    let planted = retargeter(&source, &source, RetargetSolver::Transfer, true).retarget_clip(&clip);
    (source, plain, planted)
}

fn frame_times(clip: &AnimationClip) -> Vec<f32> {
    let frames = (clip.duration * RATE).round() as usize;
    (0..=frames).map(|k| k as f32 / RATE).collect()
}

/// The largest horizontal distance between two positions of a foot within one authored stance.
fn worst_slide(skeleton: &Skeleton, clip: &AnimationClip) -> f32 {
    let mut worst = 0.0f32;
    for (side, foot) in FEET.into_iter().enumerate() {
        let mut start: Option<(f32, Vec3)> = None;
        for &time in &frame_times(clip) {
            let (step, phase) = foot_phase(side, time);
            // The first and last frames of a stance belong to the contact ramp.
            let Ok(u) = phase else { continue };
            if !(0.05..=0.95).contains(&u) {
                continue;
            }
            let at = position(skeleton, &pose_at(skeleton, clip, time), foot);
            match start {
                Some((s, from)) if s == step => worst = worst.max(flat_distance(at, from)),
                _ => start = Some((step, at)),
            }
        }
    }
    worst
}

#[test]
fn foot_plant_removes_slide() {
    let (skeleton, plain, planted) = planted_pair();
    let (before, after) = (worst_slide(&skeleton, &plain), worst_slide(&skeleton, &planted));
    eprintln!("planted slide: {before:.4} m before, {after:.4} m after");
    assert!(before > 0.04, "control: the clip's feet slide ({before} m)");
    assert!(after < 0.005, "planted feet stay in place ({after} m)");
}

#[test]
fn foot_plant_leaves_flight_phase_unchanged() {
    let (_, plain, planted) = planted_pair();
    let flight = PERIOD * (1.0 - DUTY);
    let mut checked = 0;
    for (side, joints) in [(0usize, [12usize, 13, 14]), (1, [16, 17, 18])] {
        for &time in &frame_times(&plain) {
            // Free of the last footfall's release and before the next touchdown.
            let (_, Err(u)) = foot_phase(side, time) else {
                continue;
            };
            if u * flight < RELEASE + 0.08 || u > 0.85 {
                continue;
            }
            let bind = rigs::rig(&SOURCE);
            let (a, b) = (pose_at(&bind, &plain, time), pose_at(&bind, &planted, time));
            for j in joints {
                assert_eq!(
                    a.rotations[j].to_array().map(f32::to_bits),
                    b.rotations[j].to_array().map(f32::to_bits),
                    "joint {j} at {time} s"
                );
            }
            checked += 1;
        }
    }
    assert!(checked > 40, "{checked} flight frames checked");
}

#[test]
fn foot_unlock_has_no_pop() {
    let (skeleton, plain, planted) = planted_pair();
    // A released foot returns to the clip over the release time, so its speed differs from the
    // clip's by at most the slide over that time (plus the authored slide speed of the stance).
    let bound = SLIDE / RELEASE + SLIDE / (PERIOD * DUTY) + 0.02;
    let mut worst = 0.0f32;
    for foot in FEET {
        let track = |clip: &AnimationClip| -> Vec<Vec3> {
            frame_times(clip)
                .iter()
                .map(|&t| position(&skeleton, &pose_at(&skeleton, clip, t), foot))
                .collect()
        };
        let (a, b) = (track(&plain), track(&planted));
        for k in 1..a.len() {
            worst = worst.max(((b[k] - b[k - 1]) - (a[k] - a[k - 1])).length() * RATE);
        }
    }
    eprintln!("largest speed difference {worst:.3} m/s, bound {bound:.3} m/s");
    assert!(worst <= bound, "{worst} m/s over {bound} m/s");
    assert!(worst > 0.01, "control: planting changes the feet");
}

/// The angle between two poses' rotations, the largest over all joints, degrees.
fn pose_angle(a: &Pose, b: &Pose) -> f32 {
    a.rotations
        .iter()
        .zip(&b.rotations)
        .map(|(p, q)| p.normalize().angle_between(q.normalize()).to_degrees())
        .fold(0.0, f32::max)
}

#[test]
fn live_retarget_matches_offline() {
    let (source, target) = (rigs::rig(&SOURCE), rigs::rig(&TARGET));
    let clip = rigs::stepping_clip(&SOURCE, &source, 5, SLIDE);
    for solver in [RetargetSolver::Transfer, RetargetSolver::WholeBody] {
        for foot_plant in [false, true] {
            let rt = retargeter(&source, &target, solver, foot_plant);
            let baked = rt.retarget_clip(&clip);
            let settings = LiveRetargetSettings::default();
            let look_back = settings.look_back;
            let mut live = LiveRetargeter::new(rt, settings);
            assert_eq!(live.latency_frames(), u32::from(foot_plant));
            let mut out = target.bind_pose_pose();
            let mut worst = 0.0f32;
            let mut compared = 0;
            for &time in &frame_times(&clip) {
                let pose = pose_at(&source, &clip, time);
                let status = live.push(&LivePose::new(&pose, 1.0 / RATE), &mut out);
                let Some(frame) = status.frame else { continue };
                let shown = frame as f32 / RATE;
                if shown > look_back {
                    worst = worst.max(pose_angle(&out, &pose_at(&target, &baked, shown)));
                    compared += 1;
                }
            }
            eprintln!("{solver:?} foot_plant {foot_plant}: {worst:.4} degrees over {compared} frames");
            assert!(compared > 120, "{compared}");
            assert!(
                worst <= 1.0,
                "{solver:?} foot_plant {foot_plant}: {worst} degrees off"
            );
        }
    }
}

#[test]
fn live_retarget_survives_missing_joints() {
    let (source, target) = (rigs::rig(&SOURCE), rigs::rig(&TARGET));
    for solver in [RetargetSolver::Transfer, RetargetSolver::WholeBody] {
        let rt = retargeter(&source, &target, solver, true);
        let mut live = LiveRetargeter::new(rt, LiveRetargetSettings::default());
        let mut out = target.bind_pose_pose();
        let mut valid = vec![true; source.len()];
        let mut held: Option<Quat> = None;
        for k in 0..90u32 {
            let time = k as f32 / RATE;
            let mut pose = rigs::stepping_pose(&SOURCE, &source, time, SLIDE);
            // The left forearm drops out, the right hand turns to NaN, and for a while the whole
            // body is lost.
            let lost = (30..60).contains(&k);
            valid.fill(!(50..55).contains(&k));
            valid[7] = !lost && valid[7];
            if lost {
                pose.rotations[11] = Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0);
                pose.translations[1].x = f32::INFINITY;
            }
            let input = LivePose {
                pose: &pose,
                valid: Some(&valid),
                dt: 1.0 / RATE,
            };
            let status = live.push(&input, &mut out);
            assert_eq!(status.missing > 0, lost, "frame {k}: {status:?}");
            assert!(
                out.rotations
                    .iter()
                    .all(|q| q.is_finite() && (q.length() - 1.0).abs() < 1e-3)
                    && out.translations.iter().all(|t| t.is_finite()),
                "frame {k}"
            );
            // A lost joint holds: with the plain transfer its rotation relative to the parent
            // stays the last one seen.
            if solver == RetargetSolver::Transfer && (32..49).contains(&k) {
                let q = out.rotations[7];
                let first = *held.get_or_insert(q);
                assert!(first.angle_between(q) < 0.01, "frame {k}: the lost forearm holds");
            }
        }
        // A pose with fewer joints than the skeleton, and a frame with no time, are missing joints
        // and a still frame, not a panic.
        let mut short = source.bind_pose_pose();
        short.translations.truncate(5);
        short.rotations.truncate(5);
        short.scales.truncate(5);
        let status = live.push(&LivePose::new(&short, 0.0), &mut out);
        assert_eq!(status.missing, 15);
        assert!(out.rotations.iter().all(|q| q.is_finite()));
    }
}

#[test]
fn solver_comparison_reports_both_solvers() {
    let (source, target) = (rigs::rig(&SOURCE), rigs::rig(&TARGET));
    let clip = rigs::stepping_clip(&SOURCE, &source, 2, 0.0);
    let compared = retargeter(&source, &target, RetargetSolver::Transfer, false).compare_solvers(&clip);
    eprintln!("{compared:#?}");
    let (transfer, whole) = (&compared.transfer, &compared.whole_body);
    assert!(transfer.planted_frames > 0 && transfer.planted_frames == whole.planted_frames);
    assert!(
        whole.foot_slide < transfer.foot_slide,
        "the solver holds the longer legs' feet: {} m against {} m",
        whole.foot_slide,
        transfer.foot_slide
    );
    assert!(
        whole.hand_reach_error_mean < transfer.hand_reach_error_mean,
        "the solver reaches with the hands: {} m against {} m",
        whole.hand_reach_error_mean,
        transfer.hand_reach_error_mean
    );
    assert!(whole.joint_limit_hits <= transfer.joint_limit_hits);
}

#[test]
fn whole_body_solver_keeps_joints_inside_their_limits() {
    let (source, target) = (rigs::rig(&SOURCE), rigs::rig(&TARGET));
    let mut clip = rigs::stepping_clip(&SOURCE, &source, 1, 0.0);
    // The head turned 100 degrees, past what a neck and head can do.
    let turned = regia_core::math::det::quat_from_axis_angle(Vec3::Y, 100f32.to_radians());
    clip.tracks[5].rotations = regia_animation::clip::TrackCurve::Static(turned);
    let compared = retargeter(&source, &target, RetargetSolver::Transfer, false).compare_solvers(&clip);
    assert!(compared.transfer.joint_limit_hits > 0, "{compared:?}");
    assert_eq!(compared.whole_body.joint_limit_hits, 0, "{compared:?}");
}
