// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/Zicore/swash, commit 339d120), MIT licence.
// Copyright (c) 2026 Zicore
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Integer-millimeter sand slump (ADR-16530).
//!
//! After a dig, live sand cells relax toward the angle of repose. The slide kernel is the open-sand
//! path of the Swash cohesion law: one truncated flux per axis edge, Jacobi updates, mass conserved
//! by equal-and-opposite transfers. Dry, damp, and soaked repose tangents are parameters. A wetness
//! mask, when its dimensions match the height buffer, supplies per-cell moisture; otherwise every
//! cell uses the uniform moisture parameter. The edit path uses only integer arithmetic.

use regia_app::prelude::*;
use thiserror::Error;

/// Q16 scale: `65_536` represents a tangent of `1.0`.
pub const Q16_ONE: u32 = 65_536;

/// Unit weight of damp sand, N/m³, from the ported cohesion law.
pub const GAMMA_N_PER_M3: f32 = 16_900.0;

/// Default dry repose tangent (`tan 34°`).
pub const DEFAULT_DRY_REPOSE_TAN: f32 = 0.675;

/// Default damp repose tangent (about 42°).
pub const DEFAULT_WET_REPOSE_TAN: f32 = 0.900;

/// Default soaked repose tangent (half of the dry tangent).
pub const DEFAULT_SOAKED_REPOSE_TAN: f32 = 0.3375;

/// Moisture at which the repose tangent reaches the damp value.
pub const DEFAULT_WET_AT: f32 = 0.20;

/// Moisture at which the repose tangent reaches the soaked value.
pub const DEFAULT_SOAKED_AT: f32 = 0.84;

/// Share of the excess slope removed on each Jacobi pass.
pub const DEFAULT_RATE: f32 = 0.20;

/// Jacobi passes used when a host does not set a count.
pub const DEFAULT_ITERATIONS: u32 = 48;

/// Largest accepted Jacobi pass count.
pub const MAX_SLUMP_ITERATIONS: u32 = 64;

/// Moisture scale: `1000` represents saturated (`1.0`).
pub const MOISTURE_MILLI_MAX: u16 = 1000;

/// Largest wetness mask, in samples (`1024 * 1024`).
pub const MAX_WETNESS_SAMPLES: usize = 1024 * 1024;

/// Host parameters for automatic slump after a dig or crater.
///
/// `enabled` defaults to `false`, so a deformation commit that never installs this resource keeps
/// the previous edit behavior. Tangents are the slope `rise / run` (not degrees).
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct SandSlumpSettings {
    /// When `true`, a commit that digs or carves and does not already queue a slump appends one.
    pub enabled: bool,
    /// Dry repose tangent (`>= 0` and `< 64`).
    pub dry_repose_tan: f32,
    /// Damp repose tangent (`>= 0` and `< 64`).
    pub wet_repose_tan: f32,
    /// Soaked repose tangent (`>= 0` and `< 64`).
    pub soaked_repose_tan: f32,
    /// Uniform moisture in `0..=1` used when no matching wetness mask is installed.
    pub moisture: f32,
    /// Moisture where the tangent reaches [`Self::wet_repose_tan`].
    pub wet_at: f32,
    /// Moisture where the tangent reaches [`Self::soaked_repose_tan`]. Must be `>= wet_at`.
    pub soaked_at: f32,
    /// Jacobi passes (`1..=MAX_SLUMP_ITERATIONS`).
    pub iterations: u32,
    /// Fraction of the excess slope moved each pass, in `0..=1`.
    pub rate: f32,
}

impl Default for SandSlumpSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_repose_tan: DEFAULT_DRY_REPOSE_TAN,
            wet_repose_tan: DEFAULT_WET_REPOSE_TAN,
            soaked_repose_tan: DEFAULT_SOAKED_REPOSE_TAN,
            moisture: 0.0,
            wet_at: DEFAULT_WET_AT,
            soaked_at: DEFAULT_SOAKED_AT,
            iterations: DEFAULT_ITERATIONS,
            rate: DEFAULT_RATE,
        }
    }
}

/// Per-cell moisture in milli-units (`0` dry, `1000` saturated).
///
/// This is the seam a wetness producer fills. A mask whose `width` and `height` differ from the
/// terrain grid is ignored at apply time and the uniform moisture on the slump operation is used.
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct SandWetnessMask {
    /// Columns in the mask.
    pub width: u32,
    /// Rows in the mask.
    pub height: u32,
    /// Row-major moisture, length `width * height`, each value `0..=1000`.
    pub moisture_milli: Vec<u16>,
}

impl SandWetnessMask {
    /// Builds a mask. `moisture_milli.len()` must equal `width * height`, every value must be
    /// `<= 1000`, and the sample count must be `<= MAX_WETNESS_SAMPLES`.
    ///
    /// # Errors
    ///
    /// Returns [`SandParamError::Moisture`] when the buffer length, a sample, or the dimensions
    /// are out of range.
    pub fn try_new(width: u32, height: u32, moisture_milli: Vec<u16>) -> Result<Self, SandParamError> {
        let cells = u64::from(width) * u64::from(height);
        if width == 0
            || height == 0
            || cells > MAX_WETNESS_SAMPLES as u64
            || moisture_milli.len() != cells as usize
        {
            return Err(SandParamError::Moisture(format!(
                "wetness mask {width}x{height} does not match {} samples (max {MAX_WETNESS_SAMPLES})",
                moisture_milli.len()
            )));
        }
        if moisture_milli.iter().any(|m| *m > MOISTURE_MILLI_MAX) {
            return Err(SandParamError::Moisture(
                "wetness samples must be in 0..=1000".into(),
            ));
        }
        Ok(Self {
            width,
            height,
            moisture_milli,
        })
    }

    /// Whether this mask can drive a grid of `width` by `height`.
    #[must_use]
    pub fn matches_grid(&self, width: u32, height: u32) -> bool {
        self.width == width
            && self.height == height
            && self.moisture_milli.len() == (width as usize) * (height as usize)
    }
}

/// Q16 repose law used by the integer slide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SandLawQ {
    /// Dry tangent in Q16.
    pub dry_q16: u32,
    /// Damp tangent in Q16.
    pub wet_q16: u32,
    /// Soaked tangent in Q16.
    pub soaked_q16: u32,
    /// Moisture milli where the tangent is [`Self::wet_q16`].
    pub wet_at_milli: u16,
    /// Moisture milli where the tangent is [`Self::soaked_q16`].
    pub soaked_at_milli: u16,
}

/// What one relax changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SandSlumpStats {
    /// Live cells whose height differs from the input.
    pub samples_moved: u32,
    /// `sum(after) - sum(before)` of every buffer sample, in millimeters.
    ///
    /// Zero when no cell is clamped to the height limits. Clamping is the only leak.
    pub mass_error_mm: i64,
    /// Largest absolute axis-neighbor height difference between two live cells, in millimeters.
    pub max_axis_drop_mm: i32,
    /// Passes executed, including a final pass that moved nothing.
    pub iterations_run: u32,
}

/// Parameter rejected before a slump is queued.
#[derive(Clone, Debug, Error, PartialEq)]
pub enum SandParamError {
    /// A repose tangent was non-finite, negative, or `>= 64`.
    #[error("{0}")]
    Angle(String),
    /// A moisture, wetness threshold, or mask was out of range.
    #[error("{0}")]
    Moisture(String),
    /// The slide rate was non-finite or outside `0..=1`.
    #[error("sand slide rate must be finite and in 0..=1, got {0}")]
    Rate(f32),
    /// The iteration count was outside `1..=64`.
    #[error("sand slump iterations must be in 1..=64, got {0}")]
    Iterations(u32),
}

impl SandParamError {
    /// Stable agent error code (`sand_bad_angle`, `sand_bad_moisture`, `sand_bad_rate`,
    /// `sand_bad_iterations`).
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Angle(_) => "sand_bad_angle",
            Self::Moisture(_) => "sand_bad_moisture",
            Self::Rate(_) => "sand_bad_rate",
            Self::Iterations(_) => "sand_bad_iterations",
        }
    }
}

/// Inputs of one integer relax.
///
/// `live` is `0` for a pinned cell and non-zero for a cell that may exchange sand. Flux crosses an
/// edge only when both endpoints are live. `moisture_milli` is either empty (every cell uses
/// `uniform_moisture_milli`) or exactly `width * height` long.
pub struct SandRelaxRequest<'a> {
    /// Height of every cell in the buffer, millimeters, row-major. Mutated in place.
    pub heights: &'a mut [i32],
    /// Columns in `heights`.
    pub width: u32,
    /// Rows in `heights`.
    pub height: u32,
    /// Live mask, length `width * height`. Non-zero means the cell may move.
    pub live: &'a [u8],
    /// Per-cell moisture milli, or empty to use `uniform_moisture_milli`.
    pub moisture_milli: &'a [u16],
    /// Moisture milli used when `moisture_milli` is empty.
    pub uniform_moisture_milli: u16,
    /// Horizontal sample spacing, millimeters (`>= 1`).
    pub spacing_x_mm: i32,
    /// Vertical sample spacing, millimeters (`>= 1`).
    pub spacing_z_mm: i32,
    /// Repose tangents.
    pub law: SandLawQ,
    /// Slide rate in Q16 (`0..=65_536`).
    pub rate_q16: u32,
    /// Maximum Jacobi passes.
    pub iterations: u32,
    /// Lowest height a live cell may be written, millimeters.
    pub min_mm: i32,
    /// Highest height a live cell may be written, millimeters.
    pub max_mm: i32,
}

/// Hermite smoothstep. Returns `0` when `x <= edge0` and `1` when `x >= edge1`.
///
/// When `edge1 == edge0`, the result is `0` for `x < edge0` and `1` otherwise. Otherwise
/// `t = clamp((x - edge0) / (edge1 - edge0), 0, 1)` and the value is `t * t * (3 - 2 * t)`.
#[must_use]
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if edge1 == edge0 {
        return if x < edge0 { 0.0 } else { 1.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Capillary bond in `0..=1`: `smoothstep(0.03, 0.2, moisture)`.
#[must_use]
pub fn bond(moisture: f32) -> f32 {
    smoothstep(0.03, 0.2, moisture)
}

/// Apparent cohesion in pascals.
///
/// `packing` is `1 + (0.3 - 1) * min(w, 1)` when `w >= 0`, otherwise
/// `1 + (2.5 - 1) * min(-w, 1)`. The result is `1000 * bond(moisture) * packing`.
#[must_use]
pub fn cohesion(moisture: f32, w: f32) -> f32 {
    let packing = if w >= 0.0 {
        1.0 + (0.3 - 1.0) * w.min(1.0)
    } else {
        1.0 + (2.5 - 1.0) * (-w).min(1.0)
    };
    1000.0 * bond(moisture) * packing
}

/// Steepest stable bank angle in radians (Culmann).
///
/// `phi = atan(repose)`. When `c <= 1` the result is `phi`. Otherwise
/// `x = max(wall, 0) * GAMMA_N_PER_M3 / (4 * c * cos(phi))`,
/// `a = 1 + x * sin(phi)`, `b = x * cos(phi)`, and the angle is
/// `clamp(pi - asin(min(x / hypot(a, b), 1)) - atan2(b, a), phi, 1.5533)`.
#[must_use]
pub fn culmann(c: f32, wall: f32, repose: f32) -> f32 {
    let phi = repose.atan();
    if c <= 1.0 {
        return phi;
    }
    let x = (wall.max(0.0) * GAMMA_N_PER_M3) / (4.0 * c * phi.cos());
    let a = 1.0 + x * phi.sin();
    let b = x * phi.cos();
    let hyp = a.hypot(b);
    let ratio = if hyp == 0.0 { 1.0 } else { (x / hyp).min(1.0) };
    let angle = std::f32::consts::PI - ratio.asin() - b.atan2(a);
    angle.clamp(phi, 1.5533)
}

/// Steepest poured-heap tangent.
///
/// `(0.6 + 0.3 * bond(moisture)) * (1 - 0.5 * smoothstep(0.84, 0.985, moisture))`.
/// Dry loose sand is `0.6`, damp sand is `0.9`, and saturated sand is `0.45`.
#[must_use]
pub fn pour_slope(moisture: f32) -> f32 {
    (0.6 + (0.9 - 0.6) * bond(moisture)) * (1.0 - 0.5 * smoothstep(0.84, 0.985, moisture))
}

/// Converts a repose tangent to Q16 with round-ties-even.
///
/// # Errors
///
/// Returns [`SandParamError::Angle`] when `tan` is non-finite, negative, or `>= 64`.
pub fn tan_to_q16(tan: f32) -> Result<u32, SandParamError> {
    if !tan.is_finite() || tan < 0.0 || tan >= 64.0 {
        return Err(SandParamError::Angle(format!(
            "repose tangent must be finite and in 0..64, got {tan}"
        )));
    }
    Ok(q16_from_unit(tan))
}

/// Converts a slide rate in `0..=1` to Q16 with round-ties-even.
///
/// # Errors
///
/// Returns [`SandParamError::Rate`] when `rate` is non-finite or outside `0..=1`.
pub fn rate_to_q16(rate: f32) -> Result<u32, SandParamError> {
    if !rate.is_finite() || !(0.0..=1.0).contains(&rate) {
        return Err(SandParamError::Rate(rate));
    }
    Ok(q16_from_unit(rate).min(Q16_ONE))
}

/// Converts moisture in `0..=1` to milli-units with round-ties-even.
///
/// # Errors
///
/// Returns [`SandParamError::Moisture`] when `moisture` is non-finite or outside `0..=1`.
pub fn moisture_to_milli(moisture: f32) -> Result<u16, SandParamError> {
    if !moisture.is_finite() || !(0.0..=1.0).contains(&moisture) {
        return Err(SandParamError::Moisture(format!(
            "moisture must be finite and in 0..=1, got {moisture}"
        )));
    }
    let scaled = (f64::from(moisture) * 1000.0).round_ties_even();
    let milli = if scaled <= 0.0 {
        0
    } else if scaled >= f64::from(MOISTURE_MILLI_MAX) {
        MOISTURE_MILLI_MAX
    } else {
        scaled as u16
    };
    Ok(milli)
}

/// Builds the Q16 law from host settings, including the uniform moisture range check.
///
/// # Errors
///
/// Returns [`SandParamError`] when a tangent, a moisture, or the wet/soaked order is invalid.
pub fn sand_law_from_settings(settings: &SandSlumpSettings) -> Result<SandLawQ, SandParamError> {
    let dry_q16 = tan_to_q16(settings.dry_repose_tan)?;
    let wet_q16 = tan_to_q16(settings.wet_repose_tan)?;
    let soaked_q16 = tan_to_q16(settings.soaked_repose_tan)?;
    let _moisture = moisture_to_milli(settings.moisture)?;
    let wet_at_milli = moisture_to_milli(settings.wet_at)?;
    let soaked_at_milli = moisture_to_milli(settings.soaked_at)?;
    if wet_at_milli > soaked_at_milli {
        return Err(SandParamError::Moisture(format!(
            "wet_at ({}) must be <= soaked_at ({})",
            settings.wet_at, settings.soaked_at
        )));
    }
    Ok(SandLawQ {
        dry_q16,
        wet_q16,
        soaked_q16,
        wet_at_milli,
        soaked_at_milli,
    })
}

/// Repose tangent in Q16 at `moisture_milli`.
///
/// From `0` up to but not including `wet_at`, the value lerps from dry to damp. At `wet_at` it is
/// the damp tangent. From there up to but not including `soaked_at` it lerps from damp to soaked.
/// At and above `soaked_at` it is the soaked tangent. The lerp is
/// `a + (b - a) * numer / denom` in `i64`, truncating toward zero.
#[must_use]
pub fn repose_tan_q16(law: SandLawQ, moisture_milli: u16) -> u32 {
    let m = u32::from(moisture_milli.min(MOISTURE_MILLI_MAX));
    let wet_at = u32::from(law.wet_at_milli);
    let soaked_at = u32::from(law.soaked_at_milli);
    if m >= soaked_at {
        return law.soaked_q16;
    }
    if m >= wet_at {
        let span = soaked_at.saturating_sub(wet_at);
        if span == 0 {
            return law.soaked_q16;
        }
        return lerp_q16(law.wet_q16, law.soaked_q16, m - wet_at, span);
    }
    if wet_at == 0 {
        return law.wet_q16;
    }
    lerp_q16(law.dry_q16, law.wet_q16, m, wet_at)
}

/// Critical drop in millimeters across one sample: `tan_q16 * spacing_mm / 65_536`.
#[must_use]
pub fn crit_drop_mm(tan_q16: u32, spacing_mm: i32) -> i32 {
    let spacing = i64::from(spacing_mm.max(1));
    let drop = i64::from(tan_q16).saturating_mul(spacing) / i64::from(Q16_ONE);
    i32::try_from(drop.clamp(0, i64::from(i32::MAX))).unwrap_or(i32::MAX)
}

/// Cover radius around one brush: `radius + depth * 65_536 / tan + 2 * cell`.
///
/// `tan` is the smallest positive tangent among dry, damp, and soaked (the longest runout). When
/// every tangent is `0`, the runout is `depth * 8 + 2 * cell`.
#[must_use]
pub fn expanded_radius_mm(brush_radius_mm: i32, depth_mm: i32, cell_mm: i32, law: SandLawQ) -> i32 {
    let cell = i64::from(cell_mm.max(1));
    let depth = i64::from(depth_mm.max(0));
    let tan = smallest_positive_tan(law);
    let extra = if tan == 0 {
        depth.saturating_mul(8).saturating_add(cell.saturating_mul(2))
    } else {
        depth.saturating_mul(i64::from(Q16_ONE)) / i64::from(tan) + cell.saturating_mul(2)
    };
    let radius = i64::from(brush_radius_mm.max(0)).saturating_add(extra);
    i32::try_from(radius.clamp(1, i64::from(i32::MAX))).unwrap_or(i32::MAX)
}

/// Smallest circle that contains every `(center_mm, radius_mm)` disc.
///
/// The center is the integer midpoint of the discs' axis-aligned bounds. The radius is
/// `isqrt(hx^2 + hz^2)` of the half-extents from that center. Returns `None` when `circles` is empty.
#[must_use]
pub fn bounding_cover(circles: &[([i32; 2], i32)]) -> Option<([i32; 2], i32)> {
    if circles.is_empty() {
        return None;
    }
    let mut min_x = i64::MAX;
    let mut max_x = i64::MIN;
    let mut min_z = i64::MAX;
    let mut max_z = i64::MIN;
    for &(center, radius) in circles {
        let r = i64::from(radius.max(0));
        let x = i64::from(center[0]);
        let z = i64::from(center[1]);
        min_x = min_x.min(x - r);
        max_x = max_x.max(x + r);
        min_z = min_z.min(z - r);
        max_z = max_z.max(z + r);
    }
    let cx = (min_x + max_x).div_euclid(2);
    let cz = (min_z + max_z).div_euclid(2);
    let hx = (max_x - cx).max(cx - min_x).max(0);
    let hz = (max_z - cz).max(cz - min_z).max(0);
    let r2 = (hx as u128)
        .saturating_mul(hx as u128)
        .saturating_add((hz as u128).saturating_mul(hz as u128));
    let radius = isqrt_u128(r2).min(i64::from(i32::MAX) as u128) as i32;
    let cx = i32::try_from(cx.clamp(i64::from(i32::MIN), i64::from(i32::MAX))).unwrap_or(0);
    let cz = i32::try_from(cz.clamp(i64::from(i32::MIN), i64::from(i32::MAX))).unwrap_or(0);
    Some(([cx, cz], radius.max(1)))
}

/// Largest `|hi - hj|` on an axis edge whose endpoints are both live.
#[must_use]
pub fn max_live_axis_drop(heights: &[i32], width: u32, height: u32, live: &[u8]) -> i32 {
    let n = (width as usize).saturating_mul(height as usize);
    if heights.len() < n || live.len() < n || width < 2 || height < 2 {
        return 0;
    }
    let mut max_drop = 0i32;
    for r in 0..height {
        for c in 0..width - 1 {
            let i = (r * width + c) as usize;
            if live[i] == 0 || live[i + 1] == 0 {
                continue;
            }
            max_drop =
                max_drop.max((i64::from(heights[i]) - i64::from(heights[i + 1])).unsigned_abs() as i32);
        }
    }
    for r in 0..height - 1 {
        for c in 0..width {
            let i = (r * width + c) as usize;
            let j = i + width as usize;
            if live[i] == 0 || live[j] == 0 {
                continue;
            }
            max_drop = max_drop.max((i64::from(heights[i]) - i64::from(heights[j])).unsigned_abs() as i32);
        }
    }
    max_drop
}

/// Relaxes `req.heights` toward the repose angle.
///
/// Each pass reads the current heights, computes one flux per live axis edge, then adds the fluxes.
/// For an edge between `i < j`, the flux is subtracted from `i` and added to `j`. The flux is
/// `dn * (g - crit) * rate_q16 / (g * 65_536)` with `dn = hi - hj` and `g = isqrt(dn^2 + dt^2)`,
/// truncated toward zero, or `1` mm toward the lower cell when the quotient is `0` while `g > crit`.
/// `crit` comes from the higher cell (the higher index when the heights are equal). A pass with no
/// flux stops the loop and still counts. A height or live buffer whose length disagrees with
/// `width * height`, or a non-empty moisture buffer of a different length, returns zero stats and
/// does not write.
#[must_use]
pub fn relax_height_grid(req: SandRelaxRequest<'_>) -> SandSlumpStats {
    let width = req.width;
    let height = req.height;
    let n = (width as usize).saturating_mul(height as usize);
    let buffers_ok = req.heights.len() == n && req.live.len() == n && width >= 2 && height >= 2;
    debug_assert!(buffers_ok, "sand relax buffers must match width*height");
    let moisture_ok = req.moisture_milli.is_empty() || req.moisture_milli.len() == n;
    if !buffers_ok || !moisture_ok || req.iterations == 0 {
        return SandSlumpStats::default();
    }
    let original = req.heights.to_vec();
    let sum_before = sum_mm(req.heights);
    let rate_q16 = req.rate_q16.min(Q16_ONE);
    let spacing_x = req.spacing_x_mm.max(1);
    let spacing_z = req.spacing_z_mm.max(1);
    let min_mm = req.min_mm.min(req.max_mm);
    let max_mm = req.min_mm.max(req.max_mm);
    let mut iterations_run = 0u32;
    for _ in 0..req.iterations {
        iterations_run = iterations_run.saturating_add(1);
        let mut delta = vec![0i64; n];
        let mut any = false;
        for r in 0..height {
            for c in 0..width - 1 {
                let i = (r * width + c) as usize;
                let j = i + 1;
                if req.live[i] == 0 || req.live[j] == 0 {
                    continue;
                }
                let dt = cross_x(req.heights, width, height, c, r);
                let donor = if req.heights[i] > req.heights[j] { i } else { j };
                let crit = crit_drop_mm(repose_tan_q16(req.law, moisture_at(&req, donor)), spacing_x);
                let flux = slide_flux(req.heights[i], req.heights[j], dt, crit, rate_q16);
                if flux != 0 {
                    delta[i] -= flux;
                    delta[j] += flux;
                    any = true;
                }
            }
        }
        for r in 0..height - 1 {
            for c in 0..width {
                let i = (r * width + c) as usize;
                let j = i + width as usize;
                if req.live[i] == 0 || req.live[j] == 0 {
                    continue;
                }
                let dt = cross_z(req.heights, width, height, c, r);
                let donor = if req.heights[i] > req.heights[j] { i } else { j };
                let crit = crit_drop_mm(repose_tan_q16(req.law, moisture_at(&req, donor)), spacing_z);
                let flux = slide_flux(req.heights[i], req.heights[j], dt, crit, rate_q16);
                if flux != 0 {
                    delta[i] -= flux;
                    delta[j] += flux;
                    any = true;
                }
            }
        }
        if !any {
            break;
        }
        for ((height, live_cell), delta_cell) in req.heights.iter_mut().zip(req.live.iter()).zip(delta.iter())
        {
            if *live_cell == 0 {
                continue;
            }
            let raw = i64::from(*height) + *delta_cell;
            *height = i32::try_from(raw.clamp(i64::from(min_mm), i64::from(max_mm))).unwrap_or(0);
        }
    }
    let samples_moved = req
        .heights
        .iter()
        .zip(original.iter())
        .filter(|(now, was)| now != was)
        .count() as u32;
    let sum_after = sum_mm(req.heights);
    let max_axis_drop_mm = max_live_axis_drop(req.heights, width, height, req.live);
    SandSlumpStats {
        samples_moved,
        mass_error_mm: sum_after - sum_before,
        max_axis_drop_mm,
        iterations_run,
    }
}

fn moisture_at(req: &SandRelaxRequest<'_>, index: usize) -> u16 {
    if req.moisture_milli.len() == req.heights.len() {
        req.moisture_milli[index].min(MOISTURE_MILLI_MAX)
    } else {
        req.uniform_moisture_milli.min(MOISTURE_MILLI_MAX)
    }
}

fn sum_mm(heights: &[i32]) -> i64 {
    heights.iter().fold(0i64, |acc, h| acc + i64::from(*h))
}

/// Open-sand slide from cell `i` toward cell `j` (`dn = hi - hj`).
///
/// `g = isqrt(dn^2 + dt^2)`. Returns `0` when `g <= crit` or `dn == 0`. Otherwise
/// `dn * (g - crit) * rate_q16 / (g * 65_536)`, truncated toward zero. When that quotient
/// is `0` but `g > crit` and `dn != 0`, the flux is `1` mm toward the lower cell so a bank
/// that is still steeper than repose does not stall on the truncation.
fn slide_flux(hi: i32, hj: i32, dt: i32, crit_mm: i32, rate_q16: u32) -> i64 {
    let dn = i64::from(hi) - i64::from(hj);
    let dt = i64::from(dt);
    if dn == 0 {
        return 0;
    }
    let g2 = (dn as i128) * (dn as i128) + (dt as i128) * (dt as i128);
    if g2 <= 0 {
        return 0;
    }
    let g = isqrt_u128(g2 as u128) as i64;
    let crit = i64::from(crit_mm.max(0));
    if g <= crit || g <= 0 {
        return 0;
    }
    let numer = (dn as i128) * ((g - crit) as i128) * i128::from(rate_q16);
    let denom = (g as i128) * i128::from(Q16_ONE);
    if denom == 0 {
        return 0;
    }
    let flux = (numer / denom) as i64;
    if flux == 0 {
        if dn > 0 { 1 } else { -1 }
    } else {
        flux
    }
}

fn cross_x(heights: &[i32], width: u32, height: u32, c: u32, r: u32) -> i32 {
    let c = c as i32;
    let r = r as i32;
    let sum = i64::from(sample_at(heights, width, height, c, r + 1))
        + i64::from(sample_at(heights, width, height, c + 1, r + 1))
        - i64::from(sample_at(heights, width, height, c, r - 1))
        - i64::from(sample_at(heights, width, height, c + 1, r - 1));
    (sum / 4) as i32
}

fn cross_z(heights: &[i32], width: u32, height: u32, c: u32, r: u32) -> i32 {
    let c = c as i32;
    let r = r as i32;
    let sum = i64::from(sample_at(heights, width, height, c + 1, r))
        + i64::from(sample_at(heights, width, height, c + 1, r + 1))
        - i64::from(sample_at(heights, width, height, c - 1, r))
        - i64::from(sample_at(heights, width, height, c - 1, r + 1));
    (sum / 4) as i32
}

fn sample_at(heights: &[i32], width: u32, height: u32, c: i32, r: i32) -> i32 {
    let max_c = width as i32 - 1;
    let max_r = height as i32 - 1;
    let c = c.clamp(0, max_c) as u32;
    let r = r.clamp(0, max_r) as u32;
    heights[(r * width + c) as usize]
}

fn q16_from_unit(value: f32) -> u32 {
    let scaled = (f64::from(value) * f64::from(Q16_ONE)).round_ties_even();
    if scaled <= 0.0 {
        0
    } else if scaled >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        scaled as u32
    }
}

fn lerp_q16(a: u32, b: u32, numer: u32, denom: u32) -> u32 {
    if denom == 0 {
        return b;
    }
    let a = i64::from(a);
    let b = i64::from(b);
    let v = a + (b - a) * i64::from(numer) / i64::from(denom);
    u32::try_from(v.clamp(0, i64::from(u32::MAX))).unwrap_or(0)
}

fn smallest_positive_tan(law: SandLawQ) -> u32 {
    let mut best = u32::MAX;
    for tan in [law.dry_q16, law.wet_q16, law.soaked_q16] {
        if tan > 0 && tan < best {
            best = tan;
        }
    }
    if best == u32::MAX { 0 } else { best }
}

/// Exact integer square root `floor(sqrt(x))`.
fn isqrt_u128(x: u128) -> u128 {
    if x <= 1 {
        return x;
    }
    let shift = (128 - x.leading_zeros()).div_ceil(2);
    let mut r = 1u128 << shift;
    loop {
        let next = (r + x / r) >> 1;
        if next >= r {
            return r;
        }
        r = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dry_law() -> SandLawQ {
        sand_law_from_settings(&SandSlumpSettings::default()).expect("default law")
    }

    fn interior_live(width: u32, height: u32) -> Vec<u8> {
        let mut live = vec![0u8; (width * height) as usize];
        for r in 1..height - 1 {
            for c in 1..width - 1 {
                live[(r * width + c) as usize] = 1;
            }
        }
        live
    }

    fn relax(
        heights: &mut [i32],
        width: u32,
        live: &[u8],
        law: SandLawQ,
        moisture: u16,
        iterations: u32,
    ) -> SandSlumpStats {
        let height = (heights.len() / width as usize) as u32;
        relax_height_grid(SandRelaxRequest {
            heights,
            width,
            height,
            live,
            moisture_milli: &[],
            uniform_moisture_milli: moisture,
            spacing_x_mm: 1000,
            spacing_z_mm: 1000,
            law,
            rate_q16: rate_to_q16(DEFAULT_RATE).expect("rate"),
            iterations,
            min_mm: -50_000,
            max_mm: 50_000,
        })
    }

    #[test]
    fn cohesion_law_matches_the_ported_numbers() {
        assert_eq!(GAMMA_N_PER_M3, 16_900.0);
        assert_eq!(bond(0.0), 0.0);
        assert_eq!(bond(0.2), 1.0);
        assert!((bond(0.115) - 0.5).abs() < 1e-5);
        assert_eq!(cohesion(0.0, 0.0), 0.0);
        assert_eq!(cohesion(0.2, 0.0), 1000.0);
        assert_eq!(cohesion(0.2, 1.0), 300.0);
        assert_eq!(cohesion(0.2, -1.0), 2500.0);
        assert!((pour_slope(0.0) - 0.6).abs() < 1e-6);
        assert!((pour_slope(0.2) - 0.9).abs() < 1e-6);
        assert!((pour_slope(1.0) - 0.45).abs() < 1e-6);
        assert_eq!(
            culmann(0.5, 1.0, DEFAULT_DRY_REPOSE_TAN),
            DEFAULT_DRY_REPOSE_TAN.atan()
        );
        assert_eq!(culmann(1.0, 2.0, 0.5), 0.5_f32.atan());
    }

    #[test]
    fn q16_rounding_matches_ties_even() {
        assert_eq!(tan_to_q16(0.675).expect("dry"), 44_237);
        assert_eq!(tan_to_q16(0.9).expect("wet"), 58_982);
        assert_eq!(tan_to_q16(0.3375).expect("soaked"), 22_118);
        assert_eq!(rate_to_q16(0.2).expect("rate"), 13_107);
        assert_eq!(crit_drop_mm(44_237, 1000), 675);
        assert_eq!(crit_drop_mm(58_982, 1000), 899);
        assert_eq!(crit_drop_mm(22_118, 1000), 337);
        assert_eq!(moisture_to_milli(0.2).expect("wet at"), 200);
        assert_eq!(moisture_to_milli(0.84).expect("soaked at"), 840);
    }

    #[test]
    fn one_edge_flux_is_264_mm_and_keeps_the_sum() {
        let law = dry_law();
        // A 2x2 grid so both axes exist. The extra row is pinned.
        let mut heights = [2000, 0, 2000, 0];
        let live = [1u8, 1, 0, 0];
        let stats = relax(&mut heights, 2, &live, law, 0, 1);
        assert_eq!(heights[0] + heights[1], 2000);
        assert_eq!(heights[0] - heights[1], 2000 - 2 * 264);
        assert_eq!(stats.mass_error_mm, 0);
        assert_eq!(heights[0], 2000 - 264);
        assert_eq!(heights[1], 264);
    }

    #[test]
    fn spiked_sand_keeps_its_mass_and_rests_at_the_repose_angle() {
        let width = 32u32;
        let law = dry_law();
        let mut heights = vec![0i32; (width * width) as usize];
        for r in 14..18 {
            for c in 14..18 {
                heights[(r * width + c) as usize] = 2000;
            }
        }
        let live = interior_live(width, width);
        let before: i64 = heights.iter().map(|h| i64::from(*h)).sum();
        let stats = relax(&mut heights, width, &live, law, 0, 64);
        let after: i64 = heights.iter().map(|h| i64::from(*h)).sum();
        assert_eq!(after, before, "mass is the unweighted sum of sample millimeters");
        assert_eq!(stats.mass_error_mm, 0);
        let crit = crit_drop_mm(law.dry_q16, 1000);
        let drop = max_live_axis_drop(&heights, width, width, &live);
        assert!(
            drop <= crit + 1,
            "live axis drop {drop} mm exceeds crit {crit} + 1"
        );
        let settled = heights.clone();
        let again = relax(&mut heights, width, &live, law, 0, 64);
        assert_eq!(heights, settled, "a settled grid is a fixed point");
        assert_eq!(again.mass_error_mm, 0);
        assert!(again.iterations_run >= 1);
    }

    #[test]
    fn a_shallow_ramp_stays_and_a_cliff_above_repose_moves() {
        let width = 16u32;
        let law = dry_law();
        let live = interior_live(width, width);
        let crit = crit_drop_mm(law.dry_q16, 1000);
        let mut ramp = vec![0i32; (width * width) as usize];
        for r in 0..width {
            for c in 0..width {
                ramp[(r * width + c) as usize] = 400 * i32::try_from(c).expect("column");
            }
        }
        let before = ramp.clone();
        let stats = relax(&mut ramp, width, &live, law, 0, 4);
        assert_eq!(ramp, before);
        assert_eq!(stats.mass_error_mm, 0);
        assert_eq!(stats.iterations_run, 1, "the first pass finds no flux and stops");

        let mut cliff = vec![0i32; (width * width) as usize];
        for r in 0..width {
            for c in 0..width {
                if c > 8 {
                    cliff[(r * width + c) as usize] = crit + 1;
                }
            }
        }
        let cliff_before: i64 = cliff.iter().map(|h| i64::from(*h)).sum();
        let moved = relax(&mut cliff, width, &live, law, 0, 4);
        let cliff_after: i64 = cliff.iter().map(|h| i64::from(*h)).sum();
        assert_eq!(cliff_after, cliff_before);
        assert_eq!(moved.mass_error_mm, 0);
        assert_ne!(
            cliff[(width + 8) as usize],
            0,
            "sand crosses the cliff onto the low side"
        );
        assert!(cliff[(width + 9) as usize] < crit + 1);
    }

    #[test]
    fn damp_sand_holds_a_taller_pile_than_dry_or_soaked() {
        let width = 16u32;
        let law = dry_law();
        let live = interior_live(width, width);
        let mut dry = vec![0i32; (width * width) as usize];
        let mut damp = dry.clone();
        let mut soaked = dry.clone();
        let center = (8 * width + 8) as usize;
        dry[center] = 8000;
        damp[center] = 8000;
        soaked[center] = 8000;
        relax(&mut dry, width, &live, law, 0, 64);
        relax(&mut damp, width, &live, law, 200, 64);
        relax(&mut soaked, width, &live, law, 1000, 64);
        assert!(
            damp[center] > dry[center],
            "damp {} vs dry {}",
            damp[center],
            dry[center]
        );
        assert!(
            dry[center] > soaked[center],
            "dry {} vs soaked {}",
            dry[center],
            soaked[center]
        );
        let crit_dry = crit_drop_mm(law.dry_q16, 1000);
        let crit_wet = crit_drop_mm(repose_tan_q16(law, 200), 1000);
        assert!(max_live_axis_drop(&dry, width, width, &live) <= crit_dry + 1);
        assert!(max_live_axis_drop(&damp, width, width, &live) <= crit_wet + 1);
        assert_eq!(repose_tan_q16(law, 200), law.wet_q16);
        assert_eq!(repose_tan_q16(law, 1000), law.soaked_q16);
        assert_eq!(repose_tan_q16(law, 0), law.dry_q16);
    }

    #[test]
    fn a_matching_moisture_mask_matches_the_uniform_and_a_mismatch_is_ignored() {
        let width = 8u32;
        let law = dry_law();
        let live = interior_live(width, width);
        let mut uniform = vec![0i32; (width * width) as usize];
        uniform[(4 * width + 4) as usize] = 4000;
        let mut masked = uniform.clone();
        let moisture = vec![1000u16; (width * width) as usize];
        let uniform_stats = relax(&mut uniform, width, &live, law, 1000, 32);
        let masked_stats = relax_height_grid(SandRelaxRequest {
            heights: &mut masked,
            width,
            height: width,
            live: &live,
            moisture_milli: &moisture,
            uniform_moisture_milli: 0,
            spacing_x_mm: 1000,
            spacing_z_mm: 1000,
            law,
            rate_q16: rate_to_q16(DEFAULT_RATE).expect("rate"),
            iterations: 32,
            min_mm: -50_000,
            max_mm: 50_000,
        });
        assert_eq!(masked, uniform);
        assert_eq!(masked_stats.mass_error_mm, uniform_stats.mass_error_mm);
        let short = vec![1000u16; 3];
        let mut ignored = {
            let mut h = vec![0i32; (width * width) as usize];
            h[(4 * width + 4) as usize] = 4000;
            h
        };
        let mut dry = ignored.clone();
        relax(&mut dry, width, &live, law, 0, 16);
        let stats = relax_height_grid(SandRelaxRequest {
            heights: &mut ignored,
            width,
            height: width,
            live: &live,
            moisture_milli: &short,
            uniform_moisture_milli: 0,
            spacing_x_mm: 1000,
            spacing_z_mm: 1000,
            law,
            rate_q16: rate_to_q16(DEFAULT_RATE).expect("rate"),
            iterations: 16,
            min_mm: -50_000,
            max_mm: 50_000,
        });
        assert_eq!(
            stats,
            SandSlumpStats::default(),
            "a short mask is a bad buffer and does not write"
        );
        assert_eq!(
            ignored[(4 * width + 4) as usize],
            4000,
            "the spike stays when the mask is ignored"
        );
        assert_ne!(
            ignored, dry,
            "a valid dry relax moves the spike the short mask left in place"
        );
    }

    #[test]
    fn bad_tangents_moisture_and_rates_are_refused() {
        assert_eq!(tan_to_q16(-0.1).expect_err("neg").code(), "sand_bad_angle");
        assert_eq!(tan_to_q16(64.0).expect_err("rigid").code(), "sand_bad_angle");
        assert_eq!(tan_to_q16(f32::NAN).expect_err("nan").code(), "sand_bad_angle");
        assert_eq!(
            moisture_to_milli(1.1).expect_err("wet").code(),
            "sand_bad_moisture"
        );
        assert_eq!(rate_to_q16(1.1).expect_err("rate").code(), "sand_bad_rate");
        let settings = SandSlumpSettings {
            wet_at: 0.9,
            soaked_at: 0.2,
            ..SandSlumpSettings::default()
        };
        assert_eq!(
            sand_law_from_settings(&settings).expect_err("order").code(),
            "sand_bad_moisture"
        );
        assert!(SandWetnessMask::try_new(2, 2, vec![0, 0, 0]).is_err());
        assert!(SandWetnessMask::try_new(2, 2, vec![0, 0, 0, 1001]).is_err());
        assert!(SandWetnessMask::try_new(2, 2, vec![0, 200, 1000, 1]).is_ok());
    }

    use crate::sampler::TerrainMap;
    use crate::transaction::{
        DeformOp, DeformOpMm, DeformRegion, DeformTxError, FalloffProfile, TerrainDeformation,
    };
    use regia_world_geom::units::{m_to_mm, mm_to_m};

    fn flat_map() -> TerrainMap {
        TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 64.0, 100.0, -50.0).expect("map")
    }

    fn sum_samples(map: &TerrainMap) -> i64 {
        (0..map.heights().len())
            .map(|i| i64::from(m_to_mm(map.height_at_index(i))))
            .sum()
    }

    fn dig_flat(deform: &mut TerrainDeformation, map: &mut TerrainMap) {
        let tx = deform.begin(DeformRegion::Full).expect("begin");
        deform
            .submit(
                tx,
                DeformOp::Dig {
                    center: [0.0, 0.0],
                    radius_m: 2.0,
                    depth_m: 2.0,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("submit dig");
        deform.commit_map(tx, map).expect("commit dig");
    }

    fn slump_op(settings: SandSlumpSettings, center_mm: [i32; 2], radius_mm: i32) -> DeformOp {
        DeformOp::SandSlump {
            center: [mm_to_m(0, center_mm[0]), mm_to_m(0, center_mm[1])],
            radius_m: mm_to_m(0, radius_mm),
            dry_repose_tan: settings.dry_repose_tan,
            wet_repose_tan: settings.wet_repose_tan,
            soaked_repose_tan: settings.soaked_repose_tan,
            moisture: settings.moisture,
            wet_at: settings.wet_at,
            soaked_at: settings.soaked_at,
            iterations: settings.iterations,
            rate: settings.rate,
        }
    }

    #[test]
    fn a_flat_dig_slumps_to_repose_and_keeps_the_post_dig_mass() {
        let mut dug = flat_map();
        let mut dig_only = TerrainDeformation::new();
        dig_flat(&mut dig_only, &mut dug);
        let post_dig = sum_samples(&dug);
        assert!(post_dig < 0, "the dig itself removes mass");
        assert_eq!(dig_only.journal()[0].ops.len(), 1);
        assert!(dig_only.last_slump().is_none());

        let settings = SandSlumpSettings {
            enabled: true,
            iterations: 64,
            ..SandSlumpSettings::default()
        };
        let mut slumped = flat_map();
        let mut deform = TerrainDeformation::new();
        deform.set_slump_settings(settings).expect("settings");
        dig_flat(&mut deform, &mut slumped);
        let stats = deform.last_slump().expect("auto slump");
        assert_eq!(
            stats.mass_error_mm, 0,
            "slump conserves the post-dig millimeter sum"
        );
        assert_eq!(sum_samples(&slumped), post_dig);
        assert_eq!(deform.journal()[0].ops.len(), 2);
        let crit = crit_drop_mm(tan_to_q16(settings.dry_repose_tan).expect("tan"), 1000);
        assert!(
            stats.max_axis_drop_mm <= crit + 1,
            "live axis drop {} mm exceeds crit {crit} + 1",
            stats.max_axis_drop_mm
        );

        let (center_mm, radius_mm) = match deform.journal()[0].ops[1] {
            DeformOpMm::SandSlump {
                center_mm, radius_mm, ..
            } => (center_mm, radius_mm),
            _ => panic!("auto slump is the second op"),
        };
        assert_eq!(m_to_mm(mm_to_m(0, radius_mm)), radius_mm);
        let tx = deform
            .begin(DeformRegion::Circle {
                center: [mm_to_m(0, center_mm[0]), mm_to_m(0, center_mm[1])],
                radius_m: mm_to_m(0, radius_mm),
            })
            .expect("begin settled");
        deform
            .submit(tx, slump_op(settings, center_mm, radius_mm))
            .expect("submit settled");
        deform.commit_map(tx, &mut slumped).expect("commit settled");
        let again = deform.last_slump().expect("second slump");
        assert_eq!(again.mass_error_mm, 0);
        assert!(
            again.samples_moved == 0 || again.iterations_run == 1,
            "a settled grid stays put (moved {}, passes {})",
            again.samples_moved,
            again.iterations_run
        );
    }

    #[test]
    fn automatic_slump_matches_a_manual_slump_and_replays() {
        let settings = SandSlumpSettings {
            enabled: true,
            iterations: 48,
            ..SandSlumpSettings::default()
        };
        let side = 65u32;
        let mask = SandWetnessMask::try_new(side, side, vec![1000; (side * side) as usize]).expect("mask");

        let mut auto_map = flat_map();
        let mut auto = TerrainDeformation::new();
        auto.set_slump_settings(settings).expect("settings");
        auto.set_wetness_mask(Some(mask.clone()));
        dig_flat(&mut auto, &mut auto_map);
        let journal = auto.export_journal(&auto_map);
        let snapshot = auto.export_snapshot(&auto_map);
        let digest = auto.state_digest();
        let (center_mm, radius_mm) = match journal.entries[0].ops[1] {
            DeformOpMm::SandSlump {
                center_mm, radius_mm, ..
            } => (center_mm, radius_mm),
            _ => panic!("journal stores the slump"),
        };

        let mut manual_map = flat_map();
        let mut manual = TerrainDeformation::new();
        manual.set_wetness_mask(Some(mask.clone()));
        let tx = manual.begin(DeformRegion::Full).expect("begin manual");
        manual
            .submit(
                tx,
                DeformOp::Dig {
                    center: [0.0, 0.0],
                    radius_m: 2.0,
                    depth_m: 2.0,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("dig");
        manual
            .submit(tx, slump_op(settings, center_mm, radius_mm))
            .expect("manual slump");
        manual.commit_map(tx, &mut manual_map).expect("commit manual");
        assert_eq!(manual_map.heights(), auto_map.heights());
        assert_eq!(manual.state_digest(), digest);

        let mut replay_map = flat_map();
        let mut replay = TerrainDeformation::new();
        replay
            .set_slump_settings(SandSlumpSettings::default())
            .expect("disabled");
        replay.set_wetness_mask(Some(mask));
        replay
            .apply_journal_map(&journal, &mut replay_map)
            .expect("replay");
        assert_eq!(replay_map.heights(), auto_map.heights());
        assert_eq!(replay.state_digest(), digest);
        assert!(replay.wetness_mask().is_some(), "the mask survives journal reset");

        let mut late_map = flat_map();
        let mut late = TerrainDeformation::new();
        late.apply_snapshot_map(&snapshot, &mut late_map)
            .expect("snapshot");
        assert_eq!(late_map.heights(), auto_map.heights());
        assert_eq!(late.state_digest(), digest);

        let mut dry_map = flat_map();
        let mut dry = TerrainDeformation::new();
        let mismatch = dry
            .apply_journal_map(&journal, &mut dry_map)
            .expect_err("replay without the mask cannot match the masked digest");
        assert!(
            matches!(mismatch, DeformTxError::BlobDecode(_)),
            "replay without the mask is a digest mismatch, got {mismatch:?}"
        );
        assert_ne!(
            dry_map.heights(),
            auto_map.heights(),
            "replay without the mask uses the stored uniform moisture"
        );
    }

    #[test]
    fn a_mismatched_mask_matches_uniform_moisture_and_settings_survive_restore() {
        let settings = SandSlumpSettings {
            enabled: true,
            iterations: 32,
            moisture: 0.0,
            ..SandSlumpSettings::default()
        };
        let mut masked_map = flat_map();
        let mut masked = TerrainDeformation::new();
        masked.set_slump_settings(settings).expect("settings");
        masked.set_wetness_mask(Some(SandWetnessMask::try_new(2, 2, vec![1000; 4]).expect("tiny")));
        dig_flat(&mut masked, &mut masked_map);

        let mut plain_map = flat_map();
        let mut plain = TerrainDeformation::new();
        plain.set_slump_settings(settings).expect("settings");
        dig_flat(&mut plain, &mut plain_map);
        assert_eq!(masked_map.heights(), plain_map.heights());

        let mut bad = settings;
        bad.dry_repose_tan = -1.0;
        assert_eq!(
            plain.set_slump_settings(bad).expect_err("angle").code(),
            "sand_bad_angle"
        );
        plain.restore_map(0, &mut plain_map).expect("restore");
        assert!(plain.slump_settings().enabled, "restore keeps the slump settings");
        assert!(plain.wetness_mask().is_none());
    }
}
