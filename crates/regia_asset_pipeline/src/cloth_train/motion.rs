// SPDX-License-Identifier: MPL-2.0
//! Procedural motion clips. Every clip is a closed formula of time, written for this tool.
//!
//! Clips start in the rest pose and blend into the motion, because garments are generated around the
//! rest pose. Figures move on the spot; the wind of the travel speed is reported with each clip.

use std::f64::consts::{PI, TAU};

use regia_core::glam::{DQuat, DVec3};

use super::body::{Joint, Pose};
use super::rng::SeededRng;

/// The motion clips of the generator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipKind {
    /// Walking.
    Walk,
    /// Running.
    Run,
    /// Fast running.
    Sprint,
    /// Turning left and right on the spot.
    Turn,
    /// Crouching and standing up.
    Crouch,
    /// Jumping on the spot.
    Jump,
    /// Falling over with loose limbs, then getting up.
    RagdollFall,
}

impl ClipKind {
    /// Every clip.
    pub const ALL: [Self; 7] = [
        Self::Walk,
        Self::Run,
        Self::Sprint,
        Self::Turn,
        Self::Crouch,
        Self::Jump,
        Self::RagdollFall,
    ];

    /// Name of the clip in a dataset manifest.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Walk => "walk",
            Self::Run => "run",
            Self::Sprint => "sprint",
            Self::Turn => "turn",
            Self::Crouch => "crouch",
            Self::Jump => "jump",
            Self::RagdollFall => "ragdoll_fall",
        }
    }

    /// The clip called `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }
}

/// Seconds a clip takes to blend from the rest pose into the motion.
pub const BLEND_SECONDS: f64 = 0.75;

/// A clip with its variation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Clip {
    /// Which motion.
    pub kind: ClipKind,
    /// Seconds into the motion at which the clip starts.
    pub offset: f64,
    /// Playback rate, about 1.
    pub rate: f64,
    /// Scale of every angle, about 1.
    pub amplitude: f64,
}

/// Gait of a walk or run.
struct Gait {
    strides_per_second: f64,
    hip: f64,
    knee: f64,
    arm: f64,
    elbow: f64,
    lean: f64,
    bob: f64,
}

fn about_x(angle: f64) -> DQuat {
    DQuat::from_rotation_x(angle)
}

impl Clip {
    /// The unvaried clip.
    #[must_use]
    pub fn new(kind: ClipKind) -> Self {
        Self {
            kind,
            offset: 0.0,
            rate: 1.0,
            amplitude: 1.0,
        }
    }

    /// Draws a random variation of `kind`.
    #[must_use]
    pub fn sample(kind: ClipKind, rng: &mut SeededRng) -> Self {
        Self {
            kind,
            offset: rng.range(0.0, 8.0),
            rate: rng.range(0.85, 1.1),
            amplitude: rng.range(0.8, 1.05),
        }
    }

    /// Travel speed in m/s that the motion stands for; the body itself stays in place.
    #[must_use]
    pub fn travel_speed(&self) -> f64 {
        let speed = match self.kind {
            ClipKind::Walk => 1.4,
            ClipKind::Run => 3.5,
            ClipKind::Sprint => 6.5,
            _ => 0.0,
        };
        speed * self.rate
    }

    /// Pose at `time` seconds after the start.
    #[must_use]
    pub fn pose(&self, time: f64) -> Pose {
        let u = (time / BLEND_SECONDS).clamp(0.0, 1.0);
        let weight = u * u * u * (u * (6.0 * u - 15.0) + 10.0);
        let t = self.offset + time * self.rate;
        let k = weight * self.amplitude;
        let mut pose = Pose::default();
        match self.kind {
            ClipKind::Walk => gait_pose(
                &mut pose,
                t,
                k,
                &Gait {
                    strides_per_second: 0.9,
                    hip: 0.42,
                    knee: 0.75,
                    arm: 0.35,
                    elbow: 0.30,
                    lean: 0.03,
                    bob: 0.015,
                },
            ),
            ClipKind::Run => gait_pose(
                &mut pose,
                t,
                k,
                &Gait {
                    strides_per_second: 1.3,
                    hip: 0.55,
                    knee: 1.25,
                    arm: 0.55,
                    elbow: 1.2,
                    lean: 0.12,
                    bob: 0.035,
                },
            ),
            ClipKind::Sprint => gait_pose(
                &mut pose,
                t,
                k,
                &Gait {
                    strides_per_second: 1.6,
                    hip: 0.66,
                    knee: 1.5,
                    arm: 0.8,
                    elbow: 1.3,
                    lean: 0.22,
                    bob: 0.04,
                },
            ),
            ClipKind::Turn => {
                arms_down(&mut pose, k, 0.0);
                let swing = (TAU * 0.35 * t).sin();
                pose.rotations[Joint::Pelvis as usize] = DQuat::from_rotation_y(1.4 * k * swing);
                let lead = (TAU * 0.35 * t + 0.6).sin();
                pose.rotations[Joint::Chest as usize] = DQuat::from_rotation_y(0.35 * k * lead);
            }
            ClipKind::Crouch => {
                arms_down(&mut pose, k, 0.5 * k);
                let depth = 0.5 - 0.5 * (TAU * 0.3 * t).cos();
                squat(&mut pose, k * depth);
            }
            ClipKind::Jump => jump_pose(&mut pose, t, k),
            ClipKind::RagdollFall => fall_pose(&mut pose, t, k),
        }
        pose
    }
}

/// Lowers both arms from the rest pose and bends the elbows by `elbow`.
fn arms_down(pose: &mut Pose, k: f64, elbow: f64) {
    let down = 0.38 * k;
    pose.rotations[Joint::LeftShoulder as usize] = DQuat::from_rotation_z(-down);
    pose.rotations[Joint::RightShoulder as usize] = DQuat::from_rotation_z(down);
    pose.rotations[Joint::LeftElbow as usize] = about_x(-elbow);
    pose.rotations[Joint::RightElbow as usize] = about_x(-elbow);
}

/// Bends hips and knees by `depth` (0 to 1) and lowers the pelvis so that the feet stay on the ground.
fn squat(pose: &mut Pose, depth: f64) {
    let (hip, knee) = (1.15 * depth, 1.75 * depth);
    let (thigh, shin) = (0.43, 0.41);
    let drop = thigh * (1.0 - hip.cos()) + shin * (1.0 - (knee - hip).cos());
    pose.root_offset.y -= drop;
    for (h, n, a) in [
        (Joint::LeftHip, Joint::LeftKnee, Joint::LeftAnkle),
        (Joint::RightHip, Joint::RightKnee, Joint::RightAnkle),
    ] {
        pose.rotations[h as usize] = about_x(-hip);
        pose.rotations[n as usize] = about_x(knee);
        pose.rotations[a as usize] = about_x(hip - knee);
    }
    pose.rotations[Joint::Spine as usize] = about_x(0.45 * depth);
}

fn gait_pose(pose: &mut Pose, t: f64, k: f64, gait: &Gait) {
    let phase = TAU * gait.strides_per_second * t;
    arms_down(pose, k, 0.0);
    let legs = [
        (
            Joint::LeftHip,
            Joint::LeftKnee,
            Joint::RightShoulder,
            Joint::RightElbow,
            phase,
        ),
        (
            Joint::RightHip,
            Joint::RightKnee,
            Joint::LeftShoulder,
            Joint::LeftElbow,
            phase + PI,
        ),
    ];
    for (hip, knee, shoulder, elbow, phase) in legs {
        let swing = phase.sin();
        pose.rotations[hip as usize] = about_x(-k * gait.hip * (swing + 0.15));
        // The knee bends while the leg comes forward and is nearly straight while it carries weight.
        let lift = 0.5 + 0.5 * (phase + 1.0).cos();
        pose.rotations[knee as usize] = about_x(k * gait.knee * (0.12 + 0.88 * lift * lift));
        let s = shoulder as usize;
        pose.rotations[s] = about_x(-k * gait.arm * swing) * pose.rotations[s];
        pose.rotations[elbow as usize] = about_x(-k * gait.elbow * (0.85 + 0.15 * swing));
    }
    pose.rotations[Joint::Pelvis as usize] =
        DQuat::from_rotation_y(0.10 * k * phase.sin()) * about_x(0.5 * k * gait.lean);
    pose.rotations[Joint::Spine as usize] = about_x(0.5 * k * gait.lean);
    pose.rotations[Joint::Chest as usize] = DQuat::from_rotation_y(-0.20 * k * phase.sin());
    pose.root_offset.y -= k * gait.bob * (1.0 + (2.0 * phase).cos());
}

fn jump_pose(pose: &mut Pose, t: f64, k: f64) {
    // One jump in 1.6 s: crouch, fly, land.
    let cycle = (t / 1.6).fract();
    let bump = |from: f64, to: f64| {
        let u = ((cycle - from) / (to - from)).clamp(0.0, 1.0);
        (PI * u).sin().powi(2)
    };
    arms_down(pose, k, 0.3 * k);
    squat(pose, k * (0.55 * bump(0.0, 0.4) + 0.4 * bump(0.65, 1.0)));
    let flight = ((cycle - 0.33) / 0.38).clamp(0.0, 1.0);
    let smooth_flight = flight * flight * (3.0 - 2.0 * flight);
    pose.root_offset.y += k * 0.30 * (PI * smooth_flight).sin().powi(2);
    let raise = k * 1.1 * bump(0.2, 0.85);
    for shoulder in [Joint::LeftShoulder, Joint::RightShoulder] {
        let s = shoulder as usize;
        pose.rotations[s] = about_x(-raise) * pose.rotations[s];
    }
}

fn fall_pose(pose: &mut Pose, t: f64, k: f64) {
    // Falls within 0.9 s, lies, and gets up again; one round takes 5 s.
    let cycle = t.rem_euclid(5.0);
    let ease = |from: f64, to: f64| {
        let u = ((cycle - from) / (to - from)).clamp(0.0, 1.0);
        u * u * (3.0 - 2.0 * u)
    };
    let down = k * (ease(0.4, 1.3) - ease(3.0, 4.6));
    arms_down(pose, k, 0.4 * k);
    let limp = |frequency: f64, phase: f64| down * (TAU * frequency * t + phase).sin();
    pose.rotations[Joint::Pelvis as usize] =
        about_x(-1.45 * down) * DQuat::from_rotation_y(0.35 * limp(0.4, 0.3));
    pose.root_offset = DVec3::new(0.0, -0.78 * down, -0.25 * down);
    pose.rotations[Joint::Spine as usize] = about_x(0.3 * limp(0.5, 1.0));
    pose.rotations[Joint::Chest as usize] = DQuat::from_rotation_y(0.25 * limp(0.6, 2.0));
    for (shoulder, elbow, phase) in [
        (Joint::LeftShoulder, Joint::LeftElbow, 0.0),
        (Joint::RightShoulder, Joint::RightElbow, 2.1),
    ] {
        let s = shoulder as usize;
        pose.rotations[s] = about_x(-0.6 * limp(0.7, phase)) * pose.rotations[s];
        pose.rotations[elbow as usize] = about_x(-0.4 * k - 0.4 * limp(0.8, phase).abs());
    }
    for (hip, knee, phase) in [
        (Joint::LeftHip, Joint::LeftKnee, 0.7),
        (Joint::RightHip, Joint::RightKnee, 2.9),
    ] {
        pose.rotations[hip as usize] = about_x(-0.3 * down - 0.25 * limp(0.6, phase));
        pose.rotations[knee as usize] = about_x(0.5 * down + 0.25 * limp(0.7, phase));
    }
}

#[cfg(test)]
mod tests {
    use super::super::body::Body;
    use super::*;

    #[test]
    fn clips_start_at_rest_and_have_no_jumps() {
        let body = Body::new(1.0, 1.0);
        for kind in ClipKind::ALL {
            let clip = Clip {
                offset: 1.7,
                ..Clip::new(kind)
            };
            assert_eq!(clip.pose(0.0), Pose::default(), "{kind:?}");
            let mut last = body.place(&clip.pose(0.0));
            for step in 1..2000 {
                let next = body.place(&clip.pose(f64::from(step) / 240.0));
                for c in &body.capsules {
                    let moved = next.carry(&body, c.joint, c.b) - last.carry(&body, c.joint, c.b);
                    let speed = moved.length() * 240.0;
                    assert!(speed < 12.0, "{kind:?} moves joint {} at {speed} m/s", c.joint);
                }
                last = next;
            }
        }
    }
}
