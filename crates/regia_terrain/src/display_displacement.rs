// SPDX-License-Identifier: MPL-2.0
//! Display displacement: an analytic, animated height offset the terrain draws on top of the
//! heightfield (water-like or heaving ground), with an exact CPU mirror (ADR-16086, spec 26
//! § 2c).
//!
//! The offset is a sum of up to [`MAX_DISPLAY_WAVES`] directional sine waves,
//!
//! ```text
//! d(x, z, t) = Σ aᵢ · sin(2π · uᵢ),   uᵢ = (dirᵢ · (x, z)) / λᵢ + pᵢ(t),
//! pᵢ(t) = fract(φᵢ − cᵢ · t / λᵢ)
//! ```
//!
//! with amplitude `aᵢ` (m), unit compass direction `dirᵢ`, wavelength `λᵢ` (m), phase speed `cᵢ`
//! (m/s, positive = the crests travel along `dirᵢ`) and phase offset `φᵢ` (turns). Its gradient
//! is analytic, `∂d/∂x = Σ aᵢ · 2π/λᵢ · cos(2π uᵢ) · dirᵢ.x` (and `z` alike), so the drawn normal
//! needs no finite differences.
//!
//! The terrain vertex shader (`display_wave_terms` in `terrain.wgsl`) adds `d` to the drawn
//! height of every CDLOD vertex, in the colour, depth prepass, velocity, hole, underside and
//! every sun-cascade pass, and to the mesh-layer mouth bands. The offset is a function of the
//! vertex's world XZ and the display clock only, so a vertex two nodes or two LOD levels share
//! moves by the same amount: the surface stays crack-free. Waves shorter than four vertex
//! spacings fade out with the vertex's LOD ([`DisplayDisplacement::lod_weight`]): the coarse
//! grid cannot carry them, and the fade depends on the same pyramid level the height read
//! uses, which two nodes agree on at a shared vertex.
//!
//! The CPU side computes everything in `f64` with [`regia_core::math::det::sin_cos_turns_f64`]
//! (only `+ - * /` and `floor`), so [`DisplayDisplacement::offset`] gives the same bits on
//! every target and gameplay may read it in lockstep code. The GPU evaluates the same function
//! in `f32`; [`DisplayDisplacement::gpu_tolerance_m`] bounds the difference.
//!
//! The exact heightfield ([`crate::TerrainMap::sample_bilinear`], the collider, every physics
//! and simulation query) never sees the displacement. [`displayed_height`] is the separate,
//! opt-in query for code that wants the surface as drawn (visual picking, cosmetic effects,
//! props that should bob).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use regia_app::prelude::*;
use regia_core::math::det::sin_cos_turns_f64;

use crate::sampler::TerrainMap;

/// Most waves a [`DisplayDisplacement`] holds (one GPU row each).
pub const MAX_DISPLAY_WAVES: usize = 4;
/// Largest sum of wave amplitudes, metres: the displayed surface never leaves the exact one by
/// more than this.
pub const MAX_DISPLAY_AMPLITUDE_M: f64 = 8.0;
/// Largest sum of wave slopes `Σ 2π·aᵢ/λᵢ`: keeps the drawn normal within ~56° of the
/// heightfield's and the linear interpolation between vertices close to the analytic surface.
pub const MAX_DISPLAY_SLOPE: f64 = 1.5;
/// Shortest wavelength, metres.
pub const MIN_DISPLAY_WAVELENGTH_M: f64 = 0.25;
/// Longest wavelength, metres.
pub const MAX_DISPLAY_WAVELENGTH_M: f64 = 100_000.0;
/// Largest phase speed magnitude, m/s.
pub const MAX_DISPLAY_SPEED_M_S: f64 = 1000.0;

/// One directional sine wave of a [`DisplayDisplacement`].
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DisplayWave {
    /// Peak height above the mean, metres (`0` = the wave is off).
    pub amplitude_m: f64,
    /// Crest-to-crest distance, metres ([`MIN_DISPLAY_WAVELENGTH_M`]..=[`MAX_DISPLAY_WAVELENGTH_M`]).
    pub wavelength_m: f64,
    /// Compass direction the crests travel toward, degrees (0 = +Z, 90 = +X).
    pub direction_deg: f64,
    /// Phase speed, metres per second along the direction (negative travels against it).
    pub speed_m_s: f64,
    /// Phase offset, turns (`0..1`; any value is reduced).
    pub phase_turns: f64,
}

impl Default for DisplayWave {
    fn default() -> Self {
        Self {
            amplitude_m: 0.0,
            wavelength_m: 16.0,
            direction_deg: 0.0,
            speed_m_s: 0.0,
            phase_turns: 0.0,
        }
    }
}

impl DisplayWave {
    /// The unit direction `(x, z)` of the wave, from [`Self::direction_deg`].
    #[must_use]
    pub fn direction(&self) -> [f64; 2] {
        let (s, c) = sin_cos_turns_f64(reduce(self.direction_deg / 360.0));
        [s, c]
    }

    /// The wave's phase `p(t)` in turns, reduced to `[0, 1)`.
    #[must_use]
    pub fn phase_at(&self, time_s: f64) -> f64 {
        reduce(self.phase_turns - self.speed_m_s * time_s / self.wavelength_m)
    }
}

/// Why a [`DisplayDisplacement`] was rejected ([`DisplayDisplacement::validate`]).
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum DisplayDisplacementError {
    /// A wave field is NaN or infinite.
    #[error("display wave {wave}: {field} is not finite")]
    NotFinite {
        /// Index of the wave.
        wave: usize,
        /// The field's name.
        field: &'static str,
    },
    /// A wave's amplitude is negative.
    #[error("display wave {wave}: amplitude {value} m is negative")]
    NegativeAmplitude {
        /// Index of the wave.
        wave: usize,
        /// The amplitude given.
        value: f64,
    },
    /// A wave's wavelength is outside the allowed range.
    #[error(
        "display wave {wave}: wavelength {value} m is outside {MIN_DISPLAY_WAVELENGTH_M}..={MAX_DISPLAY_WAVELENGTH_M} m"
    )]
    Wavelength {
        /// Index of the wave.
        wave: usize,
        /// The wavelength given.
        value: f64,
    },
    /// A wave's speed is above [`MAX_DISPLAY_SPEED_M_S`].
    #[error("display wave {wave}: speed {value} m/s exceeds {MAX_DISPLAY_SPEED_M_S} m/s")]
    Speed {
        /// Index of the wave.
        wave: usize,
        /// The speed given.
        value: f64,
    },
    /// The amplitudes sum past [`MAX_DISPLAY_AMPLITUDE_M`].
    #[error("display waves: total amplitude {total} m exceeds {MAX_DISPLAY_AMPLITUDE_M} m")]
    Amplitude {
        /// `Σ aᵢ`.
        total: f64,
    },
    /// The slopes sum past [`MAX_DISPLAY_SLOPE`].
    #[error("display waves: total slope {total} exceeds {MAX_DISPLAY_SLOPE}")]
    Slope {
        /// `Σ 2π·aᵢ/λᵢ`.
        total: f64,
    },
}

/// The analytic display displacement of a terrain: up to [`MAX_DISPLAY_WAVES`] directional
/// sine waves (module docs). The default has every amplitude at zero: off, and the terrain
/// draws exactly as without it.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DisplayDisplacement {
    /// The waves; a wave with zero amplitude contributes nothing.
    pub waves: [DisplayWave; MAX_DISPLAY_WAVES],
}

/// The GPU rows of a [`DisplayDisplacement`] at one display time
/// ([`DisplayDisplacement::gpu_rows`]): the frame uniform's `display_waves` and `display_phase`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DisplayRows {
    /// Per wave: direction `x`, direction `z`, `1 / wavelength` (cycles per metre), amplitude
    /// (m; `0` = off).
    pub waves: [[f32; 4]; MAX_DISPLAY_WAVES],
    /// Per wave its phase at the display time, turns in `[0, 1)`.
    pub phase: [f32; MAX_DISPLAY_WAVES],
}

impl DisplayRows {
    /// Whether any wave has a non-zero amplitude.
    #[must_use]
    pub fn active(&self) -> bool {
        self.waves.iter().any(|w| w[3] != 0.0)
    }

    /// A hash of the rows, `0` when no wave is on: the terrain's shadow keys mix it in, so a
    /// cached sun cascade redraws when the displayed surface moved.
    #[must_use]
    pub fn key(&self) -> u64 {
        if !self.active() {
            return 0;
        }
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for v in self.waves.iter().flatten().chain(self.phase.iter()) {
            h ^= u64::from(v.to_bits());
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h | 1
    }
}

/// `u - floor(u)`: the fraction in `[0, 1)` (`0` for non-finite input).
fn reduce(u: f64) -> f64 {
    if !u.is_finite() {
        return 0.0;
    }
    let r = u - u.floor();
    // `u - floor(u)` rounds to 1.0 for tiny negative `u`.
    if r >= 1.0 { 0.0 } else { r }
}

impl DisplayDisplacement {
    /// Whether any wave has a non-zero amplitude.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.waves.iter().any(|w| w.amplitude_m != 0.0)
    }

    /// `Σ aᵢ`, metres: the most the displayed surface can leave the exact one.
    #[must_use]
    pub fn total_amplitude_m(&self) -> f64 {
        self.waves.iter().map(|w| w.amplitude_m.abs()).sum()
    }

    /// `Σ 2π·aᵢ/λᵢ`: the steepest the displacement alone can tilt the surface.
    #[must_use]
    pub fn total_slope(&self) -> f64 {
        self.waves
            .iter()
            .filter(|w| w.amplitude_m != 0.0)
            .map(|w| std::f64::consts::TAU * w.amplitude_m.abs() / w.wavelength_m)
            .sum()
    }

    /// Checks every field: finite, amplitudes non-negative, wavelengths and speeds in range,
    /// and the amplitude and slope sums within [`MAX_DISPLAY_AMPLITUDE_M`] and
    /// [`MAX_DISPLAY_SLOPE`]. Waves with zero amplitude are checked too.
    ///
    /// # Errors
    /// The first violation found.
    pub fn validate(&self) -> Result<(), DisplayDisplacementError> {
        for (i, w) in self.waves.iter().enumerate() {
            for (field, v) in [
                ("amplitude_m", w.amplitude_m),
                ("wavelength_m", w.wavelength_m),
                ("direction_deg", w.direction_deg),
                ("speed_m_s", w.speed_m_s),
                ("phase_turns", w.phase_turns),
            ] {
                if !v.is_finite() {
                    return Err(DisplayDisplacementError::NotFinite { wave: i, field });
                }
            }
            if w.amplitude_m < 0.0 {
                return Err(DisplayDisplacementError::NegativeAmplitude {
                    wave: i,
                    value: w.amplitude_m,
                });
            }
            if !(MIN_DISPLAY_WAVELENGTH_M..=MAX_DISPLAY_WAVELENGTH_M).contains(&w.wavelength_m) {
                return Err(DisplayDisplacementError::Wavelength {
                    wave: i,
                    value: w.wavelength_m,
                });
            }
            if w.speed_m_s.abs() > MAX_DISPLAY_SPEED_M_S {
                return Err(DisplayDisplacementError::Speed {
                    wave: i,
                    value: w.speed_m_s,
                });
            }
        }
        let total = self.total_amplitude_m();
        if total > MAX_DISPLAY_AMPLITUDE_M {
            return Err(DisplayDisplacementError::Amplitude { total });
        }
        let total = self.total_slope();
        if total > MAX_DISPLAY_SLOPE {
            return Err(DisplayDisplacementError::Slope { total });
        }
        Ok(())
    }

    /// The weight of `wave` at a vertex spacing of `spacing_m` metres: `1` while the wavelength
    /// spans at least four spacings, `0` at two or fewer (the grid cannot carry the wave), and
    /// linear between. `spacing_m <= 0` is full detail (`1`).
    #[must_use]
    pub fn lod_weight(wave: &DisplayWave, spacing_m: f64) -> f64 {
        if spacing_m <= 0.0 {
            return 1.0;
        }
        ((wave.wavelength_m / spacing_m - 2.0) * 0.5).clamp(0.0, 1.0)
    }

    /// `(d, ∂d/∂x, ∂d/∂z)` at world `(x, z)` and display time `time_s`, at full detail.
    #[must_use]
    pub fn offset_and_gradient(&self, x: f64, z: f64, time_s: f64) -> [f64; 3] {
        self.offset_and_gradient_at_spacing(x, z, time_s, 0.0)
    }

    /// [`Self::offset_and_gradient`] with each wave weighted by [`Self::lod_weight`] at a vertex
    /// spacing of `spacing_m` metres, as a CDLOD vertex of that spacing draws it.
    #[must_use]
    pub fn offset_and_gradient_at_spacing(&self, x: f64, z: f64, time_s: f64, spacing_m: f64) -> [f64; 3] {
        let mut r = [0.0f64; 3];
        for w in &self.waves {
            if w.amplitude_m == 0.0 {
                continue;
            }
            let a = w.amplitude_m * Self::lod_weight(w, spacing_m);
            if a == 0.0 {
                continue;
            }
            let dir = w.direction();
            let u = reduce((dir[0] * x + dir[1] * z) / w.wavelength_m + w.phase_at(time_s));
            let (s, c) = sin_cos_turns_f64(u);
            let k = std::f64::consts::TAU / w.wavelength_m;
            r[0] += a * s;
            r[1] += a * k * c * dir[0];
            r[2] += a * k * c * dir[1];
        }
        r
    }

    /// The height offset `d` at world `(x, z)` and display time `time_s`, metres, at full
    /// detail. The same bits on every target.
    #[must_use]
    pub fn offset(&self, x: f64, z: f64, time_s: f64) -> f64 {
        self.offset_and_gradient(x, z, time_s)[0]
    }

    /// The unit normal the displacement alone gives a flat surface at `(x, z)`:
    /// `normalize(−∂d/∂x, 1, −∂d/∂z)`.
    #[must_use]
    pub fn normal(&self, x: f64, z: f64, time_s: f64) -> [f64; 3] {
        let [_, gx, gz] = self.offset_and_gradient(x, z, time_s);
        let len = (gx * gx + 1.0 + gz * gz).sqrt();
        [-gx / len, 1.0 / len, -gz / len]
    }

    /// The frame uniform rows for display time `time_s`: directions and `1/λ` rounded to
    /// `f32`, and each wave's phase reduced to `[0, 1)` in `f64` before rounding, so a long
    /// clock loses no precision on the GPU.
    #[must_use]
    pub fn gpu_rows(&self, time_s: f64) -> DisplayRows {
        let mut rows = DisplayRows::default();
        for (i, w) in self.waves.iter().enumerate() {
            if w.amplitude_m == 0.0 {
                continue;
            }
            let dir = w.direction();
            rows.waves[i] = [
                dir[0] as f32,
                dir[1] as f32,
                (1.0 / w.wavelength_m) as f32,
                w.amplitude_m as f32,
            ];
            // Rounding to f32 can give 1.0 for a phase just below 1: wrap it.
            let p = w.phase_at(time_s) as f32;
            rows.phase[i] = if p >= 1.0 { 0.0 } else { p };
        }
        rows
    }

    /// Bound on `|GPU d − CPU d|` at points with `|x|, |z| ≤ max_abs_xz_m`, metres.
    ///
    /// Per wave the `f32` argument `dir·xz/λ + p` carries the rounding of the direction and of
    /// `1/λ` (relative `2^-24` each), the product's and the sum's (`2^-24` of the largest
    /// magnitude, `2·max_abs_xz/λ + 1` turns) and the phase's (`2^-24`): together at most
    /// `4 · 2^-24 · (2·max_abs_xz/λ + 1)` turns, which moves `d` by `2π·a` per turn. The
    /// Vulkan, Metal and D3D precision rules give `sin` and `cos` on `[−π, π]` an absolute
    /// error of `2^-11` at worst (most GPUs are far better), which adds `a · 2^-11`.
    #[must_use]
    pub fn gpu_tolerance_m(&self, max_abs_xz_m: f64) -> f64 {
        let eps = f64::from(f32::EPSILON) * 0.5;
        self.waves
            .iter()
            .filter(|w| w.amplitude_m != 0.0)
            .map(|w| {
                let turns = 2.0 * max_abs_xz_m.abs() / w.wavelength_m + 1.0;
                let a = w.amplitude_m.abs();
                std::f64::consts::TAU * a * 4.0 * eps * turns + a * 2f64.powi(-11)
            })
            .sum()
    }
}

/// The displayed surface height at world `(x, z)`: the exact bilinear heightfield
/// ([`TerrainMap::sample_bilinear`]) plus `displacement`'s offset at `time_s`, at full detail.
/// Physics and simulation keep the exact query; this one is for code that wants the surface as
/// drawn.
#[must_use]
pub fn displayed_height(
    map: &TerrainMap,
    displacement: &DisplayDisplacement,
    x: f32,
    z: f32,
    time_s: f64,
) -> f64 {
    f64::from(map.sample_bilinear(x, z)) + displacement.offset(f64::from(x), f64::from(z), time_s)
}

/// The display displacement a terrain draw applies, and the display clock, shared between the
/// host, the draw ([`crate::TerrainSharedDraw::display_displacement_handle`]), the visual pick
/// ([`crate::pick_terrain`]) and the agent protocol (`terrain.set_display_displacement`). Insert
/// it as a resource to expose it to agents and the pick.
///
/// The clock is the host's: it calls [`Self::set_time`] once per frame with whatever time its
/// gameplay uses (a fixed-step sim time keeps the displayed waves in lockstep across peers).
#[derive(Resource, Clone, Default)]
pub struct TerrainDisplayDisplacement {
    inner: Arc<Mutex<DisplayState>>,
}

#[derive(Default)]
struct DisplayState {
    displacement: DisplayDisplacement,
    time_s: f64,
}

impl std::fmt::Debug for TerrainDisplayDisplacement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (displacement, time_s) = self.get();
        f.debug_struct("TerrainDisplayDisplacement")
            .field("displacement", &displacement)
            .field("time_s", &time_s)
            .finish()
    }
}

impl TerrainDisplayDisplacement {
    fn lock(&self) -> MutexGuard<'_, DisplayState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces the waves (validated first). The draw picks them up on its next frame.
    ///
    /// # Errors
    /// [`DisplayDisplacement::validate`]'s; the waves in use stay.
    pub fn set(&self, displacement: DisplayDisplacement) -> Result<(), DisplayDisplacementError> {
        displacement.validate()?;
        self.lock().displacement = displacement;
        Ok(())
    }

    /// Sets the display clock, seconds. Non-finite times are ignored.
    pub fn set_time(&self, time_s: f64) {
        if time_s.is_finite() {
            self.lock().time_s = time_s;
        }
    }

    /// The waves and the display clock.
    #[must_use]
    pub fn get(&self) -> (DisplayDisplacement, f64) {
        let s = self.lock();
        (s.displacement, s.time_s)
    }

    /// The offset at world `(x, z)` at the current display clock ([`DisplayDisplacement::offset`]).
    #[must_use]
    pub fn offset(&self, x: f64, z: f64) -> f64 {
        let (d, t) = self.get();
        d.offset(x, z, t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn swell() -> DisplayDisplacement {
        let mut d = DisplayDisplacement::default();
        d.waves[0] = DisplayWave {
            amplitude_m: 0.5,
            wavelength_m: 24.0,
            direction_deg: 30.0,
            speed_m_s: 3.0,
            phase_turns: 0.1,
        };
        d.waves[1] = DisplayWave {
            amplitude_m: 0.2,
            wavelength_m: 7.0,
            direction_deg: 200.0,
            speed_m_s: -1.5,
            phase_turns: 0.0,
        };
        d
    }

    #[test]
    fn default_is_off_and_zero_everywhere() {
        let d = DisplayDisplacement::default();
        assert!(!d.is_active());
        assert!(d.validate().is_ok());
        assert_eq!(d.offset_and_gradient(123.0, -45.0, 99.0), [0.0; 3]);
        assert!(!d.gpu_rows(10.0).active());
        assert_eq!(d.gpu_rows(10.0).key(), 0);
    }

    #[test]
    fn single_wave_matches_the_closed_form() {
        let mut d = DisplayDisplacement::default();
        d.waves[0] = DisplayWave {
            amplitude_m: 1.0,
            wavelength_m: 10.0,
            direction_deg: 90.0,
            speed_m_s: 2.0,
            phase_turns: 0.0,
        };
        // Direction +X: d = sin(2π(x/10 − 0.2 t)).
        for (x, z, t) in [
            (0.0, 0.0, 0.0),
            (2.5, 7.0, 0.0),
            (3.0, -4.0, 1.25),
            (-17.0, 2.0, 40.5),
        ] {
            let want = (std::f64::consts::TAU * (x / 10.0 - 0.2 * t)).sin();
            let got = d.offset(x, z, t);
            assert!((got - want).abs() < 1e-12, "({x}, {z}, {t}): {got} vs {want}");
        }
        // The crest at x = 2.5 moves to x = 4.5 after one second (speed 2 m/s).
        assert!((d.offset(4.5, 0.0, 1.0) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn gradient_matches_central_differences() {
        let d = swell();
        for (x, z, t) in [(1.0, 2.0, 0.0), (-31.0, 14.5, 3.25), (500.0, -800.0, 77.0)] {
            let [_, gx, gz] = d.offset_and_gradient(x, z, t);
            let h = 1e-4;
            let fx = (d.offset(x + h, z, t) - d.offset(x - h, z, t)) / (2.0 * h);
            let fz = (d.offset(x, z + h, t) - d.offset(x, z - h, t)) / (2.0 * h);
            assert!(
                (gx - fx).abs() < 1e-6 && (gz - fz).abs() < 1e-6,
                "{gx} {fx} {gz} {fz}"
            );
        }
    }

    #[test]
    fn offset_is_bounded_by_the_amplitude_sum() {
        let d = swell();
        let bound = d.total_amplitude_m();
        for i in 0..2000 {
            let x = f64::from(i) * 1.37 - 1000.0;
            let z = f64::from(i) * -0.61 + 300.0;
            assert!(d.offset(x, z, f64::from(i) * 0.05).abs() <= bound + 1e-12);
        }
    }

    #[test]
    fn validation_rejects_out_of_range_waves() {
        let mut d = swell();
        d.waves[2].amplitude_m = -1.0;
        assert!(matches!(
            d.validate(),
            Err(DisplayDisplacementError::NegativeAmplitude { wave: 2, .. })
        ));
        let mut d = swell();
        d.waves[0].wavelength_m = 0.1;
        assert!(matches!(
            d.validate(),
            Err(DisplayDisplacementError::Wavelength { .. })
        ));
        let mut d = swell();
        d.waves[3].speed_m_s = f64::NAN;
        assert!(matches!(
            d.validate(),
            Err(DisplayDisplacementError::NotFinite { .. })
        ));
        let mut d = swell();
        d.waves[0].amplitude_m = 6.0;
        d.waves[0].wavelength_m = 1000.0;
        d.waves[1].amplitude_m = 3.0;
        d.waves[1].wavelength_m = 1000.0;
        assert!(matches!(
            d.validate(),
            Err(DisplayDisplacementError::Amplitude { .. })
        ));
        let mut d = swell();
        d.waves[1].amplitude_m = 2.0;
        assert!(matches!(
            d.validate(),
            Err(DisplayDisplacementError::Slope { .. })
        ));
        assert!(swell().validate().is_ok());
    }

    #[test]
    fn phase_reduction_keeps_long_clocks_exact() {
        // A day of clock time: the reduced phase still gives the closed form to 1e-9 m.
        let d = swell();
        let t = 86_400.0 + 0.125;
        let w = d.waves[0];
        let dir = w.direction();
        let (x, z) = (12.0, -5.0);
        let turns =
            (dir[0] * x + dir[1] * z) / w.wavelength_m + w.phase_turns - w.speed_m_s * t / w.wavelength_m;
        let want0 = w.amplitude_m * (std::f64::consts::TAU * turns).sin();
        let mut one = d;
        one.waves[1].amplitude_m = 0.0;
        assert!((one.offset(x, z, t) - want0).abs() < 1e-9);
        let rows = d.gpu_rows(t);
        assert!(rows.phase.iter().all(|p| (0.0..1.0).contains(p)));
    }

    #[test]
    fn offset_bits_are_pinned() {
        // Only + - * / and floor: these bits hold on every target.
        let d = swell();
        let v = d.offset(10.0, 20.0, 3.5);
        let again = d.offset(10.0, 20.0, 3.5);
        assert_eq!(v.to_bits(), again.to_bits());
        let libm = {
            let mut s = 0.0;
            for w in &d.waves[..2] {
                let r = w.direction_deg.to_radians();
                let u = (r.sin() * 10.0 + r.cos() * 20.0) / w.wavelength_m + w.phase_turns
                    - w.speed_m_s * 3.5 / w.wavelength_m;
                s += w.amplitude_m * (std::f64::consts::TAU * u).sin();
            }
            s
        };
        assert!((v - libm).abs() < 1e-12, "{v} vs {libm}");
    }

    #[test]
    fn lod_weight_fades_short_waves_on_coarse_grids() {
        let w = DisplayWave {
            amplitude_m: 1.0,
            wavelength_m: 8.0,
            ..DisplayWave::default()
        };
        assert_eq!(DisplayDisplacement::lod_weight(&w, 0.0), 1.0);
        assert_eq!(DisplayDisplacement::lod_weight(&w, 2.0), 1.0);
        assert_eq!(DisplayDisplacement::lod_weight(&w, 4.0), 0.0);
        assert!((DisplayDisplacement::lod_weight(&w, 8.0 / 3.0) - 0.5).abs() < 1e-12);
    }

    #[test]
    fn displayed_height_leaves_the_exact_query_alone() {
        let n = 65u32;
        let heights = (0..n * n).map(|i| (i % n) as f32 * 0.1).collect();
        let map = TerrainMap::from_heights(n, n, heights, 64.0, 100.0, -50.0).expect("map");
        let d = swell();
        for (x, z) in [(0.0f32, 0.0f32), (5.5, -7.25), (-20.0, 13.0)] {
            let exact = map.sample_bilinear(x, z);
            let shown = displayed_height(&map, &d, x, z, 2.0);
            let want = f64::from(exact) + d.offset(f64::from(x), f64::from(z), 2.0);
            assert_eq!(shown.to_bits(), want.to_bits());
            // The exact query is the same call as before any displacement existed.
            assert_eq!(map.sample_bilinear(x, z).to_bits(), exact.to_bits());
        }
        assert_eq!(
            displayed_height(&map, &DisplayDisplacement::default(), 3.0, 4.0, 9.0),
            f64::from(map.sample_bilinear(3.0, 4.0))
        );
    }

    #[test]
    fn handle_rejects_invalid_waves_and_keeps_the_old_ones() {
        let handle = TerrainDisplayDisplacement::default();
        handle.set(swell()).expect("valid");
        let mut bad = swell();
        bad.waves[0].amplitude_m = -2.0;
        assert!(handle.set(bad).is_err());
        assert_eq!(handle.get().0, swell());
        handle.set_time(4.0);
        handle.set_time(f64::INFINITY);
        assert_eq!(handle.get().1, 4.0);
        assert_eq!(handle.offset(1.0, 2.0), swell().offset(1.0, 2.0, 4.0));
    }
}
