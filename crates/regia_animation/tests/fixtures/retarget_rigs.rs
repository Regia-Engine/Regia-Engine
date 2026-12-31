// SPDX-License-Identifier: MPL-2.0
//! Code-built rigs and motion for the retargeting tests: two humanoids whose bones point the same
//! way at rest but have different lengths, and a stepping clip whose feet slide by a known amount
//! while they stand. Every number is arithmetic on constants, so no captured motion is involved.

#![allow(dead_code)]

use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
use regia_animation::ik::{IkChain, solve_two_bone};
use regia_animation::pose::Pose;
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_core::math::{Quat, Vec3, det};

pub const NAMES: [&str; 20] = [
    "root",
    "hips",
    "spine",
    "chest",
    "neck",
    "head",
    "left_upper_arm",
    "left_forearm",
    "left_hand",
    "right_upper_arm",
    "right_forearm",
    "right_hand",
    "left_thigh",
    "left_calf",
    "left_foot",
    "left_toes",
    "right_thigh",
    "right_calf",
    "right_foot",
    "right_toes",
];

const PARENTS: [Option<u32>; 20] = [
    None,
    Some(0),
    Some(1),
    Some(2),
    Some(3),
    Some(4),
    Some(3),
    Some(6),
    Some(7),
    Some(3),
    Some(9),
    Some(10),
    Some(1),
    Some(12),
    Some(13),
    Some(14),
    Some(1),
    Some(16),
    Some(17),
    Some(18),
];

/// The ankles: left, right.
pub const FEET: [usize; 2] = [14, 18];
/// The hands: left, right.
pub const HANDS: [usize; 2] = [8, 11];

/// Bone lengths of a rig, meters (T-pose, facing −Z, left on −X).
pub struct Body {
    pub ankle: f32,
    pub thigh: f32,
    pub calf: f32,
    pub hip_x: f32,
    pub spine: f32,
    pub neck: f32,
    pub shoulder_x: f32,
    pub upper_arm: f32,
    pub forearm: f32,
}

pub const SOURCE: Body = Body {
    ankle: 0.1,
    thigh: 0.4,
    calf: 0.4,
    hip_x: 0.1,
    spine: 0.25,
    neck: 0.2,
    shoulder_x: 0.18,
    upper_arm: 0.28,
    forearm: 0.28,
};

pub const TARGET: Body = Body {
    ankle: 0.06,
    thigh: 0.6,
    calf: 0.5,
    hip_x: 0.12,
    spine: 0.3,
    neck: 0.22,
    shoulder_x: 0.22,
    upper_arm: 0.3,
    forearm: 0.36,
};

/// Local bind offsets of `body`. Matching bones of two bodies are parallel, so the rest
/// correction between them is the identity.
fn offsets(body: &Body) -> [Vec3; 20] {
    let v = Vec3::new;
    let hips = body.ankle + body.thigh + body.calf + 0.2 * body.hip_x;
    let shoulder = |side: f32| v(side * body.shoulder_x, body.shoulder_x * 0.9, 0.0);
    let hip = |side: f32| v(side * body.hip_x, -0.2 * body.hip_x, 0.0);
    [
        Vec3::ZERO,
        v(0.0, hips, 0.0),
        v(0.0, 0.1, 0.0),
        v(0.0, body.spine, 0.0),
        v(0.0, body.neck, 0.0),
        v(0.0, 0.1, 0.0),
        shoulder(-1.0),
        v(-body.upper_arm, 0.0, 0.0),
        v(-body.forearm, 0.0, 0.0),
        shoulder(1.0),
        v(body.upper_arm, 0.0, 0.0),
        v(body.forearm, 0.0, 0.0),
        hip(-1.0),
        v(0.0, -body.thigh, 0.0),
        v(0.0, -body.calf, 0.0),
        v(0.0, -body.ankle, -1.2 * body.ankle),
        hip(1.0),
        v(0.0, -body.thigh, 0.0),
        v(0.0, -body.calf, 0.0),
        v(0.0, -body.ankle, -1.2 * body.ankle),
    ]
}

pub fn rig(body: &Body) -> Skeleton {
    let binds = offsets(body)
        .iter()
        .map(|&translation| LocalBind {
            translation,
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        })
        .collect();
    Skeleton::from_local_bind(
        NAMES.iter().map(|n| n.to_string()).collect(),
        PARENTS.to_vec(),
        binds,
    )
    .expect("rig")
}

/// Step period, seconds.
pub const PERIOD: f32 = 1.2;
/// The part of the period a foot stands.
pub const DUTY: f32 = 0.55;
/// Step length, meters.
pub const STEP: f32 = 0.5;
/// Keys per second of the stepping clip.
pub const RATE: f32 = 60.0;

/// The stance phase of foot `side` at `time`: `Ok(0..1)` through the stance, `Err(0..1)` through
/// the flight, with the step index.
pub fn foot_phase(side: usize, time: f32) -> (f32, Result<f32, f32>) {
    let t = time / PERIOD - if side == 0 { 0.0 } else { 0.5 };
    let step = t.floor();
    let u = t - step;
    if u <= DUTY {
        (step, Ok(u / DUTY))
    } else {
        (step, Err((u - DUTY) / (1.0 - DUTY)))
    }
}

/// The ankle of foot `side` at `time`: it slides back by `slide` through every stance and lifts
/// 12 cm through every flight.
pub fn foot_target(body: &Body, side: usize, time: f32, slide: f32) -> Vec3 {
    let half = if side == 0 { 0.0 } else { 0.5 };
    let (step, phase) = foot_phase(side, time);
    let x = if side == 0 { -body.hip_x } else { body.hip_x };
    let at = |n: f32| -(n + half) * STEP;
    match phase {
        Ok(u) => Vec3::new(x, body.ankle, at(step) + slide * u),
        Err(u) => {
            let ease = u * u * (3.0 - 2.0 * u);
            let (from, to) = (at(step) + slide, at(step + 1.0));
            let arc = 4.0 * u * (1.0 - u);
            Vec3::new(x, body.ankle + 0.12 * arc * arc, from + (to - from) * ease)
        }
    }
}

/// `cycles` periods of stepping forward along −Z on `skeleton` (built from `body`), with swinging
/// arms and a turning chest; the hips carry the travel.
pub fn stepping_clip(body: &Body, skeleton: &Skeleton, cycles: u32, slide: f32) -> AnimationClip {
    let duration = PERIOD * cycles as f32;
    let frames = (duration * RATE).round() as usize;
    let times: Vec<f32> = (0..=frames).map(|k| k as f32 / RATE).collect();
    let mut rotations: Vec<Vec<Quat>> = vec![Vec::new(); 20];
    let mut hips = Vec::new();
    for &time in &times {
        let pose = stepping_pose(body, skeleton, time, slide);
        for (slot, &q) in rotations.iter_mut().zip(&pose.rotations) {
            slot.push(q);
        }
        hips.push(pose.translations[1]);
    }
    let mut clip = AnimationClip::empty("stepping", times[frames]);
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

pub fn stepping_pose(body: &Body, skeleton: &Skeleton, time: f32, slide: f32) -> Pose {
    let mut pose = skeleton.bind_pose_pose();
    let turn = std::f32::consts::TAU * time / PERIOD;
    let swing = det::sin_cos(turn).0;
    pose.translations[1].y -= 0.05;
    pose.translations[1].z = -(time / PERIOD - 0.5 * DUTY) * STEP;
    pose.rotations[3] = det::quat_from_axis_angle(Vec3::Y, 0.15 * swing);
    pose.rotations[6] =
        det::quat_from_axis_angle(Vec3::X, 0.4 * swing) * det::quat_from_axis_angle(Vec3::Z, 1.3);
    pose.rotations[7] = det::quat_from_axis_angle(Vec3::Y, -0.5 + 0.2 * swing);
    pose.rotations[9] =
        det::quat_from_axis_angle(Vec3::X, -0.4 * swing) * det::quat_from_axis_angle(Vec3::Z, -1.3);
    pose.rotations[10] = det::quat_from_axis_angle(Vec3::Y, 0.5 + 0.2 * swing);
    for (side, root) in [(0usize, 12u32), (1, 16)] {
        let chain = IkChain {
            root,
            mid: root + 1,
            tip: root + 2,
        };
        let goal = foot_target(body, side, time, slide);
        solve_two_bone(
            skeleton,
            &mut pose,
            &chain,
            goal,
            Some(Vec3::new(goal.x, 0.5, -4.0)),
            1.0,
        );
        let turned = pose.rotations[root as usize] * pose.rotations[root as usize + 1];
        pose.rotations[root as usize + 2] = turned.inverse();
    }
    pose
}

pub fn pose_at(skeleton: &Skeleton, clip: &AnimationClip, time: f32) -> Pose {
    let mut pose = skeleton.bind_pose_pose();
    clip.sample_pose(time, &mut pose);
    pose
}

pub fn position(skeleton: &Skeleton, pose: &Pose, joint: usize) -> Vec3 {
    skeleton.globals(pose, None)[joint].w_axis.truncate()
}

pub fn flat_distance(a: Vec3, b: Vec3) -> f32 {
    let d = a - b;
    (d.x * d.x + d.z * d.z).sqrt()
}

/// FNV-1a over the bits of every key of every track.
pub fn clip_digest(clip: &AnimationClip) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut eat = |v: f32| {
        for byte in v.to_bits().to_le_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    for track in &clip.tracks {
        eat(track.joint as f32);
        match &track.translations {
            TrackCurve::Animated { values, .. } => {
                for v in values {
                    v.to_array().into_iter().for_each(&mut eat);
                }
            }
            TrackCurve::Static(v) => v.to_array().into_iter().for_each(&mut eat),
        }
        if let TrackCurve::Animated { values, .. } = &track.rotations {
            for q in values {
                q.to_array().into_iter().for_each(&mut eat);
            }
        }
    }
    hash
}
