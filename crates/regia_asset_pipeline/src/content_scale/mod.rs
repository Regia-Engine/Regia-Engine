// SPDX-License-Identifier: MPL-2.0
//! Content-tool scale proof (CT-32, ADR-8684): deterministic workload generators, separately
//! recorded work counters, configured limits, the proposed device budget matrix and one
//! machine-readable report (`regia.content_scale.v1`).
//!
//! The counters of a row are deterministic for a given input: they are what tests assert (all-pairs
//! geometry work, repeated closure visits, retained terrain samples, queued log records, warm-run
//! source decodes). Wall-clock time, allocations and peak RSS are measurements
//! ([`Measurement`](crate::content_scale::Measurement)) that only the release sample
//! (`cargo run --release -p regia_cli --example content_scale`) records; no test asserts them. A row that exceeds a configured limit is never `complete`.
//!
//! This is a desktop-tool module. The runtime halves (terrain import and peer logs) call engine
//! crates that also build for Android; the matrix says which device measures which workload.

pub mod generate;
mod run;

pub use run::{
    ScaleControl, ScalePlan, run_closure, run_geometry, run_log, run_plan, run_plan_with, run_row,
    run_terrain, run_warm_lint,
};

use serde::{Deserialize, Serialize};

/// Schema id of [`ScaleReport`] JSON.
pub const SCHEMA: &str = "regia.content_scale.v1";

/// One measured workload family. Its three tiers are the sizes the audit asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Workload {
    /// Robust glTF coincidence lint over a generated mesh (triangles).
    Geometry,
    /// Closure chunk assignment over a generated registry (assets; five edges each).
    Closure,
    /// Terrain JSON import plus a 512 x 512 overview bake (samples).
    Terrain,
    /// Package hygiene scan of a synthetic byte stream (bytes). Runs in `regia_cli`.
    PackageStream,
    /// Two peer logs with a bounded asynchronous writer (events).
    Log,
    /// Second source-lint scan of unchanged generated sources (sources).
    WarmLint,
}

impl Workload {
    /// Every workload, in report order.
    pub const ALL: [Self; 6] = [
        Self::Geometry,
        Self::Closure,
        Self::Terrain,
        Self::PackageStream,
        Self::Log,
        Self::WarmLint,
    ];

    /// Stable id used in JSON, CLI arguments and agent parameters.
    pub fn id(self) -> &'static str {
        match self {
            Self::Geometry => "geometry",
            Self::Closure => "closure",
            Self::Terrain => "terrain",
            Self::PackageStream => "package_stream",
            Self::Log => "log",
            Self::WarmLint => "warm_lint",
        }
    }

    /// Parses [`Self::id`].
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|w| w.id() == id)
    }

    /// The three sizes of the scale ladder, in [`Self::unit`].
    pub fn tiers(self) -> [u64; 3] {
        match self {
            Self::Geometry => [10_000, 100_000, 1_000_000],
            Self::Closure => [1_000, 10_000, 100_000],
            Self::Terrain => [1 << 20, 4 << 20, 16 << 20],
            Self::PackageStream => [GIB / 10, GIB, 8 * GIB],
            Self::Log => [1_000, 10_000, 100_000],
            Self::WarmLint => [16, 128, 1_000],
        }
    }

    /// Unit of a tier size.
    pub fn unit(self) -> &'static str {
        match self {
            Self::Geometry => "triangles",
            Self::Closure => "assets",
            Self::Terrain => "samples",
            Self::PackageStream => "bytes",
            Self::Log => "events",
            Self::WarmLint => "sources",
        }
    }

    /// Desktop tooling: measured on desktops only; an Android row is `unsupported`.
    pub fn desktop_only(self) -> bool {
        !matches!(self, Self::Terrain | Self::Log)
    }
}

/// One GiB.
pub const GIB: u64 = 1 << 30;

/// Outcome of one row. Only `complete` means every counter stayed inside its bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowStatus {
    /// The workload ran to the end and every counter is inside its limit.
    Complete,
    /// The workload ran but a counter is over a configured limit (`content_scale_limit`).
    Incomplete,
    /// The tool refused the input (its own limit or validation code is in `code`).
    Failed,
    /// Stopped by a cancellation request before the end (`content_scale_cancelled`).
    Cancelled,
    /// The workload does not run on this host class (desktop tooling on Android).
    Unsupported,
    /// Not run here: the row carries the reproducible command instead of numbers.
    Unverified,
}

/// Deterministic counters of one run. Every field is recorded separately; none is derived from
/// time. Fields a workload does not have stay zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScaleCounters {
    /// Input elements processed (triangles, assets, samples, bytes, events, sources).
    pub elements: u64,
    /// The workload's dominant work counter (see `work_kind`).
    pub work: u64,
    /// What `work` counts (`candidate_pairs`, `closure_expansions`, `samples_charged`, ...).
    pub work_kind: String,
    /// The linear bound `work` must stay at or under for the row to be complete.
    pub work_bound: u64,
    /// File or stream reads.
    pub reads: u64,
    /// Bytes read from sources.
    pub read_bytes: u64,
    /// Source parses or decodes.
    pub decodes: u64,
    /// Bytes decoded by those parses.
    pub decoded_bytes: u64,
    /// Results served from a cache instead of a decode.
    pub cache_hits: u64,
    /// Largest charged working buffer, queue or retained storage, in bytes.
    pub peak_charged_bytes: u64,
    /// The charged-bytes bound of the tool for this run.
    pub charged_limit_bytes: u64,
    /// Cancellation polls made by the run.
    pub cancel_checks: u64,
    /// Largest number of work units between two cancellation polls.
    pub max_units_between_checks: u64,
    /// Items dropped by a bounded queue (log lines), never silently.
    pub dropped: u64,
    /// Findings the tool reported (coincidences, hygiene findings, lint rows, assigned assets).
    pub findings: u64,
    /// Graph edges examined (closure walks).
    pub edges: u64,
    /// The edge bound: each edge at most once per walk.
    pub edge_bound: u64,
}

/// Benchmark-only measurement of one row: elapsed distribution, allocations and peak RSS. Fields
/// that the host cannot provide are `None` (never a made-up number).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Measurement {
    /// Elapsed time of each repetition, nanoseconds, in run order.
    pub elapsed_ns: Vec<u64>,
    /// Fastest repetition.
    pub min_ns: u64,
    /// Median repetition (nearest rank).
    pub p50_ns: u64,
    /// 90th percentile repetition (nearest rank).
    pub p90_ns: u64,
    /// 99th percentile (nearest rank).
    pub p99_ns: u64,
    /// Slowest repetition.
    pub max_ns: u64,
    /// Heap allocation requests of one repetition (counting allocator), if installed.
    pub allocations: Option<u64>,
    /// Bytes requested by those allocations.
    pub allocated_bytes: Option<u64>,
    /// Peak resident set of the process after the row (`VmHWM`), if the platform reports it.
    pub peak_rss_bytes: Option<u64>,
    /// What one sample is: `repetition` (a whole run, the default) or `enqueue` (one log line;
    /// then `elapsed_ns` is left empty and only the percentiles are kept).
    pub sample_unit: String,
}

impl Measurement {
    /// Summarizes elapsed samples with nearest-rank percentiles (empty input gives zeros).
    pub fn from_elapsed(elapsed_ns: Vec<u64>) -> Self {
        let mut sorted = elapsed_ns.clone();
        sorted.sort_unstable();
        let rank = |p: u64| -> u64 {
            let n = sorted.len() as u64;
            if n == 0 {
                return 0;
            }
            let index = (p * n).div_ceil(100).clamp(1, n) - 1;
            sorted[index as usize]
        };
        Self {
            min_ns: sorted.first().copied().unwrap_or(0),
            p50_ns: rank(50),
            p90_ns: rank(90),
            p99_ns: rank(99),
            max_ns: sorted.last().copied().unwrap_or(0),
            sample_unit: "repetition".to_owned(),
            elapsed_ns,
            ..Self::default()
        }
    }
}

/// Configured limits for one row. A counter over a limit makes the row `incomplete`; `None`
/// keeps the workload's own bound only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScaleLimits {
    /// Largest accepted input size, in the workload unit.
    pub max_elements: Option<u64>,
    /// Largest accepted dominant work counter.
    pub max_work: Option<u64>,
    /// Largest accepted charged working bytes.
    pub max_charged_bytes: Option<u64>,
    /// Largest accepted decodes (a warm run sets 0).
    pub max_decodes: Option<u64>,
}

/// One report row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScaleRow {
    /// Workload family.
    pub workload: Workload,
    /// Requested size in the workload unit.
    pub size: u64,
    /// Outcome.
    pub status: RowStatus,
    /// Stable code when not complete (`content_scale_limit`, a tool code, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Human detail: which counter crossed which limit, or the command to run.
    #[serde(default)]
    pub detail: String,
    /// Deterministic counters.
    #[serde(default)]
    pub counters: ScaleCounters,
    /// Release-benchmark measurement; absent in tests and agent runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement: Option<Measurement>,
}

impl ScaleRow {
    /// A row that ran to the end; [`Self::apply_limits`] decides whether it stays complete.
    pub fn complete(workload: Workload, size: u64, counters: ScaleCounters) -> Self {
        Self {
            workload,
            size,
            status: RowStatus::Complete,
            code: None,
            detail: String::new(),
            counters,
            measurement: None,
        }
    }

    /// A row the tool refused with its own code.
    pub fn failed(
        workload: Workload,
        size: u64,
        code: &str,
        detail: String,
        counters: ScaleCounters,
    ) -> Self {
        Self {
            status: RowStatus::Failed,
            code: Some(code.to_owned()),
            detail,
            ..Self::complete(workload, size, counters)
        }
    }

    /// A row that is not measured here, with the command that measures it.
    pub fn not_run(workload: Workload, size: u64, status: RowStatus, detail: String) -> Self {
        Self {
            status,
            detail,
            ..Self::complete(workload, size, ScaleCounters::default())
        }
    }

    /// Checks the workload bound and the configured limits. The first violated limit makes a
    /// complete row `incomplete` with `content_scale_limit`; a failed or cancelled row keeps its
    /// status. Returns whether the row is still complete.
    pub fn apply_limits(&mut self, limits: &ScaleLimits) -> bool {
        if self.status != RowStatus::Complete {
            return false;
        }
        let c = &self.counters;
        let checks = [
            ("elements", self.size.max(c.elements), limits.max_elements),
            ("work", c.work, limits.max_work),
            (
                "work",
                c.work,
                (c.work_bound > 0 || !c.work_kind.is_empty()).then_some(c.work_bound),
            ),
            (
                "peak_charged_bytes",
                c.peak_charged_bytes,
                limits.max_charged_bytes,
            ),
            (
                "peak_charged_bytes",
                c.peak_charged_bytes,
                (c.charged_limit_bytes > 0).then_some(c.charged_limit_bytes),
            ),
            ("decodes", c.decodes, limits.max_decodes),
            ("edges", c.edges, (c.edge_bound > 0).then_some(c.edge_bound)),
        ];
        for (name, value, limit) in checks {
            if let Some(limit) = limit
                && value > limit
            {
                self.status = RowStatus::Incomplete;
                self.code = Some("content_scale_limit".into());
                self.detail = format!("{name} {value} is over the limit {limit}");
                return false;
            }
        }
        true
    }

    /// The deterministic part of the row (no measurement), the input of the report identity. The
    /// log workload's queue peak, drops and written bytes depend on writer scheduling, so they are
    /// recorded but left out (their bounds are still checked).
    fn identity_value(&self) -> serde_json::Value {
        let mut counters = self.counters.clone();
        if self.workload == Workload::Log {
            counters.peak_charged_bytes = 0;
            counters.dropped = 0;
            counters.findings = 0;
            counters.read_bytes = 0;
        }
        serde_json::json!({
            "workload": self.workload,
            "size": self.size,
            "status": self.status,
            "code": self.code,
            "counters": counters,
        })
    }
}

/// The host a report was produced on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostInfo {
    /// Matrix device id (`n150`, `deck`, `pixel9pro`) or `dev` for any other machine.
    pub device: String,
    /// `std::env::consts::OS`.
    pub os: String,
    /// `std::env::consts::ARCH`.
    pub arch: String,
    /// `release` or `debug`.
    pub profile: String,
}

impl HostInfo {
    /// This process, labelled with a matrix device id.
    pub fn current(device: &str) -> Self {
        Self {
            device: device.to_owned(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            profile: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
            .to_owned(),
        }
    }
}

/// One machine-readable report: rows from one or more hosts plus the budget matrix.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScaleReport {
    /// [`SCHEMA`].
    pub schema: String,
    /// BLAKE3 (hex) of the deterministic part of every row, in row order: the same inputs give
    /// the same identity on every run; timing never changes it.
    pub identity: String,
    /// Producing host of each row group, in order.
    pub hosts: Vec<HostInfo>,
    /// Rows, each tagged with the index of its host in `hosts`.
    pub rows: Vec<HostRow>,
    /// The proposed budget matrix with each cell's evidence status.
    pub matrix: Vec<BudgetCell>,
}

/// A row and the host that produced it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostRow {
    /// Index into [`ScaleReport::hosts`].
    pub host: usize,
    /// The row.
    #[serde(flatten)]
    pub row: ScaleRow,
}

/// Why a report could not be read or merged.
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    /// The JSON is malformed or another schema.
    #[error("content_scale_report: {0}")]
    Format(String),
    /// The stored identity does not match the rows.
    #[error("content_scale_identity: stored {stored}, computed {computed}")]
    Identity {
        /// Identity in the file.
        stored: String,
        /// Identity of its rows.
        computed: String,
    },
}

impl ReportError {
    /// Stable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Format(_) => "content_scale_report",
            Self::Identity { .. } => "content_scale_identity",
        }
    }
}

impl ScaleReport {
    /// A report of one host's rows; the matrix cells pick up the rows' evidence.
    pub fn new(host: HostInfo, rows: Vec<ScaleRow>) -> Self {
        let rows = rows.into_iter().map(|row| HostRow { host: 0, row }).collect();
        Self::assemble(vec![host], rows)
    }

    fn assemble(hosts: Vec<HostInfo>, rows: Vec<HostRow>) -> Self {
        let identity = identity_of(&hosts, &rows);
        let matrix = budget_matrix(&hosts, &rows);
        Self {
            schema: SCHEMA.to_owned(),
            identity,
            hosts,
            rows,
            matrix,
        }
    }

    /// Merges several host reports (each verified) into one, keeping host and row order.
    ///
    /// # Errors
    /// A report whose identity does not match its rows.
    pub fn merge(reports: Vec<Self>) -> Result<Self, ReportError> {
        let mut hosts = Vec::new();
        let mut rows = Vec::new();
        for report in reports {
            report.verify()?;
            let base = hosts.len();
            hosts.extend(report.hosts);
            rows.extend(report.rows.into_iter().map(|r| HostRow {
                host: base + r.host,
                row: r.row,
            }));
        }
        Ok(Self::assemble(hosts, rows))
    }

    /// Recomputes the identity and compares it with the stored one.
    ///
    /// # Errors
    /// [`ReportError::Identity`] when they differ, [`ReportError::Format`] for another schema.
    pub fn verify(&self) -> Result<(), ReportError> {
        if self.schema != SCHEMA {
            return Err(ReportError::Format(format!(
                "schema {} is not {SCHEMA}",
                self.schema
            )));
        }
        let computed = identity_of(&self.hosts, &self.rows);
        if computed != self.identity {
            return Err(ReportError::Identity {
                stored: self.identity.clone(),
                computed,
            });
        }
        Ok(())
    }

    /// Parses and verifies a report.
    ///
    /// # Errors
    /// Malformed JSON, another schema or an identity mismatch.
    pub fn from_json(bytes: &[u8]) -> Result<Self, ReportError> {
        let report: Self = serde_json::from_slice(bytes).map_err(|e| ReportError::Format(e.to_string()))?;
        report.verify()?;
        Ok(report)
    }

    /// Pretty JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_owned())
    }

    /// Whether every measured row is complete (unsupported and unverified rows do not count).
    pub fn all_complete(&self) -> bool {
        self.rows.iter().all(|r| {
            matches!(
                r.row.status,
                RowStatus::Complete | RowStatus::Unsupported | RowStatus::Unverified
            )
        })
    }

    /// Writes the JSON atomically (temporary file in the same directory, then rename).
    ///
    /// # Errors
    /// The directory cannot be created or the file cannot be written or renamed.
    pub fn write_atomic(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::write(&tmp, self.to_json())?;
        std::fs::rename(&tmp, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }
}

/// Prefix of a row line printed by the runtime benches (`content_scale_runtime` tests of
/// `regia_terrain` and `regia_core`), so a device without the desktop tools still contributes rows.
pub const ROW_LINE_PREFIX: &str = "REGIA_SCALE_ROW ";

/// Rows from bench output: every line starting with [`ROW_LINE_PREFIX`] holds one [`ScaleRow`]
/// JSON object; other lines are ignored.
///
/// # Errors
/// A prefixed line that is not a valid row.
pub fn rows_from_lines(text: &str) -> Result<Vec<ScaleRow>, ReportError> {
    text.lines()
        .filter_map(|line| line.trim_start().strip_prefix(ROW_LINE_PREFIX))
        .map(|json| serde_json::from_str(json).map_err(|e| ReportError::Format(e.to_string())))
        .collect()
}

fn identity_of(hosts: &[HostInfo], rows: &[HostRow]) -> String {
    let mut hasher = blake3::Hasher::new();
    for row in rows {
        let device = hosts.get(row.host).map_or("", |h| h.device.as_str());
        hasher.update(device.as_bytes());
        hasher.update(&[0]);
        hasher.update(row.row.identity_value().to_string().as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize().to_hex().to_string()
}

/// A device class of the audit's proposed matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceClass {
    /// Stable id (`n150`, `deck`, `pixel9pro`).
    pub id: &'static str,
    /// Human name.
    pub name: &'static str,
    /// Whether desktop tooling (editor and pipeline) runs there.
    pub desktop_tools: bool,
}

/// The three minimum-spec classes of the proposed matrix.
pub const DEVICES: [DeviceClass; 3] = [
    DeviceClass {
        id: "n150",
        name: "Windows N150 laptop (4 cores, 16 GB)",
        desktop_tools: true,
    },
    DeviceClass {
        id: "deck",
        name: "Steam Deck (SteamOS, Zen 2 APU, 16 GB)",
        desktop_tools: true,
    },
    DeviceClass {
        id: "pixel9pro",
        name: "Dedicated test Pixel 9 Pro (Android, Tensor G4)",
        desktop_tools: false,
    },
];

/// Evidence state of one matrix cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellStatus {
    /// A row from that device is complete and its p90 is within the target.
    Met,
    /// A row from that device exists but misses the target or is not complete.
    Missed,
    /// No row from that device yet: the command in `command` measures it.
    Unverified,
    /// The workload does not run on that device class.
    Unsupported,
}

/// One cell of the budget matrix: a proposed target (not a measurement) and its evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetCell {
    /// Workload.
    pub workload: Workload,
    /// Device id.
    pub device: String,
    /// Workload size the target applies to.
    pub size: u64,
    /// Proposed elapsed target, nanoseconds; `None` when only scaling/memory is required.
    pub target_ns: Option<u64>,
    /// The statistic compared with the target: `p90` of whole runs, or `p99_enqueue` (logs).
    pub metric: String,
    /// Scaling and memory requirement, as written in the audit (stricter spec targets kept).
    pub requirement: String,
    /// Evidence status.
    pub status: CellStatus,
    /// The matching row's value of `metric`, when there is one.
    pub measured_ns: Option<u64>,
    /// Reproducible command that produces the evidence.
    pub command: String,
}

const MS: u64 = 1_000_000;

/// Proposed targets per workload: (size, N150 p90, Deck p90, Pixel p90, requirement). The closure
/// target keeps spec 40 § 10's 400 ms desktop budget; the audit's are proposals for calibration.
fn targets(w: Workload) -> (u64, Option<u64>, Option<u64>, Option<u64>, &'static str) {
    match w {
        Workload::Geometry => (
            100_000,
            Some(3_000 * MS),
            Some(2_000 * MS),
            None,
            "O(T log T + candidates), explicit candidate cap; <= 256 MiB charged working buffers",
        ),
        Workload::Closure => (
            100_000,
            Some(400 * MS),
            Some(400 * MS),
            None,
            "spec 40 § 10: <= 400 ms desktop for 100k assets / 500k edges; O(V+E), each edge once per walk",
        ),
        Workload::Terrain => (
            4 << 20,
            Some(2_000 * MS),
            Some(1_500 * MS),
            Some(3_000 * MS),
            "O(samples + pixels log pixels); retained samples == source samples; <= 256 MiB extra",
        ),
        Workload::PackageStream => (
            GIB,
            Some(GIB * 1_000_000_000 / (30 << 20)),
            Some(GIB * 1_000_000_000 / (60 << 20)),
            None,
            ">= 30 MiB/s (N150), >= 60 MiB/s (Deck) after measuring storage; <= 256 MiB charged buffers",
        ),
        Workload::Log => (
            100_000,
            Some(100_000),
            Some(100_000),
            Some(100_000),
            "p99 enqueue <= 100 us; bounded queued records and bytes; no producer file IO",
        ),
        Workload::WarmLint => (
            1_000,
            Some(1_000 * MS),
            Some(1_000 * MS),
            None,
            "zero source decodes for unchanged sources; <= 1 s release for 1k unchanged assets",
        ),
    }
}

/// The proposed budget matrix with each cell's evidence picked from `rows`.
pub fn budget_matrix(hosts: &[HostInfo], rows: &[HostRow]) -> Vec<BudgetCell> {
    let mut out = Vec::new();
    for workload in Workload::ALL {
        let (size, n150, deck, pixel, requirement) = targets(workload);
        for (device, target) in DEVICES.iter().zip([n150, deck, pixel]) {
            let supported = device.desktop_tools || !workload.desktop_only();
            let evidence = rows.iter().find(|r| {
                r.row.workload == workload
                    && r.row.size == size
                    && hosts.get(r.host).is_some_and(|h| h.device == device.id)
            });
            let log = workload == Workload::Log;
            let measured = evidence.and_then(|r| {
                r.row
                    .measurement
                    .as_ref()
                    .map(|m| if log { m.p99_ns } else { m.p90_ns })
            });
            let status = match (supported, evidence) {
                (false, _) => CellStatus::Unsupported,
                (true, None) => CellStatus::Unverified,
                (true, Some(r)) => {
                    let ok = r.row.status == RowStatus::Complete
                        && match (target, measured) {
                            (Some(t), Some(m)) => m <= t,
                            (Some(_), None) => false,
                            (None, _) => true,
                        };
                    if ok { CellStatus::Met } else { CellStatus::Missed }
                }
            };
            out.push(BudgetCell {
                workload,
                device: device.id.to_owned(),
                size,
                target_ns: if supported { target } else { None },
                metric: if log { "p99_enqueue" } else { "p90" }.to_owned(),
                requirement: requirement.to_owned(),
                status,
                measured_ns: measured,
                command: command_for(workload, size, device.id),
            });
        }
    }
    out
}

/// The command that measures one workload size on one device.
pub fn command_for(workload: Workload, size: u64, device: &str) -> String {
    match (workload, device) {
        (Workload::Terrain, "pixel9pro") => format!(
            "cargo ndk -t arm64-v8a test --release -p regia_terrain --test content_scale_runtime --no-run; \
             adb -s TESTPHONE0001H push <test binary> /data/local/tmp/; adb -s TESTPHONE0001H shell \
             /data/local/tmp/<test binary> --ignored --nocapture terrain_scale_bench (size {size})"
        ),
        (Workload::Log, "pixel9pro") => format!(
            "cargo ndk -t arm64-v8a test --release -p regia_core --test content_scale_runtime --no-run; \
             adb -s TESTPHONE0001H push <test binary> /data/local/tmp/; adb -s TESTPHONE0001H shell \
             /data/local/tmp/<test binary> --ignored --nocapture log_scale_bench (size {size})"
        ),
        (_, "pixel9pro") => "unsupported: desktop tooling does not ship on Android".to_owned(),
        _ => format!(
            "cargo run --release -p regia_cli --example content_scale -- --device {device} --workload {} --size {size} --out content-scale-{device}.json",
            workload.id()
        ),
    }
}
