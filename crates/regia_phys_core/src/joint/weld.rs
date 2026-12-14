// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/weld_joint.c, MIT licence.
//! The weld joint: holds two bodies at a fixed relative pose, rigidly or through linear and angular
//! springs.

use super::{
    JointDef, JointError, Prep, delta_quat_to_rotation, dot_quat, negate_quat, saved_fields,
    solve_point_constraint,
};
use crate::linalg::{Mat3, Quaternion, Vec3, mul_add, mul_sub};
use crate::solver::{BodyState, Softness, make_soft};

/// A weld joint (Box3D's `b3WeldJointDef`): keeps frame B on frame A.
///
/// The approximate solver in Box3D cannot hold many bodies together rigidly. A chain or beam of welded
/// bodies sags and stretches under load because each joint is soft and the solver iterates. When the
/// parts must stay rigid, make one body with several shapes instead of welding several bodies.
///
/// A zero `linear_hertz` or `angular_hertz` uses the joint's `constraint_hertz` softness for that half;
/// a positive value makes that half a spring of that stiffness.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WeldJointDef {
    /// The shared joint settings.
    pub base: JointDef,
    /// Linear spring stiffness in hertz; zero is as stiff as the joint's hard rows.
    pub linear_hertz: f32,
    /// Angular spring stiffness in hertz; zero is as stiff as the joint's hard rows.
    pub angular_hertz: f32,
    /// Linear spring damping ratio (non-dimensional).
    pub linear_damping_ratio: f32,
    /// Angular spring damping ratio (non-dimensional).
    pub angular_damping_ratio: f32,
}

impl Default for WeldJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            linear_hertz: 0.0,
            angular_hertz: 0.0,
            linear_damping_ratio: 0.0,
            angular_damping_ratio: 0.0,
        }
    }
}

/// The weld joint's settings, impulses and prepared values.
#[derive(Clone, Debug, Default)]
pub(crate) struct WeldJoint {
    pub linear_hertz: f32,
    pub linear_damping_ratio: f32,
    pub angular_hertz: f32,
    pub angular_damping_ratio: f32,

    pub linear_impulse: Vec3,
    pub angular_impulse: Vec3,

    linear_spring: Softness,
    angular_spring: Softness,
    angular_mass: Mat3,
}

saved_fields!(WeldJoint {
    linear_hertz,
    linear_damping_ratio,
    angular_hertz,
    angular_damping_ratio,
    linear_impulse,
    angular_impulse,
});

impl WeldJoint {
    /// Box3D's `b3CreateWeldJoint` settings.
    pub(crate) fn from_def(def: &WeldJointDef) -> Result<Self, JointError> {
        let values = [
            def.linear_hertz,
            def.angular_hertz,
            def.linear_damping_ratio,
            def.angular_damping_ratio,
        ];
        if !values.iter().all(|x| x.is_finite() && *x >= 0.0) {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            linear_hertz: def.linear_hertz,
            linear_damping_ratio: def.linear_damping_ratio,
            angular_hertz: def.angular_hertz,
            angular_damping_ratio: def.angular_damping_ratio,
            ..Self::default()
        })
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &super::JointContext<'_>) {
        self.angular_mass = p.inv_i_a.add_m(p.inv_i_b).inverse();
        self.linear_spring = if self.linear_hertz == 0.0 {
            p.softness
        } else {
            make_soft(self.linear_hertz, self.linear_damping_ratio, ctx.h)
        };
        self.angular_spring = if self.angular_hertz == 0.0 {
            p.softness
        } else {
            make_soft(self.angular_hertz, self.angular_damping_ratio, ctx.h)
        };

        if !ctx.enable_warm_starting {
            self.linear_impulse = Vec3::ZERO;
            self.angular_impulse = Vec3::ZERO;
        } else if p.fixed_rotation {
            self.angular_impulse = Vec3::ZERO;
        }
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        let (lin, ang) = (self.linear_impulse, self.angular_impulse);
        a.v = mul_sub(a.v, p.inv_mass_a, lin);
        a.w -= p.inv_i_a.mul_v(r_a.cross(lin) + ang);
        b.v = mul_add(b.v, p.inv_mass_b, lin);
        b.w += p.inv_i_b.mul_v(r_b.cross(lin) + ang);
    }

    pub(crate) fn solve(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState, use_bias: bool) {
        let quat_a = a.dq.mul_quat(p.frame_a.q);
        let mut quat_b = b.dq.mul_quat(p.frame_b.q);
        if dot_quat(quat_a, quat_b) < 0.0 {
            quat_b = negate_quat(quat_b);
        }

        if !p.fixed_rotation {
            let (bias, ms, is) = if use_bias || self.angular_hertz > 0.0 {
                let rel_q = quat_a.inv_mul(quat_b);
                let c = -quat_a.rotate(delta_quat_to_rotation(rel_q, Quaternion::IDENTITY));
                let s = self.angular_spring;
                (c.scale(s.bias_rate), s.mass_scale, s.impulse_scale)
            } else {
                (Vec3::ZERO, 1.0, 0.0)
            };
            let cdot = b.w - a.w;
            let impulse = mul_sub(
                self.angular_mass.mul_v(cdot + bias).scale(-ms),
                is,
                self.angular_impulse,
            );
            self.angular_impulse += impulse;
            a.w -= p.inv_i_a.mul_v(impulse);
            b.w += p.inv_i_b.mul_v(impulse);
        }

        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        let (bias, ms, is) = if use_bias || self.linear_hertz > 0.0 {
            let sep = ((b.dp - a.dp) + (r_b - r_a)) + p.delta_center;
            let s = self.linear_spring;
            (sep.scale(s.bias_rate), s.mass_scale, s.impulse_scale)
        } else {
            (Vec3::ZERO, 1.0, 0.0)
        };
        let cdot = (b.v + b.w.cross(r_b)) - (a.v + a.w.cross(r_a));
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
        super::apply_point_impulse(p, a, b, r_a, r_b, impulse);
    }
}
