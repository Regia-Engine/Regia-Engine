// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Constraints/RackAndPinionConstraint.h and RackAndPinionConstraint.cpp, MIT licence.
//! The rack-and-pinion joint: couples rotation of body A (pinion) with translation of body B (rack).

use super::gear::frame_from_x_axis;
use super::part::{RackAndPinionPart, substep_prep, swing_twist_x, twist_angle_x, unwrap_near};
use super::{JointContext, JointDef, JointError, Prep, saved_fields};
use crate::constants::PI;
use crate::linalg::{Quaternion, TINY_SQ, Transform, Vec3};
use crate::solver::BodyState;

/// A rack-and-pinion joint definition (Jolt's `RackAndPinionConstraintSettings`).
///
/// Couples rotation of body A (the pinion) about `base.local_frame_a`'s X axis with linear
/// translation of body B (the rack) along `base.local_frame_b`'s X axis according to:
/// `w_a · hinge_axis - ratio * (v_b · slider_axis) = 0`.
///
/// `ratio` has units of radians per meter: for a rack of length `L` with `rack_teeth` teeth
/// meshing with a pinion of `pinion_teeth` teeth, `ratio = 2 * pi * rack_teeth / (L * pinion_teeth)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RackAndPinionJointDef {
    /// Shared joint settings (`local_frame_a` X = pinion hinge axis, `local_frame_b` X = rack slider axis).
    pub base: JointDef,
    /// Ratio `theta_pinion / x_rack` in radians per meter (finite, non-zero).
    pub ratio: f32,
}

impl Default for RackAndPinionJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            ratio: 1.0,
        }
    }
}

impl RackAndPinionJointDef {
    /// Build a rack-and-pinion definition from body-local axes and an explicit `ratio` (rad/m).
    ///
    /// # Errors
    ///
    /// Returns [`JointError::InvalidDef`] if either axis is invalid or `ratio` is zero/non-finite.
    pub fn from_axes(hinge_axis: Vec3, slider_axis: Vec3, ratio: f32) -> Result<Self, JointError> {
        let q_a = frame_from_x_axis(hinge_axis)?;
        let q_b = frame_from_x_axis(slider_axis)?;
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

    /// Build a rack-and-pinion definition from tooth counts and rack length (meters).
    ///
    /// Sets `ratio = 2 * pi * rack_teeth / (rack_length * pinion_teeth)`.
    ///
    /// # Errors
    ///
    /// Returns [`JointError::InvalidDef`] if either axis is invalid, a tooth count is zero, or
    /// `rack_length` is non-positive/non-finite.
    pub fn from_teeth(
        hinge_axis: Vec3,
        slider_axis: Vec3,
        rack_teeth: u32,
        pinion_teeth: u32,
        rack_length: f32,
    ) -> Result<Self, JointError> {
        if rack_teeth == 0 || pinion_teeth == 0 || !rack_length.is_finite() || rack_length <= TINY_SQ {
            return Err(JointError::InvalidDef);
        }
        let ratio = (2.0 * PI * rack_teeth as f32) / (rack_length * pinion_teeth as f32);
        Self::from_axes(hinge_axis, slider_axis, ratio)
    }
}

/// The rack-and-pinion joint's settings, accumulated impulse and incremental phase tracker.
#[derive(Clone, Debug, Default)]
pub(crate) struct RackAndPinionJoint {
    pub ratio: f32,
    pub part: RackAndPinionPart,
    pub initialized: bool,
    pub prev_q_a: Quaternion,
    pub prev_center_b: Vec3,
    /// Accumulated incremental phase error `sum(dtheta_a - ratio * dx_b)` kept near zero.
    pub phase_error: f32,
    /// Last substep's world pinion hinge axis (for torque reaction reporting).
    pub last_hinge_axis: Vec3,
    /// Angle body A turned since the start of the step, followed through its substeps.
    pub sub_a: f32,
    /// Last substep's world rack slider axis (for linear force reaction reporting).
    pub last_slider_axis: Vec3,
}

saved_fields!(RackAndPinionJoint {
    ratio,
    part,
    initialized,
    prev_q_a,
    prev_center_b,
    phase_error,
    last_hinge_axis,
    sub_a,
    last_slider_axis,
});

impl RackAndPinionJoint {
    /// Validate and construct from [`RackAndPinionJointDef`].
    pub(crate) fn from_def(def: &RackAndPinionJointDef) -> Result<Self, JointError> {
        if !def.ratio.is_finite() || def.ratio.abs() <= TINY_SQ {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            ratio: def.ratio,
            part: RackAndPinionPart::default(),
            initialized: false,
            prev_q_a: Quaternion::IDENTITY,
            prev_center_b: Vec3::ZERO,
            phase_error: 0.0,
            sub_a: 0.0,
            last_hinge_axis: Vec3::X,
            last_slider_axis: Vec3::X,
        })
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        let slider_axis = p.frame_b.q.rotate(Vec3::X);
        if !self.initialized {
            self.prev_q_a = p.frame_a.q;
            self.prev_center_b = p.center_b;
            self.phase_error = 0.0;
            self.initialized = true;
        } else {
            let dq_a = self.prev_q_a.inv_mul(p.frame_a.q);
            let dtheta_a = unwrap_near(twist_angle_x(swing_twist_x(dq_a).1, ctx.math), self.sub_a);
            let dx_b = (p.center_b - self.prev_center_b).dot(slider_axis);
            self.phase_error += dtheta_a - self.ratio * dx_b;
            self.prev_q_a = p.frame_a.q;
            self.prev_center_b = p.center_b;
        }
        self.sub_a = 0.0;
        self.last_hinge_axis = p.frame_a.q.rotate(Vec3::X);
        self.last_slider_axis = slider_axis;
        if !ctx.enable_warm_starting {
            self.part.reset();
        }
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let sp = substep_prep(p, a, b);
        let hinge_axis = a.dq.mul_quat(sp.frame_a.q).rotate(Vec3::X);
        let slider_axis = b.dq.mul_quat(sp.frame_b.q).rotate(Vec3::X);
        self.part
            .warm_start(&sp, a, b, hinge_axis, slider_axis, self.ratio);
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
        let q_a = a.dq.mul_quat(sp.frame_a.q);
        let q_b = b.dq.mul_quat(sp.frame_b.q);
        let hinge_axis = q_a.rotate(Vec3::X);
        let slider_axis = q_b.rotate(Vec3::X);
        self.last_hinge_axis = hinge_axis;
        self.last_slider_axis = slider_axis;
        let twist_a = twist_angle_x(swing_twist_x(sp.frame_a.q.inv_mul(q_a)).1, ctx.math);
        self.sub_a = unwrap_near(twist_a, self.sub_a);
        let sub_x = b.dp.dot(slider_axis);
        let c = self.phase_error + self.sub_a - self.ratio * sub_x;
        self.part
            .solve(&sp, (a, b), (hinge_axis, slider_axis), self.ratio, c, use_bias);
    }

    /// World-space linear impulse applied to body B (`N*s`).
    pub(crate) fn linear_impulse_vec(&self) -> Vec3 {
        self.last_slider_axis.scale(-self.part.total_lambda * self.ratio)
    }

    /// Linear impulse magnitude (`N*s`).
    pub(crate) fn linear_impulse(&self) -> f32 {
        (self.part.total_lambda * self.ratio).abs()
    }

    /// World-space constraint torque on body A (`N*m`).
    pub(crate) fn torque(&self, inv_h: f32) -> Vec3 {
        self.last_hinge_axis.scale(self.part.total_lambda * inv_h)
    }

    /// Reset warm start and re-anchor incremental phase tracking.
    pub(crate) fn reset_warm_start(&mut self) {
        self.part.reset();
        self.initialized = false;
        self.phase_error = 0.0;
        self.sub_a = 0.0;
    }
}
