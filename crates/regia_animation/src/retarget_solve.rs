// SPDX-License-Identifier: Apache-2.0
// Portions ported from SOMA Retargeter (https://github.com/NVIDIA/soma-retargeter, commit
// cbdb2b494a2af82137bf9b6f15122d60167281c4), Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES.
// All rights reserved. Licensed under the Apache License, Version 2.0 (the "License"); you may not
// use the ported portions except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0. Unless required by applicable law or
// agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.
// Modified: rewritten in Rust for ball joints on any humanoid skeleton.
//! The whole-body retargeting solver ([`crate::retarget::RetargetSolver::WholeBody`]).
//!
//! The pose transfer gives every bone the source's direction, so on a body of other proportions
//! the hands and feet land somewhere else. This solver starts from the transfer and moves the
//! hips and turns every mapped humanoid joint at once, so that:
//!
//! - the feet and hands reach the source's positions relative to the hips, scaled by the ratio of
//!   the hip heights ([`scaled_effector`]), and every other joint stays near its transferred place;
//! - every joint keeps the transfer's object-space rotation as far as the goals allow;
//! - no joint leaves its range, and the upper arms are pushed back before they reach the end of it
//!   ([`smooth_joint_filter`]).
//!
//! These are weighted least squares over three rotation axes per joint and the hips' position,
//! minimized by Levenberg-Marquardt from the previous frame's solution. Afterwards the body is
//! raised or lowered to the feet ([`root_height_correction`]), two-bone IK puts each foot on its
//! goal, and joints still past their range are clamped.
//!
//! Joints outside the 22 humanoid roles (fingers, twists, props) keep the transfer's local
//! rotation. A rig without mapped hips keeps the transfer unchanged.
//!
//! Provenance (`docs/provenance.md`): the effector table, the scaled effector goals, the smooth
//! joint filter, the root height correction and the order of the passes are ported (header above).
//! The ported project calls an external library for its least-squares core; the one here is written
//! from Levenberg, "A method for the solution of certain non-linear problems in least squares",
//! Quart. Appl. Math. 2, 1944, and Marquardt, "An algorithm for least-squares estimation of
//! nonlinear parameters", J. SIAM 11(2), 1963. The joint ranges are Regia's own.

use regia_core::math::{Mat4, Quat, Vec3, det};

use crate::chain_ik::{JointLimit, swing_twist};
use crate::ik::{IkChain, joint_descends_from};
use crate::pose::Pose;
use crate::retarget::{HumanoidBone, Retargeter, TranslationMode, hip_height, position_of, rotation_of};
use crate::retarget_goals::solve_keeping_end;
use crate::skeleton::Skeleton;

/// Most Levenberg-Marquardt steps of one solve.
const MAX_ITERATIONS: usize = 24;
/// Damping at the start of every solve.
const DAMPING_START: f64 = 0.1;
/// A step whose largest component (radians or meters) is under this ends the solve.
const STEP_EPSILON: f64 = 1e-5;
/// Steps rejected in a row that end the solve.
const MAX_REJECTED: usize = 4;
/// Weight of the joint-range rows.
const LIMIT_WEIGHT: f32 = 10.0;
/// Weight of the smooth joint filter.
const FILTER_WEIGHT: f32 = 5.5;
/// How far inside its range the smooth filter of a joint starts, radians.
const FILTER_OFFSET: f32 = 1.0;
/// Slope and exponent of the smooth filter.
const FILTER_SLOPE: f32 = 1.0;
const FILTER_POWER: f32 = 6.5;
/// Solves of the first frame before the smooth filter comes in, and over which it comes in.
const START_PASSES: usize = 10;
const START_RAMP: usize = 5;
/// How much of a new root height correction each frame takes.
const ROOT_SMOOTHING: f32 = 0.8;
/// A joint is clamped after the solve when it is past its range by more than this, radians.
const CLAMP_EPSILON: f32 = 1e-4;

/// Where an effector of the source belongs on the target: its offset from the root, scaled, from
/// the scaled root, plus `offset` in the effector's own frame.
///
/// ```
/// use regia_animation::retarget_solve::scaled_effector;
/// use regia_core::math::{Quat, Vec3};
///
/// let root = Vec3::new(0.0, 1.0, 0.0);
/// let hand = Vec3::new(0.5, 1.5, 0.0);
/// let goal = scaled_effector(root, hand, Quat::IDENTITY, Vec3::ZERO, 2.0);
/// assert_eq!(goal, Vec3::new(1.0, 3.0, 0.0));
/// ```
#[must_use]
pub fn scaled_effector(root: Vec3, position: Vec3, rotation: Quat, offset: Vec3, scale: f32) -> Vec3 {
    root * scale + (position - root) * scale + rotation * offset
}

/// The smooth joint filter: 0 while `value` is inside `[lower + offset_lower, upper -
/// offset_upper]`, and rising smoothly towards `±1` times the distance from the middle of the
/// range outside it.
///
/// ```
/// use regia_animation::retarget_solve::smooth_joint_filter;
///
/// assert_eq!(smooth_joint_filter(0.4, -2.5, 2.5, 1.0, 1.0), 0.0);
/// assert!(smooth_joint_filter(2.4, -2.5, 2.5, 1.0, 1.0) > 0.0);
/// assert!(smooth_joint_filter(-2.4, -2.5, 2.5, 1.0, 1.0) < 0.0);
/// ```
#[must_use]
pub fn smooth_joint_filter(value: f32, lower: f32, upper: f32, offset_lower: f32, offset_upper: f32) -> f32 {
    filter_with_slope(value, lower, upper, offset_lower, offset_upper).0
}

/// [`smooth_joint_filter`] and its derivative with respect to `value`.
fn filter_with_slope(value: f32, lower: f32, upper: f32, offset_lower: f32, offset_upper: f32) -> (f32, f32) {
    let middle = (lower + upper) * 0.5;
    let x = value - middle;
    let low = lower + (offset_lower - middle);
    let high = upper - (offset_upper + middle);
    let (past, direction) = if x > low && x <= high {
        return (0.0, 0.0);
    } else if x <= low {
        ((low - x) * FILTER_SLOPE, -FILTER_SLOPE)
    } else {
        ((x - high) * FILTER_SLOPE, FILTER_SLOPE)
    };
    // A NaN or zero distance has no push.
    if past.is_nan() || past <= 0.0 {
        return (0.0, 0.0);
    }
    let power = det::det_powf(past, FILTER_POWER);
    let fade = det::exp(-power);
    let strength = 1.0 - fade;
    let slope = fade * FILTER_POWER * (power / past) * direction;
    (x * strength, strength + x * slope)
}

/// How far to raise the body so the feet reach their goals: the mean height the feet are short by,
/// faded by how far the legs lean from the vertical. `feet` holds, per leg, the goal height and
/// the present height of the foot, and the vector from the hip to the foot. The result moves from
/// `previous` towards the new value by `smoothing`.
///
/// ```
/// use regia_animation::retarget_solve::root_height_correction;
/// use regia_core::math::Vec3;
///
/// let leg = (0.05, 0.0, Vec3::NEG_Y);
/// assert_eq!(root_height_correction(&[leg, leg], 0.0, 1.0), 0.05);
/// ```
#[must_use]
pub fn root_height_correction(feet: &[(f32, f32, Vec3)], previous: f32, smoothing: f32) -> f32 {
    if feet.is_empty() {
        return 0.0;
    }
    let count = feet.len() as f32;
    let (mut short, mut upright) = (0.0f32, 0.0f32);
    for &(goal, height, leg) in feet {
        short += goal - height;
        let vertical = leg.normalize_or_zero().y;
        upright += vertical * vertical;
    }
    let raw = (short / count) * (upright / count);
    let raw = if raw.is_finite() { raw } else { 0.0 };
    smoothing * raw + (1.0 - smoothing) * previous
}

/// Position and rotation weights of a role's effector.
fn effector_weights(role: HumanoidBone) -> (f32, f32) {
    use HumanoidBone as B;
    match role {
        B::Hips => (60.0, 10.0),
        B::Chest => (0.875, 0.592),
        B::Head => (0.581, 0.259),
        B::LeftUpperArm | B::RightUpperArm => (1.321, 0.199),
        B::LeftLowerArm | B::RightLowerArm => (0.667, 0.484),
        B::LeftHand | B::RightHand => (2.008, 1.088),
        B::LeftUpperLeg | B::RightUpperLeg => (1.584, 0.159),
        B::LeftLowerLeg | B::RightLowerLeg => (0.871, 1.047),
        B::LeftFoot | B::RightFoot => (33.985, 1.971),
        // Roles outside the ported table: rotation only, about as stiff as their neighbours.
        B::Spine | B::LeftShoulder | B::RightShoulder => (0.0, 0.3),
        B::UpperChest => (0.0, 0.592),
        B::Neck => (0.0, 0.259),
        B::LeftToes | B::RightToes => (0.0, 0.5),
    }
}

/// The range of a role's joint, relative to the target's bind pose: wide enough for a person's
/// full motion from either a T-pose or an A-pose.
pub(crate) fn role_limit(role: HumanoidBone) -> JointLimit {
    use HumanoidBone as B;
    let (swing, twist) = match role {
        B::Hips => return JointLimit::Free,
        B::Spine | B::Chest | B::UpperChest => (45f32, 45f32),
        B::Neck | B::Head => (60.0, 60.0),
        B::LeftShoulder | B::RightShoulder => (45.0, 45.0),
        B::LeftUpperArm | B::RightUpperArm => (150.0, 95.0),
        B::LeftLowerArm | B::RightLowerArm => (145.0, 95.0),
        B::LeftHand | B::RightHand => (80.0, 60.0),
        B::LeftUpperLeg | B::RightUpperLeg => (120.0, 60.0),
        B::LeftLowerLeg | B::RightLowerLeg => (145.0, 45.0),
        B::LeftFoot | B::RightFoot => (50.0, 35.0),
        B::LeftToes | B::RightToes => (70.0, 30.0),
    };
    JointLimit::Cone {
        max_swing: swing.to_radians(),
        min_twist: -twist.to_radians(),
        max_twist: twist.to_radians(),
    }
}

/// The joint of `role` on the target, when a source joint drives it.
pub(crate) fn target_joint(rt: &Retargeter, role: HumanoidBone) -> Option<usize> {
    (0..rt.target().len()).find(|&t| {
        rt.role_of(t as u32) == Some(role.name()) && rt.source_of.get(t).copied().flatten().is_some()
    })
}

/// The ratio that carries the source's limbs onto the target: the hip heights', else the
/// retarget's own scale.
pub(crate) fn limb_scale(rt: &Retargeter) -> f32 {
    target_joint(rt, HumanoidBone::Hips)
        .and_then(|t| {
            let s = rt.source_of.get(t).copied().flatten()? as usize;
            Some(hip_height(&rt.target_bind, t)? / hip_height(&rt.source_bind, s)?)
        })
        .filter(|k| k.is_finite() && *k > 0.0)
        .unwrap_or_else(|| rt.scale())
}

/// A joint with a range: the roles' joints of a target, in skeleton order.
#[derive(Clone, Debug)]
pub(crate) struct RangedJoint {
    pub(crate) joint: usize,
    pub(crate) role: HumanoidBone,
    limit: JointLimit,
    bind: Quat,
    /// Direction of the bone in the joint's own frame.
    bone_axis: Vec3,
}

impl RangedJoint {
    /// How far `local` is past the joint's range, as a rotation vector in the joint's frame.
    pub(crate) fn excess(&self, local: Quat) -> Vec3 {
        if matches!(self.limit, JointLimit::Free) {
            return Vec3::ZERO;
        }
        let inside = self.limit.constrain(local, self.bind, self.bone_axis);
        let v = rotation_vector(inside.inverse() * local);
        if v.is_finite() { v } else { Vec3::ZERO }
    }
}

/// The mapped humanoid joints of `rt`'s target with their ranges, in skeleton order.
pub(crate) fn ranged_joints(rt: &Retargeter) -> Vec<RangedJoint> {
    let skeleton = rt.target();
    let mut roles: Vec<(usize, HumanoidBone)> = HumanoidBone::ALL
        .iter()
        .filter_map(|&role| Some((target_joint(rt, role)?, role)))
        .filter(|&(t, _)| t < rt.target_bind.len() && t < skeleton.bind_pose.len())
        .collect();
    roles.sort_unstable_by_key(|&(t, _)| t);
    let at = |t: usize| position_of(rt.target_bind[t]);
    // The nearest mapped joint above `t`.
    let above = |t: usize| {
        roles
            .iter()
            .rev()
            .map(|&(p, _)| p)
            .find(|&p| p < t && joint_descends_from(skeleton, t as u32, p as u32))
    };
    roles
        .iter()
        .map(|&(t, role)| {
            let inverse = rotation_of(rt.target_bind[t]).inverse();
            let incoming = skeleton
                .parent_of(t)
                .and_then(|p| rt.target_bind.get(p))
                .map_or(Vec3::ZERO, |m| at(t) - position_of(*m))
                .normalize_or_zero();
            // The bone runs to the mapped child that best continues the parent's bone, so a
            // chest points at the neck and not along an arm.
            let mut best: Option<(f32, Vec3)> = None;
            for &(c, _) in &roles {
                if above(c) != Some(t) {
                    continue;
                }
                let direction = (at(c) - at(t)).normalize_or_zero();
                let along = direction.dot(incoming);
                if direction != Vec3::ZERO && best.is_none_or(|(b, _)| along > b) {
                    best = Some((along, direction));
                }
            }
            let direction = best.map_or(incoming, |(_, d)| d);
            RangedJoint {
                joint: t,
                role,
                limit: role_limit(role),
                bind: det::quat_normalize(skeleton.bind_pose[t].rotation),
                bone_axis: (inverse * direction).normalize_or(Vec3::Y),
            }
        })
        .collect()
}

/// What an effector's position follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Follow {
    /// The joint's place after the transfer.
    Transfer,
    /// The source joint's offset from the hips, scaled.
    Source(usize),
}

#[derive(Clone, Debug)]
struct Effector {
    joint: usize,
    follow: Follow,
    position_weight: f32,
    rotation_weight: f32,
    /// Added to the goal's height: a foot's bind height differs from the scaled source's.
    height_fix: f32,
    /// Indices into the solver's joints of the joint itself and those above it.
    chain: Vec<usize>,
}

#[derive(Clone, Debug)]
struct Leg {
    chain: IkChain,
    /// Index of the foot's effector.
    foot: usize,
}

/// The whole-body solver of one retarget. It carries the previous frame's solution, and allocates
/// only when it is built.
#[derive(Clone, Debug)]
pub(crate) struct BodySolver {
    joints: Vec<RangedJoint>,
    effectors: Vec<Effector>,
    legs: Vec<Leg>,
    hips: usize,
    source_hips: usize,
    /// Whether the hips' translation is part of the bake (else it stays at its bind value).
    move_hips: bool,
    scale: f32,
    facing: Quat,
    // State between frames.
    started: bool,
    root_offset: f32,
    previous_rotations: Vec<Quat>,
    /// The previous solution's hips, relative to the transferred hips (object space).
    previous_hips: Vec3,
    // Buffers.
    goals: Vec<(Vec3, Quat)>,
    globals: Vec<Mat4>,
    trial_rotations: Vec<Quat>,
    normal: Vec<f64>,
    factor: Vec<f64>,
    gradient: Vec<f64>,
    step: Vec<f64>,
    leg_heights: Vec<(f32, f32, Vec3)>,
}

impl BodySolver {
    /// The solver of `rt`, or `None` when the hips are not mapped.
    pub(crate) fn new(rt: &Retargeter) -> Option<Self> {
        let skeleton = rt.target();
        let hips = target_joint(rt, HumanoidBone::Hips)?;
        let source_hips = rt.source_of.get(hips).copied().flatten()? as usize;
        let mut joints = ranged_joints(rt);
        joints.retain(|j| j.joint == hips || joint_descends_from(skeleton, j.joint as u32, hips as u32));
        let scale = limb_scale(rt);
        let height = |binds: &[Mat4], j: usize| binds.get(j).map_or(0.0, |m| position_of(*m).y);
        let effectors: Vec<Effector> = joints
            .iter()
            .map(|j| {
                use HumanoidBone as B;
                let (position_weight, rotation_weight) = effector_weights(j.role);
                let source = rt.source_of.get(j.joint).copied().flatten().map(|s| s as usize);
                let foot = matches!(j.role, B::LeftFoot | B::RightFoot);
                let follow = match source {
                    Some(s) if foot || matches!(j.role, B::LeftHand | B::RightHand) => Follow::Source(s),
                    _ => Follow::Transfer,
                };
                let height_fix = match follow {
                    Follow::Source(s) if foot => {
                        (height(&rt.target_bind, j.joint) - height(&rt.target_bind, hips))
                            - scale * (height(&rt.source_bind, s) - height(&rt.source_bind, source_hips))
                    }
                    _ => 0.0,
                };
                Effector {
                    joint: j.joint,
                    follow,
                    position_weight,
                    rotation_weight,
                    height_fix: crate::num::finite_or(height_fix, 0.0),
                    chain: joints
                        .iter()
                        .enumerate()
                        .filter(|(_, a)| {
                            a.joint == j.joint
                                || joint_descends_from(skeleton, j.joint as u32, a.joint as u32)
                        })
                        .map(|(k, _)| k)
                        .collect(),
                }
            })
            .collect();
        let legs = LEG_ROLES
            .iter()
            .filter_map(|&roles| {
                let chain = role_chain(rt, roles)?;
                let foot = effectors.iter().position(|e| e.joint == chain.tip as usize)?;
                Some(Leg { chain, foot })
            })
            .collect::<Vec<_>>();
        let n = joints.len() * 3 + 3;
        Some(BodySolver {
            hips,
            source_hips,
            move_hips: rt
                .translation
                .get(hips)
                .is_some_and(|m| *m != TranslationMode::Bind),
            scale,
            facing: rt.facing,
            started: false,
            root_offset: 0.0,
            previous_rotations: vec![Quat::IDENTITY; joints.len()],
            previous_hips: Vec3::ZERO,
            goals: Vec::with_capacity(effectors.len()),
            globals: Vec::with_capacity(skeleton.len()),
            trial_rotations: vec![Quat::IDENTITY; joints.len()],
            normal: vec![0.0; n * n],
            factor: vec![0.0; n * n],
            gradient: vec![0.0; n],
            step: vec![0.0; n],
            leg_heights: Vec::with_capacity(legs.len()),
            joints,
            effectors,
            legs,
        })
    }

    /// Forget the previous frames.
    pub(crate) fn reset(&mut self) {
        self.started = false;
        self.root_offset = 0.0;
        self.previous_hips = Vec3::ZERO;
    }

    /// Solve one frame: `pose` holds the transferred pose and becomes the solution.
    pub(crate) fn solve(&mut self, skeleton: &Skeleton, source_globals: &[Mat4], pose: &mut Pose) {
        let _span = tracing::trace_span!("retarget_whole_body").entered();
        // A hand-built skeleton may have fewer transforms than names.
        if self.joints.iter().any(|j| j.joint >= pose.len()) || self.hips >= skeleton.len() {
            return;
        }
        skeleton.globals_into(pose, None, &mut self.globals);
        let hips_place = position_of(self.globals[self.hips]);
        self.set_goals(source_globals, hips_place);
        if !self.goals.iter().all(|(p, q)| p.is_finite() && q.is_finite()) {
            return;
        }

        if self.started {
            // Continue from the last solution, unless the transfer itself is now closer (a cut in
            // the motion).
            let hips_local = pose.translations[self.hips];
            let transferred = self.assemble(skeleton, pose, FILTER_WEIGHT, false);
            for (j, previous) in self.joints.iter().zip(&mut self.previous_rotations) {
                std::mem::swap(&mut pose.rotations[j.joint], previous);
            }
            self.move_hips_by(skeleton, pose, self.previous_hips);
            let continued = self.assemble(skeleton, pose, FILTER_WEIGHT, false);
            if transferred < continued {
                for (j, previous) in self.joints.iter().zip(&self.previous_rotations) {
                    pose.rotations[j.joint] = *previous;
                }
                pose.translations[self.hips] = hips_local;
            }
            self.minimize(skeleton, pose, FILTER_WEIGHT);
        } else {
            for _ in 0..START_PASSES {
                self.minimize(skeleton, pose, 0.0);
            }
            for k in 1..=START_RAMP {
                self.minimize(skeleton, pose, FILTER_WEIGHT * k as f32 / START_RAMP as f32);
            }
            self.started = true;
        }
        for (j, previous) in self.joints.iter().zip(&mut self.previous_rotations) {
            *previous = pose.rotations[j.joint];
        }
        skeleton.globals_into(pose, None, &mut self.globals);
        self.previous_hips = position_of(self.globals[self.hips]) - hips_place;

        self.stand_on_feet(skeleton, pose);
        for j in &self.joints {
            let local = pose.rotations[j.joint];
            if j.excess(local).length() > CLAMP_EPSILON {
                pose.rotations[j.joint] = j.limit.constrain(local, j.bind, j.bone_axis);
            }
        }
    }

    /// The effectors' goals from the transferred pose (in `self.globals`) and the source pose.
    fn set_goals(&mut self, source_globals: &[Mat4], hips_place: Vec3) {
        self.goals.clear();
        let source_hips = source_globals
            .get(self.source_hips)
            .map_or(Vec3::ZERO, |m| position_of(*m));
        for e in &self.effectors {
            let global = self.globals[e.joint];
            let place = match e.follow {
                Follow::Transfer => position_of(global),
                Follow::Source(s) => {
                    let position = source_globals.get(s).map_or(source_hips, |m| position_of(*m));
                    let offset = scaled_effector(
                        Vec3::ZERO,
                        position - source_hips,
                        Quat::IDENTITY,
                        Vec3::ZERO,
                        self.scale,
                    );
                    hips_place + self.facing * offset + Vec3::Y * e.height_fix
                }
            };
            self.goals.push((place, rotation_of(global)));
        }
    }

    /// Move the hips by `delta` in object space.
    fn move_hips_by(&self, skeleton: &Skeleton, pose: &mut Pose, delta: Vec3) {
        if !self.move_hips {
            return;
        }
        // The joints above the hips are not solved, so their transforms hold for the whole frame.
        let parent = skeleton
            .parent_of(self.hips)
            .and_then(|p| self.globals.get(p).copied())
            .unwrap_or(Mat4::IDENTITY);
        let local = parent.inverse().transform_vector3(delta);
        if local.is_finite() {
            pose.translations[self.hips] += local;
        }
    }

    /// Levenberg-Marquardt from `pose`.
    fn minimize(&mut self, skeleton: &Skeleton, pose: &mut Pose, filter_weight: f32) {
        self.minimize_observed(skeleton, pose, filter_weight, |_| {});
    }

    /// Levenberg-Marquardt from `pose`, reporting the objective cost before the first step and
    /// after every iteration (accepted or rejected).
    fn minimize_observed(
        &mut self,
        skeleton: &Skeleton,
        pose: &mut Pose,
        filter_weight: f32,
        mut observe: impl FnMut(f64),
    ) {
        let n = self.gradient.len();
        let mut damping = DAMPING_START;
        let mut cost = self.assemble(skeleton, pose, filter_weight, true);
        observe(cost);
        let mut rejected = 0;
        for _ in 0..MAX_ITERATIONS {
            if !self.damped_step(damping) {
                damping *= 10.0;
                rejected += 1;
                observe(cost);
                if rejected >= MAX_REJECTED {
                    break;
                }
                continue;
            }
            let hips_local = pose.translations[self.hips];
            for (k, j) in self.joints.iter().enumerate() {
                let local = pose.rotations[j.joint];
                self.trial_rotations[k] = local;
                let w = Vec3::new(
                    self.step[3 * k] as f32,
                    self.step[3 * k + 1] as f32,
                    self.step[3 * k + 2] as f32,
                );
                pose.rotations[j.joint] = (local * rotation_from_vector(w)).normalize();
            }
            let base = n - 3;
            let hips = Vec3::new(
                self.step[base] as f32,
                self.step[base + 1] as f32,
                self.step[base + 2] as f32,
            );
            self.move_hips_by(skeleton, pose, hips);
            let largest = self.step.iter().fold(0.0f64, |m, s| m.max(s.abs()));
            let trial = self.assemble(skeleton, pose, filter_weight, false);
            if trial < cost {
                damping = (damping * 0.1).max(1e-9);
                rejected = 0;
                observe(trial);
                if largest < STEP_EPSILON {
                    break;
                }
                cost = self.assemble(skeleton, pose, filter_weight, true);
            } else {
                for (j, saved) in self.joints.iter().zip(&self.trial_rotations) {
                    pose.rotations[j.joint] = *saved;
                }
                pose.translations[self.hips] = hips_local;
                damping *= 10.0;
                rejected += 1;
                observe(cost);
                if rejected >= MAX_REJECTED || largest < STEP_EPSILON {
                    break;
                }
            }
        }
    }

    /// The cost of `pose` (half the weighted sum of squares), and with `derivatives` the normal
    /// matrix (lower triangle) and the gradient.
    fn assemble(&mut self, skeleton: &Skeleton, pose: &Pose, filter_weight: f32, derivatives: bool) -> f64 {
        skeleton.globals_into(pose, None, &mut self.globals);
        let n = self.gradient.len();
        if derivatives {
            self.normal.fill(0.0);
            self.gradient.fill(0.0);
        }
        let mut cost = 0.0f64;
        let square = |v: Vec3| f64::from(v.x).powi(2) + f64::from(v.y).powi(2) + f64::from(v.z).powi(2);
        let base = n - 3;
        for (e, &(goal, goal_rotation)) in self.effectors.iter().zip(&self.goals) {
            let global = self.globals[e.joint];
            let position = position_of(global);
            let off = (position - goal) * e.position_weight;
            let turned = rotation_vector(rotation_of(global) * goal_rotation.inverse()) * e.rotation_weight;
            cost += 0.5 * (square(off) + square(turned));
            if !derivatives {
                continue;
            }
            // Columns of one chain joint: turning about its axis `a` moves the effector by
            // `a × arm` and turns it by `a`.
            let columns = |k: usize| {
                let m = self.globals[self.joints[k].joint];
                let (rotation, arm) = (rotation_of(m), position - position_of(m));
                [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| {
                    let a = rotation * axis;
                    (a.cross(arm) * e.position_weight, a * e.rotation_weight)
                })
            };
            for (i, &ki) in e.chain.iter().enumerate() {
                let ci = columns(ki);
                for (a, (move_a, turn_a)) in ci.iter().enumerate() {
                    let row = 3 * ki + a;
                    self.gradient[row] += f64::from(move_a.dot(off) + turn_a.dot(turned));
                    if self.move_hips {
                        for (b, moved) in move_a.to_array().into_iter().enumerate() {
                            self.normal[(base + b) * n + row] += f64::from(moved * e.position_weight);
                        }
                    }
                }
                for &kj in &e.chain[..=i] {
                    let cj = columns(kj);
                    for (a, (move_a, turn_a)) in ci.iter().enumerate() {
                        for (b, (move_b, turn_b)) in cj.iter().enumerate() {
                            self.normal[(3 * ki + a) * n + 3 * kj + b] +=
                                f64::from(move_a.dot(*move_b) + turn_a.dot(*turn_b));
                        }
                    }
                }
            }
            if self.move_hips {
                for (b, o) in off.to_array().into_iter().enumerate() {
                    self.gradient[base + b] += f64::from(o * e.position_weight);
                    self.normal[(base + b) * n + base + b] += f64::from(e.position_weight).powi(2);
                }
            }
        }
        for (k, j) in self.joints.iter().enumerate() {
            let local = pose.rotations[j.joint];
            let excess = j.excess(local);
            let angle = excess.length();
            if angle > 1e-6 {
                cost += joint_row(
                    LIMIT_WEIGHT * angle,
                    excess * (LIMIT_WEIGHT / angle),
                    k,
                    derivatives.then_some((&mut self.normal, &mut self.gradient)),
                );
            }
            if filter_weight > 0.0
                && matches!(j.role, HumanoidBone::LeftUpperArm | HumanoidBone::RightUpperArm)
            {
                for (value, gradient) in filter_rows(j, local) {
                    if value != 0.0 {
                        cost += joint_row(
                            value * filter_weight,
                            gradient * filter_weight,
                            k,
                            derivatives.then_some((&mut self.normal, &mut self.gradient)),
                        );
                    }
                }
            }
        }
        if cost.is_finite() { cost } else { f64::INFINITY }
    }

    /// Solve `(normal + damping) step = -gradient` by Cholesky factorization. `false` when the
    /// matrix is not positive definite.
    fn damped_step(&mut self, damping: f64) -> bool {
        let n = self.gradient.len();
        self.factor.copy_from_slice(&self.normal);
        for i in 0..n {
            self.factor[i * n + i] += damping;
        }
        for i in 0..n {
            let (done, rest) = self.factor.split_at_mut(i * n);
            let row_i = &mut rest[..n];
            for j in 0..i {
                let row_j = &done[j * n..j * n + n];
                let dot: f64 = row_i[..j].iter().zip(&row_j[..j]).map(|(a, b)| a * b).sum();
                row_i[j] = (row_i[j] - dot) / row_j[j];
            }
            let pivot = row_i[i] - row_i[..i].iter().map(|a| a * a).sum::<f64>();
            if !(pivot.is_finite() && pivot > 0.0) {
                return false;
            }
            row_i[i] = pivot.sqrt();
        }
        for i in 0..n {
            let row = &self.factor[i * n..i * n + n];
            let dot: f64 = row[..i].iter().zip(&self.step[..i]).map(|(a, b)| a * b).sum();
            self.step[i] = (-self.gradient[i] - dot) / row[i];
        }
        for i in (0..n).rev() {
            let dot: f64 = (i + 1..n).map(|k| self.factor[k * n + i] * self.step[k]).sum();
            self.step[i] = (self.step[i] - dot) / self.factor[i * n + i];
        }
        self.step.iter().all(|s| s.is_finite())
    }

    /// Raise or lower the body to the feet's goals, then put each foot on its goal.
    fn stand_on_feet(&mut self, skeleton: &Skeleton, pose: &mut Pose) {
        self.leg_heights.clear();
        for leg in &self.legs {
            let foot = position_of(self.globals[leg.chain.tip as usize]);
            let hip = position_of(self.globals[leg.chain.root as usize]);
            self.leg_heights
                .push((self.goals[leg.foot].0.y, foot.y, foot - hip));
        }
        self.root_offset = root_height_correction(&self.leg_heights, self.root_offset, ROOT_SMOOTHING);
        self.move_hips_by(skeleton, pose, Vec3::Y * self.root_offset);
        for leg in &self.legs {
            let goal = self.goals[leg.foot].0;
            solve_keeping_end(skeleton, pose, &leg.chain, goal, 1.0, &mut self.globals);
        }
    }
}

/// The humanoid legs, left then right.
pub(crate) const LEG_ROLES: [[HumanoidBone; 3]; 2] = [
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

/// The target chain of three mapped roles, when each descends from the one before.
pub(crate) fn role_chain(rt: &Retargeter, roles: [HumanoidBone; 3]) -> Option<IkChain> {
    let [root, mid, tip] = roles.map(|role| target_joint(rt, role).map(|t| t as u32));
    let (root, mid, tip) = (root?, mid?, tip?);
    (joint_descends_from(rt.target(), mid, root) && joint_descends_from(rt.target(), tip, mid))
        .then_some(IkChain { root, mid, tip })
}

/// Add one scalar residual that depends on joint `k` alone; returns its share of the cost.
fn joint_row(
    residual: f32,
    gradient: Vec3,
    k: usize,
    derivatives: Option<(&mut Vec<f64>, &mut Vec<f64>)>,
) -> f64 {
    if let Some((normal, total)) = derivatives {
        let n = total.len();
        let g = gradient.to_array();
        for a in 0..3 {
            total[3 * k + a] += f64::from(g[a] * residual);
            for b in 0..=a {
                normal[(3 * k + a) * n + 3 * k + b] += f64::from(g[a] * g[b]);
            }
        }
    }
    0.5 * f64::from(residual).powi(2)
}

/// The smooth filter's two residuals of a ball joint, its swing and its twist about the bone, each
/// with its derivative over the joint's own axes.
fn filter_rows(joint: &RangedJoint, local: Quat) -> [(f32, Vec3); 2] {
    let JointLimit::Cone {
        max_swing,
        min_twist,
        max_twist,
    } = joint.limit
    else {
        return [(0.0, Vec3::ZERO); 2];
    };
    let bone = joint.bone_axis;
    let offset = det::quat_normalize(joint.bind.inverse() * local);
    let turned = offset * bone;
    let cos = bone.dot(turned).clamp(-1.0, 1.0);
    let sin = bone.cross(turned).length();
    let (swing, swing_slope) = filter_with_slope(
        det::atan2(sin, cos),
        -max_swing,
        max_swing,
        FILTER_OFFSET,
        FILTER_OFFSET,
    );
    let swing_gradient = if swing != 0.0 && sin > 1e-3 {
        bone.cross(offset.inverse() * bone) * (-swing_slope / sin)
    } else {
        Vec3::ZERO
    };
    let (_, twist) = swing_twist(offset, bone);
    let v = Vec3::new(offset.x, offset.y, offset.z);
    let (along, w) = (v.dot(bone), offset.w);
    let mut angle = 2.0 * det::atan2(Vec3::new(twist.x, twist.y, twist.z).dot(bone), twist.w);
    if angle > std::f32::consts::PI {
        angle -= std::f32::consts::TAU;
    } else if angle < -std::f32::consts::PI {
        angle += std::f32::consts::TAU;
    }
    let (twisted, twist_slope) = filter_with_slope(angle, min_twist, max_twist, FILTER_OFFSET, FILTER_OFFSET);
    let size = along * along + w * w;
    let twist_gradient = if twisted != 0.0 && size > 1e-6 {
        (bone * (w * w) + bone.cross(v) * w + v * along) * (twist_slope / size)
    } else {
        Vec3::ZERO
    };
    [(swing, swing_gradient), (twisted, twist_gradient)]
}

/// The rotation vector of `q`, the short way round.
fn rotation_vector(q: Quat) -> Vec3 {
    let q = if q.w < 0.0 { -q } else { q };
    let v = Vec3::new(q.x, q.y, q.z);
    let sin = v.length();
    if sin < 1e-6 {
        return v * 2.0;
    }
    v * (2.0 * det::atan2(sin, q.w) / sin)
}

/// The rotation of a rotation vector.
fn rotation_from_vector(v: Vec3) -> Quat {
    let angle = v.length();
    if angle < 1e-6 {
        return Quat::from_xyzw(v.x * 0.5, v.y * 0.5, v.z * 0.5, 1.0).normalize();
    }
    det::quat_from_axis_angle(v / angle, angle)
}

#[cfg(test)]
#[path = "retarget_solve_tests.rs"]
mod tests;
