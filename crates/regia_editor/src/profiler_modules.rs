// SPDX-License-Identifier: MPL-2.0
//! The Profiler panel's subsystem modules, monitors, loads and marks (`docs/specs/19-editor.md`
//! § 10, ADR-8141; `book/agents/profiler.md`), beside the panel's own tabs
//! ([`crate::profiler_panel`]):
//!
//! - **Percent of frame** (P-304): the flame and timeline views show a span's time in ms or as a
//!   share of the frame ([`frame_shares`]; the top level plus the time outside every span sums to
//!   100 %).
//! - **Modules** (P-307): Audio, Physics, UI and Rendering tabs, each a chart of one metric over
//!   the history and a details table (last, min, max, average of every metric). The metrics are
//!   counters each subsystem already keeps ([`Module::metrics`] names the source of each);
//!   [`collect`] samples them once per repaint from the edit world (the play world through
//!   [`note_play_world`] while the play source is shown) and also lists them as telemetry counters
//!   (`physics.step_ms`, ...), so the Monitors tab graphs them too. A process or remote source's
//!   samples come once a second from its `profiler.counters` answer (the same tables,
//!   `regia_agent::profiler_modules`).
//! - **Monitors** (P-312): any named counter from the telemetry counter listing
//!   ([`regia::telemetry::counters`]: built-in engine counters and a game's own through
//!   `counters::counter`), several on one chart, with min, max and average; a process or remote
//!   source's listing and series come from its `profiler.counters` answer ([`monitor_source`]).
//! - **Loads** (P-314): the asset server's per-asset load times (read, decode, upload), bytes and
//!   live reference counts, sortable by any column ([`load_rows`], [`sort_loads`]).
//! - **Marks** (P-318): trace marks, level loads and hitches on the History graph and the thread
//!   timeline, labelled on hover and listed for the keyboard ([`history_marks`]); a process or
//!   remote source's marks come from its `profiler.counters` answer ([`shown_marks`]).
//!
//! Everything shown is computed by pure functions here, so it is tested without a GPU; the window
//! only paints it. Agent twins: `editor.profiler_units`, `editor.profiler_modules`,
//! `editor.profiler_monitors`, `editor.profiler_loads` and `editor.profiler_marks`.

use std::collections::VecDeque;

use regia::telemetry::counters::{self, MarkEntry, Summary, summarize};
use regia::telemetry::profile_capture::ProfileCapture;
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::ecs::message::MessageCursor;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport_agent::Handler;

/// Samples each module keeps (the frame profiler's history length).
pub const MODULE_HISTORY: usize = crate::profiler_model::HISTORY_FRAMES;

/// Most counters drawn on the Monitors chart at once.
pub const MAX_MONITORS: usize = 8;

/// Height of a module or monitor chart, points.
pub const CHART_HEIGHT: f32 = 90.0;

/// The row name of the time outside every top-level span in [`frame_shares`].
pub const OUTSIDE_SPANS: &str = "(outside spans)";

// ---------------------------------------------------------------------------------------------
// Percent of frame (P-304)

/// `ms` as a percentage of `frame_ms` (0 when the frame time is not positive).
#[must_use]
pub fn percent_of(ms: f64, frame_ms: f64) -> f64 {
    if frame_ms > 0.0 {
        ms / frame_ms * 100.0
    } else {
        0.0
    }
}

/// A time as the panel shows it: `1.234 ms`, or `12.3 %` of `frame_ms` in percent mode.
#[must_use]
pub fn time_text(ms: f64, frame_ms: f64, percent: bool) -> String {
    if percent {
        format!("{:.1} %", percent_of(ms, frame_ms))
    } else {
        format!("{ms:.3} ms")
    }
}

/// One top-level part of a frame and its share.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct FrameShare {
    /// The span (or [`OUTSIDE_SPANS`]).
    pub name: String,
    /// Mean time per frame, ms.
    pub ms: f64,
    /// Share of the frame, percent.
    pub percent: f64,
}

/// The frame time the percentages divide by: the capture's frame time, or the root spans' sum
/// when that is larger (averaged roots can exceed an averaged frame by rounding).
#[must_use]
pub fn percent_base_ms(capture: &ProfileCapture) -> f64 {
    let roots: f64 = capture.cpu.iter().map(|n| n.inclusive_ms).sum();
    capture.frame_ms.max(roots)
}

/// The capture's top-level spans with their share of the frame, plus [`OUTSIDE_SPANS`] for the
/// rest of the frame when there is any: the shares sum to 100 % (for a frame with any time).
#[must_use]
pub fn frame_shares(capture: &ProfileCapture) -> Vec<FrameShare> {
    let base = percent_base_ms(capture);
    let mut out: Vec<FrameShare> = capture
        .cpu
        .iter()
        .map(|n| FrameShare {
            name: n.name.clone(),
            ms: n.inclusive_ms,
            percent: percent_of(n.inclusive_ms, base),
        })
        .collect();
    let roots: f64 = out.iter().map(|s| s.ms).sum();
    let rest = base - roots;
    if rest > 1e-9 {
        out.push(FrameShare {
            name: OUTSIDE_SPANS.to_owned(),
            ms: rest,
            percent: percent_of(rest, base),
        });
    }
    out
}

/// Whether the flame and timeline views show percent of frame ([`ProfilerModulesView::percent`]).
#[must_use]
pub fn percent_mode(world: &World) -> bool {
    world
        .get_resource::<ProfilerModulesView>()
        .is_some_and(|v| v.percent)
}

/// The "% of frame" checkbox of the flame and timeline views (Tab, then Space toggles it). Returns
/// the mode after this frame.
pub fn percent_toggle(ui: &mut egui::Ui, world: &mut World) -> bool {
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    let mut on = view.percent;
    // UI site: agent twin `editor.profiler_units { percent }`.
    if ui
        .checkbox(&mut on, tr!("ed-profiler-modules-of-frame", "% of frame"))
        .on_hover_text(tr!(
            "ed-profiler-modules-show-span-times-as-a",
            "Show span times as a share of the frame instead of ms"
        ))
        .changed()
        && view.act_once(ui.ctx().cumulative_frame_nr())
    {
        view.percent = on;
    }
    view.percent
}

// ---------------------------------------------------------------------------------------------
// Modules (P-307)

pub use regia_agent::profiler_modules::{Metric, Module, ModuleSample};

/// Samples `module`'s metrics from `world` (in [`Module::metrics`] order) through the same tables
/// a launched game's `profiler.counters { modules: true }` answers with
/// ([`regia_agent::profiler_modules::sample`]); a missing subsystem reads `None`.
#[must_use]
pub fn sample(world: &World, module: Module) -> ModuleSample {
    regia_agent::profiler_modules::sample(
        world,
        module,
        world.get_resource::<regia::Profiler>().map(|p| &p.0),
    )
}

/// The per-metric summary of a module's history (in [`Module::metrics`] order).
#[must_use]
pub fn metric_summaries(history: &VecDeque<ModuleSample>, metrics: usize) -> Vec<Option<Summary>> {
    (0..metrics)
        .map(|i| summarize(history.iter().filter_map(|s| s.get(i).copied().flatten())))
        .collect()
}

/// The points of a line chart of `values` (oldest first, `None` gaps skipped) in a `width` ×
/// `height` box, newest at the right edge: x by sample slot of [`MODULE_HISTORY`], y from the
/// bottom by value over the largest value.
#[must_use]
pub fn chart_points(values: &[Option<f64>], width: f32, height: f32) -> Vec<[f32; 2]> {
    let max = values
        .iter()
        .flatten()
        .copied()
        .filter(|v| v.is_finite())
        .fold(0.0_f64, f64::max);
    let slots = values.len().max(MODULE_HISTORY).max(2);
    let step = width / (slots - 1) as f32;
    let offset = slots - values.len();
    values
        .iter()
        .enumerate()
        .filter_map(|(i, v)| {
            let v = v.filter(|v| v.is_finite())?;
            let y = if max > 0.0 { (v / max) as f32 * height } else { 0.0 };
            Some([(offset + i) as f32 * step, height - y])
        })
        .collect()
}

/// Maps an x offset inside a `width`-wide chart (with `sample_count` right-aligned samples
/// matching [`chart_points`]) to the nearest sample index (`0..sample_count`, oldest first),
/// or `None` when `sample_count == 0`, `width <= 0`, or either input is non-finite.
#[must_use]
pub fn chart_sample_at(sample_count: usize, width: f32, x: f32) -> Option<usize> {
    if sample_count == 0 || width <= 0.0 || !width.is_finite() || !x.is_finite() {
        return None;
    }
    let slots = sample_count.max(MODULE_HISTORY).max(2);
    let step = width / (slots - 1) as f32;
    let offset = slots - sample_count;
    let slot = (x / step).round().clamp(0.0, (slots - 1) as f32) as usize;
    Some(slot.saturating_sub(offset).min(sample_count - 1))
}

/// The x offset inside a `width`-wide chart of sample `index` (`0..sample_count`, oldest first),
/// matching [`chart_points`].
#[must_use]
pub fn chart_sample_x(sample_count: usize, index: usize, width: f32) -> Option<f32> {
    if sample_count == 0 || index >= sample_count || width <= 0.0 || !width.is_finite() {
        return None;
    }
    let slots = sample_count.max(MODULE_HISTORY).max(2);
    let step = width / (slots - 1) as f32;
    let offset = slots - sample_count;
    Some((offset + index) as f32 * step)
}

/// The `[x, y]` position of sample `index` of `values` inside a `width` × `height` chart
/// (matching [`chart_points`]), or `None` when out of range, non-finite, or `width <= 0`.
#[must_use]
pub fn chart_point_at(values: &[Option<f64>], index: usize, width: f32, height: f32) -> Option<[f32; 2]> {
    let v = values.get(index).copied().flatten().filter(|v| v.is_finite())?;
    if width <= 0.0 || height < 0.0 || !width.is_finite() || !height.is_finite() {
        return None;
    }
    let max = values
        .iter()
        .flatten()
        .copied()
        .filter(|v| v.is_finite())
        .fold(0.0_f64, f64::max);
    let x = chart_sample_x(values.len(), index, width)?;
    let y = if max > 0.0 { (v / max) as f32 * height } else { 0.0 };
    Some([x, height - y])
}

// ---------------------------------------------------------------------------------------------
// Panel state

/// A tab this module adds to the Profiler window (beside `ProfilerTab`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtraTab {
    /// A subsystem module.
    Module(Module),
    /// Counter monitors.
    Monitors,
    /// Per-asset load times.
    Loads,
}

impl ExtraTab {
    /// Every extra tab, in the window's order.
    pub const ALL: [Self; 6] = [
        Self::Module(Module::Audio),
        Self::Module(Module::Physics),
        Self::Module(Module::Ui),
        Self::Module(Module::Rendering),
        Self::Monitors,
        Self::Loads,
    ];

    /// The tab's label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Module(m) => m.label(),
            Self::Monitors => "Monitors",
            Self::Loads => "Loads",
        }
    }
}

/// A Loads tab column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoadColumn {
    /// The asset path (or id).
    Asset,
    /// The load kind.
    Kind,
    /// Cooked bytes read.
    Size,
    /// Read time.
    Read,
    /// Decode time.
    Decode,
    /// Upload (prepare) time.
    Upload,
    /// Read + decode + upload.
    #[default]
    Total,
    /// Live strong handles.
    Refs,
}

impl LoadColumn {
    /// Every column, in table order.
    pub const ALL: [Self; 8] = [
        Self::Asset,
        Self::Kind,
        Self::Size,
        Self::Read,
        Self::Decode,
        Self::Upload,
        Self::Total,
        Self::Refs,
    ];

    /// The column's key (`editor.profiler_loads { sort }`).
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Asset => "asset",
            Self::Kind => "kind",
            Self::Size => "size",
            Self::Read => "read",
            Self::Decode => "decode",
            Self::Upload => "upload",
            Self::Total => "total",
            Self::Refs => "refs",
        }
    }

    /// The column header.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Asset => "Asset",
            Self::Kind => "Kind",
            Self::Size => "Size",
            Self::Read => "Read ms",
            Self::Decode => "Decode ms",
            Self::Upload => "Upload ms",
            Self::Total => "Total ms",
            Self::Refs => "Refs",
        }
    }

    /// The column for `key`.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.key() == key)
    }
}

/// The modules, monitors, loads and marks view state (a resource beside `ProfilerView`).
#[derive(Resource, Debug, Default)]
pub struct ProfilerModulesView {
    /// The extra tab shown instead of the panel's own tab (`None`: the panel's tab).
    pub tab: Option<ExtraTab>,
    /// Ms (false) or percent of frame (true) in the flame and timeline views (P-304).
    pub percent: bool,
    /// The charted metric of each module (index into [`Module::metrics`]).
    pub chart_metric: [usize; 4],
    /// Each module's samples, oldest first (at most [`MODULE_HISTORY`]).
    pub history: [VecDeque<ModuleSample>; 4],
    /// The source the module history was sampled from (`edit`, `pie`, `process` or `remote`); a
    /// change clears it.
    pub history_source: &'static str,
    /// The process source's last `profiler.counters` answer (`None` for the in-process sources and
    /// before the first answer): its module samples, counter series and marks.
    pub process: Option<std::sync::Arc<crate::profiler_source::ProcessCounters>>,
    /// Why the process source refused `profiler.counters` (an older build), when it did.
    pub process_error: Option<String>,
    /// The egui frame [`collect`] last sampled at (a second window pass in one frame reuses it).
    pub sampled_at: Option<u64>,
    /// Samples taken (tests count them).
    pub samples_taken: u64,
    /// The counters drawn on the Monitors chart.
    pub monitors: Vec<String>,
    /// The Monitors tab's name filter.
    pub monitor_filter: String,
    /// The Loads tab's sort column and direction.
    pub load_sort: (LoadColumn, bool),
    /// Whether the Loads tab shows the timeline (true) or the table (false).
    pub load_timeline: bool,
    /// The history's frame numbers while it was last live (marks map onto a frozen history by them).
    pub history_frames: Vec<u64>,
    /// The level-load messages read so far.
    level_cursor: MessageCursor<regia_scene::level::LevelLoaded>,
    /// The focusable mark list under the History graph.
    pub mark_keys: crate::canvas_keys::ListKeys,
    /// The focusable counter list of the Monitors tab.
    pub monitor_keys: crate::canvas_keys::ListKeys,
    /// The inspected sample index on each module chart (`0..history[m].len()`, oldest first).
    pub module_point: [Option<usize>; 4],
    /// The inspected sample index on the Monitors chart (`0..max_len`, oldest first along the
    /// longest right-aligned plotted series).
    pub monitor_point: Option<usize>,
    /// The egui frame a toggle (percent, a monitor, a sort header) last acted in: egui may run the
    /// window twice in one frame, and a toggle applied twice would undo itself.
    acted_at: Option<u64>,
}

impl ProfilerModulesView {
    /// Whether a toggle may act in egui frame `frame` (once per frame); records it.
    fn act_once(&mut self, frame: u64) -> bool {
        if self.acted_at == Some(frame) {
            return false;
        }
        self.acted_at = Some(frame);
        true
    }
}

/// Samples the modules once per egui frame `frame` (a second window pass reuses the sample):
/// from the edit world for the edit source; the play source's samples come from
/// [`note_play_world`]; a process or remote source's from its last `profiler.counters` answer
/// ([`crate::profiler_source::shown_process_counters`], one sample per new answer). Also attaches
/// the frame profiler to the counter listing, notes the built-in engine counters and new level
/// loads, and keeps the live in-process history's frame numbers (a process source's numbers come
/// with its history, [`crate::profiler_source::read_source`]).
pub fn collect(world: &mut World, frame: u64) {
    let _span = tracing::info_span!("profiler_modules_collect").entered();
    if world
        .get_resource::<ProfilerModulesView>()
        .is_some_and(|v| v.sampled_at == Some(frame))
    {
        return;
    }
    let profiler = world.get_resource::<regia::Profiler>().map(|p| p.0.clone());
    if let Some(profiler) = &profiler {
        counters::attach_frame_profiler(profiler);
    }
    note_builtin_counters();
    note_level_loads(world);
    let source = world
        .get_resource::<crate::profiler_source::ProfilerView>()
        .map_or("edit", |v| v.source().kind());
    let frozen = world
        .get_resource::<crate::profiler_source::ProfilerView>()
        .is_some_and(|v| v.frozen.is_some());
    let local = is_local(source);
    let samples = (source == "edit").then(|| Module::ALL.map(|m| sample(world, m)));
    let (process, process_error) = if local {
        (None, None)
    } else {
        crate::profiler_source::shown_process_counters(world)
    };
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    view.sampled_at = Some(frame);
    switch_history(&mut view, source);
    if local
        && !frozen
        && let Some(profiler) = &profiler
    {
        view.history_frames = profiler.frame_numbers();
    }
    if let Some(samples) = samples {
        push_samples(&mut view, "edit", samples, true);
    }
    if !local {
        let fresh = match (&process, &view.process) {
            (Some(new), Some(old)) => !std::sync::Arc::ptr_eq(new, old),
            (new, _) => new.is_some(),
        };
        if fresh && let Some(modules) = process.as_ref().and_then(|c| c.modules.clone()) {
            push_samples(&mut view, source, modules, false);
        }
    }
    view.process = process;
    view.process_error = process_error;
}

/// Whether `source` (a [`crate::profiler_source::ProfilerSource::kind`]) is an in-process source
/// (the edit world or play in the editor), whose counters and marks are this process's.
fn is_local(source: &str) -> bool {
    matches!(source, "edit" | "pie")
}

/// Clears the module history when it was sampled from another source than `source`.
fn switch_history(view: &mut ProfilerModulesView, source: &'static str) {
    if view.history_source != source {
        view.history_source = source;
        for h in &mut view.history {
            h.clear();
        }
        view.module_point = [None; 4];
        view.monitor_point = None;
    }
}

/// Keeps one sample of the play world's modules (the editor loop calls it while the play source is
/// shown and the panel is open).
pub fn note_play_world(world: &mut World, play: &World) {
    let samples = Module::ALL.map(|m| sample(play, m));
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    push_samples(&mut view, "pie", samples, true);
}

/// Appends one sample of every module to the history of `source`; `note` also lists the values as
/// this process's `<module>.<metric>` telemetry counters (the in-process sources only: a process
/// source's values are that process's, not the editor's).
fn push_samples(
    view: &mut ProfilerModulesView,
    source: &'static str,
    samples: [ModuleSample; 4],
    note: bool,
) {
    switch_history(view, source);
    for (module, values) in Module::ALL.into_iter().zip(samples) {
        for (metric, value) in module.metrics().iter().zip(&values) {
            if note && let Some(v) = value {
                counters::note_counter(&format!("{}.{}", module.key(), metric.key), *v);
            }
        }
        let history = &mut view.history[module.index()];
        if history.len() >= MODULE_HISTORY {
            history.pop_front();
            if let Some(i) = view.module_point[module.index()] {
                view.module_point[module.index()] = i.checked_sub(1);
            }
        }
        history.push_back(values);
    }
    view.samples_taken += 1;
}

/// Lists the engine's built-in counters and gauges (`regia_core::telemetry`) as `core.<name>`.
pub fn note_builtin_counters() {
    use regia_core::telemetry::{Counter, Gauge};
    const COUNTERS: [Counter; Counter::COUNT] = [
        Counter::SurfaceOutdated,
        Counter::SurfaceLost,
        Counter::SurfaceTimeout,
        Counter::SurfaceOther,
        Counter::TextureEvictions,
        Counter::AssetLoads,
        Counter::GpuErrors,
        Counter::Panics,
        Counter::DeviceLost,
        Counter::AudioSuspends,
        Counter::AudioThrottleSuspends,
    ];
    for c in COUNTERS {
        counters::note_counter(
            &format!("core.{}", c.name()),
            regia_core::telemetry::counter(c) as f64,
        );
    }
    for g in [Gauge::ScatterEmitted, Gauge::ParticlesLive] {
        counters::note_counter(
            &format!("core.{}", g.name()),
            regia_core::telemetry::gauge(g) as f64,
        );
    }
}

/// Notes each new `LevelLoaded` message of `world` as a `level_load` mark.
fn note_level_loads(world: &mut World) {
    let Some(messages) = world.get_resource::<Messages<regia_scene::level::LevelLoaded>>() else {
        return;
    };
    let mut cursor = world
        .get_resource::<ProfilerModulesView>()
        .map(|v| v.level_cursor.clone())
        .unwrap_or_default();
    let loaded: Vec<String> = cursor
        .read(messages)
        .map(|m| format!("level {} loaded ({} entities)", m.level, m.entities))
        .collect();
    for name in &loaded {
        counters::note_mark(name, "level_load");
    }
    world
        .get_resource_or_insert_with(ProfilerModulesView::default)
        .level_cursor = cursor;
}

// ---------------------------------------------------------------------------------------------
// Monitors (P-312)

/// One counter as the Monitors table shows it.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct MonitorRow {
    /// The counter.
    pub name: String,
    /// Its samples' values, oldest first.
    pub values: Vec<f64>,
    /// Each sample's frame number, matching `values` (0 when no frame profiler was attached).
    pub frames: Vec<u64>,
    /// Last, min, max and average (`None` before a finite sample).
    pub summary: Option<Summary>,
    /// Samples ever reported.
    pub total: u64,
}

/// One counter's value at an inspected point on the Monitors chart.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct MonitorPointValue {
    /// The counter name.
    pub name: String,
    /// Index inside this counter's own series (oldest first).
    pub sample_index: usize,
    /// The frame number recorded on that sample (0 when no frame profiler was attached).
    pub frame: u64,
    /// The counter value at that point.
    pub value: f64,
}

/// Reads `row`'s value at chart point `index` (`0..max_len`, oldest first along the longest
/// right-aligned plotted series), or `None` when the point lies before `row`'s earliest kept
/// sample or its value is non-finite.
#[must_use]
pub fn monitor_point_sample(row: &MonitorRow, max_len: usize, index: usize) -> Option<MonitorPointValue> {
    if max_len == 0 || index >= max_len || row.values.is_empty() {
        return None;
    }
    let age = (max_len - 1) - index;
    if age >= row.values.len() {
        return None;
    }
    let sample_index = (row.values.len() - 1) - age;
    let value = *row.values.get(sample_index)?;
    if !value.is_finite() {
        return None;
    }
    let frame = row.frames.get(sample_index).copied().unwrap_or(0);
    Some(MonitorPointValue {
        name: row.name.clone(),
        sample_index,
        frame,
        value,
    })
}

/// The rows of the counters `names` in this process's counter listing (unknown names are left out).
#[must_use]
pub fn monitor_rows(names: &[String]) -> Vec<MonitorRow> {
    names
        .iter()
        .filter_map(|name| counters::series(name))
        .map(monitor_row)
        .collect()
}

/// The rows of the counters `names` in a process source's last `profiler.counters` answer (names
/// it has no series for are left out).
#[must_use]
pub fn process_monitor_rows(
    names: &[String],
    process: &crate::profiler_source::ProcessCounters,
) -> Vec<MonitorRow> {
    names
        .iter()
        .filter_map(|name| process.series(name).cloned())
        .map(monitor_row)
        .collect()
}

fn monitor_row(series: counters::CounterSeries) -> MonitorRow {
    MonitorRow {
        summary: series.summary(),
        values: series.samples.iter().map(|s| s.value).collect(),
        frames: series.samples.iter().map(|s| s.frame).collect(),
        name: series.name,
        total: series.total,
    }
}

/// The counters the Monitors tab lists and charts for the shown source.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MonitorSource {
    /// The source kind (`edit`, `pie`, `process`, `remote`).
    pub source: &'static str,
    /// Every counter name that has reported, sorted.
    pub names: Vec<String>,
    /// Names the listing dropped at its cap.
    pub dropped_names: u64,
    /// The charted counters' rows.
    pub rows: Vec<MonitorRow>,
    /// Why a process source lists nothing (an older build refused `profiler.counters`).
    pub error: Option<String>,
}

/// The shown source's counters: this process's listing for the in-process sources (edit, play),
/// the last `profiler.counters` answer for a process or remote source (refreshed once a second;
/// empty before the first answer). The panel tab and `editor.profiler_monitors` both read it.
#[must_use]
pub fn monitor_source(world: &World) -> MonitorSource {
    let source = world
        .get_resource::<crate::profiler_source::ProfilerView>()
        .map_or("edit", |v| v.source().kind());
    let view = world.get_resource::<ProfilerModulesView>();
    let monitors = view.map(|v| v.monitors.as_slice()).unwrap_or_default();
    if is_local(source) {
        let listing = counters::listing();
        return MonitorSource {
            source,
            names: listing.names,
            dropped_names: listing.dropped_names,
            rows: monitor_rows(monitors),
            error: None,
        };
    }
    let process = view.and_then(|v| v.process.as_deref());
    MonitorSource {
        source,
        names: process.map(|p| p.names.clone()).unwrap_or_default(),
        dropped_names: process.map_or(0, |p| p.dropped_names),
        rows: process
            .map(|p| process_monitor_rows(monitors, p))
            .unwrap_or_default(),
        error: view.and_then(|v| v.process_error.clone()),
    }
}

/// The accessible name and text of a monitor's table row.
#[must_use]
pub fn monitor_text(row: &MonitorRow) -> String {
    match row.summary {
        Some(s) => format!(
            "{}: last {}, min {}, max {}, avg {}",
            row.name,
            number(s.last),
            number(s.min),
            number(s.max),
            number(s.avg)
        ),
        None => format!("{}: no samples", row.name),
    }
}

fn number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{v:.0}")
    } else {
        format!("{v:.3}")
    }
}

// ---------------------------------------------------------------------------------------------
// Loads (P-314)

/// One Loads tab row.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct LoadRow {
    /// The asset id.
    pub id: String,
    /// Its project path, when the manifest names it.
    pub path: Option<String>,
    /// The load kind.
    pub kind: &'static str,
    /// Cooked bytes read.
    pub bytes: u64,
    /// Read time, ms.
    pub read_ms: f64,
    /// Decode time, ms.
    pub decode_ms: f64,
    /// Upload (prepare) time, ms.
    pub upload_ms: f64,
    /// Read + decode + upload, ms.
    pub total_ms: f64,
    /// Live strong handles.
    pub refs: usize,
    /// `pak` or `cache`.
    pub source: &'static str,
    /// Whether the load succeeded.
    pub ok: bool,
    /// When the load started, ms after the earliest start among the rows (the timeline's origin).
    pub start_ms: f64,
    /// When the server finished it (read, decode and any prepare step), ms after the origin.
    pub end_ms: f64,
    /// The part of `upload_ms` the renderer reported for the asset, ms.
    pub renderer_upload_ms: f64,
    /// When the newest renderer upload of the asset ended, ms after the origin (`None`: none yet).
    pub uploaded_at_ms: Option<f64>,
}

impl LoadRow {
    /// The asset's name in the table: its path, or its id.
    #[must_use]
    pub fn asset(&self) -> &str {
        self.path.as_deref().unwrap_or(&self.id)
    }
}

/// The asset server's load times as rows (empty without a server), in load order.
#[must_use]
pub fn load_rows(world: &World) -> Vec<LoadRow> {
    let Some(server) = world.get_resource::<regia_asset::AssetServer>() else {
        return Vec::new();
    };
    let ms = |ns: u64| ns as f64 / 1e6;
    let rows = server.load_times().rows();
    let origin = rows.iter().map(|r| r.start_ns).min().unwrap_or(0);
    let at = |ns: u64| ms(ns.saturating_sub(origin));
    rows.into_iter()
        .map(|r| LoadRow {
            id: r.id.to_string(),
            path: server.path_for_id(r.id).map(str::to_owned),
            kind: r.kind,
            bytes: r.bytes,
            read_ms: ms(r.read_ns),
            decode_ms: ms(r.decode_ns),
            upload_ms: ms(r.upload_ns),
            total_ms: ms(r.total_ns()),
            refs: server.strong_count(r.id),
            source: r.source,
            ok: r.ok,
            start_ms: at(r.start_ns),
            end_ms: at(r.end_ns),
            renderer_upload_ms: ms(r.renderer_upload_ns),
            uploaded_at_ms: (r.uploaded_at_ns != 0).then(|| at(r.uploaded_at_ns)),
        })
        .collect()
}

/// The Loads timeline's span, ms: the newest server finish or renderer upload among `rows`
/// (at least 1 µs, so an empty or instant table still divides).
#[must_use]
pub fn load_span_ms(rows: &[LoadRow]) -> f64 {
    rows.iter()
        .map(|r| r.end_ms.max(r.uploaded_at_ms.unwrap_or(0.0)))
        .fold(0.001, f64::max)
}

/// One load on the Loads timeline, as fractions (0 to 1) of the timeline's span.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoadBar {
    /// Where the load started.
    pub start: f32,
    /// Where the server finished it.
    pub end: f32,
    /// The renderer upload as `(start, end)`, when the renderer reported one.
    pub upload: Option<(f32, f32)>,
}

/// Places `row` on a timeline `span_ms` long ([`load_span_ms`]).
#[must_use]
pub fn load_bar(row: &LoadRow, span_ms: f64) -> LoadBar {
    let frac = |ms: f64| (ms / span_ms).clamp(0.0, 1.0) as f32;
    LoadBar {
        start: frac(row.start_ms),
        end: frac(row.end_ms.max(row.start_ms)),
        upload: row
            .uploaded_at_ms
            .map(|at| (frac(at - row.renderer_upload_ms), frac(at))),
    }
}

/// The accessible name and text of a load's timeline row.
#[must_use]
pub fn load_timeline_text(row: &LoadRow) -> String {
    let upload = match row.uploaded_at_ms {
        Some(at) => format!(
            "renderer upload {:.3} ms, done at {at:.3} ms",
            row.renderer_upload_ms
        ),
        None => "no renderer upload".to_owned(),
    };
    format!(
        "{}, {}, starts at {:.3} ms, loaded at {:.3} ms, {upload}{}",
        row.asset(),
        row.kind,
        row.start_ms,
        row.end_ms,
        if row.ok { "" } else { ", failed" }
    )
}

/// Sorts `rows` by `column`, largest (or last name) first when `descending`; ties keep load order.
pub fn sort_loads(rows: &mut [LoadRow], column: LoadColumn, descending: bool) {
    rows.sort_by(|a, b| {
        let order = match column {
            LoadColumn::Asset => a.asset().cmp(b.asset()),
            LoadColumn::Kind => a.kind.cmp(b.kind),
            LoadColumn::Size => a.bytes.cmp(&b.bytes),
            LoadColumn::Read => a.read_ms.total_cmp(&b.read_ms),
            LoadColumn::Decode => a.decode_ms.total_cmp(&b.decode_ms),
            LoadColumn::Upload => a.upload_ms.total_cmp(&b.upload_ms),
            LoadColumn::Total => a.total_ms.total_cmp(&b.total_ms),
            LoadColumn::Refs => a.refs.cmp(&b.refs),
        };
        if descending { order.reverse() } else { order }
    });
}

/// The accessible name and text of a load row.
#[must_use]
pub fn load_text(row: &LoadRow) -> String {
    format!(
        "{}, {}, {} bytes, read {:.3} ms, decode {:.3} ms, upload {:.3} ms, total {:.3} ms, {} refs{}",
        row.asset(),
        row.kind,
        row.bytes,
        row.read_ms,
        row.decode_ms,
        row.upload_ms,
        row.total_ms,
        row.refs,
        if row.ok { "" } else { ", failed" }
    )
}

// ---------------------------------------------------------------------------------------------
// Marks (P-318)

/// A mark placed on the History graph.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct HistoryMark {
    /// Index into the shown history.
    pub index: usize,
    /// `trace`, `level_load`, `hitch` or a host's kind.
    pub kind: String,
    /// What hover shows.
    pub label: String,
    /// The frame profiler's frame number (`None` for a history without numbers).
    pub frame: Option<u64>,
}

/// The marks of the shown history: each listed mark whose frame is in `frame_numbers` (the
/// history's frame numbers, oldest first) at that frame's index, then a `hitch` mark per hitch
/// index of `history` (`hitches`), in index order.
#[must_use]
pub fn history_marks(
    marks: &[MarkEntry],
    frame_numbers: &[u64],
    history: &[crate::profiler_model::FrameSample],
    hitches: &[usize],
) -> Vec<HistoryMark> {
    let mut out: Vec<HistoryMark> = marks
        .iter()
        .filter_map(|m| {
            // The newest slot with the number: a process restarted from frame 0 can repeat one.
            let index = frame_numbers.iter().rposition(|n| *n == m.frame)?;
            (index < history.len()).then(|| HistoryMark {
                index,
                kind: m.kind.clone(),
                label: format!("{} ({}, frame {})", m.name, m.kind.replace('_', " "), m.frame),
                frame: Some(m.frame),
            })
        })
        .collect();
    out.extend(hitches.iter().filter_map(|&i| {
        let sample = history.get(i)?;
        Some(HistoryMark {
            index: i,
            kind: "hitch".to_owned(),
            label: format!("hitch: {:.2} ms", sample.ms),
            frame: frame_numbers.get(i).copied(),
        })
    }));
    out.sort_by_key(|m| m.index);
    out
}

/// The marks of the shown source: this process's listing for the in-process sources (edit, play),
/// the marks a process or remote source answered `profiler.counters` with (the last
/// [`crate::profiler_source::PROCESS_MARKS`]) for the others.
#[must_use]
pub fn shown_marks(world: &World) -> Vec<MarkEntry> {
    let source = world
        .get_resource::<crate::profiler_source::ProfilerView>()
        .map_or("edit", |v| v.source().kind());
    if is_local(source) {
        return counters::marks_since(0);
    }
    world
        .get_resource::<ProfilerModulesView>()
        .and_then(|v| v.process.as_ref())
        .map(|p| p.marks.clone())
        .unwrap_or_default()
}

/// The marks of the history `history` shown now (the frozen copy's numbers while frozen): the
/// shown source's trace and level-load marks ([`shown_marks`]) at the history index of their
/// frame, and its hitches. A process source's history numbers come with its history
/// ([`ProfilerModulesView::history_frames`]).
#[must_use]
pub fn current_history_marks(
    world: &World,
    history: &[crate::profiler_model::FrameSample],
) -> Vec<HistoryMark> {
    let threshold = crate::profiler_model::hitch_threshold_ms(history);
    let hitches = crate::profiler_model::hitches(history, threshold);
    let numbers: Vec<u64> = world
        .get_resource::<ProfilerModulesView>()
        .map(|v| v.history_frames.clone())
        .unwrap_or_default();
    history_marks(&shown_marks(world), &numbers, history, &hitches)
}

/// The marks on a thread-timeline strip: each listed mark whose frame is one of `frames`.
#[must_use]
pub fn timeline_marks(
    marks: &[MarkEntry],
    frames: &[regia::telemetry::profile_capture::CaptureStripFrame],
) -> Vec<(u64, String)> {
    marks
        .iter()
        .filter(|m| frames.iter().any(|f| f.number == m.frame))
        .map(|m| (m.frame, format!("{} ({})", m.name, m.kind.replace('_', " "))))
        .collect()
}

/// [`timeline_marks`] with each mark's time inside its frame: `(frame, ns from the frame's
/// start, label)` for the thread timeline's [`crate::thread_timeline::mark_xs_at`] (KI-ED-100).
#[must_use]
pub fn timeline_marks_at(
    marks: &[MarkEntry],
    frames: &[regia::telemetry::profile_capture::CaptureStripFrame],
) -> Vec<(u64, u64, String)> {
    marks
        .iter()
        .filter(|m| frames.iter().any(|f| f.number == m.frame))
        .map(|m| {
            (
                m.frame,
                m.at_ns,
                format!("{} ({})", m.name, m.kind.replace('_', " ")),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Drawing

struct ChartSeries<'a> {
    label: &'a str,
    color: egui::Color32,
    values: &'a [Option<f64>],
}

fn chart(
    ui: &mut egui::Ui,
    name: &str,
    series: &[ChartSeries<'_>],
    max_len: usize,
    selected: &mut Option<usize>,
) -> egui::Response {
    let _span = tracing::trace_span!("profiler_chart").entered();
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let width = ui.available_width().max(100.0);
    let (area, response) =
        ui.allocate_exact_size(egui::vec2(width, CHART_HEIGHT), egui::Sense::click_and_drag());
    if response.clicked() || response.dragged() {
        response.request_focus();
        if let Some(pos) = response.interact_pointer_pos()
            && let Some(idx) = chart_sample_at(max_len, area.width(), pos.x - area.min.x)
        {
            *selected = Some(idx);
        }
    }
    if response.has_focus() {
        // Retain focus across horizontal arrow stepping and Escape point clear.
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    escape: true,
                    ..Default::default()
                },
            );
        });
    }
    if response.has_focus() && max_len > 0 && crate::canvas_keys::first_in_this_frame(ui, response.id) {
        let mut handled = false;
        ui.input_mut(|i| {
            let esc = i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
            let home = i.consume_key(egui::Modifiers::NONE, egui::Key::Home);
            let end = i.consume_key(egui::Modifiers::NONE, egui::Key::End);
            let shift_left = i.consume_key(egui::Modifiers::SHIFT, egui::Key::ArrowLeft);
            let left = !shift_left && i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft);
            let shift_right = i.consume_key(egui::Modifiers::SHIFT, egui::Key::ArrowRight);
            let right = !shift_right && i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight);
            if esc {
                *selected = None;
                handled = true;
            } else if home {
                *selected = Some(0);
                handled = true;
            } else if end {
                *selected = Some(max_len - 1);
                handled = true;
            } else if shift_left || left {
                let step = if shift_left { 10 } else { 1 };
                *selected = Some(match *selected {
                    Some(cur) => cur.saturating_sub(step),
                    None => max_len - 1,
                });
                handled = true;
            } else if shift_right || right {
                let step = if shift_right { 10 } else { 1 };
                *selected = Some(match *selected {
                    Some(cur) => (cur + step).min(max_len - 1),
                    None => 0,
                });
                handled = true;
            }
        });
        if handled {
            ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
        }
    }
    if max_len == 0 {
        *selected = None;
    } else if let Some(i) = *selected
        && i >= max_len
    {
        *selected = Some(max_len - 1);
    }
    let painter = ui.painter_at(area);
    painter.rect_filled(area, 0.0, tokens.well);
    painter.rect_stroke(
        area,
        0.0,
        egui::Stroke::new(1.0, tokens.line),
        egui::StrokeKind::Inside,
    );
    if response.has_focus() {
        crate::canvas_keys::focus_ring(&painter, area);
    }
    for s in series {
        let points: Vec<egui::Pos2> = chart_points(s.values, area.width(), area.height())
            .into_iter()
            .map(|[x, y]| area.min + egui::vec2(x, y))
            .collect();
        painter.add(egui::Shape::line(points, egui::Stroke::new(1.5, s.color)));
    }
    let mut accessible = name.to_owned();
    if let Some(idx) = *selected
        && let Some(x_off) = chart_sample_x(max_len, idx, area.width())
    {
        let x = area.min.x + x_off;
        painter.vline(x, area.y_range(), egui::Stroke::new(1.0, tokens.signal));
        let age = (max_len - 1) - idx;
        let mut readout_parts = Vec::new();
        for s in series {
            if age < s.values.len() {
                let si = (s.values.len() - 1) - age;
                if let Some(v) = s.values.get(si).copied().flatten().filter(|v| v.is_finite()) {
                    readout_parts.push(format!("{}: {}", s.label, number(v)));
                }
                if let Some([px, py]) = chart_point_at(s.values, si, area.width(), area.height()) {
                    let pt = area.min + egui::vec2(px, py);
                    painter.circle_filled(pt, 3.5, s.color);
                    painter.circle_stroke(pt, 3.5, egui::Stroke::new(1.0, tokens.well));
                }
            }
        }
        let badge_text = if readout_parts.is_empty() {
            format!("#{}", idx + 1)
        } else {
            readout_parts.join(" · ")
        };
        accessible = format!("{name}, sample {} of {max_len}: {badge_text}", idx + 1);
        let font = egui::FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS);
        let galley = painter.layout_no_wrap(badge_text, font, tokens.text);
        let pad = egui::vec2(4.0, 2.0);
        let badge_size = galley.size() + pad * 2.0;
        let bx = if x + 6.0 + badge_size.x <= area.max.x {
            x + 6.0
        } else {
            (x - 6.0 - badge_size.x).max(area.min.x + 2.0)
        };
        let by = area.min.y + 4.0;
        let badge_rect = egui::Rect::from_min_size(egui::pos2(bx, by), badge_size);
        painter.rect_filled(badge_rect, 2.0, tokens.raised);
        painter.rect_stroke(
            badge_rect,
            2.0,
            egui::Stroke::new(1.0, tokens.line),
            egui::StrokeKind::Inside,
        );
        painter.galley(badge_rect.min + pad, galley, tokens.text);
    }
    crate::canvas_keys::name_canvas(ui.ctx(), response.id, &accessible);
    response
}

fn point_controls(
    ui: &mut egui::Ui,
    max_len: usize,
    selected: &mut Option<usize>,
    detail: Option<&str>,
    view: &mut ProfilerModulesView,
    frame: u64,
) {
    if max_len == 0 {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        if let Some(idx) = *selected {
            let text = match detail {
                Some(extra) => tr!(
                    "ed-profiler-modules-selected-sample-detail",
                    "Sample { $sample } / { $total } · { $detail }",
                    sample = idx + 1,
                    total = max_len,
                    detail = extra
                ),
                None => tr!(
                    "ed-profiler-modules-selected-sample",
                    "Sample { $sample } / { $total }",
                    sample = idx + 1,
                    total = max_len
                ),
            };
            ui.monospace(text);
        } else {
            ui.weak(tr!(
                "ed-profiler-modules-click-graph-hint",
                "Click the graph to inspect a sample."
            ));
        }
        if ui
            .add(crate::controls::floor_button(
                ui,
                tr!("ed-profiler-modules-prev-sample", "Prev sample"),
            ))
            .clicked()
            && view.act_once(frame)
        {
            *selected = Some(match *selected {
                Some(i) => i.saturating_sub(1),
                None => max_len - 1,
            });
        }
        if ui
            .add(crate::controls::floor_button(
                ui,
                tr!("ed-profiler-modules-next-sample", "Next sample"),
            ))
            .clicked()
            && view.act_once(frame)
        {
            *selected = Some(match *selected {
                Some(i) => (i + 1).min(max_len - 1),
                None => 0,
            });
        }
        if selected.is_some()
            && ui
                .add(crate::controls::floor_button(
                    ui,
                    tr!("ed-profiler-modules-clear-sample", "Clear point"),
                ))
                .clicked()
            && view.act_once(frame)
        {
            *selected = None;
        }
    });
}

fn summary_cells(ui: &mut egui::Ui, s: Option<Summary>) {
    match s {
        Some(s) => {
            for v in [s.last, s.min, s.max, s.avg] {
                ui.monospace(number(v));
            }
        }
        None => {
            for _ in 0..4 {
                ui.weak(tr!("ed-profiler-modules-n-a", "n/a"));
            }
        }
    }
}

/// Draws a module tab: the metric picker, its chart over the history and the details table. A
/// process or remote source's history holds one sample per `profiler.counters` answer (once a
/// second).
pub fn module_tab(ui: &mut egui::Ui, world: &mut World, module: Module) {
    let _span = tracing::info_span!("profiler_module_tab").entered();
    let source = world
        .get_resource::<crate::profiler_source::ProfilerView>()
        .map_or("edit", |v| v.source().kind());
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let frame = ui.ctx().cumulative_frame_nr();
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    if !is_local(source) {
        if let Some(error) = &view.process_error {
            ui.weak(tr!(
                "ed-profiler-modules-process-counters-refused",
                "This process does not answer profiler.counters: { $error }",
                error = error.as_str()
            ));
        } else {
            ui.weak(tr!(
                "ed-profiler-modules-process-modules-sampled",
                "Sampled from the { $source } source once a second ({ $len } samples).",
                source = source,
                len = view.history[module.index()].len()
            ));
        }
    }
    let metrics = module.metrics();
    let mut picked = view.chart_metric[module.index()].min(metrics.len() - 1);
    // UI site: agent twin `editor.profiler_modules { module, metric }`.
    // One focusable button per metric (Tab, then Space or Enter charts it).
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-profiler-modules-chart", "Chart"));
        for (i, m) in metrics.iter().enumerate() {
            ui.selectable_value(&mut picked, i, m.label);
        }
    });
    view.chart_metric[module.index()] = picked;
    let history_len = view.history[module.index()].len();
    let values: Vec<Option<f64>> = view.history[module.index()]
        .iter()
        .map(|s| s.get(picked).copied().flatten())
        .collect();
    if values.iter().all(Option::is_none) {
        ui.weak(tr!(
            "ed-profiler-modules-no-counters-in-this-world",
            "No { $label } counters in this world yet ({ $source }).",
            label = module.label(),
            source = metrics[picked].source
        ));
    }
    let mut selected = view.module_point[module.index()];
    let chart_series = [ChartSeries {
        label: metrics[picked].label,
        color: tokens.signal,
        values: &values,
    }];
    chart(
        ui,
        &format!("{} chart: {}", module.label(), metrics[picked].label),
        &chart_series,
        history_len,
        &mut selected,
    );
    let detail = selected.map(|idx| {
        let val = values
            .get(idx)
            .copied()
            .flatten()
            .filter(|v| v.is_finite())
            .map_or_else(|| tr!("ed-profiler-modules-n-a", "n/a"), number);
        format!("{}: {val}", metrics[picked].label)
    });
    point_controls(
        ui,
        history_len,
        &mut selected,
        detail.as_deref(),
        &mut view,
        frame,
    );
    view.module_point[module.index()] = selected;
    let history = &view.history[module.index()];
    let summaries = metric_summaries(history, metrics.len());
    egui::Grid::new(("profiler_module", module.key(), selected.is_some()))
        .striped(true)
        .show(ui, |ui| {
            ui.strong(tr!("ed-profiler-modules-col-metric", "Metric"));
            if selected.is_some() {
                ui.strong(tr!("ed-profiler-modules-col-selected", "Point"));
            }
            ui.strong(tr!("ed-profiler-modules-col-last", "Last"));
            ui.strong(tr!("ed-profiler-modules-col-min", "Min"));
            ui.strong(tr!("ed-profiler-modules-col-max", "Max"));
            ui.strong(tr!("ed-profiler-modules-col-avg", "Avg"));
            ui.end_row();
            for ((mi, m), s) in metrics.iter().enumerate().zip(summaries) {
                let _ = ui.label(m.label).on_hover_text(m.source);
                if let Some(idx) = selected {
                    match history
                        .get(idx)
                        .and_then(|sample| sample.get(mi).copied().flatten())
                        .filter(|v| v.is_finite())
                    {
                        Some(v) => {
                            ui.monospace(number(v));
                        }
                        None => {
                            ui.weak(tr!("ed-profiler-modules-n-a", "n/a"));
                        }
                    }
                }
                summary_cells(ui, s);
                ui.end_row();
            }
        });
}

/// Draws the Monitors tab: the filtered counter list (Space or a click toggles a counter onto the
/// chart), the chart of the shown counters and their table.
pub fn monitors_tab(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::info_span!("profiler_monitors_tab").entered();
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let listing = monitor_source(world);
    if let Some(error) = &listing.error {
        ui.weak(tr!(
            "ed-profiler-modules-process-counters-refused",
            "This process does not answer profiler.counters: { $error }",
            error = error.as_str()
        ));
    } else if !is_local(listing.source) && listing.names.is_empty() {
        ui.weak(tr!(
            "ed-profiler-modules-waiting-for-process-counters",
            "Waiting for the process's counters (read once a second)."
        ));
    }
    crate::profiler_csv::ui_export(
        ui,
        world,
        &crate::agent_parity::PROFILER_EXPORT_CSV,
        "monitors",
        listing.rows.len(),
        64,
        || {
            let rows = crate::profiler_csv::monitor_csv_rows(&listing.rows);
            regia::telemetry::csv_table::monitors_csv(&rows)
        },
    );
    let rows = listing.rows;
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-profiler-modules-filter-counters", "Filter counters"));
        let _ = ui
            .add(
                crate::controls::floor_singleline(ui, &mut view.monitor_filter)
                    .desired_width(160.0)
                    .id(ui.make_persistent_id("profiler_monitor_filter")),
            )
            .labelled_by(label.id);
        ui.weak(tr!(
            "ed-profiler-modules-counters",
            "{ $len } counters",
            len = listing.names.len()
        ));
    });
    let filter = view.monitor_filter.to_lowercase();
    let names: Vec<String> = listing
        .names
        .into_iter()
        .filter(|n| filter.is_empty() || n.to_lowercase().contains(&filter))
        .collect();
    let shown = view.monitors.clone();
    let name = |i: usize| {
        names
            .get(i)
            .map(|n| {
                let on = if shown.contains(n) { "shown" } else { "not shown" };
                format!("{n}, {on}")
            })
            .unwrap_or_default()
    };
    let current = view.monitor_keys.current;
    // UI site: agent twin `editor.profiler_monitors { add, remove }`.
    let keys = crate::canvas_keys::list_rows(
        ui,
        "profiler-monitor-counters",
        &mut view.monitor_keys,
        names.len(),
        crate::canvas_keys::LIST_HEIGHT,
        current,
        &name,
    );
    let frame = ui.ctx().cumulative_frame_nr();
    for key in keys {
        if let crate::canvas_keys::RowKey::Activate(i) = key
            && let Some(n) = names.get(i)
            && view.act_once(frame)
        {
            toggle_monitor(&mut view, n);
        }
    }
    ui.separator();
    if rows.is_empty() {
        ui.weak(tr!(
            "ed-profiler-modules-pick-counter-hint",
            "Pick one or more counters above to plot them; click the graph to inspect values."
        ));
    }
    let max_len = rows.iter().map(|r| r.values.len()).max().unwrap_or(0);
    let series_values: Vec<Vec<Option<f64>>> = rows
        .iter()
        .map(|r| r.values.iter().copied().map(Some).collect())
        .collect();
    let series: Vec<ChartSeries<'_>> = rows
        .iter()
        .zip(&series_values)
        .enumerate()
        .map(|(i, (r, vals))| ChartSeries {
            label: &r.name,
            color: tokens.data_kinds[i % tokens.data_kinds.len()],
            values: vals,
        })
        .collect();
    let mut selected = view.monitor_point;
    chart(
        ui,
        &format!("Monitors chart, {} counters", rows.len()),
        &series,
        max_len,
        &mut selected,
    );
    let detail = selected.and_then(|idx| {
        let mut frame_nr: Option<u64> = None;
        for row in &rows {
            if let Some(p) = monitor_point_sample(row, max_len, idx)
                && p.frame > 0
            {
                frame_nr = Some(p.frame);
                break;
            }
        }
        frame_nr.map(|f| tr!("ed-profiler-modules-sample-frame", "frame { $frame }", frame = f))
    });
    point_controls(ui, max_len, &mut selected, detail.as_deref(), &mut view, frame);
    view.monitor_point = selected;
    egui::Grid::new(("profiler_monitors", selected.is_some()))
        .striped(true)
        .show(ui, |ui| {
            ui.strong(tr!("ed-profiler-modules-col-counter", "Counter"));
            if selected.is_some() {
                ui.strong(tr!("ed-profiler-modules-col-selected", "Point"));
            }
            ui.strong(tr!("ed-profiler-modules-col-last", "Last"));
            ui.strong(tr!("ed-profiler-modules-col-min", "Min"));
            ui.strong(tr!("ed-profiler-modules-col-max", "Max"));
            ui.strong(tr!("ed-profiler-modules-col-avg", "Avg"));
            ui.end_row();
            for (i, row) in rows.iter().enumerate() {
                let color = tokens.data_kinds[i % tokens.data_kinds.len()];
                let _ = ui
                    .colored_label(color, &row.name)
                    .on_hover_text(monitor_text(row));
                if let Some(idx) = selected {
                    match monitor_point_sample(row, max_len, idx) {
                        Some(p) => {
                            let resp = ui.monospace(number(p.value));
                            if p.frame > 0 {
                                let _ = resp.on_hover_text(tr!(
                                    "ed-profiler-modules-sample-frame",
                                    "frame { $frame }",
                                    frame = p.frame
                                ));
                            }
                        }
                        None => {
                            ui.weak(tr!("ed-profiler-modules-n-a", "n/a"));
                        }
                    }
                }
                summary_cells(ui, row.summary);
                ui.end_row();
            }
        });
}

/// Adds `name` to the chart, or removes it when shown (at most [`MAX_MONITORS`] shown; the oldest
/// leaves for a new one).
pub fn toggle_monitor(view: &mut ProfilerModulesView, name: &str) {
    if let Some(i) = view.monitors.iter().position(|n| n == name) {
        view.monitors.remove(i);
    } else {
        if view.monitors.len() >= MAX_MONITORS {
            view.monitors.remove(0);
        }
        view.monitors.push(name.to_owned());
    }
    if view.monitors.is_empty() {
        view.monitor_point = None;
    }
}

fn bytes_text(n: u64) -> String {
    if n >= 1 << 20 {
        format!("{:.2} MiB", n as f64 / f64::from(1u32 << 20))
    } else if n >= 1 << 10 {
        format!("{:.1} KiB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

/// Draws the Loads tab: sortable header buttons over the asset server's load-time rows, or the
/// load timeline.
pub fn loads_tab(ui: &mut egui::Ui, world: &mut World) {
    let mut rows = load_rows(world);
    let Some(server) = world.get_resource::<regia_asset::AssetServer>() else {
        ui.label(tr!(
            "ed-profiler-modules-no-asset-server-in-this",
            "No asset server in this world."
        ));
        return;
    };
    ui.weak(tr!(
        "ed-profiler-modules-loads-recorded-kept-dropped-editor",
        "{ $recorded } loads recorded · { $len } kept · { $dropped } dropped (editor process)",
        recorded = server.load_times().recorded(),
        len = rows.len(),
        dropped = server.load_times().dropped()
    ));
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    ui.horizontal(|ui| {
        for (timeline, label) in [
            (false, tr!("ed-profiler-modules-loads-table", "Table")),
            (true, tr!("ed-profiler-modules-loads-timeline", "Timeline")),
        ] {
            // View-only; agent twin `editor.profiler_loads { timeline }`.
            if ui
                .selectable_label(view.load_timeline == timeline, label)
                .clicked()
                && view.act_once(ui.ctx().cumulative_frame_nr())
            {
                view.load_timeline = timeline;
            }
        }
    });
    if view.load_timeline {
        loads_timeline(ui, &mut rows);
        return;
    }
    let (column, descending) = view.load_sort;
    sort_loads(&mut rows, column, descending);
    egui::ScrollArea::vertical()
        .id_salt("profiler_loads")
        .max_height(320.0)
        .show(ui, |ui| {
            egui::Grid::new("profiler_loads_rows")
                .striped(true)
                .show(ui, |ui| {
                    for c in LoadColumn::ALL {
                        let arrow = match (c == column, descending) {
                            (true, true) => " ▼",
                            (true, false) => " ▲",
                            (false, _) => "",
                        };
                        // View-only sort; agent twin `editor.profiler_loads { sort, descending }`.
                        if ui
                            .button(format!("{}{arrow}", c.label()))
                            .on_hover_text(tr!(
                                "ed-profiler-modules-sort-by",
                                "Sort by { $label }",
                                label = c.label()
                            ))
                            .clicked()
                            && view.act_once(ui.ctx().cumulative_frame_nr())
                        {
                            view.load_sort = if c == column { (c, !descending) } else { (c, true) };
                        }
                    }
                    ui.end_row();
                    for row in &rows {
                        let _ = ui.monospace(row.asset()).on_hover_text(load_text(row));
                        ui.monospace(row.kind);
                        ui.monospace(bytes_text(row.bytes));
                        for v in [row.read_ms, row.decode_ms, row.upload_ms, row.total_ms] {
                            ui.monospace(format!("{v:.3}"));
                        }
                        ui.monospace(row.refs.to_string());
                        ui.end_row();
                    }
                });
        });
}

/// Draws the load timeline: one row per load in start order (only the visible rows are laid
/// out), the server's read, decode and prepare as one bar and the renderer upload as a second.
fn loads_timeline(ui: &mut egui::Ui, rows: &mut [LoadRow]) {
    let _span = tracing::info_span!("profiler_loads_timeline").entered();
    let tokens = crate::theme::ui_tokens(ui.ctx());
    rows.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));
    let span = load_span_ms(rows);
    ui.horizontal(|ui| {
        ui.weak(tr!(
            "ed-profiler-modules-loads-timeline-span",
            "Span { $ms } ms",
            ms = format!("{span:.3}")
        ));
        ui.colored_label(
            tokens.accents.select,
            tr!(
                "ed-profiler-modules-loads-timeline-server",
                "■ read, decode, prepare"
            ),
        );
        ui.colored_label(
            tokens.accents.ok,
            tr!("ed-profiler-modules-loads-timeline-renderer", "■ renderer upload"),
        );
    });
    let row_height = ui.spacing().interact_size.y;
    let name_width = 12.0 * row_height;
    egui::ScrollArea::vertical()
        .id_salt("profiler_loads_timeline")
        .max_height(320.0)
        .show_rows(ui, row_height, rows.len(), |ui, range| {
            for row in &rows[range] {
                ui.horizontal(|ui| {
                    let text = load_timeline_text(row);
                    ui.add_sized(
                        [name_width, row_height],
                        egui::Label::new(egui::RichText::new(row.asset()).monospace()).truncate(),
                    );
                    let width = ui.available_width().max(60.0);
                    let (area, response) =
                        ui.allocate_exact_size(egui::vec2(width, row_height), egui::Sense::hover());
                    crate::canvas_keys::name_canvas(ui.ctx(), response.id, &text);
                    let _ = response.on_hover_text(&text);
                    let painter = ui.painter_at(area);
                    painter.rect_filled(area, 0.0, tokens.well);
                    let bar = load_bar(row, span);
                    let x = |f: f32| area.min.x + f * area.width();
                    let server = if row.ok {
                        tokens.accents.select
                    } else {
                        tokens.accents.alert
                    };
                    let band = |top: f32, bottom: f32, from: f32, to: f32| {
                        egui::Rect::from_min_max(
                            egui::pos2(x(from), area.min.y + top * area.height()),
                            egui::pos2(x(to).max(x(from) + 1.0), area.min.y + bottom * area.height()),
                        )
                    };
                    painter.rect_filled(band(0.15, 0.55, bar.start, bar.end), 0.0, server);
                    if let Some((from, to)) = bar.upload {
                        painter.rect_filled(band(0.6, 0.9, from, to), 0.0, tokens.accents.ok);
                    }
                });
            }
        });
}

/// The color a History mark is drawn with (theme accents).
#[must_use]
pub fn mark_color(tokens: &crate::theme::ThemeTokens, kind: &str) -> egui::Color32 {
    match kind {
        "hitch" => tokens.accents.alert,
        "level_load" => tokens.accents.ok,
        _ => tokens.accents.select,
    }
}

/// Draws `marks` over the History graph in `area` (`step` points per bar) and returns the label of
/// the marks under `hover` (within half a bar or three points).
pub fn paint_history_marks(
    painter: &egui::Painter,
    tokens: &crate::theme::ThemeTokens,
    area: egui::Rect,
    step: f32,
    marks: &[HistoryMark],
    hover: Option<egui::Pos2>,
) -> Option<String> {
    let mut hovered = Vec::new();
    for m in marks {
        let x = area.min.x + (m.index as f32 + 0.5) * step;
        let color = mark_color(tokens, &m.kind);
        painter.vline(x, area.y_range(), egui::Stroke::new(1.0, color));
        let tip = egui::pos2(x, area.min.y);
        painter.add(egui::Shape::convex_polygon(
            vec![
                tip + egui::vec2(-4.0, 0.0),
                tip + egui::vec2(4.0, 0.0),
                tip + egui::vec2(0.0, 6.0),
            ],
            color,
            egui::Stroke::NONE,
        ));
        if hover.is_some_and(|p| area.contains(p) && (p.x - x).abs() <= (step / 2.0).max(3.0)) {
            hovered.push(m.label.clone());
        }
    }
    (!hovered.is_empty()).then(|| hovered.join("\n"))
}

/// The focusable list of the History graph's marks (the keyboard path to what hovering shows).
/// Activating a row (Enter, Space or a click) returns that mark's history index so the History tab
/// can freeze its frame.
pub fn mark_list(ui: &mut egui::Ui, world: &mut World, marks: &[HistoryMark]) -> Option<usize> {
    if marks.is_empty() {
        return None;
    }
    ui.strong(tr!(
        "ed-profiler-modules-marks",
        "Marks ({ $len })",
        len = marks.len()
    ));
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    let name = |i: usize| {
        marks
            .get(i)
            .map(|m| format!("frame {}: {}", m.index, m.label))
            .unwrap_or_default()
    };
    let current = view.mark_keys.current;
    let keys = crate::canvas_keys::list_rows(
        ui,
        "profiler-history-marks",
        &mut view.mark_keys,
        marks.len(),
        crate::canvas_keys::LIST_HEIGHT.min(120.0),
        current,
        &name,
    );
    let frame = ui.ctx().cumulative_frame_nr();
    for key in keys {
        if let crate::canvas_keys::RowKey::Activate(i) = key
            && let Some(mark) = marks.get(i)
            && view.act_once(frame)
        {
            return Some(mark.index);
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Agent methods

fn refused(code: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/profiler.md")
}

/// Parses optional `sample` and `clear_sample` parameters for chart point inspection without
/// checking range against a series length yet.
/// Returns `Ok(Some(Some(idx)))` to select `idx`, `Ok(Some(None))` to clear, or `Ok(None)` to
/// leave the current selection unchanged.
fn parse_sample_request(params: &Value) -> Result<Option<Option<usize>>, RpcError> {
    let clear = match params.get("clear_sample") {
        None | Some(Value::Null) => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| refused("profiler_bad_sample", "`clear_sample` must be true or false"))?,
    };
    let sample = match params.get("sample") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let raw = v
                .as_u64()
                .ok_or_else(|| refused("profiler_bad_sample", "`sample` must be a non-negative integer"))?;
            let n = usize::try_from(raw)
                .map_err(|_| refused("profiler_bad_sample", "`sample` is out of range"))?;
            Some(n)
        }
    };
    if clear && sample.is_some() {
        return Err(refused(
            "profiler_bad_sample",
            "pass either `sample` or `clear_sample: true`, not both",
        ));
    }
    if clear {
        Ok(Some(None))
    } else if let Some(idx) = sample {
        Ok(Some(Some(idx)))
    } else {
        Ok(None)
    }
}

/// Validates a parsed point-selection request against `0..max_len`.
fn check_sample_range(req: Option<Option<usize>>, max_len: usize) -> Result<Option<Option<usize>>, RpcError> {
    if let Some(Some(n)) = req
        && (max_len == 0 || n >= max_len)
    {
        return Err(refused(
            "profiler_bad_sample",
            format!("`sample` {n} is outside 0..{max_len}"),
        ));
    }
    Ok(req)
}

fn summary_json(s: Option<Summary>) -> Value {
    match s {
        Some(s) => json!({ "last": s.last, "min": s.min, "max": s.max, "avg": s.avg, "count": s.count }),
        None => Value::Null,
    }
}

/// `editor.profiler_units { percent? }`: sets (or reads) the ms / percent-of-frame toggle and
/// answers the current frame's top-level shares (they sum to 100).
fn profiler_units(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let percent = match params.get("percent") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| refused("profiler_bad_percent", "`percent` must be true or false"))?,
        ),
    };
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    if let Some(p) = percent {
        view.percent = p;
    }
    let percent = view.percent;
    let data = crate::profiler_source::read_source(world, u64::MAX, false, 0);
    let shares = data.capture.as_ref().map(frame_shares).unwrap_or_default();
    let total: f64 = shares.iter().map(|s| s.percent).sum();
    Ok(json!({
        "percent": percent,
        "frame_ms": data.capture.as_ref().map(percent_base_ms),
        "shares": shares,
        "total_percent": total,
    }))
}

/// `editor.profiler_modules { module, metric?, sample?, clear_sample? }`.
fn profiler_modules(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let key = params.get("module").and_then(Value::as_str).unwrap_or("");
    let module = Module::from_key(key).ok_or_else(|| {
        refused(
            "profiler_bad_module",
            format!("`module` must be audio, physics, ui or rendering, not `{key}`"),
        )
    })?;
    let metrics = module.metrics();
    let picked = match params.get("metric") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let k = v.as_str().unwrap_or("");
            Some(metrics.iter().position(|m| m.key == k).ok_or_else(|| {
                let keys: Vec<&str> = metrics.iter().map(|m| m.key).collect();
                refused(
                    "profiler_bad_metric",
                    format!("`metric` must be one of {} for {}", keys.join(", "), module.key()),
                )
            })?)
        }
    };
    let sample_req = parse_sample_request(params)?;
    // An agent read samples once more, so a call right after a change sees it.
    let frame = world
        .get_resource::<ProfilerModulesView>()
        .and_then(|v| v.sampled_at)
        .map_or(0, |f| f.wrapping_add(1));
    collect(world, frame);
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    let history_len = view.history[module.index()].len();
    let next_point = check_sample_range(sample_req, history_len)?;
    view.tab = Some(ExtraTab::Module(module));
    if let Some(i) = picked {
        view.chart_metric[module.index()] = i;
    }
    if let Some(pt) = next_point {
        view.module_point[module.index()] = pt;
    }
    if let Some(i) = view.module_point[module.index()]
        && i >= history_len
    {
        view.module_point[module.index()] = None;
    }
    let charted = view.chart_metric[module.index()].min(metrics.len() - 1);
    let history = &view.history[module.index()];
    let summaries = metric_summaries(history, metrics.len());
    let rows: Vec<Value> = metrics
        .iter()
        .zip(summaries)
        .map(|(m, s)| json!({ "key": m.key, "label": m.label, "source": m.source, "summary": summary_json(s) }))
        .collect();
    let values: Vec<Option<f64>> = history
        .iter()
        .map(|s| s.get(charted).copied().flatten())
        .collect();
    let selected = view.module_point[module.index()]
        .filter(|i| *i < history.len())
        .map(|idx| {
            let row_values: serde_json::Map<String, Value> = metrics
                .iter()
                .enumerate()
                .map(|(mi, m)| {
                    let v = history
                        .get(idx)
                        .and_then(|s| s.get(mi).copied().flatten())
                        .filter(|v| v.is_finite());
                    (m.key.to_owned(), v.map_or(Value::Null, |n| json!(n)))
                })
                .collect();
            let value = history
                .get(idx)
                .and_then(|s| s.get(charted).copied().flatten())
                .filter(|v| v.is_finite());
            json!({
                "index": idx,
                "metric": metrics[charted].key,
                "value": value,
                "values": Value::Object(row_values),
            })
        })
        .unwrap_or(Value::Null);
    Ok(json!({
        "module": module.key(),
        "source": view.history_source,
        "counters_error": view.process_error,
        "samples": history.len(),
        "metrics": rows,
        "chart": {
            "metric": metrics[charted].key,
            "values": values,
            "points": chart_points(&values, 400.0, CHART_HEIGHT).len(),
        },
        "selected": selected,
    }))
}

/// `editor.profiler_monitors { add?, remove?, filter?, sample?, clear_sample?, format?, path?, confirm? }`.
fn profiler_monitors(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // A bad format refuses before add or remove changes the chart.
    let csv = crate::profiler_csv::csv_want(params)?;
    let sample_req = parse_sample_request(params)?;
    let mut ops: Vec<(bool, &str)> = Vec::new();
    for (key, add) in [("add", true), ("remove", false)] {
        let Some(v) = params.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        let name = v
            .as_str()
            .ok_or_else(|| refused("profiler_bad_counter", format!("`{key}` must be a counter name")))?;
        ops.push((add, name));
    }
    collect(
        world,
        world
            .get_resource::<ProfilerModulesView>()
            .and_then(|v| v.sampled_at)
            .map_or(0, |f| f.wrapping_add(1)),
    );
    let listing = monitor_source(world);
    for &(add, name) in &ops {
        if add && !listing.names.iter().any(|n| n == name) {
            return Err(refused(
                "profiler_unknown_counter",
                format!(
                    "no counter `{name}` has reported to the {} source (see `counters` of an answer)",
                    listing.source
                ),
            ));
        }
    }
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    let mut next_monitors = view.monitors.clone();
    for &(add, name) in &ops {
        if let Some(i) = next_monitors.iter().position(|n| n == name) {
            if !add {
                next_monitors.remove(i);
            }
        } else if add {
            if next_monitors.len() >= MAX_MONITORS {
                next_monitors.remove(0);
            }
            next_monitors.push(name.to_owned());
        }
    }
    // An add or remove changes the rows: a local source reads them again now; a process source
    // charts the new set from its next `profiler.counters` answer.
    let rows = if is_local(listing.source) {
        monitor_rows(&next_monitors)
    } else {
        listing
            .rows
            .iter()
            .filter(|r| next_monitors.contains(&r.name))
            .cloned()
            .collect()
    };
    let max_len = rows.iter().map(|r| r.values.len()).max().unwrap_or(0);
    let next_point = check_sample_range(sample_req, max_len)?;
    view.tab = Some(ExtraTab::Monitors);
    view.monitors = next_monitors;
    if view.monitors.is_empty() {
        view.monitor_point = None;
    }
    if let Some(f) = params.get("filter").and_then(Value::as_str) {
        f.clone_into(&mut view.monitor_filter);
    }
    let filter = view.monitor_filter.to_lowercase();
    let names: Vec<&String> = listing
        .names
        .iter()
        .filter(|n| filter.is_empty() || n.to_lowercase().contains(&filter))
        .collect();
    if let Some(pt) = next_point {
        view.monitor_point = pt;
    }
    if let Some(i) = view.monitor_point
        && i >= max_len
    {
        view.monitor_point = None;
    }
    let selected = view
        .monitor_point
        .filter(|i| *i < max_len)
        .map(|idx| {
            let vals: Vec<Value> = rows
                .iter()
                .map(|r| match monitor_point_sample(r, max_len, idx) {
                    Some(p) => json!({
                        "name": p.name,
                        "value": p.value,
                        "frame": p.frame,
                        "sample_index": p.sample_index,
                    }),
                    None => json!({
                        "name": r.name,
                        "value": Value::Null,
                        "frame": Value::Null,
                        "sample_index": Value::Null,
                    }),
                })
                .collect();
            json!({
                "index": idx,
                "samples": max_len,
                "values": vals,
            })
        })
        .unwrap_or(Value::Null);
    let csv_len = rows.len();
    let csv_body = if let Some(want) = csv {
        let converted = crate::profiler_csv::monitor_csv_rows(&rows);
        let text = regia::telemetry::csv_table::monitors_csv(&converted)
            .map_err(|err| refused("profiler_write_failed", err.to_string()))?;
        Some((want, text))
    } else {
        None
    };
    let shown: Vec<Value> = rows
        .into_iter()
        .map(|r| json!({ "name": r.name, "summary": summary_json(r.summary), "samples": r.values.len(), "total": r.total }))
        .collect();
    let mut answer = json!({
        "source": listing.source,
        "counters": names,
        "dropped_names": listing.dropped_names,
        "shown": shown,
        "selected": selected,
        "counters_error": listing.error,
    });
    if let Some((want, text)) = csv_body {
        answer = crate::profiler_csv::attach_csv(world, answer, "monitors", csv_len, text, want, 64)?;
    }
    Ok(answer)
}

/// `editor.profiler_loads { sort?, descending?, limit?, timeline? }`.
fn profiler_loads(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let current = world
        .get_resource::<ProfilerModulesView>()
        .map(|v| v.load_sort)
        .unwrap_or_default();
    let column = match params.get("sort").and_then(Value::as_str) {
        None => current.0,
        Some(k) => LoadColumn::from_key(k).ok_or_else(|| {
            let keys: Vec<&str> = LoadColumn::ALL.iter().map(|c| c.key()).collect();
            refused(
                "profiler_bad_sort",
                format!("`sort` must be one of {}", keys.join(", ")),
            )
        })?,
    };
    let descending = params
        .get("descending")
        .and_then(Value::as_bool)
        .unwrap_or(params.get("sort").is_some() || current.1);
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 100,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=10_000).contains(n))
            .ok_or_else(|| refused("profiler_bad_limit", "`limit` must be an integer from 1 to 10000"))?
            as usize,
    };
    let timeline = match params.get("timeline") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| refused("profiler_bad_timeline", "`timeline` must be a boolean"))?,
        ),
    };
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    view.tab = Some(ExtraTab::Loads);
    view.load_sort = (column, descending);
    if let Some(timeline) = timeline {
        view.load_timeline = timeline;
    }
    let timeline = view.load_timeline;
    let mut rows = load_rows(world);
    if timeline {
        rows.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));
    } else {
        sort_loads(&mut rows, column, descending);
    }
    let span_ms = load_span_ms(&rows);
    let (recorded, dropped, uploads_applied) =
        world
            .get_resource::<regia_asset::AssetServer>()
            .map_or((0, 0, 0), |s| {
                let t = s.load_times();
                (t.recorded(), t.dropped(), t.uploads_applied())
            });
    let total = rows.len();
    rows.truncate(limit);
    Ok(json!({
        "sort": column.key(),
        "descending": descending,
        "timeline": timeline,
        "span_ms": span_ms,
        "recorded": recorded,
        "dropped": dropped,
        "uploads_applied": uploads_applied,
        "rows_total": total,
        "rows": rows,
    }))
}

/// `editor.profiler_marks {}`.
fn profiler_marks(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    collect(
        world,
        world
            .get_resource::<ProfilerModulesView>()
            .and_then(|v| v.sampled_at)
            .map_or(0, |f| f.wrapping_add(1)),
    );
    let data = crate::profiler_source::read_source(world, u64::MAX, false, 0);
    let marks = current_history_marks(world, &data.history);
    let source = world
        .get_resource::<crate::profiler_source::ProfilerView>()
        .map_or("edit", |v| v.source().kind());
    Ok(json!({
        "source": source,
        "history": { "frames": data.history.len() },
        "marks": marks,
    }))
}

/// The modules, monitors, loads and marks agent methods (ADR-8141).
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.profiler_units",
                tool: "profiler_units",
                description: "Set or read how the editor Profiler panel's flame and timeline views show time: ms (percent false) or percent of the frame (percent true). Answers the source's top-level spans with their ms and share of the frame plus the time outside every span; the shares sum to 100.",
                params: &[ParamSchema {
                    name: "percent",
                    kind: "boolean",
                    required: false,
                    description: "true: percent of frame; false: ms; absent keeps the toggle.",
                }],
                result: "{ percent, frame_ms, shares: [{ name, ms, percent }], total_percent }",
                mutating: true,
                permission: Permission::EditScene,
            },
            profiler_units as Handler,
        ),
        (
            MethodSchema {
                name: "editor.profiler_modules",
                tool: "profiler_modules",
                description: "Show and read one subsystem module tab of the editor Profiler panel: audio (voices, streaming), physics (step time, bodies, contacts, islands, awake bodies), ui (nodes, layout time, draw batches) or rendering (GPU time, passes, draws, pipelines). Each metric comes from a counter the subsystem keeps (its source is listed) and is sampled once per repaint from the in-process source's world (edit, pie), or once a second from a process or remote source's profiler.counters answer; the answer names the source and has every metric's last, min, max and average over the history, the charted metric's values, and the inspected chart point (selected). counters_error is the refusal of a process build without profiler.counters.",
                params: &[
                    ParamSchema {
                        name: "module",
                        kind: "string",
                        required: true,
                        description: "audio, physics, ui or rendering.",
                    },
                    ParamSchema {
                        name: "metric",
                        kind: "string",
                        required: false,
                        description: "The metric key to chart (from metrics[].key); absent keeps the tab's.",
                    },
                    ParamSchema {
                        name: "sample",
                        kind: "integer",
                        required: false,
                        description: "Sample index (0..samples, oldest first) to inspect on the chart.",
                    },
                    ParamSchema {
                        name: "clear_sample",
                        kind: "boolean",
                        required: false,
                        description: "true clears the inspected chart point.",
                    },
                ],
                result: "{ module, source, counters_error, samples, metrics: [{ key, label, source, summary: { last, min, max, avg, count } | null }], chart: { metric, values, points }, selected: { index, metric, value, values } | null }",
                mutating: true,
                permission: Permission::EditScene,
            },
            profiler_modules as Handler,
        ),
        (
            MethodSchema {
                name: "editor.profiler_monitors",
                tool: "profiler_monitors",
                description: "Show and read the editor Profiler panel's Monitors tab: every named counter in the telemetry counter listing (the engine's built-in counters as core.*, the module metrics as <module>.<metric>, and a game's own counters from regia::telemetry::counters::counter) and the counters drawn on its chart with last, min, max and average, plus any inspected chart point (selected), all from the shown source: this process's listing for edit and pie, the profiler.counters answers of a process or remote source (read once a second; a counter added there is charted from the next answer). add puts a counter on the chart, remove takes it off (at most 8 shown). counters_error is the refusal of a process build without profiler.counters.",
                params: &[
                    ParamSchema {
                        name: "add",
                        kind: "string",
                        required: false,
                        description: "A counter name to chart.",
                    },
                    ParamSchema {
                        name: "remove",
                        kind: "string",
                        required: false,
                        description: "A counter name to take off the chart.",
                    },
                    ParamSchema {
                        name: "filter",
                        kind: "string",
                        required: false,
                        description: "Case-insensitive name filter of the counter list (empty: all).",
                    },
                    ParamSchema {
                        name: "sample",
                        kind: "integer",
                        required: false,
                        description: "Sample index (0..max_samples, oldest first) to inspect on the chart.",
                    },
                    ParamSchema {
                        name: "clear_sample",
                        kind: "boolean",
                        required: false,
                        description: "true clears the inspected chart point.",
                    },
                    ParamSchema {
                        name: "format",
                        kind: "string",
                        required: false,
                        description: "csv attaches the charted rows as CSV. Absent keeps the JSON answer. Any other value is profiler_bad_format.",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "With format csv: project-relative path ending in .csv. Absent writes captures/profiler/monitors.csv.",
                    },
                    ParamSchema {
                        name: "confirm",
                        kind: "boolean",
                        required: false,
                        description: "With format csv: write an export of more than 1000000 rows. Absent returns an estimate and does not write.",
                    },
                ],
                result: "{ source, counters: [name], dropped_names, shown: [{ name, summary: { last, min, max, avg, count } | null, samples, total }], selected: { index, samples, values: [{ name, value, frame, sample_index }] } | null, counters_error }",
                mutating: true,
                permission: Permission::EditScene,
            },
            profiler_monitors as Handler,
        ),
        (
            MethodSchema {
                name: "editor.profiler_loads",
                tool: "profiler_loads",
                description: "Show and read the editor Profiler panel's Loads tab: the editor asset server's per-asset load times (read, decode and upload ms), cooked bytes, source, live reference count and outcome, one row per asset (its newest load), sorted by a column. Each row also places the load on the load timeline (start and server finish, ms after the earliest start) and carries the upload time the renderer reported for the asset after the load (renderer_upload_ms, included in upload_ms) and when that upload ended. With timeline true the tab draws the timeline and rows are listed in start order.",
                params: &[
                    ParamSchema {
                        name: "sort",
                        kind: "string",
                        required: false,
                        description: "asset, kind, size, read, decode, upload, total or refs (default the tab's, initially total).",
                    },
                    ParamSchema {
                        name: "descending",
                        kind: "boolean",
                        required: false,
                        description: "Largest first (default true with sort, else the tab's).",
                    },
                    ParamSchema {
                        name: "limit",
                        kind: "integer",
                        required: false,
                        description: "Rows listed, 1-10000 (default 100); rows_total counts them all.",
                    },
                    ParamSchema {
                        name: "timeline",
                        kind: "boolean",
                        required: false,
                        description: "true: show the load timeline; false: show the table; absent keeps the tab's view.",
                    },
                ],
                result: "{ sort, descending, timeline, span_ms, recorded, dropped, uploads_applied, rows_total, rows: [{ id, path, kind, bytes, read_ms, decode_ms, upload_ms, total_ms, refs, source, ok, start_ms, end_ms, renderer_upload_ms, uploaded_at_ms }] }",
                mutating: true,
                permission: Permission::EditScene,
            },
            profiler_loads as Handler,
        ),
        (
            MethodSchema {
                name: "editor.profiler_marks",
                tool: "profiler_marks",
                description: "Read the marks the editor Profiler panel draws on its History graph (and, for the frames in a strip, on the thread timeline): trace marks, level loads and hitches, each at its history index with the label hovering shows, from the shown source: this process's marks for edit and pie, the marks a process or remote source answered profiler.counters with (mapped by its frame numbers) for the others.",
                params: &[],
                result: "{ source, history: { frames }, marks: [{ index, kind, label, frame }] }",
                mutating: false,
                permission: Permission::Read,
            },
            profiler_marks as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests;
