// SPDX-License-Identifier: MPL-2.0
//! Deterministic body height and attitude computed from the feet (ADR-15581).
//!
//! # Body height
//!
//! The body height target is a weighted mean of every leg's ground elevation plus `clearance`:
//!
//! - A planted foot contributes its planted `y` with weight `1.0`.
//! - A swinging foot over ground contributes its ground line (`lift_off.y + (landing.y -
//!   lift_off.y) * progress`) with weight [`GaitPosture::swing_weight`].
//!
//! Body `y` approaches `body_height_target` with exponential ease `1 - exp(-dt / height_tau)` (via
//! [`DetMath::exp`]) and per-step displacement capped to `height_slew * dt`.
//!
//! # Body tilt (pitch and roll)
//!
//! Ground slopes `[a, b]` along the local `[right, forward]` axes come from a centered 2×2
//! least-squares plane fit `y = a * right + b * forward + c` through the planted feet (Eberly,
//! "Least Squares Fitting of Data by Linear or Quadratic Structures"). When the planted feet are
//! collinear (`det <= 1e-4 * spread^2`), swinging feet over ground are added at their ground line;
//! if all grounded feet remain collinear, the principal-axis 1-D minimum-norm slope is used; if all
//! feet coincide (or fewer than two exist), the previous ground angles hold.
//!
//! Ground angles are `atan2(b, 1)` for pitch and `atan2(a * cos(pitch), 1)` for roll (via
//! [`DetMath::atan2`] and [`DetMath::sin_cos`]), clamped to `[-max_pitch, max_pitch]` and
//! `[-max_roll, max_roll]`, multiplied by `attitude_weight`, and summed with optional locomotion
//! lean offsets (`throttle * pitch_thrust + aim * pitch_aim`, `strafe * roll_strafe`).
//!
//! Tracking supports two selectable dynamics modes:
//!
//! - **First-order exponential ease** (`attitude_spring_stiffness == 0.0`): exponential approach
//!   with time constant [`GaitPosture::attitude_tau`], rate-limited by
//!   [`GaitPosture::max_angular_rate`].
//! - **Second-order damped spring** (`attitude_spring_stiffness > 0.0`): angular acceleration
//!   `(target - angle) * stiffness - rate * damping`, rate clamped to `[-max_angular_rate,
//!   max_angular_rate]`, integrated semi-implicitly into `angle`.

use core::f32::consts::FRAC_PI_2;

use crate::det_math::DetMath;
use crate::float::{canon_zero, det_clamp, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Vec3};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

use super::pattern::MAX_LEGS;
use super::stepper::{FootMode, ForwardAxis, Frame, WalkerGaitParams, WalkerGaitState};

/// Identity quaternion `[x, y, z, w]`.
pub const IDENTITY_QUAT: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

/// Upper bound on total clamped tilt angle to keep `cos(angle)` strictly positive.
const MAX_TOTAL_TILT_RAD: f32 = FRAC_PI_2 - 1.0e-3;

/// Per-tick locomotion lean inputs added to ground-fitted attitude.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LeanInput {
    /// Forward/reverse throttle in `[-1, 1]`.
    pub throttle: f32,
    /// Lateral strafe in `[-1, 1]`.
    pub strafe: f32,
    /// Vertical aim command in `[-1, 1]`.
    pub aim: f32,
}

/// Parameters controlling how body elevation, pitch, and roll follow the feet and motion inputs.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GaitPosture {
    /// Weight of a swinging-over-ground foot in the body height target, in `[0, 1]`.
    pub swing_weight: f32,
    /// Exponential smoothing time constant for body height, seconds (`0.0` = immediate).
    pub height_tau: f32,
    /// Maximum vertical body speed, m/s (positive; `f32::INFINITY` = unlimited).
    pub height_slew: f32,
    /// Fraction of the fitted foot-plane pitch and roll adopted by the body, in `[0, 1]`.
    pub attitude_weight: f32,
    /// Maximum ground-fitted pitch before `attitude_weight`, radians in `[0, pi/2)`.
    pub max_pitch: f32,
    /// Maximum ground-fitted roll before `attitude_weight`, radians in `[0, pi/2)`.
    pub max_roll: f32,
    /// Exponential smoothing time constant for pitch and roll when `attitude_spring_stiffness == 0`,
    /// seconds (`0.0` = immediate).
    pub attitude_tau: f32,
    /// Forward pitch lean added at full forward throttle, radians in `(-pi/2, pi/2)`.
    pub pitch_thrust: f32,
    /// Pitch lean added at full vertical aim input, radians in `(-pi/2, pi/2)`.
    pub pitch_aim: f32,
    /// Lateral roll lean added at full strafe input, radians in `(-pi/2, pi/2)`.
    pub roll_strafe: f32,
    /// Second-order pitch/roll tracking stiffness (`s^-2`); `0.0` selects first-order exponential
    /// ease using `attitude_tau`.
    pub attitude_spring_stiffness: f32,
    /// Second-order pitch/roll damping (`s^-1`) used when `attitude_spring_stiffness > 0.0`.
    pub attitude_spring_damping: f32,
    /// Maximum pitch/roll angular rate, rad/s (positive; `f32::INFINITY` = unlimited).
    pub max_angular_rate: f32,
}

impl GaitPosture {
    /// Rigid upright posture: mean planted foot height plus clearance, zero tilt, no smoothing.
    pub const UPRIGHT: Self = Self {
        swing_weight: 0.0,
        height_tau: 0.0,
        height_slew: f32::INFINITY,
        attitude_weight: 0.0,
        max_pitch: 0.0,
        max_roll: 0.0,
        attitude_tau: 0.0,
        pitch_thrust: 0.0,
        pitch_aim: 0.0,
        roll_strafe: 0.0,
        attitude_spring_stiffness: 0.0,
        attitude_spring_damping: 0.0,
        max_angular_rate: f32::INFINITY,
    };

    /// Neutral Regia defaults: smooth foot-plane height and tilt following slopes up to 35 deg.
    pub const REGIA: Self = Self {
        swing_weight: 0.35,
        height_tau: 0.08,
        height_slew: 6.0,
        attitude_weight: 0.85,
        max_pitch: 0.610_865_24,
        max_roll: 0.610_865_24,
        attitude_tau: 0.1,
        pitch_thrust: 0.0,
        pitch_aim: 0.0,
        roll_strafe: 0.0,
        attitude_spring_stiffness: 0.0,
        attitude_spring_damping: 0.0,
        max_angular_rate: f32::INFINITY,
    };

    /// Validate that every field lies inside its documented range.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let unit = 0.0..=1.0;
        let angle = |a: f32| a.is_finite() && (0.0..FRAC_PI_2).contains(&a);
        let lean = |a: f32| a.is_finite() && a.abs() < FRAC_PI_2;
        let nonneg = |v: f32| v.is_finite() && v >= 0.0;
        unit.contains(&self.swing_weight)
            && unit.contains(&self.attitude_weight)
            && nonneg(self.height_tau)
            && !self.height_slew.is_nan()
            && self.height_slew > 0.0
            && angle(self.max_pitch)
            && angle(self.max_roll)
            && nonneg(self.attitude_tau)
            && lean(self.pitch_thrust)
            && lean(self.pitch_aim)
            && lean(self.roll_strafe)
            && nonneg(self.attitude_spring_stiffness)
            && nonneg(self.attitude_spring_damping)
            && !self.max_angular_rate.is_nan()
            && self.max_angular_rate > 0.0
    }
}

impl Default for GaitPosture {
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for GaitPosture {
    fn hash_into(&self, mix: &mut Mix) {
        self.swing_weight.hash_into(mix);
        self.height_tau.hash_into(mix);
        self.height_slew.hash_into(mix);
        self.attitude_weight.hash_into(mix);
        self.max_pitch.hash_into(mix);
        self.max_roll.hash_into(mix);
        self.attitude_tau.hash_into(mix);
        self.pitch_thrust.hash_into(mix);
        self.pitch_aim.hash_into(mix);
        self.roll_strafe.hash_into(mix);
        self.attitude_spring_stiffness.hash_into(mix);
        self.attitude_spring_damping.hash_into(mix);
        self.max_angular_rate.hash_into(mix);
    }
}

impl DetState for GaitPosture {
    const STATE_TAG: [u8; 8] = *b"gaitpost";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.swing_weight);
        w.f32(self.height_tau);
        w.f32(self.height_slew);
        w.f32(self.attitude_weight);
        w.f32(self.max_pitch);
        w.f32(self.max_roll);
        w.f32(self.attitude_tau);
        w.f32(self.pitch_thrust);
        w.f32(self.pitch_aim);
        w.f32(self.roll_strafe);
        w.f32(self.attitude_spring_stiffness);
        w.f32(self.attitude_spring_damping);
        w.f32(self.max_angular_rate);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let p = Self {
            swing_weight: r.f32()?,
            height_tau: r.f32()?,
            height_slew: r.f32()?,
            attitude_weight: r.f32()?,
            max_pitch: r.f32()?,
            max_roll: r.f32()?,
            attitude_tau: r.f32()?,
            pitch_thrust: r.f32()?,
            pitch_aim: r.f32()?,
            roll_strafe: r.f32()?,
            attitude_spring_stiffness: r.f32()?,
            attitude_spring_damping: r.f32()?,
            max_angular_rate: r.f32()?,
        };
        if !p.is_valid() {
            return Err(DetStateError::BadValue {
                detail: "invalid GaitPosture values".into(),
            });
        }
        Ok(p)
    }
}

/// First-order exponential ease from `from` toward `to` using [`DetMath::exp`].
fn ease<M: DetMath + ?Sized>(math: &M, from: f32, to: f32, tau: f32, dt: f32) -> f32 {
    if tau > 0.0 {
        let alpha = 1.0 - DetMath::exp(math, -dt / tau);
        from + (to - from) * alpha
    } else {
        to
    }
}

/// Result of fitting `y = a * right + b * forward + c` through local foot positions.
enum Fit {
    /// Non-degenerate 2-D plane fit `[a, b]`.
    Plane([f64; 2]),
    /// Collinear 1-D minimum-norm line slope `[a, b]`.
    Line([f64; 2]),
}

/// Centered 2×2 least-squares slope fit in `f64` using [`DetMath::sqrt_f64`].
fn fit_plane<M: DetMath + ?Sized>(math: &M, points: &[[f32; 3]]) -> Option<Fit> {
    let n = points.len();
    if n < 2 {
        return None;
    }
    let count = n as f64;
    let mut mr = 0.0_f64;
    let mut mf = 0.0_f64;
    for p in points {
        mr += f64::from(p[0]);
        mf += f64::from(p[1]);
    }
    mr /= count;
    mf /= count;
    let y0 = f64::from(points[0][2]);
    let (mut srr, mut sff, mut srf, mut sry, mut sfy) = (0.0_f64, 0.0, 0.0, 0.0, 0.0);
    let mut level = true;
    for p in points {
        let r = f64::from(p[0]) - mr;
        let f = f64::from(p[1]) - mf;
        let dy = f64::from(p[2]) - y0;
        level &= dy == 0.0;
        srr += r * r;
        sff += f * f;
        srf += r * f;
        sry += r * dy;
        sfy += f * dy;
    }
    let spread = srr + sff;
    if spread.is_nan() || spread <= 1.0e-12 {
        return None;
    }
    if level {
        return Some(Fit::Plane([0.0, 0.0]));
    }
    let det = srr * sff - srf * srf;
    if det > 1.0e-4 * spread * spread {
        let a = (sry * sff - sfy * srf) / det;
        let b = (sfy * srr - sry * srf) / det;
        return Some(Fit::Plane([a, b]));
    }
    let half = 0.5 * (srr - sff);
    let big = 0.5 * spread + DetMath::sqrt_f64(math, half * half + srf * srf);
    let (u, v) = (srf, big - srr);
    let (p, q) = (big - sff, srf);
    let (dr, df) = if u * u + v * v >= p * p + q * q {
        (u, v)
    } else {
        (p, q)
    };
    let len = DetMath::sqrt_f64(math, dr * dr + df * df);
    if len.is_nan() || len <= 0.0 {
        return Some(if srr >= sff {
            Fit::Line([sry / srr, 0.0])
        } else {
            Fit::Line([0.0, sfy / sff])
        });
    }
    let (dr, df) = (dr / len, df / len);
    let along = dr * dr * srr + 2.0 * dr * df * srf + df * df * sff;
    if along.is_nan() || along <= 0.0 {
        return None;
    }
    let slope = (dr * sry + df * sfy) / along;
    Some(Fit::Line([slope * dr, slope * df]))
}

impl WalkerGaitState {
    /// Weighted mean ground height under the feet, or `None` when no foot is planted or swinging
    /// over ground.
    pub(crate) fn floor_target(&self, params: &WalkerGaitParams) -> Option<f32> {
        let weight = params.posture.swing_weight;
        let mut sum = 0.0_f32;
        let mut count = 0.0_f32;
        for i in 0..self.leg_count() {
            let foot = &self.feet[i];
            if foot.planted {
                sum += foot.position[1];
                count += 1.0;
            } else if weight > 0.0 && self.over_ground(i) {
                sum += weight * self.swing_floor[i];
                count += weight;
            }
        }
        (count > 0.0).then(|| sum / count)
    }

    /// True while foot `i` is in a pattern or forced swing toward valid ground.
    pub(crate) fn over_ground(&self, i: usize) -> bool {
        !self.feet[i].planted
            && self.swing_grounded[i]
            && (self.swinging[i] || self.foot_modes[i] == FootMode::Forced)
    }

    /// Update `body_height_target` and `position[1]` from the feet plus `clearance`.
    pub(crate) fn follow_stance<M: DetMath + ?Sized>(
        &mut self,
        math: &M,
        params: &WalkerGaitParams,
        ease_from: Option<(f32, f32)>,
    ) {
        let Some(floor) = self.floor_target(params) else {
            return;
        };
        let target = floor + params.clearance;
        self.body_height_target = target;
        self.position[1] = match ease_from {
            None => target,
            Some((start, dt)) => {
                let posture = &params.posture;
                let mut y = ease(math, start, target, posture.height_tau, dt);
                let limit = posture.height_slew * dt;
                if limit.is_finite() {
                    let change = det_clamp(y - start, -limit, limit);
                    y = start + change;
                }
                y
            }
        };
    }

    /// Update `pitch`, `roll`, `pitch_rate`, `roll_rate`, and `attitude` from the foot plane and
    /// locomotion lean inputs.
    pub(crate) fn follow_attitude<M: DetMath + ?Sized>(
        &mut self,
        math: &M,
        params: &WalkerGaitParams,
        frame: Frame,
        lean: LeanInput,
        dt: Option<f32>,
    ) {
        let posture = &params.posture;
        let has_lean = posture.pitch_thrust != 0.0 || posture.pitch_aim != 0.0 || posture.roll_strafe != 0.0;
        if posture.attitude_weight <= 0.0 && !has_lean {
            self.pitch = 0.0;
            self.roll = 0.0;
            self.pitch_rate = 0.0;
            self.roll_rate = 0.0;
            self.attitude = IDENTITY_QUAT;
            return;
        }
        let (ground_pitch, ground_roll) = if posture.attitude_weight > 0.0 {
            match self.ground_angles(math, frame) {
                Some((p, r)) => (
                    det_clamp(p, -posture.max_pitch, posture.max_pitch) * posture.attitude_weight,
                    det_clamp(r, -posture.max_roll, posture.max_roll) * posture.attitude_weight,
                ),
                None => (self.pitch, self.roll),
            }
        } else {
            (0.0, 0.0)
        };
        let lean_pitch = lean.throttle * posture.pitch_thrust + lean.aim * posture.pitch_aim;
        let lean_roll = lean.strafe * posture.roll_strafe;
        let pitch_limit = det_min(
            MAX_TOTAL_TILT_RAD,
            posture.max_pitch * posture.attitude_weight
                + posture.pitch_thrust.abs()
                + posture.pitch_aim.abs(),
        );
        let roll_limit = det_min(
            MAX_TOTAL_TILT_RAD,
            posture.max_roll * posture.attitude_weight + posture.roll_strafe.abs(),
        );
        let target_pitch = det_clamp(ground_pitch + lean_pitch, -pitch_limit, pitch_limit);
        let target_roll = det_clamp(ground_roll + lean_roll, -roll_limit, roll_limit);

        match dt {
            None => {
                self.pitch = canon_zero(target_pitch);
                self.roll = canon_zero(target_roll);
                self.pitch_rate = 0.0;
                self.roll_rate = 0.0;
            }
            Some(dt) => {
                if posture.attitude_spring_stiffness > 0.0 {
                    let kp = posture.attitude_spring_stiffness;
                    let kd = posture.attitude_spring_damping;
                    let max_w = posture.max_angular_rate;
                    let ap = (target_pitch - self.pitch) * kp - self.pitch_rate * kd;
                    let ar = (target_roll - self.roll) * kp - self.roll_rate * kd;
                    let mut pr = self.pitch_rate + ap * dt;
                    let mut rr = self.roll_rate + ar * dt;
                    if max_w.is_finite() {
                        pr = det_clamp(pr, -max_w, max_w);
                        rr = det_clamp(rr, -max_w, max_w);
                    }
                    self.pitch_rate = canon_zero(pr);
                    self.roll_rate = canon_zero(rr);
                    self.pitch = canon_zero(det_clamp(self.pitch + pr * dt, -pitch_limit, pitch_limit));
                    self.roll = canon_zero(det_clamp(self.roll + rr * dt, -roll_limit, roll_limit));
                } else {
                    let mut next_p = ease(math, self.pitch, target_pitch, posture.attitude_tau, dt);
                    let mut next_r = ease(math, self.roll, target_roll, posture.attitude_tau, dt);
                    if posture.max_angular_rate.is_finite() {
                        let step_lim = posture.max_angular_rate * dt;
                        next_p = self.pitch + det_clamp(next_p - self.pitch, -step_lim, step_lim);
                        next_r = self.roll + det_clamp(next_r - self.roll, -step_lim, step_lim);
                    }
                    let clamped_p = det_clamp(next_p, -pitch_limit, pitch_limit);
                    let clamped_r = det_clamp(next_r, -roll_limit, roll_limit);
                    self.pitch_rate = canon_zero((clamped_p - self.pitch) / dt);
                    self.roll_rate = canon_zero((clamped_r - self.roll) / dt);
                    self.pitch = canon_zero(clamped_p);
                    self.roll = canon_zero(clamped_r);
                }
            }
        }
        self.attitude = attitude_quat_array(math, params.forward_axis, self.pitch, self.roll);
    }

    /// Ground pitch and roll in radians fitted through the grounded feet.
    fn ground_angles<M: DetMath + ?Sized>(&self, math: &M, frame: Frame) -> Option<(f32, f32)> {
        let mut points = [[0.0_f32; 3]; MAX_LEGS];
        let mut n = 0;
        for foot in self.feet() {
            if foot.planted {
                points[n] = self.local_foot(frame, foot.position, foot.position[1]);
                n += 1;
            }
        }
        let slopes = match fit_plane(math, &points[..n]) {
            Some(Fit::Plane(slopes)) => slopes,
            _ => {
                for i in 0..self.leg_count() {
                    if self.over_ground(i) {
                        points[n] = self.local_foot(frame, self.feet[i].position, self.swing_floor[i]);
                        n += 1;
                    }
                }
                match fit_plane(math, &points[..n])? {
                    Fit::Plane(slopes) | Fit::Line(slopes) => slopes,
                }
            }
        };
        let a = slopes[0] as f32;
        let b = slopes[1] as f32;
        if !a.is_finite() || !b.is_finite() {
            return None;
        }
        let pitch = DetMath::atan2(math, b, 1.0);
        let (_, cos_pitch) = DetMath::sin_cos(math, pitch);
        let roll = DetMath::atan2(math, a * cos_pitch, 1.0);
        Some((pitch, roll))
    }

    /// `[right, forward, y]` of a world point relative to body XZ.
    fn local_foot(&self, frame: Frame, point: [f32; 3], y: f32) -> [f32; 3] {
        let dx = point[0] - self.position[0];
        let dz = point[2] - self.position[2];
        [
            dx * frame.right[0] + dz * frame.right[1],
            dx * frame.forward[0] + dz * frame.forward[1],
            y,
        ]
    }
}

/// Build the local tilt quaternion `[x, y, z, w]` from `pitch` (positive raises nose) and `roll`
/// (positive raises local `+X` side). Returns [`IDENTITY_QUAT`] when both angles are zero.
#[must_use]
pub fn attitude_quat_array<M: DetMath + ?Sized>(
    math: &M,
    forward_axis: ForwardAxis,
    pitch: f32,
    roll: f32,
) -> [f32; 4] {
    if pitch == 0.0 && roll == 0.0 {
        return IDENTITY_QUAT;
    }
    let nose = match forward_axis {
        ForwardAxis::NegZ => pitch,
        ForwardAxis::PosZ => -pitch,
    };
    let (sx, cx) = DetMath::sin_cos(math, nose * 0.5);
    let (sz, cz) = DetMath::sin_cos(math, roll * 0.5);
    [
        canon_zero(cz * sx),
        canon_zero(0.0 - sx * sz),
        canon_zero(cx * sz),
        canon_zero(cx * cz),
    ]
}

/// Convert `[x, y, z, w]` array into a solver [`Quaternion`].
#[inline]
#[must_use]
pub const fn quat_from_xyzw(q: [f32; 4]) -> Quaternion {
    Quaternion::new(Vec3::new(q[0], q[1], q[2]), q[3])
}
