// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Constraints/SixDOFConstraint.h and SixDOFConstraint.cpp, MIT licence.
//! The D6 (six degree-of-freedom) joint: independent free, limited, or locked control over all
//! three translation axes and all three rotation axes, soft translation limits, per-axis friction,
//! and per-axis velocity, position, and position-and-velocity drives.

use super::part::{
    AnglePart, AxisGeom, AxisPart, MotorRow, PointPart, RotationEulerPart, SwingTwistPart, SwingType,
    euler_xyz_to_quat, quat_from_basis, relative_rotation_error, substep_prep,
};
use super::{
    Field, JointContext, JointDef, JointError, MotorSettings, MotorState, Prep, SpringSettings,
    valid_unit_quaternion,
};
use crate::constants::PI;
use crate::float::{det_clamp, det_max};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, TINY_SQ, Transform, Vec3, mul_add};
use crate::solver::BodyState;
use crate::state::{DetReader, DetStateError, DetWriter};

/// One of the six degrees of freedom of a D6 joint (Jolt's `SixDOFConstraintSettings::EAxis`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum SixDofAxis {
    /// Translation along local frame A's X axis.
    TranslationX = 0,
    /// Translation along local frame A's Y axis.
    TranslationY = 1,
    /// Translation along local frame A's Z axis.
    TranslationZ = 2,
    /// Rotation (twist) about local X.
    RotationX = 3,
    /// Rotation (swing Y) about local Y.
    RotationY = 4,
    /// Rotation (swing Z) about local Z.
    RotationZ = 5,
}

impl SixDofAxis {
    /// Total number of degrees of freedom (`6`).
    pub const COUNT: usize = 6;
    /// Number of translation axes (`3`).
    pub const NUM_TRANSLATION: usize = 3;
    /// All six axes in index order.
    pub const ALL: [Self; 6] = [
        Self::TranslationX,
        Self::TranslationY,
        Self::TranslationZ,
        Self::RotationX,
        Self::RotationY,
        Self::RotationZ,
    ];

    /// Array index (`0..6`).
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Whether this axis is translational (`0..3`).
    #[must_use]
    pub const fn is_translation(self) -> bool {
        (self as usize) < Self::NUM_TRANSLATION
    }

    /// Whether this axis is rotational (`3..6`).
    #[must_use]
    pub const fn is_rotation(self) -> bool {
        (self as usize) >= Self::NUM_TRANSLATION
    }
}

/// D6 (six degree-of-freedom) joint definition (Jolt's `SixDOFConstraintSettings`).
///
/// Each axis is configured via its `[limit_min, limit_max]` range:
/// - **Free**: `limit_min <= -limit` and `limit_max >= limit` (`f32::MAX` for translation, `pi`
///   for rotation). Use [`Self::make_free_axis`].
/// - **Fixed (locked)**: `limit_min >= limit_max`. Use [`Self::make_fixed_axis`] to lock at `0`,
///   or [`Self::set_limited_axis`]`(axis, v, v)` to lock at `v`.
/// - **Limited**: `limit_min < limit_max`. Use [`Self::set_limited_axis`].
///
/// Nonzero Y/Z rotation locks require [`SwingType::Pyramid`]. In [`SwingType::Cone`],
/// Y/Z bounds are sanitized to `[-max(0, upper), max(0, upper)]`: equal positive bounds
/// become a symmetric range and equal negative bounds lock at zero.
///
/// Translation limits, linear drives, and linear targets are expressed in **frame A**'s constraint
/// space; angular drives and target angular velocity are expressed in **frame B**'s constraint
/// space; `target_orientation` is frame B's target rotation in frame A's constraint space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SixDofJointDef {
    /// Shared joint settings.
    pub base: JointDef,
    /// Swing limit geometry when rotation is partially constrained (`Cone` or `Pyramid`).
    pub swing_type: SwingType,
    /// Lower limit per axis (meters for translation, radians for rotation). Defaults to all free.
    pub limit_min: [f32; 6],
    /// Upper limit per axis (meters for translation, radians for rotation). Defaults to all free.
    pub limit_max: [f32; 6],
    /// Optional spring settings for soft translation limits (X, Y, Z). Zero stiffness = hard limit.
    pub limits_spring_settings: [SpringSettings; 3],
    /// Passive friction cap per axis (`N` for translation, `N*m` for rotation; `0` = none).
    pub max_friction: [f32; 6],
    /// Motor spring and force/torque limits per axis.
    pub motor_settings: [MotorSettings; 6],
    /// Motor operating mode per axis (default [`MotorState::Off`]).
    pub motor_state: [MotorState; 6],
    /// Target linear velocity in frame A constraint space (`m/s`).
    pub target_velocity: Vec3,
    /// Target angular velocity in frame B constraint space (`rad/s`).
    pub target_angular_velocity: Vec3,
    /// Target translation position in frame A constraint space (`m`).
    pub target_position: Vec3,
    /// Target relative orientation in constraint space (clamped to rotation limits).
    pub target_orientation: Quaternion,
}

impl Default for SixDofJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            swing_type: SwingType::Cone,
            limit_min: [-f32::MAX; 6],
            limit_max: [f32::MAX; 6],
            limits_spring_settings: [SpringSettings::default(); 3],
            max_friction: [0.0; 6],
            motor_settings: [MotorSettings::default(); 6],
            motor_state: [MotorState::Off; 6],
            target_velocity: Vec3::ZERO,
            target_angular_velocity: Vec3::ZERO,
            target_position: Vec3::ZERO,
            target_orientation: Quaternion::IDENTITY,
        }
    }
}

impl SixDofJointDef {
    /// Make `axis` unconstrained (free).
    pub fn make_free_axis(&mut self, axis: SixDofAxis) {
        let i = axis.index();
        self.limit_min[i] = -f32::MAX;
        self.limit_max[i] = f32::MAX;
    }

    /// Lock `axis` at zero (`limit_min = f32::MAX`, `limit_max = -f32::MAX`).
    pub fn make_fixed_axis(&mut self, axis: SixDofAxis) {
        let i = axis.index();
        self.limit_min[i] = f32::MAX;
        self.limit_max[i] = -f32::MAX;
    }

    /// Constrain `axis` to `[min, max]` (locking at `0` if `min > max`, or locking at `min` if `min == max`).
    ///
    /// For rotation Y/Z, nonzero locks and asymmetric limits require [`SwingType::Pyramid`].
    /// Cone mode replaces those bounds with `[-max(0, max), max(0, max)]` during creation.
    pub fn set_limited_axis(&mut self, axis: SixDofAxis, min: f32, max: f32) {
        let i = axis.index();
        self.limit_min[i] = min;
        self.limit_max[i] = max;
    }

    /// Whether `axis` is currently configured as free.
    #[must_use]
    pub fn is_free_axis(&self, axis: SixDofAxis) -> bool {
        let i = axis.index();
        let bound = if axis.is_rotation() { PI } else { f32::MAX };
        self.limit_min[i] <= -bound && self.limit_max[i] >= bound
    }

    /// Whether `axis` is currently configured as fixed (locked).
    #[must_use]
    pub fn is_fixed_axis(&self, axis: SixDofAxis) -> bool {
        let i = axis.index();
        self.limit_min[i] >= self.limit_max[i]
    }

    /// Build a local frame [`Transform`] from a point and orthogonal X and Y axes (Z = X x Y).
    ///
    /// Returns `None` if either axis is degenerate or the two axes are parallel.
    #[must_use]
    pub fn frame_from_axes(position: Vec3, axis_x: Vec3, axis_y: Vec3) -> Option<Transform> {
        let x = axis_x.normalize();
        let z = x.cross(axis_y).normalize();
        if x.length_squared() <= TINY_SQ || z.length_squared() <= TINY_SQ {
            return None;
        }
        let y = z.cross(x).normalize();
        Some(Transform::new(position, quat_from_basis(x, y, z)))
    }
}

/// D6 joint runtime state: configuration, warm-start impulses, and cached masks.
#[derive(Clone, Debug, Default)]
pub(crate) struct SixDofJoint {
    pub limit_min: [f32; 6],
    pub limit_max: [f32; 6],
    pub limits_spring_settings: [SpringSettings; 3],
    pub max_friction: [f32; 6],
    pub motor_settings: [MotorSettings; 6],
    pub motor_state: [MotorState; 6],
    pub target_velocity: Vec3,
    pub target_angular_velocity: Vec3,
    pub target_position: Vec3,
    pub target_orientation: Quaternion,

    pub point: PointPart,
    pub trans_lower: [AxisPart; 3],
    pub trans_upper: [AxisPart; 3],
    pub rotation_euler: RotationEulerPart,
    pub swing_twist: SwingTwistPart,
    pub motor_trans: [AxisPart; 3],
    pub motor_rot: [AnglePart; 3],

    // Cached masks rebuilt in `prepare` (not saved).
    free_axis: u8,
    fixed_axis: u8,
    has_spring_limits: bool,
    translation_motor_active: bool,
    rotation_motor_active: bool,
    rotation_pos_motor_mask: u8,
    fixed_rot_target: Quaternion,
    // Position motor errors captured in the biased pass and reused in the relax pass so
    // coupled joints converge without double-stepping the spring across position integration.
    motor_trans_error: [f32; 3],
    motor_rot_error: Vec3,
}

impl SixDofJoint {
    /// Validate and construct from [`SixDofJointDef`].
    pub(crate) fn from_def(def: &SixDofJointDef) -> Result<Self, JointError> {
        let limits_finite =
            def.limit_min.iter().all(|x| x.is_finite()) && def.limit_max.iter().all(|x| x.is_finite());
        let friction_ok = def.max_friction.iter().all(|x| x.is_finite() && *x >= 0.0);
        let springs_ok = def.limits_spring_settings.iter().all(SpringSettings::is_valid);
        let motors_ok = def.motor_settings.iter().all(MotorSettings::is_valid);
        if !limits_finite
            || !friction_ok
            || !springs_ok
            || !motors_ok
            || !def.target_velocity.is_finite()
            || !def.target_angular_velocity.is_finite()
            || !def.target_position.is_finite()
            || !valid_unit_quaternion(def.target_orientation)
        {
            return Err(JointError::InvalidDef);
        }

        let mut swing_twist = SwingTwistPart::default();
        swing_twist.swing_type = def.swing_type;

        let mut joint = Self {
            limit_min: def.limit_min,
            limit_max: def.limit_max,
            limits_spring_settings: def.limits_spring_settings,
            max_friction: def.max_friction,
            motor_settings: def.motor_settings,
            motor_state: def.motor_state,
            target_velocity: def.target_velocity,
            target_angular_velocity: def.target_angular_velocity,
            target_position: def.target_position,
            target_orientation: def.target_orientation,
            swing_twist,
            ..Self::default()
        };
        joint.sanitize_limits();
        Ok(joint)
    }

    fn sanitize_limits(&mut self) {
        // Translation limits: inverted means fixed at 0.
        for i in 0..3 {
            if self.limit_min[i] > self.limit_max[i] {
                self.limit_min[i] = 0.0;
                self.limit_max[i] = 0.0;
            }
        }
        // Rotation limits: cone swing limits are symmetric around 0 with non-negative upper bound.
        if self.swing_twist.swing_type == SwingType::Cone {
            self.limit_max[4] = det_max(0.0, self.limit_max[4]);
            self.limit_max[5] = det_max(0.0, self.limit_max[5]);
            self.limit_min[4] = -self.limit_max[4];
            self.limit_min[5] = -self.limit_max[5];
        }
        for i in 3..6 {
            self.limit_min[i] = det_clamp(self.limit_min[i], -PI, PI);
            self.limit_max[i] = det_clamp(self.limit_max[i], -PI, PI);
            if self.limit_min[i] > self.limit_max[i] {
                self.limit_min[i] = 0.0;
                self.limit_max[i] = 0.0;
            }
        }
    }

    fn rebuild_masks(&mut self) {
        let mut free = 0u8;
        let mut fixed = 0u8;
        for a in 0..6 {
            let bound = if a >= 3 { PI } else { f32::MAX };
            if self.limit_min[a] >= self.limit_max[a] {
                fixed |= 1 << a;
            } else if self.limit_min[a] <= -bound && self.limit_max[a] >= bound {
                free |= 1 << a;
            }
        }
        self.free_axis = free;
        self.fixed_axis = fixed;
        self.has_spring_limits = self
            .limits_spring_settings
            .iter()
            .any(SpringSettings::has_stiffness);

        self.translation_motor_active = (0..3).any(|i| {
            self.motor_state[i] != MotorState::Off
                || ((self.fixed_axis & (1 << i)) == 0 && self.max_friction[i] > 0.0)
        });
        self.rotation_motor_active = (3..6).any(|i| {
            self.motor_state[i] != MotorState::Off
                || ((self.fixed_axis & (1 << i)) == 0 && self.max_friction[i] > 0.0)
        });
        let mut mask = 0u8;
        for i in 0..3 {
            if self.motor_state[3 + i].is_position() {
                mask |= 1 << i;
            }
        }
        self.rotation_pos_motor_mask = mask;
    }

    #[inline]
    fn is_fixed(&self, axis: usize) -> bool {
        (self.fixed_axis & (1 << axis)) != 0
    }

    #[inline]
    fn is_free(&self, axis: usize) -> bool {
        (self.free_axis & (1 << axis)) != 0
    }

    #[inline]
    fn is_translation_constrained(&self) -> bool {
        (self.free_axis & 0b111) != 0b111
    }

    #[inline]
    fn is_translation_fully_constrained(&self) -> bool {
        (self.fixed_axis & 0b111) == 0b111 && !self.has_spring_limits
    }

    #[inline]
    fn is_rotation_constrained(&self) -> bool {
        (self.free_axis & 0b111_000) != 0b111_000
    }

    #[inline]
    fn is_rotation_fully_constrained(&self) -> bool {
        (self.fixed_axis & 0b111_000) == 0b111_000
    }

    /// Whether every translation axis is locked and none of those limits is a soft spring.
    ///
    /// Reads the limit numbers directly, so it is valid before `prepare`.
    pub(crate) fn locks_all_translation(&self) -> bool {
        (0..3).all(|i| self.limit_min[i] >= self.limit_max[i])
            && !self
                .limits_spring_settings
                .iter()
                .any(SpringSettings::has_stiffness)
    }

    /// Replace motor settings, state and targets. An axis whose [`MotorState`] does not change
    /// keeps its warm-start impulse.
    pub(crate) fn update_motors(
        &mut self,
        settings: &[MotorSettings; 6],
        state: &[MotorState; 6],
        target_position: Vec3,
        target_velocity: Vec3,
        target_angular_velocity: Vec3,
        target_orientation: Quaternion,
    ) -> Result<(), JointError> {
        let motors_ok = settings.iter().all(MotorSettings::is_valid);
        if !motors_ok
            || !target_velocity.is_finite()
            || !target_angular_velocity.is_finite()
            || !target_position.is_finite()
            || !valid_unit_quaternion(target_orientation)
        {
            return Err(JointError::InvalidDef);
        }
        self.motor_settings = *settings;
        self.target_velocity = target_velocity;
        self.target_angular_velocity = target_angular_velocity;
        self.target_position = target_position;
        self.target_orientation = target_orientation;
        for (i, axis) in SixDofAxis::ALL.into_iter().enumerate() {
            self.set_motor_state(axis, state[i]);
        }
        Ok(())
    }

    /// Update one axis's motor state, clearing its repurposed motor warm-start impulse.
    pub(crate) fn set_motor_state(&mut self, axis: SixDofAxis, state: MotorState) {
        let i = axis.index();
        if self.motor_state[i] != state {
            self.motor_state[i] = state;
            if i < 3 {
                self.motor_trans[i].reset();
            } else {
                self.motor_rot[i - 3].reset();
            }
        }
    }

    /// Anchor A in world space shifted by any fixed translation offset (used when all 3 translation
    /// axes are fixed).
    #[inline]
    fn shifted_r_a(&self, p: &Prep, a: &BodyState) -> Vec3 {
        let offset = Vec3::new(self.limit_min[0], self.limit_min[1], self.limit_min[2]);
        let local_shifted = p.frame_a.p + p.frame_a.q.rotate(offset);
        a.dq.rotate(local_shifted)
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        self.sanitize_limits();
        self.rebuild_masks();
        self.swing_twist.set_limits(
            (self.limit_min[3], self.limit_max[3]),
            (self.limit_min[4], self.limit_max[4]),
            (self.limit_min[5], self.limit_max[5]),
            ctx.math,
        );
        self.target_orientation = self
            .swing_twist
            .clamp_target_orientation(self.target_orientation, ctx.math);
        self.fixed_rot_target = if self.is_rotation_fully_constrained() {
            let fixed_angles = Vec3::new(self.limit_min[3], self.limit_min[4], self.limit_min[5]);
            if fixed_angles == Vec3::ZERO {
                Quaternion::IDENTITY
            } else {
                euler_xyz_to_quat(fixed_angles, ctx.math)
            }
        } else {
            Quaternion::IDENTITY
        };
        if self.is_rotation_fully_constrained() {
            self.rotation_euler.prepare(p);
        }

        if !ctx.enable_warm_starting {
            self.point.reset();
            for part in &mut self.trans_lower {
                part.reset();
            }
            for part in &mut self.trans_upper {
                part.reset();
            }
            self.rotation_euler.reset();
            self.swing_twist.reset();
            for part in &mut self.motor_trans {
                part.reset();
            }
            for part in &mut self.motor_rot {
                part.reset();
            }
        } else if p.fixed_rotation {
            self.rotation_euler.reset();
            self.swing_twist.reset();
            for part in &mut self.motor_rot {
                part.reset();
            }
        }
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let sp = substep_prep(p, a, b);
        let p = &sp;
        let quat_a = a.dq.mul_quat(p.frame_a.q);
        let trans_basis = quat_a.to_matrix();
        let trans_axes = [trans_basis.cx, trans_basis.cy, trans_basis.cz];
        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        let u = ((b.dp - a.dp) + (r_b - r_a)) + p.delta_center;
        let r1_plus_u = r_a + u;

        // 1. Translation motors / friction.
        if self.translation_motor_active {
            for (i, &axis) in trans_axes.iter().enumerate() {
                self.motor_trans[i].warm_start(p, a, b, AxisGeom { r1_plus_u, r_b, axis });
            }
        }

        // 2. Rotation motors / friction.
        if !p.fixed_rotation && self.rotation_motor_active {
            let quat_b = b.dq.mul_quat(p.frame_b.q);
            let rot_basis = quat_b.to_matrix();
            let rot_axes = [rot_basis.cx, rot_basis.cy, rot_basis.cz];
            for (i, &axis) in rot_axes.iter().enumerate() {
                self.motor_rot[i].warm_start(p, a, b, axis);
            }
        }

        // 3. Rotation constraints.
        if !p.fixed_rotation {
            if self.is_rotation_fully_constrained() {
                self.rotation_euler.warm_start(p, a, b);
            } else if self.is_rotation_constrained() {
                self.swing_twist.warm_start(p, a, b);
            }
        }

        // 4. Translation constraints.
        if self.is_translation_fully_constrained() {
            let shifted_ra = self.shifted_r_a(p, a);
            self.point.warm_start(p, a, b, shifted_ra, r_b);
        } else if self.is_translation_constrained() {
            for (i, &axis) in trans_axes.iter().enumerate() {
                if !self.is_free(i) {
                    self.trans_lower[i].warm_start(p, a, b, AxisGeom { r1_plus_u, r_b, axis });
                    if !self.is_fixed(i) {
                        self.trans_upper[i].warm_start(
                            p,
                            a,
                            b,
                            AxisGeom {
                                r1_plus_u,
                                r_b,
                                axis: -axis,
                            },
                        );
                    }
                }
            }
        }
    }

    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        let sp = substep_prep(p, a, b);
        let p = &sp;
        let quat_a = a.dq.mul_quat(p.frame_a.q);
        let quat_b = b.dq.mul_quat(p.frame_b.q);
        let trans_basis = quat_a.to_matrix();
        let trans_axes = [trans_basis.cx, trans_basis.cy, trans_basis.cz];
        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        let u = ((b.dp - a.dp) + (r_b - r_a)) + p.delta_center;
        let r1_plus_u = r_a + u;

        // 1. Translation motors / passive friction (in frame A space).
        if self.translation_motor_active {
            let target_pos = self.target_position.to_array();
            let target_vel = self.target_velocity.to_array();
            for (i, &axis) in trans_axes.iter().enumerate() {
                let pos_error = if use_bias {
                    let err = axis.dot(u) - target_pos[i];
                    self.motor_trans_error[i] = err;
                    err
                } else {
                    self.motor_trans_error[i]
                };
                let friction = if self.is_fixed(i) {
                    0.0
                } else {
                    self.max_friction[i]
                };
                self.motor_trans[i].solve_motor(
                    p,
                    (a, b),
                    AxisGeom { r1_plus_u, r_b, axis },
                    MotorRow {
                        state: self.motor_state[i],
                        pos_error,
                        target_velocity: target_vel[i],
                        settings: &self.motor_settings[i],
                        max_friction: friction,
                    },
                    ctx.h,
                );
            }
        } else {
            for part in &mut self.motor_trans {
                part.reset();
            }
        }

        // 2. Rotation motors / passive friction (in frame B space).
        if !p.fixed_rotation && self.rotation_motor_active {
            let rot_basis = quat_b.to_matrix();
            let rot_axes = [rot_basis.cx, rot_basis.cy, rot_basis.cz];
            let rot_err = if self.rotation_pos_motor_mask != 0 {
                if use_bias {
                    let rel_q = quat_a.inv_mul(quat_b);
                    let err = relative_rotation_error(
                        rel_q,
                        self.target_orientation,
                        self.rotation_pos_motor_mask,
                        ctx.math,
                    );
                    self.motor_rot_error = err;
                    err
                } else {
                    self.motor_rot_error
                }
            } else {
                Vec3::ZERO
            };
            let err_arr = rot_err.to_array();
            let vel_arr = self.target_angular_velocity.to_array();
            for (i, &axis) in rot_axes.iter().enumerate() {
                let idx = 3 + i;
                let friction = if self.is_fixed(idx) {
                    0.0
                } else {
                    self.max_friction[idx]
                };
                self.motor_rot[i].solve_motor(
                    p,
                    (a, b),
                    axis,
                    MotorRow {
                        state: self.motor_state[idx],
                        pos_error: err_arr[i],
                        target_velocity: vel_arr[i],
                        settings: &self.motor_settings[idx],
                        max_friction: friction,
                    },
                    ctx.h,
                );
            }
        } else {
            for part in &mut self.motor_rot {
                part.reset();
            }
        }

        // 3. Rotation constraints.
        if !p.fixed_rotation {
            if self.is_rotation_fully_constrained() {
                self.swing_twist.reset();
                self.rotation_euler
                    .solve(p, a, b, (quat_a, quat_b), self.fixed_rot_target, use_bias);
            } else if self.is_rotation_constrained() {
                self.rotation_euler.reset();
                self.swing_twist.solve(p, a, b, ctx, use_bias);
            } else {
                self.rotation_euler.reset();
                self.swing_twist.reset();
            }
        }

        // 4. Translation constraints.
        if self.is_translation_fully_constrained() {
            for part in &mut self.trans_lower {
                part.reset();
            }
            for part in &mut self.trans_upper {
                part.reset();
            }
            let shifted_ra = self.shifted_r_a(p, a);
            let sep = ((b.dp - a.dp) + (r_b - shifted_ra)) + p.delta_center;
            self.point.solve(p, (a, b), (shifted_ra, r_b), sep, use_bias);
        } else if self.is_translation_constrained() {
            self.point.reset();
            for (i, &axis) in trans_axes.iter().enumerate() {
                let d = axis.dot(u);
                if self.is_fixed(i) {
                    self.trans_upper[i].reset();
                    let spring = self.limits_spring_settings[i];
                    if spring.has_stiffness() {
                        self.trans_lower[i].solve_soft_locked(
                            p,
                            (a, b),
                            AxisGeom { r1_plus_u, r_b, axis },
                            (d - self.limit_min[i], spring),
                            ctx.h,
                            use_bias,
                        );
                    } else {
                        self.trans_lower[i].solve_locked(
                            p,
                            a,
                            b,
                            AxisGeom { r1_plus_u, r_b, axis },
                            d - self.limit_min[i],
                            use_bias,
                        );
                    }
                } else if !self.is_free(i) {
                    let spring = self.limits_spring_settings[i];
                    let gap_lo = d - self.limit_min[i];
                    let gap_hi = self.limit_max[i] - d;
                    self.trans_lower[i].solve_limit(
                        p,
                        (a, b),
                        AxisGeom { r1_plus_u, r_b, axis },
                        (gap_lo, spring),
                        ctx,
                        use_bias,
                    );
                    self.trans_upper[i].solve_limit(
                        p,
                        (a, b),
                        AxisGeom {
                            r1_plus_u,
                            r_b,
                            axis: -axis,
                        },
                        (gap_hi, spring),
                        ctx,
                        use_bias,
                    );
                } else {
                    self.trans_lower[i].reset();
                    self.trans_upper[i].reset();
                }
            }
        } else {
            self.point.reset();
            for part in &mut self.trans_lower {
                part.reset();
            }
            for part in &mut self.trans_upper {
                part.reset();
            }
        }
    }

    /// Linear impulse magnitude (`N*s`).
    pub(crate) fn linear_impulse(&self, p: &Prep) -> f32 {
        self.linear_impulse_vec(p).length()
    }

    /// World-space linear impulse (`N*s`): the point or translation-limit rows plus the
    /// translation motors, along frame A's axes.
    pub(crate) fn linear_impulse_vec(&self, p: &Prep) -> Vec3 {
        let trans_basis = p.frame_a.q.to_matrix();
        let axes = [trans_basis.cx, trans_basis.cy, trans_basis.cz];
        let mut total = if self.is_translation_fully_constrained() {
            self.point.total_lambda
        } else {
            let mut sum = Vec3::ZERO;
            for (i, &axis) in axes.iter().enumerate() {
                let net = self.trans_lower[i].total_lambda - self.trans_upper[i].total_lambda;
                sum = mul_add(sum, net, axis);
            }
            sum
        };
        for (i, &axis) in axes.iter().enumerate() {
            total = mul_add(total, self.motor_trans[i].total_lambda, axis);
        }
        total
    }

    /// World-space constraint torque (`N*m`).
    pub(crate) fn torque(&self, p: &Prep, inv_h: f32) -> Vec3 {
        let mut ang = if self.is_rotation_fully_constrained() {
            self.rotation_euler.total_lambda
        } else {
            self.swing_twist.angular_impulse(p)
        };
        let rot_basis = p.frame_b.q.to_matrix();
        let rot_axes = [rot_basis.cx, rot_basis.cy, rot_basis.cz];
        for (i, &axis) in rot_axes.iter().enumerate() {
            ang = mul_add(ang, self.motor_rot[i].total_lambda, axis);
        }
        ang.scale(inv_h)
    }

    /// World-space torque (`N*m`) of the three angular motor rows only.
    ///
    /// Limit and lock rows are left out, so a drive read-back matches the motors and not the
    /// joint's other angular constraints.
    pub(crate) fn motor_torque(&self, p: &Prep, inv_h: f32) -> Vec3 {
        let rot_basis = p.frame_b.q.to_matrix();
        let rot_axes = [rot_basis.cx, rot_basis.cy, rot_basis.cz];
        let mut ang = Vec3::ZERO;
        for (i, &axis) in rot_axes.iter().enumerate() {
            ang = mul_add(ang, self.motor_rot[i].total_lambda, axis);
        }
        ang.scale(inv_h)
    }

    pub(crate) fn save_fields(&self, w: &mut DetWriter) {
        for &v in &self.limit_min {
            w.f32(v);
        }
        for &v in &self.limit_max {
            w.f32(v);
        }
        for s in &self.limits_spring_settings {
            s.put(w);
        }
        for &v in &self.max_friction {
            w.f32(v);
        }
        for m in &self.motor_settings {
            m.put(w);
        }
        for s in &self.motor_state {
            s.put(w);
        }
        self.target_velocity.save(w);
        self.target_angular_velocity.save(w);
        self.target_position.save(w);
        self.target_orientation.save(w);
        self.point.put(w);
        for p in &self.trans_lower {
            p.put(w);
        }
        for p in &self.trans_upper {
            p.put(w);
        }
        self.rotation_euler.put(w);
        self.swing_twist.put(w);
        for p in &self.motor_trans {
            p.put(w);
        }
        for p in &self.motor_rot {
            p.put(w);
        }
    }

    pub(crate) fn load_fields(&mut self, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
        for v in &mut self.limit_min {
            *v = r.f32()?;
        }
        for v in &mut self.limit_max {
            *v = r.f32()?;
        }
        for s in &mut self.limits_spring_settings {
            *s = SpringSettings::get(r)?;
        }
        for v in &mut self.max_friction {
            *v = r.f32()?;
        }
        for m in &mut self.motor_settings {
            *m = MotorSettings::get(r)?;
        }
        for s in &mut self.motor_state {
            *s = MotorState::get(r)?;
        }
        self.target_velocity = Vec3::load(r)?;
        self.target_angular_velocity = Vec3::load(r)?;
        self.target_position = Vec3::load(r)?;
        self.target_orientation = Quaternion::load(r)?;
        self.point = PointPart::get(r)?;
        for p in &mut self.trans_lower {
            *p = AxisPart::get(r)?;
        }
        for p in &mut self.trans_upper {
            *p = AxisPart::get(r)?;
        }
        self.rotation_euler = RotationEulerPart::get(r)?;
        self.swing_twist = SwingTwistPart::get(r)?;
        for p in &mut self.motor_trans {
            *p = AxisPart::get(r)?;
        }
        for p in &mut self.motor_rot {
            *p = AnglePart::get(r)?;
        }
        self.rebuild_masks();
        Ok(())
    }

    pub(crate) fn hash_fields(&self, m: &mut Mix) {
        for &v in &self.limit_min {
            m.f32(v);
        }
        for &v in &self.limit_max {
            m.f32(v);
        }
        for s in &self.limits_spring_settings {
            s.mix(m);
        }
        for &v in &self.max_friction {
            m.f32(v);
        }
        for ms in &self.motor_settings {
            ms.mix(m);
        }
        for st in &self.motor_state {
            st.mix(m);
        }
        self.target_velocity.hash_into(m);
        self.target_angular_velocity.hash_into(m);
        self.target_position.hash_into(m);
        self.target_orientation.hash_into(m);
        self.point.mix(m);
        for p in &self.trans_lower {
            p.mix(m);
        }
        for p in &self.trans_upper {
            p.mix(m);
        }
        self.rotation_euler.mix(m);
        self.swing_twist.mix(m);
        for p in &self.motor_trans {
            p.mix(m);
        }
        for p in &self.motor_rot {
            p.mix(m);
        }
    }
}
