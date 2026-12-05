// SPDX-License-Identifier: MPL-2.0
//! The Rig Graph mirror (spec 104 § 5.5): joint partners by a simultaneous, delimited token swap,
//! and the local-TRS route `L′(j) = R · L(m(j)) · R`, which for an axis-aligned plane is sign
//! flips only, so mirroring twice returns the input bit for bit.

use regia_core::math::{Quat, Vec3};

use super::{MirrorAxis, MirrorSetup, RigGraphError};
use crate::pose::Pose;
use crate::skeleton::Skeleton;

impl MirrorAxis {
    /// Reflect a translation through the plane: negate the normal component.
    #[must_use]
    pub fn reflect_translation(self, v: Vec3) -> Vec3 {
        match self {
            MirrorAxis::X => Vec3::new(-v.x, v.y, v.z),
            MirrorAxis::Y => Vec3::new(v.x, -v.y, v.z),
            MirrorAxis::Z => Vec3::new(v.x, v.y, -v.z),
        }
    }

    /// Conjugate a rotation by the reflection (`R · Q · R`): negate the two quaternion
    /// components other than the normal's. Negation only, no normalization, no hemisphere flip.
    #[must_use]
    pub fn reflect_rotation(self, q: Quat) -> Quat {
        match self {
            MirrorAxis::X => Quat::from_xyzw(q.x, -q.y, -q.z, q.w),
            MirrorAxis::Y => Quat::from_xyzw(-q.x, q.y, -q.z, q.w),
            MirrorAxis::Z => Quat::from_xyzw(-q.x, -q.y, q.z, q.w),
        }
    }

    /// The plane's unit normal in the skeleton-root frame.
    #[must_use]
    pub fn normal(self) -> Vec3 {
        match self {
            MirrorAxis::X => Vec3::X,
            MirrorAxis::Y => Vec3::Y,
            MirrorAxis::Z => Vec3::Z,
        }
    }
}

/// The partner of `name` under `pairs`: every matched token replaced by the other token of its
/// pair, all at once over the original name (spec 104 § 5.5).
///
/// A token matches only as a delimited segment: on each side it is bounded by the start or the
/// end of the name, by a `_` in the name, or by a `_` at that end of the token itself. The scan
/// runs left to right; at each position the longest matching token wins, and after a match the
/// scan continues past it, so replaced text is never matched again. A name without a matching
/// token is its own partner.
///
/// ```
/// use regia_animation::rig_graph::mirror_name;
///
/// let pairs = [("_l".to_string(), "_r".to_string())];
/// assert_eq!(mirror_name("hand_l", &pairs), "hand_r");
/// assert_eq!(mirror_name("thigh_twist_01_r", &pairs), "thigh_twist_01_l");
/// assert_eq!(mirror_name("hand_left", &pairs), "hand_left");
/// assert_eq!(mirror_name("pelvis", &pairs), "pelvis");
/// ```
#[must_use]
pub fn mirror_name(name: &str, pairs: &[(String, String)]) -> String {
    let mut out = String::with_capacity(name.len());
    let mut at = 0;
    while at < name.len() {
        let mut best: Option<(&str, &str)> = None;
        for (a, b) in pairs {
            for (from, to) in [(a.as_str(), b.as_str()), (b.as_str(), a.as_str())] {
                if token_matches(name, at, from) && best.is_none_or(|(f, _)| from.len() > f.len()) {
                    best = Some((from, to));
                }
            }
        }
        if let Some((from, to)) = best {
            out.push_str(to);
            at += from.len();
        } else if let Some(c) = name[at..].chars().next() {
            out.push(c);
            at += c.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// `token` occurs in `name` at byte `at` as a delimited segment.
fn token_matches(name: &str, at: usize, token: &str) -> bool {
    if token.is_empty() || !name[at..].starts_with(token) {
        return false;
    }
    let end = at + token.len();
    let left = at == 0 || token.starts_with('_') || name[..at].ends_with('_');
    let right = end == name.len() || token.ends_with('_') || name[end..].starts_with('_');
    left && right
}

/// A skeleton's mirror: the plane axis and the joint partner map `m` (spec 104 § 5.5), checked
/// against the hierarchy (spec 104 § 4 rule 8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JointMirror {
    axis: MirrorAxis,
    partner: Vec<u32>,
}

impl JointMirror {
    /// Build the partner map of `skeleton` under `setup`.
    ///
    /// # Errors
    ///
    /// `bad_mirror` when a joint's swapped name is a different name that is not in the skeleton,
    /// the swap is not an involution on a joint, or the map breaks the hierarchy (the partner of a
    /// joint's parent must be the parent of the joint's partner, and a root's partner a root).
    pub fn new(skeleton: &Skeleton, setup: &MirrorSetup) -> Result<Self, RigGraphError> {
        let n = skeleton.len();
        let mut partner = Vec::with_capacity(n);
        for name in &skeleton.joint_names {
            let swapped = mirror_name(name, &setup.pairs);
            let index = skeleton.joint_index(&swapped).ok_or_else(|| {
                RigGraphError::BadMirror(format!(
                    "joint {name:?} mirrors to {swapped:?}, which is not in the skeleton"
                ))
            })?;
            partner.push(index);
        }
        for (j, &p) in partner.iter().enumerate() {
            if partner[p as usize] as usize != j {
                return Err(RigGraphError::BadMirror(format!(
                    "the mirror of joint {:?} does not mirror back to it",
                    skeleton.joint_names[j]
                )));
            }
            let parent_of_partner = skeleton.parent_of(p as usize);
            let partner_of_parent = skeleton.parent_of(j).map(|q| partner[q] as usize);
            if parent_of_partner != partner_of_parent {
                return Err(RigGraphError::BadMirror(format!(
                    "joint {:?} and its mirror {:?} break the hierarchy (their parents are not partners)",
                    skeleton.joint_names[j], skeleton.joint_names[p as usize]
                )));
            }
        }
        Ok(JointMirror {
            axis: setup.axis,
            partner,
        })
    }

    /// The mirror plane axis.
    #[must_use]
    pub fn axis(&self) -> MirrorAxis {
        self.axis
    }

    /// The partner joint of `joint` (itself for a centerline joint), `None` out of range.
    #[must_use]
    pub fn partner(&self, joint: u32) -> Option<u32> {
        self.partner.get(joint as usize).copied()
    }

    /// The whole partner map, indexed by joint.
    #[must_use]
    pub fn partners(&self) -> &[u32] {
        &self.partner
    }

    /// Mirror one local TRS (the reflection conjugation; scale copied).
    #[must_use]
    pub fn reflect_local(&self, translation: Vec3, rotation: Quat) -> (Vec3, Quat) {
        (
            self.axis.reflect_translation(translation),
            self.axis.reflect_rotation(rotation),
        )
    }

    /// The mirrored pose: joint `j` takes the reflected local TRS of its partner `m(j)`.
    #[must_use]
    pub fn mirror_pose(&self, pose: &Pose) -> Pose {
        let mut out = Pose::default();
        self.mirror_pose_into(pose, &mut out);
        out
    }

    /// [`JointMirror::mirror_pose`] into `out`, reusing its buffers. Joints past the shorter of
    /// the pose and the skeleton are copied unchanged, as is every joint whose partner the pose
    /// does not cover.
    pub fn mirror_pose_into(&self, pose: &Pose, out: &mut Pose) {
        out.clone_from(pose);
        let n = pose.len().min(self.partner.len());
        for j in 0..n {
            let m = self.partner[j] as usize;
            if m >= n {
                continue;
            }
            out.translations[j] = self.axis.reflect_translation(pose.translations[m]);
            out.rotations[j] = self.axis.reflect_rotation(pose.rotations[m]);
            out.scales[j] = pose.scales[m];
        }
    }
}
