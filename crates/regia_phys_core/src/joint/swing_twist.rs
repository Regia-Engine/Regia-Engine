// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Constraints/SwingTwistConstraint.h and SwingTwistConstraint.cpp, MIT licence.
//! The swing-twist joint: ball-and-socket point constraint with elliptical cone or rectangular
//! pyramid swing limits, asymmetric twist limits, passive friction, and independent swing and
//! twist motors.

use super::part::{
    AnglePart, MotorRow, PointPart, SwingTwistPart, SwingType, quat_from_basis, relative_rotation_error,
    substep_prep,
};
use super::{
    JointContext, JointDef, JointError, MotorSettings, MotorState, Prep, saved_fields, valid_unit_quaternion,
};
use crate::constants::PI;
use crate::linalg::{Quaternion, TINY_SQ, Transform, Vec3, mul_add};
use crate::solver::BodyState;

/// A swing-twist joint definition (Jolt's `SwingTwistConstraintSettings`).
///
/// The joint frames on bodies A and B (`base.local_frame_a`, `base.local_frame_b`) follow Jolt's
/// axis convention:
/// - local **X** is the twist axis;
/// - local **Y** is the normal axis (`plane_axis x twist_axis`), so rotation about Y swings the
///   twist axis in the plane up to `plane_half_cone_angle`;
/// - local **Z** is the plane axis, so rotation about Z swings the twist axis toward the normal up
///   to `normal_half_cone_angle`.
///
/// Use [`SwingTwistJointDef::frame_from_axes`] to construct a local frame from Jolt's
/// `(position, twist_axis, plane_axis)` convention.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwingTwistJointDef {
    /// Shared joint settings.
    pub base: JointDef,
    /// Elliptical [`SwingType::Cone`] or rectangular [`SwingType::Pyramid`] swing boundary.
    pub swing_type: SwingType,
    /// Half-cone angle about local Z (swinging toward the normal axis Y), in `[0, pi]`.
    pub normal_half_cone_angle: f32,
    /// Half-cone angle about local Y (swinging in the plane toward Z), in `[0, pi]`.
    pub plane_half_cone_angle: f32,
    /// Minimum twist angle about local X, in `[-pi, pi]`.
    pub twist_min_angle: f32,
    /// Maximum twist angle about local X, in `[-pi, pi]` (`>= twist_min_angle`).
    pub twist_max_angle: f32,
    /// Passive friction torque cap (`N*m`) applied on axes whose motor is [`MotorState::Off`].
    pub max_friction_torque: f32,
    /// Motor spring and torque limits for the swing axes (Y and Z).
    pub swing_motor_settings: MotorSettings,
    /// Motor spring and torque limits for the twist axis (X).
    pub twist_motor_settings: MotorSettings,
    /// Operating mode of the swing motor.
    pub swing_motor_state: MotorState,
    /// Operating mode of the twist motor.
    pub twist_motor_state: MotorState,
    /// Target angular velocity of body B in body B's constraint space (`x` = twist, `y/z` = swing).
    pub target_angular_velocity: Vec3,
    /// Target orientation of frame B relative to frame A (clamped to limits on creation).
    pub target_orientation: Quaternion,
}

impl Default for SwingTwistJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            swing_type: SwingType::Cone,
            normal_half_cone_angle: 0.0,
            plane_half_cone_angle: 0.0,
            twist_min_angle: 0.0,
            twist_max_angle: 0.0,
            max_friction_torque: 0.0,
            swing_motor_settings: MotorSettings::default(),
            twist_motor_settings: MotorSettings::default(),
            swing_motor_state: MotorState::Off,
            twist_motor_state: MotorState::Off,
            target_angular_velocity: Vec3::ZERO,
            target_orientation: Quaternion::IDENTITY,
        }
    }
}

impl SwingTwistJointDef {
    /// Build a local frame [`Transform`] from a point, twist axis (X), and plane axis (Z),
    /// matching Jolt's `SwingTwistConstraint` basis `(twist, plane x twist, plane)`.
    ///
    /// Returns `None` if either axis is degenerate or the two axes are parallel.
    #[must_use]
    pub fn frame_from_axes(position: Vec3, twist_axis: Vec3, plane_axis: Vec3) -> Option<Transform> {
        let x = twist_axis.normalize();
        let normal = plane_axis.cross(x).normalize();
        if x.length_squared() <= TINY_SQ || normal.length_squared() <= TINY_SQ {
            return None;
        }
        let z = x.cross(normal).normalize();
        Some(Transform::new(position, quat_from_basis(x, normal, z)))
    }
}

/// The swing-twist joint's settings, warm-start impulses and constraint parts.
#[derive(Clone, Debug, Default)]
pub(crate) struct SwingTwistJoint {
    pub normal_half_cone_angle: f32,
    pub plane_half_cone_angle: f32,
    pub twist_min_angle: f32,
    pub twist_max_angle: f32,
    pub max_friction_torque: f32,
    pub swing_motor_settings: MotorSettings,
    pub twist_motor_settings: MotorSettings,
    pub swing_motor_state: MotorState,
    pub twist_motor_state: MotorState,
    pub target_angular_velocity: Vec3,
    pub target_orientation: Quaternion,

    pub point: PointPart,
    pub swing_twist: SwingTwistPart,
    pub motor_x: AnglePart,
    pub motor_y: AnglePart,
    pub motor_z: AnglePart,
    // Position motor error captured in the biased pass and reused in the relax pass so
    // coupled joints converge without double-stepping the spring across position integration.
    motor_rot_error: Vec3,
}

saved_fields!(SwingTwistJoint {
    normal_half_cone_angle,
    plane_half_cone_angle,
    twist_min_angle,
    twist_max_angle,
    max_friction_torque,
    swing_motor_settings,
    twist_motor_settings,
    swing_motor_state,
    twist_motor_state,
    target_angular_velocity,
    target_orientation,
    point,
    swing_twist,
    motor_x,
    motor_y,
    motor_z,
});

impl SwingTwistJoint {
    /// Validate and construct from [`SwingTwistJointDef`].
    pub(crate) fn from_def(def: &SwingTwistJointDef) -> Result<Self, JointError> {
        let angles_ok = def.normal_half_cone_angle.is_finite()
            && def.plane_half_cone_angle.is_finite()
            && def.twist_min_angle.is_finite()
            && def.twist_max_angle.is_finite()
            && (0.0..=PI).contains(&def.normal_half_cone_angle)
            && (0.0..=PI).contains(&def.plane_half_cone_angle)
            && (-PI..=PI).contains(&def.twist_min_angle)
            && (-PI..=PI).contains(&def.twist_max_angle)
            && def.twist_min_angle <= def.twist_max_angle;
        if !angles_ok
            || !def.max_friction_torque.is_finite()
            || def.max_friction_torque < 0.0
            || !def.swing_motor_settings.is_valid()
            || !def.twist_motor_settings.is_valid()
            || !def.target_angular_velocity.is_finite()
            || !valid_unit_quaternion(def.target_orientation)
        {
            return Err(JointError::InvalidDef);
        }

        let mut swing_twist = SwingTwistPart::default();
        swing_twist.swing_type = def.swing_type;
        swing_twist.twist_min = def.twist_min_angle;
        swing_twist.twist_max = def.twist_max_angle;
        swing_twist.swing_y_min = -def.plane_half_cone_angle;
        swing_twist.swing_y_max = def.plane_half_cone_angle;
        swing_twist.swing_z_min = -def.normal_half_cone_angle;
        swing_twist.swing_z_max = def.normal_half_cone_angle;

        Ok(Self {
            normal_half_cone_angle: def.normal_half_cone_angle,
            plane_half_cone_angle: def.plane_half_cone_angle,
            twist_min_angle: def.twist_min_angle,
            twist_max_angle: def.twist_max_angle,
            max_friction_torque: def.max_friction_torque,
            swing_motor_settings: def.swing_motor_settings,
            twist_motor_settings: def.twist_motor_settings,
            swing_motor_state: def.swing_motor_state,
            twist_motor_state: def.twist_motor_state,
            target_angular_velocity: def.target_angular_velocity,
            target_orientation: def.target_orientation,
            point: PointPart::default(),
            swing_twist,
            motor_x: AnglePart::default(),
            motor_y: AnglePart::default(),
            motor_z: AnglePart::default(),
            motor_rot_error: Vec3::ZERO,
        })
    }

    /// Update swing and twist motor operating states, clearing repurposed motor warm-start impulses.
    pub(crate) fn set_motor_states(&mut self, swing_state: MotorState, twist_state: MotorState) {
        if self.swing_motor_state != swing_state {
            self.swing_motor_state = swing_state;
            self.motor_y.reset();
            self.motor_z.reset();
        }
        if self.twist_motor_state != twist_state {
            self.twist_motor_state = twist_state;
            self.motor_x.reset();
        }
    }

    /// Clear all accumulated warm-start impulses on this joint.
    pub(crate) fn reset_warm_start(&mut self) {
        self.point.reset();
        self.swing_twist.reset();
        self.motor_x.reset();
        self.motor_y.reset();
        self.motor_z.reset();
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        self.swing_twist.set_limits(
            (self.twist_min_angle, self.twist_max_angle),
            (-self.plane_half_cone_angle, self.plane_half_cone_angle),
            (-self.normal_half_cone_angle, self.normal_half_cone_angle),
            ctx.math,
        );
        self.target_orientation = self
            .swing_twist
            .clamp_target_orientation(self.target_orientation, ctx.math);

        if !ctx.enable_warm_starting {
            self.point.reset();
            self.swing_twist.reset();
            self.motor_x.reset();
            self.motor_y.reset();
            self.motor_z.reset();
        } else if p.fixed_rotation {
            self.swing_twist.reset();
            self.motor_x.reset();
            self.motor_y.reset();
            self.motor_z.reset();
        }
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let sp = substep_prep(p, a, b);
        if !sp.fixed_rotation {
            let quat_b = b.dq.mul_quat(sp.frame_b.q);
            let basis = quat_b.to_matrix();
            self.motor_x.warm_start(&sp, a, b, basis.cx);
            self.motor_y.warm_start(&sp, a, b, basis.cy);
            self.motor_z.warm_start(&sp, a, b, basis.cz);
            self.swing_twist.warm_start(&sp, a, b);
        }
        let r_a = a.dq.rotate(sp.frame_a.p);
        let r_b = b.dq.rotate(sp.frame_b.p);
        self.point.warm_start(&sp, a, b, r_a, r_b);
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
        if !sp.fixed_rotation {
            let motors_active = self.swing_motor_state != MotorState::Off
                || self.twist_motor_state != MotorState::Off
                || self.max_friction_torque > 0.0;
            if motors_active {
                let quat_a = a.dq.mul_quat(sp.frame_a.q);
                let quat_b = b.dq.mul_quat(sp.frame_b.q);
                let basis = quat_b.to_matrix();
                let pos_mask = u8::from(self.twist_motor_state.is_position())
                    | if self.swing_motor_state.is_position() {
                        0b110
                    } else {
                        0
                    };
                let rot_err = if pos_mask != 0 {
                    if use_bias {
                        let rel_q = quat_a.inv_mul(quat_b);
                        let err = relative_rotation_error(rel_q, self.target_orientation, pos_mask, ctx.math);
                        self.motor_rot_error = err;
                        err
                    } else {
                        self.motor_rot_error
                    }
                } else {
                    Vec3::ZERO
                };

                self.motor_x.solve_motor(
                    &sp,
                    (a, b),
                    basis.cx,
                    MotorRow {
                        state: self.twist_motor_state,
                        pos_error: rot_err.x,
                        target_velocity: self.target_angular_velocity.x,
                        settings: &self.twist_motor_settings,
                        max_friction: self.max_friction_torque,
                    },
                    ctx.h,
                );
                self.motor_y.solve_motor(
                    &sp,
                    (a, b),
                    basis.cy,
                    MotorRow {
                        state: self.swing_motor_state,
                        pos_error: rot_err.y,
                        target_velocity: self.target_angular_velocity.y,
                        settings: &self.swing_motor_settings,
                        max_friction: self.max_friction_torque,
                    },
                    ctx.h,
                );
                self.motor_z.solve_motor(
                    &sp,
                    (a, b),
                    basis.cz,
                    MotorRow {
                        state: self.swing_motor_state,
                        pos_error: rot_err.z,
                        target_velocity: self.target_angular_velocity.z,
                        settings: &self.swing_motor_settings,
                        max_friction: self.max_friction_torque,
                    },
                    ctx.h,
                );
            } else {
                self.motor_x.reset();
                self.motor_y.reset();
                self.motor_z.reset();
            }

            self.swing_twist.solve(&sp, a, b, ctx, use_bias);
        }

        let r_a = a.dq.rotate(sp.frame_a.p);
        let r_b = b.dq.rotate(sp.frame_b.p);
        let sep = ((b.dp - a.dp) + (r_b - r_a)) + sp.delta_center;
        self.point.solve(&sp, (a, b), (r_a, r_b), sep, use_bias);

        // In the bias-free relax pass, two extra projections of the swing-twist limit and point
        // constraint converge the coupled angular-linear velocity residual on slender pivoted
        // bodies without applying any position bias.
        if !use_bias && !sp.fixed_rotation {
            for _ in 0..2 {
                self.swing_twist.solve(&sp, a, b, ctx, false);
                self.point.solve(&sp, (a, b), (r_a, r_b), sep, false);
            }
        }
    }

    /// Linear impulse magnitude (`N*s`).
    pub(crate) fn linear_impulse(&self) -> f32 {
        self.point.total_lambda.length()
    }

    /// World-space constraint torque (`N*m`).
    pub(crate) fn torque(&self, p: &Prep, inv_h: f32) -> Vec3 {
        let basis = p.frame_b.q.to_matrix();
        let mut ang = self.swing_twist.angular_impulse(p);
        ang = mul_add(ang, self.motor_x.total_lambda, basis.cx);
        ang = mul_add(ang, self.motor_y.total_lambda, basis.cy);
        ang = mul_add(ang, self.motor_z.total_lambda, basis.cz);
        ang.scale(inv_h)
    }
}
