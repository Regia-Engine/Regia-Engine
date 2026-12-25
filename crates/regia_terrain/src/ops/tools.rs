// SPDX-License-Identifier: MPL-2.0
//! Offline heightfield comparison, antialiased resampling, foundation-safe pad scoring and
//! conservative slope/walkability maps (ADR-12145, ADR-16565).
//! All positions follow `GridFrame`; no PNG encoding, quantization or asset format changes occur.

use std::collections::VecDeque;

use super::{GridFrame, OpError, require};
use regia_core::math::detmath::{det_atan, det_sin};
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

/// Resampling kernel used by [`resample_with_filter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ResampleFilter {
    /// Scaled Bartlett/tent low-pass filter (`support = max(ratio, 1.0)` per axis).
    /// Reduces identically to bilinear interpolation when upsampling or at 1:1 scale, and
    /// suppresses Nyquist aliasing without ringing or overshoot when downsampling.
    #[default]
    Triangle,
    /// Three-lobe Lanczos windowed-sinc low-pass filter (`support = 3 * max(ratio, 1.0)` per
    /// axis), evaluated with [`regia_core::math::detmath::det_sin`] for deterministic results.
    Lanczos3,
    /// Unfiltered bilinear interpolation (may alias high-frequency terrain when downsampling).
    Bilinear,
}

/// Resample `source` onto `target`'s world positions with an antialiased separable low-pass
/// filter ([`ResampleFilter::Triangle`]); both far edges are inclusive.
///
/// When upsampling or at 1:1 scale on an axis (`target.cell_m[i] <= source.cell_m[i]`), this
/// reduces identically to bilinear interpolation. When downsampling (`target.cell_m[i] >
/// source.cell_m[i]`), the filter support scales proportionally to the step ratio to prevent
/// Nyquist aliasing without introducing ringing overshoot.
///
/// # Errors
/// Invalid grids/heights, or any target position outside the source. Never extrapolates.
pub fn resample(source: &GridFrame, heights: &[f32], target: &GridFrame) -> Result<Vec<f32>, OpError> {
    resample_with_filter(source, heights, target, ResampleFilter::Triangle)
}

/// Resample `source` onto `target`'s world positions using an explicit [`ResampleFilter`].
/// Both far edges are inclusive and extrapolation is refused.
///
/// Runs as two separable 1D passes in `f64`, choosing the pass order whose intermediate buffer
/// is smaller (`<= max(source.len(), target.len())`).
///
/// # Errors
/// Invalid grids/heights, or any target position outside the source. Never extrapolates.
pub fn resample_with_filter(
    source: &GridFrame,
    heights: &[f32],
    target: &GridFrame,
    filter: ResampleFilter,
) -> Result<Vec<f32>, OpError> {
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

    let x_plan = build_axis_plan(source.cols as usize, target.cols, base[0], ratio[0], filter);
    let z_plan = build_axis_plan(source.rows as usize, target.rows, base[1], ratio[1], filter);

    let src_cols = source.cols as usize;
    let dst_cols = target.cols as usize;
    let dst_rows = target.rows as usize;
    let active_rows = z_plan.max_src - z_plan.min_src + 1;
    let active_cols = x_plan.max_src - x_plan.min_src + 1;

    let mut out = vec![0.0_f32; target.len()];
    if active_rows * dst_cols <= dst_rows * active_cols {
        // Pass 1: filter X over active source rows; Pass 2: filter Z into target.
        let mut tmp = vec![0.0_f64; active_rows * dst_cols];
        for (ri, src_r) in (z_plan.min_src..=z_plan.max_src).enumerate() {
            let src_row = &heights[src_r * src_cols..(src_r + 1) * src_cols];
            let dst_row = &mut tmp[ri * dst_cols..(ri + 1) * dst_cols];
            for (tc, tap) in x_plan.taps.iter().enumerate() {
                let mut acc = 0.0_f64;
                for k in 0..tap.len {
                    acc += x_plan.weights[tap.offset + k] * f64::from(src_row[tap.start + k]);
                }
                dst_row[tc] = acc;
            }
        }
        for (tr, tap) in z_plan.taps.iter().enumerate() {
            let out_row = &mut out[tr * dst_cols..(tr + 1) * dst_cols];
            for (tc, dst) in out_row.iter_mut().enumerate() {
                let mut acc = 0.0_f64;
                for k in 0..tap.len {
                    let row_idx = tap.start + k - z_plan.min_src;
                    acc += z_plan.weights[tap.offset + k] * tmp[row_idx * dst_cols + tc];
                }
                *dst = acc as f32;
            }
        }
    } else {
        // Pass 1: filter Z over active source columns; Pass 2: filter X into target.
        let mut tmp = vec![0.0_f64; dst_rows * active_cols];
        for (tr, tap) in z_plan.taps.iter().enumerate() {
            let tmp_row = &mut tmp[tr * active_cols..(tr + 1) * active_cols];
            for (ci, src_c) in (x_plan.min_src..=x_plan.max_src).enumerate() {
                let mut acc = 0.0_f64;
                for k in 0..tap.len {
                    let src_r = tap.start + k;
                    acc += z_plan.weights[tap.offset + k] * f64::from(heights[src_r * src_cols + src_c]);
                }
                tmp_row[ci] = acc;
            }
        }
        for tr in 0..dst_rows {
            let tmp_row = &tmp[tr * active_cols..(tr + 1) * active_cols];
            let out_row = &mut out[tr * dst_cols..(tr + 1) * dst_cols];
            for (tc, tap) in x_plan.taps.iter().enumerate() {
                let mut acc = 0.0_f64;
                for k in 0..tap.len {
                    acc += x_plan.weights[tap.offset + k] * tmp_row[tap.start + k - x_plan.min_src];
                }
                out_row[tc] = acc as f32;
            }
        }
    }
    Ok(out)
}

struct AxisTap {
    start: usize,
    offset: usize,
    len: usize,
}

struct AxisPlan {
    taps: Vec<AxisTap>,
    weights: Vec<f64>,
    min_src: usize,
    max_src: usize,
}

fn build_axis_plan(src_len: usize, dst_len: u32, base: f64, ratio: f64, filter: ResampleFilter) -> AxisPlan {
    let max_u = (src_len - 1) as f64;
    let mut taps = Vec::with_capacity(dst_len as usize);
    let mut weights = Vec::new();
    let mut min_src = src_len - 1;
    let mut max_src = 0_usize;

    let use_bilinear = matches!(filter, ResampleFilter::Bilinear)
        || (matches!(filter, ResampleFilter::Triangle) && ratio <= 1.0);

    for i in 0..dst_len {
        let u = (base + f64::from(i) * ratio).clamp(0.0, max_u);
        let offset = weights.len();
        if use_bilinear {
            let i0 = (u.floor() as usize).min(src_len - 1);
            let i1 = (i0 + 1).min(src_len - 1);
            let t = u - i0 as f64;
            if i0 == i1 {
                weights.push(1.0);
                taps.push(AxisTap {
                    start: i0,
                    offset,
                    len: 1,
                });
                min_src = min_src.min(i0);
                max_src = max_src.max(i0);
            } else {
                weights.push(1.0 - t);
                weights.push(t);
                taps.push(AxisTap {
                    start: i0,
                    offset,
                    len: 2,
                });
                min_src = min_src.min(i0);
                max_src = max_src.max(i1);
            }
            continue;
        }

        let scale = ratio.max(1.0);
        let support = match filter {
            ResampleFilter::Triangle => scale,
            ResampleFilter::Lanczos3 => 3.0 * scale,
            ResampleFilter::Bilinear => 1.0,
        };
        let lo = (u - support).ceil().max(0.0) as usize;
        let hi = (u + support).floor().min(max_u) as usize;
        let mut wsum = 0.0_f64;
        if lo <= hi {
            for k in lo..=hi {
                let d = (k as f64 - u).abs() / scale;
                let w = match filter {
                    ResampleFilter::Triangle => (1.0 - d).max(0.0),
                    ResampleFilter::Lanczos3 => lanczos3_weight(d),
                    ResampleFilter::Bilinear => (1.0 - d).max(0.0),
                };
                weights.push(w);
                wsum += w;
            }
        }
        if wsum.abs() > 1e-15 {
            for w in &mut weights[offset..] {
                *w /= wsum;
            }
            let len = hi - lo + 1;
            taps.push(AxisTap {
                start: lo,
                offset,
                len,
            });
            min_src = min_src.min(lo);
            max_src = max_src.max(hi);
        } else {
            weights.truncate(offset);
            let nearest = (u.round() as usize).min(src_len - 1);
            weights.push(1.0);
            taps.push(AxisTap {
                start: nearest,
                offset,
                len: 1,
            });
            min_src = min_src.min(nearest);
            max_src = max_src.max(nearest);
        }
    }

    AxisPlan {
        taps,
        weights,
        min_src,
        max_src,
    }
}

#[inline]
fn lanczos3_weight(d: f64) -> f64 {
    if d >= 3.0 {
        return 0.0;
    }
    if d <= 1e-12 {
        return 1.0;
    }
    det_sinc(d) * det_sinc(d / 3.0)
}

#[inline]
fn det_sinc(x: f64) -> f64 {
    let px = std::f64::consts::PI * x;
    f64::from(det_sin(px as f32)) / px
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

/// Foundation stability limits used by [`rank_pads_safe`] and [`score_pad_foundation`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FoundationSafety {
    /// Maximum allowable steepest 8-neighbor slope inside the pad footprint, degrees in `(0, 90)`.
    pub max_interior_slope_deg: f32,
    /// Maximum allowable steepest 8-neighbor slope in the surrounding apron collar, degrees in
    /// `(0, 90)`.
    pub max_apron_slope_deg: f32,
    /// Maximum allowable cut or fill depth (`max |h - pad_height|`) inside the pad, meters `>= 0`.
    pub max_cut_fill_m: f64,
    /// Maximum allowable elevation step (`max |h - pad_height|`) in the apron collar, meters `>= 0`.
    pub max_apron_step_m: f64,
    /// Width of the surrounding stability apron in samples, `0..=32`.
    pub apron_samples: u32,
    /// Require the full apron collar to lie inside the heightfield grid for a pad to be safe.
    pub require_full_apron: bool,
    /// Exclude unsafe pads instead of ranking them below safe pads.
    pub reject_unsafe: bool,
}

impl Default for FoundationSafety {
    fn default() -> Self {
        Self {
            max_interior_slope_deg: 15.0,
            max_apron_slope_deg: 25.0,
            max_cut_fill_m: 1.5,
            max_apron_step_m: 3.0,
            apron_samples: 1,
            require_full_apron: false,
            reject_unsafe: false,
        }
    }
}

impl FoundationSafety {
    /// Validate every threshold and bound.
    fn check(&self) -> Result<(), OpError> {
        require(
            self.max_interior_slope_deg.is_finite()
                && self.max_interior_slope_deg > 0.0
                && self.max_interior_slope_deg < 90.0,
            "max_interior_slope_deg",
            "must be finite and in (0, 90)",
        )?;
        require(
            self.max_apron_slope_deg.is_finite()
                && self.max_apron_slope_deg > 0.0
                && self.max_apron_slope_deg < 90.0,
            "max_apron_slope_deg",
            "must be finite and in (0, 90)",
        )?;
        require(
            self.max_cut_fill_m.is_finite() && self.max_cut_fill_m >= 0.0,
            "max_cut_fill_m",
            "must be finite and nonnegative",
        )?;
        require(
            self.max_apron_step_m.is_finite() && self.max_apron_step_m >= 0.0,
            "max_apron_step_m",
            "must be finite and nonnegative",
        )?;
        require(
            self.apron_samples <= 32,
            "apron_samples",
            "must be at most 32 samples",
        )?;
        Ok(())
    }
}

/// Foundation stability measurements for one candidate pad footprint.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct FoundationMetrics {
    /// Largest absolute cut or fill depth from `height_m` inside the pad, meters.
    pub max_cut_fill_m: f64,
    /// Steepest 8-neighbor link slope inside the pad footprint, degrees.
    pub interior_max_slope_deg: f32,
    /// Steepest 8-neighbor link slope in the surrounding apron collar (including pad-border
    /// links), degrees.
    pub apron_max_slope_deg: f32,
    /// Largest absolute elevation step from `height_m` inside the apron collar, meters.
    pub apron_max_step_m: f64,
    /// Whether the requested apron collar fits completely inside the heightfield grid.
    pub has_full_apron: bool,
    /// Whether every configured [`FoundationSafety`] threshold passes.
    pub safe: bool,
    /// Deterministic composite safety score in `[0.0, 1.0]` (`1.0` is completely flat interior
    /// and apron; higher ranks first).
    pub safety_score: f64,
}

/// One proposed flat pad, ranked by foundation safety and RMS deviation from its mean elevation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PadCandidate {
    /// Local half-open sample rectangle.
    pub rect: [u32; 4],
    /// World center, `(x,z)` meters.
    pub center: [f64; 2],
    /// Proposed pad elevation, meters.
    pub height_m: f64,
    /// RMS deviation from mean height; zero is flat.
    pub rms_deviation_m: f64,
}

/// A pad candidate paired with its [`FoundationMetrics`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScoredPadCandidate {
    /// Footprint geometry, mean elevation and RMS flatness.
    #[serde(flatten)]
    pub pad: PadCandidate,
    /// Foundation stability and safety assessment.
    pub foundation: FoundationMetrics,
}

/// Rank axis-aligned pad footprints by foundation safety (using [`FoundationSafety::default`]),
/// then RMS deviation, then row and column.
///
/// Safe pads always rank ahead of unsafe cliff-edge or steep/sinkhole pads. Candidates may
/// overlap; use [`rank_pads_safe`] to customize safety limits or reject unsafe candidates.
///
/// # Errors
/// Invalid grid/heights/settings or over 4 million samples (bounded scratch allocation).
pub fn rank_pads(
    frame: &GridFrame,
    heights: &[f32],
    params: &PadSearch,
) -> Result<Vec<PadCandidate>, OpError> {
    let scored = rank_pads_safe(frame, heights, params, &FoundationSafety::default())?;
    Ok(scored.into_iter().map(|c| c.pad).collect())
}

/// Rank axis-aligned pad footprints with full [`FoundationMetrics`] under explicit
/// [`FoundationSafety`] limits, in `O(samples + candidates × limit)` time using summed-area
/// tables and monotonic-deque 2D sliding-window extrema.
///
/// Ordering: safe pads before unsafe pads, then higher `safety_score`, then lower
/// `rms_deviation_m`, then row and column. When `safety.reject_unsafe` is `true`, unsafe
/// candidates are omitted.
///
/// # Errors
/// Invalid grid/heights/settings/safety thresholds or over 4 million samples.
pub fn rank_pads_safe(
    frame: &GridFrame,
    heights: &[f32],
    params: &PadSearch,
    safety: &FoundationSafety,
) -> Result<Vec<ScoredPadCandidate>, OpError> {
    frame.check_heights(heights)?;
    frame.with_first(frame.first)?;
    safety.check()?;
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
    let _span = tracing::info_span!("terrain.rank_pads_safe", samples = heights.len()).entered();

    let cols = frame.cols as usize;
    let rows = frame.rows as usize;
    let pitch = cols + 1;
    let count = pitch * (rows + 1);
    let mut sums = vec![0_f64; count];
    let mut squares = vec![0_f64; count];
    let mut heights_f64 = Vec::with_capacity(heights.len());
    let offset = f64::from(heights[0]);
    for r in 0..rows {
        let (mut sum, mut square) = (0., 0.);
        for c in 0..cols {
            let hf = f64::from(heights[r * cols + c]);
            heights_f64.push(hf);
            let h = hf - offset;
            sum += h;
            square += h * h;
            let i = (r + 1) * pitch + c + 1;
            sums[i] = sums[i - pitch] + sum;
            squares[i] = squares[i - pitch] + square;
        }
    }

    let edges = EdgeRises::build(frame, &heights_f64)?;
    let w = params.size[0] as usize;
    let h = params.size[1] as usize;
    let m = safety.apron_samples as usize;

    // Precompute O(rows * cols) interior 2D sliding-window extrema for height and 8-neighbor rises.
    let int_out_cols = cols - w + 1;
    let int_h_min = sliding_extrema_2d(&heights_f64, cols, rows, w, h, false);
    let int_h_max = sliding_extrema_2d(&heights_f64, cols, rows, w, h, true);
    let int_eh_max = sliding_extrema_2d(&edges.eh, cols - 1, rows, w - 1, h, true);
    let int_ev_max = sliding_extrema_2d(&edges.ev, cols, rows - 1, w, h - 1, true);
    let int_ed_max = sliding_extrema_2d(&edges.ed, cols - 1, rows - 1, w - 1, h - 1, true);

    // Precompute O(rows * cols) full-apron strip sliding-window tables when full aprons fit.
    let full_apron_tables = if m > 0 && w + 2 * m <= cols && h + 2 * m <= rows {
        Some(ApronTables::build(&heights_f64, &edges, cols, rows, w, h, m))
    } else {
        None
    };

    let n = (w * h) as f64;
    let mut best: Vec<ScoredPadCandidate> = Vec::with_capacity(params.limit + 1);
    for r in (0..=rows - h).step_by(params.stride as usize) {
        for c in (0..=cols - w).step_by(params.stride as usize) {
            let has_full_apron = m == 0 || (c >= m && r >= m && c + w + m <= cols && r + h + m <= rows);
            if safety.reject_unsafe && safety.require_full_apron && !has_full_apron {
                continue;
            }
            let sum_rect = |t: &[f64]| {
                let at = |x: usize, y: usize| t[y * pitch + x];
                at(c + w, r + h) - at(c, r + h) - at(c + w, r) + at(c, r)
            };
            let mean = sum_rect(&sums) / n;
            let height_m = mean + offset;
            let rms = (sum_rect(&squares) / n - mean * mean).max(0.0).sqrt();

            let idx = r * int_out_cols + c;
            let min_h = int_h_min[idx];
            let max_h = int_h_max[idx];
            let max_cut_fill_m = (height_m - min_h).max(max_h - height_m).max(0.0);
            let int_rise = int_eh_max[idx].max(int_ev_max[idx]).max(int_ed_max[idx]);
            let interior_max_slope_deg = det_atan(int_rise as f32).to_degrees();

            let (apron_max_step_m, apron_max_slope_deg) = if m == 0 {
                (0.0, 0.0)
            } else if has_full_apron && let Some(tables) = &full_apron_tables {
                tables.query(c, r, height_m)
            } else {
                apron_direct(
                    &heights_f64,
                    &edges,
                    ApronQuery {
                        cols,
                        rows,
                        c0: c,
                        r0: r,
                        w,
                        h,
                        m,
                        height_m,
                    },
                )
            };

            let foundation = evaluate_foundation(
                rms,
                max_cut_fill_m,
                interior_max_slope_deg,
                apron_max_slope_deg,
                apron_max_step_m,
                has_full_apron,
                safety,
            );
            if safety.reject_unsafe && !foundation.safe {
                continue;
            }

            let c_u32 = c as u32;
            let r_u32 = r as u32;
            let p0 = frame.position(c_u32, r_u32);
            let p1 = frame.position(c_u32 + params.size[0] - 1, r_u32 + params.size[1] - 1);
            let candidate = ScoredPadCandidate {
                pad: PadCandidate {
                    rect: [c_u32, r_u32, c_u32 + params.size[0], r_u32 + params.size[1]],
                    center: [(p0[0] + p1[0]) * 0.5, (p0[1] + p1[1]) * 0.5],
                    height_m,
                    rms_deviation_m: rms,
                },
                foundation,
            };
            let i = best.partition_point(|p| cmp_scored_pad(p, &candidate).is_le());
            if i < params.limit {
                best.insert(i, candidate);
                best.truncate(params.limit);
            }
        }
    }
    Ok(best)
}

/// Evaluate [`FoundationMetrics`] for a single local half-open rectangle `[c0, r0, c1, r1)` at
/// proposed elevation `height_m`.
///
/// # Errors
/// Invalid grid/heights, non-finite `height_m`, invalid `safety`, or out-of-bounds/too-small `rect`.
pub fn score_pad_foundation(
    frame: &GridFrame,
    heights: &[f32],
    rect: [u32; 4],
    height_m: f64,
    safety: &FoundationSafety,
) -> Result<FoundationMetrics, OpError> {
    frame.check_heights(heights)?;
    safety.check()?;
    require(height_m.is_finite(), "height_m", "must be finite")?;
    let [c0, r0, c1, r1] = rect;
    require(
        c1 > c0 + 1 && r1 > r0 + 1 && c1 <= frame.cols && r1 <= frame.rows,
        "rect",
        "must be an in-grid rectangle of at least 2x2 samples",
    )?;
    let cols = frame.cols as usize;
    let rows = frame.rows as usize;
    let heights_f64: Vec<f64> = heights.iter().map(|&h| f64::from(h)).collect();
    let edges = EdgeRises::build(frame, &heights_f64)?;

    let (c0, r0, c1, r1) = (c0 as usize, r0 as usize, c1 as usize, r1 as usize);
    let w = c1 - c0;
    let h = r1 - r0;
    let n = (w * h) as f64;
    let mut mean = 0.0_f64;
    let mut min_h = f64::INFINITY;
    let mut max_h = f64::NEG_INFINITY;
    for r in r0..r1 {
        for c in c0..c1 {
            let v = heights_f64[r * cols + c];
            mean += v;
            min_h = min_h.min(v);
            max_h = max_h.max(v);
        }
    }
    mean /= n;
    let mut sq_sum = 0.0_f64;
    for r in r0..r1 {
        for c in c0..c1 {
            let d = heights_f64[r * cols + c] - mean;
            sq_sum += d * d;
        }
    }
    let rms = (sq_sum / n).sqrt();
    let max_cut_fill_m = (height_m - min_h).max(max_h - height_m).max(0.0);

    let mut int_rise = 0.0_f64;
    for r in r0..r1 {
        for c in c0..c1 - 1 {
            int_rise = int_rise.max(edges.eh[r * (cols - 1) + c]);
        }
    }
    for r in r0..r1 - 1 {
        for c in c0..c1 {
            int_rise = int_rise.max(edges.ev[r * cols + c]);
        }
    }
    for r in r0..r1 - 1 {
        for c in c0..c1 - 1 {
            int_rise = int_rise.max(edges.ed[r * (cols - 1) + c]);
        }
    }
    let interior_max_slope_deg = det_atan(int_rise as f32).to_degrees();

    let m = safety.apron_samples as usize;
    let has_full_apron = m == 0 || (c0 >= m && r0 >= m && c1 + m <= cols && r1 + m <= rows);
    let (apron_max_step_m, apron_max_slope_deg) = if m == 0 {
        (0.0, 0.0)
    } else {
        apron_direct(
            &heights_f64,
            &edges,
            ApronQuery {
                cols,
                rows,
                c0,
                r0,
                w,
                h,
                m,
                height_m,
            },
        )
    };
    Ok(evaluate_foundation(
        rms,
        max_cut_fill_m,
        interior_max_slope_deg,
        apron_max_slope_deg,
        apron_max_step_m,
        has_full_apron,
        safety,
    ))
}

fn cmp_scored_pad(a: &ScoredPadCandidate, b: &ScoredPadCandidate) -> std::cmp::Ordering {
    b.foundation
        .safe
        .cmp(&a.foundation.safe)
        .then_with(|| b.foundation.safety_score.total_cmp(&a.foundation.safety_score))
        .then_with(|| a.pad.rms_deviation_m.total_cmp(&b.pad.rms_deviation_m))
        .then_with(|| a.pad.rect[1].cmp(&b.pad.rect[1]))
        .then_with(|| a.pad.rect[0].cmp(&b.pad.rect[0]))
}

fn evaluate_foundation(
    rms_deviation_m: f64,
    max_cut_fill_m: f64,
    interior_max_slope_deg: f32,
    apron_max_slope_deg: f32,
    apron_max_step_m: f64,
    has_full_apron: bool,
    safety: &FoundationSafety,
) -> FoundationMetrics {
    let safe = interior_max_slope_deg <= safety.max_interior_slope_deg
        && apron_max_slope_deg <= safety.max_apron_slope_deg
        && max_cut_fill_m <= safety.max_cut_fill_m
        && apron_max_step_m <= safety.max_apron_step_m
        && (!safety.require_full_apron || has_full_apron);

    let norm_limit = |val: f64, limit: f64| {
        if limit > 0.0 {
            val / limit
        } else if val == 0.0 {
            0.0
        } else {
            f64::INFINITY
        }
    };
    let r_int_slope = f64::from(interior_max_slope_deg) / f64::from(safety.max_interior_slope_deg);
    let r_apron_slope = f64::from(apron_max_slope_deg) / f64::from(safety.max_apron_slope_deg);
    let r_cut_fill = norm_limit(max_cut_fill_m, safety.max_cut_fill_m);
    let r_apron_step = norm_limit(apron_max_step_m, safety.max_apron_step_m);
    let r_rms = norm_limit(rms_deviation_m, safety.max_cut_fill_m);
    let r_border = if safety.require_full_apron && !has_full_apron {
        1.0
    } else {
        0.0
    };
    let hazard = 0.30 * r_int_slope
        + 0.25 * r_apron_slope
        + 0.20 * r_cut_fill
        + 0.15 * r_apron_step
        + 0.10 * r_rms
        + r_border;
    let safety_score = if hazard.is_finite() {
        1.0 / (1.0 + hazard)
    } else {
        0.0
    };

    FoundationMetrics {
        max_cut_fill_m,
        interior_max_slope_deg,
        apron_max_slope_deg,
        apron_max_step_m,
        has_full_apron,
        safe,
        safety_score,
    }
}

struct EdgeRises {
    eh: Vec<f64>,
    ev: Vec<f64>,
    ed: Vec<f64>,
}

impl EdgeRises {
    fn build(frame: &GridFrame, heights: &[f64]) -> Result<Self, OpError> {
        let cols = frame.cols as usize;
        let rows = frame.rows as usize;
        let dx = frame.cell_m[0];
        let dz = frame.cell_m[1];
        let diag = dx.hypot(dz);
        require(
            dx.is_finite() && dx > 0.0 && dz.is_finite() && dz > 0.0 && diag.is_finite() && diag > 0.0,
            "cell_m",
            "neighbor distance must be representable",
        )?;
        let mut eh = Vec::with_capacity((cols - 1) * rows);
        for r in 0..rows {
            for c in 0..cols - 1 {
                eh.push((heights[r * cols + c + 1] - heights[r * cols + c]).abs() / dx);
            }
        }
        let mut ev = Vec::with_capacity(cols * (rows - 1));
        for r in 0..rows - 1 {
            for c in 0..cols {
                ev.push((heights[(r + 1) * cols + c] - heights[r * cols + c]).abs() / dz);
            }
        }
        let mut ed = Vec::with_capacity((cols - 1) * (rows - 1));
        for r in 0..rows - 1 {
            for c in 0..cols - 1 {
                let d1 = (heights[(r + 1) * cols + c + 1] - heights[r * cols + c]).abs();
                let d2 = (heights[(r + 1) * cols + c] - heights[r * cols + c + 1]).abs();
                ed.push(d1.max(d2) / diag);
            }
        }
        Ok(Self { eh, ev, ed })
    }
}

struct ApronTables {
    w: usize,
    h: usize,
    m: usize,
    // Height strips
    h_ns_min: Vec<f64>,
    h_ns_max: Vec<f64>,
    h_ns_cols: usize,
    h_we_min: Vec<f64>,
    h_we_max: Vec<f64>,
    h_we_cols: usize,
    // Horizontal-edge rise strips
    eh_ns: Vec<f64>,
    eh_ns_cols: usize,
    eh_we: Vec<f64>,
    eh_we_cols: usize,
    // Vertical-edge rise strips
    ev_ns: Vec<f64>,
    ev_ns_cols: usize,
    ev_we: Vec<f64>,
    ev_we_cols: usize,
    // Diagonal-cell rise strips
    ed_ns: Vec<f64>,
    ed_ns_cols: usize,
    ed_we: Vec<f64>,
    ed_we_cols: usize,
}

impl ApronTables {
    fn build(
        heights: &[f64],
        edges: &EdgeRises,
        cols: usize,
        rows: usize,
        w: usize,
        h: usize,
        m: usize,
    ) -> Self {
        let h_ns_w = w + 2 * m;
        let h_ns_cols = cols - h_ns_w + 1;
        let h_we_cols = cols - m + 1;
        let eh_ns_w = w + 2 * m - 1;
        let eh_ns_cols = (cols - 1) - eh_ns_w + 1;
        let eh_we_cols = (cols - 1) - m + 1;
        let ev_ns_cols = cols - h_ns_w + 1;
        let ev_we_cols = cols - m + 1;
        let ed_ns_cols = (cols - 1) - eh_ns_w + 1;
        let ed_we_cols = (cols - 1) - m + 1;

        Self {
            w,
            h,
            m,
            h_ns_min: sliding_extrema_2d(heights, cols, rows, h_ns_w, m, false),
            h_ns_max: sliding_extrema_2d(heights, cols, rows, h_ns_w, m, true),
            h_ns_cols,
            h_we_min: sliding_extrema_2d(heights, cols, rows, m, h, false),
            h_we_max: sliding_extrema_2d(heights, cols, rows, m, h, true),
            h_we_cols,
            eh_ns: sliding_extrema_2d(&edges.eh, cols - 1, rows, eh_ns_w, m, true),
            eh_ns_cols,
            eh_we: sliding_extrema_2d(&edges.eh, cols - 1, rows, m, h, true),
            eh_we_cols,
            ev_ns: sliding_extrema_2d(&edges.ev, cols, rows - 1, h_ns_w, m, true),
            ev_ns_cols,
            ev_we: sliding_extrema_2d(&edges.ev, cols, rows - 1, m, h - 1, true),
            ev_we_cols,
            ed_ns: sliding_extrema_2d(&edges.ed, cols - 1, rows - 1, eh_ns_w, m, true),
            ed_ns_cols,
            ed_we: sliding_extrema_2d(&edges.ed, cols - 1, rows - 1, m, h - 1, true),
            ed_we_cols,
        }
    }

    fn query(&self, c: usize, r: usize, height_m: f64) -> (f64, f32) {
        let (w, h, m) = (self.w, self.h, self.m);
        let ac0 = c - m;
        let ar0 = r - m;

        let min_h = self.h_ns_min[ar0 * self.h_ns_cols + ac0]
            .min(self.h_ns_min[(r + h) * self.h_ns_cols + ac0])
            .min(self.h_we_min[r * self.h_we_cols + ac0])
            .min(self.h_we_min[r * self.h_we_cols + (c + w)]);
        let max_h = self.h_ns_max[ar0 * self.h_ns_cols + ac0]
            .max(self.h_ns_max[(r + h) * self.h_ns_cols + ac0])
            .max(self.h_we_max[r * self.h_we_cols + ac0])
            .max(self.h_we_max[r * self.h_we_cols + (c + w)]);
        let step_m = (height_m - min_h).max(max_h - height_m).max(0.0);

        let eh_rise = self.eh_ns[ar0 * self.eh_ns_cols + ac0]
            .max(self.eh_ns[(r + h) * self.eh_ns_cols + ac0])
            .max(self.eh_we[r * self.eh_we_cols + ac0])
            .max(self.eh_we[r * self.eh_we_cols + (c + w - 1)]);
        let ev_rise = self.ev_ns[ar0 * self.ev_ns_cols + ac0]
            .max(self.ev_ns[(r + h - 1) * self.ev_ns_cols + ac0])
            .max(self.ev_we[r * self.ev_we_cols + ac0])
            .max(self.ev_we[r * self.ev_we_cols + (c + w)]);
        let ed_rise = self.ed_ns[ar0 * self.ed_ns_cols + ac0]
            .max(self.ed_ns[(r + h - 1) * self.ed_ns_cols + ac0])
            .max(self.ed_we[r * self.ed_we_cols + ac0])
            .max(self.ed_we[r * self.ed_we_cols + (c + w - 1)]);
        let slope_deg = det_atan(eh_rise.max(ev_rise).max(ed_rise) as f32).to_degrees();
        (step_m, slope_deg)
    }
}

struct ApronQuery {
    cols: usize,
    rows: usize,
    c0: usize,
    r0: usize,
    w: usize,
    h: usize,
    m: usize,
    height_m: f64,
}

/// Direct evaluation of apron step and slope for grid-clipped candidates and single-pad scoring.
fn apron_direct(heights: &[f64], edges: &EdgeRises, q: ApronQuery) -> (f64, f32) {
    let ApronQuery {
        cols,
        rows,
        c0,
        r0,
        w,
        h,
        m,
        height_m,
    } = q;
    let c1 = c0 + w;
    let r1 = r0 + h;
    let ac0 = c0.saturating_sub(m);
    let ar0 = r0.saturating_sub(m);
    let ac1 = (c1 + m).min(cols);
    let ar1 = (r1 + m).min(rows);

    let mut step_m = 0.0_f64;
    for r in ar0..ar1 {
        for c in ac0..ac1 {
            if (r0..r1).contains(&r) && (c0..c1).contains(&c) {
                continue;
            }
            step_m = step_m.max((heights[r * cols + c] - height_m).abs());
        }
    }

    let mut rise = 0.0_f64;
    // Horizontal edges in expanded box outside interior [c0..c1-1) x [r0..r1).
    for r in ar0..ar1 {
        for c in ac0..ac1.saturating_sub(1) {
            if (r0..r1).contains(&r) && (c0..c1 - 1).contains(&c) {
                continue;
            }
            rise = rise.max(edges.eh[r * (cols - 1) + c]);
        }
    }
    // Vertical edges in expanded box outside interior [c0..c1) x [r0..r1-1).
    for r in ar0..ar1.saturating_sub(1) {
        for c in ac0..ac1 {
            if (r0..r1 - 1).contains(&r) && (c0..c1).contains(&c) {
                continue;
            }
            rise = rise.max(edges.ev[r * cols + c]);
        }
    }
    // Diagonal cells in expanded box outside interior [c0..c1-1) x [r0..r1-1).
    for r in ar0..ar1.saturating_sub(1) {
        for c in ac0..ac1.saturating_sub(1) {
            if (r0..r1 - 1).contains(&r) && (c0..c1 - 1).contains(&c) {
                continue;
            }
            rise = rise.max(edges.ed[r * (cols - 1) + c]);
        }
    }

    (step_m, det_atan(rise as f32).to_degrees())
}

/// 1D monotonic-deque sliding-window maximum (`is_max == true`) or minimum (`is_max == false`).
fn sliding_extrema_1d(src: &[f64], win: usize, is_max: bool, out: &mut [f64], deque: &mut VecDeque<usize>) {
    deque.clear();
    for (i, &val) in src.iter().enumerate() {
        while let Some(&back) = deque.back() {
            let dominated = if is_max {
                src[back] <= val
            } else {
                src[back] >= val
            };
            if dominated {
                deque.pop_back();
            } else {
                break;
            }
        }
        deque.push_back(i);
        if deque.front().is_some_and(|&front| front + win <= i) {
            deque.pop_front();
        }
        if i + 1 >= win {
            out[i + 1 - win] = src[deque.front().copied().unwrap_or(i)];
        }
    }
}

/// Separable 2D sliding-window extremum over a `cols × rows` row-major grid.
fn sliding_extrema_2d(
    src: &[f64],
    cols: usize,
    rows: usize,
    win_w: usize,
    win_h: usize,
    is_max: bool,
) -> Vec<f64> {
    let out_cols = cols - win_w + 1;
    let out_rows = rows - win_h + 1;
    let mut horiz = vec![0.0_f64; out_cols * rows];
    let mut deque = VecDeque::with_capacity(win_w.max(win_h) + 1);
    for r in 0..rows {
        sliding_extrema_1d(
            &src[r * cols..(r + 1) * cols],
            win_w,
            is_max,
            &mut horiz[r * out_cols..(r + 1) * out_cols],
            &mut deque,
        );
    }
    let mut out = vec![0.0_f64; out_cols * out_rows];
    let mut col_in = vec![0.0_f64; rows];
    let mut col_out = vec![0.0_f64; out_rows];
    for c in 0..out_cols {
        for (r, slot) in col_in.iter_mut().enumerate() {
            *slot = horiz[r * out_cols + c];
        }
        sliding_extrema_1d(&col_in, win_h, is_max, &mut col_out, &mut deque);
        for (r, &v) in col_out.iter().enumerate() {
            out[r * out_cols + c] = v;
        }
    }
    out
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
            degrees.push(det_atan(rise as f32).to_degrees());
        }
    }
    let walkable = degrees.iter().map(|d| *d <= max_slope_deg).collect();
    Ok(SlopeWalkability { degrees, walkable })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_sliding_apron_matches_direct_score_pad_foundation_bit_for_bit() {
        let frame = GridFrame::new(14, 11, [1.5, 2.0], [-10.0, 5.0]).expect("frame");
        let mut heights = Vec::with_capacity(14 * 11);
        for r in 0..11_u32 {
            for c in 0..14_u32 {
                let wave = ((r * 7 + c * 13) % 19) as f32 * 0.25 - 2.0;
                heights.push(wave + if r == 5 && c == 6 { 9.0 } else { 0.0 });
            }
        }
        let safety = FoundationSafety {
            apron_samples: 2,
            require_full_apron: false,
            reject_unsafe: false,
            ..FoundationSafety::default()
        };
        let params = PadSearch {
            size: [3, 4],
            stride: 1,
            limit: 120,
        };
        let fast = rank_pads_safe(&frame, &heights, &params, &safety).expect("fast");
        assert!(!fast.is_empty());
        for cand in &fast {
            let direct = score_pad_foundation(&frame, &heights, cand.pad.rect, cand.pad.height_m, &safety)
                .expect("direct");
            assert_eq!(
                cand.foundation.max_cut_fill_m.to_bits(),
                direct.max_cut_fill_m.to_bits(),
                "cut/fill mismatch for {:?}",
                cand.pad.rect
            );
            assert_eq!(
                cand.foundation.interior_max_slope_deg.to_bits(),
                direct.interior_max_slope_deg.to_bits(),
                "interior slope mismatch for {:?}",
                cand.pad.rect
            );
            assert_eq!(
                cand.foundation.apron_max_slope_deg.to_bits(),
                direct.apron_max_slope_deg.to_bits(),
                "apron slope mismatch for {:?}",
                cand.pad.rect
            );
            assert_eq!(
                cand.foundation.apron_max_step_m.to_bits(),
                direct.apron_max_step_m.to_bits(),
                "apron step mismatch for {:?}",
                cand.pad.rect
            );
            assert_eq!(cand.foundation.has_full_apron, direct.has_full_apron);
            assert_eq!(cand.foundation.safe, direct.safe);
            assert!(
                (cand.foundation.safety_score - direct.safety_score).abs() < 1e-12,
                "score mismatch for {:?}: {} vs {}",
                cand.pad.rect,
                cand.foundation.safety_score,
                direct.safety_score
            );
        }
    }
}
