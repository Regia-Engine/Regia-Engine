// SPDX-License-Identifier: MPL-2.0
//! N-wave double sonic boom synthesis and Whitham overpressure scaling
//! (`docs/specs/16-audio.md` § 3h, ADR-15929).
//!
//! Physics references (public):
//! - G. B. Whitham, "The Flow Pattern of a Supersonic Projectile", *Communications on Pure and
//!   Applied Mathematics* 5(3), 301–348 (1952): far-field N-wave sonic boom overpressure scaling
//!   with Mach number `(M^2 - 1)^(1/8)` and propagation distance `R^(-3/4)`.
//! - A. D. Pierce, *Acoustics: An Introduction to Its Physical Principles and Applications*,
//!   3rd ed. (Springer, 2019), Ch. 11 § 11-4: Taylor shock structure (`tanh` shock front thickness
//!   and `sech^2` derivative kernel) and N-wave propagation.

use kira::{
    Frame,
    info::Info,
    sound::{Sound, SoundData},
};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use crate::supersonic::atmosphere::{AirAbsorptionFilter, AtmosphereConditions, iso9613_filter_cutoffs};

/// Reference boom overpressure (Pa) that maps to unity audio amplitude before `boom_gain`
/// (~2.5 psf, matching a supersonic flyby around 1 km).
pub const BOOM_REFERENCE_PA: f32 = 120.0;

/// Minimum shock separation in seconds so tiny or zero body lengths stay well-formed.
pub const MIN_SHOCK_GAP_SECS: f32 = 0.002;

/// High-pass corner frequency (Hz) removing inaudible DC/infrasonic ramp energy so speakers
/// reproduce two clean, distinct boom impulses (nose and tail shocks) without DC excursion.
const ACOUSTIC_HPF_HZ: f32 = 18.0;

/// Event emitted whenever a listener crosses a supersonic source's Mach cone (ADR-15929).
#[derive(Message, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SonicBoomEvent {
    /// The supersonic source entity that produced this boom.
    pub entity: Entity,
    /// Emission time on the audio clock when the shock wavefront left the source, seconds.
    pub emission_time_secs: f64,
    /// Exact reception (arrival) time of the nose shock at the listener, seconds.
    pub arrival_time_secs: f64,
    /// Propagation travel time `arrival_time_secs - emission_time_secs`, seconds.
    pub delay_secs: f64,
    /// Time separation between nose shock and tail shock (`body_length_m / speed_mps`), seconds.
    pub shock_gap_secs: f32,
    /// Source world position when the shock wavefront was emitted.
    pub emission_position: Vec3,
    /// Propagation distance from `emission_position` to the listener at arrival, meters.
    pub propagation_distance_m: f32,
    /// Source speed at emission, m/s.
    pub speed_mps: f32,
    /// Mach number `speed_mps / speed_of_sound` at emission.
    pub mach_number: f32,
    /// Mach cone half-angle `asin(1 / M)` in radians.
    pub mach_angle_rad: f32,
    /// Peak N-wave overpressure at the listener in Pascals (Whitham scaling).
    pub overpressure_pa: f32,
    /// Linear audio amplitude `0..=1` used to synthesize the N-wave boom.
    pub amplitude: f32,
    /// Stereo pan `-1..=1` toward `emission_position`.
    pub pan: f32,
    /// ISO 9613-1 `-3 dB` air-absorption cutoff at `propagation_distance_m`, Hz.
    pub air_cutoff_hz: f32,
}

/// Estimates far-field sonic-boom peak overpressure in Pascals via Whitham's slender-body scaling:
/// `delta_p = p_0 * K_body * (M^2 - 1)^(1/8) / (R / L)^(3/4)`.
///
/// Returns `0.0` for subsonic Mach numbers (`M <= 1.001`) or non-finite inputs.
#[must_use]
pub fn whitham_overpressure_pa(mach: f32, distance_m: f32, body_length_m: f32, pressure_kpa: f32) -> f32 {
    if !mach.is_finite()
        || !distance_m.is_finite()
        || !body_length_m.is_finite()
        || !pressure_kpa.is_finite()
        || mach <= 1.001
        || pressure_kpa <= 0.0
    {
        return 0.0;
    }
    let p0_pa = f64::from(pressure_kpa) * 1_000.0;
    let m = f64::from(mach);
    let len = f64::from(body_length_m.clamp(0.5, 500.0));
    let r = f64::from(distance_m).max(len);
    // Slender-body shape and slenderness factor (K_s * d/L ~ 0.025 -> ~102 Pa at M=1.75, L=15 m, R=1.2 km).
    const K_BODY: f64 = 0.025;
    let m_term = (m * m - 1.0).powf(0.125);
    let r_term = (r / len).powf(0.75);
    let pa = p0_pa * K_BODY * m_term / r_term;
    if pa.is_finite() && pa >= 0.0 {
        pa as f32
    } else {
        0.0
    }
}

/// Taylor shock rise time (seconds) widened mildly with propagation distance and bounded so
/// nose and tail shocks remain clearly resolved while never producing a single-sample click.
#[must_use]
pub fn shock_rise_time_secs(distance_m: f32, gap_secs: f64) -> f64 {
    let d = if distance_m.is_finite() {
        f64::from(distance_m.max(0.0))
    } else {
        0.0
    };
    let raw = (0.0012 + 5.0e-7 * d).clamp(0.0012, 0.0045);
    let cap = (gap_secs.max(f64::from(MIN_SHOCK_GAP_SECS)) * 0.14).max(0.0007);
    raw.min(cap)
}

/// Numerically stable logistic step `S(x) = 0.5 * (1 + tanh(x / tau)) = 1 / (1 + exp(-2x/tau))`.
#[inline]
fn logistic_step(x: f64, tau: f64) -> f64 {
    let u = 2.0 * x / tau;
    if u >= 0.0 {
        let e = (-u).exp();
        1.0 / (1.0 + e)
    } else {
        let e = u.exp();
        e / (1.0 + e)
    }
}

/// Numerically stable antiderivative `Phi(x) = integral_{-inf}^x S(s) ds = (tau/2) * ln(1 + exp(2x/tau))`.
#[inline]
fn logistic_integral(x: f64, tau: f64) -> f64 {
    let u = 2.0 * x / tau;
    let softplus = if u > 0.0 {
        u + (-u).exp().ln_1p()
    } else {
        u.exp().ln_1p()
    };
    0.5 * tau * softplus
}

/// Evaluates the causal, zero-DC, smooth N-wave acoustic overpressure `p(t)` (normalized to `[-1, 1]`).
///
/// Derived by analytically convolving the ideal N-wave `1 - 2u/T` (`0 < u < T`) with the
/// Taylor shock kernel `K(s) = sech^2(s / rise_secs) / (2 * rise_secs)`:
///
/// `p_sym(s) = S(s) + S(s - T) - (2 / T) * (Phi(s) - Phi(s - T))`
///
/// shifted forward by `lead = 2 * rise_secs` and tapered with a smooth raised-cosine skirt on
/// `[0, 1.5 * rise_secs]` so `p(t) == 0.0` for all `t <= 0.0` with zero derivative at onset.
/// The two maximum-slope shock fronts (nose and tail) sit at `t = lead` and `t = lead + gap_secs`,
/// separated by exactly `gap_secs`.
#[must_use]
pub fn n_wave_pressure(t: f64, gap_secs: f64, rise_secs: f64) -> f64 {
    if !t.is_finite() || t <= 0.0 || !gap_secs.is_finite() || !rise_secs.is_finite() {
        return 0.0;
    }
    let gap = gap_secs.max(f64::from(MIN_SHOCK_GAP_SECS));
    let tau = rise_secs.clamp(0.0004, gap * 0.25);
    let lead = 2.0 * tau;
    let s = t - lead;
    let end = lead + gap + 6.0 * tau;
    if t >= end {
        return 0.0;
    }
    let raw = logistic_step(s, tau) + logistic_step(s - gap, tau)
        - (2.0 / gap) * (logistic_integral(s, tau) - logistic_integral(s - gap, tau));

    // Smooth causal onset skirt on `[0, 1.5 * tau]` so sample 0 begins with zero value and zero slope.
    let skirt = 1.5 * tau;
    let onset_env = if t < skirt {
        0.5 * (1.0 - (std::f64::consts::PI * t / skirt).cos())
    } else {
        1.0
    };
    // Smooth tail release on `[end - 2 * tau, end]` so the voice returns smoothly to exact zero.
    let release_start = end - 2.0 * tau;
    let tail_env = if t > release_start {
        let u = ((t - release_start) / (2.0 * tau)).clamp(0.0, 1.0);
        0.5 * (1.0 + (std::f64::consts::PI * u).cos())
    } else {
        1.0
    };
    raw * onset_env * tail_env
}

/// Parameters for one synthesized N-wave double sonic boom voice.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SonicBoomSpec {
    /// Sub-sample-accurate start delay before the nose shock begins, seconds.
    pub delay_secs: f64,
    /// Time gap between nose and tail shocks (`body_length_m / speed_mps`), seconds.
    pub shock_gap_secs: f64,
    /// Taylor shock rise time, seconds.
    pub rise_secs: f64,
    /// Linear peak amplitude `0..=1`.
    pub amplitude: f32,
    /// Stereo pan `-1..=1`.
    pub pan: f32,
    /// ISO 9613-1 air-absorption stage-1 cutoff, Hz.
    pub air_fc1_hz: f32,
    /// ISO 9613-1 air-absorption stage-2 cutoff, Hz.
    pub air_fc2_hz: f32,
}

impl SonicBoomSpec {
    /// Builds a boom spec from an event and atmospheric conditions.
    pub(crate) fn from_event(
        event: &SonicBoomEvent,
        delay_secs: f64,
        conditions: &AtmosphereConditions,
        medium_scale: f32,
    ) -> Self {
        let gap = f64::from(event.shock_gap_secs.max(MIN_SHOCK_GAP_SECS));
        let rise = shock_rise_time_secs(event.propagation_distance_m, gap);
        let (fc1, fc2) = iso9613_filter_cutoffs(event.propagation_distance_m, conditions, medium_scale);
        Self {
            delay_secs: if delay_secs.is_finite() {
                delay_secs.max(0.0)
            } else {
                0.0
            },
            shock_gap_secs: gap,
            rise_secs: rise,
            amplitude: if event.amplitude.is_finite() {
                event.amplitude.clamp(0.0, 1.0)
            } else {
                0.0
            },
            pan: if event.pan.is_finite() {
                event.pan.clamp(-1.0, 1.0)
            } else {
                0.0
            },
            air_fc1_hz: fc1,
            air_fc2_hz: fc2,
        }
    }
}

/// Kira [`SoundData`] wrapper that spawns a [`SonicBoomSound`].
pub(crate) struct SonicBoomData {
    spec: SonicBoomSpec,
}

impl SonicBoomData {
    pub(crate) fn new(spec: SonicBoomSpec) -> Self {
        Self { spec }
    }
}

impl SoundData for SonicBoomData {
    type Error = std::convert::Infallible;
    type Handle = ();

    fn into_sound(self) -> Result<(Box<dyn Sound>, Self::Handle), Self::Error> {
        Ok((Box::new(SonicBoomSound::new(self.spec)), ()))
    }
}

/// Allocation-free real-time N-wave sonic boom synthesizer implementing kira's [`Sound`].
pub(crate) struct SonicBoomSound {
    delay_remaining_secs: f64,
    elapsed_secs: f64,
    gap_secs: f64,
    rise_secs: f64,
    /// Total active duration including the HPF and air-absorption filter decay ringout.
    total_duration_secs: f64,
    amplitude: f32,
    gain_left: f32,
    gain_right: f32,
    /// First-order acoustic high-pass state (removes inaudible DC ramp while preserving both shocks).
    hp_prev_x: f32,
    hp_prev_y: f32,
    air_filter: AirAbsorptionFilter,
    air_fc1_hz: f32,
    air_fc2_hz: f32,
}

impl SonicBoomSound {
    fn new(spec: SonicBoomSpec) -> Self {
        let p = (spec.pan + 1.0) * 0.5;
        let gain_left = (1.0 - p).max(0.0).sqrt();
        let gain_right = p.max(0.0).sqrt();
        // N-wave body + 80 ms ringout for the 18 Hz HPF and 4-pole air-absorption biquads.
        let wave_end = 2.0 * spec.rise_secs + spec.shock_gap_secs + 6.0 * spec.rise_secs;
        let total_duration_secs = wave_end + 0.12;
        Self {
            delay_remaining_secs: spec.delay_secs,
            elapsed_secs: 0.0,
            gap_secs: spec.shock_gap_secs,
            rise_secs: spec.rise_secs,
            total_duration_secs,
            amplitude: spec.amplitude,
            gain_left,
            gain_right,
            hp_prev_x: 0.0,
            hp_prev_y: 0.0,
            air_filter: AirAbsorptionFilter::default(),
            air_fc1_hz: spec.air_fc1_hz,
            air_fc2_hz: spec.air_fc2_hz,
        }
    }

    fn render_block(&mut self, out: &mut [Frame], dt: f64) {
        if !dt.is_finite() || dt <= 0.0 {
            out.fill(Frame::ZERO);
            return;
        }
        let rate = (1.0 / dt) as f32;
        self.air_filter.set(self.air_fc1_hz, self.air_fc2_hz, rate);
        // 1-pole high-pass coefficient: RC = 1 / (2*pi*f_hp), alpha = RC / (RC + dt).
        let rc = 1.0 / (std::f32::consts::TAU * ACOUSTIC_HPF_HZ);
        let hp_alpha = rc / (rc + dt as f32);

        // Fast skip if the whole block lies inside the arrival delay.
        let block_secs = out.len() as f64 * dt;
        if self.delay_remaining_secs >= block_secs {
            self.delay_remaining_secs -= block_secs;
            out.fill(Frame::ZERO);
            return;
        }

        for frame in out.iter_mut() {
            if self.delay_remaining_secs > 0.0 {
                if self.delay_remaining_secs >= dt {
                    self.delay_remaining_secs -= dt;
                    *frame = Frame::ZERO;
                    continue;
                }
                // Sub-sample alignment: advance elapsed time by the fractional remainder inside
                // this sample so shock timing stays accurate to < 1 sample.
                self.elapsed_secs = dt - self.delay_remaining_secs;
                self.delay_remaining_secs = 0.0;
            } else {
                self.elapsed_secs += dt;
            }

            if self.elapsed_secs > self.total_duration_secs {
                *frame = Frame::ZERO;
                continue;
            }

            let raw = n_wave_pressure(self.elapsed_secs, self.gap_secs, self.rise_secs) as f32;
            let hp = hp_alpha * (self.hp_prev_y + raw - self.hp_prev_x);
            self.hp_prev_x = raw;
            self.hp_prev_y = hp;

            let mono = hp * self.amplitude;
            let (l, r) = self
                .air_filter
                .process_stereo(mono * self.gain_left, mono * self.gain_right);
            *frame = Frame::new(l, r);
        }
    }
}

impl Sound for SonicBoomSound {
    fn on_start_processing(&mut self) {}

    fn process(&mut self, out: &mut [Frame], dt: f64, _info: &Info) {
        self.render_block(out, dt);
    }

    fn finished(&self) -> bool {
        self.delay_remaining_secs <= 0.0 && self.elapsed_secs >= self.total_duration_secs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitham_scaling_increases_with_mach_and_falls_with_distance() {
        let p_1km = whitham_overpressure_pa(1.75, 1_000.0, 15.0, 101.325);
        let p_3km = whitham_overpressure_pa(1.75, 3_000.0, 15.0, 101.325);
        let p_fast = whitham_overpressure_pa(2.5, 1_000.0, 15.0, 101.325);
        assert!((80.0..180.0).contains(&p_1km), "1 km boom ~100 Pa: {p_1km}");
        assert!(p_3km < p_1km && p_3km > 20.0);
        assert!(p_fast > p_1km);
        assert_eq!(whitham_overpressure_pa(0.8, 1_000.0, 15.0, 101.325), 0.0);
    }

    #[test]
    fn boom_sound_renders_two_peaks_separated_by_gap_with_no_clicks() {
        let rate = 48_000.0_f64;
        let dt = 1.0 / rate;
        let gap = 0.075_f64;
        let delay = 0.025_f64;
        let std_air = AtmosphereConditions::default();
        let (fc1, fc2) = iso9613_filter_cutoffs(1_200.0, &std_air, 1.0);
        let spec = SonicBoomSpec {
            delay_secs: delay,
            shock_gap_secs: gap,
            rise_secs: shock_rise_time_secs(1_200.0, gap),
            amplitude: 0.8,
            pan: 0.0,
            air_fc1_hz: fc1,
            air_fc2_hz: fc2,
        };
        let mut sound = SonicBoomSound::new(spec);
        let mut pcm: Vec<f32> = Vec::new();
        let mut buf = [Frame::ZERO; 256];
        while !sound.finished() && pcm.len() < 48_000 {
            sound.render_block(&mut buf, dt);
            for frame in buf {
                pcm.push(0.5 * (frame.left + frame.right));
            }
        }
        assert!(sound.finished(), "boom must finish cleanly");
        let delay_idx = (delay * rate) as usize;
        let pre_peak = pcm[..delay_idx.saturating_sub(2)]
            .iter()
            .fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(pre_peak < 1e-6, "must be silent before delay, got {pre_peak}");
        // Both compression shocks (nose and tail) are sharp positive-slope (`dp/dt`) fronts
        // separated by exactly `gap` (invariant under the linear HPF + 4-pole LP group delay).
        let slopes: Vec<f32> = pcm.windows(2).map(|w| w[1] - w[0]).collect();
        let (first_idx, first_slope) = slopes.iter().enumerate().fold(
            (0usize, 0.0f32),
            |(bi, bv), (i, &v)| {
                if v > bv { (i, v) } else { (bi, bv) }
            },
        );
        let guard = (0.5 * gap * rate) as usize;
        let (second_idx, second_slope) = slopes
            .iter()
            .enumerate()
            .filter(|(i, _)| i.abs_diff(first_idx) >= guard)
            .fold(
                (0usize, 0.0f32),
                |(bi, bv), (i, &v)| {
                    if v > bv { (i, v) } else { (bi, bv) }
                },
            );
        assert!(
            first_slope > 1e-4 && second_slope > 1e-4,
            "both compression shocks must have positive slope: {first_slope}, {second_slope}"
        );
        let (nose_idx, tail_idx) = if first_idx < second_idx {
            (first_idx, second_idx)
        } else {
            (second_idx, first_idx)
        };
        let measured_gap = (tail_idx as f64 - nose_idx as f64) / rate;
        assert!(
            (measured_gap - gap).abs() < 0.002,
            "boom DSP shock gap {measured_gap:.4}s vs {gap:.4}s"
        );
    }
}
