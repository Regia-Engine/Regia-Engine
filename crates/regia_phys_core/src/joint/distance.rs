// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/distance_joint.c, MIT licence.
//! The distance joint: keeps the distance between two anchor points rigid, or makes it a spring with
//! optional length limits and a motor.

use super::{JointContext, JointDef, JointError, Prep, limit_coefficients, saved_fields};
use crate::constants::{HUGE, LINEAR_SLOP};
use crate::float::{det_clamp, det_max};
use crate::linalg::Vec3;
use crate::solver::{BodyState, Softness, make_soft};

/// A distance joint (Box3D's `b3DistanceJointDef`). The anchors are the origins of the two local frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DistanceJointDef {
    /// The shared joint settings.
    pub base: JointDef,
    /// Rest length in meters, at least the linear slop.
    pub length: f32,
    /// Make the length a spring; when false the joint is rigid and the limits and motor do nothing.
    pub enable_spring: bool,
    /// Lowest spring force (tension is negative), in newtons.
    pub lower_spring_force: f32,
    /// Highest spring force (compression is positive), in newtons.
    pub upper_spring_force: f32,
    /// Spring stiffness in hertz; zero is a free length between the limits.
    pub hertz: f32,
    /// Spring damping ratio (non-dimensional).
    pub damping_ratio: f32,
    /// Whether the length limits apply.
    pub enable_limit: bool,
    /// Shortest length in meters, at least the linear slop.
    pub min_length: f32,
    /// Longest length in meters, at least `min_length`.
    pub max_length: f32,
    /// Whether the motor drives the length rate.
    pub enable_motor: bool,
    /// Largest motor force, in newtons.
    pub max_motor_force: f32,
    /// Motor target length rate, in meters per second.
    pub motor_speed: f32,
}

impl Default for DistanceJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            length: 1.0,
            enable_spring: false,
            lower_spring_force: -f32::MAX,
            upper_spring_force: f32::MAX,
            hertz: 0.0,
            damping_ratio: 0.0,
            enable_limit: false,
            min_length: 0.0,
            max_length: HUGE,
            enable_motor: false,
            max_motor_force: 0.0,
            motor_speed: 0.0,
        }
    }
}

/// The distance joint's settings, impulses and prepared values.
#[derive(Clone, Debug, Default)]
pub(crate) struct DistanceJoint {
    pub length: f32,
    pub enable_spring: bool,
    pub lower_spring_force: f32,
    pub upper_spring_force: f32,
    pub hertz: f32,
    pub damping_ratio: f32,
    pub enable_limit: bool,
    pub min_length: f32,
    pub max_length: f32,
    pub enable_motor: bool,
    pub max_motor_force: f32,
    pub motor_speed: f32,

    pub impulse: f32,
    pub lower_impulse: f32,
    pub upper_impulse: f32,
    pub motor_impulse: f32,

    axial_mass: f32,
    distance_softness: Softness,
}

saved_fields!(DistanceJoint {
    length,
    enable_spring,
    lower_spring_force,
    upper_spring_force,
    hertz,
    damping_ratio,
    enable_limit,
    min_length,
    max_length,
    enable_motor,
    max_motor_force,
    motor_speed,
    impulse,
    lower_impulse,
    upper_impulse,
    motor_impulse,
});

impl DistanceJoint {
    /// Box3D's `b3CreateDistanceJoint` checks and clamps.
    pub(crate) fn from_def(def: &DistanceJointDef) -> Result<Self, JointError> {
        let finite = [
            def.length,
            def.hertz,
            def.damping_ratio,
            def.min_length,
            def.max_length,
            def.max_motor_force,
            def.motor_speed,
            def.lower_spring_force,
            def.upper_spring_force,
        ];
        if !finite.iter().all(|x| x.is_finite())
            || def.length <= 0.0
            || def.hertz < 0.0
            || def.damping_ratio < 0.0
            || def.max_motor_force < 0.0
            || def.lower_spring_force > def.upper_spring_force
        {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            length: det_max(def.length, LINEAR_SLOP),
            enable_spring: def.enable_spring,
            lower_spring_force: def.lower_spring_force,
            upper_spring_force: def.upper_spring_force,
            hertz: def.hertz,
            damping_ratio: def.damping_ratio,
            enable_limit: def.enable_limit,
            min_length: det_max(def.min_length, LINEAR_SLOP),
            max_length: det_max(def.min_length, def.max_length),
            enable_motor: def.enable_motor,
            max_motor_force: def.max_motor_force,
            motor_speed: def.motor_speed,
            ..Self::default()
        })
    }

    /// The joint is soft when the spring is on and the limits do not pin the length.
    fn is_soft(&self) -> bool {
        self.enable_spring && (self.min_length < self.max_length || !self.enable_limit)
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        let r_a = p.frame_a.p;
        let r_b = p.frame_b.p;
        let axis = ((r_b - r_a) + p.delta_center).normalize();
        let cr_a = r_a.cross(axis);
        let cr_b = r_b.cross(axis);
        let k =
            p.inv_mass_a + p.inv_mass_b + cr_a.dot(p.inv_i_a.mul_v(cr_a)) + cr_b.dot(p.inv_i_b.mul_v(cr_b));
        self.axial_mass = if k > 0.0 { 1.0 / k } else { 0.0 };
        self.distance_softness = make_soft(self.hertz, self.damping_ratio, ctx.h);

        if !ctx.enable_warm_starting {
            self.impulse = 0.0;
            self.lower_impulse = 0.0;
            self.upper_impulse = 0.0;
            self.motor_impulse = 0.0;
        } else {
            let soft = self.is_soft();
            if soft && (self.hertz.is_nan() || self.hertz <= 0.0) {
                self.impulse = 0.0;
            }
            if !soft || !self.enable_limit {
                self.lower_impulse = 0.0;
                self.upper_impulse = 0.0;
            }
            if !soft || !self.enable_motor {
                self.motor_impulse = 0.0;
            }
        }
    }

    /// Current anchors and separation.
    fn geometry(p: &Prep, a: &BodyState, b: &BodyState) -> (Vec3, Vec3, Vec3) {
        let r_a = a.dq.rotate(p.frame_a.p);
        let r_b = b.dq.rotate(p.frame_b.p);
        let ds = (b.dp - a.dp) + (r_b - r_a);
        (r_a, r_b, p.delta_center + ds)
    }

    fn apply(p: &Prep, a: &mut BodyState, b: &mut BodyState, r_a: Vec3, r_b: Vec3, impulse: Vec3) {
        super::apply_point_impulse(p, a, b, r_a, r_b, impulse);
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let (r_a, r_b, separation) = Self::geometry(p, a, b);
        let axis = separation.normalize();
        let axial = self.impulse + self.lower_impulse - self.upper_impulse + self.motor_impulse;
        Self::apply(p, a, b, r_a, r_b, axis.scale(axial));
    }

    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        let (r_a, r_b, separation) = Self::geometry(p, a, b);
        let length = separation.length();
        let axis = separation.normalize();
        let rel_v = |a: &BodyState, b: &BodyState| (b.v - a.v) + (b.w.cross(r_b) - a.w.cross(r_a));

        if self.is_soft() {
            if self.hertz > 0.0 {
                let cdot = axis.dot(rel_v(a, b));
                let c = length - self.length;
                let s = self.distance_softness;
                let bias = s.bias_rate * c;
                let m = s.mass_scale * self.axial_mass;
                let old = self.impulse;
                let impulse = -m * (cdot + bias) - s.impulse_scale * old;
                let h = ctx.h;
                self.impulse = det_clamp(
                    self.impulse + impulse,
                    self.lower_spring_force * h,
                    self.upper_spring_force * h,
                );
                let impulse = self.impulse - old;
                Self::apply(p, a, b, r_a, r_b, axis.scale(impulse));
            }

            if self.enable_limit {
                {
                    let cdot = axis.dot(rel_v(a, b));
                    let c = length - self.min_length;
                    let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                    let impulse = -ms * self.axial_mass * (cdot + bias) - is * self.lower_impulse;
                    let new = det_max(0.0, self.lower_impulse + impulse);
                    let impulse = new - self.lower_impulse;
                    self.lower_impulse = new;
                    Self::apply(p, a, b, r_a, r_b, axis.scale(impulse));
                }
                {
                    let vr = (a.v - b.v) + (a.w.cross(r_a) - b.w.cross(r_b));
                    let cdot = axis.dot(vr);
                    let c = self.max_length - length;
                    let (bias, ms, is) = limit_coefficients(c, use_bias, p.softness, ctx.inv_h);
                    let impulse = -ms * self.axial_mass * (cdot + bias) - is * self.upper_impulse;
                    let new = det_max(0.0, self.upper_impulse + impulse);
                    let impulse = new - self.upper_impulse;
                    self.upper_impulse = new;
                    Self::apply(p, a, b, r_a, r_b, axis.scale(-impulse));
                }
            }

            if self.enable_motor {
                let cdot = axis.dot(rel_v(a, b));
                let impulse = self.axial_mass * (self.motor_speed - cdot);
                let old = self.motor_impulse;
                let max = ctx.h * self.max_motor_force;
                self.motor_impulse = det_clamp(self.motor_impulse + impulse, -max, max);
                let impulse = self.motor_impulse - old;
                Self::apply(p, a, b, r_a, r_b, axis.scale(impulse));
            }
        } else {
            let cdot = axis.dot(rel_v(a, b));
            let c = length - self.length;
            let (bias, ms, is) = if use_bias {
                let s = p.softness;
                (s.bias_rate * c, s.mass_scale, s.impulse_scale)
            } else {
                (0.0, 1.0, 0.0)
            };
            let impulse = -ms * self.axial_mass * (cdot + bias) - is * self.impulse;
            self.impulse += impulse;
            Self::apply(p, a, b, r_a, r_b, axis.scale(impulse));
        }
    }

    /// The axial impulse magnitude (Box3D's `b3GetDistanceJointForce` before the `inv_h` scale).
    pub(crate) fn linear_impulse(&self) -> f32 {
        self.axial_impulse().abs()
    }

    /// Signed impulse along the anchor-to-anchor axis (`N*s`), positive pushing the anchors apart.
    pub(crate) fn axial_impulse(&self) -> f32 {
        self.impulse + self.lower_impulse - self.upper_impulse + self.motor_impulse
    }
}
