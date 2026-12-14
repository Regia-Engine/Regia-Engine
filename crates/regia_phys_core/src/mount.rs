// SPDX-License-Identifier: MPL-2.0
//! A deterministic two-joint articulated mount: a yaw joint and a pitch joint chained on a parent body,
//! driven toward an aim by a tracking controller (ADR-14257).
//!
//! The mount is pure kinematics. It owns two joint angles and their rates; it never adds a body, a
//! constraint or a solver row. What the mount does to its parent comes back as values in
//! [`MountStepReport`] (the reaction torque of the drive) and from [`recoil_impulse`], and the game
//! applies them to the parent as a torque or an impulse.
//!
//! # Frames
//!
//! The joint frame is right-handed with `+Y` up, `+X` right and `-Z` forward. At zero angles the
//! muzzle looks down `-Z`.
//!
//! - The yaw joint turns about `+Y`; a positive yaw turns the muzzle toward `-X` (to the left when
//!   looking down `-Z` with `+Y` up).
//! - The pitch joint turns about `+X`; a positive pitch raises the muzzle toward `+Y`.
//! - [`MountSettings::base`] places the joint frame in the parent body's frame, so a game whose own
//!   axes differ writes its convention there.
//!
//! The quaternion of a joint angle `a` about the unit axis `n` is
//! `Quaternion::from_axis_half_cos_sin(n, c, s)` with `(s, c) = math.sin_cos(a / 2)`: every angle goes
//! through the [`DetMath`] provider, and so does every square root in this module.
//!
//! # Chain
//!
//! [`JointOrder::YawThenPitch`] makes yaw the outer joint (fixed to the base) and pitch the inner
//! joint (carried by yaw); [`JointOrder::PitchThenYaw`] swaps them. With `q_o`, `q_i` the outer and
//! inner joint rotations, the muzzle in the joint frame is
//!
//! ```text
//! local.q = q_o * q_i
//! local.p = q_o.rotate(inner_offset + q_i.rotate(muzzle_offset))
//! ```
//!
//! and in the world `world = parent ∘ base ∘ local`, where `a ∘ b = (a.q.rotate(b.p) + a.p, a.q * b.q)`
//! (no renormalization). [`MountSettings::muzzle`] returns it.
//!
//! The aim direction `d` in the joint frame, written as `(dr, du, df) = (d.x, d.y, -d.z)`, maps to angles
//! by the inverse of each chain:
//!
//! ```text
//! YawThenPitch: d = (-cos θ sin ψ, sin θ, -cos θ cos ψ)
//!               h = sqrt(dr² + df²);  θ = atan2(du, h);  ψ = atan2(-dr, df)   (ψ kept when h ≤ gimbal_epsilon)
//! PitchThenYaw: d = (-sin ψ, cos ψ sin θ, -cos ψ cos θ)
//!               h = sqrt(du² + df²);  ψ = atan2(-dr, h);  θ = atan2(du, df)   (θ kept when h ≤ gimbal_epsilon)
//! ```
//!
//! # One step
//!
//! [`MountSettings::step`] runs these stages in this order. `[lo_y, hi_y]` and `[lo_p, hi_p]` are the
//! joint ranges of [`AngleLimit`], evaluated **once**, at the start of the step, from the angles the
//! state holds then (a [`AngleLimit::Hook`] range is asked for there and nowhere else).
//!
//! 1. **Parent sample.** `P = parent.before` or `parent.after` by [`ParentSample`]; the mount frame is
//!    `F = P ∘ base`.
//! 2. **Stabilization.** With [`Stabilization::World`] and a valid stored frame rotation `Q₀`, the
//!    current angles and the current targets are each carried over the frame's rotation change: the
//!    direction `d` of the angles is mapped to `d' = F.q.inv_rotate(Q₀.rotate(d))`, solved for
//!    `(ψ', θ')` (gimbal fallback to the angle being replaced), and stored as
//!    `ψ + wrap_pi(ψ' - ψ)`, `θ + wrap_pi(θ' - θ)` (the continuous solution), then clamped to the
//!    joint ranges (a clamped angle's rate is set to zero). A two-joint mount cannot cancel a roll of
//!    the frame about the muzzle axis; only the direction is held. With [`Stabilization::Parent`] the
//!    angles are left as they are and the muzzle turns with the parent. In both modes the state then
//!    stores `Q₀ = F.q` and marks it valid.
//! 3. **Aim.** [`Aim::Hold`] keeps the stored targets. [`Aim::Angles`] gives raw target angles.
//!    [`Aim::Point`] takes the world muzzle position `m` at the current angles, the aim point from the
//!    [`LeadRule`], the direction `F.q.inv_rotate(aim - F.p)` from the joint origin (a direction with
//!    squared length at most [`MountSettings::aim_degenerate_sq`] keeps the stored targets), and solves
//!    it for raw angles. Each raw angle then goes through its axis's [`TargetRule`] and is limited to
//!    the joint range.
//! 4. **Drive**, yaw first, then pitch, each with its own [`AxisSettings`]: with angle `a`, rate `ω`,
//!    target `t` and error `e = t - a`, the commanded rate `ω_c` is
//!    - [`Tracking::Snap`]: the angle becomes `t` and `ω = e / dt`; the caps of this step are skipped.
//!    - [`Tracking::RateLimited`]: `ω_c = e / dt`, and with an acceleration cap `A` the brake-aware
//!      `ω_c = sign(e) · min(|e| / dt, sqrt(2 A |e| + h²) - h)` with `h = A dt / 2`: the fastest rate
//!      from which `A dt` less rate per step, integrated as below, stops within `|e|` (the discrete
//!      form of `sqrt(2 A |e|)`, so the brake never overshoots).
//!    - [`Tracking::Pd`]: `ω_c = ω + (kp e - kd ω) dt`.
//!    - [`Tracking::Hook`]: `ω_c = hooks.track(..)`.
//!
//!    then the acceleration cap `ω_c = clamp(ω_c, ω - A dt, ω + A dt)`, the rate cap
//!    `ω_c = clamp(ω_c, -R, R)`, the integration `a' = a + ω_c dt`, and the joint range (a clamped
//!    angle's rate becomes `0`). An [`AngleWrap::Wrap`] axis then reduces `a'` by [`wrap_pi`] and moves
//!    the stored target by the same amount, `t' = wrap_pi(a') + (t - a')`, when the reduced angle is
//!    inside the joint range; a reduced angle outside it is dropped and the clamped `a'` stays (the
//!    range wins). The stored rate is `ω_c` (or `0` when clamped) and the drive acceleration is
//!    `(ω_new - ω) / dt`.
//! 5. **Escape hatch.** [`MountHooks::adjust`] may rewrite the whole state.
//! 6. **Report.** The world muzzle at `P` and the new angles, the stop flags of stages 2 and 4 joined
//!    with `or`, and the reaction torque on the parent `-(I_y α_y n_y + I_p α_p n_p)`, where `α` is a
//!    drive acceleration, `I` an axis's [`AxisSettings::inertia`] and `n` the world joint axis at the
//!    new angles.
//!
//! # Exact evaluation order
//!
//! Every operation below is an `f32` operation that rounds to nearest (ties to even) once; nothing is
//! fused. `fl(x)` is that rounding of an exact value. A caller that reproduces the step writes the
//! expressions exactly as they stand.
//!
//! - **Vectors and quaternions** are those of [`linalg`](crate::linalg), in this order: `scale(s)` is
//!   `(s·x, s·y, s·z)`; `dot` is `((x·x') + (y·y')) + (z·z')`; `cross(a, b)` is
//!   `(a.y·b.z - a.z·b.y, a.z·b.x - a.x·b.z, a.x·b.y - a.y·b.x)`; `mul_add(a, s, b)` is
//!   `(a.x + s·b.x, a.y + s·b.y, a.z + s·b.z)` (two roundings a component) and `mul_sub(a, s, b)` the
//!   same with `-`. `q.rotate(v)` is `mul_add(v, 2, t3)` with `t1 = q.v × v`, `t2 = mul_add(t1, q.s, v)`,
//!   `t3 = q.v × t2`; `q.inv_rotate(v)` uses `t2 = mul_sub(t1, q.s, v)` there. `p * q` has
//!   `v = ((p.v × q.v) + q.v·p.s) + p.v·q.s` and `s = (p.s·q.s) - (p.v · q.v)`.
//! - **A joint rotation** [`axis_quat`] of `a` about the unit `n` is `(s·n, c)` with `(s, c) =
//!   sin_cos(0.5·a)` from the [`DetMath`] provider.
//! - **Stage 1:** `compose(a, b) = (a.q.rotate(b.p) + a.p, a.q * b.q)`, `F = compose(P, base)`.
//! - **Stage 2**, for `(a, a')` in `(yaw, ψ')`, `(pitch, θ')` and the two targets: `d = (q_o * q_i).rotate(-Z)`,
//!   `d' = F.q.inv_rotate(Q₀.rotate(d))`, `(y1, p1) = angles_of(d', a, a')` and the stored value
//!   `a + wrap_pi(y1 - a)`. The clamp is [`det_clamp`]: `lo` if `x < lo`, then `hi` if that is `> hi`,
//!   else `x`; a zero result is `+0`. [`MountSettings::angles_of`] reads `(dr, du, df) = (d.x, d.y, -d.z)` and
//!   `eps2 = gimbal_epsilon · gimbal_epsilon`:
//!   - [`JointOrder::YawThenPitch`]: `h2 = dr·dr + df·df`, `pitch = atan2(du, sqrt(h2))`, and
//!     `yaw = keep_yaw` when `h2 <= eps2`, else `atan2(-dr, df)`.
//!   - [`JointOrder::PitchThenYaw`]: `h2 = du·du + df·df`, `yaw = atan2(-dr, sqrt(h2))`, and
//!     `pitch = keep_pitch` when `h2 <= eps2`, else `atan2(du, df)`.
//!   - In both orders `sqrt` and `atan2` come from the provider.
//! - **Stage 3** ([`Aim::Point`]): `m = compose(F, muzzle_local(a, a')).p`, the aim point by the
//!   [`LeadRule`] ([`LeadRule::Linear`]: `at(t) = (position + velocity·t) + acceleration·((0.5·t)·t)`,
//!   and `iterations` times `t = sqrt(|at(t) - m|²) / projectile_speed` from `t = 0`),
//!   `d = F.q.inv_rotate(aim - F.p)`, kept when `d.x·d.x + d.y·d.y + d.z·d.z <= aim_degenerate_sq`
//!   (the targets do not change), else `angles_of(d, target_yaw, target_pitch)`. [`TargetRule::Direct`]
//!   stores `det_clamp(raw, lo, hi)`. [`TargetRule::Nearest`] stores `c = current + wrap_pi(raw - current)`
//!   when `lo <= c <= hi`; else the equivalent just inside the range on the side `c` is on,
//!   `c + TAU · turns_cover(lo - c)` when `c < lo` and `c - TAU · turns_cover(c - hi)` when `c > hi`,
//!   when that is inside the range; else the range end `lo` or `hi` nearer `raw` by
//!   `|wrap_pi(raw - end)|` (ties go to `lo`).
//! - **Stage 4**, per axis: `e = t - a`.
//!   - [`Tracking::Snap`]: `a' = t`, `ω_c = e / dt`.
//!   - [`Tracking::RateLimited`]: `direct = e / dt`. With `max_accel = Some(A)`:
//!     `h = (0.5·A) · dt`, `brake = sqrt((2.0·A)·|e| + h·h) - h`, `mag = det_min(|e| / dt, brake)`,
//!     `ω_c = -mag` when `e < 0` else `mag`; without it `ω_c = direct`.
//!   - [`Tracking::Pd`]: `ω_c = ω + ((kp·e) - (kd·ω)) · dt`.
//!   - [`Tracking::Hook`]: `ω_c = hooks.track(TrackInput { angle: a, rate: ω, target: t, error: e, dt })`.
//!   - Then (not for [`Tracking::Snap`]) `ω_c = det_clamp(ω_c, ω - A·dt, ω + A·dt)` under an
//!     acceleration cap, `ω_c = det_clamp(ω_c, -R, R)` under a rate cap, and `a' = a + ω_c·dt`.
//!   - The range: `hit = a' < lo || a' > hi`, `a' = det_clamp(a', lo, hi)`, `ω_c = 0` when `hit`.
//!   - [`AngleWrap::Wrap`]: `w = wrap_pi(a')`; when `lo <= w <= hi`, `a' = w` and
//!     `t' = w + (t - a'')` with `a''` the angle before the reduction; else `a'` and `t` stay.
//!   - The drive acceleration is `(ω_new - ω) / dt`.
//! - **Stage 6:** the world axes are `F.q.rotate(±Y)` and `F.q.rotate(q.rotate(±X))` by
//!   [`world_axes`](MountSettings::world_axes); `torque = n_y·(I_y·α_y) + n_p·(I_p·α_p)`;
//!   `reaction_torque = -torque`; the muzzle is `compose(F, muzzle_local(yaw, pitch))`.
//!
//! # Turn reduction
//!
//! Every reduction of an angle by whole turns goes through two functions of this module.
//!
//! - [`wrap_pi`] reduces an angle into `[-π, π)` by an integer multiple of the f32 constant
//!   [`TAU`] (`6.2831855`), the period every equivalent angle differs by. The reduction is exact, with
//!   no rounding at all, so it holds for every finite `x`, however large (`1.0e30` and `f32::MAX`
//!   included): `|x|` is read as its 24-bit significand `m` and exponent `e` (`|x| = m · 2^e`), and with
//!   `B = 0xC90FDB` (the significand of `TAU`, `TAU = B · 2⁻²¹`) the steps are
//!   `r = (m · (2^(e+21) mod B)) mod B` when `e + 21 ≥ 0` (the power by square and multiply), then
//!   `d = r` when `2r < B`, else `r - B`, and the reduced magnitude is `d · 2⁻²¹` with
//!   `|d| ≤ (B-1)/2`. Otherwise `e = -22` (the only smaller exponent with `|x| ≥ π`),
//!   `k = (2m + 2B) / (2·2B)`, `d = m - k·2B` and the magnitude is `d · 2⁻²²` with `-B ≤ d < B`. Both
//!   are exact `f32` values. The sign of `x` is applied last, so `wrap_pi(-x) = -wrap_pi(x)` for every
//!   finite `x` except `±π`. `wrap_pi(x) = x` for every `x` of `[-π, π)`, `wrap_pi(π) = -π`, and a
//!   non-finite `x` gives a NaN.
//! - [`turns_cover`] is the whole turns that cover a finite distance `d ≥ 0`: `ceil(d / TAU)`, written
//!   `-((-(d / TAU)).floor())`. In stage 3 a distance that overflows (`lo - c` for a far range end)
//!   makes the candidate infinite, outside the range, so the end-nearer rule decides.
//!
//! # Determinism
//!
//! The step is scalar `f32` code with no `mul_add`, no std transcendental and no host-dependent
//! `min`/`max` ([`det_min`], [`det_max`](crate::float::det_max),
//! [`det_clamp`]), so it gives the same bits in [`Mode::Strict`]
//! and [`Mode::Fast`] and, with one [`DetMath`] provider, on every target. [`wrap_pi`] is integer
//! arithmetic on the bits of the angle, exact and the same on every target. [`MountState`] is the whole
//! state a later tick reads: it implements [`DetState`] and [`StateHash`], and a restored state steps to
//! the bits of the straight run.
//!
//! # Runtime contract
//!
//! [`MountSettings::validate`] checks the settings once; [`MountSettings::step`] checks what each tick
//! hands it. Every input must be finite (`dt` also `> 0`), a hook answer must be finite, and a step that
//! would end in a non-finite state or report is refused: nothing a game passes in can put a NaN or an
//! infinity into [`MountState`].
//!
//! [`Mode::Strict`]: crate::Mode::Strict
//! [`Mode::Fast`]: crate::Mode::Fast

use core::f32::consts::{PI, TAU};
use core::fmt;

use crate::det_math::DetMath;
use crate::float::{det_clamp, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, TINY_SQ, Transform, Vec3};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

#[cfg(test)]
mod tests;

/// The largest [`LeadRule::Linear`] iteration count [`MountSettings::validate`] accepts.
pub const MAX_LEAD_ITERATIONS: u32 = 64;

/// The default of [`MountSettings::aim_degenerate_sq`]: `1000 · f32::MIN_POSITIVE`, the squared
/// length under which an aim direction counts as no direction.
pub const DEFAULT_AIM_DEGENERATE_SQ: f32 = TINY_SQ;

/// Which joint is outer (fixed to the base) and which is inner (carried by the outer one).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JointOrder {
    /// Yaw outer, pitch inner: `local.q = q_yaw * q_pitch` (a ground turret).
    #[default]
    YawThenPitch,
    /// Pitch outer, yaw inner: `local.q = q_pitch * q_yaw` (a trunnion carrying a traversing cradle).
    PitchThenYaw,
}

/// One of the two joints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    /// The joint about `+Y`.
    Yaw,
    /// The joint about `+X`.
    Pitch,
}

/// The range a joint angle may take.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum AngleLimit {
    /// No range: `[-∞, ∞]`.
    #[default]
    Unlimited,
    /// `[-half_range, half_range]`.
    Symmetric {
        /// Half the range, radians, `≥ 0`.
        half_range: f32,
    },
    /// `[min, max]`.
    Asymmetric {
        /// Lowest angle, radians.
        min: f32,
        /// Highest angle, radians, `≥ min`.
        max: f32,
    },
    /// The range comes from [`MountHooks::limit_range`] (for a range that depends on the other joint).
    Hook,
}

/// What an axis's stored angle does past `±π`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AngleWrap {
    /// The angle is reduced into `[-π, π)` after each step by whole turns, when the reduced angle stays
    /// inside the joint range; a reduced angle outside it is dropped and the clamped angle stays, so
    /// the range wins. Give a limited `Wrap` axis a range inside `[-π, π]`, with `-π` in the range
    /// whenever `+π` is, and the angle never leaves the half-open interval.
    #[default]
    Wrap,
    /// The angle accumulates whole turns (a slip ring that counts turns, or a cable-limited joint).
    Accumulate,
}

/// How a raw target angle becomes the stored target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TargetRule {
    /// The equivalent `raw + 2πk` nearest the current angle inside the joint range (the short way
    /// round, or the long way round when a stop is in the way). With no equivalent in the range, the
    /// range end nearer `raw` by angular distance `|wrap_pi(raw - end)|` (ties go to the lower end).
    #[default]
    Nearest,
    /// `raw` itself, clamped to the joint range (an [`Aim::Angles`] caller that means whole turns).
    Direct,
}

/// The controller that turns a target into a commanded joint rate.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tracking {
    /// Jump to the target this step; the caps are skipped.
    Snap,
    /// As fast as the caps allow, braking in time with an acceleration cap.
    #[default]
    RateLimited,
    /// `ω_c = ω + (kp e - kd ω) dt` (a spring-damper servo), then the caps.
    Pd {
        /// Stiffness, `1/s²`, `≥ 0`.
        kp: f32,
        /// Damping, `1/s`, `≥ 0`.
        kd: f32,
    },
    /// The commanded rate comes from [`MountHooks::track`], then the caps.
    Hook,
}

/// Whether the mount holds its aim in the parent's frame or in the world.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stabilization {
    /// The angles do not react to the parent turning: the muzzle turns with the parent.
    #[default]
    Parent,
    /// The angles are corrected each step for the parent's rotation since the last step, so the
    /// muzzle keeps its world direction (within the joint ranges, and except roll about the muzzle).
    World,
}

/// Which parent pose a step reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ParentSample {
    /// The parent's pose before this tick's body step (the mount steps first, or reads last tick's).
    #[default]
    BeforeStep,
    /// The parent's pose after this tick's body step (the mount steps after the bodies).
    AfterStep,
}

/// How an [`Aim::Point`] target's motion turns into the aim point.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum LeadRule {
    /// Aim at the target's position.
    #[default]
    Direct,
    /// A fixed number of intercept iterations for a projectile of constant speed: from `t = 0`, repeat
    /// `aim = pos + vel t + ½ acc t²; t = |aim - m| / projectile_speed`, then aim at
    /// `pos + vel t + ½ acc t²` (`m` is the world muzzle position at the current angles).
    Linear {
        /// Projectile speed, `> 0`.
        projectile_speed: f32,
        /// Iteration count, `≤` [`MAX_LEAD_ITERATIONS`]; `0` aims at the position.
        iterations: u32,
    },
    /// The aim point comes from [`MountHooks::lead_aim`].
    Hook,
}

/// One joint's rules.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AxisSettings {
    /// The joint range.
    pub limit: AngleLimit,
    /// Rate cap `R`, radians per second, `> 0`; `None` is uncapped.
    pub max_rate: Option<f32>,
    /// Acceleration cap `A`, radians per second squared, `> 0`; `None` is uncapped.
    pub max_accel: Option<f32>,
    /// What the stored angle does past `±π`.
    pub wrap: AngleWrap,
    /// How a raw target becomes the stored target.
    pub target_rule: TargetRule,
    /// The moment of inertia of what this joint turns, about its axis, `≥ 0` (for the reaction torque).
    pub inertia: f32,
}

impl Default for AxisSettings {
    fn default() -> Self {
        Self {
            limit: AngleLimit::Unlimited,
            max_rate: None,
            max_accel: None,
            wrap: AngleWrap::Wrap,
            target_rule: TargetRule::Nearest,
            inertia: 0.0,
        }
    }
}

/// Every rule and constant of a mount. Nothing in the step is a hidden constant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MountSettings {
    /// Which joint is outer.
    pub order: JointOrder,
    /// The yaw joint.
    pub yaw: AxisSettings,
    /// The pitch joint.
    pub pitch: AxisSettings,
    /// The controller.
    pub tracking: Tracking,
    /// Parent-frame or world-frame aim.
    pub stabilization: Stabilization,
    /// Which parent pose a step reads.
    pub parent_sample: ParentSample,
    /// How a moving target is led.
    pub lead: LeadRule,
    /// The joint frame in the parent body's frame.
    pub base: Transform,
    /// The inner joint's origin in the outer joint's frame.
    pub inner_offset: Vec3,
    /// The muzzle in the inner joint's frame.
    pub muzzle_offset: Vec3,
    /// Below this horizontal length of the aim direction the outer angle is kept (the gimbal point,
    /// aiming straight along the outer axis), `≥ 0`.
    pub gimbal_epsilon: f32,
    /// An [`Aim::Point`] direction from the joint origin whose squared length is at most this keeps the
    /// stored targets (the target at the muzzle, or a degenerate direction), `≥ 0`. The default is
    /// [`DEFAULT_AIM_DEGENERATE_SQ`]; `0.0` solves every nonzero direction.
    pub aim_degenerate_sq: f32,
}

impl Default for MountSettings {
    fn default() -> Self {
        Self {
            order: JointOrder::YawThenPitch,
            yaw: AxisSettings::default(),
            pitch: AxisSettings::default(),
            tracking: Tracking::RateLimited,
            stabilization: Stabilization::Parent,
            parent_sample: ParentSample::BeforeStep,
            lead: LeadRule::Direct,
            base: Transform::IDENTITY,
            inner_offset: Vec3::ZERO,
            muzzle_offset: Vec3::ZERO,
            gimbal_epsilon: 1.0e-6,
            aim_degenerate_sq: DEFAULT_AIM_DEGENERATE_SQ,
        }
    }
}

/// A target's world state, for [`Aim::Point`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TargetState {
    /// World position.
    pub position: Vec3,
    /// World velocity.
    pub velocity: Vec3,
    /// World acceleration.
    pub acceleration: Vec3,
}

/// What a step aims at.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Aim {
    /// Keep the stored targets (held in the world with [`Stabilization::World`]).
    #[default]
    Hold,
    /// Aim at a world point, led by the [`LeadRule`].
    Point(TargetState),
    /// Raw joint angles, radians.
    Angles {
        /// Raw yaw target.
        yaw: f32,
        /// Raw pitch target.
        pitch: f32,
    },
}

/// The parent's pose before and after this tick's body step; [`ParentSample`] picks one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ParentPoses {
    /// Pose before the body step.
    pub before: Transform,
    /// Pose after the body step.
    pub after: Transform,
}

impl ParentPoses {
    /// The same pose before and after (a parent that does not move this tick, or a caller that has one).
    pub const fn fixed(pose: Transform) -> Self {
        Self {
            before: pose,
            after: pose,
        }
    }
}

/// What [`Tracking::Hook`] sees for one axis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackInput {
    /// The axis being driven.
    pub axis: Axis,
    /// Current angle.
    pub angle: f32,
    /// Current rate.
    pub rate: f32,
    /// Stored target.
    pub target: f32,
    /// `target - angle`.
    pub error: f32,
    /// Step length, seconds.
    pub dt: f32,
}

/// The rule hooks. Each method is called only when its rule is set to `Hook` (and [`MountHooks::adjust`]
/// on every step); a hook must be deterministic for the step to be.
pub trait MountHooks {
    /// `[lo, hi]` for [`AngleLimit::Hook`], asked once per step with the angles at the start of the step.
    fn limit_range(&mut self, axis: Axis, yaw: f32, pitch: f32) -> (f32, f32) {
        let _ = (axis, yaw, pitch);
        (f32::NEG_INFINITY, f32::INFINITY)
    }

    /// The commanded rate for [`Tracking::Hook`], before the caps.
    fn track(&mut self, input: &TrackInput) -> f32 {
        input.error / input.dt
    }

    /// The world aim point for [`LeadRule::Hook`], given the world muzzle position at the current angles.
    fn lead_aim(&mut self, muzzle: Vec3, target: &TargetState) -> Vec3 {
        let _ = muzzle;
        target.position
    }

    /// The escape hatch: runs after the drive with the whole state and may rewrite it.
    fn adjust(&mut self, state: &mut MountState, dt: f32) {
        let _ = (state, dt);
    }
}

/// The hooks that do nothing: the default of every hook method.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoHooks;

impl MountHooks for NoHooks {}

/// Everything a mount keeps between ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MountState {
    /// Yaw angle, radians.
    pub yaw: f32,
    /// Pitch angle, radians.
    pub pitch: f32,
    /// Yaw rate, radians per second.
    pub yaw_rate: f32,
    /// Pitch rate, radians per second.
    pub pitch_rate: f32,
    /// Stored yaw target, radians.
    pub target_yaw: f32,
    /// Stored pitch target, radians.
    pub target_pitch: f32,
    /// The mount frame's world rotation at the last step (`F.q`), for [`Stabilization::World`].
    pub last_frame_q: Quaternion,
    /// Whether `last_frame_q` holds a frame (false before the first step).
    pub frame_valid: bool,
}

impl MountState {
    /// A state at rest at the given angles, targets equal to the angles, no stored frame.
    pub fn at(yaw: f32, pitch: f32) -> Self {
        Self {
            yaw,
            pitch,
            target_yaw: yaw,
            target_pitch: pitch,
            ..Self::default()
        }
    }
}

impl StateHash for MountState {
    fn hash_into(&self, mix: &mut Mix) {
        self.yaw.hash_into(mix);
        self.pitch.hash_into(mix);
        self.yaw_rate.hash_into(mix);
        self.pitch_rate.hash_into(mix);
        self.target_yaw.hash_into(mix);
        self.target_pitch.hash_into(mix);
        self.last_frame_q.hash_into(mix);
        self.frame_valid.hash_into(mix);
    }
}

impl DetState for MountState {
    const STATE_TAG: [u8; 8] = *b"mount\0\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.yaw);
        w.f32(self.pitch);
        w.f32(self.yaw_rate);
        w.f32(self.pitch_rate);
        w.f32(self.target_yaw);
        w.f32(self.target_pitch);
        self.last_frame_q.save(w);
        w.bool(self.frame_valid);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let s = Self {
            yaw: r.f32()?,
            pitch: r.f32()?,
            yaw_rate: r.f32()?,
            pitch_rate: r.f32()?,
            target_yaw: r.f32()?,
            target_pitch: r.f32()?,
            last_frame_q: Quaternion::load(r)?,
            frame_valid: r.bool()?,
        };
        let words = [
            s.yaw,
            s.pitch,
            s.yaw_rate,
            s.pitch_rate,
            s.target_yaw,
            s.target_pitch,
            s.last_frame_q.v.x,
            s.last_frame_q.v.y,
            s.last_frame_q.v.z,
            s.last_frame_q.s,
        ];
        if words.iter().any(|x| !x.is_finite()) {
            return Err(DetStateError::bad_value(
                "mount state holds a non-finite angle, rate or frame",
            ));
        }
        Ok(s)
    }
}

/// What one step produced.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MountStepReport {
    /// The world muzzle at the sampled parent pose and the new angles.
    pub muzzle: Transform,
    /// The drive's reaction torque on the parent, world frame, newton-metres (apply it to the parent).
    pub reaction_torque: Vec3,
    /// Yaw drive acceleration this step, radians per second squared.
    pub yaw_accel: f32,
    /// Pitch drive acceleration this step, radians per second squared.
    pub pitch_accel: f32,
    /// The yaw angle was clamped by its range this step.
    pub yaw_at_limit: bool,
    /// The pitch angle was clamped by its range this step.
    pub pitch_at_limit: bool,
}

/// Why [`MountSettings::validate`] refused a setting, or [`MountSettings::step`] refused a step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountError {
    /// The setting's path, such as `yaw.max_rate`, or the step input's, such as `aim.yaw` or `dt`.
    pub field: &'static str,
    /// What is wrong with it.
    pub problem: &'static str,
}

impl fmt::Display for MountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.problem)
    }
}

impl std::error::Error for MountError {}

fn check(ok: bool, field: &'static str, problem: &'static str) -> Result<(), MountError> {
    if ok {
        Ok(())
    } else {
        Err(MountError { field, problem })
    }
}

fn finite_vec(v: Vec3) -> bool {
    v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
}

fn validate_axis(a: &AxisSettings, names: [&'static str; 4]) -> Result<(), MountError> {
    match a.limit {
        AngleLimit::Unlimited | AngleLimit::Hook => {}
        AngleLimit::Symmetric { half_range } => {
            check(
                half_range.is_finite() && half_range >= 0.0,
                names[0],
                "half_range must be finite and >= 0",
            )?;
        }
        AngleLimit::Asymmetric { min, max } => {
            check(
                min.is_finite() && max.is_finite() && min <= max,
                names[0],
                "min and max must be finite with min <= max",
            )?;
        }
    }
    if let Some(r) = a.max_rate {
        check(r.is_finite() && r > 0.0, names[1], "must be finite and > 0")?;
    }
    if let Some(acc) = a.max_accel {
        check(acc.is_finite() && acc > 0.0, names[2], "must be finite and > 0")?;
    }
    check(
        a.inertia.is_finite() && a.inertia >= 0.0,
        names[3],
        "must be finite and >= 0",
    )
}

impl MountSettings {
    /// Check every constant: finite offsets and pose, ranges with `min ≤ max`, positive caps, non-negative
    /// gains and inertias, a positive projectile speed and at most [`MAX_LEAD_ITERATIONS`] iterations.
    ///
    /// `base.q` is used as it is, with no renormalization, so it must be a unit quaternion; `validate`
    /// checks only that it is finite.
    pub fn validate(&self) -> Result<(), MountError> {
        validate_axis(
            &self.yaw,
            ["yaw.limit", "yaw.max_rate", "yaw.max_accel", "yaw.inertia"],
        )?;
        validate_axis(
            &self.pitch,
            [
                "pitch.limit",
                "pitch.max_rate",
                "pitch.max_accel",
                "pitch.inertia",
            ],
        )?;
        if let Tracking::Pd { kp, kd } = self.tracking {
            check(
                kp.is_finite() && kp >= 0.0,
                "tracking.kp",
                "must be finite and >= 0",
            )?;
            check(
                kd.is_finite() && kd >= 0.0,
                "tracking.kd",
                "must be finite and >= 0",
            )?;
        }
        if let LeadRule::Linear {
            projectile_speed,
            iterations,
        } = self.lead
        {
            check(
                projectile_speed.is_finite() && projectile_speed > 0.0,
                "lead.projectile_speed",
                "must be finite and > 0",
            )?;
            check(
                iterations <= MAX_LEAD_ITERATIONS,
                "lead.iterations",
                "must be <= MAX_LEAD_ITERATIONS (64)",
            )?;
        }
        let bq = self.base.q;
        check(
            finite_vec(self.base.p) && finite_vec(bq.v) && bq.s.is_finite(),
            "base",
            "must be finite",
        )?;
        check(finite_vec(self.inner_offset), "inner_offset", "must be finite")?;
        check(finite_vec(self.muzzle_offset), "muzzle_offset", "must be finite")?;
        check(
            self.gimbal_epsilon.is_finite() && self.gimbal_epsilon >= 0.0,
            "gimbal_epsilon",
            "must be finite and >= 0",
        )?;
        check(
            self.aim_degenerate_sq.is_finite() && self.aim_degenerate_sq >= 0.0,
            "aim_degenerate_sq",
            "must be finite and >= 0",
        )
    }

    /// The outer and inner joint rotations at the given angles.
    pub fn joint_rotations<M: DetMath + ?Sized>(
        &self,
        math: &M,
        yaw: f32,
        pitch: f32,
    ) -> (Quaternion, Quaternion) {
        let qy = axis_quat(math, Vec3::Y, yaw);
        let qp = axis_quat(math, Vec3::X, pitch);
        match self.order {
            JointOrder::YawThenPitch => (qy, qp),
            JointOrder::PitchThenYaw => (qp, qy),
        }
    }

    /// The muzzle in the joint frame at the given angles (`local` in the module docs).
    pub fn muzzle_local<M: DetMath + ?Sized>(&self, math: &M, yaw: f32, pitch: f32) -> Transform {
        let (qo, qi) = self.joint_rotations(math, yaw, pitch);
        let p = qo.rotate(self.inner_offset + qi.rotate(self.muzzle_offset));
        Transform::new(p, qo.mul_quat(qi))
    }

    /// The world muzzle: `parent ∘ base ∘ muzzle_local(yaw, pitch)`. Its forward is
    /// `muzzle.q.rotate(-Z)`.
    pub fn muzzle<M: DetMath + ?Sized>(
        &self,
        math: &M,
        parent: Transform,
        yaw: f32,
        pitch: f32,
    ) -> Transform {
        compose(compose(parent, self.base), self.muzzle_local(math, yaw, pitch))
    }

    /// The joint-frame angles `(yaw, pitch)` that point the muzzle along `d` (any length), by the
    /// inverse of [`JointOrder`] in the module docs. At the gimbal point the outer angle is
    /// `keep_yaw` or `keep_pitch`.
    pub fn angles_of<M: DetMath + ?Sized>(
        &self,
        math: &M,
        d: Vec3,
        keep_yaw: f32,
        keep_pitch: f32,
    ) -> (f32, f32) {
        let (dr, du, df) = (d.x, d.y, -d.z);
        let eps2 = self.gimbal_epsilon * self.gimbal_epsilon;
        match self.order {
            JointOrder::YawThenPitch => {
                let h2 = dr * dr + df * df;
                let pitch = DetMath::atan2(math, du, DetMath::sqrt(math, h2));
                let yaw = if h2 <= eps2 {
                    keep_yaw
                } else {
                    DetMath::atan2(math, -dr, df)
                };
                (yaw, pitch)
            }
            JointOrder::PitchThenYaw => {
                let h2 = du * du + df * df;
                let yaw = DetMath::atan2(math, -dr, DetMath::sqrt(math, h2));
                let pitch = if h2 <= eps2 {
                    keep_pitch
                } else {
                    DetMath::atan2(math, du, df)
                };
                (yaw, pitch)
            }
        }
    }

    /// The joint direction (unit, joint frame) of the given angles: `local.q.rotate(-Z)`.
    pub fn direction_of<M: DetMath + ?Sized>(&self, math: &M, yaw: f32, pitch: f32) -> Vec3 {
        let (qo, qi) = self.joint_rotations(math, yaw, pitch);
        qo.mul_quat(qi).rotate(FORWARD)
    }

    /// The `[lo, hi]` range of one axis (asks the hook for [`AngleLimit::Hook`]).
    pub fn range<H: MountHooks + ?Sized>(
        &self,
        hooks: &mut H,
        axis: Axis,
        yaw: f32,
        pitch: f32,
    ) -> (f32, f32) {
        let a = match axis {
            Axis::Yaw => &self.yaw,
            Axis::Pitch => &self.pitch,
        };
        match a.limit {
            AngleLimit::Unlimited => (f32::NEG_INFINITY, f32::INFINITY),
            AngleLimit::Symmetric { half_range } => (-half_range, half_range),
            AngleLimit::Asymmetric { min, max } => (min, max),
            AngleLimit::Hook => hooks.limit_range(axis, yaw, pitch),
        }
    }

    /// One step of `dt` seconds, in the order of the module docs. Call
    /// [`validate`](Self::validate) once when the settings change; the step does not re-check the
    /// settings.
    ///
    /// # Errors
    ///
    /// Every value that goes in must be finite: the state, both parent poses, the aim, `dt`, the joint
    /// ranges (a hook's answer, or one `validate` has not checked; it may be unbounded on one side, as
    /// `[-∞, hi]` or `[lo, +∞]`, and needs `lo ≤ hi`) and the rates and aim points the hooks answer.
    /// `dt` must also be `> 0`. A value that is not is refused before anything runs or where it is
    /// read, and a step whose state or report would not be finite (the arithmetic overflowed) is
    /// refused at its end. A refused step leaves `state` as it was and names the value in
    /// [`MountError::field`].
    pub fn step<M: DetMath + ?Sized, H: MountHooks + ?Sized>(
        &self,
        state: &mut MountState,
        math: &M,
        hooks: &mut H,
        parent: ParentPoses,
        aim: &Aim,
        dt: f32,
    ) -> Result<MountStepReport, MountError> {
        check_step_inputs(state, parent, aim, dt)?;
        let saved = *state;
        let report = self.step_checked(state, math, hooks, parent, aim, dt);
        if report.is_err() {
            *state = saved;
        }
        report
    }

    /// The step on checked inputs: the hook answers are checked where they are read, and the state and
    /// the report must be finite at the end.
    fn step_checked<M: DetMath + ?Sized, H: MountHooks + ?Sized>(
        &self,
        state: &mut MountState,
        math: &M,
        hooks: &mut H,
        parent: ParentPoses,
        aim: &Aim,
        dt: f32,
    ) -> Result<MountStepReport, MountError> {
        let (y_lo, y_hi) = self.range(hooks, Axis::Yaw, state.yaw, state.pitch);
        let (p_lo, p_hi) = self.range(hooks, Axis::Pitch, state.yaw, state.pitch);
        check_range(y_lo, y_hi, "yaw.limit")?;
        check_range(p_lo, p_hi, "pitch.limit")?;
        let (mut yaw_at_limit, mut pitch_at_limit) = (false, false);

        // 1. Parent sample.
        let pose = match self.parent_sample {
            ParentSample::BeforeStep => parent.before,
            ParentSample::AfterStep => parent.after,
        };
        let frame = compose(pose, self.base);

        // 2. Stabilization.
        if self.stabilization == Stabilization::World && state.frame_valid {
            let q0 = state.last_frame_q;
            let (ny, np) = self.carry(math, q0, frame.q, state.yaw, state.pitch);
            let (ty, tp) = self.carry(math, q0, frame.q, state.target_yaw, state.target_pitch);
            let (cy, ylim) = clamp_flag(ny, y_lo, y_hi);
            let (cp, plim) = clamp_flag(np, p_lo, p_hi);
            state.yaw = cy;
            state.pitch = cp;
            if ylim {
                state.yaw_rate = 0.0;
            }
            if plim {
                state.pitch_rate = 0.0;
            }
            yaw_at_limit |= ylim;
            pitch_at_limit |= plim;
            state.target_yaw = det_clamp(ty, y_lo, y_hi);
            state.target_pitch = det_clamp(tp, p_lo, p_hi);
        }
        state.last_frame_q = frame.q;
        state.frame_valid = true;

        // 3. Aim.
        let raw = match aim {
            Aim::Hold => None,
            Aim::Angles { yaw, pitch } => Some((*yaw, *pitch)),
            Aim::Point(target) => {
                let m = compose(frame, self.muzzle_local(math, state.yaw, state.pitch)).p;
                let aim_point = self.lead_point(math, hooks, m, target)?;
                let d = frame.q.inv_rotate(aim_point - frame.p);
                if d.length_squared() <= self.aim_degenerate_sq {
                    None
                } else {
                    Some(self.angles_of(math, d, state.target_yaw, state.target_pitch))
                }
            }
        };
        if let Some((ry, rp)) = raw {
            state.target_yaw = select_target(self.yaw.target_rule, ry, state.yaw, y_lo, y_hi);
            state.target_pitch = select_target(self.pitch.target_rule, rp, state.pitch, p_lo, p_hi);
        }

        // 4. Drive.
        let (ny, nwy, nty, ylim) = self.drive(
            math,
            hooks,
            Axis::Yaw,
            (state.yaw, state.yaw_rate, state.target_yaw),
            (y_lo, y_hi),
            dt,
        )?;
        let (np, nwp, ntp, plim) = self.drive(
            math,
            hooks,
            Axis::Pitch,
            (state.pitch, state.pitch_rate, state.target_pitch),
            (p_lo, p_hi),
            dt,
        )?;
        yaw_at_limit |= ylim;
        pitch_at_limit |= plim;
        let yaw_accel = (nwy - state.yaw_rate) / dt;
        let pitch_accel = (nwp - state.pitch_rate) / dt;
        state.yaw = ny;
        state.yaw_rate = nwy;
        state.target_yaw = nty;
        state.pitch = np;
        state.pitch_rate = nwp;
        state.target_pitch = ntp;

        // 5. Escape hatch.
        hooks.adjust(state, dt);

        // 6. Report.
        let (ny_axis, np_axis) = self.world_axes(math, frame.q, state.yaw, state.pitch);
        let torque =
            ny_axis.scale(self.yaw.inertia * yaw_accel) + np_axis.scale(self.pitch.inertia * pitch_accel);
        let report = MountStepReport {
            muzzle: compose(frame, self.muzzle_local(math, state.yaw, state.pitch)),
            reaction_torque: -torque,
            yaw_accel,
            pitch_accel,
            yaw_at_limit,
            pitch_at_limit,
        };
        check_step_output(state, &report)?;
        Ok(report)
    }

    /// The world yaw and pitch joint axes for a mount frame rotation and angles.
    pub fn world_axes<M: DetMath + ?Sized>(
        &self,
        math: &M,
        frame_q: Quaternion,
        yaw: f32,
        pitch: f32,
    ) -> (Vec3, Vec3) {
        match self.order {
            JointOrder::YawThenPitch => {
                let qy = axis_quat(math, Vec3::Y, yaw);
                (frame_q.rotate(Vec3::Y), frame_q.rotate(qy.rotate(Vec3::X)))
            }
            JointOrder::PitchThenYaw => {
                let qp = axis_quat(math, Vec3::X, pitch);
                (frame_q.rotate(qp.rotate(Vec3::Y)), frame_q.rotate(Vec3::X))
            }
        }
    }

    /// Angles carried from frame rotation `q0` to `q1` keeping their world direction (stage 2).
    fn carry<M: DetMath + ?Sized>(
        &self,
        math: &M,
        q0: Quaternion,
        q1: Quaternion,
        yaw: f32,
        pitch: f32,
    ) -> (f32, f32) {
        let d = self.direction_of(math, yaw, pitch);
        let d1 = q1.inv_rotate(q0.rotate(d));
        let (y1, p1) = self.angles_of(math, d1, yaw, pitch);
        (yaw + wrap_pi(y1 - yaw), pitch + wrap_pi(p1 - pitch))
    }

    /// The world aim point of stage 3 by the [`LeadRule`]; a [`LeadRule::Hook`] answer must be finite.
    fn lead_point<M: DetMath + ?Sized, H: MountHooks + ?Sized>(
        &self,
        math: &M,
        hooks: &mut H,
        muzzle: Vec3,
        target: &TargetState,
    ) -> Result<Vec3, MountError> {
        match self.lead {
            LeadRule::Direct => Ok(target.position),
            LeadRule::Hook => {
                let p = hooks.lead_aim(muzzle, target);
                check(finite_vec(p), "hooks.lead_aim", "must be finite")?;
                Ok(p)
            }
            LeadRule::Linear {
                projectile_speed,
                iterations,
            } => {
                let at = |t: f32| {
                    target.position + target.velocity.scale(t) + target.acceleration.scale(0.5 * t * t)
                };
                let mut t = 0.0f32;
                for _ in 0..iterations {
                    let d = at(t) - muzzle;
                    t = DetMath::sqrt(math, d.length_squared()) / projectile_speed;
                }
                Ok(at(t))
            }
        }
    }

    /// Stage 4 for one axis: `(angle, rate, target)` in, `(angle, rate, target, clamped)` out. A
    /// [`Tracking::Hook`] answer must be finite.
    fn drive<M: DetMath + ?Sized, H: MountHooks + ?Sized>(
        &self,
        math: &M,
        hooks: &mut H,
        axis: Axis,
        (angle, rate, target): (f32, f32, f32),
        (lo, hi): (f32, f32),
        dt: f32,
    ) -> Result<(f32, f32, f32, bool), MountError> {
        let a = match axis {
            Axis::Yaw => &self.yaw,
            Axis::Pitch => &self.pitch,
        };
        let e = target - angle;
        let (mut next, mut w) = if self.tracking == Tracking::Snap {
            (target, e / dt)
        } else {
            let mut wc = match self.tracking {
                Tracking::Snap | Tracking::RateLimited => {
                    let direct = e / dt;
                    match a.max_accel {
                        Some(acc) => {
                            let h = 0.5 * acc * dt;
                            let brake = DetMath::sqrt(math, 2.0 * acc * abs(e) + h * h) - h;
                            let mag = det_min(abs(e) / dt, brake);
                            if e < 0.0 { -mag } else { mag }
                        }
                        None => direct,
                    }
                }
                Tracking::Pd { kp, kd } => rate + (kp * e - kd * rate) * dt,
                Tracking::Hook => {
                    let w = hooks.track(&TrackInput {
                        axis,
                        angle,
                        rate,
                        target,
                        error: e,
                        dt,
                    });
                    check(w.is_finite(), "hooks.track", "must be finite")?;
                    w
                }
            };
            if let Some(acc) = a.max_accel {
                wc = det_clamp(wc, rate - acc * dt, rate + acc * dt);
            }
            if let Some(r) = a.max_rate {
                wc = det_clamp(wc, -r, r);
            }
            (angle + wc * dt, wc)
        };
        let (clamped, hit) = clamp_flag(next, lo, hi);
        next = clamped;
        if hit {
            w = 0.0;
        }
        let mut next_target = target;
        if a.wrap == AngleWrap::Wrap {
            let reduced = wrap_pi(next);
            if (lo..=hi).contains(&reduced) {
                if reduced != next {
                    next_target = reduced + (target - next);
                }
                next = reduced;
            }
        }
        Ok((next, w, next_target, hit))
    }
}

/// The joint-frame forward, `-Z`.
const FORWARD: Vec3 = Vec3::new(0.0, 0.0, -1.0);

/// `a ∘ b`: `(a.q.rotate(b.p) + a.p, a.q * b.q)`, no renormalization.
pub fn compose(a: Transform, b: Transform) -> Transform {
    Transform::new(a.q.rotate(b.p) + a.p, a.q.mul_quat(b.q))
}

/// The rotation of `angle` radians about the unit `axis`, half angle through the provider.
pub fn axis_quat<M: DetMath + ?Sized>(math: &M, axis: Vec3, angle: f32) -> Quaternion {
    let (s, c) = DetMath::sin_cos(math, 0.5 * angle);
    Quaternion::from_axis_half_cos_sin(axis, c, s)
}

/// The 24-bit significand of the f32 constant [`TAU`]: `TAU = TAU_SIGNIFICAND · 2⁻²¹`.
const TAU_SIGNIFICAND: u64 = 0x00C9_0FDB;

/// `2⁻²¹`, exact.
const TWO_POW_NEG_21: f32 = f32::from_bits(106 << 23);
/// `2⁻²²`, exact.
const TWO_POW_NEG_22: f32 = f32::from_bits(105 << 23);

/// `2^s mod TAU_SIGNIFICAND` for `s < 128`, by square and multiply. Every product is below `2⁴⁸`.
fn pow2_mod_turn(s: u32) -> u64 {
    let (mut result, mut base, mut e) = (1u64, 2u64, s);
    while e != 0 {
        if e & 1 == 1 {
            result = result * base % TAU_SIGNIFICAND;
        }
        base = base * base % TAU_SIGNIFICAND;
        e >>= 1;
    }
    result
}

/// `x` reduced by whole multiples of the f32 constant [`TAU`] into `[-π, π)`, exactly (the module docs
/// have the operation order): no rounding for any finite `x`, however large; `x` itself for `x` in
/// `[-π, π)`; `-π` for `π` and for `-π`; a NaN for a non-finite `x`. The sign of `x` is applied last,
/// so `wrap_pi(-x) = -wrap_pi(x)` for every finite `x` except `±π`.
#[must_use]
pub fn wrap_pi(x: f32) -> f32 {
    if !x.is_finite() {
        return f32::NAN;
    }
    if (-PI..PI).contains(&x) {
        return x;
    }
    let negative = x < 0.0;
    let bits = (if negative { -x } else { x }).to_bits();
    let m = u64::from(bits & 0x007F_FFFF | 0x0080_0000);
    let e = ((bits >> 23) & 0xFF) as i32 - 150;
    // `|x| >= π` here, so `e >= -22` and `e + 21 >= -1`.
    let reduced = if e + 21 >= 0 {
        let r = (m * pow2_mod_turn((e + 21) as u32)) % TAU_SIGNIFICAND;
        let d = if 2 * r < TAU_SIGNIFICAND {
            r as i64
        } else {
            r as i64 - TAU_SIGNIFICAND as i64
        };
        (d as f32) * TWO_POW_NEG_21
    } else {
        let b = TAU_SIGNIFICAND << 1;
        let k = (2 * m + b) / (2 * b);
        let d = m as i64 - k as i64 * b as i64;
        (d as f32) * TWO_POW_NEG_22
    };
    let r = if negative { -reduced } else { reduced };
    debug_assert!((-PI..PI).contains(&r));
    r
}

/// The whole turns of [`TAU`] that cover a finite distance `d ≥ 0`: `ceil(d / TAU)`, written
/// `-((-(d / TAU)).floor())`, so the quotient rounds once and each floor is exact.
#[must_use]
pub fn turns_cover(d: f32) -> f32 {
    -((-(d / TAU)).floor())
}

/// The recoil impulse on the parent for a shot of `magnitude` (newton-seconds) from `muzzle`:
/// `-magnitude · muzzle.q.rotate(-Z)`, applied at `muzzle.p`.
pub fn recoil_impulse(muzzle: Transform, magnitude: f32) -> Vec3 {
    -muzzle.q.rotate(FORWARD).scale(magnitude)
}

fn abs(x: f32) -> f32 {
    if x < 0.0 { -x } else { x }
}

fn clamp_flag(x: f32, lo: f32, hi: f32) -> (f32, bool) {
    let c = det_clamp(x, lo, hi);
    (c, x < lo || x > hi)
}

/// Stage 3's [`TargetRule`] for one axis.
fn select_target(rule: TargetRule, raw: f32, current: f32, lo: f32, hi: f32) -> f32 {
    match rule {
        TargetRule::Direct => det_clamp(raw, lo, hi),
        TargetRule::Nearest => {
            let c = current + wrap_pi(raw - current);
            if (lo..=hi).contains(&c) {
                return c;
            }
            // The equivalent of `c` just inside the range on the side `c` is on.
            let candidate = if c < lo {
                c + TAU * turns_cover(lo - c)
            } else {
                c - TAU * turns_cover(c - hi)
            };
            if (lo..=hi).contains(&candidate) {
                return candidate;
            }
            // No equivalent inside the range: the end nearer `raw` by angle (ties go to the lower end).
            let d_lo = abs(wrap_pi(raw - lo));
            let d_hi = abs(wrap_pi(raw - hi));
            if d_lo <= d_hi { lo } else { hi }
        }
    }
}

fn finite_quat(q: Quaternion) -> bool {
    finite_vec(q.v) && q.s.is_finite()
}

fn finite_pose(t: Transform) -> bool {
    finite_vec(t.p) && finite_quat(t.q)
}

/// The first state field that is not finite, if any.
fn non_finite_state_field(s: &MountState) -> Option<&'static str> {
    [
        (s.yaw, "state.yaw"),
        (s.pitch, "state.pitch"),
        (s.yaw_rate, "state.yaw_rate"),
        (s.pitch_rate, "state.pitch_rate"),
        (s.target_yaw, "state.target_yaw"),
        (s.target_pitch, "state.target_pitch"),
    ]
    .into_iter()
    .find(|(v, _)| !v.is_finite())
    .map(|(_, field)| field)
    .or(if finite_quat(s.last_frame_q) {
        None
    } else {
        Some("state.frame_rotation")
    })
}

/// The finite-input contract of [`MountSettings::step`], checked before anything runs.
fn check_step_inputs(state: &MountState, parent: ParentPoses, aim: &Aim, dt: f32) -> Result<(), MountError> {
    check(dt.is_finite() && dt > 0.0, "dt", "must be finite and > 0")?;
    if let Some(field) = non_finite_state_field(state) {
        return check(false, field, "must be finite");
    }
    check(
        finite_pose(parent.before),
        "parent.before",
        "position and rotation must be finite",
    )?;
    check(
        finite_pose(parent.after),
        "parent.after",
        "position and rotation must be finite",
    )?;
    match aim {
        Aim::Hold => {}
        Aim::Angles { yaw, pitch } => {
            check(yaw.is_finite(), "aim.yaw", "must be finite")?;
            check(pitch.is_finite(), "aim.pitch", "must be finite")?;
        }
        Aim::Point(target) => {
            check(finite_vec(target.position), "aim.position", "must be finite")?;
            check(finite_vec(target.velocity), "aim.velocity", "must be finite")?;
            check(
                finite_vec(target.acceleration),
                "aim.acceleration",
                "must be finite",
            )?;
        }
    }
    Ok(())
}

/// A joint range: each end finite or unbounded on its own side (`-∞` below, `+∞` above), `lo ≤ hi`.
fn check_range(lo: f32, hi: f32, field: &'static str) -> Result<(), MountError> {
    check(
        !lo.is_nan() && lo != f32::INFINITY && !hi.is_nan() && hi != f32::NEG_INFINITY && lo <= hi,
        field,
        "must be a range: lo <= hi, each end finite or unbounded on its own side",
    )
}

/// The step's end: the state the hooks and the drive wrote, and the report, must be finite.
fn check_step_output(state: &MountState, report: &MountStepReport) -> Result<(), MountError> {
    const OVERFLOW: &str = "is not finite after the step: the arithmetic overflowed";
    if let Some(field) = non_finite_state_field(state) {
        return check(false, field, OVERFLOW);
    }
    check(finite_pose(report.muzzle), "muzzle", OVERFLOW)?;
    check(finite_vec(report.reaction_torque), "reaction_torque", OVERFLOW)?;
    check(report.yaw_accel.is_finite(), "yaw_accel", OVERFLOW)?;
    check(report.pitch_accel.is_finite(), "pitch_accel", OVERFLOW)
}
