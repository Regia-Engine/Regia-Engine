// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/Zicore/swash, commit 339d120f44c268ef43c3d9b30b94b7cc63fcadc8), MIT.
// src/shaders/sand.wgsl ripple profile, flavour and Hapke moist albedo, and
// src/world/rocks/rock.wgsl wet band. Copyright (c) 2026 Zicore.
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//! Pale coral beach sand, a wetness mask that dries over a time constant, and
//! black/green rock at the waterline.
//!
//! Ripple profile, flavour and the Hapke single-scattering inversion are the
//! Swash sand math. Run-up is Hunt's 1959 seawall relation `R = H ξ` with
//! `ξ = tan(β) / sqrt(H / L0)` and `L0` from `wave_number` at 1000 m depth.
//! The offline capillary raster in [`crate::cover`] is unchanged.
//!
//! [`crate::sand_wet::SwashWetnessWrite`] is the seam a shoreline writer fills. While that
//! resource is absent, [`crate::sand_wet::step_wetness`] fills the mask from water height plus
//! this run-up. A stamp whose generation has already been applied is left in
//! place; drying still advances.

use std::path::Path;

use regia_app::prelude::*;

use crate::water_body::shore::wave_number;

const TAU: f32 = std::f32::consts::TAU;

/// Wind-ripple wavelength along world X, in metres (Swash `0.080`).
pub const WIND_WAVELENGTH_M: f32 = 0.08;
/// Swash-ripple wavelength along world Z, in metres.
pub const WAVE_WAVELENGTH_M: f32 = 0.28;
/// Wind-ripple amplitude, in metres.
pub const WIND_HEIGHT_M: f32 = 0.0023;
/// Swash-ripple amplitude, in metres.
pub const WAVE_HEIGHT_M: f32 = 0.019;
/// Wind-ripple lean used by the phase shift.
pub const WIND_LEAN: f32 = 0.74;
/// Swash-ripple lean used by the phase shift.
pub const WAVE_LEAN: f32 = 0.55;

/// Linear albedo of dry pale coral sand. The darkening curve is the ported
/// inversion; this colour is the beach parameter (not the upstream tan).
pub const CORAL_DRY: [f32; 3] = [0.58, 0.52, 0.42];
/// Linear albedo of dry shoreline rock.
pub const ROCK_DRY: [f32; 3] = [0.22, 0.20, 0.18];
/// Linear albedo rock soaks toward when it stays under water.
pub const ROCK_BLACK: [f32; 3] = [0.02, 0.018, 0.016];
/// Linear albedo of the wet algae band on the waterline.
pub const ROCK_GREEN: [f32; 3] = [0.04, 0.07, 0.03];
/// Half-width of the algae band, in metres.
pub const ROCK_BAND_M: f32 = 0.25;

/// World decal cell, in metres. Matches the world decal grid's cell.
pub const DECAL_CELL_M: f32 = 2.0;
/// Footprint half-extent along the print's U axis, in metres.
pub const FOOTPRINT_HALF_U_M: f32 = 0.16;
/// Footprint half-extent along the print's V axis, in metres.
pub const FOOTPRINT_HALF_V_M: f32 = 0.12;
/// Footprint half-extent along the surface normal, in metres.
pub const FOOTPRINT_HALF_DEPTH_M: f32 = 0.04;
/// Albedo scale of a dry print on already-moist sand.
pub const PRINT_DARKEN: f32 = 0.72;
/// Extra darkening of a print, multiplied by wetness.
pub const PRINT_WET_EXTRA: f32 = 0.22;

/// Longest side of a [`WetnessMask`], in texels.
pub const MAX_MASK_SIDE: u32 = 1024;
/// Columns of [`WetnessMask::beach`].
pub const DEFAULT_WIDTH: u32 = 32;
/// Rows of [`WetnessMask::beach`].
pub const DEFAULT_DEPTH: u32 = 16;
/// Cell size of [`WetnessMask::beach`], in metres.
pub const DEFAULT_CELL_M: f32 = 0.25;
/// Drying time constant, in seconds. One e-folding; two constants leave about
/// 14 percent of the darkening.
pub const DEFAULT_TAU_S: f32 = 120.0;

/// Proof raster width.
pub const PROOF_W: u32 = 128;
/// Proof raster height.
pub const PROOF_H: u32 = 64;
/// Horizontal and inland extent of the sand proof, in metres.
pub const PROOF_LENGTH_M: f32 = 4.0;
/// Rise per metre of +Z on the proof cove, steep enough that a short run-up
/// leaves a dry band inside [`PROOF_LENGTH_M`].
pub const PROOF_INLAND_SLOPE: f32 = 0.4;
/// Wave height used by the proof run-up, in metres.
pub const PROOF_WAVE_HEIGHT_M: f32 = 0.15;
/// Wave period used by the proof run-up, in seconds.
pub const PROOF_PERIOD_S: f32 = 4.0;
/// Beach slope `tan(β)` used by the proof run-up.
pub const PROOF_BEACH_SLOPE: f32 = 0.25;
/// How far the proof exaggerates `normal.y - 1` so an 8-bit image shows the
/// ripple. [`shade_sand`] returns the physical normal.
pub const PROOF_NORMAL_GAIN: f32 = 20.0;

/// Shoreline shade shader. Listed in [`crate::gpu::shader_sources`]. `terrain.wgsl` samples the merged film when the beach water level is set.
pub const SAND_WET_WGSL: &str = include_str!("gpu/sand_wet.wgsl");

/// Which side last wrote the wetness mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WetnessWriter {
    /// Water height plus Hunt run-up.
    Shore,
    /// A [`SwashWetnessWrite`] stamp.
    Swash,
}

impl WetnessWriter {
    /// `"shore"` or `"swash"`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Shore => "shore",
            Self::Swash => "swash",
        }
    }
}

/// Empty grid, oversized grid, or buffers whose lengths disagree.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SandWetError {
    /// The grid is empty, larger than [`MAX_MASK_SIDE`], or its buffers disagree.
    #[error("sand wetness grid is empty, oversized, or its buffers do not match")]
    Size,
    /// A setting is non-finite or outside the range the step accepts.
    #[error("sand wetness setting is non-finite or out of range")]
    BadParams,
    /// Writing a proof image failed. The message is the I/O error text.
    #[error("sand wetness image write failed: {0}")]
    Io(String),
}

/// Waterline and beach numbers the shore driver uses when no swash stamp is current.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShoreWetness {
    /// Still-water height, in metres.
    pub water_y: f32,
    /// Ground height at the mask origin, in metres.
    pub ground_at_origin_y: f32,
    /// Rise of the beach per metre of +Z from the mask origin.
    pub inland_slope: f32,
    /// Incident wave height `H`, in metres.
    pub wave_height_m: f32,
    /// Wave period, in seconds.
    pub period_s: f32,
    /// Beach face slope `tan(β)` used by the run-up. Independent of [`Self::inland_slope`].
    pub beach_slope: f32,
    /// Drying time constant, in seconds. Must be positive.
    pub tau_s: f32,
}

impl Default for ShoreWetness {
    fn default() -> Self {
        Self {
            water_y: 0.0,
            ground_at_origin_y: 0.0,
            inland_slope: 0.08,
            wave_height_m: 0.6,
            period_s: 8.0,
            beach_slope: 0.08,
            tau_s: DEFAULT_TAU_S,
        }
    }
}

impl ShoreWetness {
    fn valid(self) -> bool {
        self.water_y.is_finite()
            && self.ground_at_origin_y.is_finite()
            && self.inland_slope.is_finite()
            && self.inland_slope >= 0.0
            && self.wave_height_m.is_finite()
            && self.wave_height_m >= 0.0
            && self.period_s.is_finite()
            && self.period_s >= 0.0
            && self.beach_slope.is_finite()
            && self.beach_slope >= 0.0
            && self.tau_s.is_finite()
            && self.tau_s > 0.0
    }
}

/// Current water reach and the clock of the last wetting, one texel each.
///
/// `reach` is the water's present coverage in `0..=1`, not the colour the
/// shader should use. `wetness` is that reach while the texel is wet, and an
/// exponential dry-down afterwards. `last_wet_s` is [`f32::NEG_INFINITY`] when
/// the texel has never been wet.
#[derive(Clone, Debug, PartialEq, Resource)]
pub struct WetnessMask {
    /// World X of texel `(0, 0)`'s minimum corner.
    pub origin_x: f32,
    /// World Z of texel `(0, 0)`'s minimum corner.
    pub origin_z: f32,
    /// Texel size, in metres.
    pub cell_m: f32,
    /// Columns.
    pub width: u32,
    /// Rows.
    pub depth: u32,
    /// Present water reach, row-major, length `width * depth`.
    pub reach: Vec<f32>,
    /// Displayed wetness, same layout as [`Self::reach`].
    pub wetness: Vec<f32>,
    /// Simulation time of the last positive reach, or [`f32::NEG_INFINITY`].
    pub last_wet_s: Vec<f32>,
    /// Who last replaced `reach`.
    pub writer: WetnessWriter,
    /// Generation of the swash stamp already copied. `None` until the first stamp.
    pub applied_generation: Option<u64>,
    /// Drying time constant, in seconds.
    pub tau_s: f32,
    /// Simulation time of the last [`step_wetness`], in seconds.
    pub time_s: f32,
}

impl Default for WetnessMask {
    fn default() -> Self {
        Self::beach()
    }
}

impl WetnessMask {
    /// The 8 m by 4 m beach at the origin: 32 by 16 cells of 0.25 m, dry, shore-owned.
    #[must_use]
    pub fn beach() -> Self {
        let n = (DEFAULT_WIDTH as usize) * (DEFAULT_DEPTH as usize);
        Self {
            origin_x: 0.0,
            origin_z: 0.0,
            cell_m: DEFAULT_CELL_M,
            width: DEFAULT_WIDTH,
            depth: DEFAULT_DEPTH,
            reach: vec![0.0; n],
            wetness: vec![0.0; n],
            last_wet_s: vec![f32::NEG_INFINITY; n],
            writer: WetnessWriter::Shore,
            applied_generation: None,
            tau_s: DEFAULT_TAU_S,
            time_s: 0.0,
        }
    }

    /// An empty dry mask.
    ///
    /// # Errors
    ///
    /// [`SandWetError::Size`] when a side is `0` or above [`MAX_MASK_SIDE`].
    /// [`SandWetError::BadParams`] when `cell_m` or `tau_s` is non-finite or not positive.
    pub fn try_new(
        origin_x: f32,
        origin_z: f32,
        cell_m: f32,
        width: u32,
        depth: u32,
        tau_s: f32,
    ) -> Result<Self, SandWetError> {
        if !(origin_x.is_finite() && origin_z.is_finite() && cell_m.is_finite() && tau_s.is_finite())
            || cell_m <= 0.0
            || tau_s <= 0.0
        {
            return Err(SandWetError::BadParams);
        }
        let n = mask_len(width, depth)?;
        Ok(Self {
            origin_x,
            origin_z,
            cell_m,
            width,
            depth,
            reach: vec![0.0; n],
            wetness: vec![0.0; n],
            last_wet_s: vec![f32::NEG_INFINITY; n],
            writer: WetnessWriter::Shore,
            applied_generation: None,
            tau_s,
            time_s: 0.0,
        })
    }

    /// Texel count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.reach.len()
    }

    /// Whether the grid stores no texels. A mask from [`Self::try_new`] is never empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reach.is_empty()
    }

    /// Mean displayed wetness. `0` when the grid is empty.
    #[must_use]
    pub fn mean_wetness(&self) -> f32 {
        if self.wetness.is_empty() {
            return 0.0;
        }
        self.wetness.iter().copied().sum::<f32>() / self.wetness.len() as f32
    }

    /// How many texels have displayed wetness above zero.
    #[must_use]
    pub fn wet_cells(&self) -> u32 {
        self.wetness.iter().filter(|w| **w > 0.0).count() as u32
    }

    /// Displayed wetness at a world position. Nearest cell by floor; `0` outside the mask.
    #[must_use]
    pub fn sample(&self, x: f32, z: f32) -> f32 {
        let Some(index) = self.index_at(x, z) else {
            return 0.0;
        };
        self.wetness[index]
    }

    fn index_at(&self, x: f32, z: f32) -> Option<usize> {
        if self.cell_m <= 0.0 {
            return None;
        }
        let fx = (x - self.origin_x) / self.cell_m;
        let fz = (z - self.origin_z) / self.cell_m;
        if !fx.is_finite() || !fz.is_finite() {
            return None;
        }
        let i = fx.floor();
        let j = fz.floor();
        if i < 0.0 || j < 0.0 || i >= self.width as f32 || j >= self.depth as f32 {
            return None;
        }
        Some(j as usize * self.width as usize + i as usize)
    }

    fn buffers_match(&self) -> bool {
        let n = self.len();
        n > 0
            && self.wetness.len() == n
            && self.last_wet_s.len() == n
            && mask_len(self.width, self.depth).ok() == Some(n)
    }
}

/// A shoreline writer's wetness stamp. `wetness` is current reach, not a dried colour.
#[derive(Clone, Debug, PartialEq, Resource)]
pub struct SwashWetnessWrite {
    /// Identity of this stamp. A repeat of [`WetnessMask::applied_generation`] does not recopy reach.
    pub generation: u64,
    /// Reach per texel, clamped into `0..=1` on apply.
    pub wetness: Vec<f32>,
    /// Last-wet time per texel. [`f32::NEG_INFINITY`] means the writer has no time.
    /// `+∞` and NaN are rejected.
    pub last_wet_s: Vec<f32>,
}

/// Hunt run-up `R = H ξ` in metres, clamped to `0..=8`.
///
/// `L0 = 2π / k` with `k` from `wave_number` at 1000 m (`ω = 2π / period`).
/// `ξ = beach_slope / sqrt(H / L0)`. A non-positive height, period or slope
/// returns `0` (only ground at or below the still water is wet).
#[must_use]
pub fn wave_runup_m(wave_height_m: f32, period_s: f32, beach_slope: f32) -> f32 {
    if !(wave_height_m > 0.0 && period_s > 0.0 && beach_slope > 0.0) {
        return 0.0;
    }
    if !(wave_height_m.is_finite() && period_s.is_finite() && beach_slope.is_finite()) {
        return 0.0;
    }
    let k = wave_number(TAU / period_s, 1000.0);
    if k <= 0.0 || !k.is_finite() {
        return 0.0;
    }
    let l0 = TAU / k;
    let xi = beach_slope / (wave_height_m / l0).sqrt();
    (wave_height_m * xi).clamp(0.0, 8.0)
}

/// Hapke single-scattering inversion of one channel. `path == 1` returns `dry`.
///
/// `g = (1 - dry) / (1 + dry)`, `w = max(1 - g², 1e-6) ^ path`,
/// `h = sqrt(1 - w)`, result `(1 - h) / (1 + h)`.
#[must_use]
pub fn moist_channel(dry: f32, path: f32) -> f32 {
    let g = (1.0 - dry) / (1.0 + dry);
    let w = (1.0 - g * g).max(1.0e-6).powf(path);
    let h = (1.0 - w).sqrt();
    (1.0 - h) / (1.0 + h)
}

/// [`moist_channel`] on each channel. Channel order is unchanged.
#[must_use]
pub fn moist_albedo(dry: [f32; 3], path: f32) -> [f32; 3] {
    [
        moist_channel(dry[0], path),
        moist_channel(dry[1], path),
        moist_channel(dry[2], path),
    ]
}

/// Optical path from displayed wetness: `0 → 1`, `0.5 → 1.8`, `1 → 3.5`, linear on each half.
#[must_use]
pub fn moist_path(wetness: f32) -> f32 {
    let w = wetness.clamp(0.0, 1.0);
    if w <= 0.5 {
        1.0 + 0.8 * (w / 0.5)
    } else {
        1.8 + 1.7 * ((w - 0.5) / 0.5)
    }
}

/// Trochoidal ripple sample `(height, dheight/dphase)`.
///
/// `a = -mix(wind lean, wave lean, flavour) * sharp`, `q = phase + a cos(phase)`,
/// height `0.5 cos(q)`, derivative `-0.5 sin(q) (1 - a sin(phase))`.
#[must_use]
pub fn ripple_profile(phase: f32, sharp: f32, flavour: f32) -> [f32; 2] {
    let lean = WIND_LEAN + (WAVE_LEAN - WIND_LEAN) * flavour.clamp(0.0, 1.0);
    let a = -lean * sharp;
    let q = phase + a * phase.cos();
    let height = 0.5 * q.cos();
    let slope = -0.5 * q.sin() * (1.0 - a * phase.sin());
    [height, slope]
}

/// `0` above the sea, rising to `1` a short way below it.
///
/// `depth = sea_level + 0.06 - y`. At `depth <= 0` the flavour is `0`.
/// Otherwise `0.51 + 0.49 * smoothstep(0, 0.7, depth)`.
#[must_use]
pub fn ripple_flavour(y: f32, sea_level: f32) -> f32 {
    let depth = sea_level + 0.06 - y;
    if depth <= 0.0 {
        0.0
    } else {
        0.51 + 0.49 * smoothstep(0.0, 0.7, depth)
    }
}

/// Unit normal of the analytic wind/swash ripple at `(x, y, z)`.
///
/// Wind (flavour 0) travels along +X. Swash (flavour 1) travels along +Z.
/// Slopes blend by [`ripple_flavour`]. The physical slope is small, so `normal.y`
/// stays near `1`.
#[must_use]
pub fn ripple_normal(x: f32, z: f32, y: f32, sea_level: f32) -> [f32; 3] {
    let flavour = ripple_flavour(y, sea_level);
    let wind = wave_slope(x, z, [1.0, 0.0], WIND_WAVELENGTH_M, WIND_HEIGHT_M, 0.0);
    let wave = wave_slope(x, z, [0.0, 1.0], WAVE_WAVELENGTH_M, WAVE_HEIGHT_M, 1.0);
    let sx = wind[0] * (1.0 - flavour) + wave[0] * flavour;
    let sz = wind[1] * (1.0 - flavour) + wave[1] * flavour;
    normalize([-sx, 1.0, -sz])
}

/// Reach in `0..=1`: `1` at and below `water_y`, `0` at and above `water_y + runup`, linear between.
/// A zero run-up is wet only where `ground_y <= water_y`.
#[must_use]
pub fn shore_reach(ground_y: f32, water_y: f32, runup_m: f32) -> f32 {
    if ground_y <= water_y {
        1.0
    } else if runup_m <= 0.0 {
        0.0
    } else {
        let t = (ground_y - water_y) / runup_m;
        if t >= 1.0 { 0.0 } else { 1.0 - t }
    }
}

/// Displayed wetness from reach, or `exp(-age / tau)` after the water has left.
#[must_use]
pub fn display_wetness(reach: f32, last_wet_s: f32, time_s: f32, tau_s: f32) -> f32 {
    if reach > 0.0 {
        return reach.clamp(0.0, 1.0);
    }
    if last_wet_s.is_finite() && tau_s > 0.0 {
        let age = (time_s - last_wet_s).max(0.0);
        (-age / tau_s).exp().clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Advance `mask` to `time_s`.
///
/// When `swash` is present its reach replaces the shore's, but only if
/// `generation` is not the one already applied. Drying runs either way.
/// A length or finiteness problem returns before any texel changes.
///
/// # Errors
///
/// [`SandWetError::Size`] when the stamp length disagrees with the mask.
/// [`SandWetError::BadParams`] when the shore settings, the clock, or a stamp
/// sample is non-finite (`+∞` last-wet counts; [`f32::NEG_INFINITY`] does not).
pub fn step_wetness(
    mask: &mut WetnessMask,
    time_s: f32,
    shore: &ShoreWetness,
    swash: Option<&SwashWetnessWrite>,
) -> Result<(), SandWetError> {
    let _span = tracing::info_span!("sand_wet_step").entered();
    if !time_s.is_finite() || !shore.valid() || !mask.buffers_match() {
        return Err(SandWetError::BadParams);
    }
    if let Some(write) = swash {
        if write.wetness.len() != mask.len() || write.last_wet_s.len() != mask.len() {
            return Err(SandWetError::Size);
        }
        if write.wetness.iter().any(|v| !v.is_finite()) || write.last_wet_s.iter().any(|v| !last_wet_ok(*v)) {
            return Err(SandWetError::BadParams);
        }
    }

    let n = mask.len();
    if let Some(write) = swash {
        if mask.applied_generation != Some(write.generation) {
            for i in 0..n {
                let reach = write.wetness[i].clamp(0.0, 1.0);
                mask.reach[i] = reach;
                if reach > 0.0 {
                    mask.last_wet_s[i] = time_s;
                } else if write.last_wet_s[i].is_finite() {
                    mask.last_wet_s[i] = write.last_wet_s[i];
                }
            }
            mask.applied_generation = Some(write.generation);
            mask.writer = WetnessWriter::Swash;
        }
    } else {
        let runup = wave_runup_m(shore.wave_height_m, shore.period_s, shore.beach_slope);
        mask.tau_s = shore.tau_s;
        mask.writer = WetnessWriter::Shore;
        // The shore replaced reach, so a later stamp of the same generation applies again.
        mask.applied_generation = None;
        for j in 0..mask.depth {
            let z = mask.origin_z + (j as f32 + 0.5) * mask.cell_m;
            let gy = shore.ground_at_origin_y + shore.inland_slope * (z - mask.origin_z);
            let reach = shore_reach(gy, shore.water_y, runup);
            let row = j as usize * mask.width as usize;
            for i in 0..mask.width as usize {
                let index = row + i;
                mask.reach[index] = reach;
                if reach > 0.0 {
                    mask.last_wet_s[index] = time_s;
                }
            }
        }
    }

    let tau = mask.tau_s;
    for i in 0..n {
        mask.wetness[i] = display_wetness(mask.reach[i], mask.last_wet_s[i], time_s, tau);
    }
    mask.time_s = time_s;
    Ok(())
}

/// Shaded sand: moist coral albedo and the physical ripple normal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadeSample {
    /// Linear albedo.
    pub albedo: [f32; 3],
    /// Unit normal. For sand this is the ripple normal; for rock it is +Y.
    pub normal: [f32; 3],
    /// Displayed wetness used for the albedo.
    pub wetness: f32,
}

/// Coral sand at `(x, y, z)` with the given displayed wetness. `water_y` is the sea the ripple flavour reads.
#[must_use]
pub fn shade_sand(x: f32, y: f32, z: f32, wetness: f32, water_y: f32) -> ShadeSample {
    let wetness = wetness.clamp(0.0, 1.0);
    ShadeSample {
        albedo: moist_albedo(CORAL_DRY, moist_path(wetness)),
        normal: ripple_normal(x, z, y, water_y),
        wetness,
    }
}

/// Dry rock soaked toward [`ROCK_BLACK`], with [`ROCK_GREEN`] in the waterline band.
///
/// `band = (1 - smoothstep(0, ROCK_BAND_M, |y - water_y|)) * wetness`.
/// The result is `mix(mix(dry, black, wetness), green, band)`.
#[must_use]
pub fn rock_waterline(dry: [f32; 3], wetness: f32, y: f32, water_y: f32) -> [f32; 3] {
    let w = wetness.clamp(0.0, 1.0);
    let soaked = lerp3(dry, ROCK_BLACK, w);
    let band = (1.0 - smoothstep(0.0, ROCK_BAND_M, (y - water_y).abs())) * w;
    lerp3(soaked, ROCK_GREEN, band)
}

/// Rock shade from the same wetness the sand uses. The normal is world +Y.
#[must_use]
pub fn shade_rock(y: f32, wetness: f32, water_y: f32) -> ShadeSample {
    let wetness = wetness.clamp(0.0, 1.0);
    ShadeSample {
        albedo: rock_waterline(ROCK_DRY, wetness, y, water_y),
        normal: [0.0, 1.0, 0.0],
        wetness,
    }
}

/// One footprint decal in world space, darker on wet sand.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FootprintDecal {
    /// Centre, in metres.
    pub center: [f32; 3],
    /// Half extent along local U, in metres.
    pub half_u: f32,
    /// Half extent along local V, in metres.
    pub half_v: f32,
    /// Half extent along the surface normal, in metres.
    pub half_depth: f32,
    /// Yaw about world +Y, in radians.
    pub yaw: f32,
    /// Linear albedo after the wet darkening.
    pub albedo: [f32; 3],
    /// Displayed wetness the darkening used.
    pub wetness: f32,
    /// World decal-grid column, `floor(x / DECAL_CELL_M)`.
    pub cell_x: i32,
    /// World decal-grid row, `floor(z / DECAL_CELL_M)`.
    pub cell_z: i32,
}

/// A print at `(x, y, z)`. The albedo is moist sand times `PRINT_DARKEN * (1 - PRINT_WET_EXTRA * wetness)`.
///
/// A non-finite coordinate yields cell `(0, 0)` and a dry print.
#[must_use]
pub fn footprint_at(x: f32, y: f32, z: f32, yaw: f32, wetness: f32) -> FootprintDecal {
    let finite = x.is_finite() && y.is_finite() && z.is_finite() && yaw.is_finite() && wetness.is_finite();
    let (x, y, z, yaw, wetness) = if finite {
        (x, y, z, yaw, wetness.clamp(0.0, 1.0))
    } else {
        (0.0, 0.0, 0.0, 0.0, 0.0)
    };
    let sand = moist_albedo(CORAL_DRY, moist_path(wetness));
    let dark = PRINT_DARKEN * (1.0 - PRINT_WET_EXTRA * wetness);
    FootprintDecal {
        center: [x, y, z],
        half_u: FOOTPRINT_HALF_U_M,
        half_v: FOOTPRINT_HALF_V_M,
        half_depth: FOOTPRINT_HALF_DEPTH_M,
        yaw,
        albedo: [sand[0] * dark, sand[1] * dark, sand[2] * dark],
        wetness,
        cell_x: decal_cell(x),
        cell_z: decal_cell(z),
    }
}

/// Which proof image to raster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProofKind {
    /// Dry coral with the display-gain ripple.
    DryBeach,
    /// Dark band below the swash line and dry sand above it.
    WetBand,
    /// A dry print beside a wet print.
    Footprints,
    /// Green waterline, black soak below, dry rock above.
    RockWaterline,
}

impl ProofKind {
    /// File stem: `dry-beach`, `wet-band`, `footprints`, `rock-waterline`.
    #[must_use]
    pub fn file_stem(self) -> &'static str {
        match self {
            Self::DryBeach => "dry-beach",
            Self::WetBand => "wet-band",
            Self::Footprints => "footprints",
            Self::RockWaterline => "rock-waterline",
        }
    }

    /// All four images, in report order.
    #[must_use]
    pub fn all() -> [Self; 4] {
        [
            Self::DryBeach,
            Self::WetBand,
            Self::Footprints,
            Self::RockWaterline,
        ]
    }
}

/// Packed GPU inputs for one proof texel: `x, z, y, wetness, water_y, kind` (`kind` is `0` sand, `1` rock).
#[must_use]
pub fn proof_texel_inputs(kind: ProofKind, px: u32, py: u32) -> [f32; 6] {
    proof_texel(kind, px, py).inputs
}

/// Linear albedo of one proof texel before display encoding.
#[must_use]
pub fn proof_texel_albedo(kind: ProofKind, px: u32, py: u32) -> [f32; 3] {
    proof_texel(kind, px, py).albedo
}

/// `PROOF_W` by `PROOF_H` RGBA8, linear, opaque.
#[must_use]
pub fn proof_rgba(kind: ProofKind) -> (u32, u32, Vec<u8>) {
    let mut rgba = vec![0u8; (PROOF_W as usize) * (PROOF_H as usize) * 4];
    for py in 0..PROOF_H {
        for px in 0..PROOF_W {
            let texel = proof_texel(kind, px, py);
            let rgb = encode_proof(kind, texel.albedo, texel.normal);
            let i = ((py * PROOF_W + px) * 4) as usize;
            rgba[i] = rgb[0];
            rgba[i + 1] = rgb[1];
            rgba[i + 2] = rgb[2];
            rgba[i + 3] = 255;
        }
    }
    (PROOF_W, PROOF_H, rgba)
}

/// Write RGBA8 atomically (`*.part` then rename). The part file is removed if the write fails.
///
/// # Errors
///
/// [`SandWetError::Size`] when `rgba` is not `width * height * 4` bytes.
/// [`SandWetError::Io`] when creating, writing or renaming the file fails.
pub fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), SandWetError> {
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if expected == 0 || rgba.len() != expected {
        return Err(SandWetError::Size);
    }
    let part = path.with_extension("part");
    let written = (|| -> Result<(), SandWetError> {
        let file = std::fs::File::create(&part).map_err(|err| SandWetError::Io(err.to_string()))?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|err| SandWetError::Io(err.to_string()))?;
        writer
            .write_image_data(rgba)
            .map_err(|err| SandWetError::Io(err.to_string()))?;
        writer.finish().map_err(|err| SandWetError::Io(err.to_string()))?;
        Ok(())
    })();
    if let Err(err) = written {
        let _ = std::fs::remove_file(&part);
        return Err(err);
    }
    std::fs::rename(&part, path).map_err(|err| {
        let _ = std::fs::remove_file(&part);
        SandWetError::Io(err.to_string())
    })
}

struct Texel {
    albedo: [f32; 3],
    normal: [f32; 3],
    inputs: [f32; 6],
}

fn proof_texel(kind: ProofKind, px: u32, py: u32) -> Texel {
    let px = px.min(PROOF_W - 1);
    let py = py.min(PROOF_H - 1);
    match kind {
        ProofKind::DryBeach => {
            let (x, z) = proof_xz(px, py);
            let y = PROOF_INLAND_SLOPE * z;
            let sample = shade_sand(x, y, z, 0.0, 0.0);
            Texel {
                albedo: sample.albedo,
                normal: sample.normal,
                inputs: [x, z, y, 0.0, 0.0, 0.0],
            }
        }
        ProofKind::WetBand => {
            let (x, z) = proof_xz(px, py);
            let y = PROOF_INLAND_SLOPE * z;
            let runup = wave_runup_m(PROOF_WAVE_HEIGHT_M, PROOF_PERIOD_S, PROOF_BEACH_SLOPE);
            let reach = shore_reach(y, 0.0, runup);
            let sample = shade_sand(x, y, z, reach, 0.0);
            Texel {
                albedo: sample.albedo,
                normal: sample.normal,
                inputs: [x, z, y, reach, 0.0, 0.0],
            }
        }
        ProofKind::Footprints => {
            let (x, z) = proof_xz(px, py);
            let wetness = if x < PROOF_LENGTH_M * 0.5 { 0.0 } else { 1.0 };
            let sample = shade_sand(x, 0.0, z, wetness, 0.0);
            let center_x = if x < PROOF_LENGTH_M * 0.5 { 1.0 } else { 3.0 };
            let dx = (x - center_x) / FOOTPRINT_HALF_U_M;
            let dz = (z - 2.0) / FOOTPRINT_HALF_V_M;
            let albedo = if dx * dx + dz * dz <= 1.0 {
                footprint_at(x, 0.0, z, 0.0, wetness).albedo
            } else {
                sample.albedo
            };
            Texel {
                albedo,
                normal: [0.0, 1.0, 0.0],
                inputs: [x, z, 0.0, wetness, 0.0, 0.0],
            }
        }
        ProofKind::RockWaterline => {
            let y = proof_rock_y(py);
            let wetness = if y <= 0.0 {
                1.0
            } else if y >= 0.05 {
                0.0
            } else {
                1.0 - y / 0.05
            };
            let sample = shade_rock(y, wetness, 0.0);
            Texel {
                albedo: sample.albedo,
                normal: sample.normal,
                inputs: [0.0, 0.0, y, wetness, 0.0, 1.0],
            }
        }
    }
}

fn proof_xz(px: u32, py: u32) -> (f32, f32) {
    let x = (px as f32 + 0.5) / PROOF_W as f32 * PROOF_LENGTH_M;
    let z = (py as f32 + 0.5) / PROOF_H as f32 * PROOF_LENGTH_M;
    (x, z)
}

fn proof_rock_y(py: u32) -> f32 {
    1.5 - (py as f32 + 0.5) / PROOF_H as f32 * 4.0
}

fn encode_proof(kind: ProofKind, albedo: [f32; 3], normal: [f32; 3]) -> [u8; 3] {
    let gain = match kind {
        ProofKind::DryBeach | ProofKind::WetBand => {
            (1.0 + (normal[1] - 1.0) * PROOF_NORMAL_GAIN).clamp(0.5, 1.15)
        }
        ProofKind::Footprints | ProofKind::RockWaterline => 1.0,
    };
    [
        byte(albedo[0] * gain),
        byte(albedo[1] * gain),
        byte(albedo[2] * gain),
    ]
}

fn byte(c: f32) -> u8 {
    (c.clamp(0.0, 1.0) * 255.0) as u8
}

fn mask_len(width: u32, depth: u32) -> Result<usize, SandWetError> {
    if width == 0 || depth == 0 || width > MAX_MASK_SIDE || depth > MAX_MASK_SIDE {
        return Err(SandWetError::Size);
    }
    let n = (width as usize)
        .checked_mul(depth as usize)
        .ok_or(SandWetError::Size)?;
    if n > (MAX_MASK_SIDE as usize) * (MAX_MASK_SIDE as usize) {
        return Err(SandWetError::Size);
    }
    Ok(n)
}

fn last_wet_ok(value: f32) -> bool {
    value.is_finite() || value == f32::NEG_INFINITY
}

fn wave_slope(x: f32, z: f32, dir: [f32; 2], wavelength: f32, height: f32, flavour: f32) -> [f32; 2] {
    let k = TAU / wavelength;
    let phase = k * (x * dir[0] + z * dir[1]);
    let dh = ripple_profile(phase, 1.0, flavour)[1];
    let scale = height * dh * k;
    [scale * dir[0], scale * dir[1]]
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 0.0 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0, 1.0, 0.0]
    }
}

fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn decal_cell(p: f32) -> i32 {
    let q = p / DECAL_CELL_M;
    if !q.is_finite() || q.abs() > 1.0e6 {
        0
    } else {
        q.floor() as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `sand_wet.wgsl` binds bare arrays only: it has no contract row, and the check reports a
    /// struct bound without one.
    #[test]
    fn shader_contract_has_no_bound_struct_without_a_row() {
        let module = naga::front::wgsl::parse_str(SAND_WET_WGSL).expect("sand_wet.wgsl parses");
        let rows: Vec<_> = crate::shader_contract_rows()
            .into_iter()
            .filter(|row| row.shader == "sand_wet.wgsl")
            .collect();
        let report = regia_render::shader_contract::run_contract_ratchet(
            &[regia_render::shader_contract::ContractInput {
                file: "sand_wet.wgsl",
                module: &module,
            }],
            &rows,
            &[],
        );
        assert!(report.ok(), "{:?}", report.problems());
        assert_eq!(report.covered, 0);
    }

    fn ok<T, E: core::fmt::Debug>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("{err:?}"),
        }
    }

    fn some<T>(value: Option<T>) -> T {
        match value {
            Some(value) => value,
            None => panic!("missing value"),
        }
    }

    #[test]
    fn path_one_recovers_coral_and_a_long_path_darkens_it() {
        let back = moist_albedo(CORAL_DRY, 1.0);
        for (got, want) in back.iter().zip(CORAL_DRY) {
            assert!((got - want).abs() < 1.0e-4, "{got} vs {want}");
        }
        let saturated = moist_albedo(CORAL_DRY, 3.5);
        let ratio = saturated[0] / CORAL_DRY[0];
        assert!(ratio > 0.45 && ratio < 0.75, "{ratio}");
        assert!(saturated[0] < CORAL_DRY[0] && saturated[1] < CORAL_DRY[1]);
        assert!(saturated[0] > saturated[2], "red stays above blue");
        assert!((WIND_WAVELENGTH_M - 0.08).abs() < 1.0e-6);
        assert!((WAVE_WAVELENGTH_M - 0.28).abs() < 1.0e-6);
    }

    #[test]
    fn the_ripple_profile_is_periodic_and_the_normal_is_unit_length() {
        let a = ripple_profile(0.4, 1.0, 0.3);
        let b = ripple_profile(0.4 + TAU, 1.0, 0.3);
        assert!((a[0] - b[0]).abs() < 1.0e-5);
        assert!((a[1] - b[1]).abs() < 1.0e-5);
        assert_eq!(ripple_flavour(1.0, 0.0), 0.0);
        assert!(ripple_flavour(-1.0, 0.0) > 0.5);
        let n = ripple_normal(0.3, 1.2, 2.0, 0.0);
        let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        assert!((len - 1.0).abs() < 1.0e-5, "{n:?}");
    }

    #[test]
    fn hunt_runup_is_about_0_62_m_and_zero_when_a_term_is_zero() {
        let runup = wave_runup_m(0.6, 8.0, 0.08);
        assert!((runup - 0.62).abs() < 0.05, "{runup}");
        assert_eq!(wave_runup_m(0.0, 8.0, 0.08), 0.0);
        assert_eq!(wave_runup_m(0.6, 0.0, 0.08), 0.0);
        assert_eq!(wave_runup_m(0.6, 8.0, 0.0), 0.0);
    }

    #[test]
    fn the_shore_mask_is_wet_below_the_water_partial_in_the_runup_and_dry_above_it() {
        // Inland slope follows +Z, so the four samples are one column of depth.
        let mut mask = ok(WetnessMask::try_new(0.0, 0.0, 1.0, 1, 4, 120.0));
        let shore = ShoreWetness {
            ground_at_origin_y: -2.0,
            inland_slope: 1.0,
            ..ShoreWetness::default()
        };
        ok(step_wetness(&mut mask, 0.0, &shore, None));
        assert_eq!(mask.writer, WetnessWriter::Shore);
        assert!(
            (mask.wetness[0] - 1.0).abs() < 1.0e-5,
            "below water {}",
            mask.wetness[0]
        );
        assert!(
            mask.wetness[2] > 0.05 && mask.wetness[2] < 0.95,
            "run-up {}",
            mask.wetness[2]
        );
        assert_eq!(mask.wetness[3], 0.0, "above the swash line");
        assert_eq!(mask.sample(-1.0, 0.5), 0.0, "outside the mask is dry");
    }

    #[test]
    fn a_swash_stamp_dries_exponentially_and_a_size_mismatch_changes_nothing() {
        let mut mask = ok(WetnessMask::try_new(0.0, 0.0, 1.0, 2, 1, 120.0));
        let shore = ShoreWetness {
            ground_at_origin_y: -1.0,
            inland_slope: 0.0,
            ..ShoreWetness::default()
        };
        let stamp = SwashWetnessWrite {
            generation: 1,
            wetness: vec![0.0, 0.0],
            last_wet_s: vec![-1.0e6, -1.0e6],
        };
        ok(step_wetness(&mut mask, 10.0, &shore, Some(&stamp)));
        assert_eq!(mask.writer, WetnessWriter::Swash);
        assert!(mask.wetness[0] < 1.0e-3, "an old last-wet time is already dry");
        let reach = mask.reach.clone();
        ok(step_wetness(&mut mask, 11.0, &shore, Some(&stamp)));
        assert_eq!(mask.reach, reach, "an unchanged generation does not recopy reach");
        assert!(
            mask.wetness[0] < 1.0e-3,
            "the shore does not refill while the stamp stands"
        );

        let dry = SwashWetnessWrite {
            generation: 2,
            wetness: vec![0.0, 0.0],
            last_wet_s: vec![0.0, 0.0],
        };
        ok(step_wetness(&mut mask, 0.0, &shore, Some(&dry)));
        let tau = mask.tau_s;
        ok(step_wetness(&mut mask, tau, &shore, Some(&dry)));
        let expect = (-1.0f32).exp();
        let rel = (mask.wetness[0] - expect).abs() / expect;
        assert!(rel < 1.0e-4, "{} vs {expect}", mask.wetness[0]);

        let before = mask.reach.clone();
        let bad = SwashWetnessWrite {
            generation: 9,
            wetness: vec![1.0],
            last_wet_s: vec![0.0],
        };
        assert_eq!(
            step_wetness(&mut mask, 1.0, &shore, Some(&bad)),
            Err(SandWetError::Size)
        );
        assert_eq!(mask.reach, before);
        assert_eq!(mask.applied_generation, Some(2));

        ok(step_wetness(&mut mask, 1.0, &shore, None));
        assert_eq!(mask.writer, WetnessWriter::Shore);
        assert!(
            (mask.wetness[0] - 1.0).abs() < 1.0e-5,
            "without the stamp the shore wets the cell"
        );
    }

    #[test]
    fn rock_is_green_on_the_line_black_below_and_unchanged_when_dry() {
        assert_eq!(rock_waterline(ROCK_DRY, 1.0, 0.0, 0.0), ROCK_GREEN);
        let black = rock_waterline(ROCK_DRY, 1.0, -2.0, 0.0);
        for (got, want) in black.iter().zip(ROCK_BLACK) {
            assert!((got - want).abs() < 1.0e-5, "{got} vs {want}");
        }
        assert_eq!(rock_waterline(ROCK_DRY, 0.0, 2.0, 0.0), ROCK_DRY);
    }

    #[test]
    fn a_footprint_is_darker_when_wet_and_stays_inside_one_decal_cell() {
        let dry = footprint_at(1.0, 0.0, 1.0, 0.0, 0.0);
        let wet = footprint_at(1.0, 0.0, 1.0, 0.0, 1.0);
        let dry_sum: f32 = dry.albedo.into_iter().sum();
        let wet_sum: f32 = wet.albedo.into_iter().sum();
        assert!(wet_sum < dry_sum);
        let sand: f32 = shade_sand(1.0, 0.0, 1.0, 1.0, 0.0).albedo.into_iter().sum();
        assert!(wet_sum < sand, "the print is darker than the wet sand under it");
        assert_eq!((dry.cell_x, dry.cell_z), (0, 0));
        let reach = (dry.half_u * dry.half_u + dry.half_v * dry.half_v).sqrt();
        assert!(1.0 - reach > 0.0 && 1.0 + reach < DECAL_CELL_M);
    }

    #[test]
    fn proof_images_show_ripples_a_wet_band_prints_and_the_rock_line() {
        let dry = proof_rgba(ProofKind::DryBeach).2;
        let (min_r, max_r) = row_red_span(&dry, 8);
        assert!(max_r - min_r >= 2, "dry ripples read in 8-bit ({min_r}..{max_r})");

        let wet = proof_rgba(ProofKind::WetBand).2;
        let seaward = row_mean(&wet, 0);
        let inland = row_mean(&wet, PROOF_H - 1);
        assert!(seaward + 15.0 < inland, "wet band {seaward} vs dry {inland}");

        let prints = proof_rgba(ProofKind::Footprints).2;
        let left = pixel_sum(&prints, pixel_of(1.0, 2.0));
        let left_sand = pixel_sum(&prints, pixel_of(1.5, 2.0));
        let right = pixel_sum(&prints, pixel_of(3.0, 2.0));
        let right_sand = pixel_sum(&prints, pixel_of(3.5, 2.0));
        assert!(left < left_sand, "dry print {left} vs sand {left_sand}");
        assert!(right < right_sand, "wet print {right} vs sand {right_sand}");
        assert!(right < left, "wet print {right} vs dry print {left}");

        let rock = proof_rgba(ProofKind::RockWaterline).2;
        let line = rock_row_at_or_below(0.0);
        let soaked = rock_row_nearest(-2.2);
        let above = 0u32;
        let g = rock_pixel(&rock, PROOF_W / 2, line);
        assert!(g[1] > g[0] && g[1] > g[2], "waterline {g:?}");
        let black = rock_pixel(&rock, PROOF_W / 2, soaked);
        assert!(
            black[0] < 20 && black[1] < 20 && black[2] < 20,
            "soaked {black:?}"
        );
        let dry_rock = rock_pixel(&rock, PROOF_W / 2, above);
        assert!(dry_rock[0] > black[0] + 20, "dry rock {dry_rock:?}");
    }

    #[test]
    fn a_proof_png_roundtrips() {
        let dir = regia_test_utils::temp::unique_temp_dir("sand-wet");
        let (w, h, rgba) = proof_rgba(ProofKind::WetBand);
        let path = dir.join("wet-band.png");
        ok(write_png(&path, w, h, &rgba));
        let file = ok(std::fs::File::open(&path));
        let decoder = png::Decoder::new(std::io::BufReader::new(file));
        let mut reader = ok(decoder.read_info());
        let mut buf = vec![0u8; some(reader.output_buffer_size())];
        let info = ok(reader.next_frame(&mut buf));
        assert_eq!((info.width, info.height), (w, h));
        assert_eq!(&buf[..rgba.len()], rgba.as_slice());
    }

    #[test]
    fn the_shoreline_shader_parses_and_names_its_source() {
        assert!(SAND_WET_WGSL.to_lowercase().contains("ported from"));
        assert!(SAND_WET_WGSL.contains("https://github.com/Zicore/swash"));
        assert!(SAND_WET_WGSL.contains("0.08"));
        assert!(SAND_WET_WGSL.contains("0.28"));
        let module = ok(naga::front::wgsl::parse_str(SAND_WET_WGSL));
        ok(naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::default(),
        )
        .validate(&module));
    }

    fn row_red_span(rgba: &[u8], row: u32) -> (u8, u8) {
        let mut min_r = 255u8;
        let mut max_r = 0u8;
        for x in 0..PROOF_W {
            let red = rgba[((row * PROOF_W + x) * 4) as usize];
            min_r = min_r.min(red);
            max_r = max_r.max(red);
        }
        (min_r, max_r)
    }

    fn row_mean(rgba: &[u8], row: u32) -> f32 {
        let mut sum = 0u32;
        for x in 0..PROOF_W {
            let i = ((row * PROOF_W + x) * 4) as usize;
            sum += u32::from(rgba[i]) + u32::from(rgba[i + 1]) + u32::from(rgba[i + 2]);
        }
        sum as f32 / PROOF_W as f32
    }

    fn pixel_of(x: f32, z: f32) -> (u32, u32) {
        let px = (x / PROOF_LENGTH_M * PROOF_W as f32 - 0.5)
            .round()
            .clamp(0.0, (PROOF_W - 1) as f32) as u32;
        let py = (z / PROOF_LENGTH_M * PROOF_H as f32 - 0.5)
            .round()
            .clamp(0.0, (PROOF_H - 1) as f32) as u32;
        (px, py)
    }

    fn pixel_sum(rgba: &[u8], at: (u32, u32)) -> u32 {
        let i = ((at.1 * PROOF_W + at.0) * 4) as usize;
        u32::from(rgba[i]) + u32::from(rgba[i + 1]) + u32::from(rgba[i + 2])
    }

    fn rock_pixel(rgba: &[u8], x: u32, y: u32) -> [u8; 3] {
        let i = ((y * PROOF_W + x) * 4) as usize;
        [rgba[i], rgba[i + 1], rgba[i + 2]]
    }

    fn rock_row_nearest(y: f32) -> u32 {
        let mut best = 0u32;
        let mut best_d = f32::MAX;
        for row in 0..PROOF_H {
            let d = (proof_rock_y(row) - y).abs();
            if d < best_d {
                best = row;
                best_d = d;
            }
        }
        best
    }

    /// The row at or below `y`. A tie on the waterline stays on the wet side, where the band is green.
    fn rock_row_at_or_below(y: f32) -> u32 {
        let mut best = PROOF_H - 1;
        let mut best_d = f32::MAX;
        for row in 0..PROOF_H {
            let ry = proof_rock_y(row);
            if ry > y {
                continue;
            }
            let d = y - ry;
            if d < best_d {
                best = row;
                best_d = d;
            }
        }
        best
    }
}
