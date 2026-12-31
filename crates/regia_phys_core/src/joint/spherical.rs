// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/spherical_joint.c, MIT licence.
//! The spherical joint: a ball and socket with an optional rotation spring, a motor, a swing cone limit
//! and twist limits.

use super::{
    JointContext, JointDef, JointError, Prep, apply_point_impulse, clamp_limit_angle, delta_quat_to_rotation,
    limit_coefficients, saved_fields, solve_point_constraint, swing_angle, twist_angle,
    valid_unit_quaternion,
};
use crate::constants::PI;
use crate::float::{det_clamp, det_max, det_min};
use crate::linalg::{Mat3, Quaternion, TINY_SQ, Vec3, mul_add, mul_sub};
use crate::solver::{BodyState, Softness, make_soft};

/// A spherical joint (Box3D's `b3SphericalJointDef`). The cone limit bounds the angle between the two
/// frames' z axes; the twist limits bound the rotation of frame B about its z axis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SphericalJointDef {
    /// The shared joint settings.
    pub base: JointDef,
    /// Whether the spring drives the relative rotation toward `target_rotation`.
    pub enable_spring: bool,
    /// Spring stiffness in hertz.
    pub hertz: f32,
    /// Spring damping ratio (non-dimensional).
    pub damping_ratio: f32,
    /// Spring rest rotation of frame B relative to frame A.
    pub target_rotation: Quaternion,
    /// Whether the motor drives the relative angular velocity.
    pub enable_motor: bool,
    /// Largest motor torque, in newton-meters.
    pub max_motor_torque: f32,
    /// Motor target angular velocity in frame A, radians per second.
    pub motor_velocity: Vec3,
    /// Whether the swing cone limit applies.
    pub enable_cone_limit: bool,
    /// Cone half angle in radians, clamped to `[0, π/2]`.
    pub cone_angle: f32,
    /// Whether the twist limits apply.
    pub enable_twist_limit: bool,
    /// Lower twist limit in radians, kept within `[-0.99π, 0.99π]`.
    pub lower_twist_angle: f32,
    /// Upper twist limit in radians, kept within `[-0.99π, 0.99π]`.
    pub upper_twist_angle: f32,
}

impl Default for SphericalJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            enable_spring: false,
            hertz: 0.0,
            damping_ratio: 0.0,
            target_rotation: Quaternion::IDENTITY,
            enable_motor: false,
            max_motor_torque: 0.0,
            motor_velocity: Vec3::ZERO,
            enable_cone_limit: false,
            cone_angle: 0.0,
            enable_twist_limit: false,
            lower_twist_angle: 0.0,
            upper_twist_angle: 0.0,
        }
    }
}

/// The spherical joint's settings, impulses and prepared values.
#[derive(Clone, Debug, Default)]
pub(crate) struct SphericalJoint {
    pub enable_spring: bool,
    pub hertz: f32,
    pub damping_ratio: f32,
    pub target_rotation: Quaternion,
    pub enable_motor: bool,
    pub max_motor_torque: f32,
    pub motor_velocity: Vec3,
    pub enable_cone_limit: bool,
    pub cone_angle: f32,
    pub enable_twist_limit: bool,
    pub lower_twist_angle: f32,
    pub upper_twist_angle: f32,

    pub linear_impulse: Vec3,
    pub spring_impulse: Vec3,
    pub motor_impulse: Vec3,
    pub swing_impulse: f32,
    pub lower_twist_impulse: f32,
    pub upper_twist_impulse: f32,
    /// Kept across steps: prepare only refreshes it while the cone limit is on, and warm start reads it.
    pub swing_axis: Vec3,
    /// Kept across steps: prepare only refreshes it while the twist limit is on, and warm start reads it.
    pub twist_jacobian: Vec3,

    swing_mass: f32,
    twist_mass: f32,
    rotation_mass: Mat3,
    spring_softness: Softness,
}

saved_fields!(SphericalJoint {
    enable_spring,
    hertz,
    damping_ratio,
    target_rotation,
    enable_motor,
    max_motor_torque,
    motor_velocity,
    enable_cone_limit,
    cone_angle,
    enable_twist_limit,
    lower_twist_angle,
    upper_twist_angle,
    linear_impulse,
    spring_impulse,
    motor_impulse,
    swing_impulse,
    lower_twist_impulse,
    upper_twist_impulse,
    swing_axis,
    twist_jacobian,
});

impl SphericalJoint {
    /// Box3D's `b3CreateSphericalJoint` settings: clamps the cone and twist angles.
    pub(crate) fn from_def(def: &SphericalJointDef) -> Result<Self, JointError> {
        let q = def.target_rotation;
        let finite = [
            def.hertz,
            def.damping_ratio,
            def.cone_angle,
            def.lower_twist_angle,
            def.upper_twist_angle,
        ];
        if !finite.iter().all(|x| x.is_finite())
            || !valid_unit_quaternion(q)
            || !def.motor_velocity.is_finite()
            || def.hertz < 0.0
            || def.damping_ratio < 0.0
            || def.max_motor_torque.is_nan()
            || def.max_motor_torque < 0.0
        {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            enable_spring: def.enable_spring,
            hertz: def.hertz,
            damping_ratio: def.damping_ratio,
            target_rotation: def.target_rotation,
            enable_motor: def.enable_motor,
            max_motor_torque: def.max_motor_torque,
            motor_velocity: def.motor_velocity,
            enable_cone_limit: def.enable_cone_limit,
            cone_angle: det_clamp(def.cone_angle, 0.0, 0.5 * PI),
            enable_twist_limit: def.enable_twist_limit,
            lower_twist_angle: clamp_limit_angle(det_min(def.lower_twist_angle, def.upper_twist_angle)),
            upper_twist_angle: clamp_limit_angle(det_max(def.lower_twist_angle, def.upper_twist_angle)),
            ..Self::default()
        })
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        let inv_sum = p.inv_i_a.add_m(p.inv_i_b);
        let cone_axis = p.frame_a.q.rotate(Vec3::Z);
        let twist_axis = p.frame_b.q.rotate(Vec3::Z);

        if self.enable_cone_limit {
            self.swing_axis = cone_axis.cross(twist_axis).normalize();
            let k = self.swing_axis.dot(inv_sum.mul_v(self.swing_axis));
            self.swing_mass = if k > 0.0 { 1.0 / k } else { 0.0 };
        }

        if self.enable_twist_limit {
            let rel_q = p.frame_a.q.inv_mul(p.frame_b.q);
            let v = rel_q.v;
            let cos_half_sq = v.z * v.z + rel_q.s * rel_q.s;
            self.twist_jacobian = if cos_half_sq > TINY_SQ {
                let tan_half_swing = crate::linalg::sqrt((v.x * v.x + v.y * v.y) / cos_half_sq);
                let swing_axis = cone_axis.cross(twist_axis).normalize();
                let perp = swing_axis.cross(cone_axis);
                mul_add(cone_axis, tan_half_swing, perp)
            } else {
                // Swung by half a turn, no twist angle is defined: the limit does nothing.
                Vec3::ZERO
            };
            let k = self.twist_jacobian.dot(inv_sum.mul_v(self.twist_jacobian));
            self.twist_mass = if k > 0.0 { 1.0 / k } else { 0.0 };
        }

        self.rotation_mass = if p.fixed_rotation {
            Mat3::ZERO
        } else {
            inv_sum.inverse()
        };
        self.spring_softness = make_soft(self.hertz, self.damping_ratio, ctx.h);

        if !ctx.enable_warm_starting {
            self.linear_impulse = Vec3::ZERO;
            self.reset_angular();
        } else if p.fixed_rotation {
            self.reset_angular();
        }
    }

    fn reset_angular(&mut self) {
        self.motor_impulse = Vec3::ZERO;
        self.spring_impulse = Vec3::ZERO;
        self.swing_impulse = 0.0;
        self.lower_twist_impulse = 0.0;
        self.upper_twist_impulse = 0.0;
    }

    fn angular_impulse(&self) -> Vec3 {
        mul_add(
            mul_sub(
                self.spring_impulse + self.motor_impulse,
                self.swing_impulse,
                self.swing_axis,
            ),
            self.lower_twist_impulse - self.upper_twist_impulse,
            self.twist_jacobian,
        )
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        let ang = self.angular_impulse();
        let lin = self.linear_impulse;
        a.v = mul_sub(a.v, p.inv_mass_a, lin);
        a.w -= p.inv_i_a.mul_v(r_a.cross(lin) + ang);
        b.v = mul_add(b.v, p.inv_mass_b, lin);
        b.w += p.inv_i_b.mul_v(r_b.cross(lin) + ang);
    }

    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        let quat_a = a.dq.mul_quat(p.frame_a.q);
        let quat_b = b.dq.mul_quat(p.frame_b.q);
        let rel_q = quat_a.inv_mul(quat_b);

        if !p.fixed_rotation
            && (self.enable_spring || self.enable_motor || self.enable_twist_limit || self.enable_cone_limit)
        {
            let inv_sum = p.inv_i_a.add_m(p.inv_i_b);
            let mut cdot = b.w - a.w;
            let mut ang = Vec3::ZERO;

            if self.enable_spring {
                let dr = delta_quat_to_rotation(rel_q, self.target_rotation);
                let c = -quat_a.rotate(dr);
                let s = self.spring_softness;
                let bias = c.scale(s.bias_rate);
                let impulse = mul_sub(
                    self.rotation_mass.mul_v(cdot + bias).scale(-s.mass_scale),
                    s.impulse_scale,
                    self.spring_impulse,
                );
                self.spring_impulse += impulse;
                cdot += inv_sum.mul_v(impulse);
                ang += impulse;
            }

            if self.enable_motor {
                let motor_velocity = quat_a.rotate(self.motor_velocity);
                let lambda = -self.rotation_mass.mul_v(cdot - motor_velocity);
                let mut new = self.motor_impulse + lambda;
                let len = new.length();
                let max = self.max_motor_torque * ctx.h;
                if len > max {
                    new = new.scale(max / len);
                }
                let lambda = new - self.motor_impulse;
                self.motor_impulse = new;
                cdot += inv_sum.mul_v(lambda);
                ang += lambda;
            }

            if self.enable_twist_limit {
                let angle = twist_angle(rel_q, ctx.math);
                let j = self.twist_jacobian;
                let response = inv_sum.mul_v(j);
                {
                    let c = angle - self.lower_twist_angle;
                    let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                    let twist_cdot = cdot.dot(j);
                    let old = self.lower_twist_impulse;
                    let delta = det_max(-ms * self.twist_mass * (twist_cdot + bias) - is * old, -old);
                    self.lower_twist_impulse = old + delta;
                    cdot = mul_add(cdot, delta, response);
                    ang = mul_add(ang, delta, j);
                }
                {
                    let c = self.upper_twist_angle - angle;
                    let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                    let twist_cdot = -cdot.dot(j);
                    let old = self.upper_twist_impulse;
                    let delta = det_max(-ms * self.twist_mass * (twist_cdot + bias) - is * old, -old);
                    self.upper_twist_impulse = old + delta;
                    cdot = mul_sub(cdot, delta, response);
                    ang = mul_sub(ang, delta, j);
                }
            }

            if self.enable_cone_limit {
                // The swing axis is refreshed every substep rather than once per step: at rest the cone
                // and twist axes are parallel, their cross product at prepare time is rounding noise, and a
                // hit within the step would push the limit along that arbitrary axis. A degenerate cross
                // product (swing near zero, limit far from active) keeps the previous axis.
                let fresh = quat_a.rotate(Vec3::Z).cross(quat_b.rotate(Vec3::Z)).normalize();
                if fresh.length_squared() > 0.0 {
                    let k = fresh.dot(inv_sum.mul_v(fresh));
                    self.swing_axis = fresh;
                    self.swing_mass = if k > 0.0 { 1.0 / k } else { 0.0 };
                }
                let swing = swing_angle(rel_q, ctx.math);
                let c = self.cone_angle - swing;
                let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                let swing_cdot = -cdot.dot(self.swing_axis);
                let old = self.swing_impulse;
                let delta = det_max(-ms * self.swing_mass * (swing_cdot + bias) - is * old, -old);
                self.swing_impulse = old + delta;
                ang = mul_sub(ang, delta, self.swing_axis);
            }

            a.w -= p.inv_i_a.mul_v(ang);
            b.w += p.inv_i_b.mul_v(ang);
        }

        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        let cdot = ((b.v + b.w.cross(r_b)) - a.v) - a.w.cross(r_a);
        let (bias, ms, is) = if use_bias {
            let s = p.softness;
            let sep = ((b.dp - a.dp) + (r_b - r_a)) + p.delta_center;
            (sep.scale(s.bias_rate), s.mass_scale, s.impulse_scale)
        } else {
            (Vec3::ZERO, 1.0, 0.0)
        };
        let sol = solve_point_constraint(
            p.inv_mass_a,
            p.inv_mass_b,
            p.inv_i_a,
            p.inv_i_b,
            r_a,
            r_b,
            cdot + bias,
        );
        let impulse = mul_sub(sol.scale(-ms), is, self.linear_impulse);
        self.linear_impulse += impulse;
        apply_point_impulse(p, a, b, r_a, r_b, impulse);
    }

    /// The constraint torque (Box3D's `b3GetSphericalJointTorque`).
    pub(crate) fn torque(&self, inv_h: f32) -> Vec3 {
        self.angular_impulse().scale(inv_h)
    }
}
