// SPDX-License-Identifier: MPL-2.0
//! Offline heightfield comparison, bilinear resampling and ranked pad candidates (ADR-12145).
//! All positions follow `GridFrame`; no PNG encoding, quantization or asset format changes occur.

use super::{GridFrame, OpError, require};
use serde::{Deserialize, Serialize};

/// Summary of `after - before`, in meters, over the same grid.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HeightDiff {
    /// Samples whose absolute delta exceeds the requested tolerance.
    pub changed_samples: usize,
    /// Largest absolute delta (including changes below tolerance).
    pub max_abs_m: f64,
    /// Local column and row of the first largest delta.
    pub max_at: [u32; 2],
    /// Mean signed delta, including changes below tolerance.
    pub mean_delta_m: f64,
    /// Root mean squared delta, including changes below tolerance.
    pub rms_delta_m: f64,
}

/// Compare two grids without rounding or suppressing sub-tolerance statistics.
///
/// # Errors
/// Invalid grids, heights or a negative/non-finite tolerance.
pub fn height_diff(
    frame: &GridFrame,
    before: &[f32],
    after: &[f32],
    tolerance_m: f64,
) -> Result<HeightDiff, OpError> {
    frame.check_heights(before)?;
    frame.check_heights(after)?;
    require(
        tolerance_m.is_finite() && tolerance_m >= 0.,
        "tolerance_m",
        "must be finite and nonnegative",
    )?;
    let _span = tracing::info_span!("terrain.height_diff", samples = before.len()).entered();
    let mut out = HeightDiff {
        changed_samples: 0,
        max_abs_m: 0.,
        max_at: [0, 0],
        mean_delta_m: 0.,
        rms_delta_m: 0.,
    };
    for (i, (&a, &b)) in before.iter().zip(after).enumerate() {
        let delta = f64::from(b) - f64::from(a);
        out.changed_samples += usize::from(delta.abs() > tolerance_m);
        if delta.abs() > out.max_abs_m {
            out.max_abs_m = delta.abs();
            out.max_at = [(i % frame.cols as usize) as u32, (i / frame.cols as usize) as u32];
        }
        out.mean_delta_m += delta;
        out.rms_delta_m += delta * delta;
    }
    out.mean_delta_m /= before.len() as f64;
    out.rms_delta_m = (out.rms_delta_m / before.len() as f64).sqrt();
    Ok(out)
}

/// Bilinearly sample `source` at the target's world positions; both far edges are inclusive.
/// This is interpolation, with no low-pass filter; downsampling can alias fine terrain detail.
///
/// # Errors
/// Invalid grids/heights, or any target position outside the source. Never extrapolates.
pub fn resample(source: &GridFrame, heights: &[f32], target: &GridFrame) -> Result<Vec<f32>, OpError> {
    source.check_heights(heights)?;
    target.check()?;
    source.with_first(source.first)?;
    target.with_first(target.first)?;
    let max = [f64::from(source.cols - 1), f64::from(source.rows - 1)];
    // Work relative to the source origin, avoiding cancellation when a small grid lives far
    // from world zero. Conversion roundoff at a shared far edge is clamped after admission.
    let ratio = [
        target.cell_m[0] / source.cell_m[0],
        target.cell_m[1] / source.cell_m[1],
    ];
    let base = [0, 1].map(|i| {
        (target.origin[i] - source.origin[i]) / source.cell_m[i] + f64::from(target.first[i]) * ratio[i]
            - f64::from(source.first[i])
    });
    let end = [
        base[0] + f64::from(target.cols - 1) * ratio[0],
        base[1] + f64::from(target.rows - 1) * ratio[1],
    ];
    let epsilon = 16.0 * f64::EPSILON * max[0].max(max[1]).max(1.0);
    require(
        base.iter().chain(&end).all(|v| v.is_finite())
            && base[0] >= -epsilon
            && base[1] >= -epsilon
            && end[0] <= max[0] + epsilon
            && end[1] <= max[1] + epsilon,
        "target",
        "must lie inside the source grid",
    )?;
    let _span = tracing::info_span!("terrain.resample", samples = target.len()).entered();
    let mut out = Vec::with_capacity(target.len());
    for r in 0..target.rows {
        for c in 0..target.cols {
            let u = (base[0] + f64::from(c) * ratio[0]).clamp(0.0, max[0]);
            let v = (base[1] + f64::from(r) * ratio[1]).clamp(0.0, max[1]);
            let c0 = (u.floor() as u32).min(source.cols - 1);
            let r0 = (v.floor() as u32).min(source.rows - 1);
            let c1 = (c0 + 1).min(source.cols - 1);
            let r1 = (r0 + 1).min(source.rows - 1);
            let at = |c: u32, r: u32| f64::from(heights[(r * source.cols + c) as usize]);
            let tx = u - f64::from(c0);
            let tz = v - f64::from(r0);
            let north = at(c0, r0) * (1. - tx) + at(c1, r0) * tx;
            let south = at(c0, r1) * (1. - tx) + at(c1, r1) * tx;
            out.push((north * (1. - tz) + south * tz) as f32);
        }
    }
    Ok(out)
}

/// Sample footprint, sampling stride and output limit of a pad search.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PadSearch {
    /// Width and height in samples, each at least two.
    pub size: [u32; 2],
    /// Candidate origins advance by this many samples on both axes (positive).
    pub stride: u32,
    /// Best candidates returned, 1..=256.
    pub limit: usize,
}

/// One proposed flat pad, ranked by RMS deviation from its mean elevation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PadCandidate {
    /// Local half-open sample rectangle.
    pub rect: [u32; 4],
    /// World center, `(x,z)` meters.
    pub center: [f64; 2],
    /// Proposed pad elevation, meters.
    pub height_m: f64,
    /// RMS deviation from mean height; zero is flat, lower ranks first.
    pub rms_deviation_m: f64,
}

/// Rank axis-aligned pad footprints with summed-area tables, O(samples + candidates × limit).
/// Ties use row then column. Candidates may overlap; placement remains the caller's decision.
/// Tables use a shared height offset to reduce cancellation for large altitude offsets.
///
/// # Errors
/// Invalid grid/heights/settings or over 4 million samples (bounded scratch allocation).
pub fn rank_pads(
    frame: &GridFrame,
    heights: &[f32],
    params: &PadSearch,
) -> Result<Vec<PadCandidate>, OpError> {
    frame.check_heights(heights)?;
    frame.with_first(frame.first)?;
    require(
        frame
            .position(0, 0)
            .iter()
            .chain(frame.position(frame.cols - 1, frame.rows - 1).iter())
            .all(|v| v.is_finite()),
        "frame",
        "world positions must be representable",
    )?;
    require(
        frame.len() <= 4_000_000,
        "grid",
        "pad analysis accepts at most 4 million samples",
    )?;
    require(
        params.size[0] >= 2
            && params.size[1] >= 2
            && params.size[0] <= frame.cols
            && params.size[1] <= frame.rows
            && params.stride > 0
            && (1..=256).contains(&params.limit),
        "pad",
        "need an in-grid footprint >= 2x2, positive stride and limit 1..=256",
    )?;
    let _span = tracing::info_span!("terrain.rank_pads", samples = heights.len()).entered();
    let cols = frame.cols as usize;
    let pitch = cols + 1;
    let count = pitch * (frame.rows as usize + 1);
    let mut sums = vec![0_f64; count];
    let mut squares = vec![0_f64; count];
    let offset = f64::from(heights[0]);
    for r in 0..frame.rows as usize {
        let (mut sum, mut square) = (0., 0.);
        for c in 0..cols {
            let h = f64::from(heights[r * cols + c]) - offset;
            sum += h;
            square += h * h;
            let i = (r + 1) * pitch + c + 1;
            sums[i] = sums[i - pitch] + sum;
            squares[i] = squares[i - pitch] + square;
        }
    }
    let [w, h] = params.size;
    let n = f64::from(w) * f64::from(h);
    let mut best: Vec<PadCandidate> = Vec::with_capacity(params.limit + 1);
    for r in (0..=frame.rows - h).step_by(params.stride as usize) {
        for c in (0..=frame.cols - w).step_by(params.stride as usize) {
            let sum_rect = |t: &[f64]| {
                let at = |x: u32, y: u32| t[y as usize * pitch + x as usize];
                at(c + w, r + h) - at(c, r + h) - at(c + w, r) + at(c, r)
            };
            let mean = sum_rect(&sums) / n;
            let rms = (sum_rect(&squares) / n - mean * mean).max(0.).sqrt();
            let p0 = frame.position(c, r);
            let p1 = frame.position(c + w - 1, r + h - 1);
            let candidate = PadCandidate {
                rect: [c, r, c + w, r + h],
                center: [(p0[0] + p1[0]) * 0.5, (p0[1] + p1[1]) * 0.5],
                height_m: mean + offset,
                rms_deviation_m: rms,
            };
            let cmp = |a: &PadCandidate, b: &PadCandidate| {
                a.rms_deviation_m
                    .total_cmp(&b.rms_deviation_m)
                    .then(a.rect[1].cmp(&b.rect[1]))
                    .then(a.rect[0].cmp(&b.rect[0]))
            };
            let i = best.partition_point(|p| cmp(p, &candidate).is_le());
            if i < params.limit {
                best.insert(i, candidate);
                best.truncate(params.limit);
            }
        }
    }
    Ok(best)
}

/// A conservative sample slope and walkability map from the steepest eight-neighbor link.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SlopeWalkability {
    /// Steepest absolute adjacent rise/run as degrees, row-major. Missing edge neighbors are skipped.
    pub degrees: Vec<f32>,
    /// Whether the steepest link at this sample is at or below the requested degree limit.
    pub walkable: Vec<bool>,
}

/// Build a slope/walkability map in world units. Unlike central differences, opposing steep
/// links cannot cancel at a ridge or trench. This is a conservative local heightfield check,
/// not a clearance, connectivity, body-radius or collision certificate.
///
/// # Errors
/// Invalid grid/heights, unrepresentable world spacing, or slope limit outside `[0,90)` degrees.
pub fn slope_walkability(
    frame: &GridFrame,
    heights: &[f32],
    max_slope_deg: f32,
) -> Result<SlopeWalkability, OpError> {
    frame.check_heights(heights)?;
    require(
        max_slope_deg.is_finite() && (0.0..90.0).contains(&max_slope_deg),
        "max_slope_deg",
        "must be in [0,90)",
    )?;
    let _span = tracing::info_span!("terrain.slope_walkability", samples = heights.len()).entered();
    let mut degrees = Vec::with_capacity(heights.len());
    for r in 0..frame.rows {
        for c in 0..frame.cols {
            let h = f64::from(heights[(r * frame.cols + c) as usize]);
            let mut rise = 0_f64;
            for nr in r.saturating_sub(1)..=(r + 1).min(frame.rows - 1) {
                for nc in c.saturating_sub(1)..=(c + 1).min(frame.cols - 1) {
                    if nr == r && nc == c {
                        continue;
                    }
                    let dx = (i64::from(nc) - i64::from(c)) as f64 * frame.cell_m[0];
                    let dz = (i64::from(nr) - i64::from(r)) as f64 * frame.cell_m[1];
                    let distance = dx.hypot(dz);
                    require(
                        distance.is_finite() && distance > 0.,
                        "cell_m",
                        "neighbor distance must be representable",
                    )?;
                    rise =
                        rise.max((f64::from(heights[(nr * frame.cols + nc) as usize]) - h).abs() / distance);
                }
            }
            degrees.push(regia_core::math::detmath::det_atan(rise as f32).to_degrees());
        }
    }
    let walkable = degrees.iter().map(|d| *d <= max_slope_deg).collect();
    Ok(SlopeWalkability { degrees, walkable })
}
