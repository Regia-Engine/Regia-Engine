// SPDX-License-Identifier: MPL-2.0
//! The `frame_gen_pacing` rows (ADR-10170): one row per present while frame generation is compiled
//! in, saying whether the image was generated or rendered, when its frame was ready, the pacer's
//! target and when the present happened.
//!
//! The present time is the CPU time at which the present call returned on the present thread
//! ([`PresentTimeSource::CpuPresentReturn`]): wgpu has no safe present-wait or display-timing API
//! (its `VULKAN_GOOGLE_DISPLAY_TIMING` feature is reachable only through `as_hal`, and mostly on
//! Android), so the time the image reached the glass is not visible. Under Mailbox
//! (what frame generation holds a vsync window on) the present call returns once the image is
//! queued; the display shows it at the next refresh after that.
//!
//! The log is a bounded ring filled in place: it allocates once, at its first row, so a steady
//! frame allocates nothing for it.

use std::collections::VecDeque;

/// Rows the [`FrameGenPacingLog`] keeps (about 17 s at 240 presents a second). Readers that need
/// a longer window copy the rows out as they arrive (`play.hitch_report` does).
pub const PACING_ROWS_KEPT: usize = 4096;

/// What a present showed. The codes are part of the agent protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresentKind {
    /// An interpolated image, between two rendered ones.
    Generated,
    /// A rendered image on the frame generation path.
    Real,
    /// A rendered image on the plain path: frame generation is off or fell back this tick.
    Plain,
}

impl PresentKind {
    /// The protocol code (lowercase ASCII and `_`).
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Generated => "generated",
            Self::Real => "real",
            Self::Plain => "plain",
        }
    }
}

/// Where the rows' present times come from. The codes are part of the agent protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresentTimeSource {
    /// The CPU time at which the present call returned (no present-wait or display timing).
    CpuPresentReturn,
}

impl PresentTimeSource {
    /// What this build measures with.
    pub const CURRENT: Self = Self::CpuPresentReturn;

    /// The protocol code (lowercase ASCII and `_`).
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::CpuPresentReturn => "cpu_present_return",
        }
    }
}

/// What the present thread keeps with a present until it happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentTag {
    /// What the image shows.
    pub kind: PresentKind,
    /// When the image's real frame finished rendering (the pacer's clock, ns).
    pub ready_ns: u64,
}

/// One present: a `frame_gen_pacing` row. Times are on the pacer's clock
/// (`FrameGenPacing::now_ns`), in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameGenPacingRow {
    /// Row number since the app started, without gaps; a reader keeps the next one it wants.
    pub seq: u64,
    /// What the image showed.
    pub kind: PresentKind,
    /// When the image's real frame finished rendering.
    pub ready_ns: u64,
    /// When the pacer asked for the present (the plain path: when it happened).
    pub target_ns: u64,
    /// When the present call returned ([`PresentTimeSource::CURRENT`]).
    pub presented_ns: u64,
}

/// The newest [`PACING_ROWS_KEPT`] rows.
#[derive(Debug, Clone, Default)]
pub struct FrameGenPacingLog {
    rows: VecDeque<FrameGenPacingRow>,
    next_seq: u64,
}

impl FrameGenPacingLog {
    /// Adds a row; the oldest goes once the log is full. Returns the row's `seq`.
    pub fn push(&mut self, tag: PresentTag, target_ns: u64, presented_ns: u64) -> u64 {
        if self.rows.capacity() == 0 {
            self.rows.reserve_exact(PACING_ROWS_KEPT);
        }
        if self.rows.len() >= PACING_ROWS_KEPT {
            self.rows.pop_front();
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.rows.push_back(FrameGenPacingRow {
            seq,
            kind: tag.kind,
            ready_ns: tag.ready_ns,
            target_ns,
            presented_ns,
        });
        seq
    }

    /// The rows kept, oldest first.
    pub fn rows(&self) -> impl DoubleEndedIterator<Item = &FrameGenPacingRow> + ExactSizeIterator {
        self.rows.iter()
    }

    /// The rows from `seq` on (the ones a reader that kept `seq` has not seen yet).
    pub fn since(&self, seq: u64) -> impl Iterator<Item = &FrameGenPacingRow> {
        let skip = self.rows.front().map_or(0, |first| {
            usize::try_from(seq.saturating_sub(first.seq)).unwrap_or(usize::MAX)
        });
        self.rows.iter().skip(skip)
    }

    /// The `seq` the next row gets.
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }
}

/// Percentiles of a set of times, in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PacingPercentiles {
    /// Samples.
    pub count: usize,
    /// Median.
    pub p50_ms: f64,
    /// 99th percentile (nearest rank).
    pub p99_ms: f64,
    /// Largest.
    pub max_ms: f64,
}

impl PacingPercentiles {
    /// The percentiles of `values` (ms); sorts them.
    #[must_use]
    pub fn of(values: &mut [f64]) -> Self {
        if values.is_empty() {
            return Self::default();
        }
        values.sort_by(f64::total_cmp);
        let at = |p: f64| values[((values.len() - 1) as f64 * p).round() as usize];
        Self {
            count: values.len(),
            p50_ms: at(0.5),
            p99_ms: at(0.99),
            max_ms: values[values.len() - 1],
        }
    }
}

/// Width of a [`PacingSummary`] histogram bucket, ms.
pub const HISTOGRAM_BUCKET_MS: f64 = 1.0;
/// Buckets of a [`PacingSummary`] histogram; the last one holds everything longer.
pub const HISTOGRAM_BUCKETS: usize = 64;

/// One kind's present intervals: the time from the present before it to this present.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IntervalStats {
    /// Percentiles of the intervals.
    pub intervals: PacingPercentiles,
    /// Intervals per [`HISTOGRAM_BUCKET_MS`] bucket from 0 ms; the last bucket holds the rest.
    /// Empty when there were none.
    pub histogram: Vec<u32>,
}

impl IntervalStats {
    fn of(values: &mut [f64]) -> Self {
        let mut histogram = Vec::new();
        if !values.is_empty() {
            histogram = vec![0u32; HISTOGRAM_BUCKETS];
            for &ms in values.iter() {
                let bucket =
                    ((ms / HISTOGRAM_BUCKET_MS).floor().max(0.0) as usize).min(HISTOGRAM_BUCKETS - 1);
                histogram[bucket] += 1;
            }
        }
        Self {
            intervals: PacingPercentiles::of(values),
            histogram,
        }
    }
}

/// What a run of [`FrameGenPacingRow`]s shows (the `frame_gen_pacing` summary of
/// `play.hitch_report`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PacingSummary {
    /// Rows summed.
    pub rows: usize,
    /// Generated presents: the interval from the real present before each.
    pub generated: IntervalStats,
    /// Real presents on the frame generation path: the interval from the present before each.
    pub real: IntervalStats,
    /// Plain presents: the interval from the present before each.
    pub plain: IntervalStats,
    /// Real-to-real intervals (real or plain presents, skipping generated ones): the real frame
    /// rate as the display saw it.
    pub real_frame_intervals: PacingPercentiles,
    /// For each generated present between two real presents: how far it lies from their
    /// midpoint, ms (absolute).
    pub midpoint_error: PacingPercentiles,
    /// Real and plain presents: from the frame being ready to the present call returning.
    pub ready_to_present: PacingPercentiles,
    /// Presents later than their target by more than 1 ms.
    pub late_presents: usize,
}

/// A present this much past its target counts as late in [`PacingSummary::late_presents`].
pub const LATE_PRESENT_NS: u64 = 1_000_000;

impl PacingSummary {
    /// The summary of `rows`, in present order.
    #[must_use]
    pub fn of(rows: &[FrameGenPacingRow]) -> Self {
        let ms = |ns: u64| ns as f64 / 1.0e6;
        let (mut generated, mut real, mut plain) = (Vec::new(), Vec::new(), Vec::new());
        let (mut real_frames, mut mid, mut ready) = (Vec::new(), Vec::new(), Vec::new());
        let mut late = 0;
        let mut last_real: Option<u64> = None;
        for (i, row) in rows.iter().enumerate() {
            if row.presented_ns > row.target_ns.saturating_add(LATE_PRESENT_NS) {
                late += 1;
            }
            if let Some(before) = i.checked_sub(1).map(|j| rows[j]) {
                let gap = ms(row.presented_ns.saturating_sub(before.presented_ns));
                match row.kind {
                    PresentKind::Generated => generated.push(gap),
                    PresentKind::Real => real.push(gap),
                    PresentKind::Plain => plain.push(gap),
                }
            }
            match row.kind {
                PresentKind::Generated => {
                    let next = rows.get(i + 1).filter(|r| r.kind != PresentKind::Generated);
                    if let (Some(before), Some(after)) = (last_real, next) {
                        let twice = 2 * u128::from(row.presented_ns);
                        let sum = u128::from(before) + u128::from(after.presented_ns);
                        mid.push(twice.abs_diff(sum) as f64 / 2.0e6);
                    }
                }
                PresentKind::Real | PresentKind::Plain => {
                    if let Some(before) = last_real {
                        real_frames.push(ms(row.presented_ns.saturating_sub(before)));
                    }
                    ready.push(ms(row.presented_ns.saturating_sub(row.ready_ns)));
                    last_real = Some(row.presented_ns);
                }
            }
        }
        Self {
            rows: rows.len(),
            generated: IntervalStats::of(&mut generated),
            real: IntervalStats::of(&mut real),
            plain: IntervalStats::of(&mut plain),
            real_frame_intervals: PacingPercentiles::of(&mut real_frames),
            midpoint_error: PacingPercentiles::of(&mut mid),
            ready_to_present: PacingPercentiles::of(&mut ready),
            late_presents: late,
        }
    }

    /// The input-to-present latency estimate, ms: input is read at the start of a frame, about
    /// one real-frame interval before the frame is ready, so the estimate is the median
    /// real-frame interval plus the median ready-to-present time. The swap chain's own queue
    /// and the display's scan-out come on top and are not visible here (ADR-10170).
    #[must_use]
    pub fn input_to_present_estimate_ms(&self) -> Option<f64> {
        (self.real_frame_intervals.count > 0 && self.ready_to_present.count > 0)
            .then_some(self.real_frame_intervals.p50_ms + self.ready_to_present.p50_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(kind: PresentKind, ready_ns: u64) -> PresentTag {
        PresentTag { kind, ready_ns }
    }

    #[test]
    fn the_log_keeps_the_newest_rows_and_reads_from_a_seq() {
        let mut log = FrameGenPacingLog::default();
        for i in 0..(PACING_ROWS_KEPT as u64 + 10) {
            assert_eq!(log.push(tag(PresentKind::Real, i), i, i), i);
        }
        assert_eq!(log.rows().len(), PACING_ROWS_KEPT);
        assert_eq!(log.rows().next().map(|r| r.seq), Some(10));
        let capacity = log.rows.capacity();
        log.push(tag(PresentKind::Real, 0), 0, 0);
        assert_eq!(log.rows.capacity(), capacity, "a full log reallocated");
        let next = log.next_seq();
        assert_eq!(log.since(next).count(), 0);
        assert_eq!(
            log.since(next - 3).map(|r| r.seq).collect::<Vec<_>>(),
            [next - 3, next - 2, next - 1]
        );
        // A reader that fell behind the ring gets everything kept.
        assert_eq!(log.since(0).count(), PACING_ROWS_KEPT);
    }

    #[test]
    fn the_summary_splits_generated_and_real_intervals() {
        // Real presents 10 ms apart, each with a generated one 4 ms after the real before it
        // (1 ms off the 5 ms midpoint), ready 3 ms before the real present.
        let mut log = FrameGenPacingLog::default();
        for frame in 0..10u64 {
            let real = 100_000_000 + frame * 10_000_000;
            if frame > 0 {
                log.push(
                    tag(PresentKind::Generated, real - 3_000_000),
                    real - 6_000_000,
                    real - 6_000_000,
                );
            }
            log.push(tag(PresentKind::Real, real - 3_000_000), real, real);
        }
        let rows: Vec<_> = log.rows().copied().collect();
        let summary = PacingSummary::of(&rows);
        assert_eq!(summary.rows, 19);
        assert_eq!(summary.generated.intervals.count, 9);
        assert!((summary.generated.intervals.p50_ms - 4.0).abs() < 1e-9);
        assert!((summary.real.intervals.p50_ms - 6.0).abs() < 1e-9);
        assert_eq!(summary.generated.histogram[4], 9);
        assert_eq!(summary.real.histogram[6], 9);
        assert!(summary.plain.histogram.is_empty());
        assert!((summary.real_frame_intervals.p50_ms - 10.0).abs() < 1e-9);
        assert_eq!(summary.midpoint_error.count, 9);
        assert!((summary.midpoint_error.p99_ms - 1.0).abs() < 1e-9);
        assert!((summary.ready_to_present.p50_ms - 3.0).abs() < 1e-9);
        assert_eq!(summary.late_presents, 0);
        assert_eq!(summary.input_to_present_estimate_ms(), Some(13.0));
        for kind in [PresentKind::Generated, PresentKind::Real, PresentKind::Plain] {
            assert!(kind.code().bytes().all(|c| c.is_ascii_lowercase() || c == b'_'));
        }
        assert!(
            PresentTimeSource::CURRENT
                .code()
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c == b'_')
        );
    }
}
