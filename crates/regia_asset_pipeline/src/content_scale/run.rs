// SPDX-License-Identifier: MPL-2.0
//! Runners: one workload size to one [`ScaleRow`], with cancellation and progress (CT-32).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use regia_asset::registry::AssetRegistry;
use regia_core::log::session::{AsyncWriterBounds, PeerLog, SessionOptions};
use regia_terrain::overview::{OverviewSettings, bake_overview};
use regia_terrain::source::{ImportLimits, TerrainSource};

use super::generate;
use super::{HostInfo, RowStatus, ScaleCounters, ScaleLimits, ScaleReport, ScaleRow, Workload};
use crate::chunks::{ChunkRules, assign_counted};
use crate::content_lint::ContentBudget;
use crate::gltf_lint::{CoincidenceMode, GltfLintSettings, lint_gltf_bounded};
use crate::source_lint_cache::{self, ScanRequest};

/// Shared cancellation flag and progress counters of one run. Clones share state, so an agent
/// job keeps one and the worker another.
#[derive(Clone, Debug, Default)]
pub struct ScaleControl {
    cancel: Arc<AtomicBool>,
    units_done: Arc<AtomicU64>,
    units_total: Arc<AtomicU64>,
    checks: Arc<AtomicU64>,
}

impl ScaleControl {
    /// Asks the run to stop at its next poll.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// Polls the flag; every call is counted.
    pub fn cancelled(&self) -> bool {
        self.checks.fetch_add(1, Ordering::Relaxed);
        self.cancel.load(Ordering::SeqCst)
    }

    /// `(done, total)` plan units: one unit is one row.
    pub fn progress(&self) -> (u64, u64) {
        (
            self.units_done.load(Ordering::SeqCst),
            self.units_total.load(Ordering::SeqCst),
        )
    }

    /// Cancellation polls so far.
    pub fn checks(&self) -> u64 {
        self.checks.load(Ordering::Relaxed)
    }
}

/// Rows to run, in order, with the limits applied to each.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScalePlan {
    /// `(workload, size)` pairs.
    pub rows: Vec<(Workload, u64)>,
    /// Limits applied to every row.
    pub limits: ScaleLimits,
}

impl ScalePlan {
    /// Every workload at the given tier (0, 1 or 2; larger is clamped).
    pub fn tier(tier: usize) -> Self {
        Self {
            rows: Workload::ALL
                .into_iter()
                .map(|w| (w, w.tiers()[tier.min(2)]))
                .collect(),
            limits: ScaleLimits::default(),
        }
    }
}

fn cancelled_row(workload: Workload, size: u64) -> ScaleRow {
    ScaleRow {
        status: RowStatus::Cancelled,
        code: Some("content_scale_cancelled".into()),
        detail: "stopped before this row".into(),
        ..ScaleRow::complete(workload, size, ScaleCounters::default())
    }
}

/// Runs a plan in order under `scratch` (each row uses its own subdirectory). Before every row the
/// control is polled; after a cancellation the remaining rows are `cancelled`. A package-stream row
/// is `unverified` here: package hygiene lives in `regia_cli` and its sample measures it.
pub fn run_plan(plan: &ScalePlan, control: &ScaleControl, scratch: &Path, device: &str) -> ScaleReport {
    run_plan_with(plan, control, scratch, device, &mut |_, _| {})
}

/// [`run_plan`] that calls `on_row(index, row)` after each finished row, before the next poll
/// (progress publication; a test may cancel there to stop at an exact row boundary).
pub fn run_plan_with(
    plan: &ScalePlan,
    control: &ScaleControl,
    scratch: &Path,
    device: &str,
    on_row: &mut dyn FnMut(usize, &ScaleRow),
) -> ScaleReport {
    let _span =
        tracing::info_span!(target: "regia_asset_pipeline", "content_scale_plan", rows = plan.rows.len())
            .entered();
    control
        .units_total
        .store(plan.rows.len() as u64, Ordering::SeqCst);
    let mut rows = Vec::with_capacity(plan.rows.len());
    for (index, &(workload, size)) in plan.rows.iter().enumerate() {
        if control.cancelled() {
            rows.push(cancelled_row(workload, size));
            continue;
        }
        let dir = scratch.join(format!("{index:02}-{}-{size}", workload.id()));
        let mut row = run_row(workload, size, control, &dir);
        row.apply_limits(&plan.limits);
        control.units_done.fetch_add(1, Ordering::SeqCst);
        on_row(index, &row);
        rows.push(row);
    }
    ScaleReport::new(HostInfo::current(device), rows)
}

/// Runs one workload size (no configured limits applied yet; see [`ScaleRow::apply_limits`]).
pub fn run_row(workload: Workload, size: u64, control: &ScaleControl, dir: &Path) -> ScaleRow {
    match workload {
        Workload::Geometry => run_geometry(size, &GltfLintSettings::default(), control, dir),
        Workload::Closure => run_closure(size),
        Workload::Terrain => run_terrain(size, ImportLimits::default(), control),
        Workload::Log => run_log(size, AsyncWriterBounds::default(), dir),
        Workload::WarmLint => run_warm_lint(size, control, dir),
        Workload::PackageStream => ScaleRow::not_run(
            workload,
            size,
            RowStatus::Unverified,
            super::command_for(workload, size, "dev"),
        ),
    }
}

fn io_failed(workload: Workload, size: u64, error: &std::io::Error) -> ScaleRow {
    ScaleRow::failed(
        workload,
        size,
        "content_scale_io",
        error.to_string(),
        ScaleCounters::default(),
    )
}

/// Robust glTF lint of [`generate::geometry_glb`]`(size, size / 1000 + 1, false)`. `work` is the
/// candidate pairs examined; the bound is four per triangle, far under the `n (n - 1) / 2` of an
/// all-pairs search. `findings` must equal the planted coincident pairs.
pub fn run_geometry(size: u64, base: &GltfLintSettings, control: &ScaleControl, dir: &Path) -> ScaleRow {
    let _span = tracing::info_span!(target: "regia_asset_pipeline", "content_scale_geometry", size).entered();
    let planted = size / 1000 + 1;
    let bytes = generate::geometry_glb(size, planted, false);
    let path = dir.join("scale.glb");
    if let Err(e) = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&path, &bytes)) {
        return io_failed(Workload::Geometry, size, &e);
    }
    let settings = GltfLintSettings {
        mode: CoincidenceMode::Robust,
        ..base.clone()
    };
    let cancelled = || control.cancelled();
    let mut budget = ContentBudget::new(settings.input_limits.clone(), &cancelled);
    let result = lint_gltf_bounded(&path, &settings, &mut budget);
    let usage = budget.usage().clone();
    let _ = std::fs::remove_file(&path);
    let mut counters = ScaleCounters {
        elements: size + planted,
        work_kind: "candidate_pairs".into(),
        work_bound: 4 * (size + planted),
        reads: 1,
        read_bytes: usage.encoded_bytes + usage.external_bytes,
        decodes: 1,
        decoded_bytes: usage.decoded_bytes,
        peak_charged_bytes: usage.buffer_bytes_allocated,
        charged_limit_bytes: settings.input_limits.max_decoded_bytes,
        ..ScaleCounters::default()
    };
    match result {
        Ok(report) => {
            counters.work = report.robust_work.candidate_pairs;
            counters.findings = report.robust_coincidences.len() as u64;
            counters.cancel_checks = control.checks();
            ScaleRow::complete(Workload::Geometry, size, counters)
        }
        Err(e) => {
            let code = e.code();
            ScaleRow {
                status: if code.ends_with("cancelled") {
                    RowStatus::Cancelled
                } else {
                    RowStatus::Failed
                },
                code: Some(code.to_owned()),
                detail: e.to_string(),
                ..ScaleRow::complete(Workload::Geometry, size, counters)
            }
        }
    }
}

/// Closure chunk assignment over [`generate::closure_registry`]`(size)`. `work` is the assets the
/// walks expanded; the bound is one expansion per asset per walk (an unmarked walk revisits).
pub fn run_closure(size: u64) -> ScaleRow {
    let _span = tracing::info_span!(target: "regia_asset_pipeline", "content_scale_closure", size).entered();
    let registry = AssetRegistry::from_entries(generate::closure_registry(size));
    let rules = match ChunkRules::from_manifest_toml(generate::CLOSURE_RULES) {
        Ok(rules) => rules,
        Err(e) => {
            return ScaleRow::failed(
                Workload::Closure,
                size,
                e.reason(),
                e.to_string(),
                ScaleCounters::default(),
            );
        }
    };
    match assign_counted(&registry, &rules, &[]) {
        Ok((assignment, work)) => {
            let counters = ScaleCounters {
                elements: size,
                work: work.expanded,
                work_kind: "closure_expansions".into(),
                work_bound: work.walks * size,
                edges: work.edges,
                edge_bound: work.walks * generate::closure_edges(size),
                findings: assignment.chunk_of.len() as u64,
                ..ScaleCounters::default()
            };
            ScaleRow::complete(Workload::Closure, size, counters)
        }
        Err(e) => ScaleRow::failed(
            Workload::Closure,
            size,
            e.reason(),
            e.to_string(),
            ScaleCounters::default(),
        ),
    }
}

/// Terrain JSON import of about `size` samples plus a 512 x 512 overview bake. `work` is the
/// samples charged; the charged bytes are the retained sample storage, bounded by exactly the
/// source's samples (no second full copy). The observer polls cancellation.
pub fn run_terrain(size: u64, limits: ImportLimits, control: &ScaleControl) -> ScaleRow {
    let _span = tracing::info_span!(target: "regia_asset_pipeline", "content_scale_terrain", size).entered();
    let side = generate::terrain_side(size);
    let samples = u64::from(side) * u64::from(side);
    let json = generate::terrain_json(side);
    let mut peak = regia_terrain::source::JsonImportProgress::default();
    let mut polls = 0_u64;
    let mut max_between = 0_u64;
    let mut last_charged = 0_u64;
    let result = TerrainSource::from_json_with_observer(&json, limits, |p| {
        peak.samples_charged = peak.samples_charged.max(p.samples_charged);
        peak.samples_stored = peak.samples_stored.max(p.samples_stored);
        peak.sample_capacity = peak.sample_capacity.max(p.sample_capacity);
        max_between = max_between.max((p.samples_charged as u64).saturating_sub(last_charged));
        last_charged = p.samples_charged as u64;
        polls += 1;
        if control.cancelled() {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    });
    let mut counters = ScaleCounters {
        elements: samples,
        work: peak.samples_charged as u64,
        work_kind: "samples_charged".into(),
        work_bound: samples,
        reads: 1,
        read_bytes: json.len() as u64,
        decodes: 1,
        decoded_bytes: peak.samples_stored as u64 * 2,
        peak_charged_bytes: peak.sample_capacity as u64 * 2,
        charged_limit_bytes: samples * 2,
        cancel_checks: polls,
        max_units_between_checks: max_between,
        ..ScaleCounters::default()
    };
    let source = match result {
        Ok(source) => source,
        Err(e) => {
            let code = e.code();
            return ScaleRow {
                status: if code == "height_source_cancelled" {
                    RowStatus::Cancelled
                } else {
                    RowStatus::Failed
                },
                code: Some(code.to_owned()),
                detail: e.to_string(),
                ..ScaleRow::complete(Workload::Terrain, size, counters)
            };
        }
    };
    let settings = OverviewSettings {
        size: [512, 512],
        ..Default::default()
    };
    match bake_overview(&source, &settings) {
        Ok(image) => {
            let [w, h] = image.dimensions();
            counters.findings = u64::from(w) * u64::from(h);
            ScaleRow::complete(Workload::Terrain, size, counters)
        }
        Err(e) => ScaleRow::failed(Workload::Terrain, size, e.code(), e.to_string(), counters),
    }
}

/// Two peer logs of `size / 2` lines each through the bounded asynchronous writer. `work` is the
/// lines offered; the charged bytes are the largest queued payload seen after any enqueue, bounded
/// by `bounds.max_queued_bytes`; `dropped` counts lines the full queue refused (never silently).
pub fn run_log(size: u64, bounds: AsyncWriterBounds, dir: &Path) -> ScaleRow {
    let _span = tracing::info_span!(target: "regia_asset_pipeline", "content_scale_log", size).entered();
    let options = SessionOptions::default().with_async_writer(bounds);
    if let Err(e) = std::fs::create_dir_all(dir) {
        return io_failed(Workload::Log, size, &e);
    }
    let peers = match (
        PeerLog::create(dir, "scale-session", 1, options),
        PeerLog::create(dir, "scale-session", 2, options),
    ) {
        (Ok(a), Ok(b)) => [a, b],
        (Err(e), _) | (_, Err(e)) => return io_failed(Workload::Log, size, &e),
    };
    // A session writes records of its own (a header); count only this run's lines.
    let mut baseline = 0_u64;
    for peer in &peers {
        // A file-backed writer cannot stall, and the burst can leave the queue full: drain it all.
        if let Err(e) = peer.flush_bounded(usize::MAX) {
            return io_failed(Workload::Log, size, &e);
        }
        baseline += peer.diagnostics().written_records;
    }
    let mut peak_records = 0_u64;
    let mut peak_bytes = 0_u64;
    for i in 0..size {
        let peer = &peers[(i % 2) as usize];
        let line = generate::log_line((i % 2) as u32 + 1, i);
        if let Err(e) = peer.line(tracing::Level::INFO, "scale", format_args!("{line}")) {
            return io_failed(Workload::Log, size, &e);
        }
        let d = peer.diagnostics();
        peak_records = peak_records.max(d.queued_records);
        peak_bytes = peak_bytes.max(d.queued_bytes);
    }
    let mut written = 0_u64;
    let mut dropped = 0_u64;
    let mut written_bytes = 0_u64;
    let mut incomplete = false;
    for peer in &peers {
        // A file-backed writer cannot stall, and the burst can leave the queue full: drain it all.
        if let Err(e) = peer.flush_bounded(usize::MAX) {
            return io_failed(Workload::Log, size, &e);
        }
        let d = peer.diagnostics();
        written += d.written_records;
        written_bytes += d.written_bytes;
        dropped += d.dropped_lines;
        incomplete |= d.incomplete;
    }
    let written = written.saturating_sub(baseline);
    let max_records = bounds.max_records.max(1) as u64;
    let counters = ScaleCounters {
        elements: size,
        work: written + dropped,
        work_kind: "lines_accounted".into(),
        work_bound: size,
        reads: 0,
        read_bytes: written_bytes,
        peak_charged_bytes: peak_bytes,
        charged_limit_bytes: bounds.max_queued_bytes.max(1) as u64,
        dropped,
        findings: peak_records,
        max_units_between_checks: max_records,
        ..ScaleCounters::default()
    };
    if incomplete {
        return ScaleRow::failed(
            Workload::Log,
            size,
            "content_scale_log_incomplete",
            "a checkpoint was lost or a write failed".into(),
            counters,
        );
    }
    if written + dropped != size || peak_records > max_records {
        return ScaleRow {
            status: RowStatus::Incomplete,
            code: Some("content_scale_limit".into()),
            detail: format!(
                "lines offered {size}, written {written}, dropped {dropped}; peak queued records {peak_records} (bound {max_records})"
            ),
            ..ScaleRow::complete(Workload::Log, size, counters)
        };
    }
    ScaleRow::complete(Workload::Log, size, counters)
}

/// A cold then a warm source-lint scan of `size` unchanged generated sources under `dir`. The row
/// carries the warm scan's counters: `decodes` must be zero, `cache_hits` at least one.
pub fn run_warm_lint(size: u64, control: &ScaleControl, dir: &Path) -> ScaleRow {
    let _span =
        tracing::info_span!(target: "regia_asset_pipeline", "content_scale_warm_lint", size).entered();
    if let Err(e) = generate::write_lint_sources(dir, size) {
        return io_failed(Workload::WarmLint, size, &e);
    }
    let request = ScanRequest {
        project: dir.to_path_buf(),
        target: "default".into(),
        paths: Vec::new(),
        changed: None,
        strict: false,
        fix: false,
        cancel_file: None,
        report_path: None,
        material_profile: None,
        skip_staging: false,
        record_limits: false,
    };
    let cold = match source_lint_cache::scan(&request) {
        Ok(outcome) => outcome,
        Err(e) => {
            return ScaleRow::failed(
                Workload::WarmLint,
                size,
                e.code(),
                e.to_string(),
                ScaleCounters::default(),
            );
        }
    };
    if control.cancelled() {
        return cancelled_row(Workload::WarmLint, size);
    }
    let warm = match source_lint_cache::scan(&request) {
        Ok(outcome) => outcome,
        Err(e) => {
            return ScaleRow::failed(
                Workload::WarmLint,
                size,
                e.code(),
                e.to_string(),
                ScaleCounters::default(),
            );
        }
    };
    let counters = ScaleCounters {
        elements: size,
        work: warm.counters.source_parses,
        work_kind: "warm_source_parses".into(),
        work_bound: 0,
        reads: cold.counters.source_parses,
        decodes: warm.counters.source_parses,
        decoded_bytes: warm.counters.decoded_bytes,
        cache_hits: warm.counters.cache_hits,
        findings: warm.report.findings.len() as u64,
        cancel_checks: control.checks(),
        ..ScaleCounters::default()
    };
    ScaleRow::complete(Workload::WarmLint, size, counters)
}
