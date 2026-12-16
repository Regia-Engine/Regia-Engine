// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/prismatic_joint.c, MIT licence.
//! The prismatic joint: one translation along the x axis of frame A and no relative rotation, with an
//! optional spring, motor and translation limits.

use super::{
    JointContext, JointDef, JointError, Prep, blend3, delta_quat_to_rotation, limit_coefficients,
    saved_fields, solve2,
};
use crate::float::{det_clamp, det_max, det_min};
use crate::linalg::{Mat3, Matrix2, Quaternion, Vec2, Vec3, mul_add, mul_sub};
use crate::solver::{BodyState, Softness, make_soft};

/// A prismatic joint (Box3D's `b3PrismaticJointDef`). Body B slides along the x axis of frame A.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PrismaticJointDef {
    /// The shared joint settings.
    pub base: JointDef,
    /// Whether the spring drives the translation toward `target_translation`.
    pub enable_spring: bool,
    /// Spring stiffness in hertz.
    pub hertz: f32,
    /// Spring damping ratio (non-dimensional).
    pub damping_ratio: f32,
    /// Spring rest translation, in meters.
    pub target_translation: f32,
    /// Whether the translation limits apply.
    pub enable_limit: bool,
    /// Lower translation limit, in meters.
    pub lower_translation: f32,
    /// Upper translation limit, in meters.
    pub upper_translation: f32,
    /// Whether the motor drives the relative speed along the axis.
    pub enable_motor: bool,
    /// Largest motor force, in newtons.
    pub max_motor_force: f32,
    /// Motor target speed, in meters per second.
    pub motor_speed: f32,
}

impl Default for PrismaticJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            enable_spring: false,
            hertz: 0.0,
            damping_ratio: 0.0,
            target_translation: 0.0,
            enable_limit: false,
            lower_translation: 0.0,
            upper_translation: 0.0,
            enable_motor: false,
            max_motor_force: 0.0,
            motor_speed: 0.0,
        }
    }
}

/// The prismatic joint's settings, impulses and prepared values.
#[derive(Clone, Debug, Default)]
pub(crate) struct PrismaticJoint {
    pub enable_spring: bool,
    pub hertz: f32,
    pub damping_ratio: f32,
    pub target_translation: f32,
    pub enable_limit: bool,
    pub lower_translation: f32,
    pub upper_translation: f32,
    pub enable_motor: bool,
    pub max_motor_force: f32,
    pub motor_speed: f32,

    pub perp_impulse: Vec2,
    pub angular_impulse: Vec3,
    pub spring_impulse: f32,
    pub motor_impulse: f32,
    pub lower_impulse: f32,
    pub upper_impulse: f32,

    joint_axis: Vec3,
    perp_axis_y: Vec3,
    perp_axis_z: Vec3,
    rotation_mass: Mat3,
    spring_softness: Softness,
}

saved_fields!(PrismaticJoint {
    enable_spring,
    hertz,
    damping_ratio,
    target_translation,
    enable_limit,
    lower_translation,
    upper_translation,
    enable_motor,
    max_motor_force,
    motor_speed,
    perp_impulse,
    angular_impulse,
    spring_impulse,
    motor_impulse,
    lower_impulse,
    upper_impulse,
});

/// The anchors, separation and rotated axes of one solve or warm start.
struct Geometry {
    r_a: Vec3,
    r_b: Vec3,
    d: Vec3,
    axis: Vec3,
    perp_y: Vec3,
    perp_z: Vec3,
}

impl PrismaticJoint {
    /// Box3D's `b3CreatePrismaticJoint` settings.
    pub(crate) fn from_def(def: &PrismaticJointDef) -> Result<Self, JointError> {
        let finite = [
            def.hertz,
            def.damping_ratio,
            def.target_translation,
            def.lower_translation,
            def.upper_translation,
            def.motor_speed,
        ];
        if !finite.iter().all(|x| x.is_finite())
            || def.hertz < 0.0
            || def.damping_ratio < 0.0
            || def.max_motor_force.is_nan()
            || def.max_motor_force < 0.0
        {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            enable_spring: def.enable_spring,
            hertz: def.hertz,
            damping_ratio: def.damping_ratio,
            target_translation: def.target_translation,
            enable_limit: def.enable_limit,
            lower_translation: det_min(def.lower_translation, def.upper_translation),
            upper_translation: det_max(def.lower_translation, def.upper_translation),
            enable_motor: def.enable_motor,
            max_motor_force: def.max_motor_force,
            motor_speed: def.motor_speed,
            ..Self::default()
        })
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        self.rotation_mass = p.inv_i_a.add_m(p.inv_i_b).inverse();
        let m = p.frame_a.q.to_matrix();
        self.joint_axis = m.cx;
        self.perp_axis_y = m.cy;
        self.perp_axis_z = m.cz;
        self.spring_softness = make_soft(self.hertz, self.damping_ratio, ctx.h);

        if !ctx.enable_warm_starting {
            self.perp_impulse = Vec2::new(0.0, 0.0);
            self.angular_impulse = Vec3::ZERO;
            self.motor_impulse = 0.0;
            self.spring_impulse = 0.0;
            self.lower_impulse = 0.0;
            self.upper_impulse = 0.0;
        } else if p.fixed_rotation {
            self.angular_impulse = Vec3::ZERO;
        }
    }

    fn geometry(&self, p: &Prep, a: &BodyState, b: &BodyState) -> Geometry {
        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        Geometry {
            r_a,
            r_b,
            d: ((b.dp - a.dp) + p.delta_center) + (r_b - r_a),
            axis: a.dq.rotate(self.joint_axis),
            perp_y: a.dq.rotate(self.perp_axis_y),
            perp_z: a.dq.rotate(self.perp_axis_z),
        }
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let g = self.geometry(p, a, b);
        let ra_d = g.r_a + g.d;
        let s_ax = ra_d.cross(g.axis);
        let s_bx = g.r_b.cross(g.axis);
        let s_ay = ra_d.cross(g.perp_y);
        let s_by = g.r_b.cross(g.perp_y);
        let s_az = ra_d.cross(g.perp_z);
        let s_b_z = g.r_b.cross(g.perp_z);

        let axial = self.spring_impulse + self.motor_impulse + self.lower_impulse - self.upper_impulse;
        let (px, py) = (self.perp_impulse.x, self.perp_impulse.y);
        let impulse = blend3(axial, g.axis, px, g.perp_y, py, g.perp_z);
        let l_a = blend3(axial, s_ax, px, s_ay, py, s_az) + self.angular_impulse;
        let l_b = blend3(axial, s_bx, px, s_by, py, s_b_z) + self.angular_impulse;

        a.v = mul_sub(a.v, p.inv_mass_a, impulse);
        a.w -= p.inv_i_a.mul_v(l_a);
        b.v = mul_add(b.v, p.inv_mass_b, impulse);
        b.w += p.inv_i_b.mul_v(l_b);
    }

    /// Apply an axial impulse with its angular arms.
    fn apply_axial(
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        axis: Vec3,
        s_ax: Vec3,
        s_bx: Vec3,
        impulse: f32,
    ) {
        let lin = axis.scale(impulse);
        a.v = mul_sub(a.v, p.inv_mass_a, lin);
        a.w -= p.inv_i_a.mul_v(s_ax.scale(impulse));
        b.v = mul_add(b.v, p.inv_mass_b, lin);
        b.w += p.inv_i_b.mul_v(s_bx.scale(impulse));
    }

    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        let g = self.geometry(p, a, b);
        let ra_d = g.r_a + g.d;
        let axis = g.axis;
        let translation = g.d.dot(axis);
        let s_ax = ra_d.cross(axis);
        let s_bx = g.r_b.cross(axis);
        let ka =
            p.inv_mass_a + p.inv_mass_b + s_ax.dot(p.inv_i_a.mul_v(s_ax)) + s_bx.dot(p.inv_i_b.mul_v(s_bx));
        let axial_mass = if ka > 0.0 { 1.0 / ka } else { 0.0 };

        let v_rel = |a: &BodyState, b: &BodyState| ((b.v + b.w.cross(g.r_b)) - a.v) - a.w.cross(ra_d);

        if self.enable_spring {
            let c = translation - self.target_translation;
            let s = self.spring_softness;
            let cdot = v_rel(a, b).dot(axis);
            let impulse =
                -s.mass_scale * axial_mass * (cdot + s.bias_rate * c) - s.impulse_scale * self.spring_impulse;
            self.spring_impulse += impulse;
            Self::apply_axial(p, a, b, axis, s_ax, s_bx, impulse);
        }

        if self.enable_motor {
            let cdot = v_rel(a, b).dot(axis) - self.motor_speed;
            let impulse = -axial_mass * cdot;
            let old = self.motor_impulse;
            let max = ctx.h * self.max_motor_force;
            self.motor_impulse = det_clamp(old + impulse, -max, max);
            let impulse = self.motor_impulse - old;
            Self::apply_axial(p, a, b, axis, s_ax, s_bx, impulse);
        }

        if self.enable_limit {
            let speculative = 0.25 * (self.upper_translation - self.lower_translation);
            {
                let c = translation - self.lower_translation;
                if c < speculative {
                    let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                    let old = self.lower_impulse;
                    let cdot = v_rel(a, b).dot(axis);
                    let impulse = -ms * axial_mass * (cdot + bias) - is * old;
                    self.lower_impulse = det_max(old + impulse, 0.0);
                    let impulse = self.lower_impulse - old;
                    Self::apply_axial(p, a, b, axis, s_ax, s_bx, impulse);
                } else {
                    self.lower_impulse = 0.0;
                }
            }
            {
                let c = self.upper_translation - translation;
                if c < speculative {
                    let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                    let old = self.upper_impulse;
                    let cdot = -v_rel(a, b).dot(axis);
                    let impulse = -ms * axial_mass * (cdot + bias) - is * old;
                    self.upper_impulse = det_max(old + impulse, 0.0);
                    let impulse = old - self.upper_impulse;
                    Self::apply_axial(p, a, b, axis, s_ax, s_bx, impulse);
                } else {
                    self.upper_impulse = 0.0;
                }
            }
        }

        if !p.fixed_rotation {
            let (bias, ms, is) = if use_bias {
                let quat_a = a.dq.mul_quat(p.frame_a.q);
                let quat_b = b.dq.mul_quat(p.frame_b.q);
                let rel_q = quat_a.inv_mul(quat_b);
                let dr = delta_quat_to_rotation(rel_q, Quaternion::IDENTITY);
                let c = -quat_a.rotate(dr);
                let s = p.softness;
                (c.scale(s.bias_rate), s.mass_scale, s.impulse_scale)
            } else {
                (Vec3::ZERO, 1.0, 0.0)
            };
            let cdot = b.w - a.w;
            let impulse = self.rotation_mass.mul_v(cdot + bias).scale(-ms) - self.angular_impulse.scale(is);
            self.angular_impulse += impulse;
            a.w -= p.inv_i_a.mul_v(impulse);
            b.w += p.inv_i_b.mul_v(impulse);
        }

        {
            let (perp_y, perp_z) = (g.perp_y, g.perp_z);
            let (bias, ms, is) = if use_bias {
                let s = p.softness;
                (
                    Vec2::new(s.bias_rate * perp_y.dot(g.d), s.bias_rate * perp_z.dot(g.d)),
                    s.mass_scale,
                    s.impulse_scale,
                )
            } else {
                (Vec2::new(0.0, 0.0), 1.0, 0.0)
            };
            let vr = v_rel(a, b);
            let cdot = Vec2::new(perp_y.dot(vr), perp_z.dot(vr));
            let s_ay = ra_d.cross(perp_y);
            let s_by = g.r_b.cross(perp_y);
            let s_az = ra_d.cross(perp_z);
            let s_b_z = g.r_b.cross(perp_z);
            let m = p.inv_mass_a + p.inv_mass_b;
            let kyy = m + s_ay.dot(p.inv_i_a.mul_v(s_ay)) + s_by.dot(p.inv_i_b.mul_v(s_by));
            let kyz = s_ay.dot(p.inv_i_a.mul_v(s_az)) + s_by.dot(p.inv_i_b.mul_v(s_b_z));
            let kzz = m + s_az.dot(p.inv_i_a.mul_v(s_az)) + s_b_z.dot(p.inv_i_b.mul_v(s_b_z));
            let k = Matrix2 {
                cx: Vec2::new(kyy, kyz),
                cy: Vec2::new(kyz, kzz),
            };
            let sol = solve2(k, Vec2::new(cdot.x + bias.x, cdot.y + bias.y));
            let old = self.perp_impulse;
            let delta = Vec2::new(-ms * sol.x - is * old.x, -ms * sol.y - is * old.y);
            self.perp_impulse = Vec2::new(old.x + delta.x, old.y + delta.y);

            let lin = Vec3::blend2(delta.x, perp_y, delta.y, perp_z);
            a.v = mul_sub(a.v, p.inv_mass_a, lin);
            a.w -= p.inv_i_a.mul_v(Vec3::blend2(delta.x, s_ay, delta.y, s_az));
            b.v = mul_add(b.v, p.inv_mass_b, lin);
            b.w += p.inv_i_b.mul_v(Vec3::blend2(delta.x, s_by, delta.y, s_b_z));
        }
    }

    /// The constraint force's impulse magnitude per step (Box3D's `b3GetPrismaticJointForce` length).
    /// World-space linear impulse (`N*s`): the axial rows (motor and limits) along the slide axis
    /// and the two perpendicular rows, using the axes prepared at the start of the last step.
    pub(crate) fn linear_impulse_vec(&self) -> Vec3 {
        let axial = self.motor_impulse + self.lower_impulse - self.upper_impulse;
        let perp = self.perp_axis_y.scale(self.perp_impulse.x) + self.perp_axis_z.scale(self.perp_impulse.y);
        perp + self.joint_axis.scale(axial)
    }

    pub(crate) fn linear_impulse(&self) -> f32 {
        let axial = self.motor_impulse + self.lower_impulse - self.upper_impulse;
        let (x, y) = (self.perp_impulse.x, self.perp_impulse.y);
        crate::linalg::sqrt(axial * axial + x * x + y * y)
    }

    /// The constraint torque (Box3D's `b3GetPrismaticJointTorque`).
    pub(crate) fn torque(&self, inv_h: f32) -> Vec3 {
        self.angular_impulse.scale(inv_h)
    }
}
