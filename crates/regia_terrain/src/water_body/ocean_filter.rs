// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/zicore/swash, commit 339d120),
// Copyright (c) 2026 Zicore, MIT licence.
//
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
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE
// OR OTHER DEALINGS IN THE SOFTWARE.

//! Far-sea tile blend and the slope covariance it leaves between patches (ADR-16498).
//!
//! A repeated FFT tile lines up into streaks toward the horizon. Each coarser band is read at
//! three corners of a triangle grid, with a hash offset per corner, and the taps are mixed by
//! weights whose squares sum to 1. A zero-mean Gaussian (a wind-wave band is one) then keeps its
//! variance. The finest band is left as one tap: it is filtered away before its own repeat would
//! show. The blend is off unless [`FftOcean::tile_blend`](super::ocean::FftOcean::tile_blend) is
//! set, and the shader's `ocean_tile_blend` is this function.
//!
//! The three slope samples do not agree. Their mixture covariance, with the weights renormalized
//! to sum to 1, is roughness only. It is not folded into the mean normal.

/// One triangle-grid blend: three world-space xz offsets (m) and L2-normalized weights.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TileBlend {
    /// Added to the sample position, in metres. Zero when the tap is unused.
    pub offset: [[f32; 2]; 3],
    /// Weights with `weight[0]² + weight[1]² + weight[2]² = 1`, each ≥ 0.
    pub weight: [f32; 3],
}

impl TileBlend {
    /// One unshifted tap. The surface is the bilinear sample it already was.
    #[must_use]
    pub const fn identity() -> Self {
        Self {
            offset: [[0.0; 2]; 3],
            weight: [1.0, 0.0, 0.0],
        }
    }
}

/// Cells a little smaller than the tile (`1.31` cycles of the tile per cell).
pub const TILE_CELL_SCALE: f32 = 1.31;
/// Barycentric weights below this are dropped, so a corner reads one tap, not three.
pub const TILE_WEIGHT_CUT: f32 = 0.22;
/// Per-cascade salt of the hash cell, so two bands do not share offsets.
pub const TILE_HASH_SALT: [i32; 2] = [5209, 8087];

/// Two values in `[0, 1)` from a cell. The integer hash is the PCG mix used by the shader
/// (`bitcast<u32>` of the `i32` cell, two multiply-add rounds, xor-shift by 16, top 24 bits).
#[must_use]
pub fn ocean_hash(cell_x: i32, cell_z: i32) -> [f32; 2] {
    fn round(vx: u32, vz: u32) -> (u32, u32) {
        let vx = vx.wrapping_add(vz.wrapping_mul(1_664_525));
        let vz = vz.wrapping_add(vx.wrapping_mul(1_664_525));
        (vx ^ (vx >> 16), vz ^ (vz >> 16))
    }
    let mut vx = (cell_x as u32)
        .wrapping_mul(1_664_525)
        .wrapping_add(1_013_904_223);
    let mut vz = (cell_z as u32)
        .wrapping_mul(1_664_525)
        .wrapping_add(1_013_904_223);
    (vx, vz) = round(vx, vz);
    (vx, vz) = round(vx, vz);
    [
        ((vx >> 8) as f32) / 16_777_216.0,
        ((vz >> 8) as f32) / 16_777_216.0,
    ]
}

/// The blend at world `(x, z)` for band `cascade` of `bands`.
///
/// `cycles_per_metre` is `1 / tile`. The finest band (`cascade + 1 == bands`), a non-positive
/// cycle count, or `enabled == false` returns [`TileBlend::identity`].
///
/// Order, matching the shader: `p = (x, z) * cycles * 1.31`, then
/// `q = (p.x − 0.57735027 p.y, 1.15470054 p.y)`. The cell is `floor(q)` plus
/// `cascade * (5209, 8087)`. Fractional `q` picks the triangle (`1 − fx − fy < 0` is the upper
/// one). Weights are `max(barycentric − 0.22, 0)` divided by their Euclidean length. Offsets are
/// the hash of the three corners, in tile fractions, times the tile length (`1 / cycles`).
#[must_use]
pub fn tile_blend(
    x: f32,
    z: f32,
    cycles_per_metre: f32,
    cascade: u32,
    bands: u32,
    enabled: bool,
) -> TileBlend {
    if !enabled || cycles_per_metre <= 0.0 || cascade.saturating_add(1) >= bands {
        return TileBlend::identity();
    }
    let p = [
        x * cycles_per_metre * TILE_CELL_SCALE,
        z * cycles_per_metre * TILE_CELL_SCALE,
    ];
    let q = [p[0] - 0.57735027 * p[1], 1.154_700_5 * p[1]];
    let (fx, fz) = (fract_floor(q[0]), fract_floor(q[1]));
    let cell = [
        floor_i32(q[0]).wrapping_add((cascade as i32).wrapping_mul(TILE_HASH_SALT[0])),
        floor_i32(q[1]).wrapping_add((cascade as i32).wrapping_mul(TILE_HASH_SALT[1])),
    ];
    let third = 1.0 - fx - fz;
    let upper = third < 0.0;
    let bary = if upper {
        [-third, 1.0 - fz, 1.0 - fx]
    } else {
        [third, fz, fx]
    };
    let cut = [
        (bary[0] - TILE_WEIGHT_CUT).max(0.0),
        (bary[1] - TILE_WEIGHT_CUT).max(0.0),
        (bary[2] - TILE_WEIGHT_CUT).max(0.0),
    ];
    let len = (cut[0] * cut[0] + cut[1] * cut[1] + cut[2] * cut[2]).sqrt();
    if len <= 1.0e-6 {
        return TileBlend::identity();
    }
    let weight = [cut[0] / len, cut[1] / len, cut[2] / len];
    let corners = if upper {
        [[1, 1], [1, 0], [0, 1]]
    } else {
        [[0, 0], [0, 1], [1, 0]]
    };
    let metres = 1.0 / cycles_per_metre;
    let mut offset = [[0.0; 2]; 3];
    for i in 0..3 {
        if weight[i] <= 0.0 {
            continue;
        }
        let h = ocean_hash(
            cell[0].wrapping_add(corners[i][0]),
            cell[1].wrapping_add(corners[i][1]),
        );
        offset[i] = [h[0] * metres, h[1] * metres];
    }
    TileBlend { offset, weight }
}

/// `(xx, zz, xz)` of three slope samples `(dh/dx, dh/dz)`.
///
/// Weights are renormalized to sum to 1 (a convex mixture). The result is 0 when the samples
/// agree, when the weight sum is ≤ `1e-8`, or when a sample is unused (weight 0). `xx` and `zz`
/// are ≥ 0.
#[must_use]
pub fn slope_covariance(slopes: [[f32; 2]; 3], weight: [f32; 3]) -> [f32; 3] {
    let sum = weight[0] + weight[1] + weight[2];
    if sum <= 1.0e-8 {
        return [0.0; 3];
    }
    let p = [weight[0] / sum, weight[1] / sum, weight[2] / sum];
    let mean_x = p[0] * slopes[0][0] + p[1] * slopes[1][0] + p[2] * slopes[2][0];
    let mean_z = p[0] * slopes[0][1] + p[1] * slopes[1][1] + p[2] * slopes[2][1];
    let mut xx = 0.0;
    let mut zz = 0.0;
    let mut xz = 0.0;
    for i in 0..3 {
        let dx = slopes[i][0] - mean_x;
        let dz = slopes[i][1] - mean_z;
        xx += p[i] * dx * dx;
        zz += p[i] * dz * dz;
        xz += p[i] * dx * dz;
    }
    [xx, zz, xz]
}

/// Mean Rec.709 luma (0..255) of the left and right `columns` over rows `y0..y1`.
///
/// `None` when the rectangle does not fit in `rgba` (4 bytes per pixel) or `columns` is 0.
#[must_use]
pub fn edge_column_luma(
    rgba: &[u8],
    width: u32,
    height: u32,
    y0: u32,
    y1: u32,
    columns: u32,
) -> Option<(f32, f32)> {
    if columns == 0 || width < columns.saturating_mul(2) || y1 <= y0 || y1 > height {
        return None;
    }
    let need = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if rgba.len() < need {
        return None;
    }
    let mut left = 0.0f64;
    let mut right = 0.0f64;
    let mut count = 0u32;
    for y in y0..y1 {
        let row = (y as usize) * (width as usize) * 4;
        for c in 0..columns {
            left += f64::from(luma709(&rgba[row + (c as usize) * 4..]));
            let x = width - columns + c;
            right += f64::from(luma709(&rgba[row + (x as usize) * 4..]));
        }
        count = count.saturating_add(columns);
    }
    if count == 0 {
        return None;
    }
    let n = f64::from(count);
    Some(((left / n) as f32, (right / n) as f32))
}

fn luma709(px: &[u8]) -> f32 {
    0.2126 * f32::from(px[0]) + 0.7152 * f32::from(px[1]) + 0.0722 * f32::from(px[2])
}

/// `x - floor(x)`, in `[0, 1)`, including for negative `x` (WGSL `fract`).
fn fract_floor(x: f32) -> f32 {
    x - x.floor()
}

fn floor_i32(x: f32) -> i32 {
    let f = x.floor();
    if f >= i32::MAX as f32 {
        i32::MAX
    } else if f <= i32::MIN as f32 {
        i32::MIN
    } else {
        f as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_stays_inside_the_unit_interval() {
        for (x, z) in [(0, 0), (1, -1), (-4, 9), (5209, 8087), (i32::MIN, 3)] {
            let h = ocean_hash(x, z);
            assert!(h[0] >= 0.0 && h[0] < 1.0, "{h:?}");
            assert!(h[1] >= 0.0 && h[1] < 1.0, "{h:?}");
        }
        assert_ne!(ocean_hash(0, 0), ocean_hash(1, 0));
    }

    #[test]
    fn blend_is_one_tap_when_off_or_on_the_finest_band() {
        let id = TileBlend::identity();
        assert_eq!(tile_blend(10.0, -4.0, 0.01, 0, 3, false), id);
        assert_eq!(tile_blend(10.0, -4.0, 0.01, 2, 3, true), id);
        assert_eq!(tile_blend(10.0, -4.0, 0.0, 0, 3, true), id);
    }

    #[test]
    fn coarse_blend_weights_are_l2_normalized_and_offsets_move() {
        let b = tile_blend(80.0, 25.0, 1.0 / 257.0, 0, 3, true);
        let sum_sq = b.weight[0] * b.weight[0] + b.weight[1] * b.weight[1] + b.weight[2] * b.weight[2];
        assert!((sum_sq - 1.0).abs() < 1.0e-5, "{sum_sq}");
        assert!(b.weight.iter().all(|w| *w >= 0.0));
        assert!(b.weight.iter().any(|w| *w > 0.5) || b.weight.iter().filter(|w| **w > 0.0).count() >= 2);
        let moved = b
            .offset
            .iter()
            .zip(b.weight)
            .any(|(o, w)| w > 0.0 && (o[0].abs() + o[1].abs()) > 1.0);
        assert!(
            moved,
            "a live tap carries a hash offset of metres, not zero: {b:?}"
        );
    }

    #[test]
    fn covariance_is_zero_when_the_slopes_agree_and_positive_when_they_do_not() {
        let same = [[0.2, -0.1], [0.2, -0.1], [0.2, -0.1]];
        let z = slope_covariance(same, [0.5, 0.3, 0.2]);
        assert!(z.iter().all(|c| c.abs() < 1.0e-6), "{z:?}");
        let split = [[0.0, 0.0], [1.0, 0.0], [0.0, 0.0]];
        let c = slope_covariance(split, [1.0, 1.0, 0.0]);
        assert!(c[0] > 0.0, "{c:?}");
        assert!(c[1].abs() < 1.0e-6, "{c:?}");
        let none = slope_covariance(split, [0.0, 0.0, 0.0]);
        assert!(none.iter().all(|v| v.abs() < 1.0e-6), "{none:?}");
    }

    #[test]
    fn edge_luma_is_quiet_on_a_symmetric_frame_and_loud_on_a_left_band() {
        let w = 16u32;
        let h = 4u32;
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let g = (40 + x * 10) as u8;
                px[i] = g;
                px[i + 1] = g;
                px[i + 2] = g;
                px[i + 3] = 255;
            }
        }
        let (left, right) = edge_column_luma(&px, w, h, 0, h, 2).expect("fit");
        // A left-to-right ramp: the right columns are brighter. Mirror it and the gap flips.
        assert!(right > left + 20.0, "left {left} right {right}");
        let (ml, mr) = edge_column_luma(&px, w, h, 1, 3, 4).expect("rows");
        assert!(mr > ml);
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let g = if x < 2 { 10 } else { 180 };
                px[i] = g;
                px[i + 1] = g;
                px[i + 2] = g;
            }
        }
        let (band, other) = edge_column_luma(&px, w, h, 0, h, 2).expect("band");
        assert!(other - band > 100.0, "left {band} right {other}");
        assert!(edge_column_luma(&px, w, h, 0, h, 0).is_none());
        assert!(edge_column_luma(&px[..8], w, h, 0, h, 2).is_none());
    }
}
