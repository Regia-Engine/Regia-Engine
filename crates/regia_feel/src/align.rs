// SPDX-License-Identifier: MPL-2.0
//! Puts two recordings on one time axis ([`Alignment`]) and cuts the compare window.
//!
//! Methods (textbook): exact tick matching; linear interpolation onto a common grid; a discrete lag
//! search that minimises the mean squared difference over the overlap, as a cross-correlation peak
//! search does, but scored by squared error so an offset or a scale between the runs cannot win a
//! wrong lag.

use crate::error::FeelError;
use crate::recording::{MAX_ROWS, Recording, Unit};
use crate::tolerance::{Alignment, FeelTolerance};

/// Which alignment rule produced an [`Aligned`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignKind {
    /// [`Alignment::SameTicks`].
    SameTicks,
    /// [`Alignment::Resample`].
    Resample,
    /// [`Alignment::LagSearch`].
    LagSearch,
}

impl AlignKind {
    /// The name in reports: `same_ticks`, `resample` or `lag_search`.
    pub fn as_str(self) -> &'static str {
        match self {
            AlignKind::SameTicks => "same_ticks",
            AlignKind::Resample => "resample",
            AlignKind::LagSearch => "lag_search",
        }
    }
}

/// How the recordings were aligned, for the report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlignmentUsed {
    /// The rule.
    pub kind: AlignKind,
    /// Ticks the after run was shifted by: positive when the after run was late. 0 unless
    /// [`AlignKind::LagSearch`].
    pub lag_ticks: i64,
    /// `lag_ticks / tick_hz`, seconds.
    pub lag_s: f64,
    /// The grid rate under [`AlignKind::Resample`].
    pub hz: Option<f64>,
    /// Aligned samples inside the window.
    pub samples: usize,
    /// Time of the first compared sample (on the before run's axis).
    pub from_t: f64,
    /// Time of the last compared sample.
    pub to_t: f64,
}

/// The two runs on one time axis, for the channels the tolerance spec names.
#[derive(Debug, Clone, PartialEq)]
pub struct Aligned {
    /// The shared time column.
    pub t: Vec<f64>,
    /// Channel names, in the order of `before` and `after`.
    pub names: Vec<String>,
    /// Channel units, in the order of `names`.
    pub units: Vec<Unit>,
    /// Before-run columns, one per name, each as long as `t`.
    pub before: Vec<Vec<f64>>,
    /// After-run columns, one per name, each as long as `t`.
    pub after: Vec<Vec<f64>>,
    /// How the alignment was done.
    pub used: AlignmentUsed,
}

impl Aligned {
    /// The before and after column of channel `name`.
    pub fn columns(&self, name: &str) -> Option<(&[f64], &[f64])> {
        let i = self.names.iter().position(|n| n == name)?;
        Some((&self.before[i], &self.after[i]))
    }
}

/// Aligns `before` and `after` under `tol.alignment` and keeps the samples inside `tol.window`.
///
/// The channels kept are the spec's channel tolerances in spec order, then any other channel a metric
/// names, in metric order.
///
/// # Errors
///
/// [`FeelError::Compare`] when a named channel is missing from either run or has different units,
/// a run has no rows, the time columns differ under `SameTicks` or `LagSearch`, the tick rates differ
/// under `LagSearch`, the runs do not overlap under `Resample`, or no sample is left in the window.
pub fn align(before: &Recording, after: &Recording, tol: &FeelTolerance) -> Result<Aligned, FeelError> {
    let mut names: Vec<String> = tol.channels.iter().map(|(n, _)| n.clone()).collect();
    for metric in &tol.metrics {
        if !names.contains(&metric.channel) {
            names.push(metric.channel.clone());
        }
    }
    let mut units = Vec::with_capacity(names.len());
    let mut before_idx = Vec::with_capacity(names.len());
    let mut after_idx = Vec::with_capacity(names.len());
    for name in &names {
        let b = before
            .channel_index(name)
            .ok_or_else(|| compare_err(format!("channel {name:?} is not in the before run")))?;
        let a = after
            .channel_index(name)
            .ok_or_else(|| compare_err(format!("channel {name:?} is not in the after run")))?;
        let (bu, au) = (before.channels[b].unit, after.channels[a].unit);
        if bu != au {
            return Err(compare_err(format!(
                "channel {name:?} is in {} in the before run and {} in the after run",
                bu.as_str(),
                au.as_str()
            )));
        }
        units.push(bu);
        before_idx.push(b);
        after_idx.push(a);
    }
    if before.rows.is_empty() || after.rows.is_empty() {
        return Err(compare_err("a run has no rows".into()));
    }
    let pick = |rec: &Recording, cols: &[usize], rows: std::ops::Range<usize>| -> Vec<Vec<f64>> {
        cols.iter()
            .map(|&c| rec.rows[rows.clone()].iter().map(|r| r.values[c]).collect())
            .collect()
    };

    let (t, before_cols, after_cols, kind, lag_ticks, lag_s, hz) = match tol.alignment {
        Alignment::SameTicks => {
            same_ticks(before, after)?;
            let n = before.rows.len();
            (
                before.times(),
                pick(before, &before_idx, 0..n),
                pick(after, &after_idx, 0..n),
                AlignKind::SameTicks,
                0,
                0.0,
                None,
            )
        }
        Alignment::Resample { hz } => {
            let start = before.rows[0].t.max(after.rows[0].t);
            let end = last_t(before).min(last_t(after));
            if start > end {
                return Err(compare_err(format!(
                    "the runs do not overlap (before {}..{}, after {}..{})",
                    before.rows[0].t,
                    last_t(before),
                    after.rows[0].t,
                    last_t(after)
                )));
            }
            if (end - start) * hz >= MAX_ROWS as f64 {
                return Err(compare_err(format!(
                    "resampling {start}..{end} at {hz} Hz makes more than {MAX_ROWS} samples"
                )));
            }
            let mut grid = vec![start];
            // One shared instant is one sample. The division can round up to one step past the size
            // check above, so `k` stays far below its limit.
            if start < end {
                let mut last = start;
                for k in 1u32.. {
                    let tk = start + f64::from(k) / hz;
                    if tk > end {
                        break;
                    }
                    if tk <= last {
                        return Err(compare_err(format!(
                            "timestamps near {start} cannot resolve samples at {hz} Hz"
                        )));
                    }
                    grid.push(tk);
                    last = tk;
                }
            }
            let resample = |rec: &Recording, cols: &[usize]| -> Vec<Vec<f64>> {
                let times = rec.times();
                cols.iter()
                    .map(|&c| {
                        let values: Vec<f64> = rec.rows.iter().map(|r| r.values[c]).collect();
                        interpolate_onto(&times, &values, &grid)
                    })
                    .collect()
            };
            let b = resample(before, &before_idx);
            let a = resample(after, &after_idx);
            (grid, b, a, AlignKind::Resample, 0, 0.0, Some(hz))
        }
        Alignment::LagSearch { max_lag_s } => {
            same_ticks(before, after)?;
            let tick_hz = before.tick_hz()?;
            let after_hz = after.tick_hz()?;
            if tick_hz != after_hz {
                return Err(compare_err(format!(
                    "LagSearch needs one tick rate; tick_hz is {tick_hz} before and {after_hz} after"
                )));
            }
            let n = before.rows.len();
            let max_lag = lag_limit(max_lag_s, tick_hz, n);
            // The first channel tolerance is entry 0 of `names`; spec validation requires one.
            let (Some(&key_b), Some(&key_a)) = (before_idx.first(), after_idx.first()) else {
                return Err(compare_err(
                    "LagSearch needs a channel tolerance to align on".into(),
                ));
            };
            let key_before: Vec<f64> = before.rows.iter().map(|r| r.values[key_b]).collect();
            let key_after: Vec<f64> = after.rows.iter().map(|r| r.values[key_a]).collect();
            let lag = best_lag(&key_before, &key_after, max_lag);
            let m = lag.unsigned_abs() as usize;
            let (b_rows, a_rows) = if lag >= 0 {
                (0..n - m, m..n)
            } else {
                (m..n, 0..n - m)
            };
            (
                before.rows[b_rows.clone()].iter().map(|r| r.t).collect(),
                pick(before, &before_idx, b_rows),
                pick(after, &after_idx, a_rows),
                AlignKind::LagSearch,
                lag,
                lag as f64 / tick_hz,
                None,
            )
        }
    };

    let (t, before_cols, after_cols) = match tol.window {
        None => (t, before_cols, after_cols),
        Some((from, to)) => {
            let keep: Vec<usize> = (0..t.len()).filter(|&i| t[i] >= from && t[i] <= to).collect();
            let cut = |cols: Vec<Vec<f64>>| -> Vec<Vec<f64>> {
                cols.into_iter()
                    .map(|c| keep.iter().map(|&i| c[i]).collect())
                    .collect()
            };
            (
                keep.iter().map(|&i| t[i]).collect(),
                cut(before_cols),
                cut(after_cols),
            )
        }
    };
    let (Some(&from_t), Some(&to_t)) = (t.first(), t.last()) else {
        let (from, to) = tol.window.unwrap_or((f64::NAN, f64::NAN));
        return Err(compare_err(format!(
            "the window ({from}, {to}) holds no aligned sample"
        )));
    };
    let samples = t.len();
    Ok(Aligned {
        t,
        names,
        units,
        before: before_cols,
        after: after_cols,
        used: AlignmentUsed {
            kind,
            lag_ticks,
            lag_s,
            hz,
            samples,
            from_t,
            to_t,
        },
    })
}

fn compare_err(reason: String) -> FeelError {
    FeelError::Compare(reason)
}

fn last_t(rec: &Recording) -> f64 {
    rec.rows.last().map_or(f64::NAN, |r| r.t)
}

/// Fails unless the two time columns are identical.
fn same_ticks(before: &Recording, after: &Recording) -> Result<(), FeelError> {
    if before.rows.len() != after.rows.len() {
        return Err(compare_err(format!(
            "the time columns differ: {} rows before, {} after (use Resample to compare different tick grids)",
            before.rows.len(),
            after.rows.len()
        )));
    }
    if let Some((i, (b, a))) = before
        .rows
        .iter()
        .zip(&after.rows)
        .enumerate()
        .find(|(_, (b, a))| b.t != a.t)
    {
        return Err(compare_err(format!(
            "the time columns differ at row {i}: t {} before, {} after (use Resample to compare different tick grids)",
            b.t, a.t
        )));
    }
    Ok(())
}

/// `max_lag_s` in whole ticks (rounded to nearest), capped so at least one sample overlaps.
fn lag_limit(max_lag_s: f64, tick_hz: f64, rows: usize) -> usize {
    let ticks = (max_lag_s * tick_hz).round();
    let cap = rows.saturating_sub(1);
    if ticks >= cap as f64 { cap } else { ticks as usize }
}

/// The lag in `[-max_lag, max_lag]` minimising the mean squared difference of `after[i + lag]` and
/// `before[i]` over their overlap. Lags are tried in the order 0, -1, +1, -2, +2, ... and only a
/// strictly smaller error replaces the best, so ties go to the smallest |lag|, then the negative lag.
fn best_lag(before: &[f64], after: &[f64], max_lag: usize) -> i64 {
    let mut best_lag = 0_i64;
    let mut best_err = mean_squared_error(before, after, 0);
    for m in 1..=max_lag {
        let m = m as i64;
        for lag in [-m, m] {
            let err = mean_squared_error(before, after, lag);
            if err < best_err {
                best_err = err;
                best_lag = lag;
            }
        }
    }
    best_lag
}

/// The mean of `(after[i + lag] - before[i])^2` over every `i` where both exist.
fn mean_squared_error(before: &[f64], after: &[f64], lag: i64) -> f64 {
    let n = before.len().min(after.len());
    let m = lag.unsigned_abs() as usize;
    if m >= n {
        return f64::INFINITY;
    }
    let (b, a) = if lag >= 0 {
        (&before[..n - m], &after[m..n])
    } else {
        (&before[m..n], &after[..n - m])
    };
    let mut sum = 0.0;
    for (x, y) in b.iter().zip(a) {
        let d = y - x;
        sum += d * d;
    }
    sum / b.len() as f64
}

/// Linear interpolation of the samples `(times, values)` at each time of the increasing `grid`, which
/// lies inside `times`' range.
pub(crate) fn interpolate_onto(times: &[f64], values: &[f64], grid: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(grid.len());
    let mut i = 0;
    for &tg in grid {
        while i + 1 < times.len() && times[i + 1] <= tg {
            i += 1;
        }
        out.push(lerp_at(times, values, i, tg));
    }
    out
}

/// The interpolant at `t` on the segment starting at sample `i` (`times[i] <= t`, and
/// `t <= times[i + 1]` when that sample exists).
pub(crate) fn lerp_at(times: &[f64], values: &[f64], i: usize, t: f64) -> f64 {
    if i + 1 >= times.len() || t <= times[i] {
        return values[i];
    }
    if t >= times[i + 1] {
        return values[i + 1];
    }
    let frac = (t - times[i]) / (times[i + 1] - times[i]);
    values[i] + (values[i + 1] - values[i]) * frac
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::recording::{Channel, Recorder};
    use crate::tolerance::ChannelTolerance;

    fn rec(times: &[f64], values: &[f64], hz: &str) -> Recording {
        let mut r = Recorder::new(vec![Channel::new("x", Unit::One)]);
        r.meta("game", "partner-game").unwrap();
        r.meta("scenario", "hover-accel").unwrap();
        r.meta("build", "b").unwrap();
        r.meta("tick_hz", hz).unwrap();
        for (t, v) in times.iter().zip(values) {
            r.push(*t, &[*v]).unwrap();
        }
        r.finish().unwrap()
    }

    fn ticks(n: usize, hz: f64) -> Vec<f64> {
        (0..n).map(|i| i as f64 / hz).collect()
    }

    fn tol(alignment: Alignment) -> FeelTolerance {
        let mut tol = FeelTolerance::new(alignment);
        tol.channels.0.push((
            "x".into(),
            ChannelTolerance {
                abs: 0.0,
                rel: 0.0,
                rms: None,
            },
        ));
        tol
    }

    #[test]
    fn resampling_faster_than_the_clock_resolves_ends_with_an_answer() {
        // One shared instant is one sample at any rate, also at one whose period is lost in the
        // timestamp (1.0 + 1e-20 is 1.0).
        let at_one = rec(&[1.0], &[2.0], "20");
        for hz in [1.0e20, 1.0e300] {
            let aligned = align(&at_one, &at_one, &tol(Alignment::Resample { hz })).unwrap();
            assert_eq!(aligned.t, vec![1.0], "{hz} Hz");
        }
        // An overlap of one representable step far from zero: no grid of that rate exists there.
        let far = [1.0e9, f64::from_bits(1.0e9_f64.to_bits() + 1)];
        let run = rec(&far, &[1.0, 2.0], "20");
        let err = align(&run, &run, &tol(Alignment::Resample { hz: 1.0e9 })).unwrap_err();
        assert!(err.to_string().contains("resolve"), "{err}");
    }

    #[test]
    fn lag_ties_go_to_the_smallest_then_the_negative_lag() {
        // Alternating signals: lags -1 and +1 both match exactly; lag 0 does not.
        let before = [0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0];
        let after = [1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0];
        assert_eq!(best_lag(&before, &after, 3), -1);
        // A constant matches at every lag: 0 wins.
        assert_eq!(best_lag(&[2.0; 8], &[2.0; 8], 3), 0);
    }

    #[test]
    fn lag_search_finds_early_and_late_runs() {
        let t = ticks(40, 20.0);
        let base: Vec<f64> = (0..40).map(|i| f64::from(i * i % 17)).collect();
        let late: Vec<f64> = (0..40).map(|i| base[i.max(2) - 2]).collect();
        let early: Vec<f64> = (0..40).map(|i| base[(i + 4).min(39)]).collect();
        let b = rec(&t, &base, "20");
        let aligned = align(
            &b,
            &rec(&t, &late, "20"),
            &tol(Alignment::LagSearch { max_lag_s: 0.3 }),
        )
        .unwrap();
        assert_eq!(aligned.used.lag_ticks, 2);
        assert_eq!(aligned.used.lag_s, 0.1);
        assert_eq!(aligned.used.samples, 38);
        let (bc, ac) = aligned.columns("x").unwrap();
        assert_eq!(bc, ac);
        let aligned = align(
            &b,
            &rec(&t, &early, "20"),
            &tol(Alignment::LagSearch { max_lag_s: 0.3 }),
        )
        .unwrap();
        assert_eq!(aligned.used.lag_ticks, -4);
        assert_eq!(aligned.used.from_t, 0.2);
        // A lag past the limit is not found.
        let aligned = align(
            &b,
            &rec(&t, &early, "20"),
            &tol(Alignment::LagSearch { max_lag_s: 0.1 }),
        )
        .unwrap();
        assert_ne!(aligned.used.lag_ticks, -4);
    }

    #[test]
    fn lag_search_needs_one_tick_grid_and_rate() {
        let b = rec(&ticks(10, 10.0), &[0.0; 10], "10");
        let a = rec(&ticks(10, 10.0), &[0.0; 10], "20");
        assert!(matches!(
            align(&b, &a, &tol(Alignment::LagSearch { max_lag_s: 0.1 })),
            Err(FeelError::Compare(_))
        ));
    }

    #[test]
    fn same_ticks_refuses_different_columns() {
        let b = rec(&ticks(10, 10.0), &[0.0; 10], "10");
        let a = rec(&ticks(9, 10.0), &[0.0; 9], "10");
        assert!(matches!(
            align(&b, &a, &tol(Alignment::SameTicks)),
            Err(FeelError::Compare(_))
        ));
        let shifted: Vec<f64> = ticks(10, 10.0).iter().map(|t| t + 0.5).collect();
        let a = rec(&shifted, &[0.0; 10], "10");
        assert!(matches!(
            align(&b, &a, &tol(Alignment::SameTicks)),
            Err(FeelError::Compare(_))
        ));
    }

    #[test]
    fn resample_interpolates_inside_the_overlap() {
        // before: v = 2t at 10 Hz over [0, 1]; after: v = 2t at 4 Hz over [0.25, 1.5].
        let bt = ticks(11, 10.0);
        let bv: Vec<f64> = bt.iter().map(|t| 2.0 * t).collect();
        let at: Vec<f64> = (0..6).map(|i| 0.25 + f64::from(i) * 0.25).collect();
        let av: Vec<f64> = at.iter().map(|t| 2.0 * t).collect();
        let aligned = align(
            &rec(&bt, &bv, "10"),
            &rec(&at, &av, "4"),
            &tol(Alignment::Resample { hz: 8.0 }),
        )
        .unwrap();
        assert_eq!(aligned.t, vec![0.25, 0.375, 0.5, 0.625, 0.75, 0.875, 1.0]);
        let (b, a) = aligned.columns("x").unwrap();
        for ((t, x), y) in aligned.t.iter().zip(b).zip(a) {
            assert!((x - 2.0 * t).abs() < 1e-12, "{t}: {x}");
            assert!((y - 2.0 * t).abs() < 1e-12, "{t}: {y}");
        }
        assert_eq!(aligned.used.hz, Some(8.0));
        let far: Vec<f64> = at.iter().map(|t| t + 10.0).collect();
        assert!(
            align(
                &rec(&bt, &bv, "10"),
                &rec(&far, &av, "4"),
                &tol(Alignment::Resample { hz: 8.0 })
            )
            .is_err()
        );
    }

    #[test]
    fn window_cuts_after_alignment() {
        let t = ticks(10, 10.0);
        let b = rec(&t, &[1.0; 10], "10");
        let mut spec = tol(Alignment::SameTicks);
        spec.window = Some((0.25, 0.65));
        let aligned = align(&b, &b, &spec).unwrap();
        assert_eq!(aligned.t, vec![0.3, 0.4, 0.5, 0.6]);
        assert_eq!(
            (aligned.used.from_t, aligned.used.to_t, aligned.used.samples),
            (0.3, 0.6, 4)
        );
        spec.window = Some((5.0, 6.0));
        assert!(matches!(align(&b, &b, &spec), Err(FeelError::Compare(_))));
    }

    #[test]
    fn missing_channel_and_unit_mismatch_are_compare_errors() {
        let t = ticks(3, 10.0);
        let b = rec(&t, &[0.0; 3], "10");
        let mut spec = tol(Alignment::SameTicks);
        spec.channels.0[0].0 = "y".into();
        assert!(matches!(align(&b, &b, &spec), Err(FeelError::Compare(_))));
        let mut other = b.clone();
        other.channels[0].unit = Unit::Meters;
        assert!(matches!(
            align(&b, &other, &tol(Alignment::SameTicks)),
            Err(FeelError::Compare(_))
        ));
    }
}
