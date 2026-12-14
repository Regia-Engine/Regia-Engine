// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Constraints/ConeConstraint.h and ConeConstraint.cpp, MIT licence.
//! The cone joint: constrains two anchor points together and limits the angle between the two
//! frames' X (twist) axes to a cone half-angle in `[0, pi]`.

use super::part::{AnglePart, PointPart, substep_prep};
use super::{JointContext, JointDef, JointError, Prep, saved_fields};
use crate::constants::PI;
use crate::det_math::DetMath;
use crate::linalg::{TINY_SQ, Vec3};
use crate::solver::BodyState;

/// A cone joint definition (Jolt's `ConeConstraintSettings`).
///
/// The origins of `base.local_frame_a` and `base.local_frame_b` are held coincident by a 3-DOF
/// point constraint, and the angle between the two frames' local X axes is bounded by
/// `half_cone_angle`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ConeJointDef {
    /// Shared joint settings (local frames, stiffness, damping, thresholds).
    pub base: JointDef,
    /// Maximum angle between the two frames' X axes, in radians (`[0, pi]`).
    pub half_cone_angle: f32,
}

impl Default for ConeJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            half_cone_angle: 0.0,
        }
    }
}

/// The cone joint's settings, warm-start impulses and persistent rotation axis.
#[derive(Clone, Debug, Default)]
pub(crate) struct ConeJoint {
    pub half_cone_angle: f32,
    pub point: PointPart,
    pub angle: AnglePart,
    /// Persisted unit world-space rotation axis (`twist_a x twist_b`) kept across steps for warm
    /// starting when the two twist axes are nearly parallel.
    pub rotation_axis: Vec3,
}

saved_fields!(ConeJoint {
    half_cone_angle,
    point,
    angle,
    rotation_axis,
});

impl ConeJoint {
    /// Validate and construct from [`ConeJointDef`].
    pub(crate) fn from_def(def: &ConeJointDef) -> Result<Self, JointError> {
        if !def.half_cone_angle.is_finite() || def.half_cone_angle < 0.0 || def.half_cone_angle > PI {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            half_cone_angle: def.half_cone_angle,
            point: PointPart::default(),
            angle: AnglePart::default(),
            rotation_axis: Vec3::ZERO,
        })
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        if self.rotation_axis.length_squared() <= TINY_SQ {
            self.rotation_axis = p.frame_a.q.rotate(Vec3::Y);
        }
        if !ctx.enable_warm_starting {
            self.point.reset();
            self.angle.reset();
        } else if p.fixed_rotation {
            self.angle.reset();
        }
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let sp = substep_prep(p, a, b);
        let r_a = a.dq.rotate(sp.frame_a.p);
        let r_b = b.dq.rotate(sp.frame_b.p);
        self.point.warm_start(&sp, a, b, r_a, r_b);
        if !sp.fixed_rotation && self.rotation_axis.length_squared() > TINY_SQ {
            self.angle.warm_start(&sp, a, b, -self.rotation_axis);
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
        let r_a = a.dq.rotate(sp.frame_a.p);
        let r_b = b.dq.rotate(sp.frame_b.p);
        let sep = ((b.dp - a.dp) + (r_b - r_a)) + sp.delta_center;
        self.point.solve(&sp, (a, b), (r_a, r_b), sep, use_bias);

        if !sp.fixed_rotation {
            let twist_a = a.dq.mul_quat(sp.frame_a.q).rotate(Vec3::X);
            let twist_b = b.dq.mul_quat(sp.frame_b.q).rotate(Vec3::X);
            let cross = twist_a.cross(twist_b);
            let sin_theta = cross.length();
            let cos_theta = twist_a.dot(twist_b);
            let theta = DetMath::atan2(ctx.math, sin_theta, cos_theta);
            if sin_theta > 1.0e-7 {
                self.rotation_axis = cross.scale(1.0 / sin_theta);
            }
            let gap = self.half_cone_angle - theta;
            self.angle
                .solve_limit(&sp, (a, b), -self.rotation_axis, gap, ctx.inv_h, use_bias);
        }
    }

    /// Linear impulse magnitude (`N*s`).
    pub(crate) fn linear_impulse(&self) -> f32 {
        self.point.total_lambda.length()
    }

    /// World-space constraint torque (`N*m`).
    pub(crate) fn torque(&self, inv_h: f32) -> Vec3 {
        (-self.rotation_axis).scale(self.angle.total_lambda * inv_h)
    }
}
