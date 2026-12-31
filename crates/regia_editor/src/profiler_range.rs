// SPDX-License-Identifier: MPL-2.0
//! Multi-frame profiler timeline selection, range timer table state, background worker, and
//! editor agent methods (`docs/specs/83-prefab-profiler-volumes.md` § 4.5, `book/agents/profiler.md`,
//! ADR-14888).
//!
//! All aggregation and search math delegates to [`regia::telemetry::range_analysis`], the exact
//! module called by `profiler.range_table` and `profiler.find`, so the editor Profiler panel and
//! runtime agent methods always agree on every count and timing value.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use regia::telemetry::profile_capture::{
    CaptureStripFrame, CaptureTimelineFrame, TimelineStrip, timeline_strip,
};
use regia::telemetry::range_analysis::{
    JumpKind, RangeAggregationMode, RangeGroupMode, RangeSortColumn, RangeTable, RangeTableOptions,
    SearchDirection, SpanRef, SpanSearchQuery, TimeRange, compute_range_table, frame_for_timestamp,
    jump_to_instance, ns_to_ms_rounded, search_spans, span_series_over_frames, step_search, strip_extent_ns,
};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::profiler_source::{MAX_TIMELINE_FRAMES, ProfilerSource, ProfilerView, read_timeline_with};
use crate::trace_timeline::{MAX_ZOOM, TimelineView};
use crate::viewport_agent::Handler;

/// Frame-count threshold above which range table computation moves off the UI thread so large
/// selections never block repaints.
pub const ASYNC_RANGE_FRAME_THRESHOLD: usize = 100;

/// Default maximum rows returned by `editor.profiler_range_table`.
pub const DEFAULT_EDITOR_RANGE_LIMIT: usize = 200;

/// Default maximum matches returned by `editor.profiler_find`.
pub const DEFAULT_EDITOR_FIND_LIMIT: usize = 50;

/// Maximum rows or matches returned by editor range/find methods.
pub const MAX_EDITOR_RANGE_LIMIT: usize = 5_000;

/// Maximum nesting depth rendered per thread row on the multi-frame timeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DepthClamp {
    /// Two depth levels per thread (depths 0 and 1).
    Compact,
    /// Eight depth levels per thread (depths 0..8).
    #[default]
    Normal,
    /// All recorded nesting depths.
    Full,
}

impl DepthClamp {
    /// Wire key (`"compact"`, `"normal"`, or `"full"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Normal => "normal",
            Self::Full => "full",
        }
    }

    /// Parses `"compact"`, `"normal"`, or `"full"`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "compact" => Some(Self::Compact),
            "normal" => Some(Self::Normal),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    /// Maximum depth count (`None` = unlimited).
    #[must_use]
    pub const fn max_depth(self) -> Option<u16> {
        match self {
            Self::Compact => Some(2),
            Self::Normal => Some(8),
            Self::Full => None,
        }
    }
}

/// How timeline span bars are colored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpanColorMode {
    /// Stable hash of the span name into the theme's categorical palette.
    #[default]
    ByName,
    /// Log-scale duration ramp across the visible range.
    ByDuration,
}

impl SpanColorMode {
    /// Wire key (`"name"` or `"duration"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ByName => "name",
            Self::ByDuration => "duration",
        }
    }

    /// Parses `"name"` or `"duration"`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "name" | "by_name" => Some(Self::ByName),
            "duration" | "by_duration" => Some(Self::ByDuration),
            _ => None,
        }
    }
}

/// Visual emphasis state of a timeline bar for painting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanVisualState {
    /// Standard appearance.
    Normal,
    /// Currently selected concrete span instance.
    Selected,
    /// Highlighted because its name matches the isolated or highlighted name.
    Highlighted,
    /// Matched by the active search query.
    SearchMatch,
    /// Dimmed because another span name is isolated.
    Dimmed,
}

/// Deterministic FNV-1a hash mapping `span_name` into `0..palette_len` so identical span names
/// keep the same theme categorical color across frames and runs.
#[must_use]
pub fn span_name_palette_index(span_name: &str, palette_len: usize) -> usize {
    if palette_len == 0 {
        return 0;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in span_name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash as usize) % palette_len
}

/// Normalizes `duration_ms` onto `[0.0, 1.0]` on a log10 scale between `min_ms` and `max_ms`
/// (clamping sub-microsecond values to `0.001 ms`) for duration-colored timeline bars.
#[must_use]
pub fn duration_log_scale(duration_ms: f64, min_ms: f64, max_ms: f64) -> f32 {
    if !duration_ms.is_finite() || duration_ms <= 0.0 {
        return 0.0;
    }
    let lo = min_ms.max(0.001).log10();
    let hi = max_ms.max(min_ms.max(0.001) * 1.001).log10();
    let cur = duration_ms.max(0.001).log10();
    ((cur - lo) / (hi - lo)).clamp(0.0, 1.0) as f32
}

/// Computes a [`TimelineView`] that centers and frames `range` inside a timeline of total extent
/// `strip_extent_ns` and viewport width `width`.
#[must_use]
pub fn frame_range_in_view(strip_extent_ns: u64, range: TimeRange, width: f32) -> TimelineView {
    let total = strip_extent_ns.max(1) as f64;
    let width = if width.is_finite() && width > 0.0 {
        width
    } else {
        800.0
    };
    let span_len = range.duration_ns().max(1) as f64;
    let zoom = (total / span_len).clamp(1.0, f64::from(MAX_ZOOM)) as f32;
    let visible = total / f64::from(zoom);
    let center = (range.start_ns as f64 + range.end_ns as f64) * 0.5;
    let window_start = center - visible * 0.5;
    let room = (total - visible).max(0.0);
    let pan = if room <= 0.0 {
        0.0
    } else {
        (window_start / room).clamp(0.0, 1.0) as f32
    };
    TimelineView { zoom, pan, width }.clamped()
}

/// Computes a [`TimelineView`] that frames a single span instance with surrounding context padding
/// (4× the span's duration) so jumping to a match or longest/shortest instance scrolls it into view.
#[must_use]
pub fn frame_span_in_view(strip_extent_ns: u64, span: &SpanRef, width: f32) -> TimelineView {
    let total = strip_extent_ns.max(1);
    let dur = span.duration_ns().max(1);
    let pad = dur.saturating_mul(2).min(total / 2);
    let start = span.start_ns.saturating_sub(pad);
    let end = span.end_ns.saturating_add(pad).min(total);
    frame_range_in_view(total, TimeRange::new(start, end), width)
}

struct WorkerJob {
    generation: u64,
    strip: Arc<TimelineStrip>,
    range: Option<TimeRange>,
    clipped: bool,
    options: RangeTableOptions,
}

struct WorkerReply {
    generation: u64,
    table: RangeTable,
}

struct WorkerChannels {
    tx: Sender<WorkerJob>,
    rx: Receiver<WorkerReply>,
}

/// Runs [`compute_range_table`] synchronously for small ranges (`<= ASYNC_RANGE_FRAME_THRESHOLD`
/// frames) and on a background worker thread for larger ranges, keeping the previous result
/// visible with `is_busy() == true` until completion.
pub struct RangeTableWorker {
    channels: Option<Mutex<WorkerChannels>>,
    completed: Arc<(Mutex<u64>, Condvar)>,
    busy: Arc<AtomicBool>,
    next_generation: u64,
    pending_generation: u64,
    last_request_hash: Option<u64>,
    /// Shared with the Timeline tab. A repaint clones the `Arc`, not the rows.
    latest: Option<Arc<RangeTable>>,
    /// The request `latest` answers. An older background reply does not replace it.
    latest_generation: u64,
}

impl Default for RangeTableWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for RangeTableWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RangeTableWorker")
            .field("busy", &self.is_busy())
            .field("pending_generation", &self.pending_generation)
            .field("has_latest", &self.latest.is_some())
            .finish()
    }
}

impl RangeTableWorker {
    /// Creates an idle worker (the background thread starts lazily on the first async request).
    #[must_use]
    pub fn new() -> Self {
        Self {
            channels: None,
            completed: Arc::new((Mutex::new(0), Condvar::new())),
            busy: Arc::new(AtomicBool::new(false)),
            next_generation: 1,
            pending_generation: 0,
            last_request_hash: None,
            latest: None,
            latest_generation: 0,
        }
    }

    fn ensure_started(&mut self) -> bool {
        if self.channels.is_some() {
            return true;
        }
        let (job_tx, job_rx) = channel::<WorkerJob>();
        let (reply_tx, reply_rx) = channel::<WorkerReply>();
        let completed = Arc::clone(&self.completed);
        let spawned = std::thread::Builder::new()
            .name("profiler-range-table".into())
            .spawn(move || {
                while let Ok(mut job) = job_rx.recv() {
                    // Coalesce queued jobs: always compute only the newest request.
                    while let Ok(newer) = job_rx.try_recv() {
                        job = newer;
                    }
                    let table = compute_range_table(&job.strip, job.range, job.clipped, &job.options);
                    let generation = job.generation;
                    if reply_tx.send(WorkerReply { generation, table }).is_err() {
                        break;
                    }
                    if let Ok(mut done) = completed.0.lock() {
                        *done = generation;
                        completed.1.notify_all();
                    }
                }
            });
        match spawned {
            Ok(_) => {
                self.channels = Some(Mutex::new(WorkerChannels {
                    tx: job_tx,
                    rx: reply_rx,
                }));
                true
            }
            Err(_) => false,
        }
    }

    /// Requests a range table computation for `(strip, range, options)` keyed by `request_hash`.
    /// When `request_hash` equals the previous request, no recomputation is triggered.
    pub fn request(
        &mut self,
        request_hash: u64,
        strip: Arc<TimelineStrip>,
        range: Option<TimeRange>,
        clipped: bool,
        options: RangeTableOptions,
    ) {
        if self.last_request_hash == Some(request_hash) {
            return;
        }
        self.last_request_hash = Some(request_hash);
        let frames_touched = strip.frames.len();
        if frames_touched <= ASYNC_RANGE_FRAME_THRESHOLD || !self.ensure_started() {
            let table = compute_range_table(&strip, range, clipped, &options);
            self.latest = Some(Arc::new(table));
            self.latest_generation = self.next_generation;
            self.pending_generation = self.next_generation;
            self.next_generation += 1;
            self.busy.store(false, Ordering::Release);
            return;
        }
        let generation = self.next_generation;
        self.next_generation += 1;
        self.pending_generation = generation;
        self.busy.store(true, Ordering::Release);
        let sent = self
            .channels
            .as_ref()
            .and_then(|c| c.lock().ok())
            .is_some_and(|guard| {
                guard
                    .tx
                    .send(WorkerJob {
                        generation,
                        strip,
                        range,
                        clipped,
                        options,
                    })
                    .is_ok()
            });
        if !sent {
            self.busy.store(false, Ordering::Release);
        }
    }

    /// Non-blocking poll draining any completed worker output into `latest`.
    pub fn poll(&mut self) -> Option<&RangeTable> {
        if let Some(channels) = &self.channels
            && let Ok(guard) = channels.lock()
        {
            while let Ok(reply) = guard.rx.try_recv() {
                if reply.generation > self.latest_generation {
                    self.latest = Some(Arc::new(reply.table));
                    self.latest_generation = reply.generation;
                }
                if reply.generation >= self.pending_generation {
                    self.busy.store(false, Ordering::Release);
                }
            }
        }
        self.latest.as_deref()
    }

    /// Blocks up to `timeout` until the pending background job completes, then returns the table.
    pub fn wait_idle(&mut self, timeout: Duration) -> Option<&RangeTable> {
        let target = self.pending_generation;
        if self.is_busy()
            && let Ok(guard) = self.completed.0.lock()
        {
            let _ = self
                .completed
                .1
                .wait_timeout_while(guard, timeout, |done| *done < target);
        }
        self.poll()
    }

    /// `true` while an asynchronous computation for a range over [`ASYNC_RANGE_FRAME_THRESHOLD`]
    /// frames is still running.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    /// The last completed table, if any.
    #[must_use]
    pub fn latest(&self) -> Option<&RangeTable> {
        self.latest.as_deref()
    }

    /// The last completed table as a shared allocation.
    ///
    /// The Timeline tab paints from this handle. Cloning it does not copy rows, so a repaint
    /// over a capture of millions of spans does not allocate a new row vector.
    #[must_use]
    pub fn latest_arc(&self) -> Option<Arc<RangeTable>> {
        self.latest.clone()
    }

    /// Whether `hash` is the request already stored, so the caller can skip cloning the strip.
    #[must_use]
    pub fn has_hash(&self, hash: u64) -> bool {
        self.last_request_hash == Some(hash)
    }

    /// Clears the cached request hash so the next [`Self::request`] recomputes.
    pub fn invalidate(&mut self) {
        self.last_request_hash = None;
    }
}

/// Computes a stable cache key for a range table request over a strip, range, and options.
#[must_use]
pub fn range_request_hash(
    source: &str,
    strip: &TimelineStrip,
    range: Option<TimeRange>,
    clipped: bool,
    options: &RangeTableOptions,
) -> u64 {
    let mut h = DefaultHasher::new();
    source.hash(&mut h);
    strip.frames.len().hash(&mut h);
    strip.frames.first().map(|f| f.number).hash(&mut h);
    strip.frames.last().map(|f| f.number).hash(&mut h);
    strip.combined.frame_ns.hash(&mut h);
    strip.combined.span_count().hash(&mut h);
    range.map(|r| (r.start_ns, r.end_ns)).hash(&mut h);
    clipped.hash(&mut h);
    options.mode.as_str().hash(&mut h);
    options.include_empty_frames.hash(&mut h);
    options.clip_to_range.hash(&mut h);
    options.sort.as_str().hash(&mut h);
    options.descending.hash(&mut h);
    options.group.as_str().hash(&mut h);
    options.filter.hash(&mut h);
    options.threads.hash(&mut h);
    h.finish()
}

/// A bookmark or a screenshot pin on the profiler frame strip.
///
/// Markers are view state. They are not stored in a `.rprof.json` capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StripMarker {
    /// Bookmark or screenshot.
    pub kind: StripMarkerKind,
    /// Time on the strip axis, nanoseconds.
    pub time_ns: u64,
    /// Short label shown on the marker button.
    pub label: String,
    /// Project-relative screenshot path when `kind` is a screenshot.
    pub path: Option<String>,
}

/// Which frame-strip pin a [`StripMarker`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripMarkerKind {
    /// A named time on the strip.
    Bookmark,
    /// A time that also has a screenshot file.
    Screenshot,
}

/// Editor state for the multi-frame profiler timeline, range timer table, and span search.
/// View state only — never placed on the document undo stack.
#[derive(Resource, Debug)]
pub struct ProfilerRangeState {
    /// Active dragged or frame-derived time range on the strip axis (`None` = whole strip).
    pub selected_range: Option<TimeRange>,
    /// Inclusive frame range picked in the frame strip (`(n, n)` for single click).
    pub selected_frames: Option<(u64, u64)>,
    /// `true` when the active frame or time selection extended past retained history.
    pub range_clipped: bool,
    /// Keep the full retained history in view on the frame strip.
    pub auto_fit: bool,
    /// Zoom the timeline view to the picked frames when selection changes.
    pub follow_selection: bool,
    /// Nesting depth clamp per thread row.
    pub depth_clamp: DepthClamp,
    /// Span bar color mode.
    pub color_mode: SpanColorMode,
    /// Concrete selected span instance on the timeline.
    pub selected_span: Option<SpanRef>,
    /// Double-click isolated span name (all non-matching spans dim).
    pub isolated_span: Option<String>,
    /// Span name highlighted from the range table.
    pub highlighted_span: Option<String>,
    /// Span name plotted as a per-frame series overlay on the frame strip.
    pub plotted_span: Option<String>,
    /// Active range timer table options.
    pub table_options: RangeTableOptions,
    /// Active search query.
    pub search: SpanSearchQuery,
    /// Whether search restricts matches to [`Self::selected_range`].
    pub search_inside_range: bool,
    /// Whether search next/prev wraps around at the ends.
    pub search_wrap: bool,
    /// Whether the inline search bar (Ctrl+F) is visible.
    pub search_open: bool,
    /// Cached matches from the last search evaluation.
    pub search_matches: Vec<SpanRef>,
    /// Current zero-based index inside [`Self::search_matches`].
    pub search_index: Option<usize>,
    /// The next Timeline flush writes the range table as CSV.
    pub export_table: bool,
    /// The next Timeline flush writes timeline spans as CSV.
    pub export_spans: bool,
    /// The size check was accepted for the pending CSV.
    pub export_confirmed: bool,
    /// Last CSV export status sentence.
    pub export_status: String,
    /// The pending size check is for timeline spans; otherwise it is the range table.
    pub export_confirm_spans: bool,
    /// Rows in the pending size check.
    pub export_confirm_rows: Option<u64>,
    /// Estimated bytes of the pending size check.
    pub export_confirm_bytes: u64,
    /// Background / cached range table worker.
    pub worker: RangeTableWorker,
    /// Strip built for the Timeline tab. Reused while the capture allocation is unchanged.
    retained: Option<(RetainedStripKey, Arc<TimelineStrip>)>,
    /// Per-frame durations of [`Self::plotted_span`]. Reused while the strip identity is unchanged.
    plot_series: Option<PlotSeriesCache>,
    /// Cached caller and callee trees for [`Self::highlighted_span`].
    pub call_trees: Option<regia::telemetry::call_tree::CallTrees>,
    /// Fingerprint of the inputs that produced [`Self::call_trees`].
    pub call_tree_stamp: u64,
    /// Levels walked below the highlighted span (1–32).
    pub call_tree_depth: usize,
    /// Bookmarks and screenshots drawn on the frame strip.
    pub markers: Vec<StripMarker>,
}

/// One plotted span's per-frame totals, keyed by the strip identity.
#[derive(Debug)]
struct PlotSeriesCache {
    name: String,
    key: u64,
    series: Arc<[(u64, f64)]>,
}

/// Identity of a capture the Timeline tab already turned into a [`TimelineStrip`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RetainedStripKey {
    frame_ptr: usize,
    span_count: usize,
    frame_ns: u64,
    number: u64,
    frames_len: usize,
    first_number: u64,
    last_start_ns: u64,
    source_hash: u64,
}

impl Default for ProfilerRangeState {
    fn default() -> Self {
        Self {
            selected_range: None,
            selected_frames: None,
            range_clipped: false,
            auto_fit: true,
            follow_selection: false,
            depth_clamp: DepthClamp::Normal,
            color_mode: SpanColorMode::ByName,
            selected_span: None,
            isolated_span: None,
            highlighted_span: None,
            plotted_span: None,
            table_options: RangeTableOptions::default(),
            search: SpanSearchQuery::default(),
            search_inside_range: false,
            search_wrap: false,
            search_open: false,
            search_matches: Vec::new(),
            search_index: None,
            export_table: false,
            export_spans: false,
            export_confirmed: false,
            export_status: String::new(),
            export_confirm_spans: false,
            export_confirm_rows: None,
            export_confirm_bytes: 0,
            worker: RangeTableWorker::new(),
            retained: None,
            plot_series: None,
            call_trees: None,
            call_tree_stamp: 0,
            call_tree_depth: regia::telemetry::call_tree::DEFAULT_CALL_TREE_DEPTH,
            markers: Vec::new(),
        }
    }
}

impl ProfilerRangeState {
    /// Toggles double-click isolation for `span_name`: isolates it if not already isolated, or
    /// restores normal rendering if already isolated.
    pub fn toggle_isolate(&mut self, span_name: &str) {
        if self.isolated_span.as_deref() == Some(span_name) {
            self.isolated_span = None;
        } else {
            self.isolated_span = Some(span_name.to_owned());
        }
    }

    /// Classifies how a timeline bar should be emphasized given the current selection, isolation,
    /// highlight, and search matches.
    #[must_use]
    pub fn classify_bar(
        &self,
        name: &str,
        thread: &str,
        start_ns: u64,
        end_ns: u64,
        depth: u16,
    ) -> SpanVisualState {
        if let Some(sel) = &self.selected_span
            && sel.thread == thread
            && sel.start_ns == start_ns
            && sel.end_ns == end_ns
            && sel.depth == depth
        {
            return SpanVisualState::Selected;
        }
        if let Some(iso) = &self.isolated_span {
            return if name == iso {
                SpanVisualState::Highlighted
            } else {
                SpanVisualState::Dimmed
            };
        }
        if self.highlighted_span.as_deref() == Some(name) {
            return SpanVisualState::Highlighted;
        }
        if self
            .search_matches
            .iter()
            .any(|m| m.thread == thread && m.start_ns == start_ns && m.end_ns == end_ns && m.depth == depth)
        {
            return SpanVisualState::SearchMatch;
        }
        SpanVisualState::Normal
    }

    /// Returns the `"k of n"` search readout label.
    #[must_use]
    pub fn search_label(&self) -> String {
        let total = self.search_matches.len();
        match self.search_index {
            Some(idx) if idx < total => format!("{} of {total}", idx + 1),
            _ => format!("0 of {total}"),
        }
    }

    /// Selects the inclusive frame numbers `first..=last` and stores the matching strip time range.
    pub fn set_frame_selection(&mut self, strip: &TimelineStrip, first: u64, last: u64) {
        let (lo, hi) = if first <= last {
            (first, last)
        } else {
            (last, first)
        };
        let (range, clipped) = TimeRange::for_frames(strip, lo, hi);
        self.selected_frames = Some((lo, hi));
        self.selected_range = Some(range);
        self.range_clipped = clipped;
    }

    /// Selects the strip interval between `a` and `b`, clamped to retained history.
    ///
    /// The frame pair is the frame at the start and the frame that contains the last nanosecond
    /// of the clamped interval.
    pub fn set_time_selection(&mut self, strip: &TimelineStrip, a: u64, b: u64) {
        let (range, clipped) = TimeRange::new(a, b).clamp_to_strip(strip);
        let start_frame = frame_for_timestamp(&strip.frames, range.start_ns);
        let end_probe = range.end_ns.saturating_sub(1).max(range.start_ns);
        let end_frame = frame_for_timestamp(&strip.frames, end_probe);
        self.selected_frames = match (start_frame, end_frame) {
            (Some(start), Some(end)) => Some((start.min(end), start.max(end))),
            (Some(start), None) => Some((start, start)),
            (None, Some(end)) => Some((end, end)),
            (None, None) => None,
        };
        self.selected_range = Some(range);
        self.range_clipped = clipped;
    }

    /// The strip for one Timeline repaint.
    ///
    /// The combined frame is cloned only when `frame` is a new allocation or its span count,
    /// number, or duration changed, or when `frames` or `source` changed. Later repaints of the
    /// same capture share one [`TimelineStrip`] (`Arc` clone only), including a history of about
    /// 2.4 million spans.
    #[must_use]
    pub fn retained_strip(
        &mut self,
        source: &str,
        frame: &Arc<CaptureTimelineFrame>,
        frames: &[CaptureStripFrame],
    ) -> Arc<TimelineStrip> {
        let key = RetainedStripKey {
            frame_ptr: Arc::as_ptr(frame) as usize,
            span_count: frame.span_count(),
            frame_ns: frame.frame_ns,
            number: frame.number,
            frames_len: frames.len(),
            first_number: frames.first().map(|f| f.number).unwrap_or(0),
            last_start_ns: frames.last().map(|f| f.start_ns).unwrap_or(0),
            source_hash: {
                let mut hasher = DefaultHasher::new();
                source.hash(&mut hasher);
                hasher.finish()
            },
        };
        if let Some((cached, strip)) = &self.retained
            && *cached == key
        {
            return Arc::clone(strip);
        }
        let _span = tracing::info_span!("profiler_timeline_retain_strip", spans = key.span_count).entered();
        let strip = Arc::new(TimelineStrip {
            frames: frames.to_vec(),
            combined: frame.as_ref().clone(),
        });
        self.retained = Some((key, Arc::clone(&strip)));
        strip
    }

    /// The retained strip when `strip` is that allocation, otherwise `None`.
    #[must_use]
    pub fn retained_strip_if_same(&self, strip: &TimelineStrip) -> Option<Arc<TimelineStrip>> {
        self.retained.as_ref().and_then(|(_, cached)| {
            if std::ptr::eq(cached.as_ref(), strip) {
                Some(Arc::clone(cached))
            } else {
                None
            }
        })
    }

    /// Per-frame totals for the plotted span.
    ///
    /// The series walks every span once per strip identity. A later repaint of the same strip
    /// returns the stored series.
    #[must_use]
    pub fn plotted_series(&mut self, strip: &TimelineStrip) -> Option<Arc<[(u64, f64)]>> {
        let name = self.plotted_span.as_deref()?;
        let mut hasher = DefaultHasher::new();
        strip.combined.number.hash(&mut hasher);
        strip.combined.frame_ns.hash(&mut hasher);
        strip.combined.span_count().hash(&mut hasher);
        strip.frames.len().hash(&mut hasher);
        if let Some(frame) = strip.frames.first() {
            frame.number.hash(&mut hasher);
            frame.start_ns.hash(&mut hasher);
        }
        let key = hasher.finish();
        if let Some(cached) = &self.plot_series
            && cached.name == name
            && cached.key == key
        {
            return Some(Arc::clone(&cached.series));
        }
        let _span = tracing::info_span!("profiler_timeline_plot_series").entered();
        let owned = name.to_owned();
        let series: Arc<[(u64, f64)]> = span_series_over_frames(strip, &owned).into();
        self.plot_series = Some(PlotSeriesCache {
            name: owned,
            key,
            series: Arc::clone(&series),
        });
        Some(series)
    }

    /// Clears the time range and the frame pair. Search text and the highlighted name stay.
    pub fn clear_range(&mut self) {
        self.selected_range = None;
        self.selected_frames = None;
        self.range_clipped = false;
    }

    /// Recomputes search matches from the current query.
    ///
    /// An empty query clears the match list and the index. A non-empty query does not move the
    /// index onto the first match; an index past the new list is cleared.
    pub fn sync_search(&mut self, strip: &TimelineStrip) {
        self.search.range = if self.search_inside_range {
            self.selected_range
        } else {
            None
        };
        if self.search.query.trim().is_empty() {
            self.search_matches.clear();
            self.search_index = None;
            return;
        }
        self.search_matches = search_spans(strip, &self.search);
        if self
            .search_index
            .is_some_and(|index| index >= self.search_matches.len())
        {
            self.search_index = None;
        }
    }

    /// Steps the search cursor and selects that match.
    ///
    /// The cursor is the current match, or the selected span when no index is set. When wrap is
    /// off and the step stays put, the index is left unchanged.
    pub fn step_find(&mut self, direction: SearchDirection) -> Option<SpanRef> {
        let from_index = self
            .search_index
            .and_then(|index| self.search_matches.get(index))
            .map(SpanRef::as_cursor);
        let cursor = from_index.or_else(|| self.selected_span.as_ref().map(SpanRef::as_cursor));
        let step = step_search(&self.search_matches, cursor.as_ref(), direction, self.search_wrap)?;
        self.search_index = Some(step.index);
        self.highlighted_span = Some(step.span.name.clone());
        self.selected_span = Some(step.span.clone());
        Some(step.span)
    }

    /// Selects the longest or shortest instance of the highlighted name, or of the selected span.
    pub fn jump_highlighted(&mut self, strip: &TimelineStrip, kind: JumpKind) -> Option<SpanRef> {
        let name = self
            .highlighted_span
            .clone()
            .or_else(|| self.selected_span.as_ref().map(|span| span.name.clone()))?;
        let found = jump_to_instance(strip, &name, kind, self.selected_range)?;
        self.highlighted_span = Some(found.name.clone());
        self.selected_span = Some(found.clone());
        Some(found)
    }
}

fn refused(code: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: message.into(),
        data: Some(json!({ "code": code, "hint": "see book/agents/profiler.md" })),
    }
}

/// Reads the current source's multi-frame [`TimelineStrip`] for editor range/find methods.
///
/// Uses an opened capture's `timeline` when present; otherwise reads `frames` consecutive retained
/// frames from the active source (`edit`, `pie`, `process`, or `remote`).
pub fn read_editor_strip(
    world: &mut World,
    frame_override: Option<u64>,
    frames: usize,
) -> Result<(TimelineStrip, &'static str), RpcError> {
    if let Some((_, capture)) = world
        .get_resource::<ProfilerView>()
        .and_then(|v| v.opened.clone())
        && !capture.timeline.is_empty()
    {
        return Ok((timeline_strip(&capture.timeline), "capture"));
    }
    let source = world
        .get_resource::<ProfilerView>()
        .map(|v| v.source().clone())
        .unwrap_or_default();
    let kind = source.kind();
    match source {
        ProfilerSource::Edit | ProfilerSource::Pie => {
            let Some(profiler) = world.get_resource::<regia::Profiler>().map(|p| p.0.clone()) else {
                return Err(refused("profiler_no_timeline", "no frame profiler is installed"));
            };
            if !profiler.timeline_enabled() {
                return Err(refused("profiler_no_timeline", "Record timeline is off"));
            }
            let count = frames.clamp(1, MAX_TIMELINE_FRAMES);
            let per_frame = profiler.timeline_frames_window(frame_override, count);
            if per_frame.is_empty() {
                return Err(refused("profiler_no_timeline", "no timeline frame recorded yet"));
            }
            let play = kind == "pie";
            let pieces: Vec<CaptureTimelineFrame> = per_frame
                .iter()
                .map(|f| {
                    let whole = CaptureTimelineFrame::from_frame(f);
                    crate::thread_timeline::split_timeline(&whole, play)
                })
                .collect();
            Ok((timeline_strip(&pieces), kind))
        }
        ProfilerSource::Process(_) | ProfilerSource::Remote { .. } => {
            let data = read_timeline_with(world, frames.clamp(1, MAX_TIMELINE_FRAMES));
            let Some(combined) = data.frame else {
                return Err(refused(
                    "profiler_no_timeline",
                    data.message.unwrap_or_else(|| data.status.clone()),
                ));
            };
            Ok((
                TimelineStrip {
                    frames: data.frames,
                    combined: (*combined).clone(),
                },
                data.source,
            ))
        }
    }
}

fn parse_editor_range(params: &Value, strip: &TimelineStrip) -> Result<(Option<TimeRange>, bool), RpcError> {
    if let Some(items) = params.get("frame_range").filter(|v| !v.is_null()) {
        let arr = items.as_array().filter(|a| a.len() == 2).ok_or_else(|| {
            refused(
                "profiler_bad_range",
                "`frame_range` must be [first_frame, last_frame]",
            )
        })?;
        let a = arr[0].as_u64().ok_or_else(|| {
            refused(
                "profiler_bad_range",
                "`frame_range` values must be non-negative integers",
            )
        })?;
        let b = arr[1].as_u64().ok_or_else(|| {
            refused(
                "profiler_bad_range",
                "`frame_range` values must be non-negative integers",
            )
        })?;
        let (r, clipped) = TimeRange::for_frames(strip, a, b);
        return Ok((Some(r), clipped));
    }
    let start_ms = match params.get("start_ms") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|x| x.is_finite() && *x >= 0.0)
                .ok_or_else(|| refused("profiler_bad_range", "`start_ms` must be a non-negative number"))?,
        ),
    };
    let end_ms = match params.get("end_ms") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|x| x.is_finite() && *x >= 0.0)
                .ok_or_else(|| refused("profiler_bad_range", "`end_ms` must be a non-negative number"))?,
        ),
    };
    if start_ms.is_none() && end_ms.is_none() {
        return Ok((None, false));
    }
    let extent_ms = strip_extent_ns(strip) as f64 / 1.0e6;
    Ok((
        Some(TimeRange::from_ms(
            start_ms.unwrap_or(0.0),
            end_ms.unwrap_or(extent_ms),
        )),
        false,
    ))
}

fn parse_bool(params: &Value, key: &str, code: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(refused(code, format!("`{key}` must be true or false"))),
    }
}

fn parse_bounded_usize(
    params: &Value,
    key: &str,
    default: usize,
    max: usize,
    code: &str,
) -> Result<usize, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => match v.as_u64() {
            Some(n) if n >= 1 && n <= max as u64 => Ok(n as usize),
            _ => Err(refused(code, format!("`{key}` must be an integer in 1..={max}"))),
        },
    }
}

/// `editor.profiler_range_table`: computes the range timer table for the Profiler panel's active
/// source and updates the panel's cached range table options.
fn editor_profiler_range_table(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let csv = crate::profiler_csv::csv_want(params)?;
    let limit = parse_bounded_usize(
        params,
        "limit",
        DEFAULT_EDITOR_RANGE_LIMIT,
        MAX_EDITOR_RANGE_LIMIT,
        "profiler_bad_limit",
    )?;
    let frames = parse_bounded_usize(
        params,
        "frames",
        MAX_TIMELINE_FRAMES,
        MAX_TIMELINE_FRAMES,
        "profiler_bad_frames",
    )?;
    let frame_end = match params.get("frame") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| refused("profiler_bad_frame", "`frame` must be an integer"))?,
        ),
    };
    let mode = match params.get("mode") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .and_then(RangeAggregationMode::parse)
                .ok_or_else(|| refused("profiler_bad_mode", "`mode` must be instance or frame"))?,
        ),
    };
    let sort = match params.get("sort") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str().and_then(RangeSortColumn::parse).ok_or_else(|| {
            refused(
                "profiler_bad_sort",
                "`sort` must be name, count, inclusive, exclusive, min, max, mean or median",
            )
        })?),
    };
    let group = match params.get("group") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str().and_then(RangeGroupMode::parse).ok_or_else(|| {
            refused(
                "profiler_bad_group",
                "`group` must be flat, thread, category or count_decade",
            )
        })?),
    };
    let descending = parse_bool(params, "descending", "profiler_bad_sort")?;
    let include_empty_frames = parse_bool(params, "include_empty_frames", "profiler_bad_mode")?;
    let clip_to_range = parse_bool(params, "clip_to_range", "profiler_bad_mode")?;
    let filter = match params.get("filter") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| refused("profiler_bad_query", "`filter` must be a string"))?
                .to_owned(),
        ),
    };
    let threads = match params.get("threads") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| refused("profiler_bad_range", "`threads` must be an array of strings"))?,
        ),
        Some(_) => {
            return Err(refused(
                "profiler_bad_range",
                "`threads` must be an array of strings",
            ));
        }
    };

    let (strip, source) = read_editor_strip(world, frame_end, frames)?;
    let (explicit_range, clipped_hint) = parse_editor_range(params, &strip)?;

    let mut state = world.get_resource_or_insert_with(ProfilerRangeState::default);
    if let Some(m) = mode {
        state.table_options.mode = m;
    }
    if let Some(s) = sort {
        state.table_options.sort = s;
    }
    if let Some(d) = descending {
        state.table_options.descending = d;
    }
    if let Some(e) = include_empty_frames {
        state.table_options.include_empty_frames = e;
    }
    if let Some(c) = clip_to_range {
        state.table_options.clip_to_range = c;
    }
    if let Some(g) = group {
        state.table_options.group = g;
    }
    if let Some(f) = filter {
        state.table_options.filter = (!f.is_empty()).then_some(f);
    }
    if let Some(t) = threads {
        state.table_options.threads = (!t.is_empty()).then_some(t);
    }
    let effective_range = explicit_range.or(state.selected_range);
    let effective_clipped = clipped_hint || (explicit_range.is_none() && state.range_clipped);
    let options = state.table_options.clone();
    let table = compute_range_table(&strip, effective_range, effective_clipped, &options);
    let total_rows = table.rows.len();
    let rows: Vec<_> = table.rows.iter().take(limit).cloned().collect();
    state.worker.latest = Some(Arc::new(table.clone()));
    let csv_len = rows.len();
    let csv_body = if let Some(want) = csv {
        let text = regia::telemetry::csv_table::range_rows_csv(&rows)
            .map_err(|err| refused("profiler_write_failed", err.to_string()))?;
        Some((want, text))
    } else {
        None
    };
    let mut answer = json!({
        "source": source,
        "strip_frames": strip.frames.len(),
        "strip_duration_ms": ns_to_ms_rounded(strip_extent_ns(&strip)),
        "range_ns": [table.range.start_ns, table.range.end_ns],
        "range_ms": [table.range_ms.0, table.range_ms.1],
        "clipped": table.clipped,
        "mode": table.mode.as_str(),
        "include_empty_frames": table.include_empty_frames,
        "clip_to_range": table.clip_to_range,
        "sort": table.sort.as_str(),
        "descending": table.descending,
        "group": table.group.as_str(),
        "frames_in_range": table.frames_in_range,
        "total_spans_in_range": table.total_spans_in_range,
        "total_rows": total_rows,
        "rows": rows,
    });
    if let Some((want, text)) = csv_body {
        answer = crate::profiler_csv::attach_csv(world, answer, "span_table", csv_len, text, want, 160)?;
    }
    Ok(answer)
}

/// `editor.profiler_select`: sets or inspects the Profiler Timeline tab's range selection,
/// frame selection, span isolation/highlight, depth clamp, color mode, plotted series, and
/// jump-to-longest/shortest actions (which also scroll `timeline_view` to frame the target).
fn editor_profiler_select(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let clear_range = parse_bool(params, "clear_range", "profiler_bad_range")?.unwrap_or(false);
    let clear_selection = parse_bool(params, "clear_selection", "profiler_bad_range")?.unwrap_or(false);
    let auto_fit = parse_bool(params, "auto_fit", "profiler_bad_range")?;
    let follow_selection = parse_bool(params, "follow_selection", "profiler_bad_range")?;
    let depth_clamp = match params.get("depth_clamp") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str().and_then(DepthClamp::parse).ok_or_else(|| {
            refused(
                "profiler_bad_range",
                "`depth_clamp` must be compact, normal or full",
            )
        })?),
    };
    let color_mode = match params.get("color_mode") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .and_then(SpanColorMode::parse)
                .ok_or_else(|| refused("profiler_bad_range", "`color_mode` must be name or duration"))?,
        ),
    };
    let isolate = match params.get("isolate") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| refused("profiler_bad_query", "`isolate` must be a string"))?
                .to_owned(),
        ),
    };
    let highlight = match params.get("highlight") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| refused("profiler_bad_query", "`highlight` must be a string"))?
                .to_owned(),
        ),
    };
    let plot_span = match params.get("plot_span") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| refused("profiler_bad_query", "`plot_span` must be a string"))?
                .to_owned(),
        ),
    };
    let jump_kind = match params.get("jump") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .and_then(JumpKind::parse)
                .ok_or_else(|| refused("profiler_bad_range", "`jump` must be longest or shortest"))?,
        ),
    };
    let jump_span = match params.get("span") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| refused("profiler_bad_query", "`span` must be a string"))?
                .to_owned(),
        ),
    };
    let jump_in_range = match params.get("jump_scope") {
        None | Some(Value::Null) => true,
        Some(v) => match v.as_str() {
            Some("range") => true,
            Some("all" | "overall") => false,
            _ => {
                return Err(refused(
                    "profiler_bad_range",
                    "`jump_scope` must be range or overall",
                ));
            }
        },
    };
    let frames_param = match params.get("frames") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) if arr.len() == 2 => {
            let a = arr[0]
                .as_u64()
                .ok_or_else(|| refused("profiler_bad_frame", "`frames` must be [first, last] integers"))?;
            let b = arr[1]
                .as_u64()
                .ok_or_else(|| refused("profiler_bad_frame", "`frames` must be [first, last] integers"))?;
            Some((a.min(b), a.max(b)))
        }
        Some(v) if v.is_u64() => {
            let n = v.as_u64().unwrap_or(0);
            Some((n, n))
        }
        Some(_) => {
            return Err(refused(
                "profiler_bad_frame",
                "`frames` must be a frame number or [first, last] array",
            ));
        }
    };

    let need_strip = frames_param.is_some()
        || params.get("start_ms").is_some_and(|v| !v.is_null())
        || params.get("end_ms").is_some_and(|v| !v.is_null())
        || jump_kind.is_some()
        || plot_span.is_some();
    let strip = if need_strip {
        Some(read_editor_strip(world, None, MAX_TIMELINE_FRAMES)?.0)
    } else {
        None
    };

    let view_width = world
        .get_resource::<ProfilerView>()
        .map_or(800.0, |v| v.timeline_view.width.max(100.0));
    let mut updated_view: Option<TimelineView> = None;
    let mut plotted_series: Option<Vec<(u64, f64)>> = None;

    {
        let mut state = world.get_resource_or_insert_with(ProfilerRangeState::default);
        if clear_range {
            state.selected_range = None;
            state.selected_frames = None;
            state.range_clipped = false;
        }
        if clear_selection {
            state.selected_span = None;
            state.isolated_span = None;
            state.highlighted_span = None;
        }
        if let Some(v) = auto_fit {
            state.auto_fit = v;
        }
        if let Some(v) = follow_selection {
            state.follow_selection = v;
        }
        if let Some(v) = depth_clamp {
            state.depth_clamp = v;
        }
        if let Some(v) = color_mode {
            state.color_mode = v;
        }
        if let Some(name) = isolate {
            if name.is_empty() {
                state.isolated_span = None;
            } else {
                state.toggle_isolate(&name);
            }
        }
        if let Some(name) = highlight {
            state.highlighted_span = (!name.is_empty()).then_some(name);
        }
        if let Some(name) = plot_span {
            if name.is_empty() {
                state.plotted_span = None;
            } else {
                if let Some(s) = &strip {
                    plotted_series = Some(span_series_over_frames(s, &name));
                }
                state.plotted_span = Some(name);
            }
        }
        if let Some((a, b)) = frames_param
            && let Some(s) = &strip
        {
            let (range, clipped) = TimeRange::for_frames(s, a, b);
            state.selected_frames = Some((a, b));
            state.selected_range = Some(range);
            state.range_clipped = clipped;
            if state.follow_selection {
                updated_view = Some(frame_range_in_view(strip_extent_ns(s), range, view_width));
            }
        } else if let Some(s) = &strip
            && let (Some(range), clipped) = parse_editor_range(params, s)?
        {
            let (clamped, clamp_clipped) = range.clamp_to_strip(s);
            state.selected_frames = None;
            state.selected_range = Some(clamped);
            state.range_clipped = clipped || clamp_clipped;
            if state.follow_selection {
                updated_view = Some(frame_range_in_view(strip_extent_ns(s), clamped, view_width));
            }
        }
        if let Some(kind) = jump_kind {
            let target_name = jump_span
                .or_else(|| state.selected_span.as_ref().map(|s| s.name.clone()))
                .or_else(|| state.highlighted_span.clone())
                .ok_or_else(|| {
                    refused(
                        "profiler_bad_query",
                        "`span` is required for jump when no span is selected",
                    )
                })?;
            if let Some(s) = &strip {
                let scope = jump_in_range.then_some(state.selected_range).flatten();
                let found = jump_to_instance(s, &target_name, kind, scope);
                if let Some(span_ref) = &found {
                    updated_view = Some(frame_span_in_view(strip_extent_ns(s), span_ref, view_width));
                }
                state.selected_span = found;
            }
        }
    }

    if let Some(new_view) = updated_view {
        let mut view = world.get_resource_or_insert_with(ProfilerView::default);
        view.timeline_view = new_view;
    }

    let timeline_view = world
        .get_resource::<ProfilerView>()
        .map(|v| v.timeline_view)
        .unwrap_or_default();
    let state = world.get_resource_or_insert_with(ProfilerRangeState::default);
    let range_ms = state
        .selected_range
        .map(|r| [ns_to_ms_rounded(r.start_ns), ns_to_ms_rounded(r.end_ns)]);
    let range_ns = state.selected_range.map(|r| [r.start_ns, r.end_ns]);
    let out = json!({
        "range_ns": range_ns,
        "range_ms": range_ms,
        "frames": state.selected_frames.map(|(a, b)| [a, b]),
        "clipped": state.range_clipped,
        "auto_fit": state.auto_fit,
        "follow_selection": state.follow_selection,
        "depth_clamp": state.depth_clamp.as_str(),
        "color_mode": state.color_mode.as_str(),
        "selected_span": state.selected_span,
        "isolated_span": state.isolated_span,
        "highlighted_span": state.highlighted_span,
        "plotted_span": state.plotted_span,
        "plotted_series": plotted_series,
        "view": {
            "zoom": timeline_view.zoom,
            "pan": timeline_view.pan,
            "width": timeline_view.width,
        },
    });
    Ok(out)
}

/// `editor.profiler_find`: runs span search against the Profiler panel's multi-frame timeline,
/// updates the panel's search state, and optionally selects and frames the stepped match.
fn editor_profiler_find(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let query = params
        .get("query")
        .and_then(Value::as_str)
        .filter(|q| !q.is_empty())
        .ok_or_else(|| refused("profiler_bad_query", "`query` must be a non-empty string"))?
        .to_owned();
    let exact = parse_bool(params, "exact", "profiler_bad_query")?.unwrap_or(false);
    let case_sensitive = parse_bool(params, "case_sensitive", "profiler_bad_query")?.unwrap_or(false);
    let inside_range = parse_bool(params, "inside_range", "profiler_bad_range")?.unwrap_or(false);
    let wrap = parse_bool(params, "wrap", "profiler_bad_query")?.unwrap_or(false);
    let select = parse_bool(params, "select", "profiler_bad_query")?.unwrap_or(true);
    let thread = match params.get("thread") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| refused("profiler_bad_query", "`thread` must be a string"))?
                .to_owned(),
        ),
    };
    let min_ms = match params.get("min_ms") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|x| x.is_finite() && *x >= 0.0)
                .ok_or_else(|| refused("profiler_bad_range", "`min_ms` must be a non-negative number"))?,
        ),
    };
    let max_ms = match params.get("max_ms") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|x| x.is_finite() && *x >= 0.0)
                .ok_or_else(|| refused("profiler_bad_range", "`max_ms` must be a non-negative number"))?,
        ),
    };
    let direction = match params.get("direction") {
        None | Some(Value::Null) => SearchDirection::Next,
        Some(v) => v.as_str().and_then(SearchDirection::parse).ok_or_else(|| {
            refused(
                "profiler_bad_direction",
                "`direction` must be next, prev, first or last",
            )
        })?,
    };
    let limit = parse_bounded_usize(
        params,
        "limit",
        DEFAULT_EDITOR_FIND_LIMIT,
        MAX_EDITOR_RANGE_LIMIT,
        "profiler_bad_limit",
    )?;
    let frames = parse_bounded_usize(
        params,
        "frames",
        MAX_TIMELINE_FRAMES,
        MAX_TIMELINE_FRAMES,
        "profiler_bad_frames",
    )?;

    let (strip, source) = read_editor_strip(world, None, frames)?;
    let view_width = world
        .get_resource::<ProfilerView>()
        .map_or(800.0, |v| v.timeline_view.width.max(100.0));
    let mut updated_view: Option<TimelineView> = None;

    let (total, index, label, wrapped, matched, listed) = {
        let mut state = world.get_resource_or_insert_with(ProfilerRangeState::default);
        let range = if inside_range { state.selected_range } else { None };
        let search_query = SpanSearchQuery {
            query: query.clone(),
            exact,
            case_sensitive,
            thread,
            min_ms,
            max_ms,
            range,
        };
        let matches = search_spans(&strip, &search_query);
        let cursor = state.selected_span.as_ref().map(SpanRef::as_cursor);
        let stepped = step_search(&matches, cursor.as_ref(), direction, wrap);
        let total = matches.len();
        state.search = search_query;
        state.search_inside_range = inside_range;
        state.search_wrap = wrap;
        state.search_matches = matches.clone();
        let (index, matched, wrapped, label) = match stepped {
            Some(step) => {
                let lbl = step.label();
                state.search_index = Some(step.index);
                if select {
                    updated_view = Some(frame_span_in_view(
                        strip_extent_ns(&strip),
                        &step.span,
                        view_width,
                    ));
                    state.selected_span = Some(step.span.clone());
                }
                (Some(step.index), Some(step.span), step.wrapped, lbl)
            }
            None => {
                state.search_index = None;
                (None, None, false, format!("0 of {total}"))
            }
        };
        let listed: Vec<_> = matches.into_iter().take(limit).collect();
        (total, index, label, wrapped, matched, listed)
    };

    if let Some(new_view) = updated_view {
        let mut view = world.get_resource_or_insert_with(ProfilerView::default);
        view.timeline_view = new_view;
    }

    let timeline_view = world
        .get_resource::<ProfilerView>()
        .map(|v| v.timeline_view)
        .unwrap_or_default();
    Ok(json!({
        "source": source,
        "query": query,
        "total": total,
        "index": index,
        "label": label,
        "wrapped": wrapped,
        "match": matched,
        "matches": listed,
        "view": {
            "zoom": timeline_view.zoom,
            "pan": timeline_view.pan,
            "width": timeline_view.width,
        },
    }))
}

/// Editor agent methods for the multi-frame timeline range table, selection, and search.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.profiler_range_table",
                tool: "editor_profiler_range_table",
                description: "Compute the Profiler panel's multi-frame range timer table for the active source (or opened capture): per span name, count, inclusive/exclusive totals, min, max, mean, deterministic lower-middle median (ms), and longest/shortest instances.",
                params: &[
                    ParamSchema {
                        name: "start_ms",
                        kind: "number",
                        required: false,
                        description: "Range start on the strip time axis, ms.",
                    },
                    ParamSchema {
                        name: "end_ms",
                        kind: "number",
                        required: false,
                        description: "Range end on the strip time axis, ms.",
                    },
                    ParamSchema {
                        name: "frame_range",
                        kind: "array",
                        required: false,
                        description: "Inclusive [first_frame, last_frame] frame numbers.",
                    },
                    ParamSchema {
                        name: "frame",
                        kind: "integer",
                        required: false,
                        description: "Ending frame number of the strip.",
                    },
                    ParamSchema {
                        name: "frames",
                        kind: "integer",
                        required: false,
                        description: "Consecutive retained frames on the strip axis, 1-300 (default 300).",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "Aggregation mode: instance or frame.",
                    },
                    ParamSchema {
                        name: "include_empty_frames",
                        kind: "boolean",
                        required: false,
                        description: "Count frames where a span did not run as 0 ms in frame mode.",
                    },
                    ParamSchema {
                        name: "clip_to_range",
                        kind: "boolean",
                        required: false,
                        description: "Clip crossing spans to the range in instance mode.",
                    },
                    ParamSchema {
                        name: "sort",
                        kind: "string",
                        required: false,
                        description: "Sort column: name, count, inclusive, exclusive, min, max, mean or median.",
                    },
                    ParamSchema {
                        name: "descending",
                        kind: "boolean",
                        required: false,
                        description: "Sort descending when true, ascending when false.",
                    },
                    ParamSchema {
                        name: "group",
                        kind: "string",
                        required: false,
                        description: "Grouping: flat, thread, category or count_decade.",
                    },
                    ParamSchema {
                        name: "filter",
                        kind: "string",
                        required: false,
                        description: "Case-insensitive substring filter on span name.",
                    },
                    ParamSchema {
                        name: "threads",
                        kind: "array",
                        required: false,
                        description: "Thread names to include.",
                    },
                    ParamSchema {
                        name: "limit",
                        kind: "integer",
                        required: false,
                        description: "Most rows returned, 1-5000 (default 200).",
                    },
                    ParamSchema {
                        name: "format",
                        kind: "string",
                        required: false,
                        description: "csv writes the returned rows as RFC 4180 text. Absent keeps the JSON answer.",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "Project-relative .csv path. Absent writes captures/profiler/span_table.csv when format is csv.",
                    },
                    ParamSchema {
                        name: "confirm",
                        kind: "boolean",
                        required: false,
                        description: "Write an export of more than 1000000 rows. Absent returns an estimate and does not write.",
                    },
                ],
                result: "{ source, strip_frames, strip_duration_ms, range_ns, range_ms, clipped, mode, include_empty_frames, clip_to_range, sort, descending, group, frames_in_range, total_spans_in_range, total_rows, rows }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_profiler_range_table as Handler,
        ),
        (
            MethodSchema {
                name: "editor.profiler_select",
                tool: "editor_profiler_select",
                description: "Read or update the Profiler panel's multi-frame timeline selection: frame or time range, span isolation, highlight, depth clamp, color mode, plotted frame-strip series, and jump to longest/shortest instance (which frames the instance in view).",
                params: &[
                    ParamSchema {
                        name: "start_ms",
                        kind: "number",
                        required: false,
                        description: "Time range start on the strip axis, ms.",
                    },
                    ParamSchema {
                        name: "end_ms",
                        kind: "number",
                        required: false,
                        description: "Time range end on the strip axis, ms.",
                    },
                    ParamSchema {
                        name: "frames",
                        kind: "any",
                        required: false,
                        description: "Frame number or [first, last] inclusive frame range.",
                    },
                    ParamSchema {
                        name: "clear_range",
                        kind: "boolean",
                        required: false,
                        description: "Clear the active range selection.",
                    },
                    ParamSchema {
                        name: "clear_selection",
                        kind: "boolean",
                        required: false,
                        description: "Clear selected span, isolation and highlight.",
                    },
                    ParamSchema {
                        name: "span",
                        kind: "string",
                        required: false,
                        description: "Span name targeted by jump.",
                    },
                    ParamSchema {
                        name: "jump",
                        kind: "string",
                        required: false,
                        description: "Jump to longest or shortest instance and frame it in the timeline view.",
                    },
                    ParamSchema {
                        name: "jump_scope",
                        kind: "string",
                        required: false,
                        description: "Jump scope: range (default) or overall.",
                    },
                    ParamSchema {
                        name: "isolate",
                        kind: "string",
                        required: false,
                        description: "Toggle isolation for this span name (empty string clears).",
                    },
                    ParamSchema {
                        name: "highlight",
                        kind: "string",
                        required: false,
                        description: "Highlight all instances of this span name (empty string clears).",
                    },
                    ParamSchema {
                        name: "plot_span",
                        kind: "string",
                        required: false,
                        description: "Plot this span name as a per-frame series over the frame strip (empty clears).",
                    },
                    ParamSchema {
                        name: "auto_fit",
                        kind: "boolean",
                        required: false,
                        description: "Keep the entire retained history in view on the frame strip.",
                    },
                    ParamSchema {
                        name: "follow_selection",
                        kind: "boolean",
                        required: false,
                        description: "Zoom the timeline view to picked frames/ranges.",
                    },
                    ParamSchema {
                        name: "depth_clamp",
                        kind: "string",
                        required: false,
                        description: "Depth clamp per thread: compact, normal or full.",
                    },
                    ParamSchema {
                        name: "color_mode",
                        kind: "string",
                        required: false,
                        description: "Span color mode: name or duration.",
                    },
                ],
                result: "{ range_ns, range_ms, frames, clipped, auto_fit, follow_selection, depth_clamp, color_mode, selected_span, isolated_span, highlighted_span, plotted_span, plotted_series, view }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_profiler_select as Handler,
        ),
        (
            MethodSchema {
                name: "editor.profiler_find",
                tool: "editor_profiler_find",
                description: "Search spans on the Profiler panel's multi-frame timeline with substring or exact matching plus optional thread, duration and range filters, stepping next/prev/first/last and optionally selecting and framing the match.",
                params: &[
                    ParamSchema {
                        name: "query",
                        kind: "string",
                        required: true,
                        description: "Span name text to search for.",
                    },
                    ParamSchema {
                        name: "exact",
                        kind: "boolean",
                        required: false,
                        description: "Match the whole span name instead of a substring (default false).",
                    },
                    ParamSchema {
                        name: "case_sensitive",
                        kind: "boolean",
                        required: false,
                        description: "Match case-sensitively (default false).",
                    },
                    ParamSchema {
                        name: "thread",
                        kind: "string",
                        required: false,
                        description: "Restrict matches to this thread name.",
                    },
                    ParamSchema {
                        name: "min_ms",
                        kind: "number",
                        required: false,
                        description: "Minimum span duration, ms.",
                    },
                    ParamSchema {
                        name: "max_ms",
                        kind: "number",
                        required: false,
                        description: "Maximum span duration, ms.",
                    },
                    ParamSchema {
                        name: "inside_range",
                        kind: "boolean",
                        required: false,
                        description: "Restrict matches to the active selected range (default false).",
                    },
                    ParamSchema {
                        name: "direction",
                        kind: "string",
                        required: false,
                        description: "Step direction: next (default), prev, first or last.",
                    },
                    ParamSchema {
                        name: "wrap",
                        kind: "boolean",
                        required: false,
                        description: "Wrap around at ends (default false).",
                    },
                    ParamSchema {
                        name: "select",
                        kind: "boolean",
                        required: false,
                        description: "Select and scroll the stepped match into view (default true).",
                    },
                    ParamSchema {
                        name: "frames",
                        kind: "integer",
                        required: false,
                        description: "Consecutive retained frames on the strip axis, 1-300 (default 300).",
                    },
                    ParamSchema {
                        name: "limit",
                        kind: "integer",
                        required: false,
                        description: "Most matches listed in matches, 1-5000 (default 50).",
                    },
                ],
                result: "{ source, query, total, index, label, wrapped, match, matches, view }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_profiler_find as Handler,
        ),
        (
            MethodSchema {
                name: "editor.profiler_call_trees",
                tool: "editor_profiler_call_trees",
                description: "Caller and callee trees for one span on the Profiler panel's timeline (or an opened capture). Sets the highlighted span. Read-only aside from that view state.",
                params: &[
                    ParamSchema {
                        name: "span",
                        kind: "string",
                        required: true,
                        description: "Span name to aggregate.",
                    },
                    ParamSchema {
                        name: "depth",
                        kind: "integer",
                        required: false,
                        description: "Levels below the span, 1-32 (default 8).",
                    },
                    ParamSchema {
                        name: "start_ms",
                        kind: "number",
                        required: false,
                        description: "Range start on the strip time axis, ms.",
                    },
                    ParamSchema {
                        name: "end_ms",
                        kind: "number",
                        required: false,
                        description: "Range end on the strip time axis, ms.",
                    },
                    ParamSchema {
                        name: "frame_range",
                        kind: "array",
                        required: false,
                        description: "Inclusive [first_frame, last_frame] frame numbers.",
                    },
                    ParamSchema {
                        name: "frame",
                        kind: "integer",
                        required: false,
                        description: "Ending frame number of the strip.",
                    },
                    ParamSchema {
                        name: "frames",
                        kind: "integer",
                        required: false,
                        description: "Consecutive retained frames on the strip axis, 1-300 (default 300).",
                    },
                    ParamSchema {
                        name: "threads",
                        kind: "array",
                        required: false,
                        description: "Thread names to include (default all).",
                    },
                    ParamSchema {
                        name: "clip_to_range",
                        kind: "boolean",
                        required: false,
                        description: "Trim each counted duration to the overlap with the range (default false).",
                    },
                ],
                result: "{ source, span, depth, range_ns, clipped, callers, callees }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_profiler_call_trees as Handler,
        ),
    ]
}

/// `editor.profiler_call_trees`: aggregates callers and callees of `span` and highlights it.
fn editor_profiler_call_trees(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use regia::telemetry::call_tree::{MAX_CALL_TREE_DEPTH, compute_call_trees};
    let span = match params.get("span") {
        Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
        _ => {
            return Err(refused("profiler_bad_span", "`span` must be a non-empty string"));
        }
    };
    let depth = parse_bounded_usize(
        params,
        "depth",
        regia::telemetry::call_tree::DEFAULT_CALL_TREE_DEPTH,
        MAX_CALL_TREE_DEPTH,
        "profiler_bad_call_depth",
    )?;
    let frames = parse_bounded_usize(
        params,
        "frames",
        MAX_TIMELINE_FRAMES,
        MAX_TIMELINE_FRAMES,
        "profiler_bad_frames",
    )?;
    let frame_end = match params.get("frame") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| refused("profiler_bad_frames", "`frame` must be a non-negative integer"))?,
        ),
    };
    let threads = match params.get("threads") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| refused("profiler_bad_threads", "`threads` must be an array of names"))
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => {
            return Err(refused(
                "profiler_bad_threads",
                "`threads` must be an array of names",
            ));
        }
    };
    let clip = parse_bool(params, "clip_to_range", "profiler_bad_range")?.unwrap_or(false);
    let (strip, source) = read_editor_strip(world, frame_end, frames)?;
    let (range, clipped) = parse_editor_range(params, &strip)?;
    let trees = compute_call_trees(&strip, range, &span, depth, threads.as_deref(), clip);
    let value = json!({
        "source": source,
        "span": trees.span,
        "depth": trees.depth,
        "range_ns": [trees.range_ns.0, trees.range_ns.1],
        "clipped": clipped,
        "callers": &trees.callers,
        "callees": &trees.callees,
    });
    let mut state = world.get_resource_or_insert_with(ProfilerRangeState::default);
    state.highlighted_span = Some(span);
    state.call_tree_depth = depth;
    state.call_trees = Some(trees);
    state.call_tree_stamp = 0;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia::telemetry::profile_capture::{CaptureSpan, CaptureThread, CaptureTimelineFrame};

    fn handler(name: &str) -> Handler {
        methods()
            .into_iter()
            .find(|(s, _)| s.name == name)
            .map(|(_, h)| h)
            .expect(name)
    }

    fn fixture_strip(frame_count: u64) -> TimelineStrip {
        let frames: Vec<CaptureTimelineFrame> = (0..frame_count)
            .map(|n| {
                let dur = if n == 42 { 8_000_000 } else { 1_000_000 };
                CaptureTimelineFrame {
                    number: n,
                    frame_ns: 10_000_000,
                    dropped: 0,
                    threads: vec![CaptureThread {
                        index: 0,
                        name: "main".to_owned(),
                        spans: vec![
                            CaptureSpan {
                                name: "frame_root".to_owned(),
                                start_ns: 0,
                                end_ns: 9_000_000,
                                depth: 0,
                            },
                            CaptureSpan {
                                name: "spike_work".to_owned(),
                                start_ns: 1_000_000,
                                end_ns: 1_000_000 + dur,
                                depth: 1,
                            },
                        ],
                    }],
                }
            })
            .collect();
        timeline_strip(&frames)
    }

    /// AC #2: `editor.profiler_range_table` and runtime `profiler.range_table` return identical
    /// rows (names, counts, totals within 0.001 ms) on the same recorded multi-frame history.
    #[test]
    fn editor_and_runtime_range_tables_return_identical_rows() {
        use regia_agent::{LocalReply, call_local};
        use tracing_subscriber::layer::SubscriberExt;

        let mut world = World::new();
        let profiler = regia_core::profiling::FrameProfiler::new();
        profiler.set_timeline_enabled(true);
        world.insert_resource(regia::Profiler(profiler.clone()));
        world.insert_resource(regia::telemetry::SpanProfiler(profiler.clone()));
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(profiler.clone()));
        tracing::dispatcher::with_default(&dispatch, || {
            for i in 0..25usize {
                let _root = tracing::info_span!("parity_root").entered();
                let _a = tracing::info_span!("parity_leaf").entered();
                drop(_a);
                if i.is_multiple_of(3) {
                    let _b = tracing::info_span!("parity_leaf").entered();
                    drop(_b);
                }
                drop(_root);
                profiler.end_frame();
            }
        });

        let params = json!({
            "frame_range": [5, 15],
            "mode": "instance",
            "sort": "name",
            "descending": false,
        });
        let runtime = match call_local(&mut world, "profiler.range_table", params.clone(), None) {
            LocalReply::Done(res) => res.expect("runtime profiler.range_table"),
            LocalReply::Pending(_) => panic!("pending"),
        };
        let editor =
            handler("editor.profiler_range_table")(&mut world, &params).expect("editor.profiler_range_table");

        let r_rows = runtime["rows"].as_array().expect("runtime rows");
        let e_rows = editor["rows"].as_array().expect("editor rows");
        assert_eq!(r_rows.len(), e_rows.len());
        assert!(!r_rows.is_empty());
        for (r, e) in r_rows.iter().zip(e_rows.iter()) {
            assert_eq!(r["name"], e["name"]);
            assert_eq!(r["count"], e["count"]);
            for field in [
                "inclusive_total_ms",
                "exclusive_total_ms",
                "min_ms",
                "max_ms",
                "mean_ms",
                "median_ms",
            ] {
                let rv = r[field].as_f64().expect(field);
                let ev = e[field].as_f64().expect(field);
                assert!(
                    (rv - ev).abs() <= 0.001,
                    "{} {field}: runtime {rv} vs editor {ev}",
                    r["name"]
                );
            }
        }
    }

    /// AC #4: Jump to longest selects the largest instance and scrolls `timeline_view` to frame it.
    #[test]
    fn jump_to_longest_selects_largest_instance_and_frames_it_in_view() {
        let strip = fixture_strip(120);
        let capture = regia::telemetry::profile_capture::ProfileCapture {
            format_version: 2,
            frames: 120,
            frame_ms: 10.0,
            cpu: Vec::new(),
            truncated: 0,
            gpu: Vec::new(),
            folded: String::new(),
            timeline: (0..120u64)
                .map(|n| {
                    let dur = if n == 42 { 8_000_000 } else { 1_000_000 };
                    CaptureTimelineFrame {
                        number: n,
                        frame_ns: 10_000_000,
                        dropped: 0,
                        threads: vec![CaptureThread {
                            index: 0,
                            name: "main".to_owned(),
                            spans: vec![CaptureSpan {
                                name: "spike_work".to_owned(),
                                start_ns: 1_000_000,
                                end_ns: 1_000_000 + dur,
                                depth: 0,
                            }],
                        }],
                    }
                })
                .collect(),
            timeline_truncated: 0,
        };
        let mut world = World::new();
        let mut pv = ProfilerView::default();
        pv.opened = Some(("fixture.rprof.json".to_owned(), capture));
        pv.timeline_view.width = 1000.0;
        world.insert_resource(pv);

        let jumped = handler("editor.profiler_select")(
            &mut world,
            &json!({ "span": "spike_work", "jump": "longest", "jump_scope": "overall" }),
        )
        .expect("jump");
        assert_eq!(jumped["selected_span"]["frame"], 42);
        assert_eq!(jumped["selected_span"]["duration_ms"], 8.0);
        let view = world.resource::<ProfilerView>().timeline_view;
        assert!(view.zoom > 1.0, "view zoomed into the spike: {view:?}");
        // Verify the jumped span lies inside the resulting visible window.
        let layout = crate::thread_timeline::thread_timeline_layout(&strip.combined, &view);
        let start = jumped["selected_span"]["start_ns"].as_u64().expect("start");
        let end = jumped["selected_span"]["end_ns"].as_u64().expect("end");
        assert!(
            start >= layout.window_ns.0 && end <= layout.window_ns.1,
            "span [{start}, {end}] not inside visible window {:?}",
            layout.window_ns
        );
    }

    /// Background worker computes ranges over 100 frames off the UI thread and caches steady keys.
    #[test]
    fn worker_runs_async_above_100_frames_and_caches_steady_requests() {
        let strip = Arc::new(fixture_strip(150));
        let opts = RangeTableOptions::default();
        let hash = range_request_hash("edit", &strip, None, false, &opts);
        let mut worker = RangeTableWorker::new();
        worker.request(hash, Arc::clone(&strip), None, false, opts.clone());
        let table = worker
            .wait_idle(Duration::from_secs(5))
            .expect("completed async table")
            .clone();
        assert!(!worker.is_busy());
        assert_eq!(table.frames_in_range, 150);
        let spike = table.rows.iter().find(|r| r.name == "spike_work").expect("spike");
        assert_eq!(spike.count, 150);
        assert_eq!(spike.max_ms, 8.0);
        // Repeating the identical request key is a no-op.
        worker.request(hash, strip, None, false, opts);
        assert!(!worker.is_busy());
        assert!(worker.has_hash(hash));
    }

    /// A background table that finishes after a newer request was already answered is dropped.
    #[test]
    fn a_late_background_table_does_not_replace_a_newer_one() {
        let opts = RangeTableOptions::default();
        let mut worker = RangeTableWorker::new();
        worker.request(1, Arc::new(fixture_strip(150)), None, false, opts.clone());
        worker.request(2, Arc::new(fixture_strip(10)), None, false, opts.clone());
        assert_eq!(worker.latest().expect("table").frames_in_range, 10);
        {
            let done = worker.completed.0.lock().expect("lock");
            let (done, timeout) = worker
                .completed
                .1
                .wait_timeout_while(done, Duration::from_secs(30), |done| *done < 1)
                .expect("wait");
            assert!(!timeout.timed_out() && *done == 1, "the background job ran");
        }
        worker.poll();
        assert_eq!(worker.latest().expect("table").frames_in_range, 10);
        assert!(worker.has_hash(2) && !worker.is_busy());
        // A later background request still arrives.
        worker.request(3, Arc::new(fixture_strip(120)), None, false, opts);
        let table = worker.wait_idle(Duration::from_secs(30)).expect("table");
        assert_eq!(table.frames_in_range, 120);
    }

    /// Isolation dims non-matching bars and toggles off on second call.
    #[test]
    fn isolation_and_visual_classification_work() {
        let mut state = ProfilerRangeState::default();
        state.toggle_isolate("physics");
        assert_eq!(state.isolated_span.as_deref(), Some("physics"));
        assert_eq!(
            state.classify_bar("physics", "main", 0, 100, 0),
            SpanVisualState::Highlighted
        );
        assert_eq!(
            state.classify_bar("render", "main", 100, 200, 0),
            SpanVisualState::Dimmed
        );
        state.toggle_isolate("physics");
        assert!(state.isolated_span.is_none());
        assert_eq!(
            state.classify_bar("render", "main", 100, 200, 0),
            SpanVisualState::Normal
        );
    }

    /// `editor.profiler_find` steps through matches, selects and frames them, and respects wrap.
    #[test]
    fn editor_find_steps_and_frames_matches_and_respects_wrap() {
        let capture = regia::telemetry::profile_capture::ProfileCapture {
            format_version: 2,
            frames: 4,
            frame_ms: 10.0,
            cpu: Vec::new(),
            truncated: 0,
            gpu: Vec::new(),
            folded: String::new(),
            timeline: (0..4u64)
                .map(|n| CaptureTimelineFrame {
                    number: n,
                    frame_ns: 10_000_000,
                    dropped: 0,
                    threads: vec![CaptureThread {
                        index: 0,
                        name: "main".to_owned(),
                        spans: vec![CaptureSpan {
                            name: "shadow_pass".to_owned(),
                            start_ns: 1_000_000,
                            end_ns: 3_000_000,
                            depth: 0,
                        }],
                    }],
                })
                .collect(),
            timeline_truncated: 0,
        };
        let mut world = World::new();
        let mut pv = ProfilerView::default();
        pv.opened = Some(("find.rprof.json".to_owned(), capture));
        pv.timeline_view.width = 800.0;
        world.insert_resource(pv);

        let find = handler("editor.profiler_find");
        let first = find(&mut world, &json!({ "query": "shadow", "direction": "next" })).expect("first");
        assert_eq!(first["total"], 4);
        assert_eq!(first["index"], 0);
        assert_eq!(first["label"], "1 of 4");
        assert_eq!(first["match"]["frame"], 0);

        let last = find(&mut world, &json!({ "query": "shadow", "direction": "last" })).expect("last");
        assert_eq!(last["index"], 3);
        assert_eq!(last["match"]["frame"], 3);

        let stopped = find(
            &mut world,
            &json!({ "query": "shadow", "direction": "next", "wrap": false }),
        )
        .expect("no wrap");
        assert!(stopped["match"].is_null());
        assert_eq!(stopped["wrapped"], false);

        let wrapped = find(
            &mut world,
            &json!({ "query": "shadow", "direction": "next", "wrap": true }),
        )
        .expect("wrap");
        assert_eq!(wrapped["index"], 0);
        assert_eq!(wrapped["wrapped"], true);
    }

    /// PRF-09: an opened capture's span table selection returns the same caller and callee trees
    /// as `compute_call_trees`, and highlights that span.
    #[test]
    fn editor_profiler_call_trees_matches_an_opened_capture() {
        use regia::telemetry::call_tree::{child_named, compute_call_trees};
        use regia::telemetry::profile_capture::ProfileCapture;

        let frame = CaptureTimelineFrame {
            number: 1,
            frame_ns: 100_000,
            dropped: 0,
            threads: vec![CaptureThread {
                index: 0,
                name: "main".to_owned(),
                spans: vec![
                    CaptureSpan {
                        name: "A".to_owned(),
                        start_ns: 0,
                        end_ns: 100_000,
                        depth: 0,
                    },
                    CaptureSpan {
                        name: "B".to_owned(),
                        start_ns: 10_000,
                        end_ns: 60_000,
                        depth: 1,
                    },
                    CaptureSpan {
                        name: "C".to_owned(),
                        start_ns: 20_000,
                        end_ns: 40_000,
                        depth: 2,
                    },
                ],
            }],
        };
        let capture = ProfileCapture {
            format_version: 2,
            frames: 1,
            frame_ms: 0.1,
            cpu: Vec::new(),
            truncated: 0,
            gpu: Vec::new(),
            folded: String::new(),
            timeline: vec![frame],
            timeline_truncated: 0,
        };
        let strip = timeline_strip(&capture.timeline);
        let mut world = World::new();
        world.insert_resource(ProfilerView::with_opened("captures/sample.rprof.json", capture));
        let missing = editor_profiler_call_trees(&mut world, &json!({})).expect_err("span is required");
        assert_eq!(
            missing.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("profiler_bad_span")
        );
        let value = editor_profiler_call_trees(&mut world, &json!({ "span": "B", "depth": 4 }))
            .expect("editor.profiler_call_trees");
        let expected = compute_call_trees(&strip, None, "B", 4, None, false);
        assert_eq!(value["span"], "B");
        assert_eq!(value["callees"]["count"], expected.callees.count);
        assert_eq!(value["callers"]["children"][0]["name"], "A");
        assert!(child_named(&expected.callees, "C").is_some());
        assert_eq!(value["callees"]["children"][0]["name"], "C");
        assert_eq!(
            world.resource::<ProfilerRangeState>().highlighted_span.as_deref(),
            Some("B")
        );
    }
}
