// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Geometry/Ellipse.h, Jolt/Math/Quat.inl (GetSwingTwist, GetTwist) and
// Jolt/Physics/Constraints/ConstraintPart/{Point,Axis,Angle,RotationEuler,SwingTwist,Gear,RackAndPinion,DualAxis}ConstraintPart.h,
// MIT licence.
//! Reusable Soft Step constraint parts ported from Jolt's constraint geometry.
//!
//! Jolt's constraint geometry is adapted to Soft Step rows: soft bias and compliance from
//! [`crate::solver::make_soft`] in the solve pass, no bias in the relax pass, warm starting every
//! substep, and no position-level correction pass. ADR-14375 records the exact-angle motor law,
//! active-axis projection, endpoint/tie policy, and bounded ellipse iteration that differ from Jolt.
//!
//! This module owns the crate's single quaternion swing-twist decomposition ([`swing_twist_x`] and
//! [`twist_about_axis`]), shared by [`SwingTwistPart`], `SwingTwistJoint`, and `SixDofJoint`.

use super::{
    Field, JointContext, MotorSettings, MotorState, Prep, SpringSettings, apply_point_impulse,
    delta_quat_to_rotation, dot_quat, limit_coefficients, negate_quat, solve_point_constraint, unwind_angle,
};
use crate::constants::PI;
use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Mat3, Quaternion, TINY_SQ, Vec2, Vec3, mul_add, mul_sub, sqrt};
use crate::solver::BodyState;
use crate::state::{DetReader, DetStateError, DetWriter};

/// Threshold below which Jolt treats a rotation range `(-a, a)` as locked (`0.5` degrees).
const LOCKED_ANGLE: f32 = 0.5 * PI / 180.0;
/// Threshold above which Jolt treats a rotation range `(-a, a)` as free (`179.5` degrees).
const FREE_ANGLE: f32 = 179.5 * PI / 180.0;
/// Maximum Newton-Raphson iterations for [`Ellipse::closest_point`].
const ELLIPSE_MAX_ITERS: usize = 32;

/// Shape of the 2-DOF swing limit in [`SwingTwistPart`] (Jolt's `ESwingType`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SwingType {
    /// Elliptical cone in quaternion half-angle space (`(q_y / a)^2 + (q_z / b)^2 <= 1`).
    /// Requires limits symmetric around zero.
    #[default]
    Cone,
    /// Rectangular pyramid of independent Y and Z swing half-angles; may be asymmetric.
    Pyramid,
}

impl Field for SwingType {
    fn put(&self, w: &mut DetWriter) {
        let tag = match self {
            Self::Cone => 0u8,
            Self::Pyramid => 1u8,
        };
        w.u8(tag);
    }

    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::Cone),
            1 => Ok(Self::Pyramid),
            t => Err(DetStateError::bad_value(format_args!("swing type tag {t}"))),
        }
    }

    fn mix(&self, m: &mut Mix) {
        let tag = match self {
            Self::Cone => 0u64,
            Self::Pyramid => 1u64,
        };
        m.u64(tag);
    }
}

/// Rotate the start-of-step inverse inertia tensors in `p` by each body's substep rotation `dq`
/// so slender or anisotropic bodies keep accurate world-space inverse inertia through large
/// per-step swings (such as 50 m/s impacts).
#[inline]
pub(crate) fn substep_prep(p: &Prep, a: &BodyState, b: &BodyState) -> Prep {
    let mut sp = *p;
    if p.inv_mass_a > 0.0 {
        sp.inv_i_a = p.inv_i_a.rotate_tensor(a.dq.to_matrix());
    }
    if p.inv_mass_b > 0.0 {
        sp.inv_i_b = p.inv_i_b.rotate_tensor(b.dq.to_matrix());
    }
    sp
}

/// Convert a force or torque limit to a finite substep impulse bound.
#[inline]
fn impulse_bound(limit: f32, h: f32) -> f32 {
    let scaled = limit * h;
    if scaled.is_finite() {
        scaled
    } else if scaled.is_sign_negative() {
        -f32::MAX
    } else {
        f32::MAX
    }
}

// ---------------------------------------------------------------------------------------------------
// Quaternion swing-twist decomposition and rotation helpers.
// ---------------------------------------------------------------------------------------------------

/// Decompose unit quaternion `q` into `q = q_swing * q_twist` with twist about the local X axis
/// (Jolt's `Quat::GetSwingTwist`).
///
/// The returned `q_swing` has `x == 0` and `s >= 0`; `q_twist` has `y == 0` and `z == 0`.
/// When `q` is a 180-degree rotation in the YZ plane (`x == 0` and `s == 0`), returns
/// `(q, Quaternion::IDENTITY)`. Positive projections use one rounded reciprocal root and
/// component multiplication; a squared projection that underflows to zero uses the same fallback.
#[must_use]
pub fn swing_twist_x(q: Quaternion) -> (Quaternion, Quaternion) {
    let (x, y, z, w) = (q.v.x, q.v.y, q.v.z, q.s);
    let s = sqrt(w * w + x * x);
    if s > 0.0 {
        let inv_s = 1.0 / s;
        let twist = Quaternion::new(Vec3::new(x * inv_s, 0.0, 0.0), w * inv_s);
        let swing = Quaternion::new(
            Vec3::new(0.0, (w * y - x * z) * inv_s, (w * z + x * y) * inv_s),
            s,
        );
        (swing, twist)
    } else {
        (q, Quaternion::IDENTITY)
    }
}

/// Extract the twist component of `q` about unit `axis` (Jolt's `Quat::GetTwist`).
///
/// A positive projected squared length is normalized by a rounded reciprocal root, matching
/// `swing_twist_x`; zero (including underflow) gives identity. No positive epsilon discards twist.
#[must_use]
pub fn twist_about_axis(q: Quaternion, axis: Vec3) -> Quaternion {
    let proj = axis.scale(q.v.dot(axis));
    let len_sq = proj.length_squared() + q.s * q.s;
    if len_sq > 0.0 {
        let inv = 1.0 / sqrt(len_sq);
        Quaternion::new(proj.scale(inv), q.s * inv)
    } else {
        Quaternion::IDENTITY
    }
}

/// Signed twist angle about the X axis in `[-pi, pi]` for a twist quaternion `(x, 0, 0, s)`.
#[must_use]
pub fn twist_angle_x(q_twist: Quaternion, math: &dyn DetMath) -> f32 {
    let half = if q_twist.s < 0.0 {
        DetMath::atan2(math, -q_twist.v.x, -q_twist.s)
    } else {
        DetMath::atan2(math, q_twist.v.x, q_twist.s)
    };
    2.0 * half
}

/// The angle `short` moved by whole turns to the one nearest `reference`.
///
/// [`twist_angle_x`] only knows an angle up to a whole turn. A caller that follows a body through
/// a step passes its last value as `reference`, so a body that turns more than half a turn in the
/// step keeps its true angle.
#[must_use]
pub fn unwrap_near(short: f32, reference: f32) -> f32 {
    let turns = ((reference - short) / (2.0 * PI) + 0.5).floor();
    if turns == 0.0 || !turns.is_finite() {
        short
    } else {
        short + turns * (2.0 * PI)
    }
}

/// Build a unit quaternion from an orthonormal right-handed basis `(x, y, z)` (columns of the
/// rotation matrix).
///
/// Uses Shepperd's branch selection on the trace and diagonal entries so every rotation stays
/// well-conditioned.
#[must_use]
pub fn quat_from_basis(x: Vec3, y: Vec3, z: Vec3) -> Quaternion {
    let trace = x.x + y.y + z.z;
    let q = if trace >= 0.0 {
        let s = sqrt(trace + 1.0);
        let inv = 0.5 / s;
        Quaternion::new(
            Vec3::new((y.z - z.y) * inv, (z.x - x.z) * inv, (x.y - y.x) * inv),
            0.5 * s,
        )
    } else if x.x >= y.y && x.x >= z.z {
        let s = sqrt(1.0 + x.x - y.y - z.z);
        let inv = 0.5 / s;
        Quaternion::new(
            Vec3::new(0.5 * s, (x.y + y.x) * inv, (z.x + x.z) * inv),
            (y.z - z.y) * inv,
        )
    } else if y.y >= z.z {
        let s = sqrt(1.0 + y.y - x.x - z.z);
        let inv = 0.5 / s;
        Quaternion::new(
            Vec3::new((x.y + y.x) * inv, 0.5 * s, (y.z + z.y) * inv),
            (z.x - x.z) * inv,
        )
    } else {
        let s = sqrt(1.0 + z.z - x.x - y.y);
        let inv = 0.5 / s;
        Quaternion::new(
            Vec3::new((z.x + x.z) * inv, (y.z + z.y) * inv, 0.5 * s),
            (x.y - y.x) * inv,
        )
    };
    q.normalize()
}

/// Construct a unit quaternion from XYZ intrinsic/extrinsic Euler angles `R_z(z) * R_y(y) * R_x(x)`
/// (matching Jolt's `Quat::sEulerAngles`).
#[must_use]
pub fn euler_xyz_to_quat(angles: Vec3, math: &dyn DetMath) -> Quaternion {
    let (sx, cx) = DetMath::sin_cos(math, 0.5 * angles.x);
    let (sy, cy) = DetMath::sin_cos(math, 0.5 * angles.y);
    let (sz, cz) = DetMath::sin_cos(math, 0.5 * angles.z);
    Quaternion::new(
        Vec3::new(
            cz * cy * sx - sz * sy * cx,
            cz * sy * cx + sz * cy * sx,
            sz * cy * cx - cz * sy * sx,
        ),
        cz * cy * cx + sz * sy * sx,
    )
    .normalize()
}

/// Signed axis-angle error vector in body B's constraint space for driving `rel_q` toward `target`.
///
/// The 3-bit `active_mask` (`bit 0 = X, bit 1 = Y, bit 2 = Z`) projects `diff = rel_q^-1 * target`
/// onto the active rotational position-motor axes, matching Jolt's `SixDOFConstraint` projection.
/// Only the low three mask bits are used; an empty mask returns [`Vec3::ZERO`].
/// Returns `-theta * u`, so a positive component indicates body B is rotated past `target` about
/// that constraint axis (consistent with `C = current - target`).
#[must_use]
pub fn relative_rotation_error(
    rel_q: Quaternion,
    target: Quaternion,
    active_mask: u8,
    math: &dyn DetMath,
) -> Vec3 {
    if active_mask & 0b111 == 0 {
        return Vec3::ZERO;
    }
    let target_hemi = if dot_quat(rel_q, target) >= 0.0 {
        target
    } else {
        negate_quat(target)
    };
    let diff = rel_q.inv_mul(target_hemi);
    let projected = match active_mask & 0b111 {
        0b001 => twist_about_axis(diff, Vec3::X),
        0b010 => twist_about_axis(diff, Vec3::Y),
        0b100 => twist_about_axis(diff, Vec3::Z),
        0b011 => diff.mul_quat(twist_about_axis(diff, Vec3::Z).conjugate()),
        0b101 => diff.mul_quat(twist_about_axis(diff, Vec3::Y).conjugate()),
        0b110 => diff.mul_quat(twist_about_axis(diff, Vec3::X).conjugate()),
        _ => diff,
    };
    let p = if projected.s < 0.0 {
        negate_quat(projected)
    } else {
        projected
    };
    let v_len = p.v.length();
    if v_len > 1.0e-6 {
        let angle = 2.0 * DetMath::atan2(math, v_len, p.s);
        p.v.scale(-angle / v_len)
    } else {
        p.v.scale(-2.0)
    }
}

// ---------------------------------------------------------------------------------------------------
// Ellipse (Jolt/Geometry/Ellipse.h; Gino van den Bergen, Game Engine Gems 3 § 10.1).
// ---------------------------------------------------------------------------------------------------

/// Axis-aligned ellipse `(x / a)^2 + (y / b)^2 <= 1` centered at the origin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ellipse {
    /// Semi-axis along X (must be positive).
    pub a: f32,
    /// Semi-axis along Y (must be positive).
    pub b: f32,
}

impl Ellipse {
    /// Construct an ellipse with positive semi-axes `a` and `b`.
    #[must_use]
    pub const fn new(a: f32, b: f32) -> Self {
        Self { a, b }
    }

    /// Whether `point` lies on or inside the ellipse.
    #[must_use]
    pub fn is_inside(self, point: Vec2) -> bool {
        let nx = point.x / self.a;
        let ny = point.y / self.b;
        nx * nx + ny * ny <= 1.0
    }

    /// Closest point on the ellipse boundary to an exterior `point`, computed by Newton-Raphson
    /// iteration (Gino van den Bergen, *Game Engine Gems 3*, § 10.1).
    ///
    /// Stops at residual below `1e-6`, after 32 iterations, or when the derivative magnitude is
    /// at most `TINY_SQ`. Negative iterates clamp to zero. On either bounded-work stop the last
    /// iterate is returned without a convergence guarantee. Requires an exterior point and
    /// positive semi-axes whose squares and intermediate products are representable.
    #[must_use]
    pub fn closest_point(self, point: Vec2) -> Vec2 {
        let a_sq = self.a * self.a;
        let b_sq = self.b * self.b;
        let px_sq = point.x * point.x;
        let py_sq = point.y * point.y;

        let mut t = 0.0f32;
        for _ in 0..ELLIPSE_MAX_ITERS {
            let t_a = t + a_sq;
            let t_b = t + b_sq;
            let ux = self.a * point.x / t_a;
            let uy = self.b * point.y / t_b;
            let gt = ux * ux + uy * uy - 1.0;

            if gt.abs() < 1.0e-6 {
                return Vec2::new(a_sq * point.x / t_a, b_sq * point.y / t_b);
            }

            let t_a3 = t_a * t_a * t_a;
            let t_b3 = t_b * t_b * t_b;
            let gt_prime = -2.0 * (a_sq * px_sq / t_a3 + b_sq * py_sq / t_b3);
            if gt_prime.abs() <= TINY_SQ {
                break;
            }
            t -= gt / gt_prime;
            if t < 0.0 {
                t = 0.0;
            }
        }
        let t_a = t + a_sq;
        let t_b = t + b_sq;
        Vec2::new(a_sq * point.x / t_a, b_sq * point.y / t_b)
    }
}

// ---------------------------------------------------------------------------------------------------
// PointPart (Jolt PointConstraintPart in Soft Step).
// ---------------------------------------------------------------------------------------------------

/// 3-DOF point-to-point soft constraint part (`C = p_b - p_a = 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PointPart {
    /// Accumulated linear impulse in world space (`N*s`).
    pub total_lambda: Vec3,
}

impl PointPart {
    /// Zero the warm-start impulse.
    pub fn reset(&mut self) {
        self.total_lambda = Vec3::ZERO;
    }

    /// Apply the accumulated linear impulse at the start of a substep.
    pub(crate) fn warm_start(&self, p: &Prep, a: &mut BodyState, b: &mut BodyState, r_a: Vec3, r_b: Vec3) {
        apply_point_impulse(p, a, b, r_a, r_b, self.total_lambda);
    }

    /// Solve (`use_bias = true`) or relax (`use_bias = false`) the 3-DOF point constraint.
    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        anchors: (Vec3, Vec3),
        separation: Vec3,
        use_bias: bool,
    ) {
        let (a, b) = bodies;
        let (r_a, r_b) = anchors;
        let cdot = ((b.v + b.w.cross(r_b)) - a.v) - a.w.cross(r_a);
        let (bias, ms, is) = if use_bias {
            (
                separation.scale(p.softness.bias_rate),
                p.softness.mass_scale,
                p.softness.impulse_scale,
            )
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
        let delta = mul_sub(sol.scale(-ms), is, self.total_lambda);
        self.total_lambda += delta;
        apply_point_impulse(p, a, b, r_a, r_b, delta);
    }
}

impl Field for PointPart {
    fn put(&self, w: &mut DetWriter) {
        self.total_lambda.save(w);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            total_lambda: Vec3::load(r)?,
        })
    }
    fn mix(&self, m: &mut Mix) {
        self.total_lambda.hash_into(m);
    }
}

// ---------------------------------------------------------------------------------------------------
// AxisPart (Jolt AxisConstraintPart in Soft Step).
// ---------------------------------------------------------------------------------------------------

/// World-space anchors and unit axis for one 1-DOF linear [`AxisPart`] row.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AxisGeom {
    /// `r_a + u` (vector from body A center of mass to anchor B).
    pub r1_plus_u: Vec3,
    /// Vector from body B center of mass to anchor B.
    pub r_b: Vec3,
    /// Unit constraint axis in world space.
    pub axis: Vec3,
}

/// Parameters for solving a single 1-DOF motor or friction row.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MotorRow<'a> {
    pub state: MotorState,
    /// `current - target` (meters for linear, radians for angular).
    pub pos_error: f32,
    /// Target relative velocity along the axis (m/s or rad/s).
    pub target_velocity: f32,
    pub settings: &'a MotorSettings,
    /// Passive friction cap (N or N*m) when `state == MotorState::Off`.
    pub max_friction: f32,
}

/// 1-DOF linear axis soft constraint part (`C = (p_b - p_a) . axis`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AxisPart {
    /// Accumulated scalar linear impulse along the constraint axis (`N*s`).
    pub total_lambda: f32,
}

impl AxisPart {
    /// Zero the warm-start impulse.
    pub fn reset(&mut self) {
        self.total_lambda = 0.0;
    }

    /// Compute inverse effective mass `K = J M^-1 J^T` and angular lever arms `(r1_plus_u x n, r2 x n)`.
    #[inline]
    fn jacobian_arms(p: &Prep, g: AxisGeom) -> (Vec3, Vec3, Vec3, Vec3, f32) {
        let s_a = g.r1_plus_u.cross(g.axis);
        let s_b = g.r_b.cross(g.axis);
        let inv_ia_sa = p.inv_i_a.mul_v(s_a);
        let inv_ib_sb = p.inv_i_b.mul_v(s_b);
        let k = p.inv_mass_a + p.inv_mass_b + s_a.dot(inv_ia_sa) + s_b.dot(inv_ib_sb);
        let eff_mass = if k > TINY_SQ { 1.0 / k } else { 0.0 };
        (s_a, s_b, inv_ia_sa, inv_ib_sb, eff_mass)
    }

    #[inline]
    fn apply(
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        axis: Vec3,
        inv_ia_sa: Vec3,
        inv_ib_sb: Vec3,
        delta: f32,
    ) {
        if delta == 0.0 {
            return;
        }
        let lin = axis.scale(delta);
        a.v = mul_sub(a.v, p.inv_mass_a, lin);
        a.w = mul_sub(a.w, delta, inv_ia_sa);
        b.v = mul_add(b.v, p.inv_mass_b, lin);
        b.w = mul_add(b.w, delta, inv_ib_sb);
    }

    /// Apply the accumulated axial impulse at the start of a substep.
    pub(crate) fn warm_start(&self, p: &Prep, a: &mut BodyState, b: &mut BodyState, g: AxisGeom) {
        if self.total_lambda == 0.0 {
            return;
        }
        let s_a = g.r1_plus_u.cross(g.axis);
        let s_b = g.r_b.cross(g.axis);
        let inv_ia_sa = p.inv_i_a.mul_v(s_a);
        let inv_ib_sb = p.inv_i_b.mul_v(s_b);
        Self::apply(p, a, b, g.axis, inv_ia_sa, inv_ib_sb, self.total_lambda);
    }

    /// Solve (`use_bias = true`) or relax (`use_bias = false`) a bilateral hard axis constraint
    /// driving signed error `c` to zero.
    pub(crate) fn solve_locked(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        g: AxisGeom,
        c: f32,
        use_bias: bool,
    ) {
        let (s_a, s_b, inv_ia_sa, inv_ib_sb, eff_mass) = Self::jacobian_arms(p, g);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let cdot = (b.v - a.v).dot(g.axis) + b.w.dot(s_b) - a.w.dot(s_a);
        let (bias, ms, is) = if use_bias {
            (
                p.softness.bias_rate * c,
                p.softness.mass_scale,
                p.softness.impulse_scale,
            )
        } else {
            (0.0, 1.0, 0.0)
        };
        let delta = -ms * eff_mass * (cdot + bias) - is * self.total_lambda;
        self.total_lambda += delta;
        Self::apply(p, a, b, g.axis, inv_ia_sa, inv_ib_sb, delta);
    }

    /// Solve a bilateral soft spring row along `g.axis` driving signed error `spec.0` to zero
    /// using spring `spec.1` (used for a fixed D6 translation axis with a non-zero limit spring).
    pub(crate) fn solve_soft_locked(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        g: AxisGeom,
        spec: (f32, SpringSettings),
        h: f32,
        use_bias: bool,
    ) {
        if !use_bias {
            return;
        }
        let (a, b) = bodies;
        let (c, spring) = spec;
        let (s_a, s_b, inv_ia_sa, inv_ib_sb, eff_mass) = Self::jacobian_arms(p, g);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let s = spring.to_softness(eff_mass, h);
        let cdot = (b.v - a.v).dot(g.axis) + b.w.dot(s_b) - a.w.dot(s_a);
        let delta = -s.mass_scale * eff_mass * (cdot + s.bias_rate * c) - s.impulse_scale * self.total_lambda;
        self.total_lambda += delta;
        Self::apply(p, a, b, g.axis, inv_ia_sa, inv_ib_sb, delta);
    }

    /// Solve a one-sided linear limit along `g.axis`.
    ///
    /// `limit.0` (`gap_c`) >= 0 means inside the allowed region and `< 0` means past the limit;
    /// `limit.1` (`spring`) switches between a soft spring limit and a hard speculative limit.
    /// Impulse is clamped to `[0, +inf)` along `+g.axis` (so for an upper limit pass `-axis`).
    pub(crate) fn solve_limit(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        g: AxisGeom,
        limit: (f32, SpringSettings),
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        let (a, b) = bodies;
        let (gap_c, spring) = limit;
        let (s_a, s_b, inv_ia_sa, inv_ib_sb, eff_mass) = Self::jacobian_arms(p, g);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        if spring.has_stiffness() {
            if gap_c >= 0.0 {
                self.total_lambda = 0.0;
                return;
            }
            if !use_bias {
                return;
            }
            let s = spring.to_softness(eff_mass, ctx.h);
            let cdot = (b.v - a.v).dot(g.axis) + b.w.dot(s_b) - a.w.dot(s_a);
            let old = self.total_lambda;
            let raw = -s.mass_scale * eff_mass * (cdot + s.bias_rate * gap_c) - s.impulse_scale * old;
            let new = det_max(0.0, old + raw);
            let delta = new - old;
            self.total_lambda = new;
            Self::apply(p, a, b, g.axis, inv_ia_sa, inv_ib_sb, delta);
        } else {
            let (bias, ms, is) = limit_coefficients(gap_c, use_bias, p.softness, ctx.inv_h);
            let cdot = (b.v - a.v).dot(g.axis) + b.w.dot(s_b) - a.w.dot(s_a);
            let old = self.total_lambda;
            let raw = -ms * eff_mass * (cdot + bias) - is * old;
            let new = det_max(0.0, old + raw);
            let delta = new - old;
            self.total_lambda = new;
            Self::apply(p, a, b, g.axis, inv_ia_sa, inv_ib_sb, delta);
        }
    }

    /// Solve a linear motor or passive friction row along `g.axis`.
    pub(crate) fn solve_motor(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        g: AxisGeom,
        row: MotorRow<'_>,
        h: f32,
    ) {
        let (a, b) = bodies;
        let (s_a, s_b, inv_ia_sa, inv_ib_sb, eff_mass) = Self::jacobian_arms(p, g);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let cdot = (b.v - a.v).dot(g.axis) + b.w.dot(s_b) - a.w.dot(s_a);
        match row.state {
            MotorState::Off => {
                if row.max_friction <= 0.0 {
                    self.total_lambda = 0.0;
                    return;
                }
                let max_l = impulse_bound(row.max_friction, h);
                let old = self.total_lambda;
                let new = det_clamp(old - eff_mass * cdot, -max_l, max_l);
                let delta = new - old;
                self.total_lambda = new;
                Self::apply(p, a, b, g.axis, inv_ia_sa, inv_ib_sb, delta);
            }
            MotorState::Velocity => {
                let min_l = impulse_bound(row.settings.min_force_limit, h);
                let max_l = impulse_bound(row.settings.max_force_limit, h);
                let old = self.total_lambda;
                let new = det_clamp(old - eff_mass * (cdot - row.target_velocity), min_l, max_l);
                let delta = new - old;
                self.total_lambda = new;
                Self::apply(p, a, b, g.axis, inv_ia_sa, inv_ib_sb, delta);
            }
            MotorState::Position => {
                if !row.settings.spring.has_stiffness() {
                    self.total_lambda = 0.0;
                    return;
                }
                let s = row.settings.spring.to_softness(eff_mass, h);
                let min_l = impulse_bound(row.settings.min_force_limit, h);
                let max_l = impulse_bound(row.settings.max_force_limit, h);
                let old = self.total_lambda;
                let raw =
                    -s.mass_scale * eff_mass * (cdot + s.bias_rate * row.pos_error) - s.impulse_scale * old;
                let new = det_clamp(old + raw, min_l, max_l);
                let delta = new - old;
                self.total_lambda = new;
                Self::apply(p, a, b, g.axis, inv_ia_sa, inv_ib_sb, delta);
            }
            MotorState::PositionAndVelocity => {
                if !row.settings.spring.has_stiffness_or_damping() {
                    self.total_lambda = 0.0;
                    return;
                }
                let s = row.settings.spring.to_softness(eff_mass, h);
                let min_l = impulse_bound(row.settings.min_force_limit, h);
                let max_l = impulse_bound(row.settings.max_force_limit, h);
                let old = self.total_lambda;
                let raw =
                    -s.mass_scale * eff_mass * ((cdot - row.target_velocity) + s.bias_rate * row.pos_error)
                        - s.impulse_scale * old;
                let new = det_clamp(old + raw, min_l, max_l);
                let delta = new - old;
                self.total_lambda = new;
                Self::apply(p, a, b, g.axis, inv_ia_sa, inv_ib_sb, delta);
            }
        }
    }
}

impl Field for AxisPart {
    fn put(&self, w: &mut DetWriter) {
        w.f32(self.total_lambda);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            total_lambda: r.f32()?,
        })
    }
    fn mix(&self, m: &mut Mix) {
        m.f32(self.total_lambda);
    }
}

// ---------------------------------------------------------------------------------------------------
// AnglePart (Jolt AngleConstraintPart in Soft Step).
// ---------------------------------------------------------------------------------------------------

/// 1-DOF angular soft constraint part (`J = [0, -a^T, 0, a^T]`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AnglePart {
    /// Accumulated scalar angular impulse about the constraint axis (`N*m*s`).
    pub total_lambda: f32,
}

impl AnglePart {
    /// Zero the warm-start impulse.
    pub fn reset(&mut self) {
        self.total_lambda = 0.0;
    }

    #[inline]
    fn angular_mass(p: &Prep, axis: Vec3) -> (Vec3, Vec3, f32) {
        let g_a = p.inv_i_a.mul_v(axis);
        let g_b = p.inv_i_b.mul_v(axis);
        let k = axis.dot(g_a + g_b);
        let eff_mass = if k > TINY_SQ { 1.0 / k } else { 0.0 };
        (g_a, g_b, eff_mass)
    }

    #[inline]
    fn apply(a: &mut BodyState, b: &mut BodyState, g_a: Vec3, g_b: Vec3, delta: f32) {
        if delta == 0.0 {
            return;
        }
        a.w = mul_sub(a.w, delta, g_a);
        b.w = mul_add(b.w, delta, g_b);
    }

    /// Apply the accumulated angular impulse about `axis` at the start of a substep.
    pub(crate) fn warm_start(&self, p: &Prep, a: &mut BodyState, b: &mut BodyState, axis: Vec3) {
        if self.total_lambda == 0.0 {
            return;
        }
        let g_a = p.inv_i_a.mul_v(axis);
        let g_b = p.inv_i_b.mul_v(axis);
        Self::apply(a, b, g_a, g_b, self.total_lambda);
    }

    /// Solve (`use_bias = true`) or relax (`use_bias = false`) a bilateral hard angular row driving
    /// signed angle error `c` to zero.
    pub(crate) fn solve_locked(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        axis: Vec3,
        c: f32,
        use_bias: bool,
    ) {
        let (g_a, g_b, eff_mass) = Self::angular_mass(p, axis);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let cdot = (b.w - a.w).dot(axis);
        let (bias, ms, is) = if use_bias {
            (
                p.softness.bias_rate * c,
                p.softness.mass_scale,
                p.softness.impulse_scale,
            )
        } else {
            (0.0, 1.0, 0.0)
        };
        let delta = -ms * eff_mass * (cdot + bias) - is * self.total_lambda;
        self.total_lambda += delta;
        Self::apply(a, b, g_a, g_b, delta);
    }

    /// Solve a one-sided angular limit along `axis`.
    ///
    /// `gap_c >= 0` is inside the limit; `gap_c < 0` is past the limit. Impulse is clamped to
    /// `[0, +inf)` along `+axis` (for an upper limit, pass `-axis`).
    pub(crate) fn solve_limit(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        axis: Vec3,
        gap_c: f32,
        inv_h: f32,
        use_bias: bool,
    ) {
        let (a, b) = bodies;
        let (g_a, g_b, eff_mass) = Self::angular_mass(p, axis);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let (bias, ms, is) = limit_coefficients(gap_c, use_bias, p.softness, inv_h);
        let cdot = (b.w - a.w).dot(axis);
        let old = self.total_lambda;
        let raw = -ms * eff_mass * (cdot + bias) - is * old;
        let new = det_max(0.0, old + raw);
        let delta = new - old;
        self.total_lambda = new;
        Self::apply(a, b, g_a, g_b, delta);
    }

    /// Solve an angular motor or passive friction row about `axis`.
    pub(crate) fn solve_motor(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        axis: Vec3,
        row: MotorRow<'_>,
        h: f32,
    ) {
        let (a, b) = bodies;
        let (g_a, g_b, eff_mass) = Self::angular_mass(p, axis);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let cdot = (b.w - a.w).dot(axis);
        match row.state {
            MotorState::Off => {
                if row.max_friction <= 0.0 {
                    self.total_lambda = 0.0;
                    return;
                }
                let max_l = impulse_bound(row.max_friction, h);
                let old = self.total_lambda;
                let new = det_clamp(old - eff_mass * cdot, -max_l, max_l);
                let delta = new - old;
                self.total_lambda = new;
                Self::apply(a, b, g_a, g_b, delta);
            }
            MotorState::Velocity => {
                let min_l = impulse_bound(row.settings.min_torque_limit, h);
                let max_l = impulse_bound(row.settings.max_torque_limit, h);
                let old = self.total_lambda;
                let new = det_clamp(old - eff_mass * (cdot - row.target_velocity), min_l, max_l);
                let delta = new - old;
                self.total_lambda = new;
                Self::apply(a, b, g_a, g_b, delta);
            }
            MotorState::Position => {
                if !row.settings.spring.has_stiffness() {
                    self.total_lambda = 0.0;
                    return;
                }
                let s = row.settings.spring.to_softness(eff_mass, h);
                let min_l = impulse_bound(row.settings.min_torque_limit, h);
                let max_l = impulse_bound(row.settings.max_torque_limit, h);
                let old = self.total_lambda;
                let raw =
                    -s.mass_scale * eff_mass * (cdot + s.bias_rate * row.pos_error) - s.impulse_scale * old;
                let new = det_clamp(old + raw, min_l, max_l);
                let delta = new - old;
                self.total_lambda = new;
                Self::apply(a, b, g_a, g_b, delta);
            }
            MotorState::PositionAndVelocity => {
                if !row.settings.spring.has_stiffness_or_damping() {
                    self.total_lambda = 0.0;
                    return;
                }
                let s = row.settings.spring.to_softness(eff_mass, h);
                let min_l = impulse_bound(row.settings.min_torque_limit, h);
                let max_l = impulse_bound(row.settings.max_torque_limit, h);
                let old = self.total_lambda;
                let raw =
                    -s.mass_scale * eff_mass * ((cdot - row.target_velocity) + s.bias_rate * row.pos_error)
                        - s.impulse_scale * old;
                let new = det_clamp(old + raw, min_l, max_l);
                let delta = new - old;
                self.total_lambda = new;
                Self::apply(a, b, g_a, g_b, delta);
            }
        }
    }
}

impl Field for AnglePart {
    fn put(&self, w: &mut DetWriter) {
        w.f32(self.total_lambda);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            total_lambda: r.f32()?,
        })
    }
    fn mix(&self, m: &mut Mix) {
        m.f32(self.total_lambda);
    }
}

// ---------------------------------------------------------------------------------------------------
// RotationEulerPart (Jolt RotationEulerConstraintPart in Soft Step).
// ---------------------------------------------------------------------------------------------------

/// 3-DOF locked rotation soft constraint part (`J = [0, -I, 0, I]`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RotationEulerPart {
    /// Accumulated 3-axis angular impulse in world space (`N*m*s`).
    pub total_lambda: Vec3,
    /// Prepared effective rotational mass `(I_a^-1 + I_b^-1)^-1`. Not saved.
    effective_mass: Mat3,
}

impl RotationEulerPart {
    /// Zero the warm-start impulse.
    pub fn reset(&mut self) {
        self.total_lambda = Vec3::ZERO;
    }

    /// Prepare the 3x3 rotational effective mass (matching Jolt's zero-column fallback for
    /// partially locked inertia tensors).
    pub(crate) fn prepare(&mut self, p: &Prep) {
        let mut sum = p.inv_i_a.add_m(p.inv_i_b);
        if sum.determinant().abs() > TINY_SQ {
            self.effective_mass = sum.inverse();
        } else {
            if sum.cx == Vec3::ZERO {
                sum.cx = Vec3::X;
            }
            if sum.cy == Vec3::ZERO {
                sum.cy = Vec3::Y;
            }
            if sum.cz == Vec3::ZERO {
                sum.cz = Vec3::Z;
            }
            self.effective_mass = sum.inverse();
        }
    }

    /// Apply the accumulated 3-axis angular impulse at the start of a substep.
    pub(crate) fn warm_start(&self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        if self.total_lambda == Vec3::ZERO {
            return;
        }
        a.w -= p.inv_i_a.mul_v(self.total_lambda);
        b.w += p.inv_i_b.mul_v(self.total_lambda);
    }

    /// Solve (`use_bias = true`) or relax (`use_bias = false`) the 3-DOF rotation lock driving
    /// `quat_a^-1 * quat_b` to `target_rel`.
    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        frames: (Quaternion, Quaternion),
        target_rel: Quaternion,
        use_bias: bool,
    ) {
        if p.fixed_rotation {
            self.total_lambda = Vec3::ZERO;
            return;
        }
        // The caller rotates inverse inertia during substeps; solve and impulse application
        // must use the same tensors.
        self.prepare(p);
        let (quat_a, quat_b) = frames;
        let (bias, ms, is) = if use_bias {
            let rel_q = quat_a.inv_mul(quat_b);
            let dr = delta_quat_to_rotation(rel_q, target_rel);
            let c = -quat_a.rotate(dr);
            (
                c.scale(p.softness.bias_rate),
                p.softness.mass_scale,
                p.softness.impulse_scale,
            )
        } else {
            (Vec3::ZERO, 1.0, 0.0)
        };
        let cdot = b.w - a.w;
        let delta = mul_sub(
            self.effective_mass.mul_v(cdot + bias).scale(-ms),
            is,
            self.total_lambda,
        );
        self.total_lambda += delta;
        a.w -= p.inv_i_a.mul_v(delta);
        b.w += p.inv_i_b.mul_v(delta);
    }
}

impl Field for RotationEulerPart {
    fn put(&self, w: &mut DetWriter) {
        self.total_lambda.save(w);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            total_lambda: Vec3::load(r)?,
            effective_mass: Mat3::ZERO,
        })
    }
    fn mix(&self, m: &mut Mix) {
        self.total_lambda.hash_into(m);
    }
}

// ---------------------------------------------------------------------------------------------------
// SwingTwistPart (Jolt SwingTwistConstraintPart in Soft Step).
// ---------------------------------------------------------------------------------------------------

/// Rotation limit flag bits matching Jolt's `SwingTwistConstraintPart::ERotationFlags`.
const TWIST_X_LOCKED: u8 = 1 << 0;
const SWING_Y_LOCKED: u8 = 1 << 1;
const SWING_Z_LOCKED: u8 = 1 << 2;
const TWIST_X_FREE: u8 = 1 << 3;
const SWING_Y_FREE: u8 = 1 << 4;
const SWING_Z_FREE: u8 = 1 << 5;
const SWING_YZ_FREE: u8 = SWING_Y_FREE | SWING_Z_FREE;

/// Clamped-axis bit flags returned by [`SwingTwistPart::clamp_swing_twist`].
pub const CLAMPED_TWIST_MIN: u8 = 1 << 0;
/// Twist exceeded upper limit.
pub const CLAMPED_TWIST_MAX: u8 = 1 << 1;
/// Swing Y exceeded lower limit.
pub const CLAMPED_SWING_Y_MIN: u8 = 1 << 2;
/// Swing Y exceeded upper limit.
pub const CLAMPED_SWING_Y_MAX: u8 = 1 << 3;
/// Swing Z exceeded lower limit.
pub const CLAMPED_SWING_Z_MIN: u8 = 1 << 4;
/// Swing Z exceeded upper limit.
pub const CLAMPED_SWING_Z_MAX: u8 = 1 << 5;

/// Jolt's `SwingTwistConstraintPart` expressed as Soft Step angular rows.
///
/// Decomposes the constraint-space relative rotation `q = q_swing * q_twist` via [`swing_twist_x`]
/// (X = twist axis, Y and Z = swing axes) and enforces:
/// - twist locked, free, or bounded to `[twist_min, twist_max]`;
/// - swing locked on Y and/or Z, 1-DOF limited on the remaining swing axis, or 2-DOF limited by
///   an elliptical [`SwingType::Cone`] or rectangular [`SwingType::Pyramid`].
#[derive(Clone, Debug, PartialEq)]
pub struct SwingTwistPart {
    /// Cone or pyramid swing shape.
    pub swing_type: SwingType,
    /// Lower twist limit in radians (`[-pi, pi]`).
    pub twist_min: f32,
    /// Upper twist limit in radians (`[-pi, pi]`).
    pub twist_max: f32,
    /// Lower Y swing limit in radians (`[-pi, pi]`).
    pub swing_y_min: f32,
    /// Upper Y swing limit in radians (`[-pi, pi]`).
    pub swing_y_max: f32,
    /// Lower Z swing limit in radians (`[-pi, pi]`).
    pub swing_z_min: f32,
    /// Upper Z swing limit in radians (`[-pi, pi]`).
    pub swing_z_max: f32,

    /// Saved warm-start impulses.
    pub twist_lower: AnglePart,
    /// Upper twist limit impulse.
    pub twist_upper: AnglePart,
    /// Locked/lower Y swing impulse, or the cone swing impulse in 2-DOF cone mode.
    pub swing_y_lower: AnglePart,
    /// Upper Y swing impulse (1-DOF Y or pyramid).
    pub swing_y_upper: AnglePart,
    /// Locked/lower Z swing impulse.
    pub swing_z_lower: AnglePart,
    /// Upper Z swing impulse (1-DOF Z or pyramid).
    pub swing_z_upper: AnglePart,
    /// Persisted unit world-space cone swing axis for warm starting when near zero swing.
    pub swing_cone_axis: Vec3,

    // Cached trig / flags derived from limits in `prepare` (or `set_limits`).
    rotation_flags: u8,
    sin_twist_half_min: f32,
    sin_twist_half_max: f32,
    cos_twist_half_min: f32,
    cos_twist_half_max: f32,
    sin_swing_y_half_min: f32,
    sin_swing_y_half_max: f32,
    cos_swing_y_half_min: f32,
    cos_swing_y_half_max: f32,
    sin_swing_z_half_min: f32,
    sin_swing_z_half_max: f32,
    cos_swing_z_half_min: f32,
    cos_swing_z_half_max: f32,
}

impl Default for SwingTwistPart {
    fn default() -> Self {
        Self {
            swing_type: SwingType::Cone,
            twist_min: -PI,
            twist_max: PI,
            swing_y_min: -PI,
            swing_y_max: PI,
            swing_z_min: -PI,
            swing_z_max: PI,
            twist_lower: AnglePart::default(),
            twist_upper: AnglePart::default(),
            swing_y_lower: AnglePart::default(),
            swing_y_upper: AnglePart::default(),
            swing_z_lower: AnglePart::default(),
            swing_z_upper: AnglePart::default(),
            swing_cone_axis: Vec3::Y,
            rotation_flags: TWIST_X_FREE | SWING_Y_FREE | SWING_Z_FREE,
            sin_twist_half_min: -1.0,
            sin_twist_half_max: 1.0,
            cos_twist_half_min: 0.0,
            cos_twist_half_max: 0.0,
            sin_swing_y_half_min: -1.0,
            sin_swing_y_half_max: 1.0,
            cos_swing_y_half_min: 0.0,
            cos_swing_y_half_max: 0.0,
            sin_swing_z_half_min: -1.0,
            sin_swing_z_half_max: 1.0,
            cos_swing_z_half_min: 0.0,
            cos_swing_z_half_max: 0.0,
        }
    }
}

impl SwingTwistPart {
    /// Zero all warm-start impulses.
    pub fn reset(&mut self) {
        self.twist_lower.reset();
        self.twist_upper.reset();
        self.swing_y_lower.reset();
        self.swing_y_upper.reset();
        self.swing_z_lower.reset();
        self.swing_z_upper.reset();
    }

    /// Update limits (`[twist_min, twist_max]`, `[swing_y_min, swing_y_max]`,
    /// `[swing_z_min, swing_z_max]`) and precompute the cached sine/cosine/flag tables via `math`.
    pub fn set_limits(
        &mut self,
        twist: (f32, f32),
        swing_y: (f32, f32),
        swing_z: (f32, f32),
        math: &dyn DetMath,
    ) {
        self.twist_min = det_clamp(twist.0, -PI, PI);
        self.twist_max = det_clamp(twist.1, -PI, PI);
        self.swing_y_min = det_clamp(swing_y.0, -PI, PI);
        self.swing_y_max = det_clamp(swing_y.1, -PI, PI);
        self.swing_z_min = det_clamp(swing_z.0, -PI, PI);
        self.swing_z_max = det_clamp(swing_z.1, -PI, PI);
        if self.twist_min > self.twist_max {
            self.twist_min = 0.0;
            self.twist_max = 0.0;
        }
        if self.swing_y_min > self.swing_y_max {
            self.swing_y_min = 0.0;
            self.swing_y_max = 0.0;
        }
        if self.swing_z_min > self.swing_z_max {
            self.swing_z_min = 0.0;
            self.swing_z_max = 0.0;
        }
        self.cache_limits(math);
    }

    /// Recompute cached limit flags and half-angle trig values from the stored limit fields.
    pub fn cache_limits(&mut self, math: &dyn DetMath) {
        let mut flags = 0u8;

        if self.twist_min > -LOCKED_ANGLE && self.twist_max < LOCKED_ANGLE {
            flags |= TWIST_X_LOCKED;
            self.sin_twist_half_min = 0.0;
            self.sin_twist_half_max = 0.0;
            self.cos_twist_half_min = 1.0;
            self.cos_twist_half_max = 1.0;
        } else if self.twist_min < -FREE_ANGLE && self.twist_max > FREE_ANGLE {
            flags |= TWIST_X_FREE;
            self.sin_twist_half_min = -1.0;
            self.sin_twist_half_max = 1.0;
            self.cos_twist_half_min = 0.0;
            self.cos_twist_half_max = 0.0;
        } else {
            let (smin, cmin) = DetMath::sin_cos(math, 0.5 * self.twist_min);
            let (smax, cmax) = DetMath::sin_cos(math, 0.5 * self.twist_max);
            self.sin_twist_half_min = smin;
            self.cos_twist_half_min = cmin;
            self.sin_twist_half_max = smax;
            self.cos_twist_half_max = cmax;
        }

        if self.swing_y_min > -LOCKED_ANGLE && self.swing_y_max < LOCKED_ANGLE {
            flags |= SWING_Y_LOCKED;
            self.sin_swing_y_half_min = 0.0;
            self.sin_swing_y_half_max = 0.0;
            self.cos_swing_y_half_min = 1.0;
            self.cos_swing_y_half_max = 1.0;
        } else if self.swing_y_min < -FREE_ANGLE && self.swing_y_max > FREE_ANGLE {
            flags |= SWING_Y_FREE;
            self.sin_swing_y_half_min = -1.0;
            self.sin_swing_y_half_max = 1.0;
            self.cos_swing_y_half_min = 0.0;
            self.cos_swing_y_half_max = 0.0;
        } else {
            let (smin, cmin) = DetMath::sin_cos(math, 0.5 * self.swing_y_min);
            let (smax, cmax) = DetMath::sin_cos(math, 0.5 * self.swing_y_max);
            self.sin_swing_y_half_min = smin;
            self.cos_swing_y_half_min = cmin;
            self.sin_swing_y_half_max = smax;
            self.cos_swing_y_half_max = cmax;
        }

        if self.swing_z_min > -LOCKED_ANGLE && self.swing_z_max < LOCKED_ANGLE {
            flags |= SWING_Z_LOCKED;
            self.sin_swing_z_half_min = 0.0;
            self.sin_swing_z_half_max = 0.0;
            self.cos_swing_z_half_min = 1.0;
            self.cos_swing_z_half_max = 1.0;
        } else if self.swing_z_min < -FREE_ANGLE && self.swing_z_max > FREE_ANGLE {
            flags |= SWING_Z_FREE;
            self.sin_swing_z_half_min = -1.0;
            self.sin_swing_z_half_max = 1.0;
            self.cos_swing_z_half_min = 0.0;
            self.cos_swing_z_half_max = 0.0;
        } else {
            let (smin, cmin) = DetMath::sin_cos(math, 0.5 * self.swing_z_min);
            let (smax, cmax) = DetMath::sin_cos(math, 0.5 * self.swing_z_max);
            self.sin_swing_z_half_min = smin;
            self.cos_swing_z_half_min = cmin;
            self.sin_swing_z_half_max = smax;
            self.cos_swing_z_half_max = cmax;
        }

        self.rotation_flags = flags;
    }

    #[inline]
    fn nearest_endpoint_is_min(angle: f32, min: f32, max: f32) -> bool {
        // Compare against the midpoint on the complementary arc. Subtracting and wrapping
        // each endpoint separately can round a half-turn tie in opposite directions.
        let midpoint = 0.5 * (min + max);
        if angle < min {
            angle >= midpoint - PI
        } else if angle > max {
            angle >= midpoint + PI
        } else {
            angle <= midpoint
        }
    }

    /// Clamp a decomposed `(swing, twist)` quaternion pair to the configured limits (Jolt's
    /// `SwingTwistConstraintPart::ClampSwingTwist`). Returns `(clamped_swing, clamped_twist,
    /// clamped_axis_flags)`.
    #[must_use]
    pub fn clamp_swing_twist(
        &self,
        mut swing: Quaternion,
        mut twist: Quaternion,
        math: &dyn DetMath,
    ) -> (Quaternion, Quaternion, u8) {
        let mut clamped = 0u8;

        let negate_swing = swing.s < 0.0;
        if negate_swing {
            swing = negate_quat(swing);
        }
        let negate_twist = twist.s < 0.0;
        if negate_twist {
            twist = negate_quat(twist);
        }

        if (self.rotation_flags & TWIST_X_LOCKED) != 0 {
            if twist.v.x != 0.0 {
                clamped |= CLAMPED_TWIST_MIN | CLAMPED_TWIST_MAX;
            }
            twist = Quaternion::IDENTITY;
        } else if (self.rotation_flags & TWIST_X_FREE) == 0 {
            let delta_min = self.sin_twist_half_min - twist.v.x;
            let delta_max = twist.v.x - self.sin_twist_half_max;
            if delta_min > 0.0 || delta_max > 0.0 {
                if Self::nearest_endpoint_is_min(twist_angle_x(twist, math), self.twist_min, self.twist_max) {
                    twist = Quaternion::new(
                        Vec3::new(self.sin_twist_half_min, 0.0, 0.0),
                        self.cos_twist_half_min,
                    );
                    clamped |= CLAMPED_TWIST_MIN;
                } else {
                    twist = Quaternion::new(
                        Vec3::new(self.sin_twist_half_max, 0.0, 0.0),
                        self.cos_twist_half_max,
                    );
                    clamped |= CLAMPED_TWIST_MAX;
                }
            }
        }

        if (self.rotation_flags & SWING_Y_LOCKED) != 0 {
            if (self.rotation_flags & SWING_Z_LOCKED) != 0 {
                if swing.v.y != 0.0 {
                    clamped |= CLAMPED_SWING_Y_MIN | CLAMPED_SWING_Y_MAX;
                }
                if swing.v.z != 0.0 {
                    clamped |= CLAMPED_SWING_Z_MIN | CLAMPED_SWING_Z_MAX;
                }
                swing = Quaternion::IDENTITY;
            } else {
                if swing.v.y != 0.0 {
                    clamped |= CLAMPED_SWING_Y_MIN | CLAMPED_SWING_Y_MAX;
                }
                let delta_min = self.sin_swing_z_half_min - swing.v.z;
                let delta_max = swing.v.z - self.sin_swing_z_half_max;
                if delta_min > 0.0 || delta_max > 0.0 {
                    if Self::nearest_endpoint_is_min(
                        2.0 * DetMath::atan2(math, swing.v.z, swing.s),
                        self.swing_z_min,
                        self.swing_z_max,
                    ) {
                        swing = Quaternion::new(
                            Vec3::new(0.0, 0.0, self.sin_swing_z_half_min),
                            self.cos_swing_z_half_min,
                        );
                        clamped |= CLAMPED_SWING_Z_MIN;
                    } else {
                        swing = Quaternion::new(
                            Vec3::new(0.0, 0.0, self.sin_swing_z_half_max),
                            self.cos_swing_z_half_max,
                        );
                        clamped |= CLAMPED_SWING_Z_MAX;
                    }
                } else if (clamped & CLAMPED_SWING_Y_MIN) != 0 {
                    let z = swing.v.z;
                    swing = Quaternion::new(Vec3::new(0.0, 0.0, z), sqrt(det_max(0.0, 1.0 - z * z)));
                }
            }
        } else if (self.rotation_flags & SWING_Z_LOCKED) != 0 {
            if swing.v.z != 0.0 {
                clamped |= CLAMPED_SWING_Z_MIN | CLAMPED_SWING_Z_MAX;
            }
            let delta_min = self.sin_swing_y_half_min - swing.v.y;
            let delta_max = swing.v.y - self.sin_swing_y_half_max;
            if delta_min > 0.0 || delta_max > 0.0 {
                if Self::nearest_endpoint_is_min(
                    2.0 * DetMath::atan2(math, swing.v.y, swing.s),
                    self.swing_y_min,
                    self.swing_y_max,
                ) {
                    swing = Quaternion::new(
                        Vec3::new(0.0, self.sin_swing_y_half_min, 0.0),
                        self.cos_swing_y_half_min,
                    );
                    clamped |= CLAMPED_SWING_Y_MIN;
                } else {
                    swing = Quaternion::new(
                        Vec3::new(0.0, self.sin_swing_y_half_max, 0.0),
                        self.cos_swing_y_half_max,
                    );
                    clamped |= CLAMPED_SWING_Y_MAX;
                }
            } else if (clamped & CLAMPED_SWING_Z_MIN) != 0 {
                let y = swing.v.y;
                swing = Quaternion::new(Vec3::new(0.0, y, 0.0), sqrt(det_max(0.0, 1.0 - y * y)));
            }
        } else if (self.rotation_flags & SWING_YZ_FREE) != SWING_YZ_FREE {
            match self.swing_type {
                SwingType::Cone => {
                    let ellipse = Ellipse::new(self.sin_swing_y_half_max, self.sin_swing_z_half_max);
                    let pt = Vec2::new(swing.v.y, swing.v.z);
                    if !ellipse.is_inside(pt) {
                        let closest = ellipse.closest_point(pt);
                        let w = sqrt(det_max(0.0, 1.0 - closest.x * closest.x - closest.y * closest.y));
                        swing = Quaternion::new(Vec3::new(0.0, closest.x, closest.y), w);
                        clamped |= CLAMPED_SWING_Y_MIN
                            | CLAMPED_SWING_Y_MAX
                            | CLAMPED_SWING_Z_MIN
                            | CLAMPED_SWING_Z_MAX;
                    }
                }
                SwingType::Pyramid => {
                    let half_y = DetMath::atan2(math, swing.v.y, swing.s);
                    let half_z = DetMath::atan2(math, swing.v.z, swing.s);
                    let clamp_half = |half: f32, min: f32, max: f32| {
                        if half >= 0.5 * min && half <= 0.5 * max {
                            half
                        } else if Self::nearest_endpoint_is_min(2.0 * half, min, max) {
                            0.5 * min
                        } else {
                            0.5 * max
                        }
                    };
                    let cy_ang = clamp_half(half_y, self.swing_y_min, self.swing_y_max);
                    let cz_ang = clamp_half(half_z, self.swing_z_min, self.swing_z_max);
                    if cy_ang != half_y || cz_ang != half_z {
                        let (sy, cy) = DetMath::sin_cos(math, cy_ang);
                        let (sz, cz) = DetMath::sin_cos(math, cz_ang);
                        swing = Quaternion::new(Vec3::new(0.0, sy * cz, cy * sz), cy * cz).normalize();
                        clamped |= CLAMPED_SWING_Y_MIN
                            | CLAMPED_SWING_Y_MAX
                            | CLAMPED_SWING_Z_MIN
                            | CLAMPED_SWING_Z_MAX;
                    }
                }
            }
        }

        if negate_swing {
            swing = negate_quat(swing);
        }
        if negate_twist {
            twist = negate_quat(twist);
        }

        (swing, twist, clamped)
    }

    /// Clamp a constraint-space target orientation to the current swing and twist limits.
    #[must_use]
    pub fn clamp_target_orientation(&self, orientation: Quaternion, math: &dyn DetMath) -> Quaternion {
        let (q_swing, q_twist) = swing_twist_x(orientation);
        let (cs, ct, clamped) = self.clamp_swing_twist(q_swing, q_twist, math);
        if clamped != 0 {
            cs.mul_quat(ct).normalize()
        } else {
            orientation
        }
    }

    /// Whether the swing limit uses the single 2-DOF elliptical cone row.
    #[inline]
    fn uses_cone_row(&self) -> bool {
        (self.rotation_flags & (SWING_Y_LOCKED | SWING_Z_LOCKED)) == 0
            && (self.rotation_flags & SWING_YZ_FREE) != SWING_YZ_FREE
            && self.swing_type == SwingType::Cone
    }

    /// Exact kinematic twist Jacobian `j_twist = (x_a + x_b) / (1 + x_a . x_b)` so that
    /// `d/dt(twist_angle_x) = j_twist . (w_b - w_a)` holds across arbitrary swing angles (falling
    /// back to `x_b` near the 180-degree swing singularity).
    #[inline]
    fn twist_jacobian(quat_a: Quaternion, twist_to_world: Quaternion) -> Vec3 {
        let xa = quat_a.rotate(Vec3::X);
        let xb = twist_to_world.rotate(Vec3::X);
        let denom = 1.0 + xa.dot(xb);
        if denom > 1.0e-3 {
            (xa + xb).scale(1.0 / denom)
        } else {
            xb
        }
    }

    /// Warm start the swing and twist impulses at the start of a substep.
    pub(crate) fn warm_start(&mut self, p: &Prep, a: &mut BodyState, b: &mut BodyState) {
        if p.fixed_rotation {
            return;
        }
        let quat_a = a.dq.mul_quat(p.frame_a.q);
        let quat_b = b.dq.mul_quat(p.frame_b.q);
        let rel_q = quat_a.inv_mul(quat_b);
        let (q_swing, _) = swing_twist_x(rel_q);
        let twist_to_world = quat_a.mul_quat(q_swing);

        // Twist warm start along the exact swing-twist Jacobian.
        let twist_j = Self::twist_jacobian(quat_a, twist_to_world);
        let twist_net = self.twist_lower.total_lambda - self.twist_upper.total_lambda;
        if twist_net != 0.0 {
            let g_a = p.inv_i_a.mul_v(twist_j);
            let g_b = p.inv_i_b.mul_v(twist_j);
            a.w = mul_sub(a.w, twist_net, g_a);
            b.w = mul_add(b.w, twist_net, g_b);
        }

        // Swing warm start.
        if self.uses_cone_row() {
            if self.swing_y_lower.total_lambda != 0.0 {
                // Refresh the cone axis to the current substep orientation before warm starting so
                // an orbiting swing does not project last substep's normal tangentially and pump energy.
                let ea = self.sin_swing_y_half_max;
                let eb = self.sin_swing_z_half_max;
                if ea > TINY_SQ && eb > TINY_SQ {
                    let pt = Vec2::new(q_swing.v.y, q_swing.v.z);
                    let ellipse = Ellipse::new(ea, eb);
                    let fresh = if !ellipse.is_inside(pt) {
                        let closest = ellipse.closest_point(pt);
                        let cw = sqrt(det_max(0.0, 1.0 - closest.x * closest.x - closest.y * closest.y));
                        let q_clamped = Quaternion::new(Vec3::new(0.0, closest.x, closest.y), cw);
                        let current_x = twist_to_world.rotate(Vec3::X);
                        let desired_x = quat_a.mul_quat(q_clamped).rotate(Vec3::X);
                        desired_x.cross(current_x).normalize()
                    } else {
                        let gx = pt.x / (ea * ea);
                        let gy = pt.y / (eb * eb);
                        let g_len = sqrt(gx * gx + gy * gy);
                        if g_len > 1.0e-7 {
                            twist_to_world
                                .rotate(Vec3::new(0.0, gx / g_len, gy / g_len))
                                .normalize()
                        } else {
                            Vec3::ZERO
                        }
                    };
                    if fresh.length_squared() > TINY_SQ {
                        let align = self.swing_cone_axis.dot(fresh);
                        self.swing_cone_axis = fresh;
                        if align <= 0.0 {
                            self.swing_y_lower.reset();
                        }
                    }
                }
                if self.swing_y_lower.total_lambda != 0.0 && self.swing_cone_axis.length_squared() > TINY_SQ {
                    // Cone impulse pushes along -swing_cone_axis.
                    let g_a = p.inv_i_a.mul_v(self.swing_cone_axis);
                    let g_b = p.inv_i_b.mul_v(self.swing_cone_axis);
                    a.w = mul_add(a.w, self.swing_y_lower.total_lambda, g_a);
                    b.w = mul_sub(b.w, self.swing_y_lower.total_lambda, g_b);
                }
            }
        } else {
            let ay = twist_to_world.rotate(Vec3::Y);
            let az = twist_to_world.rotate(Vec3::Z);
            let y_net = self.swing_y_lower.total_lambda - self.swing_y_upper.total_lambda;
            if y_net != 0.0 {
                let g_a = p.inv_i_a.mul_v(ay);
                let g_b = p.inv_i_b.mul_v(ay);
                a.w = mul_sub(a.w, y_net, g_a);
                b.w = mul_add(b.w, y_net, g_b);
            }
            let z_net = self.swing_z_lower.total_lambda - self.swing_z_upper.total_lambda;
            if z_net != 0.0 {
                let g_a = p.inv_i_a.mul_v(az);
                let g_b = p.inv_i_b.mul_v(az);
                a.w = mul_sub(a.w, z_net, g_a);
                b.w = mul_add(b.w, z_net, g_b);
            }
        }
    }

    /// Helper: solve a 1-DOF angular limit on `range = (min_angle, max_angle)` about `axis` with
    /// speculative gaps inside the range and shortest-arc clamping outside.
    fn solve_1d_angular_range(
        parts: (&mut AnglePart, &mut AnglePart),
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        axis: Vec3,
        angle_and_range: (f32, f32, f32),
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        let (lower, upper) = parts;
        let (a, b) = bodies;
        let (angle, min_angle, max_angle) = angle_and_range;
        if min_angle >= max_angle {
            upper.reset();
            let err = unwind_angle(angle - min_angle);
            lower.solve_locked(p, a, b, axis, err, use_bias);
            return;
        }

        if angle >= min_angle && angle <= max_angle {
            let gap_lo = angle - min_angle;
            let gap_hi = max_angle - angle;
            lower.solve_limit(p, (a, b), axis, gap_lo, ctx.inv_h, use_bias);
            upper.solve_limit(p, (a, b), -axis, gap_hi, ctx.inv_h, use_bias);
        } else {
            let d_min = unwind_angle(min_angle - angle).abs();
            let d_max = unwind_angle(angle - max_angle).abs();
            if Self::nearest_endpoint_is_min(angle, min_angle, max_angle) {
                upper.reset();
                lower.solve_limit(p, (a, b), axis, -d_min, ctx.inv_h, use_bias);
            } else {
                lower.reset();
                upper.solve_limit(p, (a, b), -axis, -d_max, ctx.inv_h, use_bias);
            }
        }
    }

    /// Solve (`use_bias = true`) or relax (`use_bias = false`) the swing and twist limit rows.
    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        if p.fixed_rotation {
            self.reset();
            return;
        }
        let quat_a = a.dq.mul_quat(p.frame_a.q);
        let quat_b = b.dq.mul_quat(p.frame_b.q);
        let rel_q = quat_a.inv_mul(quat_b);
        let (q_swing, q_twist) = swing_twist_x(rel_q);
        let twist_to_world = quat_a.mul_quat(q_swing);

        // --- Swing limits ---
        let y_locked = (self.rotation_flags & SWING_Y_LOCKED) != 0;
        let z_locked = (self.rotation_flags & SWING_Z_LOCKED) != 0;
        let yz_free = (self.rotation_flags & SWING_YZ_FREE) == SWING_YZ_FREE;

        if y_locked && z_locked {
            self.swing_y_upper.reset();
            self.swing_z_upper.reset();
            let ay = twist_to_world.rotate(Vec3::Y);
            let az = twist_to_world.rotate(Vec3::Z);
            let r = sqrt(q_swing.v.y * q_swing.v.y + q_swing.v.z * q_swing.v.z);
            let (err_y, err_z) = if r > 1.0e-6 {
                let theta = 2.0 * DetMath::atan2(ctx.math, r, q_swing.s);
                let scale = theta / r;
                (q_swing.v.y * scale, q_swing.v.z * scale)
            } else {
                (2.0 * q_swing.v.y, 2.0 * q_swing.v.z)
            };
            self.swing_y_lower.solve_locked(p, a, b, ay, err_y, use_bias);
            self.swing_z_lower.solve_locked(p, a, b, az, err_z, use_bias);
        } else if y_locked {
            self.swing_y_upper.reset();
            let ay = twist_to_world.rotate(Vec3::Y);
            let az = twist_to_world.rotate(Vec3::Z);
            let err_y = 2.0 * DetMath::atan2(ctx.math, q_swing.v.y, q_swing.s);
            self.swing_y_lower.solve_locked(p, a, b, ay, err_y, use_bias);
            if (self.rotation_flags & SWING_Z_FREE) == 0 {
                let angle_z = 2.0 * DetMath::atan2(ctx.math, q_swing.v.z, q_swing.s);
                Self::solve_1d_angular_range(
                    (&mut self.swing_z_lower, &mut self.swing_z_upper),
                    p,
                    (a, b),
                    az,
                    (angle_z, self.swing_z_min, self.swing_z_max),
                    ctx,
                    use_bias,
                );
            } else {
                self.swing_z_lower.reset();
                self.swing_z_upper.reset();
            }
        } else if z_locked {
            self.swing_z_upper.reset();
            let ay = twist_to_world.rotate(Vec3::Y);
            let az = twist_to_world.rotate(Vec3::Z);
            if (self.rotation_flags & SWING_Y_FREE) == 0 {
                let angle_y = 2.0 * DetMath::atan2(ctx.math, q_swing.v.y, q_swing.s);
                Self::solve_1d_angular_range(
                    (&mut self.swing_y_lower, &mut self.swing_y_upper),
                    p,
                    (a, b),
                    ay,
                    (angle_y, self.swing_y_min, self.swing_y_max),
                    ctx,
                    use_bias,
                );
            } else {
                self.swing_y_lower.reset();
                self.swing_y_upper.reset();
            }
            let err_z = 2.0 * DetMath::atan2(ctx.math, q_swing.v.z, q_swing.s);
            self.swing_z_lower.solve_locked(p, a, b, az, err_z, use_bias);
        } else if !yz_free {
            match self.swing_type {
                SwingType::Cone => {
                    self.swing_y_upper.reset();
                    self.swing_z_lower.reset();
                    self.swing_z_upper.reset();
                    self.solve_elliptical_cone(p, (a, b), (quat_a, q_swing, twist_to_world), ctx, use_bias);
                }
                SwingType::Pyramid => {
                    let ay = twist_to_world.rotate(Vec3::Y);
                    let az = twist_to_world.rotate(Vec3::Z);
                    if (self.rotation_flags & SWING_Y_FREE) == 0 {
                        let angle_y = 2.0 * DetMath::atan2(ctx.math, q_swing.v.y, q_swing.s);
                        Self::solve_1d_angular_range(
                            (&mut self.swing_y_lower, &mut self.swing_y_upper),
                            p,
                            (a, b),
                            ay,
                            (angle_y, self.swing_y_min, self.swing_y_max),
                            ctx,
                            use_bias,
                        );
                    } else {
                        self.swing_y_lower.reset();
                        self.swing_y_upper.reset();
                    }
                    if (self.rotation_flags & SWING_Z_FREE) == 0 {
                        let angle_z = 2.0 * DetMath::atan2(ctx.math, q_swing.v.z, q_swing.s);
                        Self::solve_1d_angular_range(
                            (&mut self.swing_z_lower, &mut self.swing_z_upper),
                            p,
                            (a, b),
                            az,
                            (angle_z, self.swing_z_min, self.swing_z_max),
                            ctx,
                            use_bias,
                        );
                    } else {
                        self.swing_z_lower.reset();
                        self.swing_z_upper.reset();
                    }
                }
            }
        } else {
            self.swing_y_lower.reset();
            self.swing_y_upper.reset();
            self.swing_z_lower.reset();
            self.swing_z_upper.reset();
        }

        // --- Twist limits ---
        if (self.rotation_flags & TWIST_X_LOCKED) != 0 {
            self.twist_upper.reset();
            let twist_j = Self::twist_jacobian(quat_a, twist_to_world);
            let angle = twist_angle_x(q_twist, ctx.math);
            self.twist_lower.solve_locked(p, a, b, twist_j, angle, use_bias);
        } else if (self.rotation_flags & TWIST_X_FREE) == 0 {
            let twist_j = Self::twist_jacobian(quat_a, twist_to_world);
            let angle = twist_angle_x(q_twist, ctx.math);
            Self::solve_1d_angular_range(
                (&mut self.twist_lower, &mut self.twist_upper),
                p,
                (a, b),
                twist_j,
                (angle, self.twist_min, self.twist_max),
                ctx,
                use_bias,
            );
        } else {
            self.twist_lower.reset();
            self.twist_upper.reset();
        }
    }

    /// Solve the 2-DOF elliptical cone swing row (speculative when inside, closest-point when
    /// outside).
    fn solve_elliptical_cone(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        quats: (Quaternion, Quaternion, Quaternion),
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        let (a, b) = bodies;
        let (quat_a, q_swing, twist_to_world) = quats;
        let ea = self.sin_swing_y_half_max;
        let eb = self.sin_swing_z_half_max;
        if ea <= TINY_SQ || eb <= TINY_SQ {
            self.swing_y_lower.reset();
            return;
        }
        let ellipse = Ellipse::new(ea, eb);
        let pt = Vec2::new(q_swing.v.y, q_swing.v.z);

        let (axis, gap_c) = if !ellipse.is_inside(pt) {
            let closest = ellipse.closest_point(pt);
            let w_clamped = sqrt(det_max(0.0, 1.0 - closest.x * closest.x - closest.y * closest.y));
            let q_clamped = Quaternion::new(Vec3::new(0.0, closest.x, closest.y), w_clamped);
            let current_x = twist_to_world.rotate(Vec3::X);
            let desired_x = quat_a.mul_quat(q_clamped).rotate(Vec3::X);
            let cross = desired_x.cross(current_x);
            let sin_err = cross.length();
            let cos_err = desired_x.dot(current_x);
            let err_angle = DetMath::atan2(ctx.math, sin_err, cos_err);
            let axis = if sin_err > 1.0e-7 {
                cross.scale(1.0 / sin_err)
            } else {
                // Fallback to ellipse outward normal when angle error is sub-epsilon.
                let ny = closest.x / (ea * ea);
                let nz = closest.y / (eb * eb);
                let n_len = sqrt(ny * ny + nz * nz);
                if n_len > 1.0e-7 {
                    twist_to_world.rotate(Vec3::new(0.0, ny / n_len, nz / n_len))
                } else {
                    self.swing_cone_axis
                }
            };
            (axis, -err_angle)
        } else {
            // Inside the ellipse: compute speculative boundary along the outward ellipse normal
            // (or along the relative angular velocity direction when near the dead center).
            let ea_sq = ea * ea;
            let eb_sq = eb * eb;
            let e_val = (pt.x * pt.x) / ea_sq + (pt.y * pt.y) / eb_sq;
            let (ny, nz) = if e_val > 1.0e-8 {
                let r_e = sqrt(e_val);
                let by = pt.x / r_e;
                let bz = pt.y / r_e;
                let gx = by / ea_sq;
                let gy = bz / eb_sq;
                let g_len = sqrt(gx * gx + gy * gy);
                if g_len > 1.0e-7 {
                    (gx / g_len, gy / g_len)
                } else {
                    (0.0, 0.0)
                }
            } else {
                let w_local = quat_a.inv_rotate(b.w - a.w);
                let w_len = sqrt(w_local.y * w_local.y + w_local.z * w_local.z);
                if w_len > 1.0e-6 {
                    (w_local.y / w_len, w_local.z / w_len)
                } else {
                    self.swing_y_lower.reset();
                    return;
                }
            };
            if ny == 0.0 && nz == 0.0 {
                self.swing_y_lower.reset();
                return;
            }
            // Ray (pt.x + s * ny, pt.y + s * nz) intersection with (y/a)^2 + (z/b)^2 = 1.
            let qa = (ny * ny) / ea_sq + (nz * nz) / eb_sq;
            let qb = (pt.x * ny) / ea_sq + (pt.y * nz) / eb_sq;
            let qc = e_val - 1.0;
            let disc = det_max(0.0, qb * qb - qa * qc);
            let s = if qa > TINY_SQ {
                (-qb + sqrt(disc)) / qa
            } else {
                0.0
            };
            let bx = pt.x + s * ny;
            let by = pt.y + s * nz;
            let b_norm_sq = bx * bx + by * by;
            let (bx, by) = if b_norm_sq > 1.0 {
                let inv = 1.0 / sqrt(b_norm_sq);
                (bx * inv, by * inv)
            } else {
                (bx, by)
            };
            let bw = sqrt(det_max(0.0, 1.0 - bx * bx - by * by));
            let q_bound = Quaternion::new(Vec3::new(0.0, bx, by), bw);
            let current_x = twist_to_world.rotate(Vec3::X);
            let bound_x = quat_a.mul_quat(q_bound).rotate(Vec3::X);
            let cross = current_x.cross(bound_x);
            let sin_gap = cross.length();
            let cos_gap = current_x.dot(bound_x);
            let gap_angle = DetMath::atan2(ctx.math, sin_gap, cos_gap);
            let axis = if sin_gap > 1.0e-7 {
                cross.scale(1.0 / sin_gap)
            } else {
                twist_to_world.rotate(Vec3::new(0.0, ny, nz)).normalize()
            };
            (axis, gap_angle)
        };

        if axis.length_squared() > TINY_SQ {
            self.swing_cone_axis = axis;
        }
        if self.swing_cone_axis.length_squared() <= TINY_SQ {
            self.swing_y_lower.reset();
            return;
        }
        // Positive `swing_y_lower.total_lambda` pushes along `-swing_cone_axis` to decrease swing.
        self.swing_y_lower
            .solve_limit(p, (a, b), -self.swing_cone_axis, gap_c, ctx.inv_h, use_bias);
    }

    /// Approximate world-space angular impulse vector contributed by this part.
    pub(crate) fn angular_impulse(&self, p: &Prep) -> Vec3 {
        let rel_q = p.frame_a.q.inv_mul(p.frame_b.q);
        let (q_swing, _) = swing_twist_x(rel_q);
        let twist_to_world = p.frame_a.q.mul_quat(q_swing);
        let twist_j = Self::twist_jacobian(p.frame_a.q, twist_to_world);
        let mut ang = twist_j.scale(self.twist_lower.total_lambda - self.twist_upper.total_lambda);
        if self.uses_cone_row() {
            ang = mul_sub(ang, self.swing_y_lower.total_lambda, self.swing_cone_axis);
        } else {
            let ay = twist_to_world.rotate(Vec3::Y);
            let az = twist_to_world.rotate(Vec3::Z);
            ang = mul_add(
                ang,
                self.swing_y_lower.total_lambda - self.swing_y_upper.total_lambda,
                ay,
            );
            ang = mul_add(
                ang,
                self.swing_z_lower.total_lambda - self.swing_z_upper.total_lambda,
                az,
            );
        }
        ang
    }
}

impl Field for SwingTwistPart {
    fn put(&self, w: &mut DetWriter) {
        self.swing_type.put(w);
        w.f32(self.twist_min);
        w.f32(self.twist_max);
        w.f32(self.swing_y_min);
        w.f32(self.swing_y_max);
        w.f32(self.swing_z_min);
        w.f32(self.swing_z_max);
        self.twist_lower.put(w);
        self.twist_upper.put(w);
        self.swing_y_lower.put(w);
        self.swing_y_upper.put(w);
        self.swing_z_lower.put(w);
        self.swing_z_upper.put(w);
        self.swing_cone_axis.save(w);
    }

    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            swing_type: SwingType::get(r)?,
            twist_min: r.f32()?,
            twist_max: r.f32()?,
            swing_y_min: r.f32()?,
            swing_y_max: r.f32()?,
            swing_z_min: r.f32()?,
            swing_z_max: r.f32()?,
            twist_lower: AnglePart::get(r)?,
            twist_upper: AnglePart::get(r)?,
            swing_y_lower: AnglePart::get(r)?,
            swing_y_upper: AnglePart::get(r)?,
            swing_z_lower: AnglePart::get(r)?,
            swing_z_upper: AnglePart::get(r)?,
            swing_cone_axis: Vec3::load(r)?,
            ..Self::default()
        })
    }

    fn mix(&self, m: &mut Mix) {
        self.swing_type.mix(m);
        m.f32(self.twist_min);
        m.f32(self.twist_max);
        m.f32(self.swing_y_min);
        m.f32(self.swing_y_max);
        m.f32(self.swing_z_min);
        m.f32(self.swing_z_max);
        self.twist_lower.mix(m);
        self.twist_upper.mix(m);
        self.swing_y_lower.mix(m);
        self.swing_y_upper.mix(m);
        self.swing_z_lower.mix(m);
        self.swing_z_upper.mix(m);
        self.swing_cone_axis.hash_into(m);
    }
}

// ---------------------------------------------------------------------------------------------------
// GearPart (Jolt GearConstraintPart in Soft Step).
// ---------------------------------------------------------------------------------------------------

/// 1-DOF coupled angular soft constraint part (`C_dot = a · w_a + ratio * (b · w_b)`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GearPart {
    /// Accumulated scalar constraint impulse (`N*m*s`).
    pub total_lambda: f32,
}

impl GearPart {
    /// Zero the warm-start impulse.
    pub fn reset(&mut self) {
        self.total_lambda = 0.0;
    }

    #[inline]
    fn gear_mass(p: &Prep, axis_a: Vec3, axis_b: Vec3, ratio: f32) -> (Vec3, Vec3, f32) {
        let g_a = p.inv_i_a.mul_v(axis_a);
        let g_b = p.inv_i_b.mul_v(axis_b);
        let k = axis_a.dot(g_a) + ratio * ratio * axis_b.dot(g_b);
        let eff_mass = if k > TINY_SQ { 1.0 / k } else { 0.0 };
        (g_a, g_b, eff_mass)
    }

    #[inline]
    fn apply(a: &mut BodyState, b: &mut BodyState, g_a: Vec3, g_b: Vec3, ratio: f32, delta: f32) {
        if delta == 0.0 {
            return;
        }
        a.w = mul_add(a.w, delta, g_a);
        b.w = mul_add(b.w, delta * ratio, g_b);
    }

    /// Apply the accumulated gear impulse at the start of a substep.
    pub(crate) fn warm_start(
        &self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        axis_a: Vec3,
        axis_b: Vec3,
        ratio: f32,
    ) {
        if self.total_lambda == 0.0 {
            return;
        }
        let g_a = p.inv_i_a.mul_v(axis_a);
        let g_b = p.inv_i_b.mul_v(axis_b);
        Self::apply(a, b, g_a, g_b, ratio, self.total_lambda);
    }

    /// Solve (`use_bias = true`) or relax (`use_bias = false`) the gear row driving
    /// `a · w_a + ratio * (b · w_b) = 0` and phase error `c` to zero.
    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        axes: (Vec3, Vec3),
        ratio: f32,
        c: f32,
        use_bias: bool,
    ) {
        let (a, b) = bodies;
        let (axis_a, axis_b) = axes;
        let (g_a, g_b, eff_mass) = Self::gear_mass(p, axis_a, axis_b, ratio);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let cdot = axis_a.dot(a.w) + ratio * axis_b.dot(b.w);
        let (bias, ms, is) = if use_bias {
            (
                p.softness.bias_rate * c,
                p.softness.mass_scale,
                p.softness.impulse_scale,
            )
        } else {
            (0.0, 1.0, 0.0)
        };
        let delta = -ms * eff_mass * (cdot + bias) - is * self.total_lambda;
        self.total_lambda += delta;
        Self::apply(a, b, g_a, g_b, ratio, delta);
    }
}

impl Field for GearPart {
    fn put(&self, w: &mut DetWriter) {
        w.f32(self.total_lambda);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            total_lambda: r.f32()?,
        })
    }
    fn mix(&self, m: &mut Mix) {
        m.f32(self.total_lambda);
    }
}

// ---------------------------------------------------------------------------------------------------
// RackAndPinionPart (Jolt RackAndPinionConstraintPart in Soft Step).
// ---------------------------------------------------------------------------------------------------

/// 1-DOF rotation-to-translation soft constraint part (`C_dot = a · w_a - ratio * (b · v_b)`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RackAndPinionPart {
    /// Accumulated scalar constraint impulse (`N*m*s` on pinion, scaled by `ratio` to `N*s` on rack).
    pub total_lambda: f32,
}

impl RackAndPinionPart {
    /// Zero the warm-start impulse.
    pub fn reset(&mut self) {
        self.total_lambda = 0.0;
    }

    #[inline]
    fn rack_mass(p: &Prep, hinge_axis: Vec3, ratio: f32) -> (Vec3, f32) {
        let g_a = p.inv_i_a.mul_v(hinge_axis);
        let k = hinge_axis.dot(g_a) + ratio * ratio * p.inv_mass_b;
        let eff_mass = if k > TINY_SQ { 1.0 / k } else { 0.0 };
        (g_a, eff_mass)
    }

    #[inline]
    fn apply(
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        g_a: Vec3,
        slider_axis: Vec3,
        ratio: f32,
        delta: f32,
    ) {
        if delta == 0.0 {
            return;
        }
        a.w = mul_add(a.w, delta, g_a);
        b.v = mul_sub(b.v, delta * ratio * p.inv_mass_b, slider_axis);
    }

    /// Apply the accumulated rack-and-pinion impulse at the start of a substep.
    pub(crate) fn warm_start(
        &self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        hinge_axis: Vec3,
        slider_axis: Vec3,
        ratio: f32,
    ) {
        if self.total_lambda == 0.0 {
            return;
        }
        let g_a = p.inv_i_a.mul_v(hinge_axis);
        Self::apply(p, a, b, g_a, slider_axis, ratio, self.total_lambda);
    }

    /// Solve (`use_bias = true`) or relax (`use_bias = false`) the rack-and-pinion row driving
    /// `hinge_axis · w_a - ratio * (slider_axis · v_b) = 0` and phase error `c` to zero.
    pub(crate) fn solve(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        axes: (Vec3, Vec3),
        ratio: f32,
        c: f32,
        use_bias: bool,
    ) {
        let (a, b) = bodies;
        let (hinge_axis, slider_axis) = axes;
        let (g_a, eff_mass) = Self::rack_mass(p, hinge_axis, ratio);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let cdot = hinge_axis.dot(a.w) - ratio * slider_axis.dot(b.v);
        let (bias, ms, is) = if use_bias {
            (
                p.softness.bias_rate * c,
                p.softness.mass_scale,
                p.softness.impulse_scale,
            )
        } else {
            (0.0, 1.0, 0.0)
        };
        let delta = -ms * eff_mass * (cdot + bias) - is * self.total_lambda;
        self.total_lambda += delta;
        Self::apply(p, a, b, g_a, slider_axis, ratio, delta);
    }
}

impl Field for RackAndPinionPart {
    fn put(&self, w: &mut DetWriter) {
        w.f32(self.total_lambda);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            total_lambda: r.f32()?,
        })
    }
    fn mix(&self, m: &mut Mix) {
        m.f32(self.total_lambda);
    }
}

// ---------------------------------------------------------------------------------------------------
// DualAxisPart (Jolt DualAxisConstraintPart in Soft Step).
// ---------------------------------------------------------------------------------------------------

/// World-space geometry for one substep of a [`DualAxisPart`] row.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DualAxisGeom {
    /// Body A anchor offset from body A center of mass (`r_a`).
    pub r_a: Vec3,
    /// Unit rope direction on side A (pointing from fixed point A to anchor A).
    pub n_a: Vec3,
    /// Body B anchor offset from body B center of mass (`r_b`).
    pub r_b: Vec3,
    /// Unit rope direction on side B (pointing from fixed point B to anchor B).
    pub n_b: Vec3,
    /// Pulley mechanical advantage ratio (`L = len_a + ratio * len_b`).
    pub ratio: f32,
}

/// 1-DOF dual-axis linear soft constraint part (`C_dot = n_a · v_pa + ratio * (n_b · v_pb)`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DualAxisPart {
    /// Accumulated scalar rope impulse (`N*s` on side A, scaled by `ratio` on side B).
    pub total_lambda: f32,
}

impl DualAxisPart {
    /// Zero the warm-start impulse.
    pub fn reset(&mut self) {
        self.total_lambda = 0.0;
    }

    #[inline]
    fn dual_mass(p: &Prep, g: DualAxisGeom) -> (Vec3, Vec3, Vec3, Vec3, f32) {
        let s_a = g.r_a.cross(g.n_a);
        let s_b = g.r_b.cross(g.n_b);
        let inv_ia_sa = p.inv_i_a.mul_v(s_a);
        let inv_ib_sb = p.inv_i_b.mul_v(s_b);
        let r2 = g.ratio * g.ratio;
        let k_a = p.inv_mass_a * g.n_a.length_squared() + s_a.dot(inv_ia_sa);
        let k_b = p.inv_mass_b * g.n_b.length_squared() + s_b.dot(inv_ib_sb);
        let k = k_a + r2 * k_b;
        let eff_mass = if k > TINY_SQ { 1.0 / k } else { 0.0 };
        (s_a, s_b, inv_ia_sa, inv_ib_sb, eff_mass)
    }

    #[inline]
    fn apply(
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        g: DualAxisGeom,
        inv_ia_sa: Vec3,
        inv_ib_sb: Vec3,
        delta: f32,
    ) {
        if delta == 0.0 {
            return;
        }
        a.v = mul_add(a.v, delta * p.inv_mass_a, g.n_a);
        a.w = mul_add(a.w, delta, inv_ia_sa);
        let delta_b = delta * g.ratio;
        b.v = mul_add(b.v, delta_b * p.inv_mass_b, g.n_b);
        b.w = mul_add(b.w, delta_b, inv_ib_sb);
    }

    /// Apply the accumulated dual-axis impulse at the start of a substep.
    pub(crate) fn warm_start(&self, p: &Prep, a: &mut BodyState, b: &mut BodyState, g: DualAxisGeom) {
        if self.total_lambda == 0.0 {
            return;
        }
        let s_a = g.r_a.cross(g.n_a);
        let s_b = g.r_b.cross(g.n_b);
        let inv_ia_sa = p.inv_i_a.mul_v(s_a);
        let inv_ib_sb = p.inv_i_b.mul_v(s_b);
        Self::apply(p, a, b, g, inv_ia_sa, inv_ib_sb, self.total_lambda);
    }

    /// Solve (`use_bias = true`) or relax (`use_bias = false`) a bilateral locked pulley row
    /// driving `L - target = c` to zero.
    pub(crate) fn solve_locked(
        &mut self,
        p: &Prep,
        a: &mut BodyState,
        b: &mut BodyState,
        g: DualAxisGeom,
        c: f32,
        use_bias: bool,
    ) {
        let (s_a, s_b, inv_ia_sa, inv_ib_sb, eff_mass) = Self::dual_mass(p, g);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let cdot = g.n_a.dot(a.v) + s_a.dot(a.w) + g.ratio * (g.n_b.dot(b.v) + s_b.dot(b.w));
        let (bias, ms, is) = if use_bias {
            (
                p.softness.bias_rate * c,
                p.softness.mass_scale,
                p.softness.impulse_scale,
            )
        } else {
            (0.0, 1.0, 0.0)
        };
        let delta = -ms * eff_mass * (cdot + bias) - is * self.total_lambda;
        self.total_lambda += delta;
        Self::apply(p, a, b, g, inv_ia_sa, inv_ib_sb, delta);
    }

    /// Solve a one-sided upper-length limit (`L <= max_length`), clamping impulse to `(-inf, 0]`.
    pub(crate) fn solve_upper_limit(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        g: DualAxisGeom,
        gap_c: f32,
        inv_h: f32,
        use_bias: bool,
    ) {
        let (a, b) = bodies;
        let (s_a, s_b, inv_ia_sa, inv_ib_sb, eff_mass) = Self::dual_mass(p, g);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let cdot = g.n_a.dot(a.v) + s_a.dot(a.w) + g.ratio * (g.n_b.dot(b.v) + s_b.dot(b.w));
        let (bias, ms, is) = limit_coefficients(gap_c, use_bias, p.softness, inv_h);
        // `gap_c = max_length - L`, so `d(gap_c)/dt = -cdot`; negate impulse sign for `[0, +inf)` clamping.
        let old_pos = -self.total_lambda;
        let raw_pos = -ms * eff_mass * (-cdot + bias) - is * old_pos;
        let new_pos = det_max(0.0, old_pos + raw_pos);
        let new_lambda = -new_pos;
        let delta = new_lambda - self.total_lambda;
        self.total_lambda = new_lambda;
        Self::apply(p, a, b, g, inv_ia_sa, inv_ib_sb, delta);
    }

    /// Solve a one-sided lower-length limit (`L >= min_length`), clamping impulse to `[0, +inf)`.
    pub(crate) fn solve_lower_limit(
        &mut self,
        p: &Prep,
        bodies: (&mut BodyState, &mut BodyState),
        g: DualAxisGeom,
        gap_c: f32,
        inv_h: f32,
        use_bias: bool,
    ) {
        let (a, b) = bodies;
        let (s_a, s_b, inv_ia_sa, inv_ib_sb, eff_mass) = Self::dual_mass(p, g);
        if eff_mass == 0.0 {
            self.total_lambda = 0.0;
            return;
        }
        let cdot = g.n_a.dot(a.v) + s_a.dot(a.w) + g.ratio * (g.n_b.dot(b.v) + s_b.dot(b.w));
        let (bias, ms, is) = limit_coefficients(gap_c, use_bias, p.softness, inv_h);
        let old = self.total_lambda;
        let raw = -ms * eff_mass * (cdot + bias) - is * old;
        let new = det_max(0.0, old + raw);
        let delta = new - old;
        self.total_lambda = new;
        Self::apply(p, a, b, g, inv_ia_sa, inv_ib_sb, delta);
    }
}

impl Field for DualAxisPart {
    fn put(&self, w: &mut DetWriter) {
        w.f32(self.total_lambda);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            total_lambda: r.f32()?,
        })
    }
    fn mix(&self, m: &mut Mix) {
        m.f32(self.total_lambda);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_angle_is_unwrapped_to_the_turn_nearest_the_reference() {
        let turn = 2.0 * PI;
        for (short, reference, want) in [
            (1.0, 1.2, 1.0),
            (-3.0, 3.1, turn - 3.0),
            (3.0, -3.1, 3.0 - turn),
            (0.5, 2.0 * turn, 2.0 * turn + 0.5),
        ] {
            let got = unwrap_near(short, reference);
            assert!((got - want).abs() < 1.0e-5, "{short} near {reference}: {got}");
        }
        assert_eq!(unwrap_near(0.25, f32::NAN), 0.25);
    }
}
