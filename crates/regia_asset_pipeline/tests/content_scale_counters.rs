// SPDX-License-Identifier: MPL-2.0
//! CT-32 acceptance: deterministic work counters of the content scale proof (ADR-8684).
//!
//! Every assertion here is on a counter, never on time: all-pairs geometry work, repeated closure
//! visits, retained terrain samples, queued log records and warm-run decodes. Timing is the release
//! sample's output (`cargo run --release -p regia_cli --example content_scale`).

use regia_asset::registry::AssetRegistry;
use regia_asset_pipeline::chunks::{ChunkRules, assign, assign_counted};
use regia_asset_pipeline::content_scale::{
    self, CellStatus, HostInfo, Measurement, RowStatus, ScaleControl, ScaleLimits, ScalePlan, ScaleReport,
    ScaleRow, Workload, generate,
};
use regia_asset_pipeline::gltf_lint::{CoincidenceMode, GltfLintSettings, RobustGeometrySettings, lint_gltf};
use regia_core::log::session::AsyncWriterBounds;
use regia_terrain::source::ImportLimits;
use regia_test_utils::unique_temp_dir;

fn complete(row: &ScaleRow) {
    assert_eq!(
        row.status,
        RowStatus::Complete,
        "{:?}: {} {:?}",
        row.workload,
        row.detail,
        row.code
    );
}

/// A spatial search examines about one candidate per triangle; an all-pairs one examines
/// n (n - 1) / 2. The planted pairs are all found, and doubling the mesh at most doubles the work.
#[test]
fn geometry_candidate_pairs_stay_linear_not_all_pairs() {
    let dir = unique_temp_dir("scale-geometry");
    let control = ScaleControl::default();
    let small = content_scale::run_geometry(10_000, &GltfLintSettings::default(), &control, &dir);
    complete(&small);
    assert_eq!(small.counters.work_kind, "candidate_pairs");
    assert_eq!(
        small.counters.findings,
        10_000 / 1000 + 1,
        "every planted pair is reported"
    );
    let n = small.counters.elements;
    assert!(
        small.counters.work <= 4 * n,
        "{} candidates for {n} triangles",
        small.counters.work
    );
    assert!(small.counters.work < n * (n - 1) / 2 / 100);
    let large = content_scale::run_geometry(20_000, &GltfLintSettings::default(), &control, &dir);
    complete(&large);
    assert!(
        large.counters.work <= 2 * small.counters.work + 64,
        "{} vs {}",
        large.counters.work,
        small.counters.work
    );
    assert!(small.counters.read_bytes > 0 && small.counters.decodes == 1);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

/// The adversarial pile (every triangle on one spot) needs all pairs; a candidate cap refuses it
/// with `gltf_lint_limit` instead of returning a truncated "clean" report.
#[test]
fn stacked_geometry_over_the_candidate_cap_fails() {
    let dir = unique_temp_dir("scale-geometry-pile");
    let path = dir.join("pile.glb");
    std::fs::write(&path, generate::geometry_glb(2_000, 0, true)).expect("write");
    let settings = GltfLintSettings {
        mode: CoincidenceMode::Robust,
        robust: RobustGeometrySettings {
            max_candidate_pairs: 100_000,
            ..Default::default()
        },
        ..Default::default()
    };
    let error = lint_gltf(&path, &settings).expect_err("over the cap");
    assert_eq!(error.code(), "gltf_lint_limit");
    // The same cap through the scale runner: a tool refusal is a failed row, never complete.
    let row = content_scale::run_geometry(
        10_000,
        &GltfLintSettings {
            max_triangles: 1_000,
            ..Default::default()
        },
        &ScaleControl::default(),
        &dir,
    );
    assert_eq!(row.status, RowStatus::Failed);
    assert_eq!(row.code.as_deref(), Some("gltf_lint_limit"));
    std::fs::remove_dir_all(dir).expect("cleanup");
}

/// Every asset of the generated registry is reached through up to five parents; each walk still
/// expands it once and reads each edge once, and the work doubles exactly with the registry.
#[test]
fn closure_walks_expand_each_asset_once() {
    let small = content_scale::run_closure(1_000);
    complete(&small);
    assert_eq!(small.counters.findings, 1_000, "the level reaches every asset");
    assert!(small.counters.work <= small.counters.work_bound);
    assert!(small.counters.edges <= small.counters.edge_bound);
    assert!(small.counters.work >= 1_000);
    let large = content_scale::run_closure(2_000);
    complete(&large);
    assert_eq!(large.counters.work, 2 * small.counters.work);
    assert_eq!(
        generate::closure_edges(1_000),
        generate::closure_registry(1_000)
            .iter()
            .map(|r| r.dependencies.len() as u64)
            .sum::<u64>()
    );
    // The counted entry point assigns exactly what `assign` does.
    let registry = AssetRegistry::from_entries(generate::closure_registry(300));
    let rules = ChunkRules::from_manifest_toml(generate::CLOSURE_RULES).expect("rules");
    let (counted, work) = assign_counted(&registry, &rules, &[]).expect("counted");
    assert_eq!(counted, assign(&registry, &rules, &[]).expect("plain"));
    assert!(work.walks >= 1 && work.expanded <= work.walks * 300);
}

/// The import charges and keeps exactly one copy of the samples; a source one sample over the
/// limit fails before it retains more than the limit.
#[test]
fn terrain_import_retains_one_copy_and_refuses_over_the_limit() {
    let row = content_scale::run_terrain(65_536, ImportLimits::default(), &ScaleControl::default());
    complete(&row);
    let samples = row.counters.elements;
    assert_eq!(samples, 256 * 256);
    assert_eq!(row.counters.work, samples);
    assert!(
        row.counters.peak_charged_bytes <= 2 * samples,
        "{}",
        row.counters.peak_charged_bytes
    );
    assert_eq!(row.counters.findings, 512 * 512, "overview pixels");
    assert!(row.counters.cancel_checks >= 1);
    let limit = samples - 1;
    let over = content_scale::run_terrain(
        65_536,
        ImportLimits {
            max_samples: limit as usize,
            ..ImportLimits::default()
        },
        &ScaleControl::default(),
    );
    assert_eq!(over.status, RowStatus::Failed);
    assert_eq!(over.code.as_deref(), Some("height_source_limit_samples"));
    assert!(over.counters.work <= limit);
    assert!(over.counters.peak_charged_bytes <= 2 * limit);
}

/// A cancelled import stops at its next observer poll and reports `cancelled`.
#[test]
fn terrain_cancellation_stops_at_the_next_poll() {
    let control = ScaleControl::default();
    control.cancel();
    let row = content_scale::run_terrain(65_536, ImportLimits::default(), &control);
    assert_eq!(row.status, RowStatus::Cancelled);
    assert_eq!(row.code.as_deref(), Some("height_source_cancelled"));
    assert_eq!(row.counters.cancel_checks, 1);
    assert!(row.counters.work < row.counters.elements);
}

/// A 10k-line burst through a 64-record queue never queues more than the bound; every line is
/// written or counted as dropped.
#[test]
fn log_queue_stays_bounded_under_a_burst() {
    let dir = unique_temp_dir("scale-log");
    let bounds = AsyncWriterBounds {
        max_records: 64,
        max_queued_bytes: 4_096,
        max_message_bytes: 256,
    };
    let row = content_scale::run_log(10_000, bounds, &dir);
    complete(&row);
    assert!(
        row.counters.findings <= 64,
        "peak queued records {}",
        row.counters.findings
    );
    assert!(row.counters.peak_charged_bytes <= 4_096);
    assert_eq!(row.counters.work, 10_000, "written + dropped");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

/// The second scan of unchanged sources decodes nothing and is served from the evidence cache.
#[test]
fn warm_lint_run_decodes_no_unchanged_source() {
    let dir = unique_temp_dir("scale-warm");
    let row = content_scale::run_warm_lint(16, &ScaleControl::default(), &dir);
    complete(&row);
    assert!(row.counters.reads >= 1, "the cold scan parsed sources");
    assert_eq!(row.counters.decodes, 0);
    assert_eq!(row.counters.decoded_bytes, 0);
    assert!(row.counters.cache_hits >= 1);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

/// Any configured limit a row exceeds makes it incomplete with `content_scale_limit`; a failed row
/// stays failed. No limit turns a non-complete row complete.
#[test]
fn a_row_over_any_configured_limit_is_never_complete() {
    let row = content_scale::run_closure(500);
    complete(&row);
    let over = [
        ScaleLimits {
            max_elements: Some(499),
            ..Default::default()
        },
        ScaleLimits {
            max_work: Some(row.counters.work - 1),
            ..Default::default()
        },
        ScaleLimits {
            max_charged_bytes: Some(0),
            ..Default::default()
        },
        ScaleLimits {
            max_decodes: Some(0),
            ..Default::default()
        },
    ];
    let mut incomplete = 0;
    for limits in over {
        let mut r = row.clone();
        if r.counters.peak_charged_bytes == 0 && limits.max_charged_bytes == Some(0) {
            r.counters.peak_charged_bytes = 1;
        }
        if r.counters.decodes == 0 && limits.max_decodes == Some(0) {
            r.counters.decodes = 1;
        }
        assert!(!r.apply_limits(&limits), "{limits:?}");
        assert_eq!(r.status, RowStatus::Incomplete);
        assert_eq!(r.code.as_deref(), Some("content_scale_limit"));
        incomplete += 1;
    }
    assert_eq!(incomplete, 4);
    // The workload's own bound applies without configured limits.
    let mut bloated = row.clone();
    bloated.counters.work = bloated.counters.work_bound + 1;
    assert!(!bloated.apply_limits(&ScaleLimits::default()));
    let mut failed = ScaleRow::failed(
        Workload::Terrain,
        1,
        "height_source_limit_samples",
        String::new(),
        Default::default(),
    );
    assert!(!failed.apply_limits(&ScaleLimits::default()));
    assert_eq!(failed.status, RowStatus::Failed);
}

fn tiny_plan() -> ScalePlan {
    ScalePlan {
        rows: vec![
            (Workload::Closure, 200),
            (Workload::Geometry, 300),
            (Workload::Terrain, 1_024),
            (Workload::Log, 100),
            (Workload::PackageStream, 1 << 20),
        ],
        limits: ScaleLimits::default(),
    }
}

/// The identity covers the deterministic counters only: two runs agree, a measurement does not
/// change it, a tampered counter is caught, and the JSON round-trips.
#[test]
fn report_identity_is_stable_and_tamper_evident() {
    let dir = unique_temp_dir("scale-report");
    let a = content_scale::run_plan(&tiny_plan(), &ScaleControl::default(), &dir.join("a"), "dev");
    let b = content_scale::run_plan(&tiny_plan(), &ScaleControl::default(), &dir.join("b"), "dev");
    assert_eq!(a.identity, b.identity);
    assert!(a.all_complete(), "{}", a.to_json());
    assert_eq!(
        a.rows[4].row.status,
        RowStatus::Unverified,
        "package stream runs in regia_cli"
    );
    let mut timed = a.rows.iter().map(|r| r.row.clone()).collect::<Vec<_>>();
    timed[0].measurement = Some(Measurement::from_elapsed(vec![5, 1, 3]));
    assert_eq!(
        ScaleReport::new(HostInfo::current("dev"), timed).identity,
        a.identity
    );
    let path = dir.join("report.json");
    a.write_atomic(&path).expect("write");
    let back = ScaleReport::from_json(&std::fs::read(&path).expect("read")).expect("verified");
    assert_eq!(back, a);
    let mut tampered = a.clone();
    tampered.rows[0].row.counters.work += 1;
    assert_eq!(
        tampered.verify().expect_err("tampered").code(),
        "content_scale_identity"
    );
    let merged = ScaleReport::merge(vec![a.clone(), b]).expect("merge");
    assert_eq!(merged.hosts.len(), 2);
    assert_eq!(merged.rows.len(), 10);
    merged.verify().expect("merged identity");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

/// A cancellation between rows stops at that boundary: the finished row is kept, every later
/// row is `cancelled`, and progress counts the finished rows only.
#[test]
fn cancellation_stops_at_a_row_boundary_with_progress() {
    let dir = unique_temp_dir("scale-cancel");
    let control = ScaleControl::default();
    let stopper = control.clone();
    let mut seen = Vec::new();
    let report = content_scale::run_plan_with(&tiny_plan(), &control, &dir, "dev", &mut |index, row| {
        seen.push((index, row.status));
        assert_eq!(stopper.progress(), (index as u64 + 1, 5));
        if index == 0 {
            stopper.cancel();
        }
    });
    assert_eq!(seen, vec![(0, RowStatus::Complete)]);
    assert_eq!(control.progress(), (1, 5));
    let statuses: Vec<_> = report.rows.iter().map(|r| r.row.status).collect();
    assert_eq!(statuses[0], RowStatus::Complete);
    assert!(statuses[1..].iter().all(|s| *s == RowStatus::Cancelled));
    assert!(!report.all_complete());
    assert_eq!(
        report.rows[1].row.code.as_deref(),
        Some("content_scale_cancelled")
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

/// The matrix keeps spec 40's 400 ms closure target, marks desktop tooling unsupported on the
/// phone, leaves cells without evidence unverified with a command, and grades evidence.
#[test]
fn budget_matrix_reports_unverified_and_unsupported_truthfully() {
    let empty = content_scale::budget_matrix(&[], &[]);
    assert_eq!(empty.len(), Workload::ALL.len() * 3);
    for cell in &empty {
        let phone = cell.device == "pixel9pro";
        if phone && cell.workload.desktop_only() {
            assert_eq!(cell.status, CellStatus::Unsupported);
            assert_eq!(cell.target_ns, None);
        } else {
            assert_eq!(cell.status, CellStatus::Unverified, "{cell:?}");
            assert!(cell.command.contains("cargo"), "{cell:?}");
        }
    }
    let closure = empty
        .iter()
        .find(|c| c.workload == Workload::Closure && c.device == "n150")
        .expect("cell");
    assert_eq!(closure.target_ns, Some(400_000_000));
    assert_eq!(closure.size, 100_000);
    let row = |p90: u64| {
        let mut r = ScaleRow::complete(Workload::Closure, 100_000, Default::default());
        r.measurement = Some(Measurement::from_elapsed(vec![p90]));
        r
    };
    let met = ScaleReport::new(HostInfo::current("n150"), vec![row(300_000_000)]);
    let cell = |r: &ScaleReport| {
        r.matrix
            .iter()
            .find(|c| c.workload == Workload::Closure && c.device == "n150")
            .map(|c| c.status)
    };
    assert_eq!(cell(&met), Some(CellStatus::Met));
    let missed = ScaleReport::new(HostInfo::current("n150"), vec![row(500_000_000)]);
    assert_eq!(cell(&missed), Some(CellStatus::Missed));
}

#[test]
fn generators_are_deterministic_and_percentiles_use_nearest_rank() {
    assert_eq!(
        generate::geometry_glb(500, 3, false),
        generate::geometry_glb(500, 3, false)
    );
    assert_eq!(generate::terrain_json(16), generate::terrain_json(16));
    assert_eq!(generate::terrain_side(1 << 20), 1024);
    assert_eq!(generate::terrain_side(16 << 20), 4096);
    let m = Measurement::from_elapsed(vec![50, 10, 40, 20, 30, 60, 70, 80, 90, 100]);
    assert_eq!((m.min_ns, m.p50_ns, m.p90_ns, m.max_ns), (10, 50, 90, 100));
    assert_eq!(m.elapsed_ns.len(), 10);
    assert_eq!(Workload::from_id("package_stream"), Some(Workload::PackageStream));
    assert_eq!(Workload::Terrain.tiers(), [1 << 20, 4 << 20, 16 << 20]);
}
