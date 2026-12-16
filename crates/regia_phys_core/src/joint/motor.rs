// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/motor_joint.c, MIT licence.
//! The motor joint: drives the relative velocity of body B toward target velocities and its pose
//! toward frame A through force-limited springs.

pub use super::motor_settings::{MotorSettings, MotorState, SpringMode, SpringSettings};
use super::{
    JointContext, JointDef, JointError, Prep, delta_quat_to_rotation, dot_quat, negate_quat, saved_fields,
    solve_point_constraint,
};
use crate::linalg::{Mat3, Quaternion, Vec3, mul_add, mul_sub};
use crate::solver::{BodyState, Softness, make_soft};

/// A motor joint (Box3D's `b3MotorJointDef`). Every row is off while its force or torque limit is zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MotorJointDef {
    /// The shared joint settings.
    pub base: JointDef,
    /// Target linear velocity of frame B relative to frame A, meters per second.
    pub linear_velocity: Vec3,
    /// Largest force of the velocity row, in newtons.
    pub max_velocity_force: f32,
    /// Target angular velocity of body B relative to body A, radians per second.
    pub angular_velocity: Vec3,
    /// Largest torque of the velocity row, in newton-meters.
    pub max_velocity_torque: f32,
    /// Stiffness of the spring pulling frame B's origin onto frame A's, in hertz.
    pub linear_hertz: f32,
    /// Linear spring damping ratio (non-dimensional).
    pub linear_damping_ratio: f32,
    /// Largest linear spring force, in newtons.
    pub max_spring_force: f32,
    /// Stiffness of the spring turning frame B onto frame A, in hertz.
    pub angular_hertz: f32,
    /// Angular spring damping ratio (non-dimensional).
    pub angular_damping_ratio: f32,
    /// Largest angular spring torque, in newton-meters.
    pub max_spring_torque: f32,
}

/// The motor joint's settings, impulses and prepared values.
#[derive(Clone, Debug, Default)]
pub(crate) struct MotorJoint {
    pub linear_velocity: Vec3,
    pub max_velocity_force: f32,
    pub angular_velocity: Vec3,
    pub max_velocity_torque: f32,
    pub linear_hertz: f32,
    pub linear_damping_ratio: f32,
    pub max_spring_force: f32,
    pub angular_hertz: f32,
    pub angular_damping_ratio: f32,
    pub max_spring_torque: f32,

    pub linear_velocity_impulse: Vec3,
    pub angular_velocity_impulse: Vec3,
    pub linear_spring_impulse: Vec3,
    pub angular_spring_impulse: Vec3,

    linear_spring: Softness,
    angular_spring: Softness,
    angular_mass: Mat3,
}

saved_fields!(MotorJoint {
    linear_velocity,
    max_velocity_force,
    angular_velocity,
    max_velocity_torque,
    linear_hertz,
    linear_damping_ratio,
    max_spring_force,
    angular_hertz,
    angular_damping_ratio,
    max_spring_torque,
    linear_velocity_impulse,
    angular_velocity_impulse,
    linear_spring_impulse,
    angular_spring_impulse,
});

/// Clamp an accumulated vector impulse to `max` length.
fn clamp_length(v: Vec3, max: f32) -> Vec3 {
    if v.length_squared() > max * max {
        v.normalize().scale(max)
    } else {
        v
    }
}

impl MotorJoint {
    /// Box3D's `b3CreateMotorJoint` checks.
    pub(crate) fn from_def(def: &MotorJointDef) -> Result<Self, JointError> {
        let finite = [
            def.max_velocity_force,
            def.max_velocity_torque,
            def.linear_hertz,
            def.linear_damping_ratio,
            def.max_spring_force,
            def.angular_hertz,
            def.angular_damping_ratio,
            def.max_spring_torque,
        ];
        if !finite.iter().all(|x| x.is_finite())
            || !def.linear_velocity.is_finite()
            || !def.angular_velocity.is_finite()
        {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            linear_velocity: def.linear_velocity,
            max_velocity_force: def.max_velocity_force,
            angular_velocity: def.angular_velocity,
            max_velocity_torque: def.max_velocity_torque,
            linear_hertz: def.linear_hertz,
            linear_damping_ratio: def.linear_damping_ratio,
            max_spring_force: def.max_spring_force,
            angular_hertz: def.angular_hertz,
            angular_damping_ratio: def.angular_damping_ratio,
            max_spring_torque: def.max_spring_torque,
            ..Self::default()
        })
    }

    fn linear_spring_on(&self) -> bool {
        self.max_spring_force > 0.0 && self.linear_hertz > 0.0
    }

    fn angular_spring_on(&self) -> bool {
        self.max_spring_torque > 0.0 && self.angular_hertz > 0.0
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        self.linear_spring = make_soft(self.linear_hertz, self.linear_damping_ratio, ctx.h);
        self.angular_spring = make_soft(self.angular_hertz, self.angular_damping_ratio, ctx.h);
        self.angular_mass = p.inv_i_a.add_m(p.inv_i_b).inverse();

        if !ctx.enable_warm_starting {
            self.linear_velocity_impulse = Vec3::ZERO;
            self.angular_velocity_impulse = Vec3::ZERO;
            self.linear_spring_impulse = Vec3::ZERO;
            self.angular_spring_impulse = Vec3::ZERO;
        } else {
            if !self.linear_spring_on() {
                self.linear_spring_impulse = Vec3::ZERO;
            }
            if self.max_velocity_force.is_nan() || self.max_velocity_force <= 0.0 {
                self.linear_velocity_impulse = Vec3::ZERO;
            }
            if p.fixed_rotation || !self.angular_spring_on() {
                self.angular_spring_impulse = Vec3::ZERO;
            }
            if p.fixed_rotation || self.max_velocity_torque.is_nan() || self.max_velocity_torque <= 0.0 {
                self.angular_velocity_impulse = Vec3::ZERO;
            }
        }
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        let lin = self.linear_velocity_impulse + self.linear_spring_impulse;
        let ang = self.angular_velocity_impulse + self.angular_spring_impulse;
        a.v = mul_sub(a.v, p.inv_mass_a, lin);
        a.w -= p.inv_i_a.mul_v(r_a.cross(lin) + ang);
        b.v = mul_add(b.v, p.inv_mass_b, lin);
        b.w += p.inv_i_b.mul_v(r_b.cross(lin) + ang);
    }

    pub(crate) fn solve(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState, ctx: &JointContext<'_>) {
        let quat_a = a.dq.mul_quat(p.frame_a.q);
        let mut quat_b = b.dq.mul_quat(p.frame_b.q);
        if dot_quat(quat_a, quat_b) < 0.0 {
            quat_b = negate_quat(quat_b);
        }
        let rel_q = quat_a.inv_mul(quat_b);

        if self.angular_spring_on() {
            let c = -quat_a.rotate(delta_quat_to_rotation(rel_q, Quaternion::IDENTITY));
            let s = self.angular_spring;
            let bias = c.scale(s.bias_rate);
            let cdot = b.w - a.w;
            let max = ctx.h * self.max_spring_torque;
            let old = self.angular_spring_impulse;
            let impulse = mul_sub(
                self.angular_mass.mul_v(cdot + bias).scale(-s.mass_scale),
                s.impulse_scale,
                old,
            );
            self.angular_spring_impulse = clamp_length(old + impulse, max);
            let impulse = self.angular_spring_impulse - old;
            a.w -= p.inv_i_a.mul_v(impulse);
            b.w += p.inv_i_b.mul_v(impulse);
        }

        if self.max_velocity_torque > 0.0 {
            let cdot = (b.w - a.w) - self.angular_velocity;
            let impulse = -self.angular_mass.mul_v(cdot);
            let max = ctx.h * self.max_velocity_torque;
            let old = self.angular_velocity_impulse;
            self.angular_velocity_impulse = clamp_length(old + impulse, max);
            let impulse = self.angular_velocity_impulse - old;
            a.w -= p.inv_i_a.mul_v(impulse);
            b.w += p.inv_i_b.mul_v(impulse);
        }

        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);

        if self.linear_spring_on() {
            let c = ((b.dp - a.dp) + (r_b - r_a)) + p.delta_center;
            let s = self.linear_spring;
            let bias = c.scale(s.bias_rate);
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
            let old = self.linear_spring_impulse;
            let impulse = mul_sub(sol.scale(-s.mass_scale), s.impulse_scale, old);
            let max = ctx.h * self.max_spring_force;
            self.linear_spring_impulse = clamp_length(self.linear_spring_impulse + impulse, max);
            let impulse = self.linear_spring_impulse - old;
            super::apply_point_impulse(p, a, b, r_a, r_b, impulse);
        }

        if self.max_velocity_force > 0.0 {
            let cdot = ((b.v + b.w.cross(r_b)) - (a.v + a.w.cross(r_a))) - self.linear_velocity;
            let sol =
                solve_point_constraint(p.inv_mass_a, p.inv_mass_b, p.inv_i_a, p.inv_i_b, r_a, r_b, cdot);
            let impulse = -sol;
            let old = self.linear_velocity_impulse;
            let max = ctx.h * self.max_velocity_force;
            self.linear_velocity_impulse = clamp_length(self.linear_velocity_impulse + impulse, max);
            let impulse = self.linear_velocity_impulse - old;
            super::apply_point_impulse(p, a, b, r_a, r_b, impulse);
        }
    }

    /// The linear impulse magnitude (Box3D's `b3GetMotorJointForce` before the `inv_h` scale).
    pub(crate) fn linear_impulse(&self) -> f32 {
        self.linear_impulse_vec().length()
    }

    /// World-space linear impulse (`N*s`) of the velocity and spring rows.
    pub(crate) fn linear_impulse_vec(&self) -> Vec3 {
        self.linear_velocity_impulse + self.linear_spring_impulse
    }

    /// The constraint torque (Box3D's `b3GetMotorJointTorque`).
    pub(crate) fn torque(&self, inv_h: f32) -> Vec3 {
        (self.angular_velocity_impulse + self.angular_spring_impulse).scale(inv_h)
    }
}
