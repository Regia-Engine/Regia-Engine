// SPDX-License-Identifier: MIT-0
//! Per-frame timing tables and the summary.
//!
//! Two sources, both from the engine: `tracing` spans through the frame profiler, summed per name
//! over every thread, and ECS system times, summed per crate. A system's time includes the spans
//! inside it, so the two tables overlap and must not be added together.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use regia_app::prelude::*;
use regia_core::profiling::{system_name, take_system_times};
use serde_json::{Value, json};
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;

/// The ECS system that steps the physics world once per fixed tick.
const PHYSICS_STEP_SYSTEM: &str = "regia_physics::step::step_physics";

/// Trace-level spans timed anyway: the stages of a snapshot send and of the physics step. They run
/// once per tick or once per peer, so timing them costs little.
const TRACE_SPANS: &[&str] = &[
    "net_gather",
    "net_baselines",
    "net_relevance",
    "net_conns",
    "net_conns_walk",
    "net_shared",
    "net_shared_keys",
    "net_shared_encode",
    "net_conns_commit",
    "net_claim",
    "net_conn",
    "net_snapshot_full",
    "net_snapshot_delta",
    "net_priority",
    "net_pack",
    "net_encode",
    "net_commit",
    "net_entropy_encode",
    "net_sleep",
    "net_frames",
    "net_assign",
    "net_conn_removals",
    "net_despawns",
    "net_owner_resolve",
    "phys_v2.step",
    "phys_v2.drain",
    "phys_v2.sync_orphans",
    "phys_v2.query_index",
    "phys_v2.sensor_overlaps",
    "net_apply_state",
    "net_client_spawn_place",
    "net_client_despawns",
    "net_client_despawn_state",
    "net_client_despawn_map",
    "net_client_despawn_links",
    "net_client_despawn_lists",
    "net_client_despawn_world",
];

/// The spans the summary lists first: the per-tick systems, then the render CPU path.
pub const SPANS: &[&str] = &[
    "army_steer",
    "army_animate_parts",
    "step_physics",
    "sync_added_bodies",
    "sync_velocity_and_forces",
    "army_ai",
    "army_ai_spatial_build",
    "army_ai_nearest",
    "army_ai_query_batch",
    "army_ai_cone",
    "army_ai_cone_batch",
    "army_ai_line_of_fire",
    "army_ai_line_of_fire_batch",
    "physics_query_batch_ordered",
    "phys_v2.query_index",
    "army_ai_terrain",
    "army_fire",
    "lua_mods.tick",
    "army_orders",
    "army_sounds",
    "audio_drain",
    "audio_start_voice",
    "audio_sync",
    "army_effects",
    "apply_effect_requests",
    "tick_vfx_scene",
    "army_net_publish",
    "net_gather",
    "net_baselines",
    "net_relevance",
    "net_conns",
    "net_conns_walk",
    "net_shared",
    "net_shared_keys",
    "net_shared_encode",
    "net_conns_commit",
    "net_claim",
    "net_conn",
    "net_snapshot_full",
    "net_snapshot_delta",
    "net_priority",
    "net_pack",
    "net_encode",
    "net_commit",
    "net_entropy_encode",
    "net_sleep",
    "net_frames",
    "army_net_deliver",
    "army_churn_remove",
    "army_churn_despawn",
    "army_churn_spawn",
    "army_churn_ledger",
    "army_churn_client_apply",
    "sync_removed",
    "interpolate_transforms",
    "propagate_transforms",
    "army_rebuild_meshes",
    "draw_list_extract",
    "draw_list",
    "mesh_upload",
    "finish_segment",
    "submit",
    "det_wave",
    "det_job",
    "det_commit",
];

/// Stderr directives. A normal run stays at warn. `REGIA_LOG`, when set, is the same directive
/// list the engine log uses, so exit info lines are visible. A directive list that does not parse
/// falls back to warn.
fn stderr_filter(directives: Option<&str>) -> tracing_subscriber::EnvFilter {
    let text = directives
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("warn");
    tracing_subscriber::EnvFilter::builder()
        .parse(text)
        .unwrap_or_else(|_| {
            tracing_subscriber::EnvFilter::builder()
                .parse("warn")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("off"))
        })
}

/// Installs the process's `tracing` subscriber: the frame profiler plus a log on stderr.
///
/// The engine's own default filter drops debug spans, which carry most of the per-system timing,
/// so this must run before the app sets up logging. Returns false when another subscriber is
/// already in place; the span table then stays empty.
pub fn install_subscriber() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(|| {
        let spans = tracing_subscriber::filter::filter_fn(|meta| {
            // Of the ECS's own spans only the one per system: it feeds `take_system_times`.
            meta.is_span()
                && if meta.target().starts_with("bevy_") {
                    meta.name() == "system"
                } else {
                    *meta.level() <= tracing::Level::DEBUG || TRACE_SPANS.contains(&meta.name())
                }
        });
        let directives = std::env::var("REGIA_LOG").ok();
        let log = tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_filter(stderr_filter(directives.as_deref()));
        let subscriber = tracing_subscriber::registry()
            .with(regia::frame_profiler().with_filter(spans))
            .with(log);
        tracing::subscriber::set_global_default(subscriber).is_ok()
    })
}

/// One value per measured frame for each name. A name missing from a frame counts as 0 there.
#[derive(Debug, Default, Clone)]
struct Table(BTreeMap<String, Vec<f32>>);

impl Table {
    /// Adds `value` to `name` in frame `frame` (0-based).
    fn add(&mut self, frame: usize, name: &str, value: Duration) {
        if !self.0.contains_key(name) {
            self.0.insert(name.to_owned(), Vec::new());
        }
        if let Some(row) = self.0.get_mut(name) {
            row.resize(frame + 1, 0.0);
            row[frame] += value.as_secs_f32() * 1000.0;
        }
    }

    /// The summary of each name over `frames` frames.
    fn stats(&self, frames: usize) -> BTreeMap<&str, Stats> {
        self.0
            .iter()
            .map(|(name, row)| {
                let mut row = row.clone();
                row.resize(frames, 0.0);
                (name.as_str(), Stats::of(&row))
            })
            .collect()
    }
}

/// Percentiles of one series in milliseconds.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Stats {
    /// Median.
    pub p50: f32,
    /// 95th percentile.
    pub p95: f32,
    /// 99th percentile.
    pub p99: f32,
    /// Largest value.
    pub max: f32,
    /// Arithmetic mean.
    pub mean: f32,
}

impl Stats {
    /// Nearest-rank percentiles of `values`; all zero for an empty series.
    #[must_use]
    pub fn of(values: &[f32]) -> Self {
        let mut sorted = values.to_vec();
        sorted.sort_by(f32::total_cmp);
        let rank = |p: f32| {
            let index = (p * sorted.len() as f32).ceil() as usize;
            sorted.get(index.saturating_sub(1)).copied().unwrap_or(0.0)
        };
        Self {
            p50: rank(0.5),
            p95: rank(0.95),
            p99: rank(0.99),
            max: sorted.last().copied().unwrap_or(0.0),
            mean: sorted.iter().sum::<f32>() / sorted.len().max(1) as f32,
        }
    }

    fn json(self) -> Value {
        let round = |v: f32| (f64::from(v) * 1000.0).round() / 1000.0;
        json!({
            "p50": round(self.p50),
            "p95": round(self.p95),
            "p99": round(self.p99),
            "max": round(self.max),
            "mean": round(self.mean),
        })
    }
}

/// Collects the measured frames.
#[derive(Resource, Default)]
pub struct Recorder {
    frames: Vec<f32>,
    gpu: Vec<f32>,
    spans: Table,
    crates: Table,
    systems: Table,
    stages: Table,
    times: Vec<(u32, Duration, u32)>,
}

impl Recorder {
    /// Measured frames so far.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.frames.len()
    }

    /// Records one frame: its wall time and the spans that closed in it. `systems` also takes the
    /// ECS system times, which only one reader per process can have: the engine's telemetry reads
    /// them in a windowed app unless `REGIA_TELEMETRY=off`.
    pub fn record_frame(&mut self, frame: Duration, systems: bool) {
        let index = self.frames.len();
        self.frames.push(frame.as_secs_f32() * 1000.0);
        for (name, time) in regia::frame_profiler().last_frame() {
            self.spans.add(index, name, time);
        }
        if systems {
            let mut times = std::mem::take(&mut self.times);
            times.clear();
            take_system_times(&mut times);
            for &(slot, time, _) in &times {
                let Some(name) = system_name(slot) else {
                    continue;
                };
                let krate = name
                    .trim_start_matches(|c: char| !c.is_alphanumeric())
                    .split("::")
                    .next()
                    .unwrap_or(name);
                // The app crate's systems run whole schedules, so they contain the others.
                if krate != "regia_app" {
                    self.crates.add(index, krate, time);
                    self.systems.add(index, name, time);
                }
            }
            self.times = times;
        }
    }

    /// Records where the last physics step of the frame just recorded spent its time, one row per
    /// stage. The step reports these itself, so no span opens inside it.
    pub fn record_physics_stages(&mut self, times: &regia_physics::PhysicsStepTimes) {
        let Some(index) = self.frames.len().checked_sub(1) else {
            return;
        };
        for (name, ms) in [
            ("sync", times.sync_ms),
            ("broadphase", times.broadphase_ms),
            ("narrowphase", times.narrowphase_ms),
            ("solver", times.solver_ms),
            ("finalize", times.finalize_ms),
            ("events", times.events_ms),
            ("write_back", times.write_back_ms),
        ] {
            self.stages
                .add(index, name, Duration::from_secs_f64(ms.max(0.0) * 1.0e-3));
        }
    }

    /// One span's milliseconds per measured frame (0 where it did not run), or `None` when it
    /// never ran.
    #[must_use]
    pub fn span_row(&self, name: &str) -> Option<Vec<f32>> {
        let mut row = self.spans.0.get(name)?.clone();
        row.resize(self.frames(), 0.0);
        Some(row)
    }

    /// Records one GPU frame time in milliseconds.
    pub fn record_gpu(&mut self, ms: f32) {
        self.gpu.push(ms);
    }

    /// Forgets the timings that ran before the measurement.
    pub fn discard_pending(&mut self) {
        self.times.clear();
        take_system_times(&mut self.times);
        self.times.clear();
    }

    /// Wall time per frame.
    #[must_use]
    pub fn frame_stats(&self) -> Stats {
        Stats::of(&self.frames)
    }

    /// GPU time per frame, `None` without samples.
    #[must_use]
    pub fn gpu_stats(&self) -> Option<Stats> {
        (!self.gpu.is_empty()).then(|| Stats::of(&self.gpu))
    }

    /// Percentiles per span. A span with the name of a measured ECS system is left out: the system
    /// table has it, and a system that opens a span of its own name inside an instrumented function
    /// would count twice here.
    fn span_stats(&self) -> BTreeMap<&str, Stats> {
        let mut spans = self.spans.stats(self.frames());
        for name in self.systems.0.keys() {
            spans.remove(name.rsplit("::").next().unwrap_or(name));
        }
        spans
    }

    /// The timing part of the summary.
    #[must_use]
    pub fn json(&self) -> Value {
        let table = |stats: BTreeMap<&str, Stats>| -> Value {
            stats
                .into_iter()
                .map(|(name, stats)| (name.to_owned(), stats.json()))
                .collect::<serde_json::Map<_, _>>()
                .into()
        };
        json!({
            "frames": self.frames(),
            "frame_ms": self.frame_stats().json(),
            "gpu_ms": self.gpu_stats().map(Stats::json),
            "spans_ms": table(self.span_stats()),
            "crates_ms": table(self.crates.stats(self.frames())),
            "systems_ms": table(self.systems.stats(self.frames())),
            "physics_stages_ms": table(self.stages.stats(self.frames())),
        })
    }

    /// One CSV row per measured frame: the frame index, the physics step system's time and each
    /// step stage, in milliseconds. A deterministic run does the same work per frame on every run,
    /// so the per-frame minimum over several runs separates the step's own tail from host noise.
    #[must_use]
    pub fn physics_rows(&self) -> String {
        const STAGES: [&str; 7] = [
            "sync",
            "broadphase",
            "narrowphase",
            "solver",
            "finalize",
            "events",
            "write_back",
        ];
        let step = self.systems.0.get(PHYSICS_STEP_SYSTEM);
        let at =
            |row: Option<&Vec<f32>>, frame: usize| row.and_then(|r| r.get(frame)).copied().unwrap_or(0.0);
        let mut out = format!("frame,step_physics,{}\n", STAGES.join(","));
        for frame in 0..self.frames() {
            out += &format!("{frame},{:.4}", at(step, frame));
            for stage in STAGES {
                out += &format!(",{:.4}", at(self.stages.0.get(stage), frame));
            }
            out.push('\n');
        }
        out
    }

    /// One CSV row per measured frame: the frame index, the `army_ai` span and its stage spans,
    /// in milliseconds. A deterministic run does the same work per frame on every run, so the
    /// per-frame minimum over several runs separates the targeting tail from host noise.
    #[must_use]
    pub fn ai_rows(&self) -> String {
        const COLS: [(&str, &str); 7] = [
            ("army_ai", "army_ai"),
            ("spatial_build", "army_ai_spatial_build"),
            ("nearest", "army_ai_nearest"),
            ("cone", "army_ai_cone"),
            ("line_of_fire", "army_ai_line_of_fire"),
            ("query_index", "phys_v2.query_index"),
            ("terrain", "army_ai_terrain"),
        ];
        let at = |span: &str, frame: usize| {
            self.spans
                .0
                .get(span)
                .and_then(|r| r.get(frame))
                .copied()
                .unwrap_or(0.0)
        };
        let header: Vec<&str> = COLS.iter().map(|(label, _)| *label).collect();
        let mut out = format!("frame,{}\n", header.join(","));
        for frame in 0..self.frames() {
            out += &format!("{frame}");
            for &(_, span) in &COLS {
                out += &format!(",{:.4}", at(span, frame));
            }
            out.push('\n');
        }
        out
    }

    /// The tables as text: listed spans, then crates, then the 25 slowest systems.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        let mut section = |title: &str, rows: Vec<(&str, Stats)>| {
            if rows.is_empty() {
                return;
            }
            out += &format!("\n{title:<58} {:>8} {:>8}\n", "p50 ms", "p95 ms");
            for (name, stats) in rows {
                out += &format!("  {name:<56} {:>8.3} {:>8.3}\n", stats.p50, stats.p95);
            }
        };
        let by_p50 = |table: &BTreeMap<&str, Stats>| {
            let mut rows: Vec<(String, Stats)> = table.iter().map(|(n, s)| ((*n).to_owned(), *s)).collect();
            rows.sort_by(|a, b| b.1.p50.total_cmp(&a.1.p50));
            rows
        };
        let spans = self.span_stats();
        section(
            "span (summed over threads)",
            SPANS
                .iter()
                .filter_map(|n| spans.get(n).map(|s| (*n, *s)))
                .collect(),
        );
        let crates = by_p50(&self.crates.stats(self.frames()));
        section(
            "ECS systems by crate",
            crates.iter().map(|(n, s)| (n.as_str(), *s)).collect(),
        );
        let systems = by_p50(&self.systems.stats(self.frames()));
        section(
            "slowest ECS systems",
            systems.iter().take(25).map(|(n, s)| (n.as_str(), *s)).collect(),
        );
        let stages = self.stages.stats(self.frames());
        section(
            "physics step stages",
            stages.iter().map(|(n, s)| (*n, *s)).collect(),
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let values: Vec<f32> = (1..=100).rev().map(|v| v as f32).collect();
        let stats = Stats::of(&values);
        assert_eq!(
            (stats.p50, stats.p95, stats.p99, stats.max),
            (50.0, 95.0, 99.0, 100.0)
        );
        assert!((stats.mean - 50.5).abs() < 1e-3);
        assert_eq!(Stats::of(&[]), Stats::default());
    }

    #[test]
    fn a_span_named_like_a_measured_system_is_left_out() {
        let mut recorder = Recorder::default();
        recorder.frames.push(1.0);
        recorder.spans.add(0, "step", Duration::from_millis(4));
        recorder.spans.add(0, "other", Duration::from_millis(1));
        recorder
            .systems
            .add(0, "some_crate::sim::step", Duration::from_millis(2));
        let spans: Vec<&str> = recorder.span_stats().into_keys().collect();
        assert_eq!(spans, ["other"]);
    }

    #[test]
    fn physics_stages_land_in_the_last_recorded_frame() {
        let mut recorder = Recorder::default();
        let times = regia_physics::PhysicsStepTimes {
            broadphase_ms: 0.25,
            solver_ms: 0.5,
            ..regia_physics::PhysicsStepTimes::default()
        };
        recorder.record_physics_stages(&times);
        assert!(recorder.stages.0.is_empty(), "no frame yet, nothing recorded");
        recorder.frames.extend([1.0, 1.0]);
        recorder.record_physics_stages(&times);
        let stages = recorder.stages.stats(recorder.frames());
        assert_eq!(stages.len(), 7);
        assert_eq!(stages["broadphase"].p50, 0.0, "the first frame has no step");
        assert!((stages["broadphase"].max - 0.25).abs() < 1.0e-4);
        assert!((stages["solver"].max - 0.5).abs() < 1.0e-4);
        assert_eq!(stages["sync"].max, 0.0);
        let json = recorder.json();
        assert_eq!(json["physics_stages_ms"]["solver"]["max"], 0.5);
    }

    #[test]
    fn physics_rows_hold_one_line_per_frame() {
        let mut recorder = Recorder::default();
        recorder.frames.extend([1.0, 1.0]);
        recorder
            .systems
            .add(1, PHYSICS_STEP_SYSTEM, Duration::from_micros(900));
        recorder.record_physics_stages(&regia_physics::PhysicsStepTimes {
            narrowphase_ms: 0.5,
            ..regia_physics::PhysicsStepTimes::default()
        });
        let rows = recorder.physics_rows();
        let lines: Vec<&str> = rows.lines().collect();
        assert_eq!(lines.len(), 3, "a header and one row per frame");
        assert_eq!(
            lines[0],
            "frame,step_physics,sync,broadphase,narrowphase,solver,finalize,events,write_back"
        );
        assert_eq!(
            lines[1],
            "0,0.0000,0.0000,0.0000,0.0000,0.0000,0.0000,0.0000,0.0000"
        );
        assert_eq!(
            lines[2],
            "1,0.9000,0.0000,0.0000,0.5000,0.0000,0.0000,0.0000,0.0000"
        );
    }

    #[test]
    fn ai_rows_hold_one_line_per_frame() {
        let mut recorder = Recorder::default();
        recorder.frames.extend([1.0, 1.0]);
        recorder.spans.add(1, "army_ai", Duration::from_micros(750));
        recorder.spans.add(1, "army_ai_cone", Duration::from_micros(250));
        recorder
            .spans
            .add(1, "army_ai_line_of_fire", Duration::from_micros(400));
        let rows = recorder.ai_rows();
        let lines: Vec<&str> = rows.lines().collect();
        assert_eq!(lines.len(), 3, "a header and one row per frame");
        assert_eq!(
            lines[0],
            "frame,army_ai,spatial_build,nearest,cone,line_of_fire,query_index,terrain"
        );
        assert_eq!(lines[1], "0,0.0000,0.0000,0.0000,0.0000,0.0000,0.0000,0.0000");
        assert_eq!(lines[2], "1,0.7500,0.0000,0.0000,0.2500,0.4000,0.0000,0.0000");
    }

    #[test]
    fn a_name_missing_from_a_frame_counts_as_zero() {
        let mut table = Table::default();
        table.add(3, "late", Duration::from_millis(8));
        table.add(3, "late", Duration::from_millis(2));
        let stats = table.stats(10)["late"];
        assert_eq!((stats.p50, stats.max, stats.mean), (0.0, 10.0, 1.0));
    }

    #[test]
    fn stderr_filter_stays_at_warn_unless_regia_log_parses() {
        let warn = stderr_filter(None);
        assert_eq!(
            warn.max_level_hint(),
            Some(tracing_subscriber::filter::LevelFilter::WARN)
        );
        let info = stderr_filter(Some("info,regia_platform=info,regia_render=info"));
        assert_eq!(
            info.max_level_hint(),
            Some(tracing_subscriber::filter::LevelFilter::INFO)
        );
        let empty = stderr_filter(Some("   "));
        assert_eq!(
            empty.max_level_hint(),
            Some(tracing_subscriber::filter::LevelFilter::WARN)
        );
        // `EnvFilter` treats bare text as a target name at TRACE; an unclosed span bracket is
        // rejected by its parser.
        let bad = stderr_filter(Some("info,["));
        assert_eq!(
            bad.max_level_hint(),
            Some(tracing_subscriber::filter::LevelFilter::WARN)
        );
    }
}
