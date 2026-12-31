// SPDX-License-Identifier: MPL-2.0
//! History confidence from retraced samples (ADR-16976).
//!
//! The denoiser's history is wrong the moment the light changes, and the noise hides that from
//! any test that only looks at colors. A source that traces rays can ask the scene directly: take
//! a sample the previous frame used, trace it again in the current scene along the same path, and
//! compare the radiance it returns with the radiance it stored. Both values carry the same
//! random choices, so they differ only where the scene's light did.
//!
//! One sample per cell of [`GiDenoiseSettings::confidence_divisor`] pixels is enough
//! ([`confidence_cells`], [`retrace_budget`]). Per frame:
//!
//! 1. **Difference.** Each cell's relative difference is
//!    `|retraced − stored| / max(retraced, stored)` ([`relative_difference`]). A cell with no
//!    sample starts at 0 and stands at its center pixel ([`cell_center`]), so the filter gives it
//!    what its neighbors on the same surface found: a source may retrace fewer cells than there
//!    are (every other one, say) and still cover the screen.
//! 2. **Filter.** [`GiDenoiseSettings::confidence_passes`] passes over the 5×5 cells around each
//!    cell, among the cells on the same surface: a neighbor counts when its depth is within
//!    [`GiDenoiseSettings::depth_tolerance`] of the depth the cell's own slope predicts at the
//!    neighbor's sample and its normal is within [`GiDenoiseSettings::normal_tolerance`]. The
//!    first pass takes the largest difference, the others a B3-weighted mean. The maximum is
//!    what lets one sample in 25 pixels follow a shadow edge one pixel wide: only the cells whose
//!    sample fell on the edge see it, and a mean would dilute them among the neighbors that
//!    sampled beside it.
//! 3. **Confidence.** `1 − clamp(sensitivity × difference, 0, 1)`
//!    ([`GiDenoiseSettings::confidence_sensitivity`]).
//!
//! The samples and the cells belong to the previous frame's screen. A pixel reads the cell its
//! motion vector points into ([`GiConfidence::at`]) and its history length becomes
//! `length × mix(confidence, 1, 1 / (1 + length))` ([`shorten`]).
//!
//! ## Provenance
//!
//! Schied, Peters, Dachsbacher, "Gradient Estimation for Real-Time Adaptive Temporal Filtering",
//! HPG 2018: one previous sample per stratum evaluated again with its random numbers, the
//! difference normalized by the larger value, filtered on the sparse grid with edge-stopping
//! weights, and the temporal filter's memory reduced by the result. Written from the paper. The
//! maximum pass, the plane-predicted depth test and the shortening rule are this engine's
//! (ADR-16976).

use super::{GiDenoiseError, GiDenoiseSettings, depth_gradient_at, has_surface, luminance};

/// Smallest [`GiDenoiseSettings::confidence_divisor`].
pub const MIN_CONFIDENCE_DIVISOR: u32 = 2;
/// Largest [`GiDenoiseSettings::confidence_divisor`].
pub const MAX_CONFIDENCE_DIVISOR: u32 = 16;
/// Most [`GiDenoiseSettings::confidence_passes`].
pub const MAX_CONFIDENCE_PASSES: u32 = 6;

/// The 5×5 B3-spline weights by tap distance (the à-trous filter's).
const B3: [f32; 3] = [3.0 / 8.0, 1.0 / 4.0, 1.0 / 16.0];

/// One cell's retraced sample: a sample the previous frame used at `pixel`, and what the same
/// path returns in the current scene.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GiRetraceSample {
    /// The previous frame's pixel the sample belongs to (any pixel of the cell).
    pub pixel: [u32; 2],
    /// The luminance the previous frame stored for the sample. Negative or not finite: the cell
    /// has no sample (see [`Self::NONE`]).
    pub stored: f32,
    /// The luminance the same path returns in the current scene.
    pub retraced: f32,
}

impl GiRetraceSample {
    /// A cell without a sample: its confidence comes from the sampled cells around it on the same
    /// surface, and stays full when there are none.
    pub const NONE: Self = Self {
        pixel: [0, 0],
        stored: -1.0,
        retraced: 0.0,
    };

    /// A sample from the stored and the retraced radiance (linear RGB).
    #[must_use]
    pub fn new(pixel: [u32; 2], stored: [f32; 3], retraced: [f32; 3]) -> Self {
        Self {
            pixel,
            stored: luminance(stored),
            retraced: luminance(retraced),
        }
    }

    /// Whether the cell holds a sample.
    #[must_use]
    pub fn is_some(&self) -> bool {
        self.stored.is_finite() && self.stored >= 0.0
    }
}

impl Default for GiRetraceSample {
    fn default() -> Self {
        Self::NONE
    }
}

/// Columns and rows of confidence cells for a frame: `ceil(width / divisor)` by
/// `ceil(height / divisor)`.
#[must_use]
pub fn confidence_cells(width: u32, height: u32, divisor: u32) -> (u32, u32) {
    let divisor = divisor.max(1);
    (width.div_ceil(divisor), height.div_ceil(divisor))
}

/// Most rays a frame may retrace: one per cell.
#[must_use]
pub fn retrace_budget(width: u32, height: u32, divisor: u32) -> u32 {
    let (cols, rows) = confidence_cells(width, height, divisor);
    cols * rows
}

/// A pixel of cell `(cell_x, cell_y)` to retrace on `frame`: a hash of the cell and the frame
/// picks one of the cell's pixels, clamped to the screen, so over time every pixel is checked and
/// neighboring cells do not line up. Any pixel of the cell is a valid choice; this is the one the
/// scenarios use.
#[must_use]
pub fn retrace_pixel(cell: [u32; 2], frame: u32, divisor: u32, width: u32, height: u32) -> [u32; 2] {
    let divisor = divisor.max(1);
    let mut v = cell[0]
        .wrapping_mul(0x9E37_79B9)
        .wrapping_add(cell[1].wrapping_mul(0x85EB_CA6B))
        .wrapping_add(frame.wrapping_mul(0xC2B2_AE35));
    // The 32-bit finalizer of MurmurHash3 (Appleby, public domain).
    v ^= v >> 16;
    v = v.wrapping_mul(0x85EB_CA6B);
    v ^= v >> 13;
    v = v.wrapping_mul(0xC2B2_AE35);
    v ^= v >> 16;
    let ox = (v & 0xFFFF) % divisor;
    let oy = (v >> 16) % divisor;
    [
        (cell[0] * divisor + ox).min(width.saturating_sub(1)),
        (cell[1] * divisor + oy).min(height.saturating_sub(1)),
    ]
}

/// The pixel a cell without a sample stands at in the filter: the cell's center, clamped to the
/// screen.
#[must_use]
pub fn cell_center(cell: [u32; 2], divisor: u32, width: u32, height: u32) -> [u32; 2] {
    let divisor = divisor.max(1);
    [
        (cell[0] * divisor + divisor / 2).min(width.saturating_sub(1)),
        (cell[1] * divisor + divisor / 2).min(height.saturating_sub(1)),
    ]
}

/// `|retraced − stored| / max(retraced, stored)`: 0 when both are 0, 1 when one is. Values that
/// are negative or not finite count as 0.
#[must_use]
pub fn relative_difference(stored: f32, retraced: f32) -> f32 {
    let clean = |v: f32| if v.is_finite() && v > 0.0 { v } else { 0.0 };
    let a = clean(stored);
    let b = clean(retraced);
    let top = a.max(b);
    if top > 0.0 { (a - b).abs() / top } else { 0.0 }
}

/// A history of `frames` frames after a confidence of `trust`:
/// `frames × mix(trust, 1, 1 / (1 + frames))`, at least one frame. Full trust keeps the length;
/// none leaves one frame whatever the length was; in between a long history loses more than a
/// short one, which holds little of the old light anyway.
#[must_use]
pub fn shorten(frames: f32, trust: f32) -> f32 {
    let keep = 1.0 / (1.0 + frames);
    (frames * (trust + (1.0 - trust) * keep)).max(1.0)
}

/// The confidence one frame used, per cell of the previous frame's screen.
#[derive(Clone, Debug, PartialEq)]
pub struct GiConfidence {
    /// Columns of cells.
    pub cols: u32,
    /// Rows of cells.
    pub rows: u32,
    /// Side of a cell, pixels.
    pub divisor: u32,
    /// Frame width the cells cover, pixels.
    pub width: u32,
    /// Frame height the cells cover, pixels.
    pub height: u32,
    /// Confidence per cell, row-major: 1 keeps the history, 0 restarts it.
    pub cells: Vec<f32>,
    /// Cells that held a retraced sample on a surface (the rays the frame retraced).
    pub retraces: u32,
}

impl GiConfidence {
    /// Mean confidence over the cells (1 for an empty grid).
    #[must_use]
    pub fn mean(&self) -> f32 {
        if self.cells.is_empty() {
            return 1.0;
        }
        (self.cells.iter().map(|c| f64::from(*c)).sum::<f64>() / self.cells.len() as f64) as f32
    }

    /// The confidence at previous-frame position `(x, y)` in pixels (a pixel's own position plus
    /// its motion vector): the cell holding the nearest pixel, clamped to the screen.
    #[must_use]
    pub fn at(&self, x: f32, y: f32) -> f32 {
        if self.cells.is_empty() || !(x.is_finite() && y.is_finite()) {
            return 1.0;
        }
        let px = (x + 0.5).floor().clamp(0.0, (self.width.max(1) - 1) as f32) as u32;
        let py = (y + 0.5).floor().clamp(0.0, (self.height.max(1) - 1) as f32) as u32;
        let cx = (px / self.divisor).min(self.cols - 1);
        let cy = (py / self.divisor).min(self.rows - 1);
        self.cells[(cy * self.cols + cx) as usize]
    }

    /// The confidence of every pixel of the previous frame's screen (each pixel's cell), for a
    /// debug view.
    #[must_use]
    pub fn per_pixel(&self) -> Vec<f32> {
        let mut out = Vec::with_capacity(self.width as usize * self.height as usize);
        for y in 0..self.height {
            for x in 0..self.width {
                out.push(self.at(x as f32, y as f32));
            }
        }
        out
    }
}

/// Checks that `samples` has one entry per cell.
pub(crate) fn check_samples(
    s: &GiDenoiseSettings,
    width: u32,
    height: u32,
    samples: &[GiRetraceSample],
) -> Result<(), GiDenoiseError> {
    if samples.len() == retrace_budget(width, height, s.confidence_divisor) as usize {
        Ok(())
    } else {
        Err(GiDenoiseError::SizeMismatch {
            buffer: "retrace",
            got: samples.len(),
            width,
            height,
        })
    }
}

/// One cell while it is filtered.
#[derive(Clone, Copy, Default)]
struct Cell {
    /// Whether the cell's pixel is on a surface (the cell takes part in the filter).
    valid: bool,
    /// The sample's pixel, or the cell's center when it has no sample.
    pixel: [f32; 2],
    /// The previous frame's normal and depth at the pixel.
    guide: [f32; 4],
    /// The previous frame's depth gradient at the pixel, per pixel.
    gradient: [f32; 2],
}

/// Whether cell `b`'s sample lies on the surface of cell `a`'s: its depth within the
/// reprojection's tolerance of the plane through `a`'s sample, its normal within the
/// reprojection's cosine.
fn same_surface(s: &GiDenoiseSettings, a: &Cell, b: &Cell) -> bool {
    let dx = b.pixel[0] - a.pixel[0];
    let dy = b.pixel[1] - a.pixel[1];
    let predicted = a.guide[3] + a.gradient[0] * dx + a.gradient[1] * dy;
    let dot = a.guide[0] * b.guide[0] + a.guide[1] * b.guide[1] + a.guide[2] * b.guide[2];
    (b.guide[3] - predicted).abs() <= s.depth_tolerance * a.guide[3] && dot >= s.normal_tolerance
}

/// The confidence grid of one frame from the previous frame's retraced samples (one per cell,
/// checked by [`check_samples`]) and the previous frame's guide.
pub(crate) fn evaluate(
    s: &GiDenoiseSettings,
    width: u32,
    height: u32,
    samples: &[GiRetraceSample],
    previous_guide: &[[f32; 4]],
) -> GiConfidence {
    let divisor = s.confidence_divisor;
    let (cols, rows) = confidence_cells(width, height, divisor);
    let w = width as usize;
    let h = height as usize;
    let count = cols as usize * rows as usize;
    let mut cells = vec![Cell::default(); count];
    let mut value = vec![0.0f32; count];
    let mut retraces = 0u32;
    for (k, sample) in samples.iter().enumerate().take(count) {
        let sampled = sample.is_some() && sample.pixel[0] < width && sample.pixel[1] < height;
        let [px, py] = if sampled {
            sample.pixel
        } else {
            cell_center([k as u32 % cols, k as u32 / cols], divisor, width, height)
        };
        let guide = previous_guide[py as usize * w + px as usize];
        if !has_surface(guide[3]) {
            continue;
        }
        cells[k] = Cell {
            valid: true,
            pixel: [px as f32, py as f32],
            guide,
            gradient: depth_gradient_at(w, h, previous_guide, px as usize, py as usize),
        };
        if sampled {
            value[k] = relative_difference(sample.stored, sample.retraced);
            retraces += 1;
        }
    }
    let cols_i = i64::from(cols);
    let rows_i = i64::from(rows);
    for pass in 0..s.confidence_passes {
        let mut next = vec![0.0f32; count];
        for cy in 0..rows_i {
            for cx in 0..cols_i {
                let k = (cy * cols_i + cx) as usize;
                let cell = cells[k];
                if !cell.valid {
                    continue;
                }
                // The cell's own value always counts (weight 9/64 in a mean).
                let mut top = value[k];
                let mut sum = B3[0] * B3[0] * value[k];
                let mut weight = B3[0] * B3[0];
                for dy in -2i64..=2 {
                    for dx in -2i64..=2 {
                        let qx = cx + dx;
                        let qy = cy + dy;
                        if (dx == 0 && dy == 0) || qx < 0 || qy < 0 || qx >= cols_i || qy >= rows_i {
                            continue;
                        }
                        let j = (qy * cols_i + qx) as usize;
                        if !cells[j].valid || !same_surface(s, &cell, &cells[j]) {
                            continue;
                        }
                        top = top.max(value[j]);
                        let b = B3[dx.unsigned_abs() as usize] * B3[dy.unsigned_abs() as usize];
                        sum += b * value[j];
                        weight += b;
                    }
                }
                next[k] = if pass == 0 { top } else { sum / weight };
            }
        }
        value = next;
    }
    GiConfidence {
        cols,
        rows,
        divisor,
        width,
        height,
        cells: value
            .iter()
            .map(|v| 1.0 - (s.confidence_sensitivity * v).clamp(0.0, 1.0))
            .collect(),
        retraces,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_guide(width: u32, height: u32) -> Vec<[f32; 4]> {
        vec![[0.0, 0.0, 1.0, 10.0]; (width * height) as usize]
    }

    fn settings(passes: u32) -> GiDenoiseSettings {
        GiDenoiseSettings {
            confidence: true,
            confidence_passes: passes,
            ..GiDenoiseSettings::default()
        }
    }

    /// One sample per cell, every one unchanged except the cells `changed` picks.
    fn samples(
        width: u32,
        height: u32,
        divisor: u32,
        changed: impl Fn(u32, u32) -> bool,
    ) -> Vec<GiRetraceSample> {
        let (cols, rows) = confidence_cells(width, height, divisor);
        let mut out = Vec::new();
        for cy in 0..rows {
            for cx in 0..cols {
                out.push(GiRetraceSample {
                    pixel: retrace_pixel([cx, cy], 3, divisor, width, height),
                    stored: 1.0,
                    retraced: if changed(cx, cy) { 0.25 } else { 1.0 },
                });
            }
        }
        out
    }

    #[test]
    fn cells_round_up_and_the_budget_is_one_ray_per_cell() {
        assert_eq!(confidence_cells(64, 48, 5), (13, 10));
        assert_eq!(retrace_budget(64, 48, 5), 130);
        assert_eq!(confidence_cells(1920, 1080, 5), (384, 216));
        assert_eq!(retrace_budget(2560, 1440, 5), 512 * 288);
    }

    #[test]
    fn retrace_pixels_stay_in_their_cell_and_on_screen_and_cover_it() {
        let mut seen = std::collections::BTreeSet::new();
        for frame in 0..400 {
            for cy in 0..10 {
                for cx in 0..13 {
                    let [x, y] = retrace_pixel([cx, cy], frame, 5, 64, 48);
                    assert!(x < 64 && y < 48);
                    assert_eq!((x / 5, y / 5), (cx, cy));
                    if (cx, cy) == (2, 3) {
                        seen.insert((x, y));
                    }
                }
            }
        }
        assert_eq!(seen.len(), 25, "every pixel of a cell gets its turn");
    }

    #[test]
    fn relative_difference_is_zero_for_equal_and_one_for_gone() {
        assert_eq!(relative_difference(2.0, 2.0), 0.0);
        assert_eq!(relative_difference(0.0, 0.0), 0.0);
        assert_eq!(relative_difference(1.0, 0.0), 1.0);
        assert_eq!(relative_difference(0.0, 3.0), 1.0);
        assert!((relative_difference(1.0, 0.25) - 0.75).abs() < 1e-6);
        assert_eq!(relative_difference(f32::NAN, 1.0), 1.0);
    }

    #[test]
    fn shorten_keeps_full_trust_and_restarts_at_none() {
        for frames in [1.0f32, 2.0, 5.0, 32.0] {
            assert_eq!(shorten(frames, 1.0), frames);
            assert_eq!(shorten(frames, 0.0), 1.0);
            let half = shorten(frames, 0.5);
            assert!((1.0..=frames).contains(&half));
        }
        assert!((shorten(5.0, 0.5) - 5.0 * (0.5 + 0.5 / 6.0)).abs() < 1e-6);
    }

    #[test]
    fn unchanged_samples_give_full_confidence() {
        let guide = flat_guide(64, 48);
        let c = evaluate(&settings(5), 64, 48, &samples(64, 48, 5, |_, _| false), &guide);
        assert_eq!(c.retraces, 130);
        assert!(c.cells.iter().all(|v| *v == 1.0));
        assert_eq!(c.mean(), 1.0);
    }

    #[test]
    fn the_first_pass_spreads_one_changed_cell_over_its_neighbors() {
        let guide = flat_guide(64, 48);
        let one = samples(64, 48, 5, |cx, cy| (cx, cy) == (6, 5));
        let raw = evaluate(&settings(0), 64, 48, &one, &guide);
        assert_eq!(raw.cells.iter().filter(|v| **v < 1.0).count(), 1);
        let spread = evaluate(&settings(1), 64, 48, &one, &guide);
        assert_eq!(spread.cells.iter().filter(|v| **v < 1.0).count(), 25);
        // 0.75 of the light gone at sensitivity 4: no confidence left.
        assert_eq!(spread.cells[5 * 13 + 6], 0.0);
        assert_eq!(spread.cells[3 * 13 + 4], 0.0);
        assert_eq!(spread.cells[5 * 13 + 9], 1.0);
    }

    #[test]
    fn the_filter_stops_at_depth_and_normal_edges() {
        // Left half a near wall, right half a far wall; the bottom rows a floor.
        let mut guide = flat_guide(64, 48);
        for y in 0..48usize {
            for x in 0..64usize {
                if y >= 40 {
                    guide[y * 64 + x] = [0.0, 1.0, 0.0, 10.0];
                } else if x >= 30 {
                    guide[y * 64 + x] = [0.0, 0.0, 1.0, 20.0];
                }
            }
        }
        // Cell (5, 3) covers x 25..30, y 15..20: on the near wall, beside the far wall.
        let one = samples(64, 48, 5, |cx, cy| (cx, cy) == (5, 3));
        let c = evaluate(&settings(3), 64, 48, &one, &guide);
        for cy in 0..10u32 {
            for cx in 0..13u32 {
                let v = c.cells[(cy * 13 + cx) as usize];
                if cx >= 6 || cy >= 8 {
                    assert_eq!(v, 1.0, "cell {cx},{cy} is across an edge");
                }
            }
        }
        assert!(c.cells[3 * 13 + 4] < 1.0);
    }

    #[test]
    fn a_sloped_surface_is_one_surface() {
        // Depth falls 0.375 a row, as on the scenarios' floor.
        let mut guide = flat_guide(64, 48);
        for y in 0..48usize {
            for x in 0..64usize {
                guide[y * 64 + x] = [0.0, 1.0, 0.0, 24.0 - 0.375 * y as f32];
            }
        }
        let one = samples(64, 48, 5, |cx, cy| (cx, cy) == (6, 5));
        let c = evaluate(&settings(1), 64, 48, &one, &guide);
        assert_eq!(c.cells.iter().filter(|v| **v < 1.0).count(), 25);
    }

    #[test]
    fn a_cell_without_a_surface_keeps_full_confidence() {
        let mut guide = flat_guide(64, 48);
        let all = samples(64, 48, 5, |_, _| true);
        let [x, y] = all[1].pixel;
        guide[(y * 64 + x) as usize][3] = 0.0;
        let c = evaluate(&settings(2), 64, 48, &all, &guide);
        assert_eq!(c.retraces, 129);
        assert_eq!(c.cells[0], 0.0);
        assert_eq!(c.cells[1], 1.0);
        assert_eq!(c.cells[2], 0.0);
    }

    #[test]
    fn a_cell_without_a_sample_takes_its_neighbors_difference() {
        let guide = flat_guide(64, 48);
        // Every other cell retraced, as a source at half rate does.
        let mut half = samples(64, 48, 5, |_, _| true);
        for (k, sample) in half.iter_mut().enumerate() {
            if (k % 13 + k / 13) % 2 == 1 {
                *sample = GiRetraceSample::NONE;
            }
        }
        let c = evaluate(&settings(2), 64, 48, &half, &guide);
        assert_eq!(c.retraces, 65);
        assert!(c.cells.iter().all(|v| *v == 0.0));
        // Unfiltered, a cell without a sample has nothing to go on.
        let raw = evaluate(&settings(0), 64, 48, &half, &guide);
        assert_eq!(raw.cells[0], 0.0);
        assert_eq!(raw.cells[1], 1.0);
        // No sample anywhere: full confidence.
        let none = vec![GiRetraceSample::NONE; 130];
        let c = evaluate(&settings(2), 64, 48, &none, &guide);
        assert_eq!(c.retraces, 0);
        assert!(c.cells.iter().all(|v| *v == 1.0));
        assert_eq!(cell_center([12, 9], 5, 64, 48), [62, 47]);
        assert_eq!(cell_center([0, 0], 5, 64, 48), [2, 2]);
    }

    #[test]
    fn a_pixel_reads_the_cell_its_history_came_from() {
        let guide = flat_guide(64, 48);
        let one = samples(64, 48, 5, |cx, cy| (cx, cy) == (6, 5));
        let c = evaluate(&settings(0), 64, 48, &one, &guide);
        assert_eq!(c.at(32.0, 27.0), 0.0);
        assert_eq!(c.at(29.4, 27.0), 1.0);
        assert_eq!(c.at(29.6, 27.0), 0.0);
        assert_eq!(c.at(-50.0, 1000.0), c.cells[9 * 13]);
        assert_eq!(c.at(f32::NAN, 0.0), 1.0);
        assert_eq!(c.per_pixel().iter().filter(|v| **v < 1.0).count(), 25);
    }

    #[test]
    fn a_wrong_sample_count_is_a_size_mismatch() {
        let s = settings(1);
        let err = check_samples(&s, 64, 48, &[GiRetraceSample::NONE; 129]).expect_err("one sample short");
        assert_eq!(err.code(), "gi_denoise_size_mismatch");
        assert!(check_samples(&s, 64, 48, &[GiRetraceSample::NONE; 130]).is_ok());
    }
}
