// SPDX-License-Identifier: MPL-2.0
//! Source-independent mathematical property tests for the whole-body retarget solver and foot
//! planting (ADR-17142):
//!
//! 1. Joint-limit and foot-plant constraints hold within tolerance across a matrix of synthetic
//!    rig proportions and extreme poses.
//! 2. Left/right mirror equivariance: mirroring a rig and its source motion across the YZ plane
//!    (swapping left/right limbs) produces the mirrored target pose.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "fixtures/retarget_rigs.rs"]
mod rigs;

use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
use regia_animation::pose::Pose;
use regia_animation::retarget::{RetargetOptions, RetargetProfile, RetargetSolver, Retargeter};
use regia_animation::retarget_live::{LivePose, LiveRetargetSettings, LiveRetargeter};
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_core::math::{Quat, Vec3, det};
use rigs::{Body, FEET, HANDS, RATE, SOURCE, TARGET, flat_distance, foot_phase, pose_at, position};

const STOCKY: Body = Body {
    ankle: 0.07,
    thigh: 0.30,
    calf: 0.28,
    hip_x: 0.16,
    spine: 0.36,
    neck: 0.16,
    shoulder_x: 0.25,
    upper_arm: 0.22,
    forearm: 0.20,
};

const LANKY: Body = Body {
    ankle: 0.08,
    thigh: 0.65,
    calf: 0.60,
    hip_x: 0.08,
    spine: 0.20,
    neck: 0.24,
    shoulder_x: 0.15,
    upper_arm: 0.36,
    forearm: 0.38,
};

const UNEVEN: Body = Body {
    ankle: 0.14,
    thigh: 0.32,
    calf: 0.52,
    hip_x: 0.11,
    spine: 0.28,
    neck: 0.18,
    shoulder_x: 0.20,
    upper_arm: 0.38,
    forearm: 0.22,
};

const MINI: Body = Body {
    ankle: 0.05,
    thigh: 0.22,
    calf: 0.21,
    hip_x: 0.06,
    spine: 0.14,
    neck: 0.10,
    shoulder_x: 0.10,
    upper_arm: 0.15,
    forearm: 0.14,
};

const SYNTHETIC_RIGS: [(&str, Body); 6] = [
    ("source", SOURCE),
    ("target", TARGET),
    ("stocky", STOCKY),
    ("lanky", LANKY),
    ("uneven", UNEVEN),
    ("mini", MINI),
];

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

fn frame_times(clip: &AnimationClip) -> Vec<f32> {
    let frames = (clip.duration * RATE).round() as usize;
    (0..=frames).map(|k| k as f32 / RATE).collect()
}

/// Largest horizontal foot excursion within any authored stance window (`0.05..=0.95`).
fn worst_stance_slide(skeleton: &Skeleton, clip: &AnimationClip) -> f32 {
    let mut worst = 0.0f32;
    for (side, foot) in FEET.into_iter().enumerate() {
        let mut start: Option<(f32, Vec3)> = None;
        for &time in &frame_times(clip) {
            let (step, phase) = foot_phase(side, time);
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

/// Builds a clip that deliberately pushes spine, head, shoulders, elbows and knees beyond their
/// humanoid cone limits so limit enforcement is genuinely exercised.
fn extreme_motion_clip(body: &Body, skeleton: &Skeleton) -> AnimationClip {
    let mut clip = rigs::stepping_clip(body, skeleton, 1, 0.0);
    let over = |axis: Vec3, deg: f32| TrackCurve::Static(det::quat_from_axis_angle(axis, deg.to_radians()));
    // Head turned 115 deg, spine twisted 80 deg, left arm twisted 150 deg, right elbow over-bent 165 deg.
    clip.tracks[2].rotations = over(Vec3::Y, 80.0);
    clip.tracks[5].rotations = over(Vec3::Y, 115.0);
    clip.tracks[6].rotations = over(Vec3::X, 150.0);
    clip.tracks[10].rotations = over(Vec3::Y, 165.0);
    clip
}

#[test]
fn joint_limits_hold_within_tolerance_on_every_synthetic_rig() {
    let source = rigs::rig(&SOURCE);
    let stepping = rigs::stepping_clip(&SOURCE, &source, 1, 0.05);
    let extreme = extreme_motion_clip(&SOURCE, &source);

    for (name, body) in &SYNTHETIC_RIGS {
        let target = rigs::rig(body);
        for (clip_name, clip, expect_transfer_hits) in
            [("stepping", &stepping, false), ("extreme", &extreme, true)]
        {
            let compared =
                retargeter(&source, &target, RetargetSolver::Transfer, false).compare_solvers(clip);
            if expect_transfer_hits {
                assert!(
                    compared.transfer.joint_limit_hits > 0,
                    "{name}/{clip_name}: control failed (transfer had 0 limit hits)"
                );
            }
            assert_eq!(
                compared.whole_body.joint_limit_hits, 0,
                "{name}/{clip_name}: whole-body solver exceeded joint limits: {compared:?}"
            );
        }
    }

    // Reverse proportion direction (tall source -> stocky/mini/source targets) as well.
    let tall_source = rigs::rig(&TARGET);
    let tall_extreme = extreme_motion_clip(&TARGET, &tall_source);
    for (name, body) in [("source", SOURCE), ("stocky", STOCKY), ("mini", MINI)] {
        let target = rigs::rig(&body);
        let compared =
            retargeter(&tall_source, &target, RetargetSolver::Transfer, false).compare_solvers(&tall_extreme);
        assert!(compared.transfer.joint_limit_hits > 0, "tall->{name}: control");
        assert_eq!(
            compared.whole_body.joint_limit_hits, 0,
            "tall->{name}: whole-body solver exceeded joint limits: {compared:?}"
        );
    }
}

#[test]
fn foot_plant_holds_within_tolerance_on_every_synthetic_rig() {
    let source = rigs::rig(&SOURCE);
    let clip = rigs::stepping_clip(&SOURCE, &source, 3, 0.05);

    for (name, body) in &SYNTHETIC_RIGS {
        let target = rigs::rig(body);
        let hip_ratio = (body.ankle + body.thigh + body.calf + 0.2 * body.hip_x)
            / (SOURCE.ankle + SOURCE.thigh + SOURCE.calf + 0.2 * SOURCE.hip_x);
        // Tolerance scales gently with character height (1 cm on a human-sized rig).
        let tolerance = 0.01 * hip_ratio.max(1.0);

        let unplanted = retargeter(&source, &target, RetargetSolver::Transfer, false).retarget_clip(&clip);
        let raw_slide = worst_stance_slide(&target, &unplanted);
        assert!(
            raw_slide > 0.015 * hip_ratio,
            "{name}: control failed (unplanted slide only {raw_slide:.4} m)"
        );

        for solver in [RetargetSolver::Transfer, RetargetSolver::WholeBody] {
            let planted = retargeter(&source, &target, solver, true).retarget_clip(&clip);
            let slide = worst_stance_slide(&target, &planted);
            assert!(
                slide <= tolerance,
                "{name} ({solver:?}): planted foot slide {slide:.4} m exceeds {tolerance:.4} m (raw {raw_slide:.4} m)"
            );
        }
    }
}

/// Reflect a vector across the YZ plane (`x -> -x`).
fn mirror_vec(v: Vec3) -> Vec3 {
    Vec3::new(-v.x, v.y, v.z)
}

/// Reflect a rotation across the YZ plane (`M_x R M_x`).
fn mirror_quat(q: Quat) -> Quat {
    Quat::from_xyzw(q.x, -q.y, -q.z, q.w)
}

/// Joint index permutation that swaps `left_*` with `right_*` on the 20-joint test skeleton.
fn mirror_index(j: usize) -> usize {
    match j {
        6..=8 => j + 3,
        9..=11 => j - 3,
        12..=15 => j + 4,
        16..=19 => j - 4,
        _ => j,
    }
}

/// Reflects `skeleton` across the YZ plane while swapping left and right limb bindings so left
/// roles remain on `-X` and right roles remain on `+X`.
fn mirror_skeleton(skeleton: &Skeleton) -> Skeleton {
    let mut binds = vec![LocalBind::default(); skeleton.len()];
    for (j, b) in skeleton.bind_pose.iter().enumerate() {
        let m = mirror_index(j);
        binds[m] = LocalBind {
            translation: mirror_vec(b.translation),
            rotation: mirror_quat(b.rotation),
            scale: b.scale,
        };
    }
    Skeleton::from_local_bind(skeleton.joint_names.clone(), skeleton.parents.clone(), binds)
        .expect("mirrored skeleton")
}

/// Reflects a pose across the YZ plane, swapping left and right joints.
fn mirror_pose(pose: &Pose) -> Pose {
    let n = pose.len();
    let mut out = pose.clone();
    for j in 0..n {
        let m = mirror_index(j);
        out.translations[m] = mirror_vec(pose.translations[j]);
        out.rotations[m] = mirror_quat(pose.rotations[j]);
        out.scales[m] = pose.scales[j];
    }
    out
}

/// Reflects an entire clip across the YZ plane, swapping left and right joint tracks.
fn mirror_clip(clip: &AnimationClip) -> AnimationClip {
    let mut out = AnimationClip::empty(format!("{}_mirrored", clip.name), clip.duration);
    out.sample_rate = clip.sample_rate;
    let mut tracks: Vec<Option<JointTrack>> = vec![None; clip.tracks.len()];
    for track in &clip.tracks {
        let m = mirror_index(track.joint as usize);
        let translations = match &track.translations {
            TrackCurve::Static(v) => TrackCurve::Static(mirror_vec(*v)),
            TrackCurve::Animated {
                times,
                values,
                exact_rotation,
            } => TrackCurve::Animated {
                times: times.clone(),
                values: values.iter().copied().map(mirror_vec).collect(),
                exact_rotation: *exact_rotation,
            },
        };
        let rotations = match &track.rotations {
            TrackCurve::Static(q) => TrackCurve::Static(mirror_quat(*q)),
            TrackCurve::Animated {
                times,
                values,
                exact_rotation,
            } => TrackCurve::Animated {
                times: times.clone(),
                values: values.iter().copied().map(mirror_quat).collect(),
                exact_rotation: *exact_rotation,
            },
        };
        tracks[m] = Some(JointTrack {
            joint: m as u32,
            translations,
            rotations,
            scales: track.scales.clone(),
        });
    }
    out.tracks = tracks.into_iter().map(|t| t.expect("track")).collect();
    out
}

/// Builds a genuinely asymmetric skeleton (left limbs longer and shifted differently from right,
/// with non-identity bind rotations on the shoulders).
fn asymmetric_rig(base: &Body) -> Skeleton {
    let orig = rigs::rig(base);
    let mut binds = orig.bind_pose.clone();
    // Longer left arm and higher left shoulder; shorter right forearm; longer right thigh.
    binds[6].translation += Vec3::new(-0.04, 0.03, 0.01);
    binds[6].rotation = det::quat_from_axis_angle(Vec3::Z, 0.18);
    binds[7].translation.x -= 0.06;
    binds[8].translation.x -= 0.04;
    binds[9].rotation = det::quat_from_axis_angle(Vec3::Z, -0.09);
    binds[11].translation.x -= 0.03;
    binds[13].translation.y -= 0.05;
    binds[17].translation.y += 0.04;
    Skeleton::from_local_bind(orig.joint_names, orig.parents, binds).expect("asymmetric rig")
}

/// Builds a strongly asymmetric motion clip on `skeleton`.
fn asymmetric_clip(body: &Body, skeleton: &Skeleton) -> AnimationClip {
    let frames = 24usize;
    let times: Vec<f32> = (0..=frames).map(|k| k as f32 / RATE).collect();
    let mut rotations: Vec<Vec<Quat>> = vec![Vec::new(); 20];
    let mut hips = Vec::new();
    for &t in &times {
        let mut pose = rigs::stepping_pose(body, skeleton, t, 0.03);
        let (s, c) = det::sin_cos(t * 5.0);
        // Strong left/right asymmetry: hips shifted +X and yawed, left arm reaches across body,
        // right arm tucked back, spine tilted right.
        pose.translations[1] += Vec3::new(0.07, -0.02, 0.0);
        pose.rotations[1] = det::quat_from_axis_angle(Vec3::Y, 0.35 + 0.1 * s);
        pose.rotations[2] = det::quat_from_axis_angle(Vec3::Z, -0.22);
        pose.rotations[3] =
            det::quat_from_axis_angle(Vec3::Y, 0.40) * det::quat_from_axis_angle(Vec3::X, 0.15 * c);
        pose.rotations[6] =
            det::quat_from_axis_angle(Vec3::Y, 0.85) * det::quat_from_axis_angle(Vec3::Z, 0.95);
        pose.rotations[7] = det::quat_from_axis_angle(Vec3::Y, -1.10);
        pose.rotations[9] =
            det::quat_from_axis_angle(Vec3::Y, -0.25) * det::quat_from_axis_angle(Vec3::Z, -1.35);
        pose.rotations[10] = det::quat_from_axis_angle(Vec3::Y, 0.35);
        for (slot, &q) in rotations.iter_mut().zip(&pose.rotations) {
            slot.push(q);
        }
        hips.push(pose.translations[1]);
    }
    let mut clip = AnimationClip::empty("asymmetric", times[frames]);
    clip.sample_rate = RATE;
    for (joint, values) in rotations.into_iter().enumerate() {
        let translations = if joint == 1 {
            TrackCurve::Animated {
                times: times.clone(),
                values: std::mem::take(&mut hips),
                exact_rotation: false,
            }
        } else {
            TrackCurve::Static(skeleton.bind_pose[joint].translation)
        };
        clip.tracks.push(JointTrack {
            joint: joint as u32,
            translations,
            rotations: TrackCurve::Animated {
                times: times.clone(),
                values,
                exact_rotation: false,
            },
            scales: TrackCurve::Static(Vec3::ONE),
        });
    }
    clip
}

fn assert_poses_mirror_equal(
    label: &str,
    orig_skeleton: &Skeleton,
    orig_pose: &Pose,
    mirrored_skeleton: &Skeleton,
    mirrored_pose: &Pose,
) {
    let expected = mirror_pose(orig_pose);
    let mut worst_angle_deg = 0.0f32;
    let mut worst_joint = 0usize;
    for j in 0..orig_pose.len() {
        let apart = expected.rotations[j].normalize().inverse() * mirrored_pose.rotations[j].normalize();
        let deg = 2.0 * apart.xyz().length().min(1.0).asin().to_degrees();
        if deg > worst_angle_deg {
            worst_angle_deg = deg;
            worst_joint = j;
        }
        let t_err = expected.translations[j].distance(mirrored_pose.translations[j]);
        assert!(
            t_err < 2e-4,
            "{label}: joint {} local translation differs by {t_err} m",
            orig_skeleton.joint_names[j]
        );
    }
    assert!(
        worst_angle_deg < 0.05,
        "{label}: joint {} local rotation differs by {worst_angle_deg} deg",
        orig_skeleton.joint_names[worst_joint]
    );
    let orig_globals = orig_skeleton.globals(orig_pose, None);
    let mirrored_globals = mirrored_skeleton.globals(mirrored_pose, None);
    for (j, g) in orig_globals.iter().enumerate() {
        let m = mirror_index(j);
        let want_pos = mirror_vec(g.w_axis.truncate());
        let got_pos = mirrored_globals[m].w_axis.truncate();
        let dist = want_pos.distance(got_pos);
        assert!(
            dist < 2e-4,
            "{label}: joint {} global position differs by {dist} m",
            orig_skeleton.joint_names[j]
        );
    }
}

#[test]
fn left_right_mirrored_rig_gives_mirrored_pose() {
    let cases: Vec<(&str, Skeleton, Skeleton, AnimationClip)> = vec![
        (
            "symmetric_source_to_target",
            rigs::rig(&SOURCE),
            rigs::rig(&TARGET),
            asymmetric_clip(&SOURCE, &rigs::rig(&SOURCE)),
        ),
        (
            "symmetric_source_to_stocky",
            rigs::rig(&SOURCE),
            rigs::rig(&STOCKY),
            asymmetric_clip(&SOURCE, &rigs::rig(&SOURCE)),
        ),
        (
            "asymmetric_rigs",
            asymmetric_rig(&SOURCE),
            asymmetric_rig(&TARGET),
            asymmetric_clip(&SOURCE, &asymmetric_rig(&SOURCE)),
        ),
    ];

    for (name, source, target, clip) in cases {
        let source_m = mirror_skeleton(&source);
        let target_m = mirror_skeleton(&target);
        let clip_m = mirror_clip(&clip);

        for foot_plant in [false, true] {
            let rt = retargeter(&source, &target, RetargetSolver::WholeBody, foot_plant);
            let rt_m = retargeter(&source_m, &target_m, RetargetSolver::WholeBody, foot_plant);
            let baked = rt.retarget_clip(&clip);
            let baked_m = rt_m.retarget_clip(&clip_m);

            // Control: verify the original pose is genuinely asymmetric so mirroring is non-trivial.
            let mid = clip.duration * 0.5;
            let sample = pose_at(&target, &baked, mid);
            let left_hand = position(&target, &sample, HANDS[0]);
            let right_hand = position(&target, &sample, HANDS[1]);
            assert!(
                mirror_vec(left_hand).distance(right_hand) > 0.15,
                "{name} (foot_plant={foot_plant}): control failed (hands too symmetric)"
            );

            for (k, &time) in frame_times(&clip).iter().enumerate() {
                let p = pose_at(&target, &baked, time);
                let p_m = pose_at(&target_m, &baked_m, time);
                assert_poses_mirror_equal(
                    &format!("{name}/offline/plant={foot_plant}/frame={k}"),
                    &target,
                    &p,
                    &target_m,
                    &p_m,
                );
            }

            // Also verify live retargeting preserves left/right mirror equivariance frame by frame.
            let mut live = LiveRetargeter::new(rt, LiveRetargetSettings::default());
            let mut live_m = LiveRetargeter::new(rt_m, LiveRetargetSettings::default());
            let mut out = target.bind_pose_pose();
            let mut out_m = target_m.bind_pose_pose();
            for (k, &time) in frame_times(&clip).iter().enumerate() {
                let s = pose_at(&source, &clip, time);
                let s_m = pose_at(&source_m, &clip_m, time);
                let st = live.push(&LivePose::new(&s, 1.0 / RATE), &mut out);
                let st_m = live_m.push(&LivePose::new(&s_m, 1.0 / RATE), &mut out_m);
                assert_eq!(st.frame, st_m.frame, "{name}/live frame {k}");
                if st.frame.is_some() {
                    assert_poses_mirror_equal(
                        &format!("{name}/live/plant={foot_plant}/frame={k}"),
                        &target,
                        &out,
                        &target_m,
                        &out_m,
                    );
                }
            }
        }
    }
}
