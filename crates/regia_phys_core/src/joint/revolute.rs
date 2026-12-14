// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/revolute_joint.c, MIT licence.
//! The revolute joint: one rotation about the z axis of frame A, with an optional spring, motor and
//! angle limits.

use super::{
    JointContext, JointDef, JointError, Prep, apply_point_impulse, clamp_limit_angle, dot_quat,
    limit_coefficients, negate_quat, perp_axis, saved_fields, solve_point_constraint, solve2, twist_angle,
    unwind_angle,
};
use crate::constants::PI;
use crate::float::{det_clamp, det_max};
use crate::linalg::{Matrix2, Vec2, Vec3, mul_add, mul_sub};
use crate::solver::{BodyState, Softness, make_soft};

/// A revolute joint (Box3D's `b3RevoluteJointDef`). The joint frames' z axes are the hinge axis; the
/// angle is the twist of frame B about it relative to frame A.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RevoluteJointDef {
    /// The shared joint settings.
    pub base: JointDef,
    /// Spring rest angle in radians, clamped to `[-π, π]`.
    pub target_angle: f32,
    /// Whether the spring drives the angle toward `target_angle`.
    pub enable_spring: bool,
    /// Spring stiffness in hertz.
    pub hertz: f32,
    /// Spring damping ratio (non-dimensional).
    pub damping_ratio: f32,
    /// Largest spring torque, in newton-meters.
    pub max_spring_torque: f32,
    /// Whether the angle limits apply.
    pub enable_limit: bool,
    /// Lower angle limit in radians, kept within `[-0.99π, 0.99π]`.
    pub lower_angle: f32,
    /// Upper angle limit in radians, kept within `[-0.99π, 0.99π]`.
    pub upper_angle: f32,
    /// Whether the motor drives the relative angular speed.
    pub enable_motor: bool,
    /// Largest motor torque, in newton-meters.
    pub max_motor_torque: f32,
    /// Motor target speed in radians per second.
    pub motor_speed: f32,
}

impl Default for RevoluteJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            target_angle: 0.0,
            enable_spring: false,
            hertz: 0.0,
            damping_ratio: 0.0,
            max_spring_torque: f32::MAX,
            enable_limit: false,
            lower_angle: 0.0,
            upper_angle: 0.0,
            enable_motor: false,
            max_motor_torque: 0.0,
            motor_speed: 0.0,
        }
    }
}

/// The revolute joint's settings, impulses and prepared values.
#[derive(Clone, Debug, Default)]
pub(crate) struct RevoluteJoint {
    pub target_angle: f32,
    pub enable_spring: bool,
    pub hertz: f32,
    pub damping_ratio: f32,
    pub max_spring_torque: f32,
    pub enable_limit: bool,
    pub lower_angle: f32,
    pub upper_angle: f32,
    pub enable_motor: bool,
    pub max_motor_torque: f32,
    pub motor_speed: f32,

    pub linear_impulse: Vec3,
    pub perp_impulse: Vec2,
    pub spring_impulse: f32,
    pub motor_impulse: f32,
    pub lower_impulse: f32,
    pub upper_impulse: f32,

    rotation_axis_z: Vec3,
    perp_axis_x: Vec3,
    perp_axis_y: Vec3,
    axial_mass: f32,
    spring_softness: Softness,
}

saved_fields!(RevoluteJoint {
    target_angle,
    enable_spring,
    hertz,
    damping_ratio,
    max_spring_torque,
    enable_limit,
    lower_angle,
    upper_angle,
    enable_motor,
    max_motor_torque,
    motor_speed,
    linear_impulse,
    perp_impulse,
    spring_impulse,
    motor_impulse,
    lower_impulse,
    upper_impulse,
});

impl RevoluteJoint {
    /// Box3D's `b3CreateRevoluteJoint` settings: clamps the spring torque, target and limits.
    pub(crate) fn from_def(def: &RevoluteJointDef) -> Result<Self, JointError> {
        let finite = [
            def.target_angle,
            def.hertz,
            def.damping_ratio,
            def.lower_angle,
            def.upper_angle,
            def.motor_speed,
        ];
        if !finite.iter().all(|x| x.is_finite())
            || def.hertz < 0.0
            || def.damping_ratio < 0.0
            || def.max_motor_torque.is_nan()
            || def.max_motor_torque < 0.0
            || def.max_spring_torque.is_nan()
        {
            return Err(JointError::InvalidDef);
        }
        let lower = clamp_limit_angle(crate::float::det_min(def.lower_angle, def.upper_angle));
        let upper = clamp_limit_angle(det_max(def.lower_angle, def.upper_angle));
        Ok(Self {
            target_angle: det_clamp(def.target_angle, -PI, PI),
            enable_spring: def.enable_spring,
            hertz: def.hertz,
            damping_ratio: def.damping_ratio,
            max_spring_torque: det_max(0.0, def.max_spring_torque),
            enable_limit: def.enable_limit,
            lower_angle: lower,
            upper_angle: upper,
            enable_motor: def.enable_motor,
            max_motor_torque: def.max_motor_torque,
            motor_speed: def.motor_speed,
            ..Self::default()
        })
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        let inv_sum = p.inv_i_a.add_m(p.inv_i_b);
        self.rotation_axis_z = p.frame_a.q.rotate(Vec3::Z);
        let k = self.rotation_axis_z.dot(inv_sum.mul_v(self.rotation_axis_z));
        self.axial_mass = if k > 0.0 { 1.0 / k } else { 0.0 };

        let quat_b = if dot_quat(p.frame_a.q, p.frame_b.q) < 0.0 {
            negate_quat(p.frame_b.q)
        } else {
            p.frame_b.q
        };
        let rel_q = p.frame_a.q.inv_mul(quat_b);
        self.perp_axis_x = perp_axis(p.frame_a.q, rel_q, Vec3::X);
        self.perp_axis_y = perp_axis(p.frame_a.q, rel_q, Vec3::Y);

        self.spring_softness = make_soft(self.hertz, self.damping_ratio, ctx.h);

        if !ctx.enable_warm_starting {
            self.linear_impulse = Vec3::ZERO;
            self.perp_impulse = Vec2::new(0.0, 0.0);
            self.spring_impulse = 0.0;
            self.motor_impulse = 0.0;
            self.lower_impulse = 0.0;
            self.upper_impulse = 0.0;
        } else if p.fixed_rotation {
            self.perp_impulse = Vec2::new(0.0, 0.0);
            self.spring_impulse = 0.0;
            self.motor_impulse = 0.0;
            self.lower_impulse = 0.0;
            self.upper_impulse = 0.0;
        }
    }

    fn angular_impulse(&self) -> Vec3 {
        let axial = self.spring_impulse + self.motor_impulse + self.lower_impulse - self.upper_impulse;
        let perp = self.perp_axis_x.scale(self.perp_impulse.x) + self.perp_axis_y.scale(self.perp_impulse.y);
        mul_add(perp, axial, self.rotation_axis_z)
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
        let mut quat_b = b.dq.mul_quat(p.frame_b.q);
        if dot_quat(quat_a, quat_b) < 0.0 {
            quat_b = negate_quat(quat_b);
        }
        let rel_q = quat_a.inv_mul(quat_b);

        if !p.fixed_rotation && (self.enable_spring || self.enable_motor || self.enable_limit) {
            let axis = self.rotation_axis_z;
            let g_a = p.inv_i_a.mul_v(axis);
            let g_b = p.inv_i_b.mul_v(axis);
            let k = axis.dot(g_a + g_b);
            let mut axial_cdot = (b.w - a.w).dot(axis);
            let mut axial_impulse = 0.0;

            if self.enable_spring {
                let c = unwind_angle(twist_angle(rel_q, ctx.math) - self.target_angle);
                let s = self.spring_softness;
                let old = self.spring_impulse;
                let mut delta =
                    -s.mass_scale * self.axial_mass * (axial_cdot + s.bias_rate * c) - s.impulse_scale * old;
                let mut new = old + delta;
                let max = ctx.h * self.max_spring_torque;
                if new < -max || max < new {
                    new = det_clamp(new, -max, max);
                    delta = new - old;
                }
                self.spring_impulse = new;
                axial_cdot += k * delta;
                axial_impulse += delta;
            }

            if self.enable_motor {
                let cdot = axial_cdot - self.motor_speed;
                let max = self.max_motor_torque * ctx.h;
                let old = self.motor_impulse;
                let delta = det_clamp(-self.axial_mass * cdot, -max - old, max - old);
                self.motor_impulse = old + delta;
                axial_cdot += k * delta;
                axial_impulse += delta;
            }

            if self.enable_limit {
                let angle = twist_angle(rel_q, ctx.math);
                {
                    let c = angle - self.lower_angle;
                    let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                    let old = self.lower_impulse;
                    let delta = det_max(-ms * self.axial_mass * (axial_cdot + bias) - is * old, -old);
                    self.lower_impulse = old + delta;
                    axial_cdot += k * delta;
                    axial_impulse += delta;
                }
                {
                    let c = self.upper_angle - angle;
                    let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                    let cdot = -axial_cdot;
                    let old = self.upper_impulse;
                    let delta = det_max(-ms * self.axial_mass * (cdot + bias) - is * old, -old);
                    self.upper_impulse = old + delta;
                    axial_impulse -= delta;
                }
            }

            a.w = mul_sub(a.w, axial_impulse, g_a);
            b.w = mul_add(b.w, axial_impulse, g_b);
        }

        if !p.fixed_rotation {
            let (bias, ms, is) = if use_bias {
                let s = p.softness;
                (
                    Vec2::new(s.bias_rate * rel_q.v.x, s.bias_rate * rel_q.v.y),
                    s.mass_scale,
                    s.impulse_scale,
                )
            } else {
                (Vec2::new(0.0, 0.0), 1.0, 0.0)
            };

            self.perp_axis_x = perp_axis(quat_a, rel_q, Vec3::X);
            self.perp_axis_y = perp_axis(quat_a, rel_q, Vec3::Y);
            let (px, py) = (self.perp_axis_x, self.perp_axis_y);

            let inv_sum = p.inv_i_a.add_m(p.inv_i_b);
            let kxx = px.dot(inv_sum.mul_v(px));
            let kyy = py.dot(inv_sum.mul_v(py));
            let kxy = px.dot(inv_sum.mul_v(py));
            let k = Matrix2 {
                cx: Vec2::new(kxx, kxy),
                cy: Vec2::new(kxy, kyy),
            };
            let w_rel = b.w - a.w;
            let cdot = Vec2::new(w_rel.dot(px), w_rel.dot(py));
            let sol = solve2(k, Vec2::new(cdot.x + bias.x, cdot.y + bias.y));
            let old = self.perp_impulse;
            let delta = Vec2::new(-ms * sol.x - is * old.x, -ms * sol.y - is * old.y);
            self.perp_impulse = Vec2::new(old.x + delta.x, old.y + delta.y);

            let ang = px.scale(delta.x) + py.scale(delta.y);
            a.w -= p.inv_i_a.mul_v(ang);
            b.w += p.inv_i_b.mul_v(ang);
        }

        {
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
            let impulse = sol.scale(-ms) - self.linear_impulse.scale(is);
            self.linear_impulse += impulse;
            apply_point_impulse(p, a, b, r_a, r_b, impulse);
        }
    }

    /// The constraint torque (Box3D's `b3GetRevoluteJointTorque`).
    pub(crate) fn torque(&self, inv_h: f32) -> Vec3 {
        self.angular_impulse().scale(inv_h)
    }

    /// The current hinge angle of frame B relative to frame A, in radians.
    pub(crate) fn angle(
        p_frame_a: crate::linalg::Quaternion,
        p_frame_b: crate::linalg::Quaternion,
        math: &dyn crate::DetMath,
    ) -> f32 {
        let rel = p_frame_a.inv_mul(p_frame_b);
        unwind_angle(twist_angle(rel, math))
    }
}
