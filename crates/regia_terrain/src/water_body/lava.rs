// SPDX-License-Identifier: MPL-2.0
//! Lava: a water body drawn as molten rock (ADR-14606). The surface is opaque and self-lit: its
//! emission follows a temperature ramp, cooled crust plates float on it and drift with the
//! body's flow, and none of the water's optics (reflection, refraction, caustics, foam, glint)
//! run. Every tier draws it, Low included (it reads no scene copy).
//!
//! The crust is cellular noise (Worley 1996): the plates are the cells' interiors and the melt
//! shows in the cracks along their borders, where `F2 − F1` is small. The pattern is advected by
//! the flow with two crossfaded layers half a cycle apart (Vlachos 2010), on a cycle of its own
//! ([`LAVA_CYCLE_SECS`]) long enough for slow, viscous drift. The functions here are the CPU
//! mirror of `water_body.wgsl` `lava_heat` and are what the unit tests check.

use regia_app::prelude::*;
use serde::{Deserialize, Serialize};

use super::{WaterBodyError, finite3, range};

/// Seconds per crust flow-map cycle: a layer drifts this long before it fades out and restarts.
/// A divisor of [`super::clock::WATER_CLOCK_LAP_SECS`] (50 cycles per lap). `water_body.wgsl`
/// declares the same value as `LAVA_CYCLE_SECS`.
pub const LAVA_CYCLE_SECS: f64 = 12.8;

/// The molten look of a body (a field of [`super::WaterLook`]): with it set, the body draws as
/// lava instead of water.
///
/// The emitted radiance of the melt is `emissive × luminance × heat^ramp` per channel, where the
/// heat is 1 in the middle of a crack and falls toward the crust; a larger `ramp` exponent makes
/// a channel fade sooner, so cooler melt shifts from yellow-white to deep red as a glowing body
/// does. The crust plates are dark rock lit only by the scene's light (so they read black at
/// night) plus a faint residual glow.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
#[serde(default)]
pub struct LavaLook {
    /// Linear colour of the hottest melt (its brightest channel is usually 1).
    pub emissive: [f32; 3],
    /// Luminance of the hottest melt (cd/m²): `emissive` is scaled by it.
    pub luminance: f32,
    /// Per-channel exponent of the temperature ramp (0.25..=16): higher fades the channel sooner
    /// as the melt cools.
    pub ramp: [f32; 3],
    /// Linear albedo of the cooled crust (0..=1), lit by the scene's sun and sky.
    pub crust_color: [f32; 3],
    /// How closed the crust is (0..=1): it sets the cracks' width, not the crust's share of the
    /// surface. At 0 wide melt channels run between the plates (about 2 % of the surface is
    /// crust), at 0.5 about a quarter is crust, at 1 the plates close to hairline cracks (about
    /// four fifths crust).
    pub crust_coverage: f32,
    /// Mean size of a crust plate (m).
    pub crust_scale: f32,
    /// Heat left in the crust (0..=1): the glow of a plate against the melt's 1.
    pub crust_glow: f32,
}

impl Default for LavaLook {
    fn default() -> Self {
        Self {
            emissive: [1.0, 0.36, 0.06],
            luminance: 2500.0,
            ramp: [1.0, 2.0, 4.0],
            crust_color: [0.05, 0.045, 0.04],
            crust_coverage: 0.5,
            crust_scale: 2.0,
            crust_glow: 0.04,
        }
    }
}

impl LavaLook {
    /// Checks every field is finite and inside its range.
    ///
    /// # Errors
    ///
    /// The first field that is not.
    pub fn validate(&self) -> Result<(), WaterBodyError> {
        finite3("lava.emissive", self.emissive)?;
        for c in self.emissive {
            range("lava.emissive", c, 0.0, 64.0)?;
        }
        range("lava.luminance", self.luminance, 0.0, 1.0e6)?;
        for c in self.ramp {
            range("lava.ramp", c, 0.25, 16.0)?;
        }
        for c in self.crust_color {
            range("lava.crust_color", c, 0.0, 1.0)?;
        }
        range("lava.crust_coverage", self.crust_coverage, 0.0, 1.0)?;
        range("lava.crust_scale", self.crust_scale, 0.05, 1000.0)?;
        range("lava.crust_glow", self.crust_glow, 0.0, 1.0)
    }

    /// The melt's radiance at `heat` (0..=1; cd/m² per channel): `emissive × luminance ×
    /// heat^ramp`.
    #[must_use]
    pub fn radiance(&self, heat: f32) -> [f32; 3] {
        let h = heat.clamp(0.0, 1.0);
        std::array::from_fn(|i| self.emissive[i] * self.luminance * h.powf(self.ramp[i]))
    }

    /// Heat (0..=1) and crust cover (0..=1) of the still pattern at world `(x, z)`.
    #[must_use]
    pub fn heat_at(&self, xz: [f32; 2]) -> (f32, f32) {
        lava_heat(xz, self.crust_scale, self.crust_coverage, self.crust_glow)
    }

    /// Heat and crust cover at world `(x, z)` on a body drifting at `flow` (m/s), `seconds` after
    /// tick 0: the two advected layers of [`lava_phases`], crossfaded.
    #[must_use]
    pub fn heat_flowing(&self, xz: [f32; 2], flow: [f32; 2], seconds: f64) -> (f32, f32) {
        let p = lava_phases(seconds);
        let cycle = LAVA_CYCLE_SECS as f32;
        let at = |phase: f32, offset: [f32; 2]| {
            self.heat_at([
                xz[0] - flow[0] * phase * cycle + offset[0],
                xz[1] - flow[1] * phase * cycle + offset[1],
            ])
        };
        let (ha, ca) = at(p.a, [0.0, 0.0]);
        let (hb, cb) = at(p.b, LAYER_B_OFFSET);
        (
            ha * p.weight_a + hb * (1.0 - p.weight_a),
            ca * p.weight_a + cb * (1.0 - p.weight_a),
        )
    }
}

/// World offset (m) of the second crust layer, so the two layers do not show the same plates.
pub const LAYER_B_OFFSET: [f32; 2] = [17.3, 5.9];

/// The two crust layers of one instant: phases half a cycle apart and the first layer's triangle
/// weight (Vlachos 2010), on the [`LAVA_CYCLE_SECS`] cycle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LavaPhases {
    /// Phase of layer A in 0..1.
    pub a: f32,
    /// Phase of layer B in 0..1.
    pub b: f32,
    /// Weight of layer A (`1 − |2a − 1|`); layer B's is `1 − weight_a`.
    pub weight_a: f32,
}

/// The crust layers' phases at `seconds` (reduced in `f64`; non-finite or negative gives 0).
#[must_use]
pub fn lava_phases(seconds: f64) -> LavaPhases {
    let s = if seconds.is_finite() && seconds >= 0.0 {
        seconds
    } else {
        0.0
    };
    let a = (s / LAVA_CYCLE_SECS).fract();
    let b = (a + 0.5).fract();
    LavaPhases {
        a: a as f32,
        b: b as f32,
        weight_a: (1.0 - (2.0 * a - 1.0).abs()) as f32,
    }
}

/// PCG integer hash (Jarzynski & Olano 2020, "Hash Functions for GPU Rendering"); the WGSL
/// `lava_hash` is the same.
#[must_use]
fn pcg(v: u32) -> u32 {
    let state = v.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    let word = ((state >> ((state >> 28) + 4)) ^ state).wrapping_mul(277_803_737);
    (word >> 22) ^ word
}

/// The feature point of cell `(i, j)`, jittered inside the cell.
fn feature(i: i32, j: i32) -> [f32; 2] {
    let h = pcg((i as u32).wrapping_add(pcg(j as u32)));
    [
        i as f32 + (h & 0xffff) as f32 / 65_535.0,
        j as f32 + (h >> 16) as f32 / 65_535.0,
    ]
}

/// Distances to the nearest and second-nearest feature points at `q` (cell units): Worley's
/// `F1` and `F2`.
#[must_use]
pub fn worley(q: [f32; 2]) -> (f32, f32) {
    let ci = q[0].floor() as i32;
    let cj = q[1].floor() as i32;
    let mut f1 = f32::MAX;
    let mut f2 = f32::MAX;
    for dj in -1..=1 {
        for di in -1..=1 {
            let p = feature(ci + di, cj + dj);
            let d = ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)).sqrt();
            if d < f1 {
                f2 = f1;
                f1 = d;
            } else if d < f2 {
                f2 = d;
            }
        }
    }
    (f1, f2)
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Heat (0..=1) and crust cover (0..=1) of the still crust pattern at world `xz`: plates of mean
/// size `scale` (m) cover `coverage` of the surface; melt shows in the cracks between them, hottest
/// in the middle of a crack; a plate keeps `glow` and its own fine cracks glow dimly. The CPU
/// mirror of `water_body.wgsl` `lava_heat`.
#[must_use]
pub fn lava_heat(xz: [f32; 2], scale: f32, coverage: f32, glow: f32) -> (f32, f32) {
    heat_faded(xz, scale, coverage, glow, 1.0)
}

/// [`lava_heat`] with the plates' fine cracks scaled by `fine_fade` (0..=1), as the shader fades
/// them where a pixel covers them.
fn heat_faded(xz: [f32; 2], scale: f32, coverage: f32, glow: f32, fine_fade: f32) -> (f32, f32) {
    let s = scale.max(0.05);
    let (f1, f2) = worley([xz[0] / s, xz[1] / s]);
    let edge = f2 - f1;
    // Crack half-width in cell units: wide open melt at coverage 0, hairlines at 1.
    let w = 0.02 + 0.73 * (1.0 - coverage.clamp(0.0, 1.0));
    let crust = smoothstep(w, w + 0.12, edge);
    let melt = 1.0 - 0.6 * smoothstep(0.0, w + 0.12, edge);
    // Fine cracks across the plates, at about a third of their size.
    let mut fine = 0.0;
    if fine_fade > 0.0 {
        let (g1, g2) = worley([xz[0] / (0.37 * s) + 3.1, xz[1] / (0.37 * s) + 7.7]);
        fine = 0.3 * (1.0 - smoothstep(0.0, 0.07, g2 - g1)) * fine_fade;
    }
    let plate = glow.max(fine * (0.3 + 0.7 * glow.sqrt()));
    (melt * (1.0 - crust) + plate * crust, crust)
}

/// Crust cells per side of the square [`LavaLook::far_mean`] averages over.
const MEAN_CELLS: u32 = 24;
/// Samples per cell side in [`LavaLook::far_mean`].
const MEAN_SUB: u32 = 3;

impl LavaLook {
    /// What the shader fades the crust pattern to where a pixel covers many plates, so the
    /// distant surface keeps the near surface's average brightness and colour: per channel the
    /// mean of `heat^ramp` (the melt's radiance over [`LavaLook::radiance`]`(1)`), and in `w` the
    /// mean crust cover.
    ///
    /// The average is over the pattern without its fine cracks (they fade out first) and over
    /// the layer crossfade's weights, since the two layers' blend is less contrasted than either
    /// layer alone and the ramp's exponents make the mean of the radiance depend on that. It is
    /// taken in cell units, so it does not depend on `crust_scale`. Deterministic: a fixed grid
    /// of `MEAN_CELLS`² cells, `MEAN_SUB`² samples each.
    pub(crate) fn far_mean(&self) -> [f32; 4] {
        self.pattern_mean(MEAN_CELLS, MEAN_SUB)
    }

    fn pattern_mean(&self, cells: u32, sub: u32) -> [f32; 4] {
        let n = cells * sub;
        let mut sum = [0.0f64; 4];
        for j in 0..n {
            for i in 0..n {
                let q = [(i as f32 + 0.5) / sub as f32, (j as f32 + 0.5) / sub as f32];
                // The second layer is another stretch of the same pattern; weights spread
                // evenly over 0..1 (the golden-ratio sequence), as the cycle sweeps them.
                let k = j * n + i;
                let weight = (k as f32 * 0.618_034 + 0.5).fract();
                let (ha, ca) = heat_faded(q, 1.0, self.crust_coverage, self.crust_glow, 0.0);
                let (hb, cb) = heat_faded(
                    [q[0] + LAYER_B_OFFSET[0], q[1] + LAYER_B_OFFSET[1]],
                    1.0,
                    self.crust_coverage,
                    self.crust_glow,
                    0.0,
                );
                let heat = (ha * weight + hb * (1.0 - weight)).clamp(0.0, 1.0);
                for (c, s) in sum.iter_mut().take(3).enumerate() {
                    *s += f64::from(heat.powf(self.ramp[c]));
                }
                sum[3] += f64::from(ca * weight + cb * (1.0 - weight));
            }
        }
        let count = f64::from(n * n);
        sum.map(|s| (s / count) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate_and_bad_values_are_refused() {
        assert_eq!(LavaLook::default().validate(), Ok(()));
        let bad = LavaLook {
            crust_coverage: 1.5,
            ..LavaLook::default()
        };
        assert!(matches!(
            bad.validate(),
            Err(WaterBodyError::OutOfRange {
                name: "lava.crust_coverage",
                ..
            })
        ));
        let nan = LavaLook {
            emissive: [f32::NAN, 0.0, 0.0],
            ..LavaLook::default()
        };
        assert!(matches!(nan.validate(), Err(WaterBodyError::NotFinite(_))));
        let flat = LavaLook {
            ramp: [0.0, 1.0, 1.0],
            ..LavaLook::default()
        };
        assert!(flat.validate().is_err());
    }

    #[test]
    fn the_ramp_reddens_as_the_melt_cools() {
        let look = LavaLook::default();
        let hot = look.radiance(1.0);
        let cool = look.radiance(0.4);
        for (got, want) in hot.iter().zip([2500.0f32, 900.0, 150.0]) {
            assert!((got - want).abs() < 1.0e-3 * want, "{hot:?}");
        }
        // Every channel dims, green and blue faster than red.
        assert!(cool.iter().zip(hot).all(|(c, h)| *c < h));
        assert!(cool[1] / cool[0] < hot[1] / hot[0]);
        assert!(cool[2] / cool[0] < hot[2] / hot[0]);
        assert_eq!(look.radiance(0.0), [0.0; 3]);
    }

    #[test]
    fn worley_distances_are_ordered_and_bounded() {
        for k in 0..400 {
            let q = [k as f32 * 0.173 - 30.0, (k * 7 % 31) as f32 * 0.29 - 4.0];
            let (f1, f2) = worley(q);
            assert!(f1 <= f2, "{q:?}");
            // A feature point lies inside the query's own cell.
            assert!(f1 < std::f32::consts::SQRT_2 + 1.0e-4, "{q:?}");
        }
    }

    fn mean_crust(coverage: f32) -> f32 {
        let mut sum = 0.0;
        let n = 80;
        for j in 0..n {
            for i in 0..n {
                let (_, c) = lava_heat([i as f32 * 0.25, j as f32 * 0.25], 2.0, coverage, 0.04);
                sum += c;
            }
        }
        sum / (n * n) as f32
    }

    #[test]
    fn coverage_sets_the_share_of_crust() {
        let (low, mid, high) = (mean_crust(0.0), mean_crust(0.5), mean_crust(1.0));
        assert!(low < 0.1, "{low}");
        assert!(low < mid && mid < high, "{low} {mid} {high}");
        assert!(high > 0.75, "{high}");
    }

    /// The far-field mean is the pattern's: it matches a denser, larger average for open,
    /// default and closed crusts and a steep ramp, where the single mean heat raised to the ramp
    /// (`mean(heat)^ramp`) is far darker and redder than the pattern it stands for.
    #[test]
    fn the_far_mean_matches_the_pattern_average() {
        for coverage in [0.0f32, 0.5, 1.0] {
            for ramp in [[1.0f32, 2.0, 4.0], [1.0, 4.0, 8.0]] {
                let look = LavaLook {
                    crust_coverage: coverage,
                    ramp,
                    ..LavaLook::default()
                };
                let got = look.far_mean();
                let want = look.pattern_mean(64, 4);
                for c in 0..4 {
                    assert!(
                        (got[c] - want[c]).abs() < 0.02,
                        "{coverage} {ramp:?}: {got:?} vs {want:?}"
                    );
                }
                // Every channel lies between the coolest and hottest heat's.
                for c in 0..3 {
                    assert!(got[c] > 0.0 && got[c] < 1.0, "{got:?}");
                }
            }
        }
        // The steeper channels average well above the mean heat's own power (red's ramp is 1, so
        // its mean is the mean heat).
        let mean = LavaLook::default().far_mean();
        assert!(mean[1] > 1.1 * mean[0].powf(2.0), "{mean:?}");
        assert!(mean[2] > 1.5 * mean[0].powf(4.0), "{mean:?}");
    }

    #[test]
    fn the_far_mean_does_not_depend_on_plate_size() {
        let small = LavaLook {
            crust_scale: 0.3,
            ..LavaLook::default()
        };
        assert_eq!(small.far_mean(), LavaLook::default().far_mean());
    }

    #[test]
    fn cracks_are_hotter_than_plates() {
        let look = LavaLook::default();
        let (mut crack, mut plate) = (Vec::new(), Vec::new());
        for j in 0..60 {
            for i in 0..60 {
                let (h, c) = look.heat_at([i as f32 * 0.2, j as f32 * 0.2]);
                if c < 0.01 {
                    crack.push(h);
                } else if c > 0.99 {
                    plate.push(h);
                }
            }
        }
        let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len().max(1) as f32;
        assert!(!crack.is_empty() && !plate.is_empty());
        assert!(mean(&crack) > 0.5, "{}", mean(&crack));
        assert!(mean(&plate) < 0.2, "{}", mean(&plate));
    }

    #[test]
    fn phases_cross_fade_and_restart_unseen() {
        let p0 = lava_phases(0.0);
        assert_eq!((p0.a, p0.b, p0.weight_a), (0.0, 0.5, 0.0));
        let half = lava_phases(LAVA_CYCLE_SECS * 0.5);
        assert!((half.weight_a - 1.0).abs() < 1.0e-6);
        assert_eq!(lava_phases(f64::NAN), p0);
        // The cycle divides the shader clock's lap.
        let laps = super::super::clock::WATER_CLOCK_LAP_SECS / LAVA_CYCLE_SECS;
        assert_eq!(laps, laps.round());
    }

    /// The crust drifts with the flow: the pattern a short time later matches the earlier one
    /// moved downstream by `flow × dt`, and matches it worse unmoved or moved upstream.
    #[test]
    fn crust_moves_with_the_flow() {
        let look = LavaLook::default();
        let flow = [0.5f32, 0.0];
        let (t0, dt) = (LAVA_CYCLE_SECS * 0.45, 1.0);
        let row = |t: f64, shift: f32| -> Vec<f32> {
            (0..400)
                .map(|i| {
                    let x = i as f32 * 0.05 - shift;
                    look.heat_flowing([x, 1.3], flow, t).0
                })
                .collect()
        };
        let before = row(t0, 0.0);
        let err = |shift: f32| -> f32 {
            let after = row(t0 + dt, -shift);
            before
                .iter()
                .zip(&after)
                .map(|(a, b)| (a - b).powi(2))
                .sum::<f32>()
        };
        let downstream = err(0.5);
        assert!(downstream < 0.25 * err(0.0), "{downstream} {}", err(0.0));
        assert!(downstream < 0.25 * err(-0.5), "{downstream} {}", err(-0.5));
    }
}
