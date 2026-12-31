// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/joint.c and src/joint.h, MIT licence.
//! Joints on the Soft Step solver: the shared joint framework and the core joint types.
//!
//! A joint links two bodies through a local frame on each. Every step the solver prepares each joint
//! once (world-space frames relative to the centers of mass, effective masses, soft coefficients),
//! then per substep warm starts it with last substep's impulses, solves it with position bias and
//! relaxes it without. All joint rows are soft: the bias and softness come from
//! [`make_soft`] with the joint's `constraint_hertz` (clamped to a quarter of the
//! substep rate) and `constraint_damping_ratio`. The step has no position-correction pass.
//! [`crate::World::project_locked_anchors`] and [`crate::World::project_rotation_limits`] are
//! separate opt-in passes and are not part of the step.
//!
//! Joints are stored in creation order under stable ids, reused from a free list like bodies. Each
//! joint takes a graph color with the same rule as contacts: a color never holds two constraints on one
//! dynamic body, and joints that fit no color go to the overflow color, solved first and serially.
//! Within a color the joints run in id order.
//!
//! A joint with a finite `force_threshold` or `torque_threshold` reports a [`JointEvent`] in every step
//! in which its reaction reaches the threshold, in joint id order.
//!
//! Until the world wiring lands the joints step in [`JointHarness`], a standalone stepper with bodies,
//! gravity and joints but no contacts.

pub mod cone;
mod distance;
pub mod gear;
mod harness;
pub mod motor;
mod motor_settings;
pub mod part;
pub mod path;
mod prismatic;
pub mod pulley;
pub mod rack_and_pinion;
mod revolute;
pub mod six_dof;
mod spherical;
pub mod swing_twist;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_r1;
#[cfg(test)]
mod tests_s5b;
mod weld;
mod wheel;

pub use cone::ConeJointDef;
pub use distance::DistanceJointDef;
pub use gear::GearJointDef;
pub use harness::{HarnessBodyDef, HarnessBodyId, JointHarness};
pub use motor::MotorJointDef;
pub use motor_settings::{MotorSettings, MotorState, SpringMode, SpringSettings};
pub use part::SwingType;
pub use path::{HermitePath, PathJointDef, PathPoint, PathRotationConstraintType, PathSample};
pub use prismatic::PrismaticJointDef;
pub use pulley::PulleyJointDef;
pub use rack_and_pinion::RackAndPinionJointDef;
pub use revolute::RevoluteJointDef;
pub use six_dof::{SixDofAxis, SixDofJointDef};
pub use spherical::SphericalJointDef;
pub use swing_twist::SwingTwistJointDef;
pub use weld::WeldJointDef;
pub use wheel::WheelJointDef;

use crate::body::NULL;
use crate::constants::{GRAPH_COLOR_COUNT, OVERFLOW_INDEX, PI};
use crate::det_math::DetMath;
use crate::float::{det_max_f64, det_min};
use crate::graph::ConstraintGraph;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Mat3, Matrix2, Quaternion, TINY_SQ, Transform, Vec2, Vec3, mul_add, mul_sub};
use crate::solver::{BodyState, Softness, make_soft};
use crate::state::{DetReader, DetStateError, DetWriter};

use cone::ConeJoint;
use distance::DistanceJoint;
use gear::GearJoint;
use motor::MotorJoint;
use path::PathJoint;
use prismatic::PrismaticJoint;
use pulley::PulleyJoint;
use rack_and_pinion::RackAndPinionJoint;
use revolute::RevoluteJoint;
use six_dof::SixDofJoint;
use spherical::SphericalJoint;
use swing_twist::SwingTwistJoint;
use weld::WeldJoint;
use wheel::WheelJoint;

/// A joint's stable id: its index in creation order, reused after the joint is destroyed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JointId(pub i32);

/// The joint kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JointType {
    /// Keeps a distance (rigid, spring, limits and motor) between two anchor points.
    Distance,
    /// Only stops the two bodies colliding; applies no impulse.
    Filter,
    /// Drives the relative velocity and pose of body B toward targets.
    Motor,
    /// One translation along the frame-A x axis, no rotation.
    Prismatic,
    /// One rotation about the frame-A z axis.
    Revolute,
    /// A ball and socket with a swing cone and twist limits.
    Spherical,
    /// Holds two bodies at a fixed relative pose, optionally soft.
    Weld,
    /// A suspension along the frame-A x axis, spin about the frame-B z axis, optional steering.
    Wheel,
    /// A ball-and-socket point constraint with a cone half-angle limit on the frames' X axes.
    Cone,
    /// A ball-and-socket with elliptical cone or pyramid swing limits, twist limits, friction and motors.
    SwingTwist,
    /// A D6 joint with independent free, limited, or locked translation and rotation axes, friction and drives.
    SixDof,
    /// Couples rotation of two bodies about their local X axes by a gear ratio.
    Gear,
    /// Couples rotation of body A (pinion) with translation of body B (rack).
    RackAndPinion,
    /// Links two bodies by a rope running over two fixed world-space pulley points.
    Pulley,
    /// Constrains body B to follow a piecewise cubic Hermite spline path attached to body A.
    Path,
}

/// Settings shared by every joint type (Box3D's `b3JointDef`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JointDef {
    /// The joint frame on body A, in body A's local space.
    pub local_frame_a: Transform,
    /// The joint frame on body B, in body B's local space.
    pub local_frame_b: Transform,
    /// Force at which the joint reports a [`JointEvent`] (newtons); `f32::MAX` never reports.
    pub force_threshold: f32,
    /// Torque at which the joint reports a [`JointEvent`] (newton-meters); `f32::MAX` never reports.
    pub torque_threshold: f32,
    /// Stiffness of the joint's hard rows, in hertz, clamped each step to a quarter of the substep rate.
    pub constraint_hertz: f32,
    /// Damping ratio of the joint's hard rows (non-dimensional).
    pub constraint_damping_ratio: f32,
    /// Whether the two bodies still collide with each other.
    pub collide_connected: bool,
    /// Opaque value returned in [`JointEvent`].
    pub user_data: u64,
}

impl Default for JointDef {
    fn default() -> Self {
        Self {
            local_frame_a: Transform::IDENTITY,
            local_frame_b: Transform::IDENTITY,
            force_threshold: f32::MAX,
            torque_threshold: f32::MAX,
            constraint_hertz: JointProfile::DEFAULT.constraint_hertz,
            constraint_damping_ratio: JointProfile::DEFAULT.constraint_damping_ratio,
            collide_connected: false,
            user_data: 0,
        }
    }
}

/// Solver substep and hard-row tuning preset for a joint workload (ADR-14228).
///
/// Hard joint rows clamp [`JointDef::constraint_hertz`] to a quarter of the substep rate
/// (`0.25 * substeps / dt`), so tighter joint limits require more substeps per step. Per-step
/// solver work scales linearly with `substeps`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JointProfile {
    /// Substeps per step (4 for the default profile).
    pub substeps: u32,
    /// Hard-row stiffness in hertz ([`JointDef::constraint_hertz`]).
    pub constraint_hertz: f32,
    /// Hard-row damping ratio ([`JointDef::constraint_damping_ratio`]).
    pub constraint_damping_ratio: f32,
}

impl JointProfile {
    /// Default Box3D tuning at a 60 Hz step: 4 substeps, 60 Hz hard rows, damping ratio 2.0.
    pub const DEFAULT: Self = Self {
        substeps: 4,
        constraint_hertz: 60.0,
        constraint_damping_ratio: 2.0,
    };

    /// Joint-heavy preset for ragdolls and long limited chains at a 60 Hz step (ADR-14228).
    ///
    /// Runs 6 substeps per 60 Hz step (1.5x the default substep cost) with 90 Hz hard rows
    /// (the quarter-substep-rate clamp at 6 substeps and 60 Hz) and Box3D's default damping
    /// ratio (2.0), keeping the single solve and single relax pass per substep. Meets the
    /// late-window 50 m/s hit bar (under 2 degrees past a limit and under 1 cm anchor
    /// separation from 0.25 s after impact) on the 20-link revolute chain, the 20-link
    /// spherical chain, and the ragdoll.
    pub const JOINT_HEAVY: Self = Self {
        substeps: 6,
        constraint_hertz: 90.0,
        constraint_damping_ratio: 2.0,
    };

    /// Apply this profile's hard-row stiffness and damping ratio to `def`.
    #[must_use]
    pub const fn apply_to(self, mut def: JointDef) -> JointDef {
        def.constraint_hertz = self.constraint_hertz;
        def.constraint_damping_ratio = self.constraint_damping_ratio;
        def
    }
}

impl Default for JointProfile {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A joint whose reaction reached its force or torque threshold during the last step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JointEvent {
    /// The joint.
    pub joint_id: JointId,
    /// The joint's [`JointDef::user_data`].
    pub user_data: u64,
}

/// Why a joint could not be created or changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JointError {
    /// A body id is not a live body.
    InvalidBody,
    /// Both ends are the same body.
    SameBody,
    /// A def value is NaN, infinite where a finite value is required, or negative where it must not be.
    InvalidDef,
    /// The joint id is not a live joint.
    InvalidJoint,
}

impl std::fmt::Display for JointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidBody => "joint body is not a live body",
            Self::SameBody => "joint links a body to itself",
            Self::InvalidDef => "joint def holds an invalid value",
            Self::InvalidJoint => "joint id is not a live joint",
        })
    }
}

impl std::error::Error for JointError {}

impl JointDef {
    pub(crate) fn is_valid(&self) -> bool {
        let valid_transform = |t: Transform| t.p.is_finite() && valid_unit_quaternion(t.q);
        valid_transform(self.local_frame_a)
            && valid_transform(self.local_frame_b)
            && valid_non_negative(self.force_threshold)
            && valid_non_negative(self.torque_threshold)
            && valid_non_negative(self.constraint_hertz)
            && valid_non_negative(self.constraint_damping_ratio)
    }
}

/// Box3D's `b3IsValidQuat`: finite components and squared length within `20 * f32::EPSILON` of 1.
pub(crate) fn valid_unit_quaternion(q: Quaternion) -> bool {
    if !q.v.is_finite() || !q.s.is_finite() {
        return false;
    }
    let qq = q.v.x * q.v.x + q.v.y * q.v.y + q.v.z * q.v.z + q.s * q.s;
    1.0 - 20.0 * f32::EPSILON < qq && qq < 1.0 + 20.0 * f32::EPSILON
}

/// Box3D's `b3IsValidFloat(x) && x >= 0` (`f32::MAX` passes).
fn valid_non_negative(x: f32) -> bool {
    x.is_finite() && x >= 0.0
}

// ---------------------------------------------------------------------------------------------------
// Step plumbing shared by the joint types.
// ---------------------------------------------------------------------------------------------------

/// What prepare reads from one body.
#[derive(Clone, Copy, Debug)]
pub(crate) struct JointBody {
    /// Body origin and rotation at the start of the step.
    pub transform: Transform,
    /// World center of mass at the start of the step.
    pub center: Vec3,
    /// Center of mass in body space.
    pub local_center: Vec3,
    pub inv_mass: f32,
    pub inv_inertia_world: Mat3,
    /// Index of the body's solver state, or [`NULL`] for a body that has none (static).
    pub state_index: i32,
}

/// Step constants the joint functions read (the joint part of Box3D's `b3StepContext`).
pub(crate) struct JointContext<'a> {
    /// Substep.
    pub h: f32,
    /// Inverse substep.
    pub inv_h: f32,
    pub enable_warm_starting: bool,
    pub math: &'a dyn DetMath,
}

/// Per-step values every joint type computes in prepare (the base half of Box3D's `b3JointSim`). Never
/// saved: prepare recomputes them at the start of every step.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Prep {
    pub inv_mass_a: f32,
    pub inv_mass_b: f32,
    pub inv_i_a: Mat3,
    pub inv_i_b: Mat3,
    pub index_a: i32,
    pub index_b: i32,
    pub fixed_rotation: bool,
    pub softness: Softness,
    /// Frame A: rotation in world space, origin relative to body A's center of mass.
    pub frame_a: Transform,
    /// Frame B: rotation in world space, origin relative to body B's center of mass.
    pub frame_b: Transform,
    /// `center_b - center_a` at the start of the step.
    pub delta_center: Vec3,
    /// World center of mass of body A at the start of the step.
    pub center_a: Vec3,
    /// World center of mass of body B at the start of the step.
    pub center_b: Vec3,
}

/// Speculative and soft coefficients for a one-sided limit row: a positive gap becomes a speculative
/// bias with no softness; a penetrated limit is soft while biased and rigid without bias.
pub(crate) fn limit_coefficients(c: f32, use_bias: bool, soft: Softness, inv_h: f32) -> (f32, f32, f32) {
    if c > 0.0 {
        (c * inv_h, 1.0, 0.0)
    } else if use_bias {
        (soft.bias_rate * c, soft.mass_scale, soft.impulse_scale)
    } else {
        (0.0, 1.0, 0.0)
    }
}

/// Box3D's `b3DotQuat`.
pub(crate) fn dot_quat(a: Quaternion, b: Quaternion) -> f32 {
    a.v.x * b.v.x + a.v.y * b.v.y + a.v.z * b.v.z + a.s * b.s
}

/// Box3D's `b3NegateQuat`.
pub(crate) fn negate_quat(q: Quaternion) -> Quaternion {
    Quaternion::new(Vec3::new(-q.v.x, -q.v.y, -q.v.z), -q.s)
}

/// Box3D's `b3Blend3`: `s a + t b + u c`.
pub(crate) fn blend3(s: f32, a: Vec3, t: f32, b: Vec3, u: f32, c: Vec3) -> Vec3 {
    Vec3::new(
        s * a.x + t * b.x + u * c.x,
        s * a.y + t * b.y + u * c.y,
        s * a.z + t * b.z + u * c.z,
    )
}

/// Box3D's `b3Solve2` for a positive semi-definite `m`: zero when the determinant is at most
/// [`TINY_SQ`].
pub(crate) fn solve2(m: Matrix2, b: Vec2) -> Vec2 {
    let det = m.cx.x * m.cy.y - m.cy.x * m.cx.y;
    if det.is_finite() && det > TINY_SQ {
        let inv_det = 1.0 / det;
        return Vec2::new(
            inv_det * m.cy.y * b.x - inv_det * m.cy.x * b.y,
            -inv_det * m.cx.y * b.x + inv_det * m.cx.x * b.y,
        );
    }
    solve2_wide(m, b)
}

/// Below this fraction of the largest entry's power a determinant is rounding noise of its `f32`
/// entries, and the matrix counts as singular.
const SINGULAR_DET: f64 = 1.0e-5;

/// [`solve2`] in `f64`, for masses whose determinant leaves the range of `f32`; zero when `m` is
/// singular.
#[cold]
fn solve2_wide(m: Matrix2, b: Vec2) -> Vec2 {
    let [xx, xy, yx, yy] = [m.cx.x, m.cx.y, m.cy.x, m.cy.y].map(f64::from);
    let (bx, by) = (f64::from(b.x), f64::from(b.y));
    let det = xx * yy - yx * xy;
    let scale = [xx, xy, yx, yy].iter().fold(0.0, |s, k| det_max_f64(s, k.abs()));
    if det.is_nan() || det <= SINGULAR_DET * scale * scale {
        return Vec2::new(0.0, 0.0);
    }
    Vec2::new(
        ((yy * bx - yx * by) / det) as f32,
        ((xx * by - xy * bx) / det) as f32,
    )
}

/// Box3D's `b3SolvePointConstraint`: `K⁻¹ rhs` for the point-to-point mass
/// `K = (mA + mB) I - [rA]× iA [rA]× - [rB]× iB [rB]×`, zero when `K` is singular.
pub(crate) fn solve_point_constraint(
    m_a: f32,
    m_b: f32,
    i_a: Mat3,
    i_b: Mat3,
    r_a: Vec3,
    r_b: Vec3,
    rhs: Vec3,
) -> Vec3 {
    let axy = r_a.z * i_a.cy.y - r_a.y * i_a.cz.y;
    let axz = r_a.z * i_a.cy.z - r_a.y * i_a.cz.z;
    let ay = i_a.cz.scale(r_a.x) - i_a.cx.scale(r_a.z);
    let az = i_a.cx.scale(r_a.y) - i_a.cy.scale(r_a.x);

    let bxy = r_b.z * i_b.cy.y - r_b.y * i_b.cz.y;
    let bxz = r_b.z * i_b.cy.z - r_b.y * i_b.cz.z;
    let by = i_b.cz.scale(r_b.x) - i_b.cx.scale(r_b.z);
    let bz = i_b.cx.scale(r_b.y) - i_b.cy.scale(r_b.x);

    let m = m_a + m_b;
    let kxx = (axy * r_a.z - axz * r_a.y) + (bxy * r_b.z - bxz * r_b.y) + m;
    let kyy = (ay.z * r_a.x - ay.x * r_a.z) + (by.z * r_b.x - by.x * r_b.z) + m;
    let kzz = (az.x * r_a.y - az.y * r_a.x) + (bz.x * r_b.y - bz.y * r_b.x) + m;
    let kxy = (ay.y * r_a.z - ay.z * r_a.y) + (by.y * r_b.z - by.z * r_b.y);
    let kxz = (az.y * r_a.z - az.z * r_a.y) + (bz.y * r_b.z - bz.z * r_b.y);
    let kyz = (az.z * r_a.x - az.x * r_a.z) + (bz.z * r_b.x - bz.x * r_b.z);

    let cxx = kyy * kzz - kyz * kyz;
    let cyy = kxx * kzz - kxz * kxz;
    let czz = kxx * kyy - kxy * kxy;
    let cxy = kxz * kyz - kxy * kzz;
    let cxz = kxy * kyz - kyy * kxz;
    let cyz = kxy * kxz - kxx * kyz;

    let det = kxx * cxx + kxy * cxy + kxz * cxz;
    if det.is_finite() && det.abs() > TINY_SQ {
        let inv_det = 1.0 / det;
        return Vec3::new(
            inv_det * (cxx * rhs.x + cxy * rhs.y + cxz * rhs.z),
            inv_det * (cxy * rhs.x + cyy * rhs.y + cyz * rhs.z),
            inv_det * (cxz * rhs.x + cyz * rhs.y + czz * rhs.z),
        );
    }
    solve3_wide([kxx, kyy, kzz, kxy, kxz, kyz], rhs)
}

/// `K⁻¹ rhs` in `f64` for a symmetric `K` given as `[xx, yy, zz, xy, xz, yz]`, for masses whose
/// determinant leaves the range of `f32`; zero when `K` is singular.
#[cold]
fn solve3_wide(k: [f32; 6], rhs: Vec3) -> Vec3 {
    let [kxx, kyy, kzz, kxy, kxz, kyz] = k.map(f64::from);
    let cxx = kyy * kzz - kyz * kyz;
    let cyy = kxx * kzz - kxz * kxz;
    let czz = kxx * kyy - kxy * kxy;
    let cxy = kxz * kyz - kxy * kzz;
    let cxz = kxy * kyz - kyy * kxz;
    let cyz = kxy * kxz - kxx * kyz;
    let det = kxx * cxx + kxy * cxy + kxz * cxz;
    let scale = [kxx, kyy, kzz, kxy, kxz, kyz]
        .iter()
        .fold(0.0, |s, k| det_max_f64(s, k.abs()));
    if det.is_nan() || det.abs() <= SINGULAR_DET * scale * scale * scale {
        return Vec3::ZERO;
    }
    let [x, y, z] = rhs.to_array().map(f64::from);
    Vec3::new(
        ((cxx * x + cxy * y + cxz * z) / det) as f32,
        ((cxy * x + cyy * y + cyz * z) / det) as f32,
        ((cxz * x + cyz * y + czz * z) / det) as f32,
    )
}

/// Box3D's `b3DeltaQuatToRotation`: the pseudo angular velocity `2 (target - q) conj(q)` that turns
/// `q` toward `target`, with `q`'s polarity matched to `target` first.
pub(crate) fn delta_quat_to_rotation(q: Quaternion, target: Quaternion) -> Vec3 {
    let s = if dot_quat(q, target) < 0.0 {
        negate_quat(q)
    } else {
        q
    };
    let diff = Quaternion::new(target.v - s.v, target.s - s.s);
    let product = diff.mul_quat(s.conjugate());
    product.v.scale(2.0)
}

/// Box3D's `b3GetTwistAngle`: the rotation about z, in `[-π, π]` for either polarity of `q`.
pub(crate) fn twist_angle(q: Quaternion, math: &dyn DetMath) -> f32 {
    let twist = if q.s < 0.0 {
        DetMath::atan2(math, -q.v.z, -q.s)
    } else {
        DetMath::atan2(math, q.v.z, q.s)
    };
    twist * 2.0
}

/// Box3D's `b3GetSwingAngle`: the angle between the two z axes, in `[0, π]`.
pub(crate) fn swing_angle(q: Quaternion, math: &dyn DetMath) -> f32 {
    let x = crate::linalg::sqrt(q.v.z * q.v.z + q.s * q.s);
    let y = crate::linalg::sqrt(q.v.x * q.v.x + q.v.y * q.v.y);
    2.0 * DetMath::atan2(math, y, x)
}

/// Box3D's `b3UnwindAngle`: any angle into `[-π, π]` by the exact IEEE remainder.
pub(crate) fn unwind_angle(radians: f32) -> f32 {
    crate::linalg::remainder(radians, 2.0 * PI)
}

/// Clamp a limit angle into `[-0.99π, 0.99π]`.
pub(crate) fn clamp_limit_angle(a: f32) -> f32 {
    crate::float::det_clamp(a, -0.99 * PI, 0.99 * PI)
}

/// `0.5 rotate(q, rel.s e + rel.v × e)`: the revolute and wheel perpendicular angular axes.
pub(crate) fn perp_axis(q: Quaternion, rel: Quaternion, e: Vec3) -> Vec3 {
    q.rotate(e.scale(rel.s) + rel.v.cross(e)).scale(0.5)
}

/// The linear half of a point impulse on body A (minus) and body B (plus).
pub(crate) fn apply_point_impulse(
    p: &Prep,
    a: &mut BodyState,
    b: &mut BodyState,
    r_a: Vec3,
    r_b: Vec3,
    impulse: Vec3,
) {
    a.v = mul_sub(a.v, p.inv_mass_a, impulse);
    a.w -= p.inv_i_a.mul_v(r_a.cross(impulse));
    b.v = mul_add(b.v, p.inv_mass_b, impulse);
    b.w += p.inv_i_b.mul_v(r_b.cross(impulse));
}

// ---------------------------------------------------------------------------------------------------
// Saved fields.
// ---------------------------------------------------------------------------------------------------

/// A value a joint saves and hashes field by field.
pub(crate) trait Field: Sized {
    fn put(&self, w: &mut DetWriter);
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError>;
    fn mix(&self, m: &mut Mix);
}

impl Field for f32 {
    fn put(&self, w: &mut DetWriter) {
        w.f32(*self);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        r.f32()
    }
    fn mix(&self, m: &mut Mix) {
        m.f32(*self);
    }
}

impl Field for bool {
    fn put(&self, w: &mut DetWriter) {
        w.bool(*self);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        r.bool()
    }
    fn mix(&self, m: &mut Mix) {
        m.u64(u64::from(*self));
    }
}

impl Field for Vec3 {
    fn put(&self, w: &mut DetWriter) {
        self.save(w);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Vec3::load(r)
    }
    fn mix(&self, m: &mut Mix) {
        self.hash_into(m);
    }
}

impl Field for Vec2 {
    fn put(&self, w: &mut DetWriter) {
        w.f32(self.x);
        w.f32(self.y);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Vec2::new(r.f32()?, r.f32()?))
    }
    fn mix(&self, m: &mut Mix) {
        self.hash_into(m);
    }
}

impl Field for Quaternion {
    fn put(&self, w: &mut DetWriter) {
        self.save(w);
    }
    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Quaternion::load(r)
    }
    fn mix(&self, m: &mut Mix) {
        self.hash_into(m);
    }
}

/// Generate `save_fields`, `load_fields` and `hash_fields` for the listed fields, in list order.
macro_rules! saved_fields {
    ($ty:ident { $($f:ident),* $(,)? }) => {
        impl $ty {
            pub(crate) fn save_fields(&self, w: &mut $crate::state::DetWriter) {
                $( $crate::joint::Field::put(&self.$f, w); )*
            }
            pub(crate) fn load_fields(
                &mut self,
                r: &mut $crate::state::DetReader<'_>,
            ) -> Result<(), $crate::state::DetStateError> {
                $( self.$f = $crate::joint::Field::get(r)?; )*
                Ok(())
            }
            pub(crate) fn hash_fields(&self, m: &mut $crate::hash::Mix) {
                $( $crate::joint::Field::mix(&self.$f, m); )*
            }
        }
    };
}
pub(crate) use saved_fields;

// ---------------------------------------------------------------------------------------------------
// The joint and the joint store.
// ---------------------------------------------------------------------------------------------------

/// The type-specific half of a joint: settings, accumulated impulses and prepared values.
#[derive(Clone, Debug)]
pub(crate) enum JointKind {
    Distance(DistanceJoint),
    Filter,
    Motor(MotorJoint),
    Prismatic(PrismaticJoint),
    Revolute(RevoluteJoint),
    Spherical(SphericalJoint),
    Weld(WeldJoint),
    Wheel(WheelJoint),
    Cone(ConeJoint),
    SwingTwist(Box<SwingTwistJoint>),
    SixDof(Box<SixDofJoint>),
    Gear(GearJoint),
    RackAndPinion(RackAndPinionJoint),
    Pulley(PulleyJoint),
    Path(Box<PathJoint>),
}

impl JointKind {
    pub(crate) fn from_distance(def: &DistanceJointDef) -> Result<Self, JointError> {
        DistanceJoint::from_def(def).map(Self::Distance)
    }
    pub(crate) fn from_motor(def: &MotorJointDef) -> Result<Self, JointError> {
        MotorJoint::from_def(def).map(Self::Motor)
    }
    pub(crate) fn from_prismatic(def: &PrismaticJointDef) -> Result<Self, JointError> {
        PrismaticJoint::from_def(def).map(Self::Prismatic)
    }
    pub(crate) fn from_revolute(def: &RevoluteJointDef) -> Result<Self, JointError> {
        RevoluteJoint::from_def(def).map(Self::Revolute)
    }
    pub(crate) fn from_spherical(def: &SphericalJointDef) -> Result<Self, JointError> {
        SphericalJoint::from_def(def).map(Self::Spherical)
    }
    pub(crate) fn from_weld(def: &WeldJointDef) -> Result<Self, JointError> {
        WeldJoint::from_def(def).map(Self::Weld)
    }
    pub(crate) fn from_wheel(def: &WheelJointDef) -> Result<Self, JointError> {
        WheelJoint::from_def(def).map(Self::Wheel)
    }
    pub(crate) fn from_cone(def: &ConeJointDef) -> Result<Self, JointError> {
        ConeJoint::from_def(def).map(Self::Cone)
    }
    pub(crate) fn from_swing_twist(def: &SwingTwistJointDef) -> Result<Self, JointError> {
        SwingTwistJoint::from_def(def).map(|j| Self::SwingTwist(Box::new(j)))
    }
    pub(crate) fn from_six_dof(def: &SixDofJointDef) -> Result<Self, JointError> {
        SixDofJoint::from_def(def).map(|j| Self::SixDof(Box::new(j)))
    }
    pub(crate) fn from_gear(def: &GearJointDef) -> Result<Self, JointError> {
        GearJoint::from_def(def).map(Self::Gear)
    }
    pub(crate) fn from_rack_and_pinion(def: &RackAndPinionJointDef) -> Result<Self, JointError> {
        RackAndPinionJoint::from_def(def).map(Self::RackAndPinion)
    }
    pub(crate) fn from_pulley(def: &PulleyJointDef) -> Result<Self, JointError> {
        PulleyJoint::from_def(def).map(Self::Pulley)
    }
    pub(crate) fn from_path(def: &PathJointDef) -> Result<Self, JointError> {
        PathJoint::from_def(def).map(|j| Self::Path(Box::new(j)))
    }

    pub(crate) fn joint_type(&self) -> JointType {
        match self {
            Self::Distance(_) => JointType::Distance,
            Self::Filter => JointType::Filter,
            Self::Motor(_) => JointType::Motor,
            Self::Prismatic(_) => JointType::Prismatic,
            Self::Revolute(_) => JointType::Revolute,
            Self::Spherical(_) => JointType::Spherical,
            Self::Weld(_) => JointType::Weld,
            Self::Wheel(_) => JointType::Wheel,
            Self::Cone(_) => JointType::Cone,
            Self::SwingTwist(_) => JointType::SwingTwist,
            Self::SixDof(_) => JointType::SixDof,
            Self::Gear(_) => JointType::Gear,
            Self::RackAndPinion(_) => JointType::RackAndPinion,
            Self::Pulley(_) => JointType::Pulley,
            Self::Path(_) => JointType::Path,
        }
    }

    fn tag(&self) -> u8 {
        match self {
            Self::Distance(_) => 0,
            Self::Filter => 1,
            Self::Motor(_) => 2,
            Self::Prismatic(_) => 3,
            Self::Revolute(_) => 4,
            Self::Spherical(_) => 5,
            Self::Weld(_) => 6,
            Self::Wheel(_) => 7,
            Self::Cone(_) => 8,
            Self::SwingTwist(_) => 9,
            Self::SixDof(_) => 10,
            Self::Gear(_) => 11,
            Self::RackAndPinion(_) => 12,
            Self::Pulley(_) => 13,
            Self::Path(_) => 14,
        }
    }

    fn save(&self, w: &mut DetWriter) {
        w.u8(self.tag());
        match self {
            Self::Distance(j) => j.save_fields(w),
            Self::Filter => {}
            Self::Motor(j) => j.save_fields(w),
            Self::Prismatic(j) => j.save_fields(w),
            Self::Revolute(j) => j.save_fields(w),
            Self::Spherical(j) => j.save_fields(w),
            Self::Weld(j) => j.save_fields(w),
            Self::Wheel(j) => j.save_fields(w),
            Self::Cone(j) => j.save_fields(w),
            Self::SwingTwist(j) => j.save_fields(w),
            Self::SixDof(j) => j.save_fields(w),
            Self::Gear(j) => j.save_fields(w),
            Self::RackAndPinion(j) => j.save_fields(w),
            Self::Pulley(j) => j.save_fields(w),
            Self::Path(j) => j.save_fields(w),
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(match r.u8()? {
            0 => {
                let mut j = DistanceJoint::default();
                j.load_fields(r)?;
                Self::Distance(j)
            }
            1 => Self::Filter,
            2 => {
                let mut j = MotorJoint::default();
                j.load_fields(r)?;
                Self::Motor(j)
            }
            3 => {
                let mut j = PrismaticJoint::default();
                j.load_fields(r)?;
                Self::Prismatic(j)
            }
            4 => {
                let mut j = RevoluteJoint::default();
                j.load_fields(r)?;
                Self::Revolute(j)
            }
            5 => {
                let mut j = SphericalJoint::default();
                j.load_fields(r)?;
                Self::Spherical(j)
            }
            6 => {
                let mut j = WeldJoint::default();
                j.load_fields(r)?;
                Self::Weld(j)
            }
            7 => {
                let mut j = WheelJoint::default();
                j.load_fields(r)?;
                Self::Wheel(j)
            }
            8 => {
                let mut j = ConeJoint::default();
                j.load_fields(r)?;
                Self::Cone(j)
            }
            9 => {
                let mut j = SwingTwistJoint::default();
                j.load_fields(r)?;
                Self::SwingTwist(Box::new(j))
            }
            10 => {
                let mut j = SixDofJoint::default();
                j.load_fields(r)?;
                Self::SixDof(Box::new(j))
            }
            11 => {
                let mut j = GearJoint::default();
                j.load_fields(r)?;
                Self::Gear(j)
            }
            12 => {
                let mut j = RackAndPinionJoint::default();
                j.load_fields(r)?;
                Self::RackAndPinion(j)
            }
            13 => {
                let mut j = PulleyJoint::default();
                j.load_fields(r)?;
                Self::Pulley(j)
            }
            14 => {
                let mut j = PathJoint::default();
                j.load_fields(r)?;
                Self::Path(Box::new(j))
            }
            t => return Err(DetStateError::bad_value(format_args!("joint type tag {t}"))),
        })
    }

    fn hash_into(&self, m: &mut Mix) {
        m.u64(u64::from(self.tag()));
        match self {
            Self::Distance(j) => j.hash_fields(m),
            Self::Filter => {}
            Self::Motor(j) => j.hash_fields(m),
            Self::Prismatic(j) => j.hash_fields(m),
            Self::Revolute(j) => j.hash_fields(m),
            Self::Spherical(j) => j.hash_fields(m),
            Self::Weld(j) => j.hash_fields(m),
            Self::Wheel(j) => j.hash_fields(m),
            Self::Cone(j) => j.hash_fields(m),
            Self::SwingTwist(j) => j.hash_fields(m),
            Self::SixDof(j) => j.hash_fields(m),
            Self::Gear(j) => j.hash_fields(m),
            Self::RackAndPinion(j) => j.hash_fields(m),
            Self::Pulley(j) => j.hash_fields(m),
            Self::Path(j) => j.hash_fields(m),
        }
    }
}

/// One joint (Box3D's `b3Joint` plus `b3JointSim`).
#[derive(Clone, Debug)]
pub(crate) struct Joint {
    pub body_a: i32,
    pub body_b: i32,
    pub local_frame_a: Transform,
    pub local_frame_b: Transform,
    pub force_threshold: f32,
    pub torque_threshold: f32,
    pub constraint_hertz: f32,
    pub constraint_damping_ratio: f32,
    pub collide_connected: bool,
    pub enabled: bool,
    pub user_data: u64,
    /// Graph color, or [`NULL`] while the joint is outside the graph (disabled, or on no dynamic body).
    pub color: i32,
    pub kind: JointKind,
    /// Recomputed by prepare every step.
    pub prep: Prep,
}

impl Joint {
    fn save(&self, w: &mut DetWriter) {
        w.i32(self.body_a);
        w.i32(self.body_b);
        self.local_frame_a.p.save(w);
        self.local_frame_a.q.save(w);
        self.local_frame_b.p.save(w);
        self.local_frame_b.q.save(w);
        w.f32(self.force_threshold);
        w.f32(self.torque_threshold);
        w.f32(self.constraint_hertz);
        w.f32(self.constraint_damping_ratio);
        w.bool(self.collide_connected);
        w.bool(self.enabled);
        w.u64(self.user_data);
        w.i32(self.color);
        self.kind.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let body_a = r.i32()?;
        let body_b = r.i32()?;
        let local_frame_a = Transform::new(Vec3::load(r)?, Quaternion::load(r)?);
        let local_frame_b = Transform::new(Vec3::load(r)?, Quaternion::load(r)?);
        let force_threshold = r.f32()?;
        let torque_threshold = r.f32()?;
        let constraint_hertz = r.f32()?;
        let constraint_damping_ratio = r.f32()?;
        let collide_connected = r.bool()?;
        let enabled = r.bool()?;
        let user_data = r.u64()?;
        let color = r.i32()?;
        if color != NULL && !(0..GRAPH_COLOR_COUNT as i32).contains(&color) {
            return Err(DetStateError::bad_value(format_args!("joint color {color}")));
        }
        if body_a < 0 || body_b < 0 || body_a == body_b {
            return Err(DetStateError::bad_value("joint bodies"));
        }
        let kind = JointKind::load(r)?;
        Ok(Self {
            body_a,
            body_b,
            local_frame_a,
            local_frame_b,
            force_threshold,
            torque_threshold,
            constraint_hertz,
            constraint_damping_ratio,
            collide_connected,
            enabled,
            user_data,
            color,
            kind,
            prep: Prep::default(),
        })
    }

    fn build_prep(&self, a: &JointBody, b: &JointBody, ctx: &JointContext<'_>) -> Prep {
        let hertz = det_min(self.constraint_hertz, 0.25 * ctx.inv_h);
        let inv_sum = a.inv_inertia_world.add_m(b.inv_inertia_world);
        Prep {
            inv_mass_a: a.inv_mass,
            inv_mass_b: b.inv_mass,
            inv_i_a: a.inv_inertia_world,
            inv_i_b: b.inv_inertia_world,
            index_a: a.state_index,
            index_b: b.state_index,
            fixed_rotation: inv_sum.determinant() < TINY_SQ,
            softness: make_soft(hertz, self.constraint_damping_ratio, ctx.h),
            frame_a: Transform::new(
                a.transform.q.rotate(self.local_frame_a.p - a.local_center),
                a.transform.q.mul_quat(self.local_frame_a.q),
            ),
            frame_b: Transform::new(
                b.transform.q.rotate(self.local_frame_b.p - b.local_center),
                b.transform.q.mul_quat(self.local_frame_b.q),
            ),
            delta_center: b.center - a.center,
            center_a: a.center,
            center_b: b.center,
        }
    }

    /// Box3D's `b3PrepareJoint` and the shared head of every `b3Prepare*Joint`.
    pub(crate) fn prepare(&mut self, a: &JointBody, b: &JointBody, ctx: &JointContext<'_>) {
        self.prep = self.build_prep(a, b, ctx);
        let p = &self.prep;
        match &mut self.kind {
            JointKind::Distance(j) => j.prepare(p, ctx),
            JointKind::Filter => {}
            JointKind::Motor(j) => j.prepare(p, ctx),
            JointKind::Prismatic(j) => j.prepare(p, ctx),
            JointKind::Revolute(j) => j.prepare(p, ctx),
            JointKind::Spherical(j) => j.prepare(p, ctx),
            JointKind::Weld(j) => j.prepare(p, ctx),
            JointKind::Wheel(j) => j.prepare(p, ctx),
            JointKind::Cone(j) => j.prepare(p, ctx),
            JointKind::SwingTwist(j) => j.prepare(p, ctx),
            JointKind::SixDof(j) => j.prepare(p, ctx),
            JointKind::Gear(j) => j.prepare(p, ctx),
            JointKind::RackAndPinion(j) => j.prepare(p, ctx),
            JointKind::Pulley(j) => j.prepare(p, ctx),
            JointKind::Path(j) => j.prepare(p, ctx),
        }
    }

    /// Apply this joint's prepared warm-start wrench to `states` using stack-local state copies,
    /// without mutating the stored joint or allocating for boxed joint variants.
    pub(crate) fn preview_warm_start(
        &self,
        a: &JointBody,
        b: &JointBody,
        ctx: &JointContext<'_>,
        states: &mut [BodyState],
    ) {
        let p = self.build_prep(a, b, ctx);
        let (mut sa, mut sb) = load_states(states, &p);
        match &self.kind {
            JointKind::Distance(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::Filter => return,
            JointKind::Motor(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::Prismatic(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::Revolute(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::Spherical(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::Weld(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::Wheel(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::Cone(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::SwingTwist(j) => {
                let mut copy = (**j).clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::SixDof(j) => {
                let mut copy = (**j).clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::Gear(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::RackAndPinion(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::Pulley(j) => {
                let mut copy = j.clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
            JointKind::Path(j) => {
                let mut copy = (**j).clone();
                copy.prepare(&p, ctx);
                copy.warm_start(&p, &mut sa, &mut sb);
            }
        }
        store_states(states, &p, &sa, &sb);
    }

    /// Box3D's `b3WarmStartJoint`.
    pub(crate) fn warm_start(&mut self, states: &mut [BodyState]) {
        let p = self.prep;
        let (mut a, mut b) = load_states(states, &p);
        match &mut self.kind {
            JointKind::Distance(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::Filter => return,
            JointKind::Motor(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::Prismatic(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::Revolute(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::Spherical(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::Weld(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::Wheel(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::Cone(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::SwingTwist(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::SixDof(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::Gear(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::RackAndPinion(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::Pulley(j) => j.warm_start(&p, &mut a, &mut b),
            JointKind::Path(j) => j.warm_start(&p, &mut a, &mut b),
        }
        store_states(states, &p, &a, &b);
    }

    /// Box3D's `b3SolveJoint`.
    pub(crate) fn solve(&mut self, states: &mut [BodyState], ctx: &JointContext<'_>, use_bias: bool) {
        let p = self.prep;
        let (mut a, mut b) = load_states(states, &p);
        match &mut self.kind {
            JointKind::Distance(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::Filter => return,
            JointKind::Motor(j) => j.solve(&p, &mut a, &mut b, ctx),
            JointKind::Prismatic(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::Revolute(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::Spherical(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::Weld(j) => j.solve(&p, &mut a, &mut b, use_bias),
            JointKind::Wheel(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::Cone(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::SwingTwist(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::SixDof(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::Gear(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::RackAndPinion(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::Pulley(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
            JointKind::Path(j) => j.solve(&p, &mut a, &mut b, ctx, use_bias),
        }
        store_states(states, &p, &a, &b);
    }

    /// Box3D's `b3GetJointReaction`: the magnitudes of the joint's constraint force and torque.
    pub(crate) fn reaction(&self, inv_h: f32) -> (f32, f32) {
        let (linear_impulse, torque) = match &self.kind {
            JointKind::Distance(j) => (j.linear_impulse(), Vec3::ZERO),
            JointKind::Filter => (0.0, Vec3::ZERO),
            JointKind::Motor(j) => (j.linear_impulse(), j.torque(inv_h)),
            JointKind::Prismatic(j) => (j.linear_impulse(), j.torque(inv_h)),
            JointKind::Revolute(j) => (j.linear_impulse.length(), j.torque(inv_h)),
            JointKind::Spherical(j) => (j.linear_impulse.length(), j.torque(inv_h)),
            JointKind::Weld(j) => (j.linear_impulse.length(), j.angular_impulse.scale(inv_h)),
            JointKind::Wheel(j) => (j.linear_impulse(), j.torque(&self.prep, inv_h)),
            JointKind::Cone(j) => (j.linear_impulse(), j.torque(inv_h)),
            JointKind::SwingTwist(j) => (j.linear_impulse(), j.torque(&self.prep, inv_h)),
            JointKind::SixDof(j) => (j.linear_impulse(&self.prep), j.torque(&self.prep, inv_h)),
            JointKind::Gear(j) => (0.0, j.torque(inv_h)),
            JointKind::RackAndPinion(j) => (j.linear_impulse(), j.torque(inv_h)),
            JointKind::Pulley(j) => (j.linear_impulse(), Vec3::ZERO),
            JointKind::Path(j) => (j.linear_impulse(), j.torque(inv_h)),
        };
        (linear_impulse * inv_h, torque.length())
    }

    /// The world-space linear and angular impulses (`N*s`, `N*m*s`) the joint applied on the last
    /// substep, the vector form of [`Self::reaction`] before it is divided by the substep.
    /// `axis` is the unit anchor-to-anchor direction a distance joint pushes along (zero when the
    /// anchors coincide). Every kind's torque is its angular impulse scaled by `inv_h`, so the
    /// angular impulse is the torque at `inv_h = 1`.
    pub(crate) fn reaction_impulses(&self, axis: Vec3) -> (Vec3, Vec3) {
        match &self.kind {
            JointKind::Distance(j) => (axis.scale(j.axial_impulse()), Vec3::ZERO),
            JointKind::Filter => (Vec3::ZERO, Vec3::ZERO),
            JointKind::Motor(j) => (j.linear_impulse_vec(), j.torque(1.0)),
            JointKind::Prismatic(j) => (j.linear_impulse_vec(), j.torque(1.0)),
            JointKind::Revolute(j) => (j.linear_impulse, j.torque(1.0)),
            JointKind::Spherical(j) => (j.linear_impulse, j.torque(1.0)),
            JointKind::Weld(j) => (j.linear_impulse, j.angular_impulse),
            JointKind::Wheel(j) => (j.linear_impulse_vec(&self.prep), j.torque(&self.prep, 1.0)),
            JointKind::Cone(j) => (j.point.total_lambda, j.torque(1.0)),
            JointKind::SwingTwist(j) => (j.point.total_lambda, j.torque(&self.prep, 1.0)),
            JointKind::SixDof(j) => (j.linear_impulse_vec(&self.prep), j.torque(&self.prep, 1.0)),
            JointKind::Gear(j) => (Vec3::ZERO, j.torque(1.0)),
            JointKind::RackAndPinion(j) => (j.linear_impulse_vec(), j.torque(1.0)),
            JointKind::Pulley(j) => (j.linear_impulse_vec(), Vec3::ZERO),
            JointKind::Path(j) => (j.linear_impulse_vec(), j.torque(1.0)),
        }
    }

    /// Whether the joint holds the two anchor points together.
    ///
    /// Revolute, spherical, weld, cone and swing-twist joints lock the anchor. A six-dof joint
    /// does so only when all three translation axes are locked and none of them is a soft spring.
    /// Distance, prismatic, wheel, motor, filter, gear, rack-and-pinion, pulley and path joints do not.
    pub(crate) fn locks_anchor(&self) -> bool {
        match &self.kind {
            JointKind::Revolute(_)
            | JointKind::Spherical(_)
            | JointKind::Weld(_)
            | JointKind::Cone(_)
            | JointKind::SwingTwist(_) => true,
            JointKind::SixDof(j) => j.locks_all_translation(),
            JointKind::Distance(_)
            | JointKind::Filter
            | JointKind::Motor(_)
            | JointKind::Prismatic(_)
            | JointKind::Wheel(_)
            | JointKind::Gear(_)
            | JointKind::RackAndPinion(_)
            | JointKind::Pulley(_)
            | JointKind::Path(_) => false,
        }
    }

    /// World-space torque (`N·m`) of a six-dof joint's angular motors. Other kinds report zero.
    pub(crate) fn motor_torque(&self, inv_h: f32) -> Vec3 {
        match &self.kind {
            JointKind::SixDof(j) => j.motor_torque(&self.prep, inv_h),
            _ => Vec3::ZERO,
        }
    }

    /// Clear accumulated warm-start impulses (used after teleporting a body or ragdoll pose).
    pub(crate) fn reset_warm_start(&mut self) {
        match &mut self.kind {
            JointKind::Distance(j) => {
                j.impulse = 0.0;
                j.lower_impulse = 0.0;
                j.upper_impulse = 0.0;
                j.motor_impulse = 0.0;
            }
            JointKind::Filter => {}
            JointKind::Motor(j) => {
                j.linear_velocity_impulse = Vec3::ZERO;
                j.angular_velocity_impulse = Vec3::ZERO;
                j.linear_spring_impulse = Vec3::ZERO;
                j.angular_spring_impulse = Vec3::ZERO;
            }
            JointKind::Prismatic(j) => {
                j.spring_impulse = 0.0;
                j.perp_impulse = Vec2::new(0.0, 0.0);
                j.angular_impulse = Vec3::ZERO;
                j.lower_impulse = 0.0;
                j.upper_impulse = 0.0;
                j.motor_impulse = 0.0;
            }
            JointKind::Revolute(j) => {
                j.spring_impulse = 0.0;
                j.linear_impulse = Vec3::ZERO;
                j.perp_impulse = Vec2::new(0.0, 0.0);
                j.lower_impulse = 0.0;
                j.upper_impulse = 0.0;
                j.motor_impulse = 0.0;
            }
            JointKind::Spherical(j) => {
                j.linear_impulse = Vec3::ZERO;
                j.motor_impulse = Vec3::ZERO;
                j.spring_impulse = Vec3::ZERO;
                j.swing_impulse = 0.0;
                j.lower_twist_impulse = 0.0;
                j.upper_twist_impulse = 0.0;
            }
            JointKind::Weld(j) => {
                j.linear_impulse = Vec3::ZERO;
                j.angular_impulse = Vec3::ZERO;
            }
            JointKind::Wheel(j) => {
                j.linear_impulse = Vec2::new(0.0, 0.0);
                j.angular_impulse = Vec2::new(0.0, 0.0);
                j.spin_impulse = 0.0;
                j.suspension_spring_impulse = 0.0;
                j.lower_suspension_impulse = 0.0;
                j.upper_suspension_impulse = 0.0;
                j.steering_spring_impulse = 0.0;
                j.lower_steering_impulse = 0.0;
                j.upper_steering_impulse = 0.0;
            }
            JointKind::Cone(j) => {
                j.point.reset();
                j.angle.reset();
            }
            JointKind::SwingTwist(j) => j.reset_warm_start(),
            JointKind::SixDof(j) => {
                j.point.reset();
                for a in &mut j.trans_lower {
                    a.reset();
                }
                for a in &mut j.trans_upper {
                    a.reset();
                }
                j.rotation_euler.reset();
                j.swing_twist.reset();
                for a in &mut j.motor_trans {
                    a.reset();
                }
                for a in &mut j.motor_rot {
                    a.reset();
                }
            }
            JointKind::Gear(j) => j.reset_warm_start(),
            JointKind::RackAndPinion(j) => j.reset_warm_start(),
            JointKind::Pulley(j) => j.reset_warm_start(),
            JointKind::Path(j) => j.reset_warm_start(),
        }
    }

    fn hash_into(&self, m: &mut Mix) {
        m.u64(i64::from(self.body_a) as u64);
        m.u64(i64::from(self.body_b) as u64);
        self.local_frame_a.hash_into(m);
        self.local_frame_b.hash_into(m);
        m.f32(self.force_threshold);
        m.f32(self.torque_threshold);
        m.f32(self.constraint_hertz);
        m.f32(self.constraint_damping_ratio);
        m.u64(u64::from(self.collide_connected));
        m.u64(u64::from(self.enabled));
        m.u64(self.user_data);
        m.u64(i64::from(self.color) as u64);
        self.kind.hash_into(m);
    }
}

/// Copy both bodies' states, or the identity dummy state for a body without one.
fn load_states(states: &[BodyState], p: &Prep) -> (BodyState, BodyState) {
    let get = |i: i32| {
        if i == NULL {
            BodyState::IDENTITY
        } else {
            states[i as usize]
        }
    };
    (get(p.index_a), get(p.index_b))
}

/// Write the velocities back to dynamic bodies that have a state. Non-dynamic (static/kinematic)
/// bodies have zero inverse mass and zero inverse inertia and are never modified by the solver.
fn store_states(states: &mut [BodyState], p: &Prep, a: &BodyState, b: &BodyState) {
    if p.index_a != NULL && (p.inv_mass_a > 0.0 || p.inv_i_a != Mat3::ZERO) {
        let s = &mut states[p.index_a as usize];
        s.v = a.v;
        s.w = a.w;
    }
    if p.index_b != NULL && (p.inv_mass_b > 0.0 || p.inv_i_b != Mat3::ZERO) {
        let s = &mut states[p.index_b as usize];
        s.v = b.v;
        s.w = b.w;
    }
}

/// The joint store: joints in creation order under stable ids, a free-id list, and the last step's
/// threshold events.
#[derive(Clone, Debug, Default)]
pub(crate) struct JointSet {
    pub joints: Vec<Option<Joint>>,
    /// Ids of destroyed joints, reused from the end (Box3D's `b3AllocId`).
    pub free_ids: Vec<i32>,
    /// Joints over a threshold in the current step, indexed by id.
    over_threshold: Vec<bool>,
    /// The last step's threshold events, in joint id order.
    pub events: Vec<JointEvent>,
}

impl JointSet {
    /// Store a new joint under the next id and put it in the graph when it touches a dynamic body.
    pub(crate) fn create(
        &mut self,
        graph: &mut ConstraintGraph,
        body_a: i32,
        body_b: i32,
        (dynamic_a, dynamic_b): (bool, bool),
        def: &JointDef,
        kind: JointKind,
    ) -> JointId {
        let mut joint = Joint {
            body_a,
            body_b,
            local_frame_a: def.local_frame_a,
            local_frame_b: def.local_frame_b,
            force_threshold: def.force_threshold,
            torque_threshold: def.torque_threshold,
            constraint_hertz: def.constraint_hertz,
            constraint_damping_ratio: def.constraint_damping_ratio,
            collide_connected: def.collide_connected,
            enabled: true,
            user_data: def.user_data,
            color: NULL,
            kind,
            prep: Prep::default(),
        };
        if dynamic_a || dynamic_b {
            joint.color = graph.assign_joint_color(body_a, body_b, dynamic_a, dynamic_b) as i32;
        }
        let id = match self.free_ids.pop() {
            Some(id) => {
                self.joints[id as usize] = Some(joint);
                id
            }
            None => {
                self.joints.push(Some(joint));
                (self.joints.len() - 1) as i32
            }
        };
        JointId(id)
    }

    /// Remove a joint, freeing its color bits and its id.
    pub(crate) fn destroy(&mut self, graph: &mut ConstraintGraph, id: JointId) -> Result<(), JointError> {
        let joint = self.get(id)?;
        if joint.color != NULL {
            graph.remove_joint_bits(joint.color as usize, joint.body_a, joint.body_b);
        }
        self.joints[id.0 as usize] = None;
        self.free_ids.push(id.0);
        Ok(())
    }

    /// Enable or disable a joint: a disabled joint leaves the graph and applies no impulse.
    pub(crate) fn set_enabled(
        &mut self,
        graph: &mut ConstraintGraph,
        id: JointId,
        enabled: bool,
        dynamic_a: bool,
        dynamic_b: bool,
    ) -> Result<(), JointError> {
        let joint = self.get_mut(id)?;
        if joint.enabled == enabled {
            return Ok(());
        }
        joint.enabled = enabled;
        if enabled {
            if dynamic_a || dynamic_b {
                joint.color =
                    graph.assign_joint_color(joint.body_a, joint.body_b, dynamic_a, dynamic_b) as i32;
            }
        } else if joint.color != NULL {
            graph.remove_joint_bits(joint.color as usize, joint.body_a, joint.body_b);
            joint.color = NULL;
        }
        Ok(())
    }

    pub(crate) fn get(&self, id: JointId) -> Result<&Joint, JointError> {
        usize::try_from(id.0)
            .ok()
            .and_then(|i| self.joints.get(i))
            .and_then(Option::as_ref)
            .ok_or(JointError::InvalidJoint)
    }

    pub(crate) fn get_mut(&mut self, id: JointId) -> Result<&mut Joint, JointError> {
        usize::try_from(id.0)
            .ok()
            .and_then(|i| self.joints.get_mut(i))
            .and_then(Option::as_mut)
            .ok_or(JointError::InvalidJoint)
    }

    /// The joints of each graph color in id order (index `OVERFLOW_INDEX` is the overflow color).
    pub(crate) fn color_lists(&self) -> Vec<Vec<i32>> {
        let mut lists = vec![Vec::new(); GRAPH_COLOR_COUNT];
        for (id, j) in self.joints.iter().enumerate() {
            if let Some(j) = j
                && j.enabled
                && j.color != NULL
            {
                lists[j.color as usize].push(id as i32);
            }
        }
        lists
    }

    /// The solve order of one stage: the overflow color first, then colors `0..OVERFLOW_INDEX`.
    pub(crate) fn stage_order(lists: &[Vec<i32>]) -> Vec<i32> {
        let mut order = lists[OVERFLOW_INDEX].clone();
        for list in &lists[..OVERFLOW_INDEX] {
            order.extend_from_slice(list);
        }
        order
    }

    /// Populate `out` with the solve order (overflow first, then colors `0..OVERFLOW_INDEX`),
    /// reusing `color_lists` and `out` to avoid steady-state per-step heap allocations.
    pub(crate) fn fill_stage_order(&self, color_lists: &mut Vec<Vec<i32>>, out: &mut Vec<i32>) {
        out.clear();
        if self.joints.is_empty() {
            return;
        }
        color_lists.resize_with(GRAPH_COLOR_COUNT, Vec::new);
        for list in color_lists.iter_mut() {
            list.clear();
        }
        for (id, j) in self.joints.iter().enumerate() {
            if let Some(j) = j
                && j.enabled
                && j.color != NULL
            {
                color_lists[j.color as usize].push(id as i32);
            }
        }
        out.extend_from_slice(&color_lists[OVERFLOW_INDEX]);
        for list in &color_lists[..OVERFLOW_INDEX] {
            out.extend_from_slice(list);
        }
    }

    /// Prepare every joint in `order` (Box3D's `b3PrepareJointsTask`) and clear the threshold flags.
    pub(crate) fn prepare(&mut self, order: &[i32], bodies: &[JointBody], ctx: &JointContext<'_>) {
        self.begin_step();
        self.prepare_batch(order, bodies, ctx);
    }

    pub(crate) fn begin_step(&mut self) {
        self.over_threshold.clear();
        self.over_threshold.resize(self.joints.len(), false);
        self.events.clear();
    }

    pub(crate) fn prepare_batch(&mut self, order: &[i32], bodies: &[JointBody], ctx: &JointContext<'_>) {
        for &id in order {
            if let Some(j) = self.joints[id as usize].as_mut() {
                let (a, b) = (bodies[j.body_a as usize], bodies[j.body_b as usize]);
                j.prepare(&a, &b, ctx);
            }
        }
    }

    /// Warm start every joint in `order`.
    pub(crate) fn warm_start(&mut self, order: &[i32], states: &mut [BodyState]) {
        for &id in order {
            if let Some(j) = self.joints[id as usize].as_mut() {
                j.warm_start(states);
            }
        }
    }

    /// Solve (`use_bias`) or relax every joint in `order` (Box3D's `b3SolveJointsTask`); a biased solve
    /// flags joints whose reaction reaches a threshold.
    pub(crate) fn solve(
        &mut self,
        order: &[i32],
        states: &mut [BodyState],
        ctx: &JointContext<'_>,
        use_bias: bool,
    ) {
        for &id in order {
            let Some(j) = self.joints[id as usize].as_mut() else {
                continue;
            };
            j.solve(states, ctx, use_bias);
            if use_bias
                && (j.force_threshold < f32::MAX || j.torque_threshold < f32::MAX)
                && !self.over_threshold[id as usize]
            {
                let (force, torque) = j.reaction(ctx.inv_h);
                if force >= j.force_threshold || torque >= j.torque_threshold {
                    self.over_threshold[id as usize] = true;
                }
            }
        }
    }

    /// Turn the step's threshold flags into events, in joint id order.
    pub(crate) fn finish_step(&mut self) {
        self.events.clear();
        for (id, over) in self.over_threshold.iter().enumerate() {
            if *over && let Some(Some(j)) = self.joints.get(id) {
                self.events.push(JointEvent {
                    joint_id: JointId(id as i32),
                    user_data: j.user_data,
                });
            }
        }
    }

    pub(crate) fn save(&self, w: &mut DetWriter) {
        w.seq(&self.joints, |w, j| match j {
            Some(j) => {
                w.bool(true);
                j.save(w);
            }
            None => w.bool(false),
        });
        w.seq(&self.free_ids, |w, id| w.i32(*id));
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let joints = r.seq(|r| {
            if r.bool()? {
                Joint::load(r).map(Some)
            } else {
                Ok(None)
            }
        })?;
        let free_ids = r.seq(|r| r.i32())?;
        for id in &free_ids {
            let ok = usize::try_from(*id)
                .ok()
                .and_then(|i| joints.get(i))
                .is_some_and(Option::is_none);
            if !ok {
                return Err(DetStateError::bad_value(format_args!("joint free id {id}")));
            }
        }
        Ok(Self {
            joints,
            free_ids,
            over_threshold: Vec::new(),
            events: Vec::new(),
        })
    }
}

impl StateHash for JointSet {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.joints.len() as u64);
        for j in &self.joints {
            match j {
                Some(j) => {
                    mix.u64(1);
                    j.hash_into(mix);
                }
                None => mix.u64(0),
            }
        }
        mix.u64(self.free_ids.len() as u64);
        for id in &self.free_ids {
            mix.u64(i64::from(*id) as u64);
        }
    }
}

/// The joint type of a live joint.
pub(crate) fn joint_type_of(j: &Joint) -> JointType {
    j.kind.joint_type()
}

#[cfg(test)]
mod warm_start_reset_tests {
    use super::*;

    #[test]
    fn reset_clears_prismatic_and_revolute_spring_impulses() {
        let kinds = [
            JointKind::from_prismatic(&PrismaticJointDef::default()).expect("prismatic"),
            JointKind::from_revolute(&RevoluteJointDef::default()).expect("revolute"),
        ];
        for kind in kinds {
            let mut graph = ConstraintGraph::new(false);
            let mut joints = JointSet::default();
            let id = joints.create(&mut graph, 0, 1, (true, true), &JointDef::default(), kind);
            let joint = joints.get_mut(id).expect("joint");
            match &mut joint.kind {
                JointKind::Prismatic(j) => j.spring_impulse = 3.0,
                JointKind::Revolute(j) => j.spring_impulse = 3.0,
                _ => unreachable!("only the two spring joints are constructed"),
            }
            joint.reset_warm_start();
            let remaining = match &joint.kind {
                JointKind::Prismatic(j) => j.spring_impulse,
                JointKind::Revolute(j) => j.spring_impulse,
                _ => unreachable!("joint kind is unchanged by reset"),
            };
            assert_eq!(remaining, 0.0, "all spring warm starts must be reset");
        }
    }
}

#[cfg(test)]
mod point_mass_range_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn solve_point_constraint_handles_tiny_and_huge_masses() {
        let tiny = solve_point_constraint(
            0.0,
            1.0e20,
            Mat3::ZERO,
            Mat3::ZERO,
            Vec3::ZERO,
            Vec3::ZERO,
            Vec3::X,
        );
        assert!(
            tiny.is_finite() && (tiny.x - 1.0e-20).abs() < 1.0e-25,
            "got {tiny:?}"
        );
        let huge = solve_point_constraint(
            0.0,
            1.0e-12,
            Mat3::ZERO,
            Mat3::ZERO,
            Vec3::ZERO,
            Vec3::ZERO,
            Vec3::X,
        );
        assert!((huge.x - 1.0e12).abs() / 1.0e12 < 1.0e-5, "got {huge:?}");
    }
}
