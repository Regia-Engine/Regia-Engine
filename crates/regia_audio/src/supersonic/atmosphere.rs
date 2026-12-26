// SPDX-License-Identifier: MPL-2.0
//! Atmospheric air absorption over kilometers (ISO 9613-1:1993, `docs/specs/16-audio.md` § 3h).
//!
//! Computes frequency-dependent atmospheric attenuation `alpha(f, T, p, h)` in dB/m from classical
//! thermoviscous loss, rotational relaxation, and oxygen/nitrogen vibrational relaxation per
//! ISO 9613-1:1993 ("Acoustics — Attenuation of sound during propagation outdoors — Part 1:
//! Calculation of the absorption of sound by the atmosphere").
//!
//! For real-time DSP rendering over kilometers, [`AirAbsorptionFilter`] cascades two 2-pole
//! Butterworth low-pass biquads (a 4th-order `-24 dB/oct` rolloff) whose cutoffs are fitted to
//! the ISO 9613-1 `-3 dB` and `-12 dB` points at the propagation distance. Low frequencies pass
//! cleanly across kilometers while multi-kilohertz energy rolls off sharply.

use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use crate::medium::{AudioMedium, EARTH_ABSORPTION_DB_PER_M_KHZ2, MAX_CUTOFF_HZ, MIN_CUTOFF_HZ, MediumKind};

/// Reference ambient temperature `T_0 = 293.15 K` (20 °C), ISO 9613-1 § 6.
const T0_K: f64 = 293.15;
/// Triple-point isotherm temperature `T_01 = 273.16 K` (0.01 °C), ISO 9613-1 Annex B.
const T01_K: f64 = 273.16;
/// Reference atmospheric pressure `p_r = 101.325 kPa`, ISO 9613-1 § 6.
const PR_KPA: f64 = 101.325;

/// Atmospheric conditions for ISO 9613-1 air absorption over long distances.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Reflect)]
#[reflect(Default)]
pub struct AtmosphereConditions {
    /// Ambient air temperature in degrees Celsius (default `20.0` °C; clamped to `-60..=60`).
    pub temperature_c: f32,
    /// Relative humidity in percent `0..=100` (default `50.0` %).
    pub relative_humidity_pct: f32,
    /// Static atmospheric pressure in kilopascals (default `101.325` kPa; clamped to `1..=200`).
    pub pressure_kpa: f32,
}

impl Default for AtmosphereConditions {
    fn default() -> Self {
        Self {
            temperature_c: 20.0,
            relative_humidity_pct: 50.0,
            pressure_kpa: 101.325,
        }
    }
}

impl AtmosphereConditions {
    /// Sanitizes fields to finite, physically valid ISO 9613-1 bounds.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let def = Self::default();
        Self {
            temperature_c: if self.temperature_c.is_finite() {
                self.temperature_c.clamp(-60.0, 60.0)
            } else {
                def.temperature_c
            },
            relative_humidity_pct: if self.relative_humidity_pct.is_finite() {
                self.relative_humidity_pct.clamp(0.0, 100.0)
            } else {
                def.relative_humidity_pct
            },
            pressure_kpa: if self.pressure_kpa.is_finite() {
                self.pressure_kpa.clamp(1.0, 200.0)
            } else {
                def.pressure_kpa
            },
        }
    }
}

/// Pure-tone atmospheric attenuation coefficient `alpha(f)` in dB/m per ISO 9613-1:1993.
///
/// Returns `0.0` for non-positive or non-finite frequencies.
#[must_use]
pub fn iso9613_attenuation_db_per_m(freq_hz: f32, conditions: &AtmosphereConditions) -> f32 {
    if !freq_hz.is_finite() || freq_hz <= 0.0 {
        return 0.0;
    }
    let cond = conditions.sanitized();
    let f = f64::from(freq_hz);
    let t = f64::from(cond.temperature_c) + 273.15;
    let t_ratio = t / T0_K;
    let p_ratio = f64::from(cond.pressure_kpa) / PR_KPA;
    let hr = f64::from(cond.relative_humidity_pct);

    // Saturation vapor pressure ratio (ISO 9613-1 Annex B, Eq. B.1).
    let c_exp = -6.8346 * (T01_K / t).powf(1.261) + 4.6151;
    let psat_over_pr = 10.0_f64.powf(c_exp);
    // Molar concentration of water vapor in percent (Eq. B.2).
    let h = hr * psat_over_pr / p_ratio;

    // Oxygen and nitrogen relaxation frequencies in Hz (ISO 9613-1 § 6, Eqs. 3–4).
    let fr_o = p_ratio * (24.0 + 4.04e4 * h * (0.02 + h) / (0.391 + h));
    let fr_n =
        p_ratio * t_ratio.powf(-0.5) * (9.0 + 280.0 * h * (-4.170 * (t_ratio.powf(-1.0 / 3.0) - 1.0)).exp());

    let f2 = f * f;
    let classical = 1.84e-11 / p_ratio * t_ratio.sqrt();
    let o2_term = 0.01275 * (-2239.1 / t).exp() / (fr_o + f2 / fr_o);
    let n2_term = 0.1068 * (-3352.0 / t).exp() / (fr_n + f2 / fr_n);
    let alpha = 8.686 * f2 * (classical + t_ratio.powf(-2.5) * (o2_term + n2_term));
    if alpha.is_finite() && alpha >= 0.0 {
        alpha as f32
    } else {
        0.0
    }
}

/// Absorption multiplier relative to Earth air for non-Earth propagation media (e.g. Mars CO₂).
#[must_use]
pub fn medium_absorption_scale(medium: &AudioMedium) -> f32 {
    if !medium.carries_sound() {
        return 0.0;
    }
    if matches!(medium.kind, MediumKind::Earth | MediumKind::Interior) {
        let base = EARTH_ABSORPTION_DB_PER_M_KHZ2.max(1e-9);
        let ratio = medium.absorption_db_per_m_khz2 / base;
        if ratio.is_finite() && ratio >= 0.0 {
            ratio
        } else {
            1.0
        }
    } else {
        let base = EARTH_ABSORPTION_DB_PER_M_KHZ2.max(1e-9);
        (medium.absorption_db_per_m_khz2 / base).clamp(0.0, 200.0)
    }
}

/// Total atmospheric absorption in dB at `freq_hz` over `distance_m` meters.
#[must_use]
pub fn air_absorption_db(
    freq_hz: f32,
    distance_m: f32,
    conditions: &AtmosphereConditions,
    medium_scale: f32,
) -> f32 {
    if !distance_m.is_finite() || distance_m <= 0.0 || !medium_scale.is_finite() || medium_scale <= 0.0 {
        return 0.0;
    }
    iso9613_attenuation_db_per_m(freq_hz, conditions) * distance_m * medium_scale
}

/// Solves for the frequency (Hz) at which atmospheric absorption reaches `target_db` over
/// `distance_m` meters, clamped to [`MIN_CUTOFF_HZ`]..=[`MAX_CUTOFF_HZ`].
///
/// Uses monotonic bisection because `alpha(f)` is strictly increasing with frequency.
#[must_use]
pub fn iso9613_frequency_for_loss_db(
    distance_m: f32,
    target_db: f32,
    conditions: &AtmosphereConditions,
    medium_scale: f32,
) -> f32 {
    if !distance_m.is_finite()
        || distance_m <= 0.0
        || !target_db.is_finite()
        || target_db <= 0.0
        || !medium_scale.is_finite()
        || medium_scale <= 0.0
    {
        return MAX_CUTOFF_HZ;
    }
    if air_absorption_db(MAX_CUTOFF_HZ, distance_m, conditions, medium_scale) <= target_db {
        return MAX_CUTOFF_HZ;
    }
    if air_absorption_db(MIN_CUTOFF_HZ, distance_m, conditions, medium_scale) >= target_db {
        return MIN_CUTOFF_HZ;
    }
    let mut lo = f64::from(MIN_CUTOFF_HZ);
    let mut hi = f64::from(MAX_CUTOFF_HZ);
    for _ in 0..24 {
        let mid = 0.5 * (lo + hi);
        let loss = air_absorption_db(mid as f32, distance_m, conditions, medium_scale);
        if loss < target_db {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (0.5 * (lo + hi) as f32).clamp(MIN_CUTOFF_HZ, MAX_CUTOFF_HZ)
}

/// The two cascaded 2-pole Butterworth cutoffs `(fc1_hz, fc2_hz)` that fit ISO 9613-1 air
/// absorption over `distance_m` meters.
///
/// Stage 1 tracks the `-3 dB` point (gentle onset of upper-band loss); stage 2 tracks the
/// `-12 dB` point scaled back to match the steeper `f^2` rolloff over kilometers.
#[must_use]
pub fn iso9613_filter_cutoffs(
    distance_m: f32,
    conditions: &AtmosphereConditions,
    medium_scale: f32,
) -> (f32, f32) {
    let f3 = iso9613_frequency_for_loss_db(distance_m, 3.0, conditions, medium_scale);
    let f12 = iso9613_frequency_for_loss_db(distance_m, 12.0, conditions, medium_scale);
    // Two identical 2-pole Butterworth stages at `fc` give -6 dB at `fc`. Raising `fc1` slightly
    // when `f12` is close to `f3` keeps the combined response near -3 dB at `f3` while achieving
    // -24 dB/oct rolloff above `f12`.
    let ratio = (f12 / f3.max(1.0)).clamp(1.0, 8.0);
    // Solve combined gain of two Butterworth stages at f3: 1/(1+(f3/fc1)^4) * 1/(1+(f3/fc2)^4) = 0.5
    // with fc2 = f12 * 0.75 (clamped >= f3).
    let fc2 = (f12 * 0.78).clamp(f3, MAX_CUTOFF_HZ);
    let stage2_att = 1.0 / (1.0 + (f3 / fc2.max(1.0)).powi(4));
    let needed_stage1 = (0.5 / stage2_att.max(0.51)).clamp(0.5, 0.99);
    let inv_pow4 = (1.0 / needed_stage1 - 1.0).max(1e-4);
    let fc1 = if ratio <= 1.05 {
        f3
    } else {
        (f3 / inv_pow4.powf(0.25)).clamp(MIN_CUTOFF_HZ, MAX_CUTOFF_HZ)
    };
    (fc1, fc2)
}

/// Single RBJ Butterworth 2-pole low-pass biquad (stereo, transposed direct form II).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LpBiquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: [f32; 2],
    z2: [f32; 2],
    cutoff: f32,
    rate: f32,
    bypass: bool,
}

impl LpBiquad {
    pub(crate) fn set(&mut self, cutoff_hz: f32, rate: f32) {
        let cutoff = if cutoff_hz.is_finite() {
            cutoff_hz
        } else {
            MAX_CUTOFF_HZ
        };
        let rate = if rate.is_finite() && rate > 0.0 {
            rate
        } else {
            48_000.0
        };
        if (cutoff - self.cutoff).abs() <= self.cutoff * 0.002 && rate == self.rate {
            return;
        }
        self.cutoff = cutoff;
        self.rate = rate;
        let nyquist_guard = 0.45 * rate;
        self.bypass = cutoff >= MAX_CUTOFF_HZ.min(nyquist_guard) || nyquist_guard < 10.0;
        if self.bypass {
            return;
        }
        let fc = cutoff.clamp(10.0, nyquist_guard);
        let w0 = std::f32::consts::TAU * fc / rate;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * std::f32::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        self.b0 = (1.0 - cos) * 0.5 / a0;
        self.b1 = (1.0 - cos) / a0;
        self.b2 = self.b0;
        self.a1 = -2.0 * cos / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    pub(crate) fn reset(&mut self) {
        self.z1 = [0.0; 2];
        self.z2 = [0.0; 2];
    }

    #[inline]
    pub(crate) fn process(&mut self, channel: usize, x: f32) -> f32 {
        if self.bypass {
            return x;
        }
        if !x.is_finite() {
            self.z1[channel] = 0.0;
            self.z2[channel] = 0.0;
            return 0.0;
        }
        let y = self.b0 * x + self.z1[channel];
        self.z1[channel] = self.b1 * x - self.a1 * y + self.z2[channel];
        self.z2[channel] = self.b2 * x - self.a2 * y;
        y
    }
}

/// Cascaded 4-pole low-pass filter modeling ISO 9613-1 kilometer-scale air absorption on the
/// audio thread with zero heap allocations.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AirAbsorptionFilter {
    stage1: LpBiquad,
    stage2: LpBiquad,
}

impl AirAbsorptionFilter {
    pub(crate) fn set(&mut self, fc1_hz: f32, fc2_hz: f32, rate: f32) {
        self.stage1.set(fc1_hz, rate);
        self.stage2.set(fc2_hz, rate);
    }

    pub(crate) fn reset(&mut self) {
        self.stage1.reset();
        self.stage2.reset();
    }

    #[inline]
    pub(crate) fn process_stereo(&mut self, left: f32, right: f32) -> (f32, f32) {
        let l = self.stage2.process(0, self.stage1.process(0, left));
        let r = self.stage2.process(1, self.stage1.process(1, right));
        (l, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso9613_matches_standard_20c_50rh_reference_points() {
        // ISO 9613-1:1993 Table 1 reference values (dB/km) at 101.325 kPa:
        // 20 C, 50% RH: 125 Hz = 0.45, 500 Hz = 2.73, 1 kHz = 4.66, 2 kHz = 9.88, 4 kHz = 29.65, 8 kHz = 105.2.
        let std_20c_50rh = AtmosphereConditions::default();
        let cases_20c = [
            (125.0, 0.40..0.50),
            (500.0, 2.60..2.85),
            (1_000.0, 4.50..4.85),
            (2_000.0, 9.50..10.30),
            (4_000.0, 28.5..31.0),
            (8_000.0, 100.0..110.0),
        ];
        for (hz, range) in cases_20c {
            let db_per_km = iso9613_attenuation_db_per_m(hz, &std_20c_50rh) * 1_000.0;
            assert!(
                range.contains(&db_per_km),
                "20C/50% {hz} Hz attenuation {db_per_km:.3} dB/km outside {range:?}"
            );
        }
        // 10 C, 70% RH (ISO 9613-2 Table 2): 125 Hz = 0.41, 500 Hz = 1.93, 1 kHz = 3.66,
        // 2 kHz = 9.66, 4 kHz = 32.8, 8 kHz = 117.
        let std_10c_70rh = AtmosphereConditions {
            temperature_c: 10.0,
            relative_humidity_pct: 70.0,
            pressure_kpa: 101.325,
        };
        let cases_10c = [
            (125.0, 0.35..0.48),
            (500.0, 1.80..2.10),
            (1_000.0, 3.45..3.90),
            (2_000.0, 9.20..10.20),
            (4_000.0, 31.0..34.5),
            (8_000.0, 110.0..124.0),
        ];
        for (hz, range) in cases_10c {
            let db_per_km = iso9613_attenuation_db_per_m(hz, &std_10c_70rh) * 1_000.0;
            assert!(
                range.contains(&db_per_km),
                "10C/70% {hz} Hz attenuation {db_per_km:.3} dB/km outside {range:?}"
            );
        }
    }

    #[test]
    fn iso9613_cutoff_decreases_monotonically_over_kilometers() {
        let std_air = AtmosphereConditions::default();
        let mut prev = MAX_CUTOFF_HZ;
        for km in [0.1, 0.5, 1.0, 2.0, 5.0, 10.0] {
            let fc = iso9613_frequency_for_loss_db(km * 1_000.0, 3.0, &std_air, 1.0);
            assert!(fc <= prev, "{km} km cutoff {fc} > prev {prev}");
            prev = fc;
        }
        // At 20 C / 50% RH: 1 km -3 dB sits at ~563 Hz (alpha(500 Hz) = 2.73 dB/km);
        // 5 km -3 dB sits at ~150 Hz (alpha(125 Hz) = 0.45 dB/km -> 2.25 dB over 5 km).
        let fc_1km = iso9613_frequency_for_loss_db(1_000.0, 3.0, &std_air, 1.0);
        let fc_5km = iso9613_frequency_for_loss_db(5_000.0, 3.0, &std_air, 1.0);
        assert!((500.0..650.0).contains(&fc_1km), "1 km fc = {fc_1km}");
        assert!((120.0..220.0).contains(&fc_5km), "5 km fc = {fc_5km}");
    }

    #[test]
    fn filter_preserves_lows_and_attenuates_highs_at_3km() {
        let std_air = AtmosphereConditions::default();
        let (fc1, fc2) = iso9613_filter_cutoffs(3_000.0, &std_air, 1.0);
        let rate = 48_000.0_f32;
        let measure = |hz: f32| {
            let mut f = AirAbsorptionFilter::default();
            f.set(fc1, fc2, rate);
            let mut peak = 0.0_f32;
            for i in 0..24_000 {
                let x = (std::f32::consts::TAU * hz * i as f32 / rate).sin();
                let (y, _) = f.process_stereo(x, x);
                if i > 12_000 {
                    peak = peak.max(y.abs());
                }
            }
            peak
        };
        let low = measure(100.0);
        let high = measure(3_500.0);
        assert!(low > 0.7, "100 Hz survives 3 km: {low}");
        assert!(high < 0.02, "3.5 kHz heavily absorbed at 3 km: {high}");
    }

    #[test]
    fn bad_conditions_never_produce_nan() {
        let bad = AtmosphereConditions {
            temperature_c: f32::NAN,
            relative_humidity_pct: f32::INFINITY,
            pressure_kpa: -50.0,
        };
        let a = iso9613_attenuation_db_per_m(1_000.0, &bad);
        assert!(a.is_finite() && a > 0.0);
        assert_eq!(iso9613_attenuation_db_per_m(f32::NAN, &bad), 0.0);
        assert_eq!(iso9613_attenuation_db_per_m(-10.0, &bad), 0.0);
    }
}
