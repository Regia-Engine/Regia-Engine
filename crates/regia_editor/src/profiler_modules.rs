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
        switch_history(&mut view, source);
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
    /// Last, min, max and average (`None` before a finite sample).
    pub summary: Option<Summary>,
    /// Samples ever reported.
    pub total: u64,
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

fn chart(ui: &mut egui::Ui, name: &str, series: &[(egui::Color32, Vec<Option<f64>>)]) -> egui::Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let width = ui.available_width().max(100.0);
    let (area, response) = ui.allocate_exact_size(egui::vec2(width, CHART_HEIGHT), egui::Sense::hover());
    crate::canvas_keys::name_canvas(ui.ctx(), response.id, name);
    let painter = ui.painter_at(area);
    painter.rect_filled(area, 0.0, tokens.well);
    for (color, values) in series {
        let points: Vec<egui::Pos2> = chart_points(values, area.width(), area.height())
            .into_iter()
            .map(|[x, y]| area.min + egui::vec2(x, y))
            .collect();
        painter.add(egui::Shape::line(points, egui::Stroke::new(1.5, *color)));
    }
    response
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
    let source = world
        .get_resource::<crate::profiler_source::ProfilerView>()
        .map_or("edit", |v| v.source().kind());
    let tokens = crate::theme::ui_tokens(ui.ctx());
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
    let history = &view.history[module.index()];
    let values: Vec<Option<f64>> = history.iter().map(|s| s.get(picked).copied().flatten()).collect();
    if values.iter().all(Option::is_none) {
        ui.weak(tr!(
            "ed-profiler-modules-no-counters-in-this-world",
            "No { $label } counters in this world yet ({ $source }).",
            label = module.label(),
            source = metrics[picked].source
        ));
    }
    chart(
        ui,
        &format!("{} chart: {}", module.label(), metrics[picked].label),
        &[(tokens.signal, values)],
    );
    let summaries = metric_summaries(history, metrics.len());
    egui::Grid::new(("profiler_module", module.key()))
        .striped(true)
        .show(ui, |ui| {
            for h in ["metric", "last", "min", "max", "avg"] {
                ui.strong(h);
            }
            ui.end_row();
            for (m, s) in metrics.iter().zip(summaries) {
                let _ = ui.label(m.label).on_hover_text(m.source);
                summary_cells(ui, s);
                ui.end_row();
            }
        });
}

/// Draws the Monitors tab: the filtered counter list (Space or a click toggles a counter onto the
/// chart), the chart of the shown counters and their table.
pub fn monitors_tab(ui: &mut egui::Ui, world: &mut World) {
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
    let rows = listing.rows;
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-profiler-modules-filter-counters", "Filter counters"));
        let _ = ui
            .add(egui::TextEdit::singleline(&mut view.monitor_filter).desired_width(160.0))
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
    let series: Vec<(egui::Color32, Vec<Option<f64>>)> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            (
                tokens.data_kinds[i % tokens.data_kinds.len()],
                r.values.iter().copied().map(Some).collect(),
            )
        })
        .collect();
    chart(ui, &format!("Monitors chart, {} counters", rows.len()), &series);
    egui::Grid::new("profiler_monitors").striped(true).show(ui, |ui| {
        for h in ["counter", "last", "min", "max", "avg"] {
            ui.strong(h);
        }
        ui.end_row();
        for (i, row) in rows.iter().enumerate() {
            let color = tokens.data_kinds[i % tokens.data_kinds.len()];
            let _ = ui
                .colored_label(color, &row.name)
                .on_hover_text(monitor_text(row));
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
pub fn mark_list(ui: &mut egui::Ui, world: &mut World, marks: &[HistoryMark]) {
    if marks.is_empty() {
        return;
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
    let _ = crate::canvas_keys::list_rows(
        ui,
        "profiler-history-marks",
        &mut view.mark_keys,
        marks.len(),
        crate::canvas_keys::LIST_HEIGHT.min(120.0),
        current,
        &name,
    );
}

// ---------------------------------------------------------------------------------------------
// Agent methods

fn refused(code: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/profiler.md")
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

/// `editor.profiler_modules { module, metric? }`.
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
    // An agent read samples once more, so a call right after a change sees it.
    let frame = world
        .get_resource::<ProfilerModulesView>()
        .and_then(|v| v.sampled_at)
        .map_or(0, |f| f.wrapping_add(1));
    collect(world, frame);
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    view.tab = Some(ExtraTab::Module(module));
    if let Some(i) = picked {
        view.chart_metric[module.index()] = i;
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
    }))
}

/// `editor.profiler_monitors { add?, remove?, filter? }`.
fn profiler_monitors(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    collect(
        world,
        world
            .get_resource::<ProfilerModulesView>()
            .and_then(|v| v.sampled_at)
            .map_or(0, |f| f.wrapping_add(1)),
    );
    let listing = monitor_source(world);
    let mut view = world.get_resource_or_insert_with(ProfilerModulesView::default);
    view.tab = Some(ExtraTab::Monitors);
    for (key, add) in [("add", true), ("remove", false)] {
        let Some(v) = params.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        let name = v
            .as_str()
            .ok_or_else(|| refused("profiler_bad_counter", format!("`{key}` must be a counter name")))?;
        if add && !listing.names.iter().any(|n| n == name) {
            return Err(refused(
                "profiler_unknown_counter",
                format!(
                    "no counter `{name}` has reported to the {} source (see `counters` of an answer)",
                    listing.source
                ),
            ));
        }
        let shown = view.monitors.iter().any(|n| n == name);
        if shown != add {
            toggle_monitor(&mut view, name);
        }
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
    // An add or remove changes the rows: a local source reads them again now; a process source
    // charts the new set from its next `profiler.counters` answer.
    let rows = if is_local(listing.source) {
        monitor_rows(&view.monitors)
    } else {
        listing
            .rows
            .iter()
            .filter(|r| view.monitors.contains(&r.name))
            .cloned()
            .collect()
    };
    let shown: Vec<Value> = rows
        .into_iter()
        .map(|r| json!({ "name": r.name, "summary": summary_json(r.summary), "samples": r.values.len(), "total": r.total }))
        .collect();
    Ok(json!({
        "source": listing.source,
        "counters": names,
        "dropped_names": listing.dropped_names,
        "shown": shown,
        "counters_error": listing.error,
    }))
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
                description: "Show and read one subsystem module tab of the editor Profiler panel: audio (voices, streaming), physics (step time, bodies, contacts, islands, awake bodies), ui (nodes, layout time, draw batches) or rendering (GPU time, passes, draws, pipelines). Each metric comes from a counter the subsystem keeps (its source is listed) and is sampled once per repaint from the in-process source's world (edit, pie), or once a second from a process or remote source's profiler.counters answer; the answer names the source and has every metric's last, min, max and average over the history and the charted metric's values. counters_error is the refusal of a process build without profiler.counters.",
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
                ],
                result: "{ module, source, counters_error, samples, metrics: [{ key, label, source, summary: { last, min, max, avg, count } | null }], chart: { metric, values, points } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            profiler_modules as Handler,
        ),
        (
            MethodSchema {
                name: "editor.profiler_monitors",
                tool: "profiler_monitors",
                description: "Show and read the editor Profiler panel's Monitors tab: every named counter in the telemetry counter listing (the engine's built-in counters as core.*, the module metrics as <module>.<metric>, and a game's own counters from regia::telemetry::counters::counter) and the counters drawn on its chart with last, min, max and average, all from the shown source: this process's listing for edit and pie, the profiler.counters answers of a process or remote source (read once a second; a counter added there is charted from the next answer). add puts a counter on the chart, remove takes it off (at most 8 shown). counters_error is the refusal of a process build without profiler.counters.",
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
                ],
                result: "{ source, counters: [name], dropped_names, shown: [{ name, summary: { last, min, max, avg, count } | null, samples, total }], counters_error }",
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
