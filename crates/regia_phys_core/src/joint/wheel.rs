// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/wheel_joint.c, MIT licence.
//! The wheel joint: a suspension along frame A's x axis, a spin about frame B's z axis and optional
//! steering about frame A's x axis.

use super::{
    JointContext, JointDef, JointError, Prep, blend3, dot_quat, limit_coefficients, negate_quat, perp_axis,
    saved_fields, solve2, unwind_angle,
};
use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max};
use crate::linalg::{Mat3, Matrix2, Quaternion, TINY_SQ, Vec2, Vec3, mul_add, mul_sub};
use crate::solver::{BodyState, Softness, make_soft};

/// A wheel joint (Box3D's `b3WheelJointDef`). Frame A's x axis is the suspension axis; frame B's z
/// axis is the spin axis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelJointDef {
    /// The shared joint settings.
    pub base: JointDef,
    /// Whether the suspension spring acts.
    pub enable_suspension_spring: bool,
    /// Suspension spring stiffness, in hertz.
    pub suspension_hertz: f32,
    /// Suspension spring damping ratio (non-dimensional).
    pub suspension_damping_ratio: f32,
    /// Whether the suspension travel limits apply.
    pub enable_suspension_limit: bool,
    /// Lowest suspension travel, in meters.
    pub lower_suspension_limit: f32,
    /// Highest suspension travel, in meters.
    pub upper_suspension_limit: f32,
    /// Whether the spin motor acts.
    pub enable_spin_motor: bool,
    /// Largest spin motor torque, in newton-meters.
    pub max_spin_torque: f32,
    /// Spin motor target speed, in radians per second.
    pub spin_speed: f32,
    /// Whether the steering spring acts; when false the steering angle is held at zero.
    pub enable_steering: bool,
    /// Steering spring stiffness, in hertz.
    pub steering_hertz: f32,
    /// Steering spring damping ratio (non-dimensional).
    pub steering_damping_ratio: f32,
    /// Steering spring target angle, in radians.
    pub target_steering_angle: f32,
    /// Largest steering torque, in newton-meters.
    pub max_steering_torque: f32,
    /// Whether the steering limits apply.
    pub enable_steering_limit: bool,
    /// Lowest steering angle, in radians.
    pub lower_steering_limit: f32,
    /// Highest steering angle, in radians.
    pub upper_steering_limit: f32,
}

impl Default for WheelJointDef {
    /// Box3D's `b3DefaultWheelJointDef`: a 1 Hz suspension spring and a 1 Hz steering spring, both at
    /// damping ratio 0.7, with everything else off.
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            enable_suspension_spring: true,
            suspension_hertz: 1.0,
            suspension_damping_ratio: 0.7,
            enable_suspension_limit: false,
            lower_suspension_limit: 0.0,
            upper_suspension_limit: 0.0,
            enable_spin_motor: false,
            max_spin_torque: 0.0,
            spin_speed: 0.0,
            enable_steering: false,
            steering_hertz: 1.0,
            steering_damping_ratio: 0.7,
            target_steering_angle: 0.0,
            max_steering_torque: 0.0,
            enable_steering_limit: false,
            lower_steering_limit: 0.0,
            upper_steering_limit: 0.0,
        }
    }
}

/// The wheel joint's settings, impulses and prepared values.
#[derive(Clone, Debug, Default)]
pub(crate) struct WheelJoint {
    pub enable_suspension_spring: bool,
    pub suspension_hertz: f32,
    pub suspension_damping_ratio: f32,
    pub enable_suspension_limit: bool,
    pub lower_suspension_limit: f32,
    pub upper_suspension_limit: f32,
    pub enable_spin_motor: bool,
    pub max_spin_torque: f32,
    pub spin_speed: f32,
    pub enable_steering: bool,
    pub steering_hertz: f32,
    pub steering_damping_ratio: f32,
    pub target_steering_angle: f32,
    pub max_steering_torque: f32,
    pub enable_steering_limit: bool,
    pub lower_steering_limit: f32,
    pub upper_steering_limit: f32,

    /// Perpendicular linear impulses along frame A's y and z axes.
    pub linear_impulse: Vec2,
    /// Perpendicular angular impulses (only x is used while steering).
    pub angular_impulse: Vec2,
    pub spin_impulse: f32,
    pub suspension_spring_impulse: f32,
    pub lower_suspension_impulse: f32,
    pub upper_suspension_impulse: f32,
    pub steering_spring_impulse: f32,
    pub lower_steering_impulse: f32,
    pub upper_steering_impulse: f32,

    suspension_mass: f32,
    spin_mass: f32,
    steering_mass: f32,
    suspension_softness: Softness,
    steering_softness: Softness,
}

saved_fields!(WheelJoint {
    enable_suspension_spring,
    suspension_hertz,
    suspension_damping_ratio,
    enable_suspension_limit,
    lower_suspension_limit,
    upper_suspension_limit,
    enable_spin_motor,
    max_spin_torque,
    spin_speed,
    enable_steering,
    steering_hertz,
    steering_damping_ratio,
    target_steering_angle,
    max_steering_torque,
    enable_steering_limit,
    lower_steering_limit,
    upper_steering_limit,
    linear_impulse,
    angular_impulse,
    spin_impulse,
    suspension_spring_impulse,
    lower_suspension_impulse,
    upper_suspension_impulse,
    steering_spring_impulse,
    lower_steering_impulse,
    upper_steering_impulse,
});

/// Frame A and frame B as matrices, with frame B's quaternion on frame A's hemisphere.
fn frames(p: &Prep, a: &BodyState, b: &BodyState) -> (Quaternion, Quaternion, Mat3, Mat3) {
    let quat_a = a.dq.mul_quat(p.frame_a.q);
    let mut quat_b = b.dq.mul_quat(p.frame_b.q);
    if dot_quat(quat_a, quat_b) < 0.0 {
        quat_b = negate_quat(quat_b);
    }
    (quat_a, quat_b, quat_a.to_matrix(), quat_b.to_matrix())
}

/// The steering angle's cosine and sine, and the steering axis: the derivative of the steering
/// angle with respect to the relative rotation.
fn steering(m_a: &Mat3, m_b: &Mat3) -> (f32, f32, Vec3) {
    let cs = m_b.cz.dot(m_a.cz);
    let ss = -m_b.cz.dot(m_a.cy);
    let den = cs * cs + ss * ss;
    // At gimbal lock the steering angle is undefined and the inverse overflows.
    let den = if den > TINY_SQ { 1.0 / den } else { 0.0 };
    let axis = m_b.cz.cross(m_a.cy.scale(-cs) - m_a.cz.scale(ss)).scale(den);
    (cs, ss, axis)
}

/// Apply an angular impulse: minus on A, plus on B.
fn apply_angular(p: &Prep, w_a: &mut Vec3, w_b: &mut Vec3, impulse: Vec3) {
    *w_a -= p.inv_i_a.mul_v(impulse);
    *w_b += p.inv_i_b.mul_v(impulse);
}

/// Linear and angular velocities of both bodies while a row is being solved.
struct Vel {
    v_a: Vec3,
    w_a: Vec3,
    v_b: Vec3,
    w_b: Vec3,
}

impl Vel {
    /// Apply an impulse along the suspension axis with its two angular arms.
    fn suspension(&mut self, p: &Prep, axis: Vec3, s_a: Vec3, s_b: Vec3, impulse: f32) {
        let lin = axis.scale(impulse);
        self.v_a = mul_sub(self.v_a, p.inv_mass_a, lin);
        self.w_a -= p.inv_i_a.mul_v(s_a.scale(impulse));
        self.v_b = mul_add(self.v_b, p.inv_mass_b, lin);
        self.w_b += p.inv_i_b.mul_v(s_b.scale(impulse));
    }

    /// The suspension row's velocity: `axis · (vB - vA) + sB · wB - sA · wA`.
    fn suspension_cdot(&self, axis: Vec3, s_a: Vec3, s_b: Vec3) -> f32 {
        axis.dot(self.v_b - self.v_a) + s_b.dot(self.w_b) - s_a.dot(self.w_a)
    }
}

impl WheelJoint {
    /// Box3D's `b3CreateWheelJoint` checks.
    pub(crate) fn from_def(def: &WheelJointDef) -> Result<Self, JointError> {
        let finite = [
            def.suspension_hertz,
            def.suspension_damping_ratio,
            def.lower_suspension_limit,
            def.upper_suspension_limit,
            def.max_spin_torque,
            def.spin_speed,
            def.steering_hertz,
            def.steering_damping_ratio,
            def.target_steering_angle,
            def.max_steering_torque,
            def.lower_steering_limit,
            def.upper_steering_limit,
        ];
        let not_negative = [
            def.suspension_hertz,
            def.suspension_damping_ratio,
            def.max_spin_torque,
            def.steering_hertz,
            def.steering_damping_ratio,
            def.max_steering_torque,
        ];
        if !finite.iter().all(|x| x.is_finite())
            || not_negative.iter().any(|x| *x < 0.0)
            || def.lower_suspension_limit > def.upper_suspension_limit
            || def.lower_steering_limit > def.upper_steering_limit
        {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            enable_suspension_spring: def.enable_suspension_spring,
            suspension_hertz: def.suspension_hertz,
            suspension_damping_ratio: def.suspension_damping_ratio,
            enable_suspension_limit: def.enable_suspension_limit,
            lower_suspension_limit: def.lower_suspension_limit,
            upper_suspension_limit: def.upper_suspension_limit,
            enable_spin_motor: def.enable_spin_motor,
            max_spin_torque: def.max_spin_torque,
            spin_speed: def.spin_speed,
            enable_steering: def.enable_steering,
            steering_hertz: def.steering_hertz,
            steering_damping_ratio: def.steering_damping_ratio,
            target_steering_angle: def.target_steering_angle,
            max_steering_torque: def.max_steering_torque,
            enable_steering_limit: def.enable_steering_limit,
            lower_steering_limit: def.lower_steering_limit,
            upper_steering_limit: def.upper_steering_limit,
            ..Self::default()
        })
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        let m_a = p.frame_a.q.to_matrix();
        let m_b = p.frame_b.q.to_matrix();
        let inv_sum = p.inv_i_a.add_m(p.inv_i_b);

        let axis = m_a.cx;
        let rn_a = p.frame_a.p.cross(axis);
        let rn_b = p.frame_b.p.cross(axis);
        let k =
            p.inv_mass_a + p.inv_mass_b + rn_a.dot(p.inv_i_a.mul_v(rn_a)) + rn_b.dot(p.inv_i_b.mul_v(rn_b));
        self.suspension_mass = if k > 0.0 { 1.0 / k } else { 0.0 };

        self.suspension_softness = make_soft(self.suspension_hertz, self.suspension_damping_ratio, ctx.h);
        self.steering_softness = make_soft(self.steering_hertz, self.steering_damping_ratio, ctx.h);

        let spin_axis = m_b.cz;
        let k = spin_axis.dot(inv_sum.mul_v(spin_axis));
        self.spin_mass = if k > 0.0 { 1.0 / k } else { 0.0 };

        let (_, _, steering_axis) = steering(&m_a, &m_b);
        let k = steering_axis.dot(inv_sum.mul_v(steering_axis));
        self.steering_mass = if k > 0.0 { 1.0 / k } else { 0.0 };

        if !ctx.enable_warm_starting {
            self.linear_impulse = Vec2::new(0.0, 0.0);
            self.angular_impulse = Vec2::new(0.0, 0.0);
            self.spin_impulse = 0.0;
            self.suspension_spring_impulse = 0.0;
            self.lower_suspension_impulse = 0.0;
            self.upper_suspension_impulse = 0.0;
            self.steering_spring_impulse = 0.0;
            self.lower_steering_impulse = 0.0;
            self.upper_steering_impulse = 0.0;
        } else if p.fixed_rotation {
            self.angular_impulse = Vec2::new(0.0, 0.0);
            self.spin_impulse = 0.0;
            self.steering_spring_impulse = 0.0;
            self.lower_steering_impulse = 0.0;
            self.upper_steering_impulse = 0.0;
        }
    }

    /// The total angular impulse of the angular rows (Box3D's warm start and torque getter share it).
    fn angular_total(&self, quat_a: Quaternion, quat_b: Quaternion, m_a: &Mat3, m_b: &Mat3) -> Vec3 {
        let spin_axis = m_b.cz;
        if self.enable_steering {
            let (_, _, steering_axis) = steering(m_a, m_b);
            let perp = spin_axis.cross(m_a.cx);
            let steering_impulse =
                self.steering_spring_impulse + self.lower_steering_impulse - self.upper_steering_impulse;
            blend3(
                self.angular_impulse.x,
                perp,
                self.spin_impulse,
                spin_axis,
                steering_impulse,
                steering_axis,
            )
        } else {
            let rel_q = quat_a.inv_mul(quat_b);
            let perp_x = perp_axis(quat_a, rel_q, Vec3::X);
            let perp_y = perp_axis(quat_a, rel_q, Vec3::Y);
            blend3(
                self.angular_impulse.x,
                perp_x,
                self.angular_impulse.y,
                perp_y,
                self.spin_impulse,
                spin_axis,
            )
        }
    }

    fn suspension_impulse(&self) -> f32 {
        self.suspension_spring_impulse + self.lower_suspension_impulse - self.upper_suspension_impulse
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        let d = ((b.dp - a.dp) + p.delta_center) + (r_b - r_a);
        let (quat_a, quat_b, m_a, m_b) = frames(p, a, b);

        let arm_a = d + r_a;
        let (s_ax, s_bx) = (arm_a.cross(m_a.cx), r_b.cross(m_a.cx));
        let (s_ay, s_by) = (arm_a.cross(m_a.cy), r_b.cross(m_a.cy));
        let (s_az, s_b_z) = (arm_a.cross(m_a.cz), r_b.cross(m_a.cz));

        let susp = self.suspension_impulse();
        let (ly, lz) = (self.linear_impulse.x, self.linear_impulse.y);
        let linear = blend3(susp, m_a.cx, ly, m_a.cy, lz, m_a.cz);
        let angular_a = blend3(susp, s_ax, ly, s_ay, lz, s_az);
        let angular_b = blend3(susp, s_bx, ly, s_by, lz, s_b_z);
        let angular = self.angular_total(quat_a, quat_b, &m_a, &m_b);

        a.v = mul_sub(a.v, p.inv_mass_a, linear);
        a.w -= p.inv_i_a.mul_v(angular_a + angular);
        b.v = mul_add(b.v, p.inv_mass_b, linear);
        b.w += p.inv_i_b.mul_v(angular_b + angular);
    }

    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        let mut vel = Vel {
            v_a: a.v,
            w_a: a.w,
            v_b: b.v,
            w_b: b.w,
        };
        let fixed_rotation = p.fixed_rotation;

        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        let (quat_a, quat_b, m_a, m_b) = frames(p, a, b);
        let rel_q = quat_a.inv_mul(quat_b);
        let d = ((b.dp - a.dp) + p.delta_center) + (r_b - r_a);

        let arm_a = d + r_a;
        let (s_ax, s_bx) = (arm_a.cross(m_a.cx), r_b.cross(m_a.cx));
        let (s_ay, s_by) = (arm_a.cross(m_a.cy), r_b.cross(m_a.cy));
        let (s_az, s_b_z) = (arm_a.cross(m_a.cz), r_b.cross(m_a.cz));

        let translation = m_a.cx.dot(d);
        let (cs, ss, steering_axis) = steering(&m_a, &m_b);

        if self.enable_spin_motor && !fixed_rotation {
            let spin_axis = m_b.cz;
            let cdot = (vel.w_b - vel.w_a).dot(spin_axis) - self.spin_speed;
            let impulse = -self.spin_mass * cdot;
            let old = self.spin_impulse;
            let max = ctx.h * self.max_spin_torque;
            self.spin_impulse = det_clamp(self.spin_impulse + impulse, -max, max);
            let impulse = self.spin_impulse - old;
            apply_angular(p, &mut vel.w_a, &mut vel.w_b, spin_axis.scale(impulse));
        }

        if self.enable_suspension_spring {
            let s = self.suspension_softness;
            let bias = s.bias_rate * translation;
            let cdot = vel.suspension_cdot(m_a.cx, s_ax, s_bx);
            let impulse = -s.mass_scale * self.suspension_mass * (cdot + bias)
                - s.impulse_scale * self.suspension_spring_impulse;
            self.suspension_spring_impulse += impulse;
            vel.suspension(p, m_a.cx, s_ax, s_bx, impulse);
        }

        if self.enable_steering && !fixed_rotation {
            let steering_angle = DetMath::atan2(ctx.math, ss, cs);
            {
                let c = unwind_angle(steering_angle - self.target_steering_angle);
                let s = self.steering_softness;
                let bias = s.bias_rate * c;
                let cdot = steering_axis.dot(vel.w_b - vel.w_a);
                let old = self.steering_spring_impulse;
                let impulse = -s.mass_scale * self.steering_mass * (cdot + bias) - s.impulse_scale * old;
                let max = ctx.h * self.max_steering_torque;
                self.steering_spring_impulse = det_clamp(old + impulse, -max, max);
                let impulse = self.steering_spring_impulse - old;
                apply_angular(p, &mut vel.w_a, &mut vel.w_b, steering_axis.scale(impulse));
            }

            if self.enable_steering_limit {
                {
                    let c = steering_angle - self.lower_steering_limit;
                    let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                    let cdot = steering_axis.dot(vel.w_b - vel.w_a);
                    let old = self.lower_steering_impulse;
                    let impulse = -ms * self.steering_mass * (cdot + bias) - is * old;
                    self.lower_steering_impulse = det_max(old + impulse, 0.0);
                    let impulse = self.lower_steering_impulse - old;
                    apply_angular(p, &mut vel.w_a, &mut vel.w_b, steering_axis.scale(impulse));
                }
                {
                    let c = self.upper_steering_limit - steering_angle;
                    let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                    let cdot = steering_axis.dot(vel.w_a - vel.w_b);
                    let old = self.upper_steering_impulse;
                    let impulse = -ms * self.steering_mass * (cdot + bias) - is * old;
                    self.upper_steering_impulse = det_max(old + impulse, 0.0);
                    let impulse = self.upper_steering_impulse - old;
                    apply_angular(p, &mut vel.w_a, &mut vel.w_b, steering_axis.scale(-impulse));
                }
            }
        }

        if self.enable_suspension_limit {
            {
                let c = translation - self.lower_suspension_limit;
                let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                let cdot = vel.suspension_cdot(m_a.cx, s_ax, s_bx);
                let old = self.lower_suspension_impulse;
                let impulse = -ms * self.suspension_mass * (cdot + bias) - is * old;
                self.lower_suspension_impulse = det_max(old + impulse, 0.0);
                let impulse = self.lower_suspension_impulse - old;
                vel.suspension(p, m_a.cx, s_ax, s_bx, impulse);
            }
            {
                let c = self.upper_suspension_limit - translation;
                let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                let cdot = -vel.suspension_cdot(m_a.cx, s_ax, s_bx);
                let old = self.upper_suspension_impulse;
                let impulse = -ms * self.suspension_mass * (cdot + bias) - is * old;
                self.upper_suspension_impulse = det_max(old + impulse, 0.0);
                let impulse = self.upper_suspension_impulse - old;
                vel.suspension(p, m_a.cx, s_ax, s_bx, -impulse);
            }
        }

        if !fixed_rotation {
            let inv_sum = p.inv_i_a.add_m(p.inv_i_b);
            if self.enable_steering {
                let (bias, ms, is) = if use_bias {
                    let c = m_a.cx.dot(m_b.cz);
                    let s = p.softness;
                    (s.bias_rate * c, s.mass_scale, s.impulse_scale)
                } else {
                    (0.0, 1.0, 0.0)
                };
                let u = m_b.cz.cross(m_a.cx);
                let cdot = (vel.w_b - vel.w_a).dot(u);
                let k = u.dot(inv_sum.mul_v(u));
                let perp_mass = if k > TINY_SQ { 1.0 / k } else { 0.0 };
                let delta = -ms * perp_mass * (cdot + bias) - is * self.angular_impulse.x;
                self.angular_impulse.x += delta;
                vel.w_a = mul_sub(vel.w_a, delta, p.inv_i_a.mul_v(u));
                vel.w_b = mul_add(vel.w_b, delta, p.inv_i_b.mul_v(u));
            } else {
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
                let perp_x = perp_axis(quat_a, rel_q, Vec3::X);
                let perp_y = perp_axis(quat_a, rel_q, Vec3::Y);
                let kxx = perp_x.dot(inv_sum.mul_v(perp_x));
                let kyy = perp_y.dot(inv_sum.mul_v(perp_y));
                let kxy = perp_x.dot(inv_sum.mul_v(perp_y));
                let k = Matrix2 {
                    cx: Vec2::new(kxx, kxy),
                    cy: Vec2::new(kxy, kyy),
                };
                let w_rel = vel.w_b - vel.w_a;
                let rhs = Vec2::new(w_rel.dot(perp_x) + bias.x, w_rel.dot(perp_y) + bias.y);
                let sol = solve2(k, rhs);
                let old = self.angular_impulse;
                let delta = Vec2::new(-ms * sol.x - is * old.x, -ms * sol.y - is * old.y);
                self.angular_impulse = Vec2::new(old.x + delta.x, old.y + delta.y);
                let impulse = perp_x.scale(delta.x) + perp_y.scale(delta.y);
                apply_angular(p, &mut vel.w_a, &mut vel.w_b, impulse);
            }
        }

        {
            let (perp_y, perp_z) = (m_a.cy, m_a.cz);
            let (bias, ms, is) = if use_bias {
                let s = p.softness;
                (
                    Vec2::new(s.bias_rate * perp_y.dot(d), s.bias_rate * perp_z.dot(d)),
                    s.mass_scale,
                    s.impulse_scale,
                )
            } else {
                (Vec2::new(0.0, 0.0), 1.0, 0.0)
            };
            let v_rel = ((vel.v_b + vel.w_b.cross(r_b)) - vel.v_a) - vel.w_a.cross(r_a + d);
            let (m_sum, i_a, i_b) = (p.inv_mass_a + p.inv_mass_b, p.inv_i_a, p.inv_i_b);
            let kyy = m_sum + s_ay.dot(i_a.mul_v(s_ay)) + s_by.dot(i_b.mul_v(s_by));
            let kyz = s_ay.dot(i_a.mul_v(s_az)) + s_by.dot(i_b.mul_v(s_b_z));
            let kzz = m_sum + s_az.dot(i_a.mul_v(s_az)) + s_b_z.dot(i_b.mul_v(s_b_z));
            let k = Matrix2 {
                cx: Vec2::new(kyy, kyz),
                cy: Vec2::new(kyz, kzz),
            };
            let rhs = Vec2::new(perp_y.dot(v_rel) + bias.x, perp_z.dot(v_rel) + bias.y);
            let sol = solve2(k, rhs);
            let old = self.linear_impulse;
            let delta = Vec2::new(-ms * sol.x - is * old.x, -ms * sol.y - is * old.y);
            self.linear_impulse = Vec2::new(old.x + delta.x, old.y + delta.y);
            let linear = perp_y.scale(delta.x) + perp_z.scale(delta.y);
            vel.v_a = mul_sub(vel.v_a, p.inv_mass_a, linear);
            vel.w_a -= i_a.mul_v(s_ay.scale(delta.x) + s_az.scale(delta.y));
            vel.v_b = mul_add(vel.v_b, p.inv_mass_b, linear);
            vel.w_b += i_b.mul_v(s_by.scale(delta.x) + s_b_z.scale(delta.y));
        }

        a.v = vel.v_a;
        a.w = vel.w_a;
        b.v = vel.v_b;
        b.w = vel.w_b;
    }

    /// The linear impulse magnitude (Box3D's `b3GetWheelJointForce` before the `inv_h` scale).
    /// World-space linear impulse (`N*s`): suspension along frame A's x axis and the two
    /// side rows along its y and z axes, from the frames prepared at the start of the last step.
    pub(crate) fn linear_impulse_vec(&self, p: &Prep) -> Vec3 {
        let m_a = p.frame_a.q.to_matrix();
        let (ly, lz) = (self.linear_impulse.x, self.linear_impulse.y);
        super::blend3(self.suspension_impulse(), m_a.cx, ly, m_a.cy, lz, m_a.cz)
    }

    pub(crate) fn linear_impulse(&self) -> f32 {
        let s = self.suspension_impulse();
        crate::linalg::sqrt(
            (self.linear_impulse.x * self.linear_impulse.x + self.linear_impulse.y * self.linear_impulse.y)
                + s * s,
        )
    }

    /// The constraint torque (Box3D's `b3GetWheelJointTorque`), from the frames prepared at the start
    /// of the last step.
    pub(crate) fn torque(&self, p: &Prep, inv_h: f32) -> Vec3 {
        let quat_a = p.frame_a.q;
        let mut quat_b = p.frame_b.q;
        if dot_quat(quat_a, quat_b) < 0.0 {
            quat_b = negate_quat(quat_b);
        }
        self.angular_total(quat_a, quat_b, &quat_a.to_matrix(), &quat_b.to_matrix())
            .scale(inv_h)
    }
}
