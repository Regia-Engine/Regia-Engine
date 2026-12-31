// SPDX-License-Identifier: MPL-2.0
//! Rigid grapple and carried-cargo follow for lockstep hover hulls (ADR-15625).
//!
//! The grapple is a sequential position projection, the same mass-weighted split Box2D uses in its
//! position solver (Erin Catto, GDC): orientation is corrected first, anchors are rebuilt from the
//! corrected attitudes, then the anchor error is split by inverse mass. A carried body is not a
//! collider. Its pose is the carrier pose plus a parent-frame offset, and the caller releases it.
//!
//! Arithmetic is [`PinnedLibm`] through [`Quaternion::from_axis_angle`] and [`Quaternion::normalize`],
//! in the same order as `regia_detsim::hover::host::hover_state_rotation`. Both Strict and Fast
//! call this path, so the two modes match. Angles wrap with [`wrap_angle`] (the same loop as the
//! hover host's `wrap_pi`, written with comparisons so the tick does not call `f32::abs`).
//!
//! # Tick
//!
//! [`solve_grapple_tick`] does this, and nothing else:
//! 1. Sort links by `(tug, target)` ascending.
//! 2. Refuse an out-of-range index, a self-link, or params that fail [`GrappleParams::validate`].
//!    The pose slice is unchanged when this step fails.
//! 3. Break pass, in that sorted order, on the poses from before any correction. A dead tug is
//!    [`BreakReason::CarrierDead`] (even when the target is also dead). A dead target is
//!    [`BreakReason::TargetDead`]. Otherwise, when `break_distance_m > 0` and the anchor error's
//!    squared length is **strictly greater** than `break_distance_m²`, the reason is
//!    [`BreakReason::Distance`]. Broken links are removed. Survivors stay in sorted order.
//! 4. Gauss–Seidel. `max_iter` is the largest `iterations` among survivors (each value is
//!    `1..=64`). For `iter` from `0` up to but not including `max_iter`, walk survivors in order
//!    and skip a link once `iter >= iterations`. Each visit runs `apply_link`.
//!
//! # One link visit
//!
//! Inverse mass is `1/mass` when `mass` is finite and `> 0`, otherwise `0`. `tug_drives` forces
//! the tug's inverse mass to `0` after that, so only the target moves. Weights are
//! `w = inv / (inv_tug + inv_target)` when the sum is `> 0`, otherwise both weights are `0`.
//!
//! 1. Yaw. `desired = wrap(tug.yaw + offset_yaw)`, `err = wrap(target.yaw - desired)`.
//!    Target yaw becomes `wrap(target.yaw - (err * w_target) * correction)` when `w_target != 0`.
//!    Tug yaw becomes `wrap(tug.yaw + (err * w_tug) * correction)` when `w_tug != 0`. A zero
//!    weight does not write that angle, so a driven tug keeps its yaw bits.
//! 2. When `lock_attitude` is set, the same split runs for cushion pitch (`offset_pitch`) and
//!    roll (`offset_roll`).
//! 3. Anchors, using the attitudes from steps 1–2 and [`grapple_rotation`]:
//!    `tug_anchor = tug.pos + R_tug * anchor_tug`,
//!    `desired = tug_anchor + R_tug * offset_tug`,
//!    `target_anchor = target.pos + R_target * anchor_target`,
//!    `error = target_anchor - desired`.
//!    Target position becomes `target.pos - error * (w_target * correction)` when `w_target != 0`.
//!    Tug position becomes `tug.pos + error * (w_tug * correction)` when `w_tug != 0`.
//!    [`Vec3::scale`] multiplies `x`, then `y`, then `z`.
//! 4. When `tug_drives` is set, after the position write: copy `yaw_rate` onto the target, and
//!    copy cushion-pitch rate and roll rate when `lock_attitude` is set. Target linear velocity
//!    becomes `tug.velocity + ω × r` with `ω = (0, tug.yaw_rate, 0)` and
//!    `r = R_tug * anchor_tug + R_tug * offset_tug - R_target * anchor_target`
//!    (addition left to right). `ω × r = (yaw_rate * r.z, 0, -yaw_rate * r.x)`.
//!    Pitch and roll rates are not part of `ω`.
//!
//! [`carry_follow`] is separate. `world_offset = R(carrier) * local_offset`,
//! `pos = carrier.pos + world_offset`, `yaw = wrap(carrier.yaw + local_yaw)`,
//! `velocity = carrier.velocity + ω × world_offset` with the carrier's yaw rate. The caller keeps
//! the previous pose when it releases the body.

use crate::det_math::PinnedLibm;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Vec3};
use crate::state::{DetReader, DetStateError, DetWriter};

/// Largest magnitude [`wrap_angle`] reduces by whole turns. A finite angle past this reads as `0`.
const WRAP_LIMIT: f32 = 1.0e4;

/// How [`grapple_rotation`] builds the attitude quaternion.
///
/// The operation order matches the hover seam host: yaw about `+Y`, then optional cushion pitch
/// about `+X` and roll about `+Z`, each through [`Quaternion::from_axis_angle`] with
/// [`PinnedLibm`], then [`Quaternion::normalize`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrappleRotation {
    /// `normalize(from_axis_angle(+Y, yaw))`.
    YawOnly,
    /// `normalize(Ry(yaw) * Rx(-cushion_pitch) * Rz(-roll))`.
    FullAttitude,
}

impl GrappleRotation {
    /// Byte stored by [`GrappleParams::write_state`] and by the tow book.
    #[must_use]
    pub const fn to_byte(self) -> u8 {
        match self {
            Self::YawOnly => 0,
            Self::FullAttitude => 1,
        }
    }

    /// Inverse of [`Self::to_byte`].
    ///
    /// # Errors
    ///
    /// [`DetStateError`] when `tag` is not `0` or `1`.
    pub fn from_byte(tag: u8) -> Result<Self, DetStateError> {
        match tag {
            0 => Ok(Self::YawOnly),
            1 => Ok(Self::FullAttitude),
            _ => Err(DetStateError::bad_value("unknown grapple rotation")),
        }
    }
}

impl StateHash for GrappleRotation {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.to_byte()));
    }
}

/// Why a grapple or carry link ended without a caller detach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreakReason {
    /// Target mass is strictly above the tug's limit. Recorded at attach, not during the tick.
    MassGate,
    /// Anchor error squared length is strictly above `break_distance_m²`.
    Distance,
    /// The tug (or the carrier, for cargo) is not alive.
    CarrierDead,
    /// The towed hull is not alive.
    TargetDead,
}

impl BreakReason {
    /// Stable lowercase code for agent reports.
    pub const fn code(self) -> &'static str {
        match self {
            Self::MassGate => "mass_gate",
            Self::Distance => "distance",
            Self::CarrierDead => "carrier_dead",
            Self::TargetDead => "target_dead",
        }
    }
}

impl StateHash for BreakReason {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::MassGate => 0u64,
            Self::Distance => 1,
            Self::CarrierDead => 2,
            Self::TargetDead => 3,
        };
        mix.u64(tag);
    }
}

/// One hull's pose as the grapple reads and writes it.
///
/// `cushion_pitch` is the nose-up angle that [`grapple_rotation`] feeds to `Rx(-cushion_pitch)`.
/// It is the hover state's cushion pitch, not the aim pitch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GrapplePose {
    /// World position, metres.
    pub pos: Vec3,
    /// Heading, radians. The solver writes it through [`wrap_angle`].
    pub yaw: f32,
    /// Nose-up cushion pitch, radians.
    pub cushion_pitch: f32,
    /// Right-side-down roll, radians.
    pub roll: f32,
    /// World linear velocity, metres per second.
    pub velocity: Vec3,
    /// Yaw rate about `+Y`, radians per second. This is the only term in the grapple's `ω`.
    pub yaw_rate: f32,
    /// Cushion-pitch rate, radians per second. Copied when `lock_attitude` is set; not in `ω`.
    pub cushion_pitch_rate: f32,
    /// Roll rate, radians per second. Copied when `lock_attitude` is set; not in `ω`.
    pub roll_rate: f32,
    /// Positive finite mass, kilograms. Zero or non-finite mass contributes inverse mass `0`.
    pub mass_kg: f32,
    /// `false` when the host has marked the hull dead.
    pub alive: bool,
}

impl Default for GrapplePose {
    fn default() -> Self {
        Self {
            pos: Vec3::ZERO,
            yaw: 0.0,
            cushion_pitch: 0.0,
            roll: 0.0,
            velocity: Vec3::ZERO,
            yaw_rate: 0.0,
            cushion_pitch_rate: 0.0,
            roll_rate: 0.0,
            mass_kg: 1.0,
            alive: true,
        }
    }
}

impl StateHash for GrapplePose {
    fn hash_into(&self, mix: &mut Mix) {
        self.pos.hash_into(mix);
        self.yaw.hash_into(mix);
        self.cushion_pitch.hash_into(mix);
        self.roll.hash_into(mix);
        self.velocity.hash_into(mix);
        self.yaw_rate.hash_into(mix);
        self.cushion_pitch_rate.hash_into(mix);
        self.roll_rate.hash_into(mix);
        self.mass_kg.hash_into(mix);
        self.alive.hash_into(mix);
    }
}

/// Caller-supplied grapple settings. Every threshold is a parameter; none is taken from a vehicle.
///
/// [`GrappleParams::rigid`] fills the documented neutral settings: anchors at the origin, a caller
/// offset, zero angle offsets, `correction = 1`, break disabled (`0`), one iteration, the tug
/// driven, attitude unlocked, [`GrappleRotation::YawOnly`], and the caller's mass limit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GrappleParams {
    /// Tug anchor in the tug's local frame, metres.
    pub anchor_tug: Vec3,
    /// Towed-hull anchor in the target's local frame, metres.
    pub anchor_target: Vec3,
    /// Desired target-anchor position in the tug's local frame, relative to `anchor_tug`.
    pub offset_tug: Vec3,
    /// Added to the tug yaw to form the target's desired yaw, radians.
    pub offset_yaw: f32,
    /// Added to the tug cushion pitch when `lock_attitude` is set, radians.
    pub offset_pitch: f32,
    /// Added to the tug roll when `lock_attitude` is set, radians.
    pub offset_roll: f32,
    /// Fraction of the error removed on one visit. Must lie in `(0, 1]`.
    pub correction: f32,
    /// Break when the anchor error is strictly longer than this, metres. `0` disables the check.
    pub break_distance_m: f32,
    /// Gauss–Seidel visits for this link. Must lie in `1..=64`.
    pub iterations: u32,
    /// When set, the tug's inverse mass is `0` and the target copies the tug's yaw rate and velocity.
    pub tug_drives: bool,
    /// When set, cushion pitch and roll use the same split as yaw, and their rates are copied if
    /// `tug_drives` is set.
    pub lock_attitude: bool,
    /// Attitude quaternion used for anchors, the carry offset, and the velocity lever arm.
    pub rotation: GrappleRotation,
    /// Heaviest target this tug may attach, kilograms. Equal mass is allowed; strictly above is not.
    pub mass_limit_kg: f32,
}

impl GrappleParams {
    /// Neutral rigid grapple: `offset_tug` in the tug frame and `mass_limit_kg` as the attach limit.
    #[must_use]
    pub fn rigid(offset_tug: Vec3, mass_limit_kg: f32) -> Self {
        Self {
            anchor_tug: Vec3::ZERO,
            anchor_target: Vec3::ZERO,
            offset_tug,
            offset_yaw: 0.0,
            offset_pitch: 0.0,
            offset_roll: 0.0,
            correction: 1.0,
            break_distance_m: 0.0,
            iterations: 1,
            tug_drives: true,
            lock_attitude: false,
            rotation: GrappleRotation::YawOnly,
            mass_limit_kg,
        }
    }

    /// `Ok(())` when every field is inside the domain [`solve_grapple_tick`] will run.
    ///
    /// # Errors
    ///
    /// [`GrappleError::BadParams`] names the field that failed.
    pub fn validate(&self) -> Result<(), GrappleError> {
        if !finite_vec(self.anchor_tug) || !finite_vec(self.anchor_target) {
            return Err(GrappleError::BadParams("anchor"));
        }
        if !finite_vec(self.offset_tug) {
            return Err(GrappleError::BadParams("offset"));
        }
        if !self.offset_yaw.is_finite() || !self.offset_pitch.is_finite() || !self.offset_roll.is_finite() {
            return Err(GrappleError::BadParams("angle"));
        }
        if !(self.correction > 0.0 && self.correction <= 1.0) {
            return Err(GrappleError::BadParams("correction"));
        }
        if !(self.break_distance_m >= 0.0 && self.break_distance_m.is_finite()) {
            return Err(GrappleError::BadParams("break_distance_m"));
        }
        if !(1..=64).contains(&self.iterations) {
            return Err(GrappleError::BadParams("iterations"));
        }
        if !(self.mass_limit_kg >= 0.0 && self.mass_limit_kg.is_finite()) {
            return Err(GrappleError::BadParams("mass_limit_kg"));
        }
        Ok(())
    }

    /// Write the fields in declaration order (raw IEEE bits for floats).
    pub fn write_state(&self, w: &mut DetWriter) {
        write_vec(w, self.anchor_tug);
        write_vec(w, self.anchor_target);
        write_vec(w, self.offset_tug);
        w.f32(self.offset_yaw);
        w.f32(self.offset_pitch);
        w.f32(self.offset_roll);
        w.f32(self.correction);
        w.f32(self.break_distance_m);
        w.u32(self.iterations);
        w.u8(flag_byte(self.tug_drives, self.lock_attitude));
        w.u8(self.rotation.to_byte());
        w.f32(self.mass_limit_kg);
    }

    /// Read the bytes from [`Self::write_state`].
    ///
    /// # Errors
    ///
    /// [`DetStateError`] when the bytes end early, the flag or rotation tag is unknown, or a field
    /// fails [`Self::validate`].
    pub fn read_state(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let params = Self {
            anchor_tug: read_vec(r)?,
            anchor_target: read_vec(r)?,
            offset_tug: read_vec(r)?,
            offset_yaw: r.f32()?,
            offset_pitch: r.f32()?,
            offset_roll: r.f32()?,
            correction: r.f32()?,
            break_distance_m: r.f32()?,
            iterations: r.u32()?,
            tug_drives: false,
            lock_attitude: false,
            rotation: GrappleRotation::YawOnly,
            mass_limit_kg: 0.0,
        };
        let flags = r.u8()?;
        let rotation = GrappleRotation::from_byte(r.u8()?)?;
        let mass_limit_kg = r.f32()?;
        let (tug_drives, lock_attitude) = match flags {
            0 => (false, false),
            1 => (true, false),
            2 => (false, true),
            3 => (true, true),
            _ => return Err(DetStateError::bad_value("unknown grapple flags")),
        };
        let params = Self {
            tug_drives,
            lock_attitude,
            rotation,
            mass_limit_kg,
            ..params
        };
        params
            .validate()
            .map_err(|_| DetStateError::bad_value("grapple params failed validation"))?;
        Ok(params)
    }
}

impl StateHash for GrappleParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.anchor_tug.hash_into(mix);
        self.anchor_target.hash_into(mix);
        self.offset_tug.hash_into(mix);
        self.offset_yaw.hash_into(mix);
        self.offset_pitch.hash_into(mix);
        self.offset_roll.hash_into(mix);
        self.correction.hash_into(mix);
        self.break_distance_m.hash_into(mix);
        mix.u64(u64::from(self.iterations));
        self.tug_drives.hash_into(mix);
        self.lock_attitude.hash_into(mix);
        self.rotation.hash_into(mix);
        self.mass_limit_kg.hash_into(mix);
    }
}

/// One grapple. `tug` and `target` index the pose slice, not a fleet handle of their own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GrappleLink {
    /// Pose index of the tug.
    pub tug: u32,
    /// Pose index of the towed hull.
    pub target: u32,
    /// Settings captured when the link was attached.
    pub params: GrappleParams,
}

impl StateHash for GrappleLink {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.tug));
        mix.u64(u64::from(self.target));
        self.params.hash_into(mix);
    }
}

/// A link removed by the break pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrappleBreak {
    /// Tug pose index.
    pub tug: u32,
    /// Target pose index.
    pub target: u32,
    /// Why the link was removed.
    pub reason: BreakReason,
}

/// Pose of a carried body after [`carry_follow`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CarryPose {
    /// World position, metres.
    pub pos: Vec3,
    /// Heading, radians, wrapped.
    pub yaw: f32,
    /// World linear velocity, metres per second.
    pub velocity: Vec3,
}

/// Why [`solve_grapple_tick`] refused to change poses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrappleError {
    /// `tug` or `target` is outside the pose slice.
    BadIndex {
        /// Tug index that was supplied.
        tug: u32,
        /// Target index that was supplied.
        target: u32,
        /// Pose slice length.
        len: u32,
    },
    /// `tug` and `target` are the same index.
    SameBody,
    /// A parameter is outside the documented domain. The string is the field name.
    BadParams(&'static str),
}

impl GrappleError {
    /// Stable lowercase code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::BadIndex { .. } => "tow_unknown_slot",
            Self::SameBody => "tow_same_hull",
            Self::BadParams(_) => "tow_bad_params",
        }
    }
}

impl core::fmt::Display for GrappleError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BadIndex { tug, target, len } => {
                write!(f, "tow_unknown_slot: tug {tug} target {target} len {len}")
            }
            Self::SameBody => f.write_str("tow_same_hull"),
            Self::BadParams(field) => write!(f, "tow_bad_params: {field}"),
        }
    }
}

impl std::error::Error for GrappleError {}

/// `true` when `target_mass_kg` is finite and `> 0`, `mass_limit_kg` is finite and `>= 0`, and
/// the target is not strictly above the limit. Equal mass is allowed.
#[must_use]
pub fn mass_allows(target_mass_kg: f32, mass_limit_kg: f32) -> bool {
    target_mass_kg.is_finite()
        && mass_limit_kg.is_finite()
        && target_mass_kg > 0.0
        && mass_limit_kg >= 0.0
        && target_mass_kg <= mass_limit_kg
}

/// Wrap `a` to `(-π, π]`.
///
/// A NaN comes back unchanged. A non-finite value comes back unchanged. A finite value whose
/// magnitude is above `1.0e4` (compared as `a > LIMIT` or `a < -LIMIT`, not `abs`) comes
/// back as `0`. Otherwise subtract or add `τ` until the value lies in `(-π, π]`.
#[must_use]
pub fn wrap_angle(a: f32) -> f32 {
    if a.is_nan() {
        return a;
    }
    if a > WRAP_LIMIT || a < -WRAP_LIMIT {
        return if a.is_finite() { 0.0 } else { a };
    }
    let mut a = a;
    while a > core::f32::consts::PI {
        a -= core::f32::consts::TAU;
    }
    while a <= -core::f32::consts::PI {
        a += core::f32::consts::TAU;
    }
    a
}

/// Attitude quaternion for `pose` under `mode`. See [`GrappleRotation`].
#[must_use]
pub fn grapple_rotation(pose: &GrapplePose, mode: GrappleRotation) -> Quaternion {
    let qy = Quaternion::from_axis_angle(Vec3::Y, pose.yaw, &PinnedLibm);
    match mode {
        GrappleRotation::YawOnly => qy.normalize(),
        GrappleRotation::FullAttitude => {
            let qx = Quaternion::from_axis_angle(Vec3::X, -pose.cushion_pitch, &PinnedLibm);
            let qz = Quaternion::from_axis_angle(Vec3::Z, -pose.roll, &PinnedLibm);
            qy.mul_quat(qx).mul_quat(qz).normalize()
        }
    }
}

/// Parent the carried offset to `carrier`. See the module docs for the operation order.
#[must_use]
pub fn carry_follow(
    carrier: &GrapplePose,
    local_offset: Vec3,
    local_yaw: f32,
    rotation: GrappleRotation,
) -> CarryPose {
    let rot = grapple_rotation(carrier, rotation);
    let world_offset = rot.rotate(local_offset);
    let pos = carrier.pos + world_offset;
    let yaw = wrap_angle(carrier.yaw + local_yaw);
    let velocity = carrier.velocity + yaw_cross(carrier.yaw_rate, world_offset);
    CarryPose { pos, yaw, velocity }
}

/// Project `links` onto `poses` for one tick.
///
/// Break records are in sorted link order. Survivors remain in `links`, sorted, and are the only
/// poses the position pass writes. See the module docs for the operation order.
///
/// # Errors
///
/// [`GrappleError`] when an index, a self-link, or a parameter is invalid. Poses are unchanged.
pub fn solve_grapple_tick(
    poses: &mut [GrapplePose],
    links: &mut Vec<GrappleLink>,
) -> Result<Vec<GrappleBreak>, GrappleError> {
    links.sort_by_key(|link| (link.tug, link.target));
    let len = u32::try_from(poses.len()).unwrap_or(u32::MAX);
    for link in links.iter() {
        if link.tug == link.target {
            return Err(GrappleError::SameBody);
        }
        if link.tug >= len || link.target >= len || (link.tug as usize) >= poses.len() {
            return Err(GrappleError::BadIndex {
                tug: link.tug,
                target: link.target,
                len,
            });
        }
        link.params.validate()?;
    }
    let mut broken = Vec::new();
    let mut kept = Vec::with_capacity(links.len());
    for link in links.drain(..) {
        if let Some(reason) = break_reason(poses, &link) {
            broken.push(GrappleBreak {
                tug: link.tug,
                target: link.target,
                reason,
            });
        } else {
            kept.push(link);
        }
    }
    *links = kept;
    let mut max_iter = 0u32;
    for link in links.iter() {
        if link.params.iterations > max_iter {
            max_iter = link.params.iterations;
        }
    }
    for iter in 0..max_iter {
        for link in links.iter() {
            if iter >= link.params.iterations {
                continue;
            }
            apply_link(poses, link);
        }
    }
    Ok(broken)
}

fn break_reason(poses: &[GrapplePose], link: &GrappleLink) -> Option<BreakReason> {
    let tug = &poses[link.tug as usize];
    let target = &poses[link.target as usize];
    if !tug.alive {
        return Some(BreakReason::CarrierDead);
    }
    if !target.alive {
        return Some(BreakReason::TargetDead);
    }
    let limit = link.params.break_distance_m;
    if limit > 0.0 {
        let error = anchor_error(tug, target, &link.params);
        let limit2 = limit * limit;
        if error.length_squared() > limit2 {
            return Some(BreakReason::Distance);
        }
    }
    None
}

fn apply_link(poses: &mut [GrapplePose], link: &GrappleLink) {
    let tug_i = link.tug as usize;
    let target_i = link.target as usize;
    let mut tug = poses[tug_i];
    let mut target = poses[target_i];
    let params = &link.params;
    let mut inv_tug = inv_mass(tug.mass_kg);
    let inv_target = inv_mass(target.mass_kg);
    if params.tug_drives {
        inv_tug = 0.0;
    }
    let sum = inv_tug + inv_target;
    let (w_tug, w_target) = if sum == f32::INFINITY {
        // The inverse of a subnormal mass overflows; the shares are the same in `f64`.
        let inv = |mass: f32| 1.0 / f64::from(mass);
        let inv_tug = if inv_tug > 0.0 { inv(tug.mass_kg) } else { 0.0 };
        let inv_target = if inv_target > 0.0 {
            inv(target.mass_kg)
        } else {
            0.0
        };
        let sum = inv_tug + inv_target;
        ((inv_tug / sum) as f32, (inv_target / sum) as f32)
    } else if sum > 0.0 {
        (inv_tug / sum, inv_target / sum)
    } else {
        (0.0, 0.0)
    };
    correct_scalar(
        &mut tug.yaw,
        &mut target.yaw,
        params.offset_yaw,
        w_tug,
        w_target,
        params.correction,
    );
    if params.lock_attitude {
        correct_scalar(
            &mut tug.cushion_pitch,
            &mut target.cushion_pitch,
            params.offset_pitch,
            w_tug,
            w_target,
            params.correction,
        );
        correct_scalar(
            &mut tug.roll,
            &mut target.roll,
            params.offset_roll,
            w_tug,
            w_target,
            params.correction,
        );
    }
    let error = anchor_error(&tug, &target, params);
    if w_target != 0.0 {
        let k = w_target * params.correction;
        target.pos -= error.scale(k);
    }
    if w_tug != 0.0 {
        let k = w_tug * params.correction;
        tug.pos += error.scale(k);
    }
    if params.tug_drives {
        target.yaw_rate = tug.yaw_rate;
        if params.lock_attitude {
            target.cushion_pitch_rate = tug.cushion_pitch_rate;
            target.roll_rate = tug.roll_rate;
        }
        let rot_tug = grapple_rotation(&tug, params.rotation);
        let rot_target = grapple_rotation(&target, params.rotation);
        let r_tug = rot_tug.rotate(params.anchor_tug);
        let r_off = rot_tug.rotate(params.offset_tug);
        let r_towed = rot_target.rotate(params.anchor_target);
        let r = (r_tug + r_off) - r_towed;
        target.velocity = tug.velocity + yaw_cross(tug.yaw_rate, r);
    }
    poses[tug_i] = tug;
    poses[target_i] = target;
}

fn correct_scalar(
    tug_angle: &mut f32,
    target_angle: &mut f32,
    offset: f32,
    w_tug: f32,
    w_target: f32,
    correction: f32,
) {
    let desired = wrap_angle(*tug_angle + offset);
    let err = wrap_angle(*target_angle - desired);
    if w_target != 0.0 {
        *target_angle = wrap_angle(*target_angle - (err * w_target) * correction);
    }
    if w_tug != 0.0 {
        *tug_angle = wrap_angle(*tug_angle + (err * w_tug) * correction);
    }
}

fn anchor_error(tug: &GrapplePose, target: &GrapplePose, params: &GrappleParams) -> Vec3 {
    let rot_tug = grapple_rotation(tug, params.rotation);
    let rot_target = grapple_rotation(target, params.rotation);
    let tug_anchor = tug.pos + rot_tug.rotate(params.anchor_tug);
    let desired = tug_anchor + rot_tug.rotate(params.offset_tug);
    let target_anchor = target.pos + rot_target.rotate(params.anchor_target);
    target_anchor - desired
}

fn yaw_cross(yaw_rate: f32, r: Vec3) -> Vec3 {
    Vec3::new(yaw_rate * r.z, 0.0, -yaw_rate * r.x)
}

fn inv_mass(mass: f32) -> f32 {
    if mass > 0.0 && mass.is_finite() {
        1.0 / mass
    } else {
        0.0
    }
}

fn finite_vec(v: Vec3) -> bool {
    v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
}

fn flag_byte(tug_drives: bool, lock_attitude: bool) -> u8 {
    let mut bits = 0u8;
    if tug_drives {
        bits |= 1;
    }
    if lock_attitude {
        bits |= 2;
    }
    bits
}

fn write_vec(w: &mut DetWriter, v: Vec3) {
    w.f32(v.x);
    w.f32(v.y);
    w.f32(v.z);
}

fn read_vec(r: &mut DetReader<'_>) -> Result<Vec3, DetStateError> {
    Ok(Vec3::new(r.f32()?, r.f32()?, r.f32()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::StateHash;
    use crate::state::DetReadLimits;

    fn pose_at(pos: Vec3, mass: f32) -> GrapplePose {
        GrapplePose {
            pos,
            mass_kg: mass,
            ..GrapplePose::default()
        }
    }

    fn bits3(v: Vec3) -> [u32; 3] {
        [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]
    }

    #[test]
    fn mass_gate_allows_equal_and_refuses_heavier() {
        assert!(mass_allows(1000.0, 1000.0));
        assert!(!mass_allows(1001.0, 1000.0));
        assert!(!mass_allows(0.0, 1000.0));
        assert!(!mass_allows(10.0, -1.0));
        assert!(!mass_allows(f32::NAN, 10.0));
        assert!(!mass_allows(10.0, f32::INFINITY));
    }

    #[test]
    fn wrap_angle_matches_the_documented_loop() {
        let tau = core::f32::consts::TAU;
        assert_eq!(wrap_angle(4.0).to_bits(), (4.0 - tau).to_bits());
        assert_eq!(wrap_angle(-4.0).to_bits(), (-4.0 + tau).to_bits());
        assert_eq!(wrap_angle(0.25).to_bits(), 0.25f32.to_bits());
        assert_eq!(wrap_angle(1.0e5).to_bits(), 0.0f32.to_bits());
        assert!(wrap_angle(f32::NAN).is_nan());
        assert!(wrap_angle(f32::INFINITY).is_infinite());
        assert_eq!(
            wrap_angle(-core::f32::consts::PI).to_bits(),
            core::f32::consts::PI.to_bits()
        );
    }

    #[test]
    fn one_visit_snaps_a_driven_target_onto_the_offset() {
        let mut poses = [
            pose_at(Vec3::ZERO, 2000.0),
            pose_at(Vec3::new(0.0, 0.0, -10.0), 500.0),
        ];
        poses[0].velocity = Vec3::new(1.0, 2.0, 3.0);
        poses[0].yaw_rate = 0.5;
        poses[1].yaw = 0.4;
        let params = GrappleParams::rigid(Vec3::new(0.0, 0.0, -8.0), 1.0e6);
        let mut links = vec![GrappleLink {
            tug: 0,
            target: 1,
            params,
        }];
        let broken = solve_grapple_tick(&mut poses, &mut links).expect("solve");
        assert!(broken.is_empty());
        assert_eq!(bits3(poses[1].pos), bits3(Vec3::new(0.0, 0.0, -8.0)));
        assert_eq!(poses[0].pos.z.to_bits(), 0.0f32.to_bits());
        assert_eq!(poses[1].yaw.to_bits(), 0.0f32.to_bits());
        assert_eq!(poses[1].yaw_rate.to_bits(), 0.5f32.to_bits());
        // r = (0,0,-8), ω × r = (0.5 * -8, 0, 0) = (-4, 0, 0).
        assert_eq!(bits3(poses[1].velocity), bits3(Vec3::new(-3.0, 2.0, 3.0)));
        let again = poses;
        let broken = solve_grapple_tick(&mut poses, &mut links).expect("second");
        assert!(broken.is_empty());
        assert_eq!(bits3(poses[1].pos), bits3(again[1].pos));
        assert_eq!(poses[1].yaw.to_bits(), again[1].yaw.to_bits());
        assert_eq!(bits3(poses[1].velocity), bits3(again[1].velocity));
    }

    #[test]
    fn inverse_mass_split_moves_the_lighter_hull_farther() {
        let mut poses = [
            pose_at(Vec3::ZERO, 1000.0),
            pose_at(Vec3::new(0.0, 0.0, -10.0), 3000.0),
        ];
        let mut params = GrappleParams::rigid(Vec3::new(0.0, 0.0, -8.0), 1.0e6);
        params.tug_drives = false;
        let mut links = vec![GrappleLink {
            tug: 0,
            target: 1,
            params,
        }];
        solve_grapple_tick(&mut poses, &mut links).expect("solve");
        let tug_disp = 0.0 - poses[0].pos.z;
        let target_disp = poses[1].pos.z - (-10.0);
        assert!(tug_disp > target_disp);
        assert!(tug_disp > 0.0);
        assert!(target_disp > 0.0);
        let inv_tug = 1.0f32 / 1000.0;
        let inv_target = 1.0f32 / 3000.0;
        let sum = inv_tug + inv_target;
        let w_tug = inv_tug / sum;
        let w_target = inv_target / sum;
        let error_z = -2.0f32;
        let expect_tug_z = error_z * w_tug;
        let expect_target_z = -10.0f32 - error_z * w_target;
        assert_eq!(poses[0].pos.z.to_bits(), expect_tug_z.to_bits());
        assert_eq!(poses[1].pos.z.to_bits(), expect_target_z.to_bits());
        assert_eq!(poses[1].velocity.x.to_bits(), 0.0f32.to_bits());
    }

    #[test]
    fn distance_break_removes_the_link_before_correction() {
        let mut poses = [
            pose_at(Vec3::ZERO, 1000.0),
            pose_at(Vec3::new(0.0, 0.0, -10.0), 1000.0),
        ];
        let start = bits3(poses[1].pos);
        let mut params = GrappleParams::rigid(Vec3::new(0.0, 0.0, -8.0), 1.0e6);
        params.break_distance_m = 0.5;
        let mut links = vec![GrappleLink {
            tug: 0,
            target: 1,
            params,
        }];
        let broken = solve_grapple_tick(&mut poses, &mut links).expect("solve");
        assert!(links.is_empty());
        assert_eq!(broken.len(), 1);
        assert_eq!(broken[0].reason, BreakReason::Distance);
        assert_eq!(bits3(poses[1].pos), start);
        params.break_distance_m = 2.0;
        links.push(GrappleLink {
            tug: 0,
            target: 1,
            params,
        });
        let broken = solve_grapple_tick(&mut poses, &mut links).expect("on the limit");
        assert!(broken.is_empty(), "error length equal to the limit stays linked");
        assert_eq!(links.len(), 1);
    }

    #[test]
    fn dead_tug_breaks_before_a_dead_target() {
        let mut poses = [pose_at(Vec3::ZERO, 1.0), pose_at(Vec3::new(0.0, 0.0, -8.0), 1.0)];
        poses[0].alive = false;
        poses[1].alive = false;
        let mut links = vec![GrappleLink {
            tug: 0,
            target: 1,
            params: GrappleParams::rigid(Vec3::new(0.0, 0.0, -8.0), 10.0),
        }];
        let broken = solve_grapple_tick(&mut poses, &mut links).expect("solve");
        assert_eq!(broken[0].reason, BreakReason::CarrierDead);
        poses[0].alive = true;
        links.push(GrappleLink {
            tug: 0,
            target: 1,
            params: GrappleParams::rigid(Vec3::new(0.0, 0.0, -8.0), 10.0),
        });
        let broken = solve_grapple_tick(&mut poses, &mut links).expect("target");
        assert_eq!(broken[0].reason, BreakReason::TargetDead);
    }

    #[test]
    fn positive_yaw_swings_a_rear_offset_toward_negative_x() {
        let mut tug = pose_at(Vec3::ZERO, 1000.0);
        tug.yaw = core::f32::consts::FRAC_PI_2;
        let rot = grapple_rotation(&tug, GrappleRotation::YawOnly);
        let swung = rot.rotate(Vec3::new(0.0, 0.0, -8.0));
        assert!(swung.x < -1.0, "x={}", swung.x);
        let start = Vec3::new(10.0, 0.0, 10.0);
        let mut poses = [tug, pose_at(start, 100.0)];
        let mut links = vec![GrappleLink {
            tug: 0,
            target: 1,
            params: GrappleParams::rigid(Vec3::new(0.0, 0.0, -8.0), 1.0e6),
        }];
        solve_grapple_tick(&mut poses, &mut links).expect("solve");
        // Replay the documented visit: yaw first, then `(pos + R*0) + R*offset`.
        // Rotating a zero anchor is not a bit-exact zero, so the pose is not `swung` alone.
        let desired_yaw = wrap_angle(tug.yaw);
        let err = wrap_angle(0.0 - desired_yaw);
        let target_yaw = wrap_angle(0.0 - err);
        assert_eq!(poses[1].yaw.to_bits(), target_yaw.to_bits());
        let mut replay_target = pose_at(start, 100.0);
        replay_target.yaw = target_yaw;
        let rot_tug = grapple_rotation(&tug, GrappleRotation::YawOnly);
        let rot_target = grapple_rotation(&replay_target, GrappleRotation::YawOnly);
        let tug_anchor = tug.pos + rot_tug.rotate(Vec3::ZERO);
        let desired = tug_anchor + rot_tug.rotate(Vec3::new(0.0, 0.0, -8.0));
        let target_anchor = start + rot_target.rotate(Vec3::ZERO);
        let error = target_anchor - desired;
        assert_eq!(bits3(poses[1].pos), bits3(start - error));
        assert!(poses[1].pos.x < -1.0, "towed x={}", poses[1].pos.x);
    }

    #[test]
    fn carry_follow_parents_the_offset_and_the_yaw_rate() {
        let mut carrier = pose_at(Vec3::new(1.0, 2.0, 3.0), 1000.0);
        carrier.velocity = Vec3::new(1.0, 0.0, 0.0);
        carrier.yaw_rate = 0.25;
        let followed = carry_follow(&carrier, Vec3::new(0.0, 0.0, -4.0), 0.1, GrappleRotation::YawOnly);
        assert_eq!(bits3(followed.pos), bits3(Vec3::new(1.0, 2.0, -1.0)));
        assert_eq!(followed.yaw.to_bits(), 0.1f32.to_bits());
        assert_eq!(bits3(followed.velocity), bits3(Vec3::new(0.0, 0.0, 0.0)));
    }

    #[test]
    fn two_solves_and_a_snapshot_round_trip_match() {
        let mut a = [
            pose_at(Vec3::new(1.0, 0.5, 2.0), 800.0),
            pose_at(Vec3::ZERO, 400.0),
        ];
        a[0].yaw = 0.3;
        a[0].yaw_rate = -0.2;
        let mut b = a;
        let params = GrappleParams::rigid(Vec3::new(0.0, 0.25, -4.0), 5000.0);
        let mut links_a = vec![GrappleLink {
            tug: 0,
            target: 1,
            params,
        }];
        let mut links_b = links_a.clone();
        solve_grapple_tick(&mut a, &mut links_a).expect("a");
        solve_grapple_tick(&mut b, &mut links_b).expect("b");
        assert_eq!(bits3(a[1].pos), bits3(b[1].pos));
        assert_eq!(a[1].state_hash(), b[1].state_hash());
        let mut w = DetWriter::new();
        params.write_state(&mut w);
        let bytes = w.into_bytes().expect("bytes");
        let mut r = DetReader::new(&bytes, DetReadLimits::DEFAULT).expect("reader");
        let back = GrappleParams::read_state(&mut r).expect("read");
        assert_eq!(back.state_hash(), params.state_hash());
    }

    #[test]
    fn bad_index_does_not_move_poses() {
        let mut poses = [pose_at(Vec3::ZERO, 1.0)];
        let start = poses[0].state_hash();
        let mut links = vec![GrappleLink {
            tug: 0,
            target: 3,
            params: GrappleParams::rigid(Vec3::ZERO, 1.0),
        }];
        let err = solve_grapple_tick(&mut poses, &mut links).expect_err("index");
        assert_eq!(err.code(), "tow_unknown_slot");
        assert_eq!(poses[0].state_hash(), start);
        links[0].target = 0;
        let err = solve_grapple_tick(&mut poses, &mut links).expect_err("same");
        assert_eq!(err.code(), "tow_same_hull");
    }
}

#[cfg(test)]
mod tiny_mass_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn grapple_link_subnormal_target_mass_stays_finite() {
        let params = GrappleParams::rigid(Vec3::new(0.0, 0.0, 2.0), 1.0e6);
        let params = GrappleParams {
            tug_drives: false,
            ..params
        };
        let tug = GrapplePose {
            mass_kg: 1000.0,
            ..GrapplePose::default()
        };
        let target = GrapplePose {
            pos: Vec3::new(0.0, 0.0, 2.5),
            mass_kg: 1.0e-40_f32,
            ..GrapplePose::default()
        };
        assert!(mass_allows(target.mass_kg, params.mass_limit_kg));
        let mut poses = [tug, target];
        let mut links = vec![GrappleLink {
            tug: 0,
            target: 1,
            params,
        }];
        solve_grapple_tick(&mut poses, &mut links).unwrap();
        assert!(poses[1].pos.is_finite(), "pos became {:?}", poses[1].pos);
        assert!(poses[1].yaw.is_finite(), "yaw became {}", poses[1].yaw);
    }
}
