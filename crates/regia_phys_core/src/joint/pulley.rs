// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Constraints/PulleyConstraint.h and PulleyConstraint.cpp, MIT licence.
//! The pulley joint: links two bodies by a rope running over two fixed world-space points.

use super::part::{DualAxisGeom, DualAxisPart, substep_prep};
use super::{JointContext, JointDef, JointError, Prep, saved_fields};
use crate::linalg::{TINY_SQ, Vec3};
use crate::solver::BodyState;

/// A pulley joint definition (Jolt's `PulleyConstraintSettings`).
///
/// Connects body A's anchor (`base.local_frame_a.p`) and body B's anchor (`base.local_frame_b.p`)
/// via a rope running over two fixed world-space pulley sheaves `fixed_point_a` and `fixed_point_b`.
/// Effective rope length `L = |anchor_a - fixed_point_a| + ratio * |anchor_b - fixed_point_b|`
/// is kept inside `[min_length, max_length]`.
///
/// Negative `min_length` or `max_length` (the default `max_length = -1.0`) is resolved from the
/// initial body poses on the first `prepare` call, matching Jolt.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PulleyJointDef {
    /// Shared joint settings (local anchors are `local_frame_a.p` and `local_frame_b.p`).
    pub base: JointDef,
    /// Fixed world-space pulley point on side A.
    pub fixed_point_a: Vec3,
    /// Fixed world-space pulley point on side B.
    pub fixed_point_b: Vec3,
    /// Mechanical advantage ratio (`> 0.0`): `L = len_a + ratio * len_b`.
    pub ratio: f32,
    /// Minimum effective rope length (`>= 0.0`, or `< 0.0` to auto-measure on first prepare).
    pub min_length: f32,
    /// Maximum effective rope length (`>= min_length`, or `< 0.0` to auto-measure on first prepare).
    pub max_length: f32,
}

impl Default for PulleyJointDef {
    fn default() -> Self {
        Self {
            base: JointDef::default(),
            fixed_point_a: Vec3::ZERO,
            fixed_point_b: Vec3::ZERO,
            ratio: 1.0,
            min_length: 0.0,
            max_length: -1.0,
        }
    }
}

/// The pulley joint's settings, resolved rope limits and accumulated impulses.
#[derive(Clone, Debug, Default)]
pub(crate) struct PulleyJoint {
    pub fixed_point_a: Vec3,
    pub fixed_point_b: Vec3,
    pub ratio: f32,
    pub min_length: f32,
    pub max_length: f32,
    pub lengths_resolved: bool,
    pub locked: DualAxisPart,
    pub upper: DualAxisPart,
    pub lower: DualAxisPart,
    /// Persisted unit rope directions for warm starting when an anchor approaches its sheave.
    pub last_n_a: Vec3,
    pub last_n_b: Vec3,
}

saved_fields!(PulleyJoint {
    fixed_point_a,
    fixed_point_b,
    ratio,
    min_length,
    max_length,
    lengths_resolved,
    locked,
    upper,
    lower,
    last_n_a,
    last_n_b,
});

impl PulleyJoint {
    /// Validate and construct from [`PulleyJointDef`].
    pub(crate) fn from_def(def: &PulleyJointDef) -> Result<Self, JointError> {
        if !def.fixed_point_a.is_finite()
            || !def.fixed_point_b.is_finite()
            || !def.ratio.is_finite()
            || def.ratio <= TINY_SQ
            || !def.min_length.is_finite()
            || !def.max_length.is_finite()
        {
            return Err(JointError::InvalidDef);
        }
        if def.min_length >= 0.0 && def.max_length >= 0.0 && def.min_length > def.max_length {
            return Err(JointError::InvalidDef);
        }
        Ok(Self {
            fixed_point_a: def.fixed_point_a,
            fixed_point_b: def.fixed_point_b,
            ratio: def.ratio,
            min_length: def.min_length,
            max_length: def.max_length,
            lengths_resolved: def.min_length >= 0.0 && def.max_length >= 0.0,
            locked: DualAxisPart::default(),
            upper: DualAxisPart::default(),
            lower: DualAxisPart::default(),
            last_n_a: Vec3::ZERO,
            last_n_b: Vec3::ZERO,
        })
    }

    /// Move the fixed points, keeping the resolved rope limits and the accumulated impulses.
    ///
    /// The rope is not measured again: a slack rope would otherwise shorten to its current span.
    pub(crate) fn set_fixed_points(&mut self, a: Vec3, b: Vec3) -> Result<(), JointError> {
        if !a.is_finite() || !b.is_finite() {
            return Err(JointError::InvalidDef);
        }
        self.fixed_point_a = a;
        self.fixed_point_b = b;
        Ok(())
    }

    fn is_fixed_length(&self) -> bool {
        (self.max_length - self.min_length).abs() <= 1.0e-6
    }

    fn geometry(&mut self, sp: &Prep, a: &BodyState, b: &BodyState) -> (DualAxisGeom, f32) {
        let r_a = a.dq.rotate(sp.frame_a.p);
        let r_b = b.dq.rotate(sp.frame_b.p);
        let p_a = sp.center_a + a.dp + r_a;
        let p_b = sp.center_b + b.dp + r_b;
        let u_a = p_a - self.fixed_point_a;
        let u_b = p_b - self.fixed_point_b;
        let (len_a, dir_a) = u_a.length_and_normalize();
        let (len_b, dir_b) = u_b.length_and_normalize();
        let n_a = if len_a > 1.0e-6 {
            self.last_n_a = dir_a;
            dir_a
        } else {
            self.last_n_a
        };
        let n_b = if len_b > 1.0e-6 {
            self.last_n_b = dir_b;
            dir_b
        } else {
            self.last_n_b
        };
        let total_len = len_a + self.ratio * len_b;
        (
            DualAxisGeom {
                r_a,
                n_a,
                r_b,
                n_b,
                ratio: self.ratio,
            },
            total_len,
        )
    }

    pub(crate) fn prepare(&mut self, p: &Prep, ctx: &JointContext<'_>) {
        if !self.lengths_resolved {
            let p_a = p.center_a + p.frame_a.p;
            let p_b = p.center_b + p.frame_b.p;
            let init_len =
                (p_a - self.fixed_point_a).length() + self.ratio * (p_b - self.fixed_point_b).length();
            if self.min_length < 0.0 {
                self.min_length = init_len;
            }
            if self.max_length < 0.0 {
                self.max_length = init_len;
            }
            if self.min_length > self.max_length {
                self.min_length = self.max_length;
            }
            self.lengths_resolved = true;
        }
        if !ctx.enable_warm_starting {
            self.reset_warm_start();
        }
    }

    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        let sp = substep_prep(p, a, b);
        let (geom, _) = self.geometry(&sp, a, b);
        if self.is_fixed_length() {
            self.locked.warm_start(&sp, a, b, geom);
        } else {
            self.upper.warm_start(&sp, a, b, geom);
            if self.min_length > 0.0 {
                self.lower.warm_start(&sp, a, b, geom);
            }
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
        let (geom, total_len) = self.geometry(&sp, a, b);
        if self.is_fixed_length() {
            let c = total_len - self.max_length;
            self.locked.solve_locked(&sp, a, b, geom, c, use_bias);
            self.upper.reset();
            self.lower.reset();
        } else {
            self.locked.reset();
            let gap_upper = self.max_length - total_len;
            self.upper
                .solve_upper_limit(&sp, (a, b), geom, gap_upper, ctx.inv_h, use_bias);
            if self.min_length > 0.0 {
                let gap_lower = total_len - self.min_length;
                self.lower
                    .solve_lower_limit(&sp, (a, b), geom, gap_lower, ctx.inv_h, use_bias);
            } else {
                self.lower.reset();
            }
        }
    }

    /// Scalar rope impulse magnitude on side A (`N*s`).
    pub(crate) fn linear_impulse(&self) -> f32 {
        (self.locked.total_lambda + self.upper.total_lambda + self.lower.total_lambda).abs()
    }

    /// World-space linear impulse vector applied to body A (`N*s`).
    pub(crate) fn linear_impulse_vec(&self) -> Vec3 {
        let lambda = self.locked.total_lambda + self.upper.total_lambda + self.lower.total_lambda;
        self.last_n_a.scale(lambda)
    }

    /// Zero accumulated warm-start impulses.
    pub(crate) fn reset_warm_start(&mut self) {
        self.locked.reset();
        self.upper.reset();
        self.lower.reset();
    }
}
