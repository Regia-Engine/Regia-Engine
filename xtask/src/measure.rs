// SPDX-License-Identifier: MPL-2.0
//! Shared arithmetic for the launch-to-play and level-load tools (ADR-16417).
//!
//! A run list includes one warm-up sample at index 0. The median and the min-max use the rest.
//! An even count averages the two middle values with integer division that rounds toward zero
//! through `a + (b - a) / 2`, which does not overflow when `a` and `b` are far apart.
//! Nothing here reads a clock.

/// Recordings required before a bar fails a check.
pub const ENFORCE_AFTER: u32 = 3;

/// Drop the warm-up sample when there is at least one sample after it.
#[must_use]
pub fn drop_warmup(samples: &[i64]) -> &[i64] {
    if samples.len() >= 2 {
        &samples[1..]
    } else {
        samples
    }
}

/// Median of `samples`. An empty slice is `None`. An even count rounds toward zero.
#[must_use]
pub fn median(samples: &[i64]) -> Option<i64> {
    if samples.is_empty() {
        return None;
    }
    let mut ordered = samples.to_vec();
    ordered.sort_unstable();
    let mid = ordered.len() / 2;
    if ordered.len().is_multiple_of(2) {
        let low = ordered[mid - 1];
        let high = ordered[mid];
        Some(low + (high - low) / 2)
    } else {
        Some(ordered[mid])
    }
}

/// Minimum and maximum, or `None` when `samples` is empty.
#[must_use]
pub fn min_max(samples: &[i64]) -> Option<(i64, i64)> {
    let min = samples.iter().copied().min()?;
    let max = samples.iter().copied().max()?;
    Some((min, max))
}

/// Median and min-max after dropping the warm-up sample.
#[must_use]
pub fn summarize(samples: &[i64]) -> Option<Summary> {
    let kept = drop_warmup(samples);
    Some(Summary {
        median: median(kept)?,
        min: min_max(kept)?.0,
        max: min_max(kept)?.1,
        kept: kept.len(),
        dropped_warmup: samples.len() >= 2,
    })
}

/// One interval after the warm-up drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// Median of the kept samples.
    pub median: i64,
    /// Smallest kept sample.
    pub min: i64,
    /// Largest kept sample.
    pub max: i64,
    /// How many samples were kept.
    pub kept: usize,
    /// Whether index 0 was dropped.
    pub dropped_warmup: bool,
}

/// The line `--check` prints while fewer than [`ENFORCE_AFTER`] recordings exist.
#[must_use]
pub fn not_enforced_line(have: u32) -> String {
    format!("recorded, not enforced ({have}/{ENFORCE_AFTER})")
}

/// `true` once a bar may fail.
#[must_use]
pub fn enforced(have: u32) -> bool {
    have >= ENFORCE_AFTER
}

/// `measured` is above `recorded` grown by `tolerance_percent`, or above a non-zero `ceiling`.
#[must_use]
pub fn over_budget(measured: u64, recorded: u64, tolerance_percent: u32, ceiling: u64) -> bool {
    let slack = recorded.saturating_mul(u64::from(tolerance_percent)) / 100;
    let allowed = recorded.saturating_add(slack);
    if measured > allowed {
        return true;
    }
    ceiling != 0 && measured > ceiling
}

/// The next stored row. A zero ceiling becomes `measured` and is never raised after that.
#[must_use]
pub fn record_ceiling(ceiling: u64, measured: u64) -> u64 {
    if ceiling == 0 { measured } else { ceiling }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warmup_is_dropped_and_the_median_rounds_toward_zero() {
        let samples = [100, 10, 30, 20];
        let summary = summarize(&samples).expect("summary");
        assert!(summary.dropped_warmup);
        assert_eq!(summary.kept, 3);
        assert_eq!(summary.median, 20);
        assert_eq!((summary.min, summary.max), (10, 30));
        assert_eq!(median(&[10, 40]), Some(25));
        assert_eq!(median(&[]), None);
        assert_eq!(drop_warmup(&[7]), &[7]);
    }

    #[test]
    fn a_bar_waits_for_three_recordings_and_the_ceiling_stays() {
        assert_eq!(not_enforced_line(0), "recorded, not enforced (0/3)");
        assert!(!enforced(2));
        assert!(enforced(3));
        assert!(!over_budget(100, 100, 5, 100));
        assert!(over_budget(106, 100, 5, 1000));
        assert!(over_budget(100, 1000, 5, 90));
        assert_eq!(record_ceiling(0, 40), 40);
        assert_eq!(record_ceiling(40, 80), 40);
    }
}
