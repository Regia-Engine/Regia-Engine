// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Constraints/GearConstraint.h and GearConstraint.cpp, MIT licence.
//! The gear joint: couples rotation of two bodies about their local X axes by a gear ratio.

use super::part::{GearPart, quat_from_basis, substep_prep, swing_twist_x, twist_angle_x, unwrap_near};
use super::{JointContext, JointDef, JointError, Prep, saved_fields};
use crate::linalg::{Quaternion, TINY_SQ, Transform, Vec3};
use crate::solver::BodyState;

/// A gear joint definition (Jolt's `GearConstraintSettings`).
///
/// Couples rotation of body A about `base.local_frame_a`'s X axis with rotation of body B about
/// `base.local_frame_b`'s X axis according to:
/// `w_a · axis_a + ratio * (w_b · axis_b) = 0`.
///
/// A positive `ratio` drives body B in the opposite direction to body A (meshing external gears);
/// a negative `ratio` drives them in the same direction. For meshing external gears with tooth
/// counts `teeth_a` and `teeth_b`, `ratio = teeth_b as f32 / teeth_a as f32`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GearJointDef {
    /// Shared joint settings (`local_frame_a` X = body A hinge axis, `local_frame_b` X = body B hinge axis).
    pub base: JointDef,
    /// Gear ratio `w_a = -ratio * w_b` (finite, non-zero).
    pub ratio: f32,
}

impl Default for GearJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            ratio: 1.0,
        }
    }
}

impl GearJointDef {
    /// Build a gear joint definition from body-local hinge axes and an explicit `ratio`.
    ///
    /// # Errors
    ///
    /// Returns [`JointError::InvalidDef`] if either axis is zero/non-finite or `ratio` is zero/non-finite.
    pub fn from_axes(axis_a: Vec3, axis_b: Vec3, ratio: f32) -> Result<Self, JointError> {
        let q_a = frame_from_x_axis(axis_a)?;
        let q_b = frame_from_x_axis(axis_b)?;
        if !ratio.is_finite() || ratio.abs() <= TINY_SQ {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            base: JointDef {
                local_frame_a: Transform::new(Vec3::ZERO, q_a),
                local_frame_b: Transform::new(Vec3::ZERO, q_b),
                ..JointDef::default()
            },
            ratio,
        })
    }

    /// Build a gear joint definition from body-local hinge axes and gear tooth counts.
    ///
    /// Sets `ratio = teeth_b as f32 / teeth_a as f32` so equal pitch arcs travel in opposite
    /// directions (`teeth_a * theta_a + teeth_b * theta_b = 0`).
    ///
    /// # Errors
    ///
    /// Returns [`JointError::InvalidDef`] if either axis is invalid or either tooth count is zero.
    pub fn from_teeth(axis_a: Vec3, axis_b: Vec3, teeth_a: u32, teeth_b: u32) -> Result<Self, JointError> {
        if teeth_a == 0 || teeth_b == 0 {
            return Err(JointError::InvalidDef);
        }
        Self::from_axes(axis_a, axis_b, teeth_b as f32 / teeth_a as f32)
    }
}

/// Build a unit quaternion whose X axis aligns with `axis`.
pub(crate) fn frame_from_x_axis(axis: Vec3) -> Result<Quaternion, JointError> {
    if !axis.is_finite() {
        return Err(JointError::InvalidDef);
    }
    let (len, x) = axis.length_and_normalize();
    if len <= 1.0e-6 {
        return Err(JointError::InvalidDef);
    }
    let y = x.perp();
    let z = x.cross(y);
    Ok(quat_from_basis(x, y, z))
}

/// The gear joint's settings, accumulated impulse and incremental phase tracker.
#[derive(Clone, Debug, Default)]
pub(crate) struct GearJoint {
    pub ratio: f32,
    pub part: GearPart,
    pub initialized: bool,
    pub prev_q_a: Quaternion,
    pub prev_q_b: Quaternion,
    /// Accumulated incremental phase error `sum(dtheta_a + ratio * dtheta_b)` kept near zero.
    pub phase_error: f32,
    /// Angle body A turned since the start of the step, followed through its substeps.
    pub sub_a: f32,
    /// Angle body B turned since the start of the step, followed through its substeps.
    pub sub_b: f32,
    /// Last substep's world hinge axis on body A (used for torque reaction reporting).
    pub last_axis_a: Vec3,
}

saved_fields!(GearJoint {
    ratio,
    part,
    initialized,
    prev_q_a,
    prev_q_b,
    phase_error,
    sub_a,
    sub_b,
    last_axis_a,
});

impl GearJoint {
    /// Validate and construct from [`GearJointDef`].
    pub(crate) fn from_def(def: &GearJointDef) -> Result<Self, JointError> {
        if !def.ratio.is_finite() || def.ratio.abs() <= TINY_SQ {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            ratio: def.ratio,
            part: GearPart::default(),
            initialized: false,
            prev_q_a: Quaternion::IDENTITY,
            prev_q_b: Quaternion::IDENTITY,
            phase_error: 0.0,
            sub_a: 0.0,
            sub_b: 0.0,
            last_axis_a: Vec3::X,
        })
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        if !self.initialized {
            self.prev_q_a = p.frame_a.q;
            self.prev_q_b = p.frame_b.q;
            self.phase_error = 0.0;
            self.initialized = true;
        } else {
            let dq_a = self.prev_q_a.inv_mul(p.frame_a.q);
            let dq_b = self.prev_q_b.inv_mul(p.frame_b.q);
            let dtheta_a = unwrap_near(twist_angle_x(swing_twist_x(dq_a).1, ctx.math), self.sub_a);
            let dtheta_b = unwrap_near(twist_angle_x(swing_twist_x(dq_b).1, ctx.math), self.sub_b);
            self.phase_error += dtheta_a + self.ratio * dtheta_b;
            self.prev_q_a = p.frame_a.q;
            self.prev_q_b = p.frame_b.q;
        }
        self.sub_a = 0.0;
        self.sub_b = 0.0;
        self.last_axis_a = p.frame_a.q.rotate(Vec3::X);
        if !ctx.enable_warm_starting || p.fixed_rotation {
            self.part.reset();
        }
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        if p.fixed_rotation {
            return;
        }
        let sp = substep_prep(p, a, b);
        let axis_a = a.dq.mul_quat(sp.frame_a.q).rotate(Vec3::X);
        let axis_b = b.dq.mul_quat(sp.frame_b.q).rotate(Vec3::X);
        self.part.warm_start(&sp, a, b, axis_a, axis_b, self.ratio);
    }

    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        if p.fixed_rotation {
            self.part.reset();
            return;
        }
        let sp = substep_prep(p, a, b);
        let q_a = a.dq.mul_quat(sp.frame_a.q);
        let q_b = b.dq.mul_quat(sp.frame_b.q);
        let axis_a = q_a.rotate(Vec3::X);
        let axis_b = q_b.rotate(Vec3::X);
        self.last_axis_a = axis_a;
        let twist_a = twist_angle_x(swing_twist_x(sp.frame_a.q.inv_mul(q_a)).1, ctx.math);
        let twist_b = twist_angle_x(swing_twist_x(sp.frame_b.q.inv_mul(q_b)).1, ctx.math);
        self.sub_a = unwrap_near(twist_a, self.sub_a);
        self.sub_b = unwrap_near(twist_b, self.sub_b);
        let c = self.phase_error + self.sub_a + self.ratio * self.sub_b;
        self.part
            .solve(&sp, (a, b), (axis_a, axis_b), self.ratio, c, use_bias);
    }

    /// World-space constraint torque on body A (`N*m`).
    pub(crate) fn torque(&self, inv_h: f32) -> Vec3 {
        self.last_axis_a.scale(self.part.total_lambda * inv_h)
    }

    /// Reset warm start and re-anchor incremental phase tracking.
    pub(crate) fn reset_warm_start(&mut self) {
        self.part.reset();
        self.initialized = false;
        self.phase_error = 0.0;
        self.sub_a = 0.0;
        self.sub_b = 0.0;
    }
}
