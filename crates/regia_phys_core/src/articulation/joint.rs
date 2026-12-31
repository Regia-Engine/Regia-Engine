// SPDX-License-Identifier: Apache-2.0
// Portions ported from Rapier (https://github.com/dimforge/rapier,
// upstream commit 475caa3ff4646fd9a796b67d14116256f4962bc7), crates/rapier3d,
// src/dynamics/joint/multibody_joint/multibody_joint.rs (the joint transform from its
// coordinates and the position integration per joint kind).
// Copyright (c) Sébastien Crozet and the Rapier contributors, Apache License 2.0.
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use this file
// except in compliance with the License. You may obtain a copy of the License at
// http://www.apache.org/licenses/LICENSE-2.0. Unless required by applicable law or agreed to in
// writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.
//! Link and joint descriptions, and the per-joint coordinate maps.

use crate::det_math::DetMath;
use crate::linalg::{Mat3, Quaternion, Transform, Vec3, sqrt};

/// How a link is attached to its parent (or to the world, for the root link).
///
/// Every joint connects frame A, fixed in the parent, to frame B, fixed in the link. The joint's
/// coordinates place frame B relative to frame A.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JointKind {
    /// Frames A and B coincide: no degree of freedom.
    Fixed,
    /// One rotation about the z axis of frame A. One coordinate (the angle in radians, not wrapped)
    /// and one velocity.
    Revolute,
    /// One translation along the x axis of frame A. One coordinate (meters) and one velocity.
    Prismatic,
    /// Free rotation about the origin of frame A. Four coordinates (a unit quaternion `x, y, z, w`)
    /// and three velocities (the angular velocity of B relative to A, on the axes of frame A).
    Spherical,
    /// Free translation and rotation; only the root link may use it. Seven coordinates (the position
    /// of B's origin on the axes of frame A, then a unit quaternion `x, y, z, w`) and six velocities
    /// (linear, then angular, both on the axes of frame A).
    Free,
}

impl JointKind {
    /// Number of generalized velocities of the joint.
    #[must_use]
    pub const fn dof_count(self) -> usize {
        match self {
            Self::Fixed => 0,
            Self::Revolute | Self::Prismatic => 1,
            Self::Spherical => 3,
            Self::Free => 6,
        }
    }

    /// Number of generalized coordinates of the joint.
    #[must_use]
    pub const fn coordinate_count(self) -> usize {
        match self {
            Self::Fixed => 0,
            Self::Revolute | Self::Prismatic => 1,
            Self::Spherical => 4,
            Self::Free => 7,
        }
    }

    /// Whether degree of freedom `k` of the joint is a rotation (otherwise a translation).
    pub(super) const fn is_angular(self, k: usize) -> bool {
        match self {
            Self::Revolute | Self::Spherical => true,
            Self::Free => k >= 3,
            Self::Fixed | Self::Prismatic => false,
        }
    }

    /// The axis of degree of freedom `k` on frame A.
    pub(super) const fn local_axis(self, k: usize) -> Vec3 {
        match self {
            Self::Revolute => Vec3::Z,
            Self::Prismatic => Vec3::X,
            Self::Fixed | Self::Spherical | Self::Free => match k % 3 {
                0 => Vec3::X,
                1 => Vec3::Y,
                _ => Vec3::Z,
            },
        }
    }

    /// The coordinate that degree of freedom `k` integrates directly, when it has one: the revolute
    /// angle, the prismatic travel and the three translations of a free joint. Rotations held as a
    /// quaternion have none.
    pub(super) const fn scalar_coordinate(self, k: usize) -> Option<usize> {
        match self {
            Self::Revolute | Self::Prismatic => Some(0),
            Self::Free if k < 3 => Some(k),
            Self::Fixed | Self::Spherical | Self::Free => None,
        }
    }
}

/// Settings of one degree of freedom of a joint.
///
/// Forces are newtons on a translation and newton-meters on a rotation; speeds are meters per second
/// or radians per second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AxisDef {
    /// Inertia added on this axis alone (a geared rotor's reflected inertia), in kg·m² or kg.
    pub armature: f32,
    /// Viscous damping: the opposing force per unit of speed. Integrated implicitly.
    pub damping: f32,
    /// Dry friction: the largest force that opposes motion on the axis.
    pub friction: f32,
    /// Whether `lower` and `upper` bound the coordinate. Only axes with a scalar coordinate take a
    /// limit: revolute, prismatic and the translations of a free joint.
    pub enable_limit: bool,
    /// Lower bound of the coordinate.
    pub lower: f32,
    /// Upper bound of the coordinate.
    pub upper: f32,
    /// Whether the motor drives the axis speed toward `motor_speed`.
    pub enable_motor: bool,
    /// Motor target speed.
    pub motor_speed: f32,
    /// Largest motor force.
    pub max_motor_force: f32,
}

impl Default for AxisDef {
    fn default() -> Self {
        Self {
            armature: 0.0,
            damping: 0.0,
            friction: 0.0,
            enable_limit: false,
            lower: 0.0,
            upper: 0.0,
            enable_motor: false,
            motor_speed: 0.0,
            max_motor_force: 0.0,
        }
    }
}

/// The joint that attaches a link to its parent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkJoint {
    /// The joint kind.
    pub kind: JointKind,
    /// Frame A in the parent link's frame (in the world for the root link).
    pub parent_frame: Transform,
    /// Frame B in the link's frame.
    pub child_frame: Transform,
    /// Per-axis settings; the first [`JointKind::dof_count`] entries are used.
    pub axes: [AxisDef; 6],
}

impl LinkJoint {
    /// A joint of `kind` between frame A (`parent_frame`) and frame B (`child_frame`) with default
    /// axis settings.
    #[must_use]
    pub fn new(kind: JointKind, parent_frame: Transform, child_frame: Transform) -> Self {
        Self {
            kind,
            parent_frame,
            child_frame,
            axes: [AxisDef::default(); 6],
        }
    }
}

/// One link of an articulation: a rigid body and the joint that attaches it to its parent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkDef {
    /// The caller's stable name for the link, unique in the articulation. Links are ordered by these
    /// keys, never by the order they were passed in.
    pub key: u32,
    /// The parent link's key, or `None` for the root link, whose joint attaches it to the world.
    pub parent: Option<u32>,
    /// The joint to the parent.
    pub joint: LinkJoint,
    /// Mass in kilograms.
    pub mass: f32,
    /// Center of mass in the link's frame.
    pub center_of_mass: Vec3,
    /// Inertia tensor about the center of mass, on the link's axes, in kg·m².
    pub inertia: Mat3,
}

/// Why an articulation could not be built or a call was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArticulationError {
    /// No link was given.
    Empty,
    /// Two links share this key.
    DuplicateKey(u32),
    /// The link with key `link` names a parent key that no link has.
    MissingParent {
        /// Key of the link.
        link: u32,
        /// The parent key it names.
        parent: u32,
    },
    /// No link has `parent: None`.
    NoRoot,
    /// More than one link has `parent: None`; this is the key of the second one.
    SecondRoot(u32),
    /// The link with this key is not reachable from the root (its parents form a loop).
    Unreachable(u32),
    /// A link other than the root uses [`JointKind::Free`].
    FreeJointOffRoot(u32),
    /// The link with this key has a mass, inertia, frame or axis setting that is not finite, or a
    /// negative mass, armature, damping, friction or motor force.
    BadValue(u32),
    /// The link with this key enables a limit on an axis without a scalar coordinate, or with
    /// `lower > upper`.
    BadLimit(u32),
    /// A slice argument has the wrong length.
    LengthMismatch {
        /// The length the call needs.
        expected: usize,
        /// The length it was given.
        got: usize,
    },
    /// A value passed to a call is not finite.
    NotFinite,
}

impl core::fmt::Display for ArticulationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            Self::Empty => write!(f, "an articulation needs at least one link"),
            Self::DuplicateKey(key) => write!(f, "two links share key {key}"),
            Self::MissingParent { link, parent } => {
                write!(f, "link {link} names parent {parent}, which no link has")
            }
            Self::NoRoot => write!(f, "no link is the root (parent: None)"),
            Self::SecondRoot(key) => write!(f, "link {key} is a second root; an articulation is one tree"),
            Self::Unreachable(key) => write!(f, "link {key} is not reachable from the root"),
            Self::FreeJointOffRoot(key) => write!(f, "link {key} uses a free joint but is not the root"),
            Self::BadValue(key) => write!(f, "link {key} has a value that is not finite or is negative"),
            Self::BadLimit(key) => write!(f, "link {key} has a limit on an axis that cannot take one"),
            Self::LengthMismatch { expected, got } => {
                write!(f, "expected a slice of length {expected}, got {got}")
            }
            Self::NotFinite => write!(f, "a value is not finite"),
        }
    }
}

impl std::error::Error for ArticulationError {}

/// The rotation by the rotation vector `w` (axis times angle in radians).
pub(super) fn exp_rotation(w: Vec3, math: &dyn DetMath) -> Quaternion {
    let angle_sq = w.length_squared();
    if angle_sq < 1.0e-8 {
        // Second-order series of sin(θ/2)/θ and cos(θ/2): below 1e-4 rad the next terms are under
        // one ulp, and the division by a tiny angle is avoided.
        let k = 0.5 - angle_sq * (1.0 / 48.0);
        return Quaternion::new(w.scale(k), 1.0 - angle_sq * 0.125);
    }
    let angle = sqrt(angle_sq);
    // det-scan: allow(std_float_fn): DetMath::sin_cos on the caller's provider, not f32::sin_cos.
    let (s, c) = math.sin_cos(0.5 * angle);
    Quaternion::new(w.scale(s / angle), c)
}

/// The rotation vector of the unit quaternion `q`, on the short way round.
pub(super) fn log_rotation(q: Quaternion, math: &dyn DetMath) -> Vec3 {
    let (v, s) = if q.s < 0.0 { (-q.v, -q.s) } else { (q.v, q.s) };
    let len_sq = v.length_squared();
    if len_sq < 1.0e-12 {
        return v.scale(2.0);
    }
    let len = sqrt(len_sq);
    // det-scan: allow(std_float_fn): DetMath::atan2 on the caller's provider, not f32::atan2.
    let angle = 2.0 * math.atan2(len, s);
    v.scale(angle / len)
}

fn read_quat(q: &[f32]) -> Quaternion {
    match *q {
        [x, y, z, w] => Quaternion::new(Vec3::new(x, y, z), w),
        _ => Quaternion::IDENTITY,
    }
}

fn write_quat(out: &mut [f32], q: Quaternion) {
    if let [x, y, z, w] = out {
        *x = q.v.x;
        *y = q.v.y;
        *z = q.v.z;
        *w = q.s;
    }
}

/// Writes the rest coordinates of a joint: zeros, with an identity quaternion where one is held.
pub(super) fn rest_coordinates(kind: JointKind, q: &mut [f32]) {
    q.fill(0.0);
    match kind {
        JointKind::Spherical => write_quat(q, Quaternion::IDENTITY),
        JointKind::Free => {
            if let Some(rot) = q.get_mut(3..7) {
                write_quat(rot, Quaternion::IDENTITY);
            }
        }
        JointKind::Fixed | JointKind::Revolute | JointKind::Prismatic => {}
    }
}

/// Renormalizes the quaternion a joint holds, so coordinates set from outside stay a rotation.
pub(super) fn normalize_coordinates(kind: JointKind, q: &mut [f32]) {
    let rot = match kind {
        JointKind::Spherical => q.get_mut(0..4),
        JointKind::Free => q.get_mut(3..7),
        JointKind::Fixed | JointKind::Revolute | JointKind::Prismatic => None,
    };
    if let Some(rot) = rot {
        let unit = read_quat(rot).normalize();
        write_quat(rot, unit);
    }
}

/// The pose of frame B in frame A for the joint coordinates `q`: a translation on A's axes, then a
/// rotation.
pub(super) fn joint_transform(kind: JointKind, q: &[f32], math: &dyn DetMath) -> (Vec3, Quaternion) {
    match kind {
        JointKind::Fixed => (Vec3::ZERO, Quaternion::IDENTITY),
        JointKind::Revolute => {
            let angle = q.first().copied().unwrap_or(0.0);
            // det-scan: allow(std_float_fn): DetMath::sin_cos on the caller's provider, not f32::sin_cos.
            let (s, c) = math.sin_cos(0.5 * angle);
            (Vec3::ZERO, Quaternion::from_axis_half_cos_sin(Vec3::Z, c, s))
        }
        JointKind::Prismatic => (
            Vec3::new(q.first().copied().unwrap_or(0.0), 0.0, 0.0),
            Quaternion::IDENTITY,
        ),
        JointKind::Spherical => (Vec3::ZERO, read_quat(q)),
        JointKind::Free => match *q {
            [x, y, z, qx, qy, qz, qw] => (Vec3::new(x, y, z), Quaternion::new(Vec3::new(qx, qy, qz), qw)),
            _ => (Vec3::ZERO, Quaternion::IDENTITY),
        },
    }
}

/// Moves the joint coordinates `q` by the generalized displacement `d` (a velocity times a time):
/// scalar coordinates add, and a held quaternion is turned by the exponential of the rotation part,
/// applied on frame A's axes.
pub(super) fn advance(kind: JointKind, q: &mut [f32], d: &[f32], math: &dyn DetMath) {
    match kind {
        JointKind::Fixed => {}
        JointKind::Revolute | JointKind::Prismatic => {
            if let (Some(q0), Some(d0)) = (q.first_mut(), d.first()) {
                *q0 += *d0;
            }
        }
        JointKind::Spherical => {
            if let [wx, wy, wz] = *d {
                let turned = exp_rotation(Vec3::new(wx, wy, wz), math)
                    .mul_quat(read_quat(q))
                    .normalize();
                write_quat(q, turned);
            }
        }
        JointKind::Free => {
            if let ([x, y, z, rot @ ..], [dx, dy, dz, wx, wy, wz]) = (q, d) {
                *x += *dx;
                *y += *dy;
                *z += *dz;
                let turned = exp_rotation(Vec3::new(*wx, *wy, *wz), math)
                    .mul_quat(read_quat(rot))
                    .normalize();
                write_quat(rot, turned);
            }
        }
    }
}
