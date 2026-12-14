// SPDX-License-Identifier: MPL-2.0
//! Parameterized brush tire curve layered inside the [`super::TireJoint`] friction ellipse.
//!
//! # Mathematical formulation
//!
//! Re-derived from public vehicle-dynamics literature:
//! - Hans B. Pacejka, *Tire and Vehicle Dynamics*, 3rd ed., Butterworth-Heinemann (2012), Chapter 3
//!   (steady-state brush model with parabolic contact-patch pressure distribution and combined-slip
//!   friction ellipse).
//! - Jacob Svendenius and Magnus Gafvert, "A Brush-Model Based Semi-Empirical Tire-Model for
//!   Combined Slips", *SAE Technical Paper 2004-01-1064* (2004).
//! - Jacob Svendenius, *Tire Models for Use in Braking Applications*, Licentiate Thesis
//!   ISRN LUTFD2/TFRT--3232--SE, Lund University (2003).
//! - Bengt Jacobson et al., *Vehicle Dynamics Compendium*, Chalmers University of Technology
//!   (2015-2023), Chapter 2 (brush tire model and combined-slip envelope).
//!
//! The curve strictly scales the available force **inside** the [`super::TireJoint`] hard friction
//! ellipse (`lateral_scale` and `rolling_scale` clamped to `[0, 1]`). When [`BrushTireParams::enabled`]
//! is `false`, the brush layer is bypassed completely so simulation outputs are bit-for-bit identical
//! to the unmodified tire-joint friction ellipse.
//!
//! Operation order (Strict deterministic):
//! 1. Compute `min_speed = det_max(params.min_speed, 1.0e-3)`, then
//!    `v_ref = det_max(v_long.abs(), min_speed)`.
//! 2. Compute dimensionless longitudinal slip `kappa = (wheel_speed - v_long) / v_ref` and lateral
//!    slip `tan_alpha = -v_lat / v_ref`.
//! 3. Normalize by stiffness and peak slip:
//!    `inv_peak = 1.0 / det_max(params.peak_slip, 1.0e-3)`,
//!    `theta_x = (kappa * det_max(params.longitudinal_stiffness, 0.0)) * inv_peak`,
//!    `theta_y = (tan_alpha * det_max(params.lateral_stiffness, 0.0)) * inv_peak`,
//!    with one f32 rounding after each multiplication and the reciprocal division,
//!    `theta = sqrt(theta_x * theta_x + theta_y * theta_y)`.
//! 4. Evaluate the Pacejka Ch. 3 parabolic brush adhesion curve for `theta <= 1`:
//!    `f(theta) = peak_factor * (3 * theta - 3 * theta^2 + theta^3)`,
//!    and the Svendenius post-peak kinetic falloff for `theta > 1`:
//!    `f(theta) = falloff_factor + (peak_factor - falloff_factor) * exp(-(theta - 1) * falloff_rate)`.
//! 5. Blend smoothly toward `1.0` below `min_speed` (`blend = det_clamp(motion / min_speed, 0, 1)`)
//!    so stationary tires retain full static friction on slopes without creeping.

use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::sqrt;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Plain-number parameters for the parameterized brush tire curve.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BrushTireParams {
    /// Master switch. When `false`, the brush curve is skipped completely and the tire joint uses
    /// its unmodified friction ellipse bit for bit.
    pub enabled: bool,
    /// Dimensionless longitudinal slip stiffness multiplier (higher = stiffer longitudinal build-up).
    pub longitudinal_stiffness: f32,
    /// Dimensionless lateral slip stiffness multiplier (higher = stiffer cornering build-up).
    pub lateral_stiffness: f32,
    /// Peak normalized grip fraction of the tire joint's friction ellipse (`(0, 1]`).
    pub peak_factor: f32,
    /// Combined dimensionless slip magnitude at which peak grip is reached (e.g. `0.15`).
    pub peak_slip: f32,
    /// Asymptotic kinetic grip fraction of the friction ellipse at high slip (`(0, peak_factor]`).
    pub falloff_factor: f32,
    /// Exponential decay rate from `peak_factor` toward `falloff_factor` past `peak_slip`.
    pub falloff_rate: f32,
    /// Speed regularization threshold in m/s below which the tire blends smoothly to full static
    /// adhesion (`1.0`).
    pub min_speed: f32,
}

impl Default for BrushTireParams {
    fn default() -> Self {
        Self {
            enabled: false,
            longitudinal_stiffness: 1.0,
            lateral_stiffness: 1.0,
            peak_factor: 1.0,
            peak_slip: 0.15,
            falloff_factor: 0.78,
            falloff_rate: 1.4,
            min_speed: 0.6,
        }
    }
}

impl BrushTireParams {
    /// Enabled road-tire brush defaults for passenger vehicles.
    #[must_use]
    pub fn passenger_road() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }
}

impl DetState for BrushTireParams {
    const STATE_TAG: [u8; 8] = *b"BRSHPRMS";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.bool(self.enabled);
        w.f32(self.longitudinal_stiffness);
        w.f32(self.lateral_stiffness);
        w.f32(self.peak_factor);
        w.f32(self.peak_slip);
        w.f32(self.falloff_factor);
        w.f32(self.falloff_rate);
        w.f32(self.min_speed);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            enabled: r.bool()?,
            longitudinal_stiffness: r.f32()?,
            lateral_stiffness: r.f32()?,
            peak_factor: r.f32()?,
            peak_slip: r.f32()?,
            falloff_factor: r.f32()?,
            falloff_rate: r.f32()?,
            min_speed: r.f32()?,
        })
    }
}

impl StateHash for BrushTireParams {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(u64::from(self.enabled));
        m.f32(self.longitudinal_stiffness);
        m.f32(self.lateral_stiffness);
        m.f32(self.peak_factor);
        m.f32(self.peak_slip);
        m.f32(self.falloff_factor);
        m.f32(self.falloff_rate);
        m.f32(self.min_speed);
    }
}

/// Output of evaluating the brush tire curve (or a game's custom curve hook).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BrushCurveSample {
    /// Normalized lateral grip multiplier strictly clamped to `[0, 1]`.
    pub lateral_scale: f32,
    /// Normalized longitudinal grip multiplier strictly clamped to `[0, 1]`.
    pub rolling_scale: f32,
    /// Dimensionless combined normalized slip `theta` (`1.0` at peak grip).
    pub normalized_slip: f32,
    /// Dimensionless longitudinal slip ratio `kappa`.
    pub longitudinal_slip: f32,
    /// Dimensionless lateral slip `tan(alpha)`.
    pub lateral_slip: f32,
}

impl Default for BrushCurveSample {
    fn default() -> Self {
        Self {
            lateral_scale: 1.0,
            rolling_scale: 1.0,
            normalized_slip: 0.0,
            longitudinal_slip: 0.0,
            lateral_slip: 0.0,
        }
    }
}

/// Pure deterministic hook allowing a game to supply its own tire curve inside the hard friction
/// ellipse.
///
/// Arguments: `(longitudinal_slip, lateral_slip, params, math)`. The solver clamps the returned
/// `lateral_scale` and `rolling_scale` to `[0.0, 1.0]` so no custom hook can ever exceed the tire
/// joint's hard friction ellipse.
pub type BrushCurveFn = fn(f32, f32, &BrushTireParams, &dyn DetMath) -> BrushCurveSample;

/// Evaluate the default parameterized brush tire curve for dimensionless slip `(kappa, tan_alpha)`.
#[must_use]
pub fn default_brush_curve(
    longitudinal_slip: f32,
    lateral_slip: f32,
    params: &BrushTireParams,
    math: &dyn DetMath,
) -> BrushCurveSample {
    let inv_peak = 1.0 / det_max(params.peak_slip, 1.0e-3);
    let theta_x = longitudinal_slip * det_max(params.longitudinal_stiffness, 0.0) * inv_peak;
    let theta_y = lateral_slip * det_max(params.lateral_stiffness, 0.0) * inv_peak;
    let theta = sqrt(theta_x * theta_x + theta_y * theta_y);

    let peak = det_clamp(params.peak_factor, 0.0, 1.0);
    let falloff = det_clamp(params.falloff_factor, 0.0, peak);
    let mu_norm = if theta <= 1.0 {
        let t2 = theta * theta;
        let t3 = t2 * theta;
        peak * (3.0 * theta - 3.0 * t2 + t3)
    } else {
        let excess = (theta - 1.0) * det_max(params.falloff_rate, 0.0);
        falloff + (peak - falloff) * DetMath::exp(math, -excess)
    };
    let clamped = det_clamp(mu_norm, 0.0, 1.0);
    BrushCurveSample {
        lateral_scale: clamped,
        rolling_scale: clamped,
        normalized_slip: theta,
        longitudinal_slip,
        lateral_slip,
    }
}

/// Evaluate the brush tire curve from live contact-patch velocities `(v_long, v_lat)` and wheel
/// tread speed `wheel_speed = omega * radius`.
///
/// Below `params.min_speed`, the returned scales blend smoothly to `1.0` so stationary or crawling
/// tires retain full static friction on slopes.
#[must_use]
pub fn evaluate_brush_curve(
    params: &BrushTireParams,
    v_long: f32,
    v_lat: f32,
    wheel_speed: f32,
    custom_hook: Option<BrushCurveFn>,
    math: &dyn DetMath,
) -> BrushCurveSample {
    let min_speed = det_max(params.min_speed, 1.0e-3);
    let v_ref = det_max(v_long.abs(), min_speed);
    let longitudinal_slip = (wheel_speed - v_long) / v_ref;
    let lateral_slip = -v_lat / v_ref;

    let mut sample = match custom_hook {
        Some(f) => f(longitudinal_slip, lateral_slip, params, math),
        None => default_brush_curve(longitudinal_slip, lateral_slip, params, math),
    };
    sample.lateral_scale = det_clamp(sample.lateral_scale, 0.0, 1.0);
    sample.rolling_scale = det_clamp(sample.rolling_scale, 0.0, 1.0);
    sample.longitudinal_slip = longitudinal_slip;
    sample.lateral_slip = lateral_slip;

    // Preserve full static adhesion at rest while transitioning smoothly into the steady-state
    // brush curve as vehicle or tread speed exceeds `min_speed`.
    let motion = det_max(sqrt(v_long * v_long + v_lat * v_lat), wheel_speed.abs());
    let blend = det_min(det_max(motion / min_speed, 0.0), 1.0);
    sample.lateral_scale = det_clamp(1.0 + blend * (sample.lateral_scale - 1.0), 0.0, 1.0);
    sample.rolling_scale = det_clamp(1.0 + blend * (sample.rolling_scale - 1.0), 0.0, 1.0);
    sample
}
