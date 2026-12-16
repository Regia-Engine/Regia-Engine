// SPDX-License-Identifier: MPL-2.0
//! Multi-frame profiler range analysis (`docs/specs/83-prefab-profiler-volumes.md` § 4.5, ADR-14888):
//! pure data model and algorithms shared by the runtime `profiler.*` agent methods and the editor
//! Profiler panel's multi-frame Timeline tab so both return identical numbers for any range.
//!
//! - [`compute_range_table`]: aggregates spans intersecting a [`TimeRange`] into per-span-name
//!   rows (count, inclusive total, direct-child exclusive total, min, max, mean, deterministic
//!   lower-middle median, longest and shortest instances) in either per-instance or per-frame mode,
//!   with sorting, text filtering, grouping, and clipped-history reporting.
//! - [`search_spans`] and [`step_search`]: multi-condition span search (substring or exact name,
//!   optional thread, min/max duration, optional range) with start-time ordering and
//!   next/previous/first/last stepping with configurable wrap.
//! - [`jump_to_instance`], [`all_instances_of`], [`span_series_over_frames`], [`format_rows_tsv`],
//!   and [`append_gpu_queue_rows`]: supporting helpers for jump, highlight/isolation, frame-strip
//!   series overlay, clipboard copy, and GPU queue rows.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::profile_capture::{CaptureSpan, CaptureStripFrame, CaptureThread, GpuPassTime, TimelineStrip};

/// Rounds a nanosecond duration to milliseconds at microsecond (3-decimal) precision, normalizing
/// `-0.0` to `0.0`.
#[must_use]
pub fn ns_to_ms_rounded(ns: u64) -> f64 {
    let r = (ns as f64 / 1.0e3).round() / 1.0e3;
    if r == 0.0 { 0.0 } else { r }
}

/// Rounds a floating-point millisecond value to 3 decimal places, normalizing `-0.0` to `0.0`.
#[must_use]
pub fn round_ms_3(ms: f64) -> f64 {
    if !ms.is_finite() {
        return 0.0;
    }
    let r = (ms * 1000.0).round() / 1000.0;
    if r == 0.0 { 0.0 } else { r }
}

/// A time interval `[start_ns, end_ns]` on a [`TimelineStrip`]'s combined time axis.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeRange {
    /// Inclusive start on the strip time axis, nanoseconds.
    pub start_ns: u64,
    /// End on the strip time axis, nanoseconds (`>= start_ns`).
    pub end_ns: u64,
}

impl TimeRange {
    /// Normalizes two timestamps so `start_ns <= end_ns`.
    #[must_use]
    pub const fn new(a: u64, b: u64) -> Self {
        if a <= b {
            Self {
                start_ns: a,
                end_ns: b,
            }
        } else {
            Self {
                start_ns: b,
                end_ns: a,
            }
        }
    }

    /// Constructs a range from millisecond offsets on the strip axis (negative or non-finite
    /// endpoints clamp to 0).
    #[must_use]
    pub fn from_ms(start_ms: f64, end_ms: f64) -> Self {
        let to_ns = |ms: f64| -> u64 {
            if !ms.is_finite() || ms <= 0.0 {
                0
            } else {
                (ms * 1.0e6).round().min(u64::MAX as f64) as u64
            }
        };
        Self::new(to_ns(start_ms), to_ns(end_ms))
    }

    /// Length of the range, nanoseconds.
    #[must_use]
    pub const fn duration_ns(self) -> u64 {
        self.end_ns.saturating_sub(self.start_ns)
    }

    /// Length of the range, milliseconds rounded to 3 decimals.
    #[must_use]
    pub fn duration_ms(self) -> f64 {
        ns_to_ms_rounded(self.duration_ns())
    }

    /// The full time extent covered by `strip`.
    #[must_use]
    pub fn for_strip(strip: &TimelineStrip) -> Self {
        Self {
            start_ns: 0,
            end_ns: strip_extent_ns(strip),
        }
    }

    /// The time range covering the inclusive frame numbers `first_frame..=last_frame` inside
    /// `strip`. Returns `(range, clipped)` where `clipped` is `true` if either bound lies outside
    /// the retained strip frames or the strip is empty.
    #[must_use]
    pub fn for_frames(strip: &TimelineStrip, first_frame: u64, last_frame: u64) -> (Self, bool) {
        let (lo, hi) = if first_frame <= last_frame {
            (first_frame, last_frame)
        } else {
            (last_frame, first_frame)
        };
        let (Some(oldest), Some(newest)) = (strip.frames.first(), strip.frames.last()) else {
            return (Self::default(), true);
        };
        let clipped = lo < oldest.number || hi > newest.number;
        let matching: Vec<&CaptureStripFrame> = strip
            .frames
            .iter()
            .filter(|f| f.number >= lo && f.number <= hi)
            .collect();
        let (Some(first), Some(last)) = (matching.first(), matching.last()) else {
            return (Self::default(), true);
        };
        let range = Self {
            start_ns: first.start_ns,
            end_ns: last.start_ns.saturating_add(last.span_ns),
        };
        (range, clipped)
    }

    /// Clamps `self` to `[0, strip_extent_ns(strip)]`. Returns `(clamped, clipped)` where
    /// `clipped` is `true` if `end_ns` exceeded the strip extent or the strip is empty.
    #[must_use]
    pub fn clamp_to_strip(self, strip: &TimelineStrip) -> (Self, bool) {
        let extent = strip_extent_ns(strip);
        if strip.frames.is_empty() && extent == 0 {
            return (Self::default(), self.start_ns > 0 || self.end_ns > 0);
        }
        let clipped = self.start_ns > extent || self.end_ns > extent;
        let start = self.start_ns.min(extent);
        let end = self.end_ns.min(extent).max(start);
        (
            Self {
                start_ns: start,
                end_ns: end,
            },
            clipped,
        )
    }
}

/// Total duration covered by `strip`, nanoseconds.
#[must_use]
pub fn strip_extent_ns(strip: &TimelineStrip) -> u64 {
    let from_frames = strip
        .frames
        .last()
        .map_or(0, |f| f.start_ns.saturating_add(f.span_ns));
    let from_spans = strip
        .combined
        .threads
        .iter()
        .flat_map(|t| t.spans.iter().map(|s| s.end_ns))
        .fold(0_u64, u64::max);
    strip.combined.frame_ns.max(from_frames).max(from_spans)
}

/// The frame number on `strip` containing timestamp `t_ns`, if any.
#[must_use]
pub fn frame_for_timestamp(frames: &[CaptureStripFrame], t_ns: u64) -> Option<u64> {
    if frames.is_empty() {
        return None;
    }
    let idx = frames.partition_point(|f| f.start_ns <= t_ns);
    if idx == 0 {
        frames.first().map(|f| f.number)
    } else {
        frames.get(idx - 1).map(|f| f.number)
    }
}

/// Identifies one concrete span instance inside a [`TimelineStrip`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpanRef {
    /// Span name.
    pub name: String,
    /// Owning thread name.
    pub thread: String,
    /// Thread index in `strip.combined.threads`.
    pub thread_index: usize,
    /// Span index in `strip.combined.threads[thread_index].spans`.
    pub span_index: usize,
    /// Frame number containing `start_ns` on the strip axis, if any.
    pub frame: Option<u64>,
    /// Start offset on the strip axis, nanoseconds.
    pub start_ns: u64,
    /// End offset on the strip axis, nanoseconds.
    pub end_ns: u64,
    /// Duration in milliseconds (rounded to microseconds).
    pub duration_ms: f64,
    /// Nesting depth on its thread.
    pub depth: u16,
}

impl SpanRef {
    /// Duration in nanoseconds.
    #[must_use]
    pub const fn duration_ns(&self) -> u64 {
        self.end_ns.saturating_sub(self.start_ns)
    }

    /// Converts this reference into a [`SearchCursor`] for stepping search matches.
    #[must_use]
    pub fn as_cursor(&self) -> SearchCursor {
        SearchCursor {
            thread: self.thread.clone(),
            start_ns: self.start_ns,
            end_ns: self.end_ns,
            depth: self.depth,
        }
    }
}

/// How [`compute_range_table`] aggregates span durations into min/max/mean/median statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RangeAggregationMode {
    /// Statistics are computed over individual span instances intersecting the range.
    #[default]
    PerInstance,
    /// Each intersecting frame contributes the sum of that span name's instances in that frame;
    /// statistics are computed over those per-frame sums.
    PerFrame,
}

impl RangeAggregationMode {
    /// Wire key (`"instance"` or `"frame"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PerInstance => "instance",
            Self::PerFrame => "frame",
        }
    }

    /// Parses `"instance"` / `"per_instance"` or `"frame"` / `"per_frame"`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "instance" | "per_instance" => Some(Self::PerInstance),
            "frame" | "per_frame" => Some(Self::PerFrame),
            _ => None,
        }
    }
}

/// Column by which [`RangeTable::rows`] are sorted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RangeSortColumn {
    /// Span name (lexicographical).
    Name,
    /// Instance count.
    Count,
    /// Inclusive total duration.
    #[default]
    InclusiveTotal,
    /// Exclusive total duration (inclusive minus direct children).
    ExclusiveTotal,
    /// Minimum duration.
    Min,
    /// Maximum duration.
    Max,
    /// Arithmetic mean duration.
    Mean,
    /// Lower-middle median duration.
    Median,
}

impl RangeSortColumn {
    /// Wire key (`"name"`, `"count"`, `"inclusive"`, `"exclusive"`, `"min"`, `"max"`, `"mean"`, `"median"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Count => "count",
            Self::InclusiveTotal => "inclusive",
            Self::ExclusiveTotal => "exclusive",
            Self::Min => "min",
            Self::Max => "max",
            Self::Mean => "mean",
            Self::Median => "median",
        }
    }

    /// Parses a sort column key.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "name" => Some(Self::Name),
            "count" => Some(Self::Count),
            "inclusive" | "inclusive_total" | "inclusive_total_ms" => Some(Self::InclusiveTotal),
            "exclusive" | "exclusive_total" | "exclusive_total_ms" => Some(Self::ExclusiveTotal),
            "min" | "min_ms" => Some(Self::Min),
            "max" | "max_ms" => Some(Self::Max),
            "mean" | "avg" | "average" | "mean_ms" => Some(Self::Mean),
            "median" | "median_ms" => Some(Self::Median),
            _ => None,
        }
    }
}

/// Grouping applied to [`RangeTable::rows`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RangeGroupMode {
    /// One flat row per span name across all included threads.
    #[default]
    Flat,
    /// One row per `(thread, span name)`, grouped by thread name.
    Thread,
    /// Grouped by crate/category prefix before `::`, `.`, or `/` (or `"(uncategorized)"`).
    Category,
    /// Grouped by count decade (`"1-9"`, `"10-99"`, `"100-999"`, ...).
    CountDecade,
}

impl RangeGroupMode {
    /// Wire key (`"flat"`, `"thread"`, `"category"`, `"count_decade"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Thread => "thread",
            Self::Category => "category",
            Self::CountDecade => "count_decade",
        }
    }

    /// Parses a grouping key.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "flat" => Some(Self::Flat),
            "thread" => Some(Self::Thread),
            "category" | "crate" | "prefix" => Some(Self::Category),
            "count_decade" | "decade" | "count" => Some(Self::CountDecade),
            _ => None,
        }
    }
}

/// Parameters controlling [`compute_range_table`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeTableOptions {
    /// Per-instance or per-frame statistics.
    pub mode: RangeAggregationMode,
    /// In [`RangeAggregationMode::PerFrame`] mode, frames intersecting the range where a span
    /// never ran contribute `0 ms` to min/mean/median when `true`.
    pub include_empty_frames: bool,
    /// In [`RangeAggregationMode::PerInstance`] mode, clip spans crossing range boundaries to
    /// their overlap with the range when `true`; otherwise use full span durations.
    pub clip_to_range: bool,
    /// Sort column.
    pub sort: RangeSortColumn,
    /// Descending order when `true`, ascending when `false`.
    pub descending: bool,
    /// Row grouping mode.
    pub group: RangeGroupMode,
    /// Optional case-insensitive substring filter on span name.
    pub filter: Option<String>,
    /// Optional thread name allow-list (empty/None = all threads).
    pub threads: Option<Vec<String>>,
}

impl Default for RangeTableOptions {
    fn default() -> Self {
        Self {
            mode: RangeAggregationMode::PerInstance,
            include_empty_frames: false,
            clip_to_range: false,
            sort: RangeSortColumn::InclusiveTotal,
            descending: true,
            group: RangeGroupMode::Flat,
            filter: None,
            threads: None,
        }
    }
}

/// One aggregated row of [`RangeTable`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RangeTableRow {
    /// Span name.
    pub name: String,
    /// Group label when [`RangeTableOptions::group`] is not [`RangeGroupMode::Flat`].
    pub group: Option<String>,
    /// Distinct thread names where this row's spans ran, sorted.
    pub threads: Vec<String>,
    /// Total number of span instances included in this row.
    pub count: u64,
    /// Distinct frames in which at least one instance ran.
    pub frames_present: usize,
    /// Sum of inclusive durations, milliseconds (3 decimals).
    pub inclusive_total_ms: f64,
    /// Sum of exclusive durations (inclusive minus direct children), milliseconds (3 decimals).
    pub exclusive_total_ms: f64,
    /// Minimum duration (per instance or per frame depending on mode), milliseconds.
    pub min_ms: f64,
    /// Maximum duration (per instance or per frame depending on mode), milliseconds.
    pub max_ms: f64,
    /// Mean duration (per instance or per frame depending on mode), milliseconds.
    pub mean_ms: f64,
    /// Deterministic lower-middle median duration, milliseconds.
    pub median_ms: f64,
    /// Longest individual span instance in this row.
    pub longest: SpanRef,
    /// Shortest individual span instance in this row.
    pub shortest: SpanRef,
}

/// Result of [`compute_range_table`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RangeTable {
    /// Effective clamped range on the strip axis, nanoseconds.
    pub range: TimeRange,
    /// Effective range in milliseconds `(start_ms, end_ms)`.
    pub range_ms: (f64, f64),
    /// `true` when the requested range extended past retained history and was clipped.
    pub clipped: bool,
    /// Aggregation mode used.
    pub mode: RangeAggregationMode,
    /// Whether empty frames were included as zeros in per-frame mode.
    pub include_empty_frames: bool,
    /// Whether crossing spans were clipped to the range in per-instance mode.
    pub clip_to_range: bool,
    /// Active sort column.
    pub sort: RangeSortColumn,
    /// Active sort direction.
    pub descending: bool,
    /// Active grouping mode.
    pub group: RangeGroupMode,
    /// Number of retained strip frames intersecting the range.
    pub frames_in_range: usize,
    /// Total span instances across all unfiltered rows in the range.
    pub total_spans_in_range: u64,
    /// Aggregated, filtered, grouped, and sorted rows.
    pub rows: Vec<RangeTableRow>,
}

/// Whether `span` intersects the half-open time range `[range.start_ns, range.end_ns)` (or a
/// point range when `start_ns == end_ns`).
#[must_use]
pub fn span_intersects_range(span: &CaptureSpan, range: TimeRange) -> bool {
    let start = span.start_ns;
    let end = span.end_ns.max(start);
    if range.start_ns == range.end_ns {
        if start == end {
            start == range.start_ns
        } else {
            start <= range.start_ns && range.start_ns < end
        }
    } else if start == end {
        start >= range.start_ns && start < range.end_ns
    } else {
        end > range.start_ns && start < range.end_ns
    }
}

/// Whether a strip frame's interval `[start_ns, start_ns + span_ns)` intersects `range`.
fn frame_intersects_range(frame: &CaptureStripFrame, range: TimeRange) -> bool {
    let f_start = frame.start_ns;
    let f_end = frame.start_ns.saturating_add(frame.span_ns);
    if range.start_ns == range.end_ns {
        f_start <= range.start_ns && range.start_ns < f_end
    } else {
        f_end > range.start_ns && f_start < range.end_ns
    }
}

/// Computes direct-child inclusive time (ns) for every span in `spans` (which must be sorted by
/// `(start_ns, depth, end_ns)`). Only direct children (`child.depth == parent.depth + 1` inside
/// the parent's interval on the same thread) are subtracted so recursive names do not double-subtract.
/// When `clip` is `Some(range)`, both parent and child intervals are clipped to `range`.
fn direct_child_ns_per_span(spans: &[CaptureSpan], clip: Option<TimeRange>) -> Vec<u64> {
    let mut child_ns = vec![0_u64; spans.len()];
    // Open ancestor stack: `(span_index, depth, eff_start, eff_end)`.
    let mut stack: Vec<(usize, u16, u64, u64)> = Vec::with_capacity(16);
    for (idx, span) in spans.iter().enumerate() {
        let raw_start = span.start_ns;
        let raw_end = span.end_ns.max(raw_start);
        let (eff_start, eff_end) = match clip {
            Some(r) => {
                let s = raw_start.max(r.start_ns);
                let e = raw_end.min(r.end_ns).max(s);
                (s, e)
            }
            None => (raw_start, raw_end),
        };
        while let Some(&(top_idx, top_depth, _, _)) = stack.last() {
            let top_raw_end = spans[top_idx].end_ns;
            if top_depth >= span.depth || top_raw_end <= raw_start {
                stack.pop();
            } else {
                break;
            }
        }
        if let Some(&(parent_idx, parent_depth, parent_eff_start, parent_eff_end)) = stack.last()
            && parent_depth.saturating_add(1) == span.depth
        {
            let ov_start = eff_start.max(parent_eff_start);
            let ov_end = eff_end.min(parent_eff_end);
            let overlap = ov_end.saturating_sub(ov_start);
            child_ns[parent_idx] = child_ns[parent_idx].saturating_add(overlap);
        }
        stack.push((idx, span.depth, eff_start, eff_end));
    }
    child_ns
}

/// Deterministic lower-middle median of a non-empty slice of nanosecond durations.
/// For even lengths `2k`, returns element `k - 1`.
#[must_use]
pub fn lower_middle_median_ns(values: &mut [u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    values[(values.len() - 1) / 2]
}

/// Category/crate prefix extracted from a span name for [`RangeGroupMode::Category`].
#[must_use]
pub fn span_category_prefix(name: &str) -> String {
    if let Some((prefix, _)) = name.split_once("::")
        && !prefix.is_empty()
    {
        return prefix.to_owned();
    }
    if let Some((prefix, _)) = name.split_once('.')
        && !prefix.is_empty()
    {
        return prefix.to_owned();
    }
    if let Some((prefix, _)) = name.split_once('/')
        && !prefix.is_empty()
    {
        return prefix.to_owned();
    }
    "(uncategorized)".to_owned()
}

/// Count decade bucket label (`"1-9"`, `"10-99"`, `"100-999"`, ...) for
/// [`RangeGroupMode::CountDecade`].
#[must_use]
pub fn count_decade_label(count: u64) -> String {
    if count == 0 {
        return "0".to_owned();
    }
    let mut low = 1_u64;
    while let Some(next) = low.checked_mul(10) {
        if count < next {
            return format!("{low}-{}", next - 1);
        }
        low = next;
    }
    format!("{low}+")
}

/// Numeric ordering key for decade buckets so `"1-9"` sorts before `"10-99"` and `"100-999"`.
fn decade_order(label: &str) -> u64 {
    label
        .split(['-', '+'])
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

/// Deterministic tie-break key for span instances: earliest start, then thread index, then depth,
/// then span index.
fn span_order_key(s: &SpanRef) -> (u64, usize, u16, usize) {
    (s.start_ns, s.thread_index, s.depth, s.span_index)
}

/// Builds a [`SpanRef`] from a strip thread span.
fn make_span_ref(
    strip: &TimelineStrip,
    thread_index: usize,
    thread_name: &str,
    span_index: usize,
    span: &CaptureSpan,
) -> SpanRef {
    let end = span.end_ns.max(span.start_ns);
    SpanRef {
        name: span.name.clone(),
        thread: thread_name.to_owned(),
        thread_index,
        span_index,
        frame: frame_for_timestamp(&strip.frames, span.start_ns),
        start_ns: span.start_ns,
        end_ns: end,
        duration_ms: ns_to_ms_rounded(end.saturating_sub(span.start_ns)),
        depth: span.depth,
    }
}

/// Computes the range timer table for `strip` over `range` (`None` = the full strip).
///
/// `clipped_hint` propagates upstream clipping (for example when a requested frame range fell
/// partially outside the retained history). Both `profiler.range_table` and the editor's Profiler
/// panel call this function so their numbers match identically.
#[must_use]
pub fn compute_range_table(
    strip: &TimelineStrip,
    range: Option<TimeRange>,
    clipped_hint: bool,
    options: &RangeTableOptions,
) -> RangeTable {
    let _span = tracing::info_span!("profiler_compute_range_table").entered();
    let (eff_range, clamp_clipped) = match range {
        Some(r) => r.clamp_to_strip(strip),
        None => (TimeRange::for_strip(strip), false),
    };
    let clipped = clipped_hint || clamp_clipped;
    let intersecting_frames: BTreeSet<u64> = strip
        .frames
        .iter()
        .filter(|f| frame_intersects_range(f, eff_range))
        .map(|f| f.number)
        .collect();
    let frames_in_range = intersecting_frames.len();
    let filter_lower = options
        .filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let thread_filter = options.threads.as_ref().filter(|list| !list.is_empty());

    // Key is `(optional_thread_group, span_name)`.
    struct Acc {
        threads: BTreeSet<String>,
        count: u64,
        inclusive_total_ns: u128,
        exclusive_total_ns: u128,
        instance_durations_ns: Vec<u64>,
        per_frame_ns: BTreeMap<u64, u64>,
        frames_present: BTreeSet<u64>,
        longest: Option<(u64, SpanRef)>,
        shortest: Option<(u64, SpanRef)>,
    }

    let mut groups: BTreeMap<(Option<String>, String), Acc> = BTreeMap::new();
    let mut total_spans_in_range = 0_u64;

    let clip_for_exclusive =
        (options.mode == RangeAggregationMode::PerInstance && options.clip_to_range).then_some(eff_range);

    for (thread_idx, thread) in strip.combined.threads.iter().enumerate() {
        if let Some(allowed) = thread_filter
            && !allowed.iter().any(|name| name == &thread.name)
        {
            continue;
        }
        let child_ns = direct_child_ns_per_span(&thread.spans, clip_for_exclusive);
        for (span_idx, span) in thread.spans.iter().enumerate() {
            let span_frame = frame_for_timestamp(&strip.frames, span.start_ns);
            let included = match options.mode {
                RangeAggregationMode::PerInstance => span_intersects_range(span, eff_range),
                RangeAggregationMode::PerFrame => {
                    if strip.frames.is_empty() {
                        span_intersects_range(span, eff_range)
                    } else {
                        span_frame.is_some_and(|n| intersecting_frames.contains(&n))
                    }
                }
            };
            if !included {
                continue;
            }
            total_spans_in_range += 1;

            if let Some(needle) = &filter_lower
                && !span.name.to_ascii_lowercase().contains(needle.as_str())
            {
                continue;
            }

            let raw_start = span.start_ns;
            let raw_end = span.end_ns.max(raw_start);
            let incl_ns = match clip_for_exclusive {
                Some(r) => {
                    let s = raw_start.max(r.start_ns);
                    let e = raw_end.min(r.end_ns).max(s);
                    e.saturating_sub(s)
                }
                None => raw_end.saturating_sub(raw_start),
            };
            let excl_ns = incl_ns.saturating_sub(child_ns[span_idx]);

            let key = (
                (options.group == RangeGroupMode::Thread).then(|| thread.name.clone()),
                span.name.clone(),
            );
            let acc = groups.entry(key).or_insert_with(|| Acc {
                threads: BTreeSet::new(),
                count: 0,
                inclusive_total_ns: 0,
                exclusive_total_ns: 0,
                instance_durations_ns: Vec::new(),
                per_frame_ns: BTreeMap::new(),
                frames_present: BTreeSet::new(),
                longest: None,
                shortest: None,
            });
            acc.threads.insert(thread.name.clone());
            acc.count += 1;
            acc.inclusive_total_ns += u128::from(incl_ns);
            acc.exclusive_total_ns += u128::from(excl_ns);
            if options.mode == RangeAggregationMode::PerInstance {
                acc.instance_durations_ns.push(incl_ns);
            }
            if let Some(fnum) = span_frame {
                acc.frames_present.insert(fnum);
                if options.mode == RangeAggregationMode::PerFrame {
                    let entry = acc.per_frame_ns.entry(fnum).or_insert(0);
                    *entry = entry.saturating_add(incl_ns);
                }
            } else if options.mode == RangeAggregationMode::PerFrame {
                let entry = acc.per_frame_ns.entry(0).or_insert(0);
                *entry = entry.saturating_add(incl_ns);
            }

            let candidate = make_span_ref(strip, thread_idx, &thread.name, span_idx, span);
            let update_longest = match &acc.longest {
                None => true,
                Some((best_dur, best_ref)) => {
                    incl_ns > *best_dur
                        || (incl_ns == *best_dur && span_order_key(&candidate) < span_order_key(best_ref))
                }
            };
            if update_longest {
                acc.longest = Some((incl_ns, candidate.clone()));
            }
            let update_shortest = match &acc.shortest {
                None => true,
                Some((best_dur, best_ref)) => {
                    incl_ns < *best_dur
                        || (incl_ns == *best_dur && span_order_key(&candidate) < span_order_key(best_ref))
                }
            };
            if update_shortest {
                acc.shortest = Some((incl_ns, candidate));
            }
        }
    }

    let mut rows: Vec<RangeTableRow> = groups
        .into_iter()
        .filter_map(|((thread_group, name), acc)| {
            let (_, longest) = acc.longest?;
            let (_, shortest) = acc.shortest?;
            let mut samples_ns: Vec<u64> = match options.mode {
                RangeAggregationMode::PerInstance => acc.instance_durations_ns,
                RangeAggregationMode::PerFrame => {
                    let mut vals: Vec<u64> = acc.per_frame_ns.into_values().collect();
                    if options.include_empty_frames && frames_in_range > vals.len() {
                        vals.resize(frames_in_range, 0);
                    }
                    vals
                }
            };
            let min_ns = samples_ns.iter().copied().min().unwrap_or(0);
            let max_ns = samples_ns.iter().copied().max().unwrap_or(0);
            let sum_samples: u128 = samples_ns.iter().map(|&v| u128::from(v)).sum();
            let mean_ms = if samples_ns.is_empty() {
                0.0
            } else {
                round_ms_3((sum_samples as f64 / samples_ns.len() as f64) / 1.0e6)
            };
            let median_ns = lower_middle_median_ns(&mut samples_ns);
            let group = match options.group {
                RangeGroupMode::Flat => None,
                RangeGroupMode::Thread => thread_group,
                RangeGroupMode::Category => Some(span_category_prefix(&name)),
                RangeGroupMode::CountDecade => Some(count_decade_label(acc.count)),
            };
            let incl_total_ms = round_ms_3(acc.inclusive_total_ns as f64 / 1.0e6);
            let excl_total_ms = round_ms_3(acc.exclusive_total_ns as f64 / 1.0e6);
            Some(RangeTableRow {
                name,
                group,
                threads: acc.threads.into_iter().collect(),
                count: acc.count,
                frames_present: acc.frames_present.len(),
                inclusive_total_ms: incl_total_ms,
                exclusive_total_ms: excl_total_ms,
                min_ms: ns_to_ms_rounded(min_ns),
                max_ms: ns_to_ms_rounded(max_ns),
                mean_ms,
                median_ms: ns_to_ms_rounded(median_ns),
                longest,
                shortest,
            })
        })
        .collect();

    sort_range_rows(&mut rows, options.group, options.sort, options.descending);

    RangeTable {
        range: eff_range,
        range_ms: (
            ns_to_ms_rounded(eff_range.start_ns),
            ns_to_ms_rounded(eff_range.end_ns),
        ),
        clipped,
        mode: options.mode,
        include_empty_frames: options.include_empty_frames,
        clip_to_range: options.clip_to_range,
        sort: options.sort,
        descending: options.descending,
        group: options.group,
        frames_in_range,
        total_spans_in_range,
        rows,
    }
}

/// Sorts range table rows deterministically by group (when grouped), active column, and name.
fn sort_range_rows(
    rows: &mut [RangeTableRow],
    group_mode: RangeGroupMode,
    sort: RangeSortColumn,
    descending: bool,
) {
    rows.sort_by(|a, b| {
        let group_cmp = match group_mode {
            RangeGroupMode::Flat => std::cmp::Ordering::Equal,
            RangeGroupMode::CountDecade => {
                let ga = a.group.as_deref().map_or(0, decade_order);
                let gb = b.group.as_deref().map_or(0, decade_order);
                ga.cmp(&gb)
            }
            RangeGroupMode::Thread | RangeGroupMode::Category => a.group.cmp(&b.group),
        };
        if group_cmp != std::cmp::Ordering::Equal {
            return group_cmp;
        }
        let col_cmp = match sort {
            RangeSortColumn::Name => a.name.cmp(&b.name),
            RangeSortColumn::Count => a.count.cmp(&b.count),
            RangeSortColumn::InclusiveTotal => a.inclusive_total_ms.total_cmp(&b.inclusive_total_ms),
            RangeSortColumn::ExclusiveTotal => a.exclusive_total_ms.total_cmp(&b.exclusive_total_ms),
            RangeSortColumn::Min => a.min_ms.total_cmp(&b.min_ms),
            RangeSortColumn::Max => a.max_ms.total_cmp(&b.max_ms),
            RangeSortColumn::Mean => a.mean_ms.total_cmp(&b.mean_ms),
            RangeSortColumn::Median => a.median_ms.total_cmp(&b.median_ms),
        };
        let ordered = if descending { col_cmp.reverse() } else { col_cmp };
        ordered
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.group.cmp(&b.group))
    });
}

/// Which extreme instance [`jump_to_instance`] finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JumpKind {
    /// Instance with the largest duration.
    Longest,
    /// Instance with the smallest duration.
    Shortest,
}

impl JumpKind {
    /// Wire key (`"longest"` or `"shortest"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Longest => "longest",
            Self::Shortest => "shortest",
        }
    }

    /// Parses `"longest"` or `"shortest"`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "longest" | "max" => Some(Self::Longest),
            "shortest" | "min" => Some(Self::Shortest),
            _ => None,
        }
    }
}

/// Finds the longest or shortest instance of `span_name` in `strip`, either overall (`range: None`)
/// or intersecting `range` (`Some(range)`). Ties break deterministically by earliest start time.
#[must_use]
pub fn jump_to_instance(
    strip: &TimelineStrip,
    span_name: &str,
    kind: JumpKind,
    range: Option<TimeRange>,
) -> Option<SpanRef> {
    let mut best: Option<(u64, SpanRef)> = None;
    for (thread_idx, thread) in strip.combined.threads.iter().enumerate() {
        for (span_idx, span) in thread.spans.iter().enumerate() {
            if span.name != span_name {
                continue;
            }
            if let Some(r) = range
                && !span_intersects_range(span, r)
            {
                continue;
            }
            let cand = make_span_ref(strip, thread_idx, &thread.name, span_idx, span);
            let dur = cand.duration_ns();
            let better = match (&best, kind) {
                (None, _) => true,
                (Some((best_dur, best_ref)), JumpKind::Longest) => {
                    dur > *best_dur || (dur == *best_dur && span_order_key(&cand) < span_order_key(best_ref))
                }
                (Some((best_dur, best_ref)), JumpKind::Shortest) => {
                    dur < *best_dur || (dur == *best_dur && span_order_key(&cand) < span_order_key(best_ref))
                }
            };
            if better {
                best = Some((dur, cand));
            }
        }
    }
    best.map(|(_, r)| r)
}

/// Every instance of `span_name` in `strip` (optionally limited to `range`), in start-time order.
/// Used to highlight or isolate all instances of a span on the timeline.
#[must_use]
pub fn all_instances_of(strip: &TimelineStrip, span_name: &str, range: Option<TimeRange>) -> Vec<SpanRef> {
    let mut out = Vec::new();
    for (thread_idx, thread) in strip.combined.threads.iter().enumerate() {
        for (span_idx, span) in thread.spans.iter().enumerate() {
            if span.name != span_name {
                continue;
            }
            if let Some(r) = range
                && !span_intersects_range(span, r)
            {
                continue;
            }
            out.push(make_span_ref(strip, thread_idx, &thread.name, span_idx, span));
        }
    }
    out.sort_by_key(span_order_key);
    out
}

/// Per-frame total inclusive duration `(frame_number, total_ms)` for `span_name` across every
/// frame in `strip` (0.0 ms for frames where the span did not run). Used to plot a span name as a
/// series overlay on the frame strip.
#[must_use]
pub fn span_series_over_frames(strip: &TimelineStrip, span_name: &str) -> Vec<(u64, f64)> {
    let mut by_frame: BTreeMap<u64, u64> = BTreeMap::new();
    for thread in &strip.combined.threads {
        for span in &thread.spans {
            if span.name != span_name {
                continue;
            }
            if let Some(fnum) = frame_for_timestamp(&strip.frames, span.start_ns) {
                let dur = span.end_ns.saturating_sub(span.start_ns);
                let entry = by_frame.entry(fnum).or_insert(0);
                *entry = entry.saturating_add(dur);
            }
        }
    }
    strip
        .frames
        .iter()
        .map(|f| {
            (
                f.number,
                ns_to_ms_rounded(by_frame.get(&f.number).copied().unwrap_or(0)),
            )
        })
        .collect()
}

/// Formats range table rows as tab-separated text with a header row for clipboard copy.
#[must_use]
pub fn format_rows_tsv(rows: &[RangeTableRow]) -> String {
    let mut out = String::from(
        "Name\tCount\tInclusive Total (ms)\tExclusive Total (ms)\tMin (ms)\tMax (ms)\tMean (ms)\tMedian (ms)\n",
    );
    for row in rows {
        out.push_str(&format!(
            "{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\n",
            row.name,
            row.count,
            row.inclusive_total_ms,
            row.exclusive_total_ms,
            row.min_ms,
            row.max_ms,
            row.mean_ms,
            row.median_ms
        ));
    }
    out
}

/// Search query for [`search_spans`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SpanSearchQuery {
    /// Text to match against span names (empty query yields zero matches).
    pub query: String,
    /// When `true`, match the entire span name; when `false`, match as a substring.
    pub exact: bool,
    /// When `true`, match case-sensitively; default `false` (case-insensitive).
    pub case_sensitive: bool,
    /// Optional thread name filter (exact match).
    pub thread: Option<String>,
    /// Optional minimum duration in milliseconds (inclusive).
    pub min_ms: Option<f64>,
    /// Optional maximum duration in milliseconds (inclusive).
    pub max_ms: Option<f64>,
    /// Optional time range restriction (matches only spans intersecting `range`).
    pub range: Option<TimeRange>,
}

/// Stepping direction for [`step_search`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchDirection {
    /// Step forward to the next match in start-time order (earliest when nothing selected).
    #[default]
    Next,
    /// Step backward to the previous match in start-time order (latest when nothing selected).
    Prev,
    /// Jump to the first (earliest) match.
    First,
    /// Jump to the last (latest) match.
    Last,
}

impl SearchDirection {
    /// Wire key (`"next"`, `"prev"`, `"first"`, `"last"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Next => "next",
            Self::Prev => "prev",
            Self::First => "first",
            Self::Last => "last",
        }
    }

    /// Parses a search direction key.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "next" => Some(Self::Next),
            "prev" | "previous" => Some(Self::Prev),
            "first" => Some(Self::First),
            "last" => Some(Self::Last),
            _ => None,
        }
    }
}

/// Position of the currently selected span used as the starting cursor for [`step_search`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchCursor {
    /// Thread name of the selected span.
    pub thread: String,
    /// Start timestamp on the strip axis, ns.
    pub start_ns: u64,
    /// End timestamp on the strip axis, ns.
    pub end_ns: u64,
    /// Nesting depth on its thread.
    pub depth: u16,
}

/// Result of [`step_search`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchStep {
    /// Zero-based index of [`Self::span`] inside the match list.
    pub index: usize,
    /// Total number of matches.
    pub total: usize,
    /// The selected match.
    pub span: SpanRef,
    /// `true` when stepping wrapped around the start or end of the match list.
    pub wrapped: bool,
}

impl SearchStep {
    /// Human-readable `"k of n"` counter (1-based).
    #[must_use]
    pub fn label(&self) -> String {
        format!("{} of {}", self.index + 1, self.total)
    }
}

/// Finds every span in `strip` matching all conditions of `query`, sorted in start-time order
/// (`start_ns`, then `thread_index`, then `depth`, then `span_index`).
#[must_use]
pub fn search_spans(strip: &TimelineStrip, query: &SpanSearchQuery) -> Vec<SpanRef> {
    let _span = tracing::info_span!("profiler_search_spans").entered();
    if query.query.is_empty() {
        return Vec::new();
    }
    let needle_lower = (!query.case_sensitive).then(|| query.query.to_ascii_lowercase());
    let mut matches = Vec::new();
    for (thread_idx, thread) in strip.combined.threads.iter().enumerate() {
        if let Some(wanted_thread) = &query.thread
            && &thread.name != wanted_thread
        {
            continue;
        }
        for (span_idx, span) in thread.spans.iter().enumerate() {
            let name_ok = match (&needle_lower, query.exact) {
                (Some(lower), true) => span.name.to_ascii_lowercase() == *lower,
                (Some(lower), false) => span.name.to_ascii_lowercase().contains(lower.as_str()),
                (None, true) => span.name == query.query,
                (None, false) => span.name.contains(query.query.as_str()),
            };
            if !name_ok {
                continue;
            }
            if let Some(r) = query.range
                && !span_intersects_range(span, r)
            {
                continue;
            }
            let dur_ms = span.end_ns.saturating_sub(span.start_ns) as f64 / 1.0e6;
            if let Some(min_ms) = query.min_ms
                && dur_ms < min_ms
            {
                continue;
            }
            if let Some(max_ms) = query.max_ms
                && dur_ms > max_ms
            {
                continue;
            }
            matches.push(make_span_ref(strip, thread_idx, &thread.name, span_idx, span));
        }
    }
    matches.sort_by_key(span_order_key);
    matches
}

/// Steps through `matches` (sorted in start-time order by [`search_spans`]) starting from
/// `current` in `direction`.
///
/// - When `current` is `None`: [`SearchDirection::Next`] and [`SearchDirection::First`] select the
///   earliest match; [`SearchDirection::Prev`] and [`SearchDirection::Last`] select the latest.
/// - Stepping past the last (or before the first) wraps only when `wrap` is `true`; otherwise
///   returns `None`.
#[must_use]
pub fn step_search(
    matches: &[SpanRef],
    current: Option<&SearchCursor>,
    direction: SearchDirection,
    wrap: bool,
) -> Option<SearchStep> {
    let total = matches.len();
    if total == 0 {
        return None;
    }
    let make = |index: usize, wrapped: bool| SearchStep {
        index,
        total,
        span: matches[index].clone(),
        wrapped,
    };
    match direction {
        SearchDirection::First => Some(make(0, false)),
        SearchDirection::Last => Some(make(total - 1, false)),
        SearchDirection::Next => {
            let Some(cur) = current else {
                return Some(make(0, false));
            };
            if let Some(pos) = matches.iter().position(|m| {
                m.thread == cur.thread
                    && m.start_ns == cur.start_ns
                    && m.end_ns == cur.end_ns
                    && m.depth == cur.depth
            }) {
                if pos + 1 < total {
                    Some(make(pos + 1, false))
                } else if wrap {
                    Some(make(0, true))
                } else {
                    None
                }
            } else if let Some(pos) = matches.iter().position(|m| {
                (m.start_ns, m.depth, m.end_ns, m.thread.as_str())
                    > (cur.start_ns, cur.depth, cur.end_ns, cur.thread.as_str())
            }) {
                Some(make(pos, false))
            } else if wrap {
                Some(make(0, true))
            } else {
                None
            }
        }
        SearchDirection::Prev => {
            let Some(cur) = current else {
                return Some(make(total - 1, false));
            };
            if let Some(pos) = matches.iter().position(|m| {
                m.thread == cur.thread
                    && m.start_ns == cur.start_ns
                    && m.end_ns == cur.end_ns
                    && m.depth == cur.depth
            }) {
                if pos > 0 {
                    Some(make(pos - 1, false))
                } else if wrap {
                    Some(make(total - 1, true))
                } else {
                    None
                }
            } else if let Some(pos) = matches.iter().rposition(|m| {
                (m.start_ns, m.depth, m.end_ns, m.thread.as_str())
                    < (cur.start_ns, cur.depth, cur.end_ns, cur.thread.as_str())
            }) {
                Some(make(pos, false))
            } else if wrap {
                Some(make(total - 1, true))
            } else {
                None
            }
        }
    }
}

/// Appends a synthetic `"GPU"` queue thread to `strip` populated from per-frame GPU pass timings
/// `(frame_number, passes)`. Each frame's passes lay out sequentially starting at that frame's
/// `start_ns` on the strip axis. Does nothing when no frame has GPU passes.
pub fn append_gpu_queue_rows(strip: &mut TimelineStrip, per_frame_passes: &[(u64, Vec<GpuPassTime>)]) {
    let mut spans = Vec::new();
    for frame in &strip.frames {
        let Some((_, passes)) = per_frame_passes.iter().find(|(n, _)| *n == frame.number) else {
            continue;
        };
        let mut cursor = frame.start_ns;
        for pass in passes {
            if !pass.ms.is_finite() || pass.ms <= 0.0 {
                continue;
            }
            let dur_ns = (pass.ms * 1.0e6).round().max(1.0) as u64;
            let end = cursor.saturating_add(dur_ns);
            spans.push(CaptureSpan {
                name: format!("gpu::{}", pass.pass),
                start_ns: cursor,
                end_ns: end,
                depth: 0,
            });
            cursor = end;
        }
    }
    if spans.is_empty() {
        return;
    }
    let next_index = strip
        .combined
        .threads
        .iter()
        .map(|t| t.index)
        .max()
        .map_or(0, |m| m.saturating_add(1));
    strip.combined.threads.push(CaptureThread {
        index: next_index,
        name: "GPU".to_owned(),
        spans,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile_capture::{CaptureTimelineFrame, timeline_strip};

    fn span(name: &str, start_us: u64, end_us: u64, depth: u16) -> CaptureSpan {
        CaptureSpan {
            name: name.to_owned(),
            start_ns: start_us * 1_000,
            end_ns: end_us * 1_000,
            depth,
        }
    }

    fn frame_with(
        number: u64,
        frame_us: u64,
        threads: Vec<(&str, Vec<CaptureSpan>)>,
    ) -> CaptureTimelineFrame {
        CaptureTimelineFrame {
            number,
            frame_ns: frame_us * 1_000,
            dropped: 0,
            threads: threads
                .into_iter()
                .enumerate()
                .map(|(i, (name, spans))| CaptureThread {
                    index: i as u32,
                    name: name.to_owned(),
                    spans,
                })
                .collect(),
        }
    }

    /// AC #1: 300 retained frames, range across frames 10..=20 matches brute-force span counts.
    #[test]
    fn range_table_over_300_frames_matches_brute_force_counts_for_frames_10_to_20() {
        let frames: Vec<CaptureTimelineFrame> = (0..300u64)
            .map(|n| {
                let mut main_spans = vec![span("frame_root", 0, 10_000, 0)];
                // Even frames run `physics` twice (1 ms + 2 ms), odd frames once (1.5 ms).
                if n.is_multiple_of(2) {
                    main_spans.push(span("physics", 1_000, 2_000, 1));
                    main_spans.push(span("physics", 3_000, 5_000, 1));
                } else {
                    main_spans.push(span("physics", 1_000, 2_500, 1));
                }
                main_spans.push(span("render", 6_000, 9_000, 1));
                let worker_spans = vec![span("worker_job", 2_000, 4_000, 0)];
                frame_with(n, 10_000, vec![("main", main_spans), ("worker-0", worker_spans)])
            })
            .collect();
        let strip = timeline_strip(&frames);
        assert_eq!(strip.frames.len(), 300);

        let (range, clipped) = TimeRange::for_frames(&strip, 10, 20);
        assert!(!clipped);
        let table = compute_range_table(&strip, Some(range), clipped, &RangeTableOptions::default());
        assert_eq!(table.frames_in_range, 11);
        assert!(!table.clipped);

        // Brute-force count over the exact same range.
        let mut brute: BTreeMap<String, u64> = BTreeMap::new();
        for t in &strip.combined.threads {
            for s in &t.spans {
                if span_intersects_range(s, range) {
                    *brute.entry(s.name.clone()).or_insert(0) += 1;
                }
            }
        }
        assert_eq!(table.rows.len(), brute.len());
        for row in &table.rows {
            assert_eq!(
                Some(&row.count),
                brute.get(&row.name),
                "count mismatch for {}",
                row.name
            );
        }
        // Check exact exclusive time on `frame_root`:
        // Even frame (6 frames): 10 - (1 + 2 + 3) = 4 ms exclusive.
        // Odd frame (5 frames): 10 - (1.5 + 3) = 5.5 ms exclusive.
        // Total exclusive = 6*4 + 5*5.5 = 24 + 27.5 = 51.5 ms.
        let root = table.rows.iter().find(|r| r.name == "frame_root").expect("root");
        assert_eq!(root.inclusive_total_ms, 110.0);
        assert_eq!(root.exclusive_total_ms, 51.5);
    }

    /// AC #3: Per-frame mode — a name running twice in frame A (1 ms each) and once in frame B
    /// (3 ms) gives max 3, min 2, mean 2.5, lower-middle median 2 over those two frames.
    #[test]
    fn per_frame_mode_sums_instances_per_frame_and_supports_empty_frames() {
        let frames = vec![
            frame_with(
                0,
                5_000,
                vec![(
                    "main",
                    vec![span("tick", 0, 1_000, 0), span("tick", 2_000, 3_000, 0)],
                )],
            ),
            frame_with(1, 5_000, vec![("main", vec![span("tick", 0, 3_000, 0)])]),
            frame_with(2, 5_000, vec![("main", vec![span("other", 0, 1_000, 0)])]),
        ];
        let strip = timeline_strip(&frames);

        // Two frames (0..=1): A = 2 ms, B = 3 ms -> min 2, max 3, mean 2.5, median 2.
        let (ab_range, _) = TimeRange::for_frames(&strip, 0, 1);
        let opts = RangeTableOptions {
            mode: RangeAggregationMode::PerFrame,
            ..Default::default()
        };
        let table = compute_range_table(&strip, Some(ab_range), false, &opts);
        let row = table.rows.iter().find(|r| r.name == "tick").expect("tick");
        assert_eq!(row.count, 3);
        assert_eq!(row.frames_present, 2);
        assert_eq!(row.min_ms, 2.0);
        assert_eq!(row.max_ms, 3.0);
        assert_eq!(row.mean_ms, 2.5);
        assert_eq!(row.median_ms, 2.0);

        // All three frames with include_empty_frames = true -> samples [0, 2, 3]: min 0, median 2, mean 1.667.
        let opts_empty = RangeTableOptions {
            mode: RangeAggregationMode::PerFrame,
            include_empty_frames: true,
            ..Default::default()
        };
        let all = compute_range_table(&strip, None, false, &opts_empty);
        let tick = all.rows.iter().find(|r| r.name == "tick").expect("tick");
        assert_eq!(tick.min_ms, 0.0);
        assert_eq!(tick.max_ms, 3.0);
        assert_eq!(tick.median_ms, 2.0);
        assert!((tick.mean_ms - 1.667).abs() <= 0.001, "{}", tick.mean_ms);
    }

    /// Recursion & clipping: exclusive subtracts only direct children; clip_to_range trims edges.
    #[test]
    fn recursion_exclusive_time_and_clip_to_range_are_exact() {
        let frames = vec![frame_with(
            0,
            10_000,
            vec![(
                "main",
                vec![
                    span("rec", 0, 10_000, 0),
                    span("rec", 2_000, 6_000, 1),
                    span("leaf", 3_000, 4_000, 2),
                ],
            )],
        )];
        let strip = timeline_strip(&frames);
        let table = compute_range_table(&strip, None, false, &RangeTableOptions::default());
        let rec = table.rows.iter().find(|r| r.name == "rec").expect("rec");
        // Outer rec: incl 10, direct child inner rec 4 -> excl 6.
        // Inner rec: incl 4, direct child leaf 1 -> excl 3.
        // Total: count 2, incl 14, excl 9, min 4, max 10, mean 7, lower-middle median 4.
        assert_eq!(rec.count, 2);
        assert_eq!(rec.inclusive_total_ms, 14.0);
        assert_eq!(rec.exclusive_total_ms, 9.0);
        assert_eq!(rec.min_ms, 4.0);
        assert_eq!(rec.max_ms, 10.0);
        assert_eq!(rec.mean_ms, 7.0);
        assert_eq!(rec.median_ms, 4.0);

        // Mid-frame range [1 ms, 5 ms]: unclipped uses full durations; clipped uses overlaps.
        let mid = TimeRange::from_ms(1.0, 5.0);
        let clipped = compute_range_table(
            &strip,
            Some(mid),
            false,
            &RangeTableOptions {
                clip_to_range: true,
                ..Default::default()
            },
        );
        let rec_c = clipped.rows.iter().find(|r| r.name == "rec").expect("rec");
        // Outer clipped to [1,5] = 4 ms, inner clipped to [2,5] = 3 ms -> outer excl = 1 ms.
        // Inner clipped to [2,5] = 3 ms, leaf [3,4] = 1 ms -> inner excl = 2 ms.
        assert_eq!(rec_c.inclusive_total_ms, 7.0);
        assert_eq!(rec_c.exclusive_total_ms, 3.0);
    }

    /// Grouping, sorting, filtering, jump to longest/shortest, frame series, and TSV copy.
    #[test]
    fn grouping_sorting_jump_series_and_tsv() {
        let frames = vec![
            frame_with(
                5,
                10_000,
                vec![
                    (
                        "main",
                        vec![
                            span("render::pass", 0, 2_000, 0),
                            span("ai.plan", 3_000, 8_000, 0),
                        ],
                    ),
                    ("worker", vec![span("render::pass", 1_000, 5_000, 0)]),
                ],
            ),
            frame_with(6, 10_000, vec![("main", vec![span("render::pass", 0, 1_000, 0)])]),
        ];
        let strip = timeline_strip(&frames);

        // Group by thread splits `render::pass` into main and worker rows.
        let by_thread = compute_range_table(
            &strip,
            None,
            false,
            &RangeTableOptions {
                group: RangeGroupMode::Thread,
                sort: RangeSortColumn::Name,
                descending: false,
                ..Default::default()
            },
        );
        assert_eq!(by_thread.rows.len(), 3);
        assert_eq!(by_thread.rows[0].group.as_deref(), Some("main"));
        assert_eq!(by_thread.rows[2].group.as_deref(), Some("worker"));

        // Group by category extracts `render` and `ai`.
        let by_cat = compute_range_table(
            &strip,
            None,
            false,
            &RangeTableOptions {
                group: RangeGroupMode::Category,
                ..Default::default()
            },
        );
        let groups: Vec<Option<&str>> = by_cat.rows.iter().map(|r| r.group.as_deref()).collect();
        assert_eq!(groups, [Some("ai"), Some("render")]);

        // Jump to longest/shortest finds exact instances.
        let longest = jump_to_instance(&strip, "render::pass", JumpKind::Longest, None).expect("longest");
        assert_eq!(longest.thread, "worker");
        assert_eq!(longest.duration_ms, 4.0);
        let shortest = jump_to_instance(&strip, "render::pass", JumpKind::Shortest, None).expect("shortest");
        assert_eq!(shortest.frame, Some(6));
        assert_eq!(shortest.duration_ms, 1.0);

        // Frame series sums instances per frame (frame 5: 2+4=6 ms, frame 6: 1 ms).
        assert_eq!(
            span_series_over_frames(&strip, "render::pass"),
            [(5, 6.0), (6, 1.0)]
        );

        // TSV formatting includes header and row columns.
        let tsv = format_rows_tsv(&by_cat.rows);
        assert!(tsv.starts_with("Name\tCount\tInclusive Total (ms)"));
        assert!(tsv.contains("render::pass\t3\t7.000"));
    }

    /// AC #5: Search substring, exact, thread/min/max conditions, next/prev from none, wrap on/off.
    #[test]
    fn search_and_stepping_match_spec_rules() {
        let frames = vec![
            frame_with(
                0,
                10_000,
                vec![
                    (
                        "main",
                        vec![
                            span("ShadowPass", 1_000, 2_000, 0),
                            span("shadow_cull", 4_000, 7_000, 0),
                        ],
                    ),
                    ("worker", vec![span("shadow_cull", 2_000, 2_500, 0)]),
                ],
            ),
            frame_with(1, 10_000, vec![("main", vec![span("ShadowPass", 0, 5_000, 0)])]),
        ];
        let strip = timeline_strip(&frames);

        // Substring case-insensitive matches all 4 spans in start-time order.
        let matches = search_spans(
            &strip,
            &SpanSearchQuery {
                query: "shadow".to_owned(),
                ..Default::default()
            },
        );
        assert_eq!(matches.len(), 4);
        assert!(matches.windows(2).all(|w| w[0].start_ns <= w[1].start_ns));

        // Next from no selection -> earliest (index 0); prev from no selection -> latest (index 3).
        let first = step_search(&matches, None, SearchDirection::Next, false).expect("first");
        assert_eq!((first.index, first.wrapped), (0, false));
        assert_eq!(first.label(), "1 of 4");
        let last = step_search(&matches, None, SearchDirection::Prev, false).expect("last");
        assert_eq!((last.index, last.wrapped), (3, false));

        // Stepping past last wraps only when wrap is on.
        assert!(
            step_search(
                &matches,
                Some(&last.span.as_cursor()),
                SearchDirection::Next,
                false
            )
            .is_none()
        );
        let wrapped_fwd = step_search(
            &matches,
            Some(&last.span.as_cursor()),
            SearchDirection::Next,
            true,
        )
        .expect("wrap");
        assert_eq!((wrapped_fwd.index, wrapped_fwd.wrapped), (0, true));

        // Stepping before first wraps only when wrap is on.
        assert!(
            step_search(
                &matches,
                Some(&first.span.as_cursor()),
                SearchDirection::Prev,
                false
            )
            .is_none()
        );
        let wrapped_back = step_search(
            &matches,
            Some(&first.span.as_cursor()),
            SearchDirection::Prev,
            true,
        )
        .expect("wrap");
        assert_eq!((wrapped_back.index, wrapped_back.wrapped), (3, true));

        // Exact + thread + min_ms filters combine with all-of logic.
        let filtered = search_spans(
            &strip,
            &SpanSearchQuery {
                query: "shadow_cull".to_owned(),
                exact: true,
                thread: Some("main".to_owned()),
                min_ms: Some(2.0),
                max_ms: Some(4.0),
                ..Default::default()
            },
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].duration_ms, 3.0);
    }

    #[test]
    fn gpu_queue_rows_align_with_strip_frames() {
        let frames = vec![
            frame_with(0, 10_000, vec![("main", vec![span("draw", 0, 5_000, 0)])]),
            frame_with(1, 10_000, vec![("main", vec![span("draw", 0, 5_000, 0)])]),
        ];
        let mut strip = timeline_strip(&frames);
        append_gpu_queue_rows(
            &mut strip,
            &[(
                1,
                vec![
                    GpuPassTime {
                        pass: "shadows".to_owned(),
                        ms: 1.5,
                    },
                    GpuPassTime {
                        pass: "lighting".to_owned(),
                        ms: 2.0,
                    },
                ],
            )],
        );
        let gpu = strip
            .combined
            .threads
            .iter()
            .find(|t| t.name == "GPU")
            .expect("GPU thread");
        assert_eq!(gpu.spans.len(), 2);
        assert_eq!(gpu.spans[0].name, "gpu::shadows");
        assert_eq!(gpu.spans[0].start_ns, 10_000_000);
        assert_eq!(gpu.spans[0].end_ns, 11_500_000);
        assert_eq!(gpu.spans[1].start_ns, 11_500_000);
        assert_eq!(gpu.spans[1].end_ns, 13_500_000);
    }
}
