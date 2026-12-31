// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Ragdoll/Ragdoll.h and Ragdoll.cpp, MIT license.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
//! Ragdolls on the Soft Step solver: settings, inertia stabilization, skeleton mapping, motor and
//! kinematic pose drives, and get-up blending.
//!
//! This module takes plain arrays (parent indices, rest poses, shapes, masses, and joint limits)
//! and depends on no engine animation or ECS type; the bridge from `regia_animation::Skeleton`
//! lives on the facade side (`regia_physics`).
//!
//! All ragdoll joints are Soft Step [`SwingTwistJointDef`] constraints (no position-level
//! correction pass). [`RagdollSettings::stabilize`] ports Jolt's inertia conditioning (based on
//! "Stop my Constraints from Blowing Up!", Oliver Strunk), bounding parent-to-child mass ratios
//! and raising parent principal moments toward the sum of their children's moments. Each joint's
//! depth from the root (and Jolt's leaf-to-root priority key) is stored as metadata for the solver
//! priority scheduler without altering solver order here.

pub mod inertia;
pub mod skeleton;

use std::fmt;

use crate::body::{Body, BodyDef, BodyType, Material, ShapeDef};
use crate::constants::PI;
use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max, det_min};
use crate::geom::shape::{MassData, Shape};
use crate::hash::{Mix, StateHash};
use crate::joint::{
    JointDef, JointError, JointId, JointKind, JointProfile, MotorSettings, MotorState, SpringMode,
    SpringSettings, SwingTwistJointDef, SwingType,
};
use crate::linalg::{Aabb, Mat3, Quaternion, TINY_SQ, Transform, Vec3, sqrt};
use crate::narrow::distance::{DistanceInput, ShapeProxy, SimplexCache, shape_distance};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::world::{BodyError, BodyId, World};

use inertia::{decompose_principal_moments, recompose_inertia};
pub use skeleton::{
    CoreJointPose, CoreSkeleton, CoreSkeletonJoint, CoreSkeletonMapper, CoreSkeletonPose, JointChain,
    JointMapping, LockedTranslation, UnmappedJoint,
};

/// Parameters for [`RagdollSettings::stabilize_with`].
///
/// Defaults match Jolt's `RagdollSettings::Stabilize()` (`0.8`, `1.2`, `2.0`) plus thin-limb leaf
/// conditioning (`min_principal_inertia_ratio = 0.4`, clamping the smallest principal moment of
/// slender capsules to at least 40% of their largest principal moment so axial twist impulses do
/// not spike on thin leaf limbs). Set `min_principal_inertia_ratio = 0.0` for Jolt's exact
/// parent-only inertia pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StabilizeSettings {
    /// Minimum allowed `child_mass / parent_mass` ratio along a dynamic chain.
    pub min_mass_ratio: f32,
    /// Maximum allowed `child_mass / parent_mass` ratio along a dynamic chain.
    pub max_mass_ratio: f32,
    /// Maximum multiplicative factor applied to a parent's largest principal moment of inertia
    /// when raising it toward the sum of its children's moments.
    pub max_inertia_increase: f32,
    /// Minimum ratio `I_min / I_max` enforced on every dynamic part's principal moments of inertia
    /// (`0.0` disables leaf anisotropy clamping).
    pub min_principal_inertia_ratio: f32,
}

impl Default for StabilizeSettings {
    fn default() -> Self {
        Self {
            min_mass_ratio: 0.8,
            max_mass_ratio: 1.2,
            max_inertia_increase: 2.0,
            min_principal_inertia_ratio: 0.4,
        }
    }
}

/// Angular limit and motor configuration for one ragdoll part's parent [`SwingTwistJointDef`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RagdollJointLimits {
    /// Joint anchor point in world (or model) rest-pose space.
    pub anchor: Vec3,
    /// Twist axis (local X of the joint frame) in world (or model) rest-pose space.
    pub twist_axis: Vec3,
    /// Plane axis (local Z of the joint frame) in world (or model) rest-pose space.
    pub plane_axis: Vec3,
    /// Elliptical cone or rectangular pyramid swing boundary.
    pub swing_type: SwingType,
    /// Half-cone angle about local Z (swinging toward normal axis Y), radians in `[0, pi]`.
    pub normal_half_cone_angle: f32,
    /// Half-cone angle about local Y (swinging in the plane toward Z), radians in `[0, pi]`.
    pub plane_half_cone_angle: f32,
    /// Minimum twist angle about local X, radians in `[-pi, pi]`.
    pub twist_min_angle: f32,
    /// Maximum twist angle about local X, radians in `[-pi, pi]`.
    pub twist_max_angle: f32,
    /// Passive joint friction torque (N*m) applied when motors are off.
    pub max_friction_torque: f32,
    /// Base motor settings for the swing axes at strength `1.0`.
    pub swing_motor: MotorSettings,
    /// Base motor settings for the twist axis at strength `1.0`.
    pub twist_motor: MotorSettings,
}

impl Default for RagdollJointLimits {
    fn default() -> Self {
        let motor = MotorSettings::with_limits(SpringSettings::frequency_and_damping(12.0, 1.0), 0.0, 150.0);
        Self {
            anchor: Vec3::ZERO,
            twist_axis: Vec3::X,
            plane_axis: Vec3::Z,
            swing_type: SwingType::Cone,
            normal_half_cone_angle: 0.5,
            plane_half_cone_angle: 0.5,
            twist_min_angle: -0.35,
            twist_max_angle: 0.35,
            max_friction_torque: 2.0,
            swing_motor: motor,
            twist_motor: motor,
        }
    }
}

/// One rigid-body part of a [`RagdollSettings`] (Jolt's `RagdollSettings::Part`).
#[derive(Clone, Debug, PartialEq)]
pub struct RagdollPartDef {
    /// Body creation definition in world (or model) rest-pose coordinates.
    pub body: BodyDef,
    /// Optional explicit mass and body-space inertia override (populated by [`RagdollSettings::stabilize`]).
    pub mass_override: Option<MassData>,
    /// Swing-twist constraint attaching this part to its parent part (`None` for root parts).
    pub to_parent: Option<SwingTwistJointDef>,
}

/// Extra constraint linking two non-parent-child parts in a ragdoll.
#[derive(Clone, Debug, PartialEq)]
pub enum AdditionalConstraintKind {
    /// Suppress collisions between the two parts without applying impulses (S5a `Filter` joint).
    Filter,
    /// Additional swing-twist joint between the two parts.
    SwingTwist(SwingTwistJointDef),
}

/// An additional constraint between two ragdoll parts (Jolt's `RagdollSettings::AdditionalConstraint`).
#[derive(Clone, Debug, PartialEq)]
pub struct AdditionalConstraintDef {
    /// Indices of the two parts in [`RagdollSettings::parts`].
    pub body_idx: [usize; 2],
    /// Constraint kind.
    pub kind: AdditionalConstraintKind,
}

impl AdditionalConstraintDef {
    /// Create a collision-filter constraint between two ragdoll parts.
    #[must_use]
    pub const fn filter(body_a: usize, body_b: usize) -> Self {
        Self {
            body_idx: [body_a, body_b],
            kind: AdditionalConstraintKind::Filter,
        }
    }
}

/// Errors returned when constructing or spawning a ragdoll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RagdollError {
    /// Input arrays have mismatched lengths or are empty.
    MismatchedLengths,
    /// Skeleton joints are not in topological (parent-first) order.
    InvalidHierarchy,
    /// Joint axes are degenerate or parallel.
    InvalidJointFrame(usize),
    /// World refused to create a part body.
    Body(BodyError),
    /// World refused to create a part joint.
    Joint(JointError),
    /// Inertia tensor could not be decomposed during stabilization.
    StabilizeFailed,
}

impl fmt::Display for RagdollError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MismatchedLengths => f.write_str("ragdoll input arrays have mismatched or empty lengths"),
            Self::InvalidHierarchy => f.write_str("ragdoll skeleton joints must be parent-first"),
            Self::InvalidJointFrame(i) => write!(f, "ragdoll part {i} has degenerate joint axes"),
            Self::Body(e) => write!(f, "ragdoll body creation failed: {e}"),
            Self::Joint(e) => write!(f, "ragdoll joint creation failed: {e}"),
            Self::StabilizeFailed => f.write_str("failed to decompose part inertia during stabilization"),
        }
    }
}

impl std::error::Error for RagdollError {}

impl From<BodyError> for RagdollError {
    fn from(e: BodyError) -> Self {
        Self::Body(e)
    }
}

impl From<JointError> for RagdollError {
    fn from(e: JointError) -> Self {
        Self::Joint(e)
    }
}

/// Authoring and runtime template for a ragdoll (Jolt's `RagdollSettings`).
#[derive(Clone, Debug, PartialEq)]
pub struct RagdollSettings {
    /// Skeleton hierarchy (1-on-1 with `parts`).
    pub skeleton: CoreSkeleton,
    /// Rigid-body part definitions and parent joints.
    pub parts: Vec<RagdollPartDef>,
    /// Extra non-parent-child constraints (collision filter pairs or secondary joints).
    pub additional_constraints: Vec<AdditionalConstraintDef>,
    /// Depth from root for each part (`0` = root, `parent + 1` = child); stored for S8 priority mapping.
    pub joint_depths: Vec<u32>,
    /// Jolt's leaf-to-root constraint priority metadata (higher near root); stored for S8.
    pub constraint_priorities: Vec<u32>,
    /// Whether non-adjacent parts of the same ragdoll collide with each other.
    ///
    /// When `false`, all parts of one spawned ragdoll share a unique negative collision group
    /// (preventing self-collision while still colliding with other ragdolls and world geometry).
    /// When `true`, parent-child pairs are filtered by `collide_connected = false` and rest-pose
    /// overlapping pairs are filtered by S5a `Filter` joints.
    pub self_collision: bool,
    /// Mapping from body index to parent-constraint index (`-1` if none).
    body_to_constraint: Vec<i32>,
    /// Mapping from constraint index to `(body_idx_a, body_idx_b)`.
    constraint_to_body_pair: Vec<(usize, usize)>,
}

impl RagdollSettings {
    /// Recommended Soft Step [`JointProfile`] for humanoid ragdolls at 60 Hz (`8` substeps,
    /// `120 Hz` hard rows, damping ratio `1.5`). The default humanoid acceptance bounds limit
    /// exceedance to 1 degree and anchor separation to 1 cm from 0.25 s after 50 m/s impacts
    /// in six directions (ADR-14307).
    pub const RAGDOLL_PROFILE: JointProfile = JointProfile {
        substeps: 8,
        constraint_hertz: 120.0,
        constraint_damping_ratio: 1.5,
    };

    /// Build a [`RagdollSettings`] from plain arrays with no engine types.
    ///
    /// - `parents`: parent part index per part (`-1` for root), parent-first topological order.
    /// - `rest_poses`: initial world/model rigid transform per part.
    /// - `shapes`: collision shape per part in part-local coordinates.
    /// - `masses`: target mass (kg) per part (`<= 0.0` marks a static part).
    /// - `limits`: optional [`RagdollJointLimits`] per part (`None` for root parts).
    /// - `profile`: Soft Step hard-row stiffness/damping profile (e.g. [`JointProfile::JOINT_HEAVY`]).
    ///
    /// # Errors
    /// Returns [`RagdollError`] if array lengths disagree, the hierarchy is not parent-first, or
    /// any joint's twist/plane axes are degenerate.
    pub fn from_arrays(
        parents: &[i32],
        rest_poses: &[Transform],
        shapes: &[Shape],
        masses: &[f32],
        limits: &[Option<RagdollJointLimits>],
        profile: JointProfile,
    ) -> Result<Self, RagdollError> {
        let n = parents.len();
        if n == 0 || rest_poses.len() != n || shapes.len() != n || masses.len() != n || limits.len() != n {
            return Err(RagdollError::MismatchedLengths);
        }
        let skeleton = CoreSkeleton::from_parents(parents);
        if !skeleton.are_joints_correctly_ordered() {
            return Err(RagdollError::InvalidHierarchy);
        }

        let mut parts = Vec::with_capacity(n);
        for i in 0..n {
            let mass = masses[i];
            if !mass.is_finite() {
                return Err(RagdollError::Body(BodyError::InvalidDefinition));
            }
            let body_type = if mass > 0.0 {
                BodyType::Dynamic
            } else {
                BodyType::Static
            };
            let mut shape_def = ShapeDef::new(shapes[i].clone());
            shape_def.material = Material {
                friction: 0.7,
                restitution: 0.0,
                rolling_resistance: 0.0,
                tangent_velocity: Vec3::ZERO,
            };
            let mut body = BodyDef::new(body_type, rest_poses[i].p, shape_def);
            body.rotation = rest_poses[i].q.normalize();
            body.linear_damping = 0.05;
            body.angular_damping = 0.5;

            let mass_override = if body_type == BodyType::Dynamic {
                let unit_md = shapes[i].mass_data(1.0);
                if unit_md.mass > TINY_SQ {
                    let scale = mass / unit_md.mass;
                    Some(MassData {
                        mass,
                        center: unit_md.center,
                        inertia: unit_md.inertia.scale(scale),
                    })
                } else {
                    Some(MassData {
                        mass,
                        center: Vec3::ZERO,
                        inertia: Mat3::diagonal(mass * 0.01, mass * 0.01, mass * 0.01),
                    })
                }
            } else {
                None
            };

            let parent_idx = parents[i];
            let to_parent = if parent_idx >= 0 {
                if let Some(lim) = limits[i] {
                    let world_frame =
                        SwingTwistJointDef::frame_from_axes(lim.anchor, lim.twist_axis, lim.plane_axis)
                            .ok_or(RagdollError::InvalidJointFrame(i))?;
                    let parent_pose = rest_poses[parent_idx as usize];
                    let child_pose = rest_poses[i];
                    let local_frame_a = parent_pose.inv_mul(world_frame);
                    let local_frame_b = child_pose.inv_mul(world_frame);
                    let mut base = profile.apply_to(JointDef {
                        local_frame_a: Transform::new(local_frame_a.p, local_frame_a.q.normalize()),
                        local_frame_b: Transform::new(local_frame_b.p, local_frame_b.q.normalize()),
                        collide_connected: false,
                        ..JointDef::default()
                    });
                    base.collide_connected = false;
                    Some(SwingTwistJointDef {
                        base,
                        swing_type: lim.swing_type,
                        normal_half_cone_angle: lim.normal_half_cone_angle,
                        plane_half_cone_angle: lim.plane_half_cone_angle,
                        twist_min_angle: lim.twist_min_angle,
                        twist_max_angle: lim.twist_max_angle,
                        max_friction_torque: lim.max_friction_torque,
                        swing_motor_settings: lim.swing_motor,
                        twist_motor_settings: lim.twist_motor,
                        swing_motor_state: MotorState::Off,
                        twist_motor_state: MotorState::Off,
                        target_angular_velocity: Vec3::ZERO,
                        target_orientation: Quaternion::IDENTITY,
                    })
                } else {
                    None
                }
            } else {
                None
            };

            parts.push(RagdollPartDef {
                body,
                mass_override,
                to_parent,
            });
        }

        let mut settings = Self {
            skeleton,
            parts,
            additional_constraints: Vec::new(),
            joint_depths: Vec::new(),
            constraint_priorities: Vec::new(),
            self_collision: true,
            body_to_constraint: Vec::new(),
            constraint_to_body_pair: Vec::new(),
        };
        settings.calculate_joint_depths();
        settings.calculate_constraint_priorities(0);
        settings.calculate_body_index_to_constraint_index();
        settings.calculate_constraint_index_to_body_idx_pair();
        Ok(settings)
    }

    /// Condition part masses and inertia tensors for solver stability using Jolt's default
    /// parameters (`RagdollSettings::Stabilize()`).
    ///
    /// Based on: "Stop my Constraints from Blowing Up!", Oliver Strunk:
    /// 1. Bounds the parent-to-child mass ratio along each dynamic chain to `[0.8, 1.2]`,
    ///    preserving total chain mass.
    /// 2. Raises each parent's principal moments of inertia toward the sum of its children's
    ///    principal moments (capped at `2.0x` the parent's largest principal moment).
    pub fn stabilize(&mut self) -> bool {
        self.stabilize_with(StabilizeSettings::default())
    }

    /// Condition part masses and inertia tensors with explicit [`StabilizeSettings`].
    pub fn stabilize_with(&mut self, cfg: StabilizeSettings) -> bool {
        let _span = tracing::trace_span!("phys_core.ragdoll_stabilize").entered();
        let n = self.skeleton.joint_count();
        if n != self.parts.len()
            || !self.skeleton.are_joints_correctly_ordered()
            || !cfg.min_mass_ratio.is_finite()
            || cfg.min_mass_ratio <= 0.0
            || !cfg.max_mass_ratio.is_finite()
            || cfg.max_mass_ratio < cfg.min_mass_ratio
            || !cfg.max_inertia_increase.is_finite()
            || cfg.max_inertia_increase < 1.0
            || !cfg.min_principal_inertia_ratio.is_finite()
            || !(0.0..=1.0).contains(&cfg.min_principal_inertia_ratio)
        {
            return false;
        }
        if n == 0 {
            return true;
        }

        let mut visited = vec![false; n];
        for (p, vis) in self.parts.iter_mut().zip(visited.iter_mut()) {
            let has_mass = p.body.body_type == BodyType::Dynamic;
            *vis = !has_mass;
            if has_mass && p.mass_override.is_none() {
                p.mass_override = Some(p.body.shape.geometry.mass_data(p.body.shape.density));
            }
        }

        for first_idx in 0..n {
            let first_parent = self.skeleton.joints[first_idx].parent_index;
            let parent_visited = first_parent < 0 || visited[first_parent as usize];
            if visited[first_idx] || !parent_visited {
                continue;
            }

            // Collect connected dynamic subtree in BFS order (parents before children).
            let mut indices = Vec::with_capacity(n);
            visited[first_idx] = true;
            indices.push(first_idx);
            let mut next_to_process = 0usize;
            while next_to_process < indices.len() {
                let parent_idx = indices[next_to_process];
                next_to_process += 1;
                for (child_idx, vis) in visited.iter_mut().enumerate() {
                    if !*vis && self.skeleton.joints[child_idx].parent_index == parent_idx as i32 {
                        *vis = true;
                        indices.push(child_idx);
                    }
                }
            }

            // Step 1: bound parent-to-child mass ratios along the chain.
            let mut mass_ratios = vec![0.0_f32; n];
            mass_ratios[indices[0]] = 1.0;
            let mut total_mass_ratio = 1.0_f32;
            for &child_idx in &indices[1..] {
                let parent_idx = self.skeleton.joints[child_idx].parent_index as usize;
                let child_mass = self.parts[child_idx].mass_override.map_or(1.0, |m| m.mass);
                let parent_mass = self.parts[parent_idx].mass_override.map_or(1.0, |m| m.mass);
                let ratio = child_mass / parent_mass;
                mass_ratios[child_idx] =
                    mass_ratios[parent_idx] * det_clamp(ratio, cfg.min_mass_ratio, cfg.max_mass_ratio);
                total_mass_ratio += mass_ratios[child_idx];
            }

            let mut total_mass = 0.0_f32;
            for &idx in &indices {
                total_mass += self.parts[idx].mass_override.map_or(0.0, |m| m.mass);
            }
            let ratio_to_mass = total_mass / total_mass_ratio;

            for &idx in &indices {
                if let Some(md) = &mut self.parts[idx].mass_override {
                    let old_mass = md.mass;
                    let new_mass = mass_ratios[idx] * ratio_to_mass;
                    md.mass = new_mass;
                    if old_mass > 0.0 {
                        md.inertia = md.inertia.scale(new_mass / old_mass);
                    }
                }
            }

            // Step 2: raise parent principal moments toward the sum of its children's moments.
            #[derive(Clone, Copy)]
            struct Principal {
                rotation: Mat3,
                diagonal: Vec3,
                child_sum: f32,
            }
            let mut principals = vec![
                Principal {
                    rotation: Mat3::IDENTITY,
                    diagonal: Vec3::ZERO,
                    child_sum: 0.0,
                };
                n
            ];
            for &idx in &indices {
                let Some(md) = self.parts[idx].mass_override else {
                    return false;
                };
                let Some((rotation, diagonal)) = decompose_principal_moments(md.inertia) else {
                    return false;
                };
                principals[idx] = Principal {
                    rotation,
                    diagonal,
                    child_sum: 0.0,
                };
            }

            // Walk leaves to root so each parent accumulates its entire dynamic subtree.
            for &child_idx in indices[1..].iter().rev() {
                let parent_idx = self.skeleton.joints[child_idx].parent_index as usize;
                let contrib = principals[child_idx].diagonal.x + principals[child_idx].child_sum;
                principals[parent_idx].child_sum += contrib;
            }

            for &idx in &indices {
                let pr = &mut principals[idx];
                let mut minimum = if cfg.min_principal_inertia_ratio > 0.0 {
                    cfg.min_principal_inertia_ratio * pr.diagonal.x
                } else {
                    0.0
                };
                if pr.child_sum != 0.0 {
                    let parent_min = det_min(cfg.max_inertia_increase * pr.diagonal.x, pr.child_sum);
                    minimum = det_max(minimum, parent_min);
                }
                if minimum > 0.0 {
                    pr.diagonal = pr.diagonal.max(Vec3::new(minimum, minimum, minimum));
                    if let Some(md) = &mut self.parts[idx].mass_override {
                        md.inertia = recompose_inertia(pr.rotation, pr.diagonal);
                    }
                }
            }
        }

        true
    }

    /// Store each part's depth from the skeleton root (`0` for root, `parent + 1` for children)
    /// so the solver priority scheduler can map root-to-leaf depth into solver priorities.
    pub fn calculate_joint_depths(&mut self) {
        self.joint_depths = self.skeleton.joint_depths();
    }

    /// Compute Jolt's leaf-to-root constraint priorities (`RagdollSettings::CalculateConstraintPriorities`),
    /// stored as metadata for the solver priority scheduler without changing solver order here.
    pub fn calculate_constraint_priorities(&mut self, base_priority: u32) {
        let n = self.parts.len();
        let mut priorities = vec![base_priority; n];
        for i in (0..n).rev() {
            let mut cur_priority = base_priority;
            let mut j = i as i32;
            while j >= 0 {
                let ju = j as usize;
                if cur_priority > priorities[ju] {
                    priorities[ju] = cur_priority;
                }
                cur_priority = cur_priority.saturating_add(1);
                j = self.skeleton.joints[ju].parent_index;
            }
        }
        self.constraint_priorities = priorities;
    }

    /// Disable collisions between parent-child parts (via `collide_connected = false`) and, when
    /// `rest_model_poses` is provided, between any non-adjacent parts whose rest-pose shapes are
    /// separated by at most `min_separation_distance` (via S5a `Filter` joints).
    pub fn disable_parent_child_collisions(
        &mut self,
        rest_model_poses: Option<&[Transform]>,
        min_separation_distance: f32,
    ) {
        let n = self.parts.len();
        for p in &mut self.parts {
            if let Some(j) = &mut p.to_parent {
                j.base.collide_connected = false;
            }
        }

        let Some(poses) = rest_model_poses else {
            return;
        };
        if poses.len() < n {
            return;
        }

        let already_disabled = |a: usize, b: usize| -> bool {
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            if self.skeleton.joints[lo].parent_index == hi as i32
                || self.skeleton.joints[hi].parent_index == lo as i32
            {
                return true;
            }
            self.additional_constraints.iter().any(|c| {
                let (ca, cb) = if c.body_idx[0] < c.body_idx[1] {
                    (c.body_idx[0], c.body_idx[1])
                } else {
                    (c.body_idx[1], c.body_idx[0])
                };
                ca == lo && cb == hi && matches!(c.kind, AdditionalConstraintKind::Filter)
            })
        };

        let mut new_filters = Vec::new();
        for j1 in 0..n {
            for j2 in (j1 + 1)..n {
                if already_disabled(j1, j2) {
                    continue;
                }
                let dyn1 = self.parts[j1].body.body_type == BodyType::Dynamic;
                let dyn2 = self.parts[j2].body.body_type == BodyType::Dynamic;
                if !dyn1 && !dyn2 {
                    continue;
                }
                if shapes_within_distance(
                    &self.parts[j1].body.shape.geometry,
                    poses[j1],
                    &self.parts[j2].body.shape.geometry,
                    poses[j2],
                    min_separation_distance,
                ) {
                    new_filters.push(AdditionalConstraintDef::filter(j1, j2));
                }
            }
        }
        self.additional_constraints.extend(new_filters);
        self.calculate_constraint_index_to_body_idx_pair();
    }

    /// Rebuild `body_to_constraint` (Jolt's `CalculateBodyIndexToConstraintIndex`).
    pub fn calculate_body_index_to_constraint_index(&mut self) {
        self.body_to_constraint.clear();
        self.body_to_constraint.reserve(self.parts.len());
        let mut constraint_idx = 0_i32;
        for p in &self.parts {
            if p.to_parent.is_some() {
                self.body_to_constraint.push(constraint_idx);
                constraint_idx += 1;
            } else {
                self.body_to_constraint.push(-1);
            }
        }
    }

    /// Rebuild `constraint_to_body_pair` (Jolt's `CalculateConstraintIndexToBodyIdxPair`).
    pub fn calculate_constraint_index_to_body_idx_pair(&mut self) {
        self.constraint_to_body_pair.clear();
        self.constraint_to_body_pair
            .reserve(self.parts.len() + self.additional_constraints.len());
        for (joint_idx, p) in self.parts.iter().enumerate() {
            if p.to_parent.is_some() {
                let parent_idx = self.skeleton.joints[joint_idx].parent_index.max(0) as usize;
                self.constraint_to_body_pair.push((parent_idx, joint_idx));
            }
        }
        for c in &self.additional_constraints {
            self.constraint_to_body_pair.push((c.body_idx[0], c.body_idx[1]));
        }
    }

    /// Map a part index to its parent-constraint index, or `None` if the part has no parent joint.
    #[must_use]
    pub fn constraint_index_for_body(&self, body_idx: usize) -> Option<usize> {
        self.body_to_constraint
            .get(body_idx)
            .copied()
            .filter(|&i| i >= 0)
            .map(|i| i as usize)
    }

    /// Map a constraint index to its `(parent_part_idx, child_part_idx)` pair.
    #[must_use]
    pub fn body_indices_for_constraint(&self, constraint_idx: usize) -> Option<(usize, usize)> {
        self.constraint_to_body_pair.get(constraint_idx).copied()
    }

    /// Spawn a live [`Ragdoll`] in `world` (Jolt's `RagdollSettings::CreateRagdoll`).
    ///
    /// Pass a unique `collision_group_id` in `0..i32::MAX` per ragdoll instance: when
    /// `self_collision == false`, all parts of this ragdoll receive collision group
    /// `-((collision_group_id as i32) + 1)` so parts inside the ragdoll ignore each other while
    /// colliding freely with other ragdolls and world geometry.
    ///
    /// # Errors
    /// Returns [`RagdollError`] if any body or joint definition is invalid.
    pub fn create_ragdoll(
        &self,
        world: &mut World,
        collision_group_id: u32,
    ) -> Result<Ragdoll, RagdollError> {
        let _span = tracing::trace_span!("phys_core.ragdoll_create").entered();
        let n = self.parts.len();
        if n == 0 || n != self.skeleton.joint_count() {
            return Err(RagdollError::MismatchedLengths);
        }
        if !self.skeleton.are_joints_correctly_ordered() {
            return Err(RagdollError::InvalidHierarchy);
        }

        let collision_group = if self.self_collision {
            0
        } else {
            let group = i32::try_from(collision_group_id)
                .ok()
                .and_then(|id| id.checked_add(1))
                .ok_or(RagdollError::Body(BodyError::InvalidDefinition))?;
            -group
        };

        // Check the entire definition before the first insertion so an error cannot orphan parts.
        for (i, part) in self.parts.iter().enumerate() {
            World::validate_body_def(&part.body)?;
            if part.body.body_type == BodyType::Dynamic
                && let Some(md) = part.mass_override
                && !Body::new(&part.body, 0).set_mass_data(md)
            {
                return Err(RagdollError::Body(BodyError::InvalidDefinition));
            }
            if let Some(def) = &part.to_parent {
                if self.skeleton.joints[i].parent_index < 0 {
                    return Err(RagdollError::InvalidHierarchy);
                }
                if !def.base.is_valid() {
                    return Err(RagdollError::Joint(JointError::InvalidDef));
                }
                JointKind::from_swing_twist(def)?;
            }
        }
        for constraint in &self.additional_constraints {
            let [a, b] = constraint.body_idx;
            if a >= n || b >= n {
                return Err(RagdollError::Joint(JointError::InvalidBody));
            }
            if a == b {
                return Err(RagdollError::Joint(JointError::SameBody));
            }
            if let AdditionalConstraintKind::SwingTwist(def) = &constraint.kind {
                if !def.base.is_valid() {
                    return Err(RagdollError::Joint(JointError::InvalidDef));
                }
                JointKind::from_swing_twist(def)?;
            }
        }

        let mut body_ids = Vec::with_capacity(n);
        let mut parents = Vec::with_capacity(n);
        let mut joint_ids = Vec::with_capacity(n);
        let mut local_frame_a = Vec::with_capacity(n);
        let mut local_frame_b = Vec::with_capacity(n);
        let mut base_swing_motors = Vec::with_capacity(n);
        let mut base_twist_motors = Vec::with_capacity(n);

        for (i, part) in self.parts.iter().enumerate() {
            let body_id = world.create_body(&part.body)?;
            if let Some(md) = part.mass_override {
                world.set_body_mass_data(body_id, md);
            }
            if collision_group != 0 {
                world.set_collision_group(body_id, collision_group);
            }
            body_ids.push(body_id);
            let parent_idx = self.skeleton.joints[i].parent_index;
            parents.push(parent_idx);

            if let Some(st_def) = &part.to_parent {
                if parent_idx < 0 || (parent_idx as usize) >= i {
                    return Err(RagdollError::InvalidHierarchy);
                }
                let parent_body = body_ids[parent_idx as usize];
                let jid = world.create_swing_twist_joint(parent_body, body_id, st_def)?;
                joint_ids.push(Some(jid));
                local_frame_a.push(st_def.base.local_frame_a);
                local_frame_b.push(st_def.base.local_frame_b);
                base_swing_motors.push(st_def.swing_motor_settings);
                base_twist_motors.push(st_def.twist_motor_settings);
            } else {
                joint_ids.push(None);
                local_frame_a.push(Transform::IDENTITY);
                local_frame_b.push(Transform::IDENTITY);
                base_swing_motors.push(MotorSettings::default());
                base_twist_motors.push(MotorSettings::default());
            }
        }

        let mut additional_joint_ids = Vec::with_capacity(self.additional_constraints.len());
        for c in &self.additional_constraints {
            let a = body_ids[c.body_idx[0]];
            let b = body_ids[c.body_idx[1]];
            let jid = match &c.kind {
                AdditionalConstraintKind::Filter => world.create_filter_joint(a, b, &JointDef::default())?,
                AdditionalConstraintKind::SwingTwist(st_def) => {
                    world.create_swing_twist_joint(a, b, st_def)?
                }
            };
            additional_joint_ids.push(jid);
        }

        let joint_depths = if self.joint_depths.len() == n {
            self.joint_depths.clone()
        } else {
            self.skeleton.joint_depths()
        };
        let constraint_priorities = if self.constraint_priorities.len() == n {
            self.constraint_priorities.clone()
        } else {
            vec![0; n]
        };

        let mut rest_world = Vec::with_capacity(n);
        for p in &self.parts {
            rest_world.push(Transform::new(p.body.position, p.body.rotation.normalize()));
        }
        let rest_pose = CoreSkeletonPose::from_world_poses(&self.skeleton, &rest_world);

        Ok(Ragdoll {
            body_ids,
            parents,
            joint_ids,
            additional_joint_ids,
            joint_depths,
            constraint_priorities,
            local_frame_a,
            local_frame_b,
            base_swing_motors,
            base_twist_motors,
            collision_group,
            drive_mode: RagdollDriveMode::FullRagdoll,
            drive_targets: rest_pose.joints,
            drive_root_offset: rest_pose.root_offset,
            strengths: vec![0.0; n],
            kinematic_body_types: Vec::new(),
        })
    }

    /// Build a 14-part humanoid ragdoll at `root_position` (feet at `root_position.y`)
    /// with anatomically limited [`SwingTwistJointDef`] joints, rest-pose collision filtering, and
    /// [`RagdollSettings::stabilize`] applied.
    ///
    /// Parts (parent-first order):
    /// 0 pelvis, 1 lower_torso, 2 upper_torso, 3 head,
    /// 4 upper_arm_l, 5 lower_arm_l, 6 upper_arm_r, 7 lower_arm_r,
    /// 8 upper_leg_l, 9 lower_leg_l, 10 foot_l,
    /// 11 upper_leg_r, 12 lower_leg_r, 13 foot_r (13 parent swing-twist joints).
    #[must_use]
    pub fn humanoid(root_position: Vec3, profile: JointProfile) -> Self {
        let deg = PI / 180.0;
        let offset = root_position;

        // Part specs: (name, parent, world_pos, capsule_c1, capsule_c2, radius, mass, limits_opt)
        // Pelvis center sits at `offset + (0, 0.96, 0)` so feet touch `offset.y + 0.0`.
        let p = |x: f32, y: f32, z: f32| Vec3::new(offset.x + x, offset.y + y, offset.z + z);
        let default_motor = |hz: f32, max_t: f32| {
            MotorSettings::with_limits(SpringSettings::frequency_and_damping(hz, 1.0), 0.0, max_t)
        };

        let names = [
            "pelvis",
            "lower_torso",
            "upper_torso",
            "head",
            "upper_arm_l",
            "lower_arm_l",
            "upper_arm_r",
            "lower_arm_r",
            "upper_leg_l",
            "lower_leg_l",
            "foot_l",
            "upper_leg_r",
            "lower_leg_r",
            "foot_r",
        ];
        let parents: [i32; 14] = [-1, 0, 1, 2, 2, 4, 2, 6, 0, 8, 9, 0, 11, 12];
        let rest_poses: [Transform; 14] = [
            Transform::from_translation(p(0.0, 0.96, 0.0)),    // 0 pelvis
            Transform::from_translation(p(0.0, 1.16, 0.0)),    // 1 lower_torso
            Transform::from_translation(p(0.0, 1.38, 0.0)),    // 2 upper_torso
            Transform::from_translation(p(0.0, 1.66, 0.0)),    // 3 head
            Transform::from_translation(p(-0.30, 1.44, 0.0)),  // 4 upper_arm_l
            Transform::from_translation(p(-0.56, 1.44, 0.0)),  // 5 lower_arm_l
            Transform::from_translation(p(0.30, 1.44, 0.0)),   // 6 upper_arm_r
            Transform::from_translation(p(0.56, 1.44, 0.0)),   // 7 lower_arm_r
            Transform::from_translation(p(-0.11, 0.72, 0.0)),  // 8 upper_leg_l
            Transform::from_translation(p(-0.11, 0.34, 0.0)),  // 9 lower_leg_l
            Transform::from_translation(p(-0.11, 0.08, 0.05)), // 10 foot_l
            Transform::from_translation(p(0.11, 0.72, 0.0)),   // 11 upper_leg_r
            Transform::from_translation(p(0.11, 0.34, 0.0)),   // 12 lower_leg_r
            Transform::from_translation(p(0.11, 0.08, 0.05)),  // 13 foot_r
        ];

        let shapes: [Shape; 14] = [
            // 0 pelvis: horizontal capsule across hips
            Shape::capsule(Vec3::new(-0.07, 0.0, 0.0), Vec3::new(0.07, 0.0, 0.0), 0.10),
            // 1 lower_torso
            Shape::capsule(Vec3::new(0.0, -0.05, 0.0), Vec3::new(0.0, 0.05, 0.0), 0.10),
            // 2 upper_torso
            Shape::capsule(Vec3::new(0.0, -0.06, 0.0), Vec3::new(0.0, 0.08, 0.0), 0.12),
            // 3 head
            Shape::sphere(Vec3::ZERO, 0.11),
            // 4 upper_arm_l
            Shape::capsule(Vec3::new(-0.09, 0.0, 0.0), Vec3::new(0.09, 0.0, 0.0), 0.048),
            // 5 lower_arm_l
            Shape::capsule(Vec3::new(-0.09, 0.0, 0.0), Vec3::new(0.09, 0.0, 0.0), 0.042),
            // 6 upper_arm_r
            Shape::capsule(Vec3::new(-0.09, 0.0, 0.0), Vec3::new(0.09, 0.0, 0.0), 0.048),
            // 7 lower_arm_r
            Shape::capsule(Vec3::new(-0.09, 0.0, 0.0), Vec3::new(0.09, 0.0, 0.0), 0.042),
            // 8 upper_leg_l
            Shape::capsule(Vec3::new(0.0, -0.12, 0.0), Vec3::new(0.0, 0.12, 0.0), 0.068),
            // 9 lower_leg_l
            Shape::capsule(Vec3::new(0.0, -0.12, 0.0), Vec3::new(0.0, 0.12, 0.0), 0.055),
            // 10 foot_l
            Shape::capsule(Vec3::new(0.0, 0.0, -0.05), Vec3::new(0.0, 0.0, 0.08), 0.045),
            // 11 upper_leg_r
            Shape::capsule(Vec3::new(0.0, -0.12, 0.0), Vec3::new(0.0, 0.12, 0.0), 0.068),
            // 12 lower_leg_r
            Shape::capsule(Vec3::new(0.0, -0.12, 0.0), Vec3::new(0.0, 0.12, 0.0), 0.055),
            // 13 foot_r
            Shape::capsule(Vec3::new(0.0, 0.0, -0.05), Vec3::new(0.0, 0.0, 0.08), 0.045),
        ];

        // Approximate human segment masses (kg, ~72 kg total).
        let masses: [f32; 14] = [
            11.0, 9.0, 12.0, 4.5, 2.5, 1.8, 2.5, 1.8, 8.0, 4.0, 1.4, 8.0, 4.0, 1.4,
        ];

        let limits: [Option<RagdollJointLimits>; 14] = [
            None, // 0 pelvis (root)
            // 1 lower_torso -> pelvis
            Some(RagdollJointLimits {
                anchor: p(0.0, 1.06, 0.0),
                twist_axis: Vec3::Y,
                plane_axis: Vec3::X,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 35.0 * deg,
                plane_half_cone_angle: 25.0 * deg,
                twist_min_angle: -20.0 * deg,
                twist_max_angle: 20.0 * deg,
                max_friction_torque: 12.0,
                swing_motor: default_motor(20.0, 350.0),
                twist_motor: default_motor(18.0, 240.0),
            }),
            // 2 upper_torso -> lower_torso
            Some(RagdollJointLimits {
                anchor: p(0.0, 1.26, 0.0),
                twist_axis: Vec3::Y,
                plane_axis: Vec3::X,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 35.0 * deg,
                plane_half_cone_angle: 25.0 * deg,
                twist_min_angle: -25.0 * deg,
                twist_max_angle: 25.0 * deg,
                max_friction_torque: 12.0,
                swing_motor: default_motor(20.0, 350.0),
                twist_motor: default_motor(18.0, 240.0),
            }),
            // 3 head -> upper_torso
            Some(RagdollJointLimits {
                anchor: p(0.0, 1.54, 0.0),
                twist_axis: Vec3::Y,
                plane_axis: Vec3::X,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 40.0 * deg,
                plane_half_cone_angle: 35.0 * deg,
                twist_min_angle: -45.0 * deg,
                twist_max_angle: 45.0 * deg,
                max_friction_torque: 6.0,
                swing_motor: default_motor(20.0, 160.0),
                twist_motor: default_motor(18.0, 120.0),
            }),
            // 4 upper_arm_l -> upper_torso (shoulder)
            Some(RagdollJointLimits {
                anchor: p(-0.18, 1.44, 0.0),
                twist_axis: Vec3::new(-1.0, 0.0, 0.0),
                plane_axis: Vec3::Z,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 70.0 * deg,
                plane_half_cone_angle: 80.0 * deg,
                twist_min_angle: -45.0 * deg,
                twist_max_angle: 45.0 * deg,
                max_friction_torque: 8.0,
                swing_motor: default_motor(20.0, 220.0),
                twist_motor: default_motor(18.0, 140.0),
            }),
            // 5 lower_arm_l -> upper_arm_l (elbow)
            Some(RagdollJointLimits {
                anchor: p(-0.43, 1.44, 0.0),
                twist_axis: Vec3::new(-1.0, 0.0, 0.0),
                plane_axis: Vec3::Y,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 65.0 * deg,
                plane_half_cone_angle: 8.0 * deg,
                twist_min_angle: -10.0 * deg,
                twist_max_angle: 10.0 * deg,
                max_friction_torque: 6.0,
                swing_motor: default_motor(20.0, 160.0),
                twist_motor: default_motor(18.0, 100.0),
            }),
            // 6 upper_arm_r -> upper_torso (shoulder)
            Some(RagdollJointLimits {
                anchor: p(0.18, 1.44, 0.0),
                twist_axis: Vec3::X,
                plane_axis: Vec3::Z,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 70.0 * deg,
                plane_half_cone_angle: 80.0 * deg,
                twist_min_angle: -45.0 * deg,
                twist_max_angle: 45.0 * deg,
                max_friction_torque: 8.0,
                swing_motor: default_motor(20.0, 220.0),
                twist_motor: default_motor(18.0, 140.0),
            }),
            // 7 lower_arm_r -> upper_arm_r (elbow)
            Some(RagdollJointLimits {
                anchor: p(0.43, 1.44, 0.0),
                twist_axis: Vec3::X,
                plane_axis: Vec3::Y,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 65.0 * deg,
                plane_half_cone_angle: 8.0 * deg,
                twist_min_angle: -10.0 * deg,
                twist_max_angle: 10.0 * deg,
                max_friction_torque: 6.0,
                swing_motor: default_motor(20.0, 160.0),
                twist_motor: default_motor(18.0, 100.0),
            }),
            // 8 upper_leg_l -> pelvis (hip: plane_axis = +X bends forward/back in sagittal plane)
            Some(RagdollJointLimits {
                anchor: p(-0.11, 0.90, 0.0),
                twist_axis: Vec3::new(0.0, -1.0, 0.0),
                plane_axis: Vec3::X,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 60.0 * deg,
                plane_half_cone_angle: 40.0 * deg,
                twist_min_angle: -30.0 * deg,
                twist_max_angle: 30.0 * deg,
                max_friction_torque: 12.0,
                swing_motor: default_motor(20.0, 380.0),
                twist_motor: default_motor(18.0, 220.0),
            }),
            // 9 lower_leg_l -> upper_leg_l (knee: flexion about +X = normal_half_cone_angle)
            Some(RagdollJointLimits {
                anchor: p(-0.11, 0.53, 0.0),
                twist_axis: Vec3::new(0.0, -1.0, 0.0),
                plane_axis: Vec3::X,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 65.0 * deg,
                plane_half_cone_angle: 8.0 * deg,
                twist_min_angle: -10.0 * deg,
                twist_max_angle: 10.0 * deg,
                max_friction_torque: 8.0,
                swing_motor: default_motor(20.0, 260.0),
                twist_motor: default_motor(18.0, 140.0),
            }),
            // 10 foot_l -> lower_leg_l (ankle: pitch about +X = normal_half_cone_angle)
            Some(RagdollJointLimits {
                anchor: p(-0.11, 0.14, 0.0),
                twist_axis: Vec3::new(0.0, -1.0, 0.0),
                plane_axis: Vec3::X,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 35.0 * deg,
                plane_half_cone_angle: 20.0 * deg,
                twist_min_angle: -15.0 * deg,
                twist_max_angle: 15.0 * deg,
                max_friction_torque: 6.0,
                swing_motor: default_motor(20.0, 160.0),
                twist_motor: default_motor(18.0, 100.0),
            }),
            // 11 upper_leg_r -> pelvis (hip)
            Some(RagdollJointLimits {
                anchor: p(0.11, 0.90, 0.0),
                twist_axis: Vec3::new(0.0, -1.0, 0.0),
                plane_axis: Vec3::X,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 60.0 * deg,
                plane_half_cone_angle: 40.0 * deg,
                twist_min_angle: -30.0 * deg,
                twist_max_angle: 30.0 * deg,
                max_friction_torque: 12.0,
                swing_motor: default_motor(20.0, 380.0),
                twist_motor: default_motor(18.0, 220.0),
            }),
            // 12 lower_leg_r -> upper_leg_r (knee)
            Some(RagdollJointLimits {
                anchor: p(0.11, 0.53, 0.0),
                twist_axis: Vec3::new(0.0, -1.0, 0.0),
                plane_axis: Vec3::X,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 65.0 * deg,
                plane_half_cone_angle: 8.0 * deg,
                twist_min_angle: -10.0 * deg,
                twist_max_angle: 10.0 * deg,
                max_friction_torque: 8.0,
                swing_motor: default_motor(20.0, 260.0),
                twist_motor: default_motor(18.0, 140.0),
            }),
            // 13 foot_r -> lower_leg_r (ankle)
            Some(RagdollJointLimits {
                anchor: p(0.11, 0.14, 0.0),
                twist_axis: Vec3::new(0.0, -1.0, 0.0),
                plane_axis: Vec3::X,
                swing_type: SwingType::Cone,
                normal_half_cone_angle: 35.0 * deg,
                plane_half_cone_angle: 20.0 * deg,
                twist_min_angle: -15.0 * deg,
                twist_max_angle: 15.0 * deg,
                max_friction_torque: 6.0,
                swing_motor: default_motor(20.0, 160.0),
                twist_motor: default_motor(18.0, 100.0),
            }),
        ];

        let mut settings = Self::from_arrays(&parents, &rest_poses, &shapes, &masses, &limits, profile)
            .unwrap_or_else(|_| unreachable!("humanoid table is valid"));

        for (i, &name) in names.iter().enumerate() {
            settings.skeleton.joints[i].name = name.to_string();
            let p_idx = parents[i];
            settings.skeleton.joints[i].parent_name = if p_idx >= 0 {
                names[p_idx as usize].to_string()
            } else {
                String::new()
            };
        }

        settings.stabilize();
        settings.disable_parent_child_collisions(Some(&rest_poses), 0.02);
        settings.self_collision = false;
        settings
    }
}

/// Active drive mode of a live [`Ragdoll`].
#[derive(Clone, Debug, PartialEq)]
pub enum RagdollDriveMode {
    /// Full unpowered ragdoll (all joint motors off, equivalent to all strengths = 0).
    FullRagdoll,
    /// Joint motors drive parts toward `drive_targets` with per-part `strengths` in `[0.0, 1.0]`.
    Powered,
    /// Non-static parts temporarily use kinematic motion and follow velocity targets (no position pass).
    Kinematic,
    /// Smooth get-up blend from a fallen pose back to animation over `duration` seconds.
    GetUp {
        /// Elapsed blend time (s).
        elapsed: f32,
        /// Total get-up duration (s).
        duration: f32,
        /// World-space part poses captured when the get-up began.
        start_poses: Vec<Transform>,
    },
}

impl RagdollDriveMode {
    fn save(&self, w: &mut DetWriter) {
        match self {
            Self::FullRagdoll => w.u8(0),
            Self::Powered => w.u8(1),
            Self::Kinematic => w.u8(2),
            Self::GetUp {
                elapsed,
                duration,
                start_poses,
            } => {
                w.u8(3);
                w.f32(*elapsed);
                w.f32(*duration);
                w.seq(start_poses, |w, xf| {
                    xf.p.save(w);
                    xf.q.save(w);
                });
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::FullRagdoll),
            1 => Ok(Self::Powered),
            2 => Ok(Self::Kinematic),
            3 => {
                let elapsed = r.f32()?;
                let duration = r.f32()?;
                let start_poses = r.seq(|r| Ok(Transform::new(Vec3::load(r)?, Quaternion::load(r)?)))?;
                Ok(Self::GetUp {
                    elapsed,
                    duration,
                    start_poses,
                })
            }
            tag => Err(DetStateError::bad_value(format_args!("ragdoll drive mode {tag}"))),
        }
    }
}

impl StateHash for RagdollDriveMode {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::FullRagdoll => mix.u64(0),
            Self::Powered => mix.u64(1),
            Self::Kinematic => mix.u64(2),
            Self::GetUp {
                elapsed,
                duration,
                start_poses,
            } => {
                mix.u64(3);
                mix.f32(*elapsed);
                mix.f32(*duration);
                mix.u64(start_poses.len() as u64);
                for xf in start_poses {
                    xf.hash_into(mix);
                }
            }
        }
    }
}

/// Measured worst joint limit exceedance and worst anchor separation across a ragdoll.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RagdollLimitsError {
    /// Worst swing or twist angle past any joint limit, in radians (`>= 0.0`).
    pub max_angle_rad: f32,
    /// Worst anchor separation across all parent joints, in meters (`>= 0.0`).
    pub max_separation_m: f32,
}

/// Live ragdoll instance in a [`World`] (Jolt's `Ragdoll`).
///
/// Implements [`DetState`] (`Snapshot`) and [`StateHash`]: the part list, joint depths, drive
/// mode, drive targets, and per-part strengths are all saved and hashed.
#[derive(Clone, Debug, PartialEq)]
pub struct Ragdoll {
    body_ids: Vec<BodyId>,
    parents: Vec<i32>,
    joint_ids: Vec<Option<JointId>>,
    additional_joint_ids: Vec<JointId>,
    joint_depths: Vec<u32>,
    constraint_priorities: Vec<u32>,
    local_frame_a: Vec<Transform>,
    local_frame_b: Vec<Transform>,
    base_swing_motors: Vec<MotorSettings>,
    base_twist_motors: Vec<MotorSettings>,
    collision_group: i32,
    drive_mode: RagdollDriveMode,
    drive_targets: Vec<CoreJointPose>,
    drive_root_offset: Vec3,
    strengths: Vec<f32>,
    kinematic_body_types: Vec<BodyType>,
}

impl Ragdoll {
    /// Number of body parts in this ragdoll.
    #[must_use]
    pub fn body_count(&self) -> usize {
        self.body_ids.len()
    }

    /// Body id of part `index`.
    #[must_use]
    pub fn body_id(&self, index: usize) -> BodyId {
        self.body_ids[index]
    }

    /// All part body ids in skeleton order.
    #[must_use]
    pub fn body_ids(&self) -> &[BodyId] {
        &self.body_ids
    }

    /// Parent index per part (`-1` for root).
    #[must_use]
    pub fn parents(&self) -> &[i32] {
        &self.parents
    }

    /// Parent joint id per part (`None` for root).
    #[must_use]
    pub fn joint_ids(&self) -> &[Option<JointId>] {
        &self.joint_ids
    }

    /// Additional (non-parent-child) joint ids attached to this ragdoll.
    #[must_use]
    pub fn additional_joint_ids(&self) -> &[JointId] {
        &self.additional_joint_ids
    }

    /// Depth from root for each part (`0` = root); stored for S8 solver priority mapping.
    #[must_use]
    pub fn joint_depths(&self) -> &[u32] {
        &self.joint_depths
    }

    /// Leaf-to-root constraint priority metadata per part; stored for S8.
    #[must_use]
    pub fn constraint_priorities(&self) -> &[u32] {
        &self.constraint_priorities
    }

    /// Current drive mode.
    #[must_use]
    pub fn drive_mode(&self) -> &RagdollDriveMode {
        &self.drive_mode
    }

    /// Per-part motor strengths in `[0.0, 1.0]`.
    #[must_use]
    pub fn strengths(&self) -> &[f32] {
        &self.strengths
    }

    /// Current local drive targets per part.
    #[must_use]
    pub fn drive_targets(&self) -> &[CoreJointPose] {
        &self.drive_targets
    }

    /// Collision group id assigned to this ragdoll's bodies.
    #[must_use]
    pub fn collision_group(&self) -> i32 {
        self.collision_group
    }

    /// Wake all bodies in the ragdoll (Jolt's `Ragdoll::Activate`).
    pub fn activate(&self, world: &mut World) {
        for &id in &self.body_ids {
            world.wake_body(id);
        }
    }

    /// Return `true` if any body in the ragdoll is awake (Jolt's `Ragdoll::IsActive`).
    #[must_use]
    pub fn is_active(&self, world: &World) -> bool {
        self.body_ids.iter().any(|&id| world.is_awake(id))
    }

    /// Update the collision group id on all bodies in the ragdoll (Jolt's `Ragdoll::SetGroupID`).
    pub fn set_group_id(&mut self, world: &mut World, group_id: i32) {
        self.collision_group = group_id;
        for &id in &self.body_ids {
            world.set_collision_group(id, group_id);
        }
    }

    /// Instantly move all ragdoll bodies to `root_offset + model_poses[i]` (Jolt's `Ragdoll::SetPose`).
    pub fn set_pose(&self, world: &mut World, root_offset: Vec3, model_poses: &[Transform]) {
        for (&body_id, pose) in self.body_ids.iter().zip(model_poses.iter()) {
            let xf = Transform::new(root_offset + pose.p, pose.q.normalize());
            world.set_body_transform(body_id, xf, false);
        }
    }

    /// Read all ragdoll body transforms into `out_root_offset` and model-space `out_model_poses`
    /// (Jolt's `Ragdoll::GetPose`).
    pub fn get_pose(&self, world: &World, out_root_offset: &mut Vec3, out_model_poses: &mut [Transform]) {
        let n = self.body_ids.len().min(out_model_poses.len());
        if n == 0 {
            *out_root_offset = Vec3::ZERO;
            return;
        }
        let root_xf = world.transform(self.body_ids[0]);
        *out_root_offset = root_xf.p;
        out_model_poses[0] = Transform::new(Vec3::ZERO, root_xf.q);
        for (&body_id, out_pose) in self.body_ids[1..n].iter().zip(out_model_poses[1..n].iter_mut()) {
            let xf = world.transform(body_id);
            *out_pose = Transform::new(xf.p - *out_root_offset, xf.q);
        }
    }

    /// Read world-space transforms of every part in skeleton order.
    #[must_use]
    pub fn world_poses(&self, world: &World) -> Vec<Transform> {
        self.body_ids.iter().map(|&id| world.transform(id)).collect()
    }

    /// Reset warm-start impulses on every joint in the ragdoll (Jolt's `Ragdoll::ResetWarmStart`).
    pub fn reset_warm_start(&self, world: &mut World) {
        for &jid in self.joint_ids.iter().flatten() {
            let _ = world.reset_joint_warm_start(jid);
        }
        for &jid in &self.additional_joint_ids {
            let _ = world.reset_joint_warm_start(jid);
        }
    }

    /// Set a uniform motor strength in `[0.0, 1.0]` across all parts.
    ///
    /// Setting strength `0.0` switches all motors to [`MotorState::Off`] (identical to a full
    /// ragdoll).
    pub fn set_strength_all(&mut self, world: &mut World, strength: f32) {
        self.restore_motion_types(world);
        let s = det_clamp(strength, 0.0, 1.0);
        self.strengths.fill(s);
        if s == 0.0 {
            self.drive_mode = RagdollDriveMode::FullRagdoll;
            self.turn_off_all_motors(world);
        } else {
            self.drive_mode = RagdollDriveMode::Powered;
            self.apply_current_motor_targets(world);
        }
    }

    /// Set the motor strength for one part in `[0.0, 1.0]`.
    pub fn set_part_strength(&mut self, world: &mut World, part_index: usize, strength: f32) {
        if part_index >= self.strengths.len() {
            return;
        }
        let was_kinematic = !self.kinematic_body_types.is_empty();
        self.restore_motion_types(world);
        let s = det_clamp(strength, 0.0, 1.0);
        self.strengths[part_index] = s;
        if self.strengths.iter().all(|&v| v == 0.0) {
            self.drive_mode = RagdollDriveMode::FullRagdoll;
        } else {
            self.drive_mode = RagdollDriveMode::Powered;
        }
        if was_kinematic {
            self.apply_current_motor_targets(world);
        } else {
            self.apply_part_motor(world, part_index, None);
            if s > 0.0 && self.joint_ids[part_index].is_some() {
                self.activate(world);
            }
        }
    }

    /// Switch immediately to a full unpowered ragdoll (all strengths `0.0`, all motors off).
    pub fn set_full_ragdoll(&mut self, world: &mut World) {
        self.set_strength_all(world, 0.0);
    }

    /// Switch non-static parts to kinematic motion, preserving their original types and mass data
    /// for a later full or powered mode. Motors are disabled while velocity targets own motion.
    pub fn set_kinematic(&mut self, world: &mut World) {
        self.enter_kinematic_drive(world);
        self.drive_mode = RagdollDriveMode::Kinematic;
    }

    /// Drive all bodies toward `root_offset + model_poses[i]` by setting the linear and angular
    /// velocities that reach the pose at the end of a step of `dt` seconds
    /// (Jolt's `Ragdoll::DriveToPoseUsingKinematics`, no position pass).
    pub fn drive_to_pose_using_kinematics(
        &mut self,
        world: &mut World,
        root_offset: Vec3,
        model_poses: &[Transform],
        dt: f32,
    ) {
        let _span = tracing::trace_span!("phys_core.ragdoll_drive_kinematic").entered();
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        self.set_kinematic(world);
        self.drive_root_offset = root_offset;
        for (&body_id, pose) in self.body_ids.iter().zip(model_poses.iter()) {
            let target = Transform::new(root_offset + pose.p, pose.q.normalize());
            world.set_target_transform(body_id, target, dt, true);
        }
    }

    /// Drive all parent joints toward `pose` using their [`SwingTwistJointDef`] motors scaled by
    /// each part's strength in [`Self::strengths`] (Jolt's `Ragdoll::DriveToPoseUsingMotors`).
    ///
    /// Any part with `strength == 0.0` keeps its motors [`MotorState::Off`] so strength 0 matches
    /// a full ragdoll bit for bit.
    pub fn drive_to_pose_using_motors(&mut self, world: &mut World, pose: &CoreSkeletonPose) {
        let _span = tracing::trace_span!("phys_core.ragdoll_drive_motors").entered();
        self.restore_motion_types(world);
        self.drive_root_offset = pose.root_offset;
        let n = self.body_ids.len().min(pose.joints.len());
        self.drive_targets
            .resize(self.body_ids.len(), CoreJointPose::IDENTITY);
        self.drive_targets[..n].copy_from_slice(&pose.joints[..n]);

        if self.strengths.iter().all(|&s| s == 0.0) {
            self.drive_mode = RagdollDriveMode::FullRagdoll;
            self.turn_off_all_motors(world);
            return;
        }
        self.drive_mode = RagdollDriveMode::Powered;
        self.apply_current_motor_targets(world);
    }

    /// Drive all parent joints toward `pose` with both position and velocity targets computed from
    /// `prev_pose -> pose` over `dt` (Jolt's two-pose `Ragdoll::DriveToPoseUsingMotors`).
    pub fn drive_to_pose_using_motors_with_velocity(
        &mut self,
        world: &mut World,
        prev_pose: &CoreSkeletonPose,
        pose: &CoreSkeletonPose,
        dt: f32,
        math: &dyn DetMath,
    ) {
        let _span = tracing::trace_span!("phys_core.ragdoll_drive_motors_vel").entered();
        if !dt.is_finite() || dt <= 0.0 {
            self.drive_to_pose_using_motors(world, pose);
            return;
        }
        self.restore_motion_types(world);
        self.drive_root_offset = pose.root_offset;
        let n = self
            .body_ids
            .len()
            .min(pose.joints.len())
            .min(prev_pose.joints.len());
        self.drive_targets
            .resize(self.body_ids.len(), CoreJointPose::IDENTITY);
        self.drive_targets[..n].copy_from_slice(&pose.joints[..n]);

        if self.strengths.iter().all(|&s| s == 0.0) {
            self.drive_mode = RagdollDriveMode::FullRagdoll;
            self.turn_off_all_motors(world);
            return;
        }
        self.drive_mode = RagdollDriveMode::Powered;
        let mut any_active = false;
        for i in 0..n {
            if self.strengths[i] > 0.0 && self.joint_ids[i].is_some() {
                any_active = true;
                let dq = pose.joints[i]
                    .rotation
                    .mul_quat(prev_pose.joints[i].rotation.conjugate())
                    .normalize();
                let ang_vel_body1 = quat_angular_velocity(dq, dt, math);
                // Express target angular velocity in body 2's constraint space.
                let parent_idx = self.parents[i] as usize;
                let q1 = world.rotation(self.body_ids[parent_idx]);
                let q2 = world.rotation(self.body_ids[i]);
                let body1_to_body2 = q2.inv_mul(q1);
                let w_b2 = body1_to_body2.rotate(ang_vel_body1);
                let w_constraint = self.local_frame_b[i].q.inv_rotate(w_b2);
                self.apply_part_motor(world, i, Some(w_constraint));
            } else {
                self.apply_part_motor(world, i, None);
            }
        }
        if any_active {
            self.activate(world);
        }
    }

    /// Begin a smooth get-up blend from the ragdoll's current world poses back to animation over
    /// `duration` seconds.
    pub fn start_get_up(&mut self, world: &World, duration: f32) {
        let dur = det_max(duration, 1.0e-3);
        let start_poses = self.world_poses(world);
        self.drive_mode = RagdollDriveMode::GetUp {
            elapsed: 0.0,
            duration: dur,
            start_poses,
        };
    }

    /// Advance an active get-up blend by `dt` seconds toward `target_pose`, returning
    /// `(blend_alpha, blended_world_poses)`.
    ///
    /// Uses cubic smoothstep `alpha = t * t * (3 - 2 * t)` to interpolate `start_poses` into
    /// `target_pose` and drives the ragdoll bodies via velocity targets (`set_target_transform`)
    /// so the get-up transitions smoothly with no position snapping. Dynamic parts temporarily use
    /// kinematic motion; the completed target is held until an explicit full or powered mode change.
    pub fn step_get_up(
        &mut self,
        world: &mut World,
        target_pose: &CoreSkeletonPose,
        dt: f32,
    ) -> (f32, Vec<Transform>) {
        let _span = tracing::trace_span!("phys_core.ragdoll_get_up").entered();
        if !dt.is_finite() || dt <= 0.0 {
            let alpha = match self.drive_mode {
                RagdollDriveMode::GetUp {
                    elapsed, duration, ..
                } => {
                    let t = det_clamp(elapsed / duration, 0.0, 1.0);
                    t * t * (3.0 - 2.0 * t)
                }
                _ => 1.0,
            };
            return (alpha, self.world_poses(world));
        }
        if matches!(self.drive_mode, RagdollDriveMode::GetUp { .. }) {
            self.enter_kinematic_drive(world);
        }
        let (elapsed, duration, start_poses) = match &mut self.drive_mode {
            RagdollDriveMode::GetUp {
                elapsed,
                duration,
                start_poses,
            } => {
                *elapsed = det_min(*elapsed + det_max(dt, 0.0), *duration);
                (*elapsed, *duration, start_poses.clone())
            }
            _ => {
                let poses = self.world_poses(world);
                return (1.0, poses);
            }
        };

        let t = det_clamp(elapsed / duration, 0.0, 1.0);
        let alpha = t * t * (3.0 - 2.0 * t);

        let n = self.body_ids.len().min(target_pose.model_poses.len());
        let mut blended = Vec::with_capacity(n);
        for i in 0..n {
            let from = start_poses.get(i).copied().unwrap_or(Transform::IDENTITY);
            let to = target_pose.world_pose(i);
            let xf = blend_transform(from, to, alpha);
            blended.push(xf);
            if dt > 0.0 {
                world.set_target_transform(self.body_ids[i], xf, dt, true);
            }
        }
        // Ramp recorded motor strengths along the same smoothstep curve so saved state tracks progress.
        self.strengths.fill(alpha);
        self.drive_root_offset = target_pose.root_offset;
        if target_pose.joints.len() >= n {
            self.drive_targets
                .resize(self.body_ids.len(), CoreJointPose::IDENTITY);
            self.drive_targets[..n].copy_from_slice(&target_pose.joints[..n]);
        }

        (alpha, blended)
    }

    /// Set linear and angular velocity on every body in the ragdoll.
    pub fn set_linear_and_angular_velocity(
        &self,
        world: &mut World,
        linear_velocity: Vec3,
        angular_velocity: Vec3,
    ) {
        for &id in &self.body_ids {
            world.set_linear_velocity(id, linear_velocity);
            world.set_angular_velocity(id, angular_velocity);
        }
    }

    /// Set linear velocity on every body in the ragdoll.
    pub fn set_linear_velocity(&self, world: &mut World, linear_velocity: Vec3) {
        for &id in &self.body_ids {
            world.set_linear_velocity(id, linear_velocity);
        }
    }

    /// Add `delta_v` (m/s) to the linear velocity of every body in the ragdoll.
    pub fn add_linear_velocity(&self, world: &mut World, delta_v: Vec3) {
        for &id in &self.body_ids {
            world.add_linear_velocity(id, delta_v);
        }
    }

    /// Apply `impulse` (kg·m/s) to every body's center of mass.
    pub fn add_impulse(&self, world: &mut World, impulse: Vec3) {
        for &id in &self.body_ids {
            world.apply_linear_impulse(id, impulse);
        }
    }

    /// World-space transform of the root body (`body_ids[0]`).
    #[must_use]
    pub fn root_transform(&self, world: &World) -> Transform {
        self.body_ids
            .first()
            .map_or(Transform::IDENTITY, |&id| world.transform(id))
    }

    /// Combined world-space AABB enclosing all bodies in the ragdoll.
    #[must_use]
    pub fn world_bounds(&self, world: &World) -> Aabb {
        let Some(&first) = self.body_ids.first() else {
            return Aabb::default();
        };
        let mut bounds = world.body_aabb(first);
        for &id in &self.body_ids[1..] {
            let b = world.body_aabb(id);
            bounds = Aabb {
                lower: bounds.lower.min(b.lower),
                upper: bounds.upper.max(b.upper),
            };
        }
        bounds
    }

    /// Measure the worst joint limit exceedance (radians) and worst anchor separation (meters)
    /// across all parent joints of this ragdoll.
    #[must_use]
    pub fn measure_limit_errors(&self, world: &World, math: &dyn DetMath) -> RagdollLimitsError {
        let mut out = RagdollLimitsError::default();
        for &jid in self.joint_ids.iter().flatten() {
            if let Ok((swing_ex, twist_ex)) = world.swing_twist_limit_excess(jid, math) {
                out.max_angle_rad = det_max(out.max_angle_rad, det_max(swing_ex, twist_ex));
            }
            if let Ok(sep) = world.joint_separation(jid) {
                out.max_separation_m = det_max(out.max_separation_m, sep.length());
            }
        }
        out
    }

    fn turn_off_all_motors(&self, world: &mut World) {
        for &jid in self.joint_ids.iter().flatten() {
            let _ = world.set_swing_twist_motor_states(jid, MotorState::Off, MotorState::Off);
        }
    }

    fn enter_kinematic_drive(&mut self, world: &mut World) {
        if self.kinematic_body_types.is_empty() {
            self.kinematic_body_types = self.body_ids.iter().map(|&id| world.body_type(id)).collect();
            for &id in &self.body_ids {
                world.set_ragdoll_motion_type(id, BodyType::Kinematic);
            }
        }
        self.turn_off_all_motors(world);
    }

    fn restore_motion_types(&mut self, world: &mut World) {
        for (&id, body_type) in self.body_ids.iter().zip(self.kinematic_body_types.drain(..)) {
            world.set_ragdoll_motion_type(id, body_type);
        }
    }

    fn apply_current_motor_targets(&self, world: &mut World) {
        let mut any_active = false;
        for i in 0..self.body_ids.len() {
            if self.strengths[i] > 0.0 && self.joint_ids[i].is_some() {
                any_active = true;
            }
            self.apply_part_motor(world, i, None);
        }
        if any_active {
            self.activate(world);
        }
    }

    fn apply_part_motor(&self, world: &mut World, i: usize, target_vel: Option<Vec3>) {
        let Some(jid) = self.joint_ids[i] else {
            return;
        };
        let s = det_clamp(self.strengths[i], 0.0, 1.0);
        if s <= 0.0 {
            let _ = world.set_swing_twist_motor_states(jid, MotorState::Off, MotorState::Off);
            return;
        }
        let swing_cfg = scale_motor_settings(self.base_swing_motors[i], s);
        let twist_cfg = scale_motor_settings(self.base_twist_motors[i], s);
        let _ = world.set_swing_twist_motor_settings(jid, swing_cfg, twist_cfg);

        let desired_rel = self
            .drive_targets
            .get(i)
            .map_or(Quaternion::IDENTITY, |t| t.rotation.normalize());
        let target_q = self.local_frame_a[i]
            .q
            .inv_mul(desired_rel.mul_quat(self.local_frame_b[i].q))
            .normalize();
        let _ = world.set_swing_twist_target_orientation(jid, target_q);

        match target_vel {
            Some(w) => {
                let _ = world.set_swing_twist_target_angular_velocity(jid, w);
                let _ = world.set_swing_twist_motor_states(
                    jid,
                    MotorState::PositionAndVelocity,
                    MotorState::PositionAndVelocity,
                );
            }
            None => {
                let _ = world.set_swing_twist_target_angular_velocity(jid, Vec3::ZERO);
                let _ = world.set_swing_twist_motor_states(jid, MotorState::Position, MotorState::Position);
            }
        }
    }
}

impl StateHash for Ragdoll {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.body_ids.len() as u64);
        for id in &self.body_ids {
            mix.u64(id.index() as u64);
        }
        mix.u64(self.parents.len() as u64);
        for &p in &self.parents {
            mix.u64(i64::from(p) as u64);
        }
        mix.u64(self.joint_ids.len() as u64);
        for j in &self.joint_ids {
            match j {
                Some(id) => {
                    mix.u64(1);
                    mix.u64(i64::from(id.0) as u64);
                }
                None => mix.u64(0),
            }
        }
        mix.u64(self.additional_joint_ids.len() as u64);
        for id in &self.additional_joint_ids {
            mix.u64(i64::from(id.0) as u64);
        }
        mix.u64(self.joint_depths.len() as u64);
        for &d in &self.joint_depths {
            mix.u64(u64::from(d));
        }
        mix.u64(self.constraint_priorities.len() as u64);
        for &pr in &self.constraint_priorities {
            mix.u64(u64::from(pr));
        }
        for xf in &self.local_frame_a {
            xf.hash_into(mix);
        }
        for xf in &self.local_frame_b {
            xf.hash_into(mix);
        }
        for m in &self.base_swing_motors {
            hash_motor_settings(m, mix);
        }
        for m in &self.base_twist_motors {
            hash_motor_settings(m, mix);
        }
        mix.u64(i64::from(self.collision_group) as u64);
        self.drive_mode.hash_into(mix);
        mix.u64(self.drive_targets.len() as u64);
        for t in &self.drive_targets {
            t.hash_into(mix);
        }
        self.drive_root_offset.hash_into(mix);
        mix.u64(self.strengths.len() as u64);
        for &s in &self.strengths {
            mix.f32(s);
        }
        if !self.kinematic_body_types.is_empty() {
            mix.u64(self.kinematic_body_types.len() as u64);
            for &body_type in &self.kinematic_body_types {
                mix.u64(match body_type {
                    BodyType::Static => 0,
                    BodyType::Dynamic => 1,
                    BodyType::Kinematic => 2,
                });
            }
        }
    }
}

impl DetState for Ragdoll {
    const STATE_TAG: [u8; 8] = *b"phyragdl";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        w.seq(&self.body_ids, |w, id| w.u32(id.index() as u32));
        w.seq(&self.parents, |w, &p| w.i32(p));
        w.seq(&self.joint_ids, |w, j| match j {
            Some(id) => {
                w.bool(true);
                w.i32(id.0);
            }
            None => w.bool(false),
        });
        w.seq(&self.additional_joint_ids, |w, id| w.i32(id.0));
        w.seq(&self.joint_depths, |w, &d| w.u32(d));
        w.seq(&self.constraint_priorities, |w, &pr| w.u32(pr));
        w.seq(&self.local_frame_a, |w, xf| {
            xf.p.save(w);
            xf.q.save(w);
        });
        w.seq(&self.local_frame_b, |w, xf| {
            xf.p.save(w);
            xf.q.save(w);
        });
        w.seq(&self.base_swing_motors, |w, m| save_motor_settings(m, w));
        w.seq(&self.base_twist_motors, |w, m| save_motor_settings(m, w));
        w.i32(self.collision_group);
        self.drive_mode.save(w);
        w.seq(&self.drive_targets, |w, t| t.save(w));
        self.drive_root_offset.save(w);
        w.seq(&self.strengths, |w, &s| w.f32(s));
        w.seq(&self.kinematic_body_types, |w, body_type| {
            w.u8(match body_type {
                BodyType::Static => 0,
                BodyType::Dynamic => 1,
                BodyType::Kinematic => 2,
            })
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let body_indices = r.seq(|r| r.u32())?;
        let mut body_ids = Vec::with_capacity(body_indices.len());
        for idx in body_indices {
            body_ids.push(BodyId::from_index(idx));
        }
        let parents = r.seq(|r| r.i32())?;
        let joint_ids = r.seq(|r| {
            if r.bool()? {
                Ok(Some(JointId(r.i32()?)))
            } else {
                Ok(None)
            }
        })?;
        let additional_joint_ids = r.seq(|r| Ok(JointId(r.i32()?)))?;
        let joint_depths = r.seq(|r| r.u32())?;
        let constraint_priorities = r.seq(|r| r.u32())?;
        let local_frame_a = r.seq(|r| Ok(Transform::new(Vec3::load(r)?, Quaternion::load(r)?)))?;
        let local_frame_b = r.seq(|r| Ok(Transform::new(Vec3::load(r)?, Quaternion::load(r)?)))?;
        let base_swing_motors = r.seq(load_motor_settings)?;
        let base_twist_motors = r.seq(load_motor_settings)?;
        let collision_group = r.i32()?;
        let drive_mode = RagdollDriveMode::load(r)?;
        let drive_targets = r.seq(CoreJointPose::load)?;
        let drive_root_offset = Vec3::load(r)?;
        let strengths = r.seq(|r| r.f32())?;
        let kinematic_body_types = r.seq(|r| match r.u8()? {
            0 => Ok(BodyType::Static),
            1 => Ok(BodyType::Dynamic),
            2 => Ok(BodyType::Kinematic),
            tag => Err(DetStateError::bad_value(format_args!("ragdoll body type {tag}"))),
        })?;
        let n = body_ids.len();
        let lengths = [
            parents.len(),
            joint_ids.len(),
            joint_depths.len(),
            constraint_priorities.len(),
            local_frame_a.len(),
            local_frame_b.len(),
            base_swing_motors.len(),
            base_twist_motors.len(),
            drive_targets.len(),
            strengths.len(),
        ];
        if lengths.iter().any(|&len| len != n)
            || !(kinematic_body_types.is_empty() || kinematic_body_types.len() == n)
        {
            return Err(DetStateError::bad_value(
                "ragdoll arrays differ in length from its parts",
            ));
        }
        for (&parent, joint) in parents.iter().zip(&joint_ids) {
            let has_parent = usize::try_from(parent).is_ok_and(|p| p < n);
            if !has_parent && (parent != -1 || joint.is_some()) {
                return Err(DetStateError::bad_value(format_args!("ragdoll parent {parent}")));
            }
        }
        Ok(Self {
            body_ids,
            parents,
            joint_ids,
            additional_joint_ids,
            joint_depths,
            constraint_priorities,
            local_frame_a,
            local_frame_b,
            base_swing_motors,
            base_twist_motors,
            collision_group,
            drive_mode,
            drive_targets,
            drive_root_offset,
            strengths,
            kinematic_body_types,
        })
    }
}

fn hash_motor_settings(m: &MotorSettings, mix: &mut Mix) {
    let mode_tag = match m.spring.mode {
        SpringMode::FrequencyAndDamping => 0u64,
        SpringMode::StiffnessAndDamping => 1u64,
        SpringMode::MassNormalizedStiffnessAndDamping => 2u64,
    };
    mix.u64(mode_tag);
    mix.f32(m.spring.frequency_or_stiffness);
    mix.f32(m.spring.damping);
    mix.f32(m.min_force_limit);
    mix.f32(m.max_force_limit);
    mix.f32(m.min_torque_limit);
    mix.f32(m.max_torque_limit);
}

fn save_motor_settings(m: &MotorSettings, w: &mut DetWriter) {
    let mode_tag = match m.spring.mode {
        SpringMode::FrequencyAndDamping => 0u8,
        SpringMode::StiffnessAndDamping => 1u8,
        SpringMode::MassNormalizedStiffnessAndDamping => 2u8,
    };
    w.u8(mode_tag);
    w.f32(m.spring.frequency_or_stiffness);
    w.f32(m.spring.damping);
    w.f32(m.min_force_limit);
    w.f32(m.max_force_limit);
    w.f32(m.min_torque_limit);
    w.f32(m.max_torque_limit);
}

fn load_motor_settings(r: &mut DetReader<'_>) -> Result<MotorSettings, DetStateError> {
    let mode = match r.u8()? {
        0 => SpringMode::FrequencyAndDamping,
        1 => SpringMode::StiffnessAndDamping,
        2 => SpringMode::MassNormalizedStiffnessAndDamping,
        tag => return Err(DetStateError::bad_value(format_args!("spring mode {tag}"))),
    };
    let frequency_or_stiffness = r.f32()?;
    let damping = r.f32()?;
    Ok(MotorSettings {
        spring: SpringSettings {
            mode,
            frequency_or_stiffness,
            damping,
        },
        min_force_limit: r.f32()?,
        max_force_limit: r.f32()?,
        min_torque_limit: r.f32()?,
        max_torque_limit: r.f32()?,
    })
}

/// Scale a base [`MotorSettings`] by strength `s` in `(0.0, 1.0]`.
fn scale_motor_settings(mut cfg: MotorSettings, s: f32) -> MotorSettings {
    let root_s = sqrt(s);
    match cfg.spring.mode {
        SpringMode::FrequencyAndDamping => {
            cfg.spring.frequency_or_stiffness *= root_s;
        }
        SpringMode::StiffnessAndDamping | SpringMode::MassNormalizedStiffnessAndDamping => {
            cfg.spring.frequency_or_stiffness *= s;
            cfg.spring.damping *= root_s;
        }
    }
    cfg.min_force_limit *= s;
    cfg.max_force_limit *= s;
    cfg.min_torque_limit *= s;
    cfg.max_torque_limit *= s;
    cfg
}

/// Shortest-arc linear + normalized-quaternion interpolation between two rigid transforms.
#[must_use]
pub fn blend_transform(a: Transform, b: Transform, alpha: f32) -> Transform {
    let p = Vec3::lerp(a.p, b.p, alpha);
    let dot = a.q.v.dot(b.q.v) + a.q.s * b.q.s;
    let bq = if dot < 0.0 {
        Quaternion::new(-b.q.v, -b.q.s)
    } else {
        b.q
    };
    let k = 1.0 - alpha;
    let q = Quaternion::new(
        Vec3::new(
            k * a.q.v.x + alpha * bq.v.x,
            k * a.q.v.y + alpha * bq.v.y,
            k * a.q.v.z + alpha * bq.v.z,
        ),
        k * a.q.s + alpha * bq.s,
    )
    .normalize();
    Transform::new(p, q)
}

/// Angular velocity vector (rad/s) corresponding to unit delta quaternion `dq` over `dt` seconds.
fn quat_angular_velocity(dq: Quaternion, dt: f32, math: &dyn DetMath) -> Vec3 {
    let q = if dq.s < 0.0 {
        Quaternion::new(-dq.v, -dq.s)
    } else {
        dq
    };
    let (v_len, axis) = q.v.length_and_normalize();
    if v_len <= TINY_SQ {
        return Vec3::ZERO;
    }
    let angle = 2.0 * DetMath::atan2(math, v_len, q.s);
    axis.scale(angle / dt)
}

/// Check whether two shapes at transforms `xf_a`, `xf_b` are within `min_separation` of each other.
fn shapes_within_distance(
    shape_a: &Shape,
    xf_a: Transform,
    shape_b: &Shape,
    xf_b: Transform,
    min_separation: f32,
) -> bool {
    let aabb_a = shape_a.compute_aabb(xf_a).inflate(det_max(min_separation, 0.0));
    let aabb_b = shape_b.compute_aabb(xf_b);
    if !aabb_a.overlaps(aabb_b) {
        return false;
    }

    // Build point proxies for convex shapes and run GJK shape_distance.
    let mut pts_a = Vec::new();
    let mut pts_b = Vec::new();
    let Some(rad_a) = shape_to_points(shape_a, &mut pts_a) else {
        return true;
    };
    let Some(rad_b) = shape_to_points(shape_b, &mut pts_b) else {
        return true;
    };
    let rel_xf = xf_a.inv_mul(xf_b);
    let input = DistanceInput {
        proxy_a: ShapeProxy::new(&pts_a, rad_a),
        proxy_b: ShapeProxy::new(&pts_b, rad_b),
        transform: rel_xf,
        use_radii: true,
    };
    let mut cache = SimplexCache::default();
    let out = shape_distance(&input, &mut cache, None);
    out.distance <= min_separation
}

fn shape_to_points(shape: &Shape, out_pts: &mut Vec<Vec3>) -> Option<f32> {
    out_pts.clear();
    match shape {
        Shape::Sphere(s) => {
            out_pts.push(s.center);
            Some(s.radius)
        }
        Shape::Capsule(c) => {
            out_pts.push(c.center1);
            out_pts.push(c.center2);
            Some(c.radius)
        }
        Shape::Hull(h) => {
            out_pts.extend_from_slice(&h.points);
            Some(0.0)
        }
        _ => None,
    }
}

#[cfg(test)]
mod load_shape_tests {
    use super::*;

    fn pair() -> Ragdoll {
        let motors = vec![MotorSettings::default(); 2];
        Ragdoll {
            body_ids: vec![BodyId::from_index(0), BodyId::from_index(1)],
            parents: vec![-1, 0],
            joint_ids: vec![None, Some(JointId(0))],
            additional_joint_ids: Vec::new(),
            joint_depths: vec![0, 1],
            constraint_priorities: vec![1, 0],
            local_frame_a: vec![Transform::IDENTITY; 2],
            local_frame_b: vec![Transform::IDENTITY; 2],
            base_swing_motors: motors.clone(),
            base_twist_motors: motors,
            collision_group: -1,
            drive_mode: RagdollDriveMode::FullRagdoll,
            drive_targets: vec![CoreJointPose::default(); 2],
            drive_root_offset: Vec3::ZERO,
            strengths: vec![1.0; 2],
            kinematic_body_types: Vec::new(),
        }
    }

    fn reload(edit: impl Fn(&mut Ragdoll)) -> Result<Ragdoll, DetStateError> {
        let mut ragdoll = pair();
        edit(&mut ragdoll);
        let bytes = crate::state::snapshot(&ragdoll, 0)?;
        crate::state::restore(&bytes).map(|(_, r)| r)
    }

    #[test]
    fn a_ragdoll_whose_part_arrays_disagree_does_not_load() {
        reload(|_| {}).expect("a well formed pair loads");
        reload(|r| r.kinematic_body_types = vec![BodyType::Dynamic; 2]).expect("saved motion types load");
        type Edit = (&'static str, fn(&mut Ragdoll));
        let edits: [Edit; 14] = [
            ("parents", |r| r.parents.clear()),
            ("joints", |r| r.joint_ids.clear()),
            ("depths", |r| r.joint_depths.clear()),
            ("priorities", |r| r.constraint_priorities.clear()),
            ("frame a", |r| r.local_frame_a.clear()),
            ("frame b", |r| r.local_frame_b.clear()),
            ("swing", |r| r.base_swing_motors.clear()),
            ("twist", |r| r.base_twist_motors.clear()),
            ("targets", |r| r.drive_targets.clear()),
            ("strengths", |r| r.strengths.clear()),
            ("motion types", |r| {
                r.kinematic_body_types = vec![BodyType::Dynamic]
            }),
            ("parent past the end", |r| r.parents[1] = 2),
            ("jointed part without a parent", |r| r.parents[1] = -1),
            ("negative parent", |r| r.parents[0] = -2),
        ];
        for (what, edit) in edits {
            assert!(reload(edit).is_err(), "{what}");
        }
    }
}
