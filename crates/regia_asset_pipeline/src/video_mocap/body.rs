// SPDX-License-Identifier: MPL-2.0
//! The performer's body: bone lengths, face points and the skeleton a lifted clip plays on.
//!
//! The rest pose stands in a T with the feet at height 0, faces −z and has its left on −x. Joint
//! frames are not rotated in it, so an object-space rotation is also the turn away from rest.

use regia_animation::Skeleton;
use regia_animation::retarget::{HumanoidBone, RetargetProfile};
use regia_animation::skeleton::LocalBind;
use regia_core::glam::{DQuat, DVec3};
use regia_core::math::{Quat, Vec3};

use super::MocapError;

/// Joint indices of the source skeleton.
pub mod joint {
    /// The root on the ground.
    pub const ROOT: usize = 0;
    /// The pelvis.
    pub const HIPS: usize = 1;
    /// Lower spine.
    pub const SPINE: usize = 2;
    /// Chest.
    pub const CHEST: usize = 3;
    /// Neck.
    pub const NECK: usize = 4;
    /// Head.
    pub const HEAD: usize = 5;
    /// Upper arm, forearm, hand of the left and right side.
    pub const ARMS: [[usize; 3]; 2] = [[6, 7, 8], [9, 10, 11]];
    /// Thigh, calf, foot, toes of the left and right side.
    pub const LEGS: [[usize; 4]; 2] = [[12, 13, 14, 15], [16, 17, 18, 19]];
    /// How many joints there are.
    pub const COUNT: usize = 20;
}

const NAMES: [&str; joint::COUNT] = [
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

/// The names of the left and the right foot joint.
pub(crate) const FOOT_NAMES: [&str; 2] = [NAMES[joint::LEGS[0][2]], NAMES[joint::LEGS[1][2]]];

/// The parent of each joint.
const PARENTS: [Option<u32>; joint::COUNT] = [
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

/// The performer heights a caller may state, meters.
pub const HEIGHT_RANGE: std::ops::RangeInclusive<f64> = 0.5..=2.6;
/// The height used when none is stated, meters.
pub const DEFAULT_HEIGHT: f64 = 1.72;

/// A performer's rest pose.
#[derive(Clone, Debug, PartialEq)]
pub struct Body {
    /// Rest positions of the 20 joints, meters.
    pub rest: [DVec3; joint::COUNT],
    /// Nose, left eye, right eye, left ear, right ear, from the head joint.
    pub face: [DVec3; 5],
    /// Whether the limb lengths are known, so the lifter must not lengthen them.
    pub exact: bool,
}

impl Body {
    /// A body of average proportions for a standing height.
    ///
    /// # Errors
    ///
    /// [`MocapError::Performer`] outside [`HEIGHT_RANGE`].
    pub fn from_height(height: f64) -> Result<Self, MocapError> {
        if !HEIGHT_RANGE.contains(&height) {
            return Err(MocapError::Performer(format!(
                "height {height} m must be between {} and {}",
                HEIGHT_RANGE.start(),
                HEIGHT_RANGE.end()
            )));
        }
        // Heights and lengths as fractions of the standing height (Drillis and Contini 1966). The
        // published hip and shoulder widths are outer widths; keypoints sit on the joint centers,
        // about 0.6 and 0.8 of the way out.
        let (hip, knee, ankle, shoulder) = (0.530, 0.285, 0.039, 0.818);
        let (hip_half, shoulder_half) = (0.0955 * 0.6, 0.1295 * 0.8);
        let (upper_arm, forearm) = (0.186, 0.146);
        let mid = |y: f64| DVec3::new(0.0, y, 0.0);
        let mut rest = [DVec3::ZERO; joint::COUNT];
        rest[joint::HIPS] = mid(hip + 0.01);
        rest[joint::SPINE] = mid(hip + 0.07);
        rest[joint::CHEST] = mid(hip + 0.17);
        rest[joint::NECK] = mid(shoulder + 0.03);
        rest[joint::HEAD] = mid(shoulder + 0.09);
        for (side, sign) in [-1.0, 1.0].into_iter().enumerate() {
            let [a, b, c] = joint::ARMS[side];
            rest[a] = DVec3::new(sign * shoulder_half, shoulder, 0.0);
            rest[b] = rest[a] + DVec3::X * (sign * upper_arm);
            rest[c] = rest[b] + DVec3::X * (sign * forearm);
            let [a, b, c, d] = joint::LEGS[side];
            rest[a] = DVec3::new(sign * hip_half, hip, 0.0);
            rest[b] = DVec3::new(sign * hip_half, knee, 0.0);
            rest[c] = DVec3::new(sign * hip_half, ankle, 0.0);
            rest[d] = DVec3::new(sign * hip_half, 0.0, -0.08);
        }
        for p in &mut rest {
            *p *= height;
        }
        Ok(Self {
            rest,
            face: face_points(height),
            exact: false,
        })
    }

    /// The body of a humanoid skeleton: its joints are found by name, and it is turned to face −z.
    ///
    /// # Errors
    ///
    /// [`MocapError::Performer`] naming the joint that is missing.
    pub fn from_skeleton(skeleton: &Skeleton) -> Result<Self, MocapError> {
        let profile = RetargetProfile::guess_humanoid(skeleton);
        let globals = skeleton.bind_globals();
        let at = |bone: HumanoidBone| {
            profile
                .roles
                .get(bone.name())
                .and_then(|name| skeleton.joint_index(name))
                .and_then(|i| globals.get(i as usize))
                .map(|m| m.w_axis.truncate().as_dvec3())
        };
        let need = |bone: HumanoidBone| {
            at(bone)
                .ok_or_else(|| MocapError::Performer(format!("the skeleton has no {:?} joint", bone.name())))
        };
        let mut rest = [DVec3::ZERO; joint::COUNT];
        rest[joint::HIPS] = need(HumanoidBone::Hips)?;
        rest[joint::NECK] = need(HumanoidBone::Neck)?;
        rest[joint::HEAD] = need(HumanoidBone::Head)?;
        let arms = [
            [
                HumanoidBone::LeftUpperArm,
                HumanoidBone::LeftLowerArm,
                HumanoidBone::LeftHand,
            ],
            [
                HumanoidBone::RightUpperArm,
                HumanoidBone::RightLowerArm,
                HumanoidBone::RightHand,
            ],
        ];
        let legs = [
            [
                HumanoidBone::LeftUpperLeg,
                HumanoidBone::LeftLowerLeg,
                HumanoidBone::LeftFoot,
            ],
            [
                HumanoidBone::RightUpperLeg,
                HumanoidBone::RightLowerLeg,
                HumanoidBone::RightFoot,
            ],
        ];
        for side in 0..2 {
            for (slot, bone) in joint::ARMS[side].into_iter().zip(arms[side]) {
                rest[slot] = need(bone)?;
            }
            for (slot, bone) in joint::LEGS[side].into_iter().zip(legs[side]) {
                rest[slot] = need(bone)?;
            }
        }
        // Forward is left cross up with left on the performer's own left: turn it onto -z.
        let left = rest[joint::LEGS[0][0]] - rest[joint::LEGS[1][0]];
        let forward = left.cross(DVec3::Y);
        let turn = DQuat::from_rotation_y((-forward.x).atan2(-forward.z)).inverse();
        let torso = rest[joint::NECK] - rest[joint::HIPS];
        rest[joint::SPINE] = at(HumanoidBone::Spine).unwrap_or(rest[joint::HIPS] + torso * 0.23);
        rest[joint::CHEST] = at(HumanoidBone::Chest).unwrap_or(rest[joint::HIPS] + torso * 0.58);
        for (slot, toes) in [HumanoidBone::LeftToes, HumanoidBone::RightToes]
            .into_iter()
            .enumerate()
        {
            let foot = rest[joint::LEGS[slot][2]];
            rest[joint::LEGS[slot][3]] = at(toes).unwrap_or_else(|| {
                let ahead = forward.normalize_or(DVec3::NEG_Z) * 0.12;
                DVec3::new(foot.x + ahead.x, 0.0, foot.z + ahead.z)
            });
        }
        for p in &mut rest {
            *p = turn * *p;
        }
        rest[joint::ROOT] = DVec3::ZERO;
        let body = Self {
            rest,
            // The head joint sits at about 0.91 of the standing height.
            face: face_points(rest[joint::HEAD].y / 0.908),
            exact: true,
        };
        let short = |a: usize, b: usize| (body.rest[a] - body.rest[b]).length() < 1e-3;
        for chain in joint::ARMS
            .iter()
            .map(|c| &c[..])
            .chain(joint::LEGS.iter().map(|c| &c[..3]))
        {
            if chain.windows(2).any(|w| short(w[0], w[1])) {
                return Err(MocapError::Performer(
                    "the skeleton has a limb bone without length".into(),
                ));
            }
        }
        if !body.rest.iter().all(|p| p.is_finite()) || short(joint::HIPS, joint::NECK) {
            return Err(MocapError::Performer(
                "the skeleton's rest pose is degenerate".into(),
            ));
        }
        Ok(body)
    }

    /// The point between the hip joints at rest: the pelvis' own origin.
    #[must_use]
    pub fn pelvis(&self) -> DVec3 {
        (self.rest[joint::LEGS[0][0]] + self.rest[joint::LEGS[1][0]]) * 0.5
    }

    /// Height of the ankle joint over the ground when the foot is flat.
    #[must_use]
    pub fn ankle_height(&self) -> f64 {
        (self.rest[joint::LEGS[0][2]].y + self.rest[joint::LEGS[1][2]].y) * 0.5
    }

    /// The two bone lengths of an arm (`leg` false) or leg.
    #[must_use]
    pub fn limb_lengths(&self, leg: bool, side: usize) -> [f64; 2] {
        let [a, b, c] = limb_joints(leg, side);
        [
            (self.rest[b] - self.rest[a]).length(),
            (self.rest[c] - self.rest[b]).length(),
        ]
    }

    /// Lengthens a limb's bones on both sides, keeping hips and shoulders in place. Legs grow
    /// downward, so the body is lifted to keep the feet on the ground.
    pub(crate) fn set_limb_lengths(&mut self, leg: bool, lengths: [f64; 2]) {
        for side in 0..2 {
            let [a, b, c] = limb_joints(leg, side);
            let old = [self.rest[a], self.rest[b], self.rest[c]];
            self.rest[b] = old[0] + (old[1] - old[0]).normalize_or_zero() * lengths[0];
            self.rest[c] = self.rest[b] + (old[2] - old[1]).normalize_or_zero() * lengths[1];
            if leg {
                let toes = joint::LEGS[side][3];
                self.rest[toes] += self.rest[c] - old[2];
            }
        }
        if leg {
            let low = self.rest[joint::LEGS[0][3]].y.min(self.rest[joint::LEGS[1][3]].y);
            for p in &mut self.rest[1..] {
                p.y -= low;
            }
        }
    }

    /// The skeleton of the lifted clip.
    ///
    /// # Errors
    ///
    /// [`MocapError::Performer`] when the rest pose does not make a skeleton.
    pub fn skeleton(&self) -> Result<Skeleton, MocapError> {
        let binds = (0..joint::COUNT)
            .map(|i| LocalBind {
                translation: self.offset(i).as_vec3(),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            })
            .collect();
        Skeleton::from_local_bind(NAMES.map(str::to_string).to_vec(), PARENTS.to_vec(), binds)
            .map_err(|e| MocapError::Performer(e.to_string()))
    }

    /// A joint's rest position from its parent.
    #[must_use]
    pub fn offset(&self, i: usize) -> DVec3 {
        self.rest[i] - PARENTS[i].map_or(DVec3::ZERO, |p| self.rest[p as usize])
    }

    /// Object-space positions of all joints from the root position and object-space rotations.
    #[must_use]
    pub fn forward(
        &self,
        root: DVec3,
        hips: DVec3,
        rotations: &[DQuat; joint::COUNT],
    ) -> [DVec3; joint::COUNT] {
        let mut out = [root; joint::COUNT];
        out[joint::HIPS] = hips;
        for i in joint::SPINE..joint::COUNT {
            if let Some(p) = PARENTS[i] {
                out[i] = out[p as usize] + rotations[p as usize] * self.offset(i);
            }
        }
        out
    }
}

/// The three joints of an arm or leg.
pub(crate) fn limb_joints(leg: bool, side: usize) -> [usize; 3] {
    if leg {
        let [a, b, c, _] = joint::LEGS[side];
        [a, b, c]
    } else {
        joint::ARMS[side]
    }
}

/// A joint's parent index.
pub(crate) fn parent(i: usize) -> Option<usize> {
    PARENTS[i].map(|p| p as usize)
}

/// Face points from the head joint, for a standing height.
fn face_points(height: f64) -> [DVec3; 5] {
    [
        DVec3::new(0.0, 0.020, -0.065),
        DVec3::new(-0.018, 0.035, -0.055),
        DVec3::new(0.018, 0.035, -0.055),
        DVec3::new(-0.043, 0.025, -0.005),
        DVec3::new(0.043, 0.025, -0.005),
    ]
    .map(|p| p * height)
}
