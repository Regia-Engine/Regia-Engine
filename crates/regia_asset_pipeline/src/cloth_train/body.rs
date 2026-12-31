// SPDX-License-Identifier: MPL-2.0
//! The body the training garments hang on: a skeleton of joints with one or more capsules each.
//!
//! The figure faces `+z`, stands on `y = 0` and has its left side at `+x`. Its rest pose holds the arms
//! 45 degrees away from the trunk, so that sleeves come out free of folds.

use regia_core::glam::{DQuat, DVec3};
use regia_physics::cloth::learned::contact::BodyProxy;

use super::rng::SeededRng;

/// Joints of the skeleton. The discriminant is the index into [`Pose::rotations`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Joint {
    /// Root of the skeleton.
    Pelvis,
    /// Lower back.
    Spine,
    /// Rib cage; carries neck and arms.
    Chest,
    /// Neck and head.
    Neck,
    /// Left upper arm.
    LeftShoulder,
    /// Left forearm.
    LeftElbow,
    /// Left hand.
    LeftWrist,
    /// Right upper arm.
    RightShoulder,
    /// Right forearm.
    RightElbow,
    /// Right hand.
    RightWrist,
    /// Left thigh.
    LeftHip,
    /// Left shin.
    LeftKnee,
    /// Left foot.
    LeftAnkle,
    /// Right thigh.
    RightHip,
    /// Right shin.
    RightKnee,
    /// Right foot.
    RightAnkle,
}

/// Number of joints.
pub const JOINT_COUNT: usize = 16;

/// Parent of each joint; the root names itself. Parents come before their children.
const PARENTS: [usize; JOINT_COUNT] = [0, 0, 1, 2, 2, 4, 5, 2, 7, 8, 0, 10, 11, 0, 13, 14];

/// A capsule fixed to a joint, in rest-pose coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Capsule {
    /// Joint that carries the capsule.
    pub joint: usize,
    /// One end of the axis.
    pub a: DVec3,
    /// Other end of the axis.
    pub b: DVec3,
    /// Radius in meters.
    pub radius: f64,
}

impl Capsule {
    /// Distance from `p` to the capsule surface, negative inside.
    #[must_use]
    pub fn distance(&self, p: DVec3) -> f64 {
        (p - self.a.lerp(self.b, self.along(p))).length() - self.radius
    }

    /// Position of the closest axis point to `p`, from 0 at `a` to 1 at `b`.
    #[must_use]
    pub fn along(&self, p: DVec3) -> f64 {
        let axis = self.b - self.a;
        ((p - self.a).dot(axis) / axis.length_squared().max(1e-12)).clamp(0.0, 1.0)
    }
}

/// Indices into [`Body::capsules`].
pub mod part {
    /// Hips.
    pub const PELVIS: usize = 0;
    /// Waist.
    pub const BELLY: usize = 1;
    /// Rib cage.
    pub const CHEST: usize = 2;
    /// Shoulder girdle.
    pub const SHOULDERS: usize = 3;
    /// Neck.
    pub const NECK: usize = 4;
    /// Upper arms, left and right.
    pub const UPPER_ARMS: [usize; 2] = [6, 9];
    /// Forearms, left and right.
    pub const FOREARMS: [usize; 2] = [7, 10];
    /// Thighs, left and right.
    pub const THIGHS: [usize; 2] = [12, 15];
    /// Shins, left and right.
    pub const SHINS: [usize; 2] = [13, 16];
}

/// A body of a certain height and girth.
#[derive(Debug, Clone, PartialEq)]
pub struct Body {
    /// Joint positions in the rest pose.
    pub joints: [DVec3; JOINT_COUNT],
    /// Capsules in the rest pose; see [`part`] for the order.
    pub capsules: Vec<Capsule>,
    /// Size relative to a figure of 1.75 m.
    pub height: f64,
}

impl Body {
    /// Builds a body. `height` and `girth` are relative to a figure of 1.75 m, about 0.9 to 1.1.
    #[must_use]
    pub fn new(height: f64, girth: f64) -> Self {
        let p = |x: f64, y: f64, z: f64| DVec3::new(x, y, z) * height;
        let slope = std::f64::consts::FRAC_1_SQRT_2;
        let shoulder = p(0.18, 1.43, 0.0);
        let arm = DVec3::new(slope, -slope, 0.0) * height;
        let (elbow, wrist, fingers) = (
            shoulder + arm * 0.28,
            shoulder + arm * 0.53,
            shoulder + arm * 0.65,
        );
        let mirror = |v: DVec3| DVec3::new(-v.x, v.y, v.z);
        let (hip, knee, ankle) = (p(0.10, 0.93, 0.0), p(0.105, 0.50, 0.0), p(0.11, 0.09, 0.0));
        let joints = [
            p(0.0, 0.98, 0.0),
            p(0.0, 1.10, 0.0),
            p(0.0, 1.26, 0.0),
            p(0.0, 1.48, 0.0),
            shoulder,
            elbow,
            wrist,
            mirror(shoulder),
            mirror(elbow),
            mirror(wrist),
            hip,
            knee,
            ankle,
            mirror(hip),
            mirror(knee),
            mirror(ankle),
        ];
        let capsule = |joint: Joint, a: DVec3, b: DVec3, radius: f64| Capsule {
            joint: joint as usize,
            a,
            b,
            radius: radius * height * girth,
        };
        let mut capsules = vec![
            capsule(Joint::Pelvis, p(-0.065, 0.95, 0.0), p(0.065, 0.95, 0.0), 0.120),
            capsule(Joint::Spine, p(-0.045, 1.11, 0.0), p(0.045, 1.11, 0.0), 0.112),
            capsule(Joint::Chest, p(-0.070, 1.29, 0.0), p(0.070, 1.29, 0.0), 0.120),
            capsule(Joint::Chest, p(-0.150, 1.41, 0.0), p(0.150, 1.41, 0.0), 0.058),
            capsule(Joint::Neck, p(0.0, 1.45, 0.0), p(0.0, 1.56, 0.0), 0.052),
            capsule(Joint::Neck, p(0.0, 1.63, 0.01), p(0.0, 1.68, 0.01), 0.090),
        ];
        for (side, joint) in [Joint::LeftShoulder, Joint::RightShoulder]
            .into_iter()
            .enumerate()
        {
            let at = |v: DVec3| if side == 0 { v } else { mirror(v) };
            let (lower, hand) = if side == 0 {
                (Joint::LeftElbow, Joint::LeftWrist)
            } else {
                (Joint::RightElbow, Joint::RightWrist)
            };
            capsules.push(capsule(joint, at(shoulder), at(elbow), 0.046));
            capsules.push(capsule(lower, at(elbow), at(wrist), 0.038));
            capsules.push(capsule(hand, at(wrist), at(fingers), 0.032));
        }
        for (side, joint) in [Joint::LeftHip, Joint::RightHip].into_iter().enumerate() {
            let at = |v: DVec3| if side == 0 { v } else { mirror(v) };
            let (lower, foot) = if side == 0 {
                (Joint::LeftKnee, Joint::LeftAnkle)
            } else {
                (Joint::RightKnee, Joint::RightAnkle)
            };
            capsules.push(capsule(joint, at(hip), at(knee), 0.068));
            capsules.push(capsule(lower, at(knee), at(ankle), 0.050));
            let toes = (at(p(0.11, 0.045, -0.03)), at(p(0.12, 0.045, 0.14)));
            capsules.push(capsule(foot, toes.0, toes.1, 0.038));
        }
        Self {
            joints,
            capsules,
            height,
        }
    }

    /// Draws a body of random height and girth.
    #[must_use]
    pub fn sample(rng: &mut SeededRng) -> Self {
        let height = rng.range(0.92, 1.08);
        Self::new(height, rng.range(0.92, 1.08))
    }

    /// Places every joint for `pose`.
    #[must_use]
    pub fn place(&self, pose: &Pose) -> PosedBody {
        let mut rotations = [DQuat::IDENTITY; JOINT_COUNT];
        let mut origins = [DVec3::ZERO; JOINT_COUNT];
        for j in 0..JOINT_COUNT {
            let parent = PARENTS[j];
            if parent == j {
                rotations[j] = pose.rotations[j];
                origins[j] = self.joints[j] + pose.root_offset * self.height;
            } else {
                rotations[j] = rotations[parent] * pose.rotations[j];
                origins[j] = origins[parent] + rotations[parent] * (self.joints[j] - self.joints[parent]);
            }
        }
        PosedBody { rotations, origins }
    }

    /// Contact capsules for the move from `start` to `end`.
    #[must_use]
    pub fn proxies(&self, start: &PosedBody, end: &PosedBody, friction: f32) -> Vec<BodyProxy> {
        self.capsules
            .iter()
            .map(|c| {
                let at = |pose: &PosedBody, p| pose.carry(self, c.joint, p).as_vec3();
                BodyProxy::capsule(at(end, c.a), at(end, c.b), c.radius as f32, friction)
                    .with_start(at(start, c.a), at(start, c.b))
            })
            .collect()
    }
}

/// Joint rotations relative to the rest pose, and the offset of the root.
#[derive(Debug, Clone, PartialEq)]
pub struct Pose {
    /// Root offset in body heights of 1.75 m.
    pub root_offset: DVec3,
    /// Rotation of each joint relative to its parent.
    pub rotations: [DQuat; JOINT_COUNT],
}

impl Default for Pose {
    fn default() -> Self {
        Self {
            root_offset: DVec3::ZERO,
            rotations: [DQuat::IDENTITY; JOINT_COUNT],
        }
    }
}

/// World placement of every joint.
#[derive(Debug, Clone, PartialEq)]
pub struct PosedBody {
    rotations: [DQuat; JOINT_COUNT],
    origins: [DVec3; JOINT_COUNT],
}

impl PosedBody {
    /// Moves rest-pose point `p` with joint `joint`.
    #[must_use]
    pub fn carry(&self, body: &Body, joint: usize, p: DVec3) -> DVec3 {
        self.origins[joint] + self.rotations[joint] * (p - body.joints[joint])
    }
}
