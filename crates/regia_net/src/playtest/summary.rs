// SPDX-License-Identifier: MPL-2.0
//! Turns a folder of `.rgnt` files into a per-minute table and the worst minutes per metric.
//!
//! Files are grouped by run (role and run id) and ordered by their sequence number. Minutes are
//! counted from the earliest run start in the folder, so a server, a relay and clients that ran
//! together line up. A file that does not read is listed under [`Summary::skipped`] and the rest
//! are still summarized.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::format::{self, EventKind, Record, Role};

/// How many minutes each worst-minutes list keeps.
pub const WORST_PER_METRIC: usize = 5;
/// How deep below the folder the reader looks for files.
const MAX_DEPTH: usize = 4;

/// One recording run found in the folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunInfo {
    /// `server`, `relay` or `client`.
    pub role: String,
    /// The run id, hex.
    pub run_id: String,
    /// The operator label.
    pub label: String,
    /// Run start, milliseconds since the Unix epoch (`0` when unknown).
    pub start_unix_ms: u64,
    /// Files read.
    pub files: u32,
    /// Lowest file sequence number present (above 0 when the ring dropped older files).
    pub first_seq: u32,
    /// Per-second rows read.
    pub seconds: u64,
    /// Events read.
    pub events: u64,
    /// Files that ended inside a record.
    pub truncated_files: u32,
}

/// A file that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedFile {
    /// The path, relative to the folder.
    pub file: String,
    /// Why.
    pub error: String,
}

/// Everything that happened in one minute, across all runs.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct MinuteRow {
    /// Minute index from the earliest run start.
    pub minute: u32,
    /// Server seconds recorded in the minute.
    pub server_seconds: u32,
    /// Most clients connected in any server second.
    pub peak_clients: u32,
    /// Ticks stepped.
    pub ticks: u64,
    /// Highest per-second p95 tick time, milliseconds.
    pub tick_ms_p95: f32,
    /// Longest tick, milliseconds.
    pub tick_ms_max: f32,
    /// Ticks over their period.
    pub overruns: u32,
    /// Mean client RTT over all client rows, milliseconds.
    pub rtt_ms_mean: f32,
    /// Highest client p95 RTT, milliseconds.
    pub rtt_ms_p95_max: f32,
    /// Highest loss either way of any client, `0..=1`.
    pub loss_max: f32,
    /// Highest jitter of any client, milliseconds.
    pub jitter_ms_max: f32,
    /// Bytes the server received.
    pub bytes_in: u64,
    /// Bytes the server sent.
    pub bytes_out: u64,
    /// Oldest unacknowledged update age of any client, milliseconds (`0` when not reported).
    pub update_age_ms_max: u32,
    /// Deepest send queue of any client.
    pub send_queue_max: u32,
    /// Relay seconds recorded.
    pub relay_seconds: u32,
    /// Most relay sessions open in any second.
    pub peak_sessions: u32,
    /// Bytes the relays forwarded.
    pub relay_bytes: u64,
    /// Datagrams the relays dropped.
    pub relay_drops: u64,
    /// Client seconds recorded (summed over clients).
    pub client_seconds: u32,
    /// Prediction corrections.
    pub corrections: u64,
    /// Snaps.
    pub snaps: u64,
    /// Rubber-bands.
    pub rubber_bands: u64,
    /// Highest per-second p95 frame time of any client, milliseconds.
    pub frame_ms_p95: f32,
    /// Longest frame of any client, milliseconds.
    pub frame_ms_max: f32,
    /// Connects.
    pub connects: u32,
    /// Disconnects.
    pub disconnects: u32,
    /// Kicks.
    pub kicks: u32,
    /// Resyncs.
    pub resyncs: u32,
    /// Desyncs.
    pub desyncs: u32,
    /// Migrations.
    pub migrations: u32,
    /// Reconnects into a held slot.
    pub reconnects: u32,
    /// Refused connection attempts.
    pub refused: u32,
    #[serde(skip)]
    rtt_sum: f64,
    #[serde(skip)]
    rtt_rows: u64,
}

/// One entry of a worst-minutes list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorstMinute {
    /// The minute index.
    pub minute: u32,
    /// The metric's value in that minute.
    pub value: f64,
}

/// The worst minutes for one metric, worst first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorstList {
    /// Metric name (see [`METRICS`]).
    pub metric: String,
    /// Up to [`WORST_PER_METRIC`] minutes with a non-zero value.
    pub minutes: Vec<WorstMinute>,
}

/// A folder's summary.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Summary {
    /// The runs, ordered by role and start.
    pub runs: Vec<RunInfo>,
    /// Files that did not read.
    pub skipped: Vec<SkippedFile>,
    /// One row per minute that has any data, in order.
    pub minutes: Vec<MinuteRow>,
    /// The worst minutes per metric, in [`METRICS`] order.
    pub worst: Vec<WorstList>,
    /// Kick and disconnect reasons with their counts, most frequent first.
    pub reasons: Vec<(String, u32)>,
}

/// The metrics with a worst-minutes list, and what each one ranks by.
pub const METRICS: &[(&str, &str)] = &[
    ("tick_ms_max", "longest server tick"),
    ("tick_ms_p95", "highest p95 server tick"),
    ("overruns", "server ticks over their period"),
    ("rtt_ms_p95", "highest client p95 RTT"),
    ("loss", "highest client loss"),
    ("churn", "disconnects and kicks"),
    ("desyncs", "desyncs and resyncs"),
    ("relay_drops", "relay drops"),
    ("frame_ms_max", "longest client frame"),
    ("corrections", "client prediction corrections"),
];

fn metric(row: &MinuteRow, name: &str) -> f64 {
    match name {
        "tick_ms_max" => f64::from(row.tick_ms_max),
        "tick_ms_p95" => f64::from(row.tick_ms_p95),
        "overruns" => f64::from(row.overruns),
        "rtt_ms_p95" => f64::from(row.rtt_ms_p95_max),
        "loss" => f64::from(row.loss_max),
        "churn" => f64::from(row.disconnects + row.kicks),
        "desyncs" => f64::from(row.desyncs + row.resyncs),
        "relay_drops" => row.relay_drops as f64,
        "frame_ms_max" => f64::from(row.frame_ms_max),
        "corrections" => row.corrections as f64,
        _ => 0.0,
    }
}

/// Why a folder could not be summarized.
#[derive(Debug, thiserror::Error)]
pub enum SummaryError {
    /// The folder does not exist or is not readable.
    #[error("cannot read folder {path}: {source}")]
    Folder {
        /// The folder.
        path: PathBuf,
        /// The IO error.
        source: std::io::Error,
    },
}

impl SummaryError {
    /// The stable error code (`telemetry_folder_unreadable`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Folder { .. } => "telemetry_folder_unreadable",
        }
    }
}

fn collect(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            if depth < MAX_DEPTH {
                // A subfolder that does not read is skipped, not fatal.
                let _ = collect(&path, depth + 1, out);
            }
        } else if path.extension().is_some_and(|e| e == format::EXTENSION) {
            out.push(path);
        }
    }
    Ok(())
}

struct Run {
    info: RunInfo,
    records: Vec<(u32, Vec<Record>)>,
}

/// Reads every `.rgnt` file under `dir` (four levels deep) and summarizes them.
///
/// # Errors
/// [`SummaryError::Folder`] when `dir` itself does not read. Files that do not read are listed in
/// [`Summary::skipped`].
pub fn summarize_dir(dir: &Path) -> Result<Summary, SummaryError> {
    let mut paths = Vec::new();
    collect(dir, 0, &mut paths).map_err(|source| SummaryError::Folder {
        path: dir.to_path_buf(),
        source,
    })?;
    paths.sort();
    let mut files = Vec::with_capacity(paths.len());
    let mut skipped = Vec::new();
    for path in paths {
        let rel = path
            .strip_prefix(dir)
            .unwrap_or(&path)
            .display()
            .to_string()
            .replace('\\', "/");
        match std::fs::read(&path) {
            Ok(bytes) => files.push((rel, bytes)),
            Err(e) => skipped.push(SkippedFile {
                file: rel,
                error: e.to_string(),
            }),
        }
    }
    let mut summary = summarize_bytes(files.iter().map(|(n, b)| (n.as_str(), b.as_slice())));
    summary.skipped.extend(skipped);
    summary.skipped.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(summary)
}

/// Summarizes already-read files, given as (name, bytes).
pub fn summarize_bytes<'a>(files: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Summary {
    let mut runs: BTreeMap<(u8, u64), Run> = BTreeMap::new();
    let mut skipped = Vec::new();
    for (name, bytes) in files {
        let out = match format::decode(bytes) {
            Ok(out) => out,
            Err(e) => {
                skipped.push(SkippedFile {
                    file: name.to_owned(),
                    error: e.to_string(),
                });
                continue;
            }
        };
        let h = &out.header;
        let role_key = match h.role {
            Role::Server => 0,
            Role::Relay => 1,
            Role::Client => 2,
        };
        let run = runs.entry((role_key, h.run_id)).or_insert_with(|| Run {
            info: RunInfo {
                role: h.role.name().to_owned(),
                run_id: format!("{:016x}", h.run_id),
                label: h.label.clone(),
                start_unix_ms: h.start_unix_ms,
                files: 0,
                first_seq: h.seq,
                seconds: 0,
                events: 0,
                truncated_files: 0,
            },
            records: Vec::new(),
        });
        run.info.files += 1;
        run.info.first_seq = run.info.first_seq.min(h.seq);
        run.info.truncated_files += u32::from(out.truncated);
        run.records.push((h.seq, out.records));
    }

    let origin = runs
        .values()
        .map(|r| r.info.start_unix_ms)
        .filter(|&s| s != 0)
        .min()
        .unwrap_or(0);
    let mut minutes: BTreeMap<u32, MinuteRow> = BTreeMap::new();
    let mut reasons: BTreeMap<String, u32> = BTreeMap::new();
    let mut infos = Vec::with_capacity(runs.len());
    for (_, mut run) in runs {
        run.records.sort_by_key(|(seq, _)| *seq);
        let base = if run.info.start_unix_ms == 0 {
            0
        } else {
            run.info.start_unix_ms - origin
        };
        for (_, records) in &run.records {
            for record in records {
                let t = match record {
                    Record::Server(s) => s.t_ms,
                    Record::Relay(s) => s.t_ms,
                    Record::Client(s) => s.t_ms,
                    Record::Event(e) => e.t_ms,
                };
                let minute = u32::try_from(base.saturating_add(t) / 60_000).unwrap_or(u32::MAX);
                let row = minutes.entry(minute).or_insert_with(|| MinuteRow {
                    minute,
                    ..MinuteRow::default()
                });
                if matches!(record, Record::Event(_)) {
                    run.info.events += 1;
                } else {
                    run.info.seconds += 1;
                }
                fold(row, record, &mut reasons);
            }
        }
        infos.push(run.info);
    }
    let mut minutes: Vec<MinuteRow> = minutes.into_values().collect();
    for row in &mut minutes {
        if row.rtt_rows > 0 {
            row.rtt_ms_mean = (row.rtt_sum / row.rtt_rows as f64) as f32;
        }
    }
    let worst = METRICS
        .iter()
        .map(|(name, _)| {
            let mut ranked: Vec<WorstMinute> = minutes
                .iter()
                .map(|r| WorstMinute {
                    minute: r.minute,
                    value: metric(r, name),
                })
                .filter(|w| w.value > 0.0)
                .collect();
            ranked.sort_by(|a, b| b.value.total_cmp(&a.value).then(a.minute.cmp(&b.minute)));
            ranked.truncate(WORST_PER_METRIC);
            WorstList {
                metric: (*name).to_owned(),
                minutes: ranked,
            }
        })
        .collect();
    let mut reasons: Vec<(String, u32)> = reasons.into_iter().collect();
    reasons.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Summary {
        runs: infos,
        skipped,
        minutes,
        worst,
        reasons,
    }
}

fn fold(row: &mut MinuteRow, record: &Record, reasons: &mut BTreeMap<String, u32>) {
    match record {
        Record::Server(s) => {
            row.server_seconds += 1;
            row.peak_clients = row
                .peak_clients
                .max(u32::try_from(s.clients.len()).unwrap_or(u32::MAX));
            row.ticks += u64::from(s.ticks);
            row.tick_ms_p95 = row.tick_ms_p95.max(s.tick_ms_p95);
            row.tick_ms_max = row.tick_ms_max.max(s.tick_ms_max);
            row.overruns = row.overruns.saturating_add(s.overruns);
            for c in &s.clients {
                row.rtt_sum += f64::from(c.rtt_ms);
                row.rtt_rows += 1;
                row.rtt_ms_p95_max = row.rtt_ms_p95_max.max(c.rtt_p95_ms.max(c.rtt_ms));
                row.loss_max = row.loss_max.max(c.loss_out.max(c.loss_in));
                row.jitter_ms_max = row.jitter_ms_max.max(c.jitter_ms);
                row.bytes_in += u64::from(c.bytes_in);
                row.bytes_out += u64::from(c.bytes_out);
                if c.update_age_ms != u32::MAX {
                    row.update_age_ms_max = row.update_age_ms_max.max(c.update_age_ms);
                }
                row.send_queue_max = row.send_queue_max.max(c.send_queue);
            }
        }
        Record::Relay(s) => {
            row.relay_seconds += 1;
            row.peak_sessions = row.peak_sessions.max(s.sessions);
            row.relay_bytes += s.bytes_forwarded;
            row.relay_drops += u64::from(s.drops);
        }
        Record::Client(s) => {
            row.client_seconds += 1;
            row.corrections += u64::from(s.corrections);
            row.snaps += u64::from(s.snaps);
            row.rubber_bands += u64::from(s.rubber_bands);
            row.frame_ms_p95 = row.frame_ms_p95.max(s.frame_ms_p95);
            row.frame_ms_max = row.frame_ms_max.max(s.frame_ms_max);
        }
        Record::Event(e) => match &e.kind {
            EventKind::Connect { .. } => row.connects += 1,
            EventKind::Disconnect { reason, .. } => {
                row.disconnects += 1;
                *reasons.entry(format!("disconnect:{reason}")).or_default() += 1;
            }
            EventKind::Kick { reason, .. } => {
                row.kicks += 1;
                *reasons.entry(format!("kick:{reason}")).or_default() += 1;
            }
            EventKind::Resync { .. } => row.resyncs += 1,
            EventKind::Desync { .. } => row.desyncs += 1,
            EventKind::Migration { .. } => row.migrations += 1,
            EventKind::Reconnect { .. } => row.reconnects += 1,
            EventKind::Refused { reason } => {
                row.refused += 1;
                *reasons.entry(format!("refused:{reason}")).or_default() += 1;
            }
            EventKind::RelayOpen { .. }
            | EventKind::RelayClose { .. }
            | EventKind::Snap { .. }
            | EventKind::Mark { .. } => {}
        },
    }
}

impl Summary {
    /// The summary as a plain-text report: runs, worst minutes, reasons, then the minute table.
    pub fn to_table(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "runs");
        let _ = writeln!(
            s,
            "  {:<7} {:<16} {:>5} {:>8} {:>7} {:>5}  label",
            "role", "run", "files", "seconds", "events", "trunc"
        );
        for r in &self.runs {
            let _ = writeln!(
                s,
                "  {:<7} {:<16} {:>5} {:>8} {:>7} {:>5}  {}",
                r.role, r.run_id, r.files, r.seconds, r.events, r.truncated_files, r.label
            );
        }
        for k in &self.skipped {
            let _ = writeln!(s, "  skipped {}: {}", k.file, k.error);
        }
        let _ = writeln!(s, "\nworst minutes");
        for (list, (_, what)) in self.worst.iter().zip(METRICS) {
            let _ = write!(s, "  {:<13} {:<32}", list.metric, what);
            if list.minutes.is_empty() {
                let _ = write!(s, " -");
            }
            for w in &list.minutes {
                let _ = write!(s, " m{}={}", w.minute, fmt_value(w.value));
            }
            let _ = writeln!(s);
        }
        if !self.reasons.is_empty() {
            let _ = writeln!(s, "\nreasons");
            for (reason, n) in &self.reasons {
                let _ = writeln!(s, "  {n:>5}  {reason}");
            }
        }
        let _ = writeln!(s, "\nminutes");
        let _ = writeln!(
            s,
            "  {:>4} {:>4} {:>7} {:>7} {:>5} {:>7} {:>7} {:>5} {:>9} {:>9} {:>5} {:>9} {:>5} {:>5} {:>7} {:>7} {:>3} {:>3} {:>3} {:>3}",
            "min",
            "cli",
            "tickp95",
            "tickmax",
            "over",
            "rttavg",
            "rttp95",
            "loss%",
            "kB_in",
            "kB_out",
            "sess",
            "relay_kB",
            "drops",
            "corr",
            "frm95",
            "frmmax",
            "con",
            "dis",
            "kik",
            "dsy"
        );
        for m in &self.minutes {
            let _ = writeln!(
                s,
                "  {:>4} {:>4} {:>7.2} {:>7.2} {:>5} {:>7.1} {:>7.1} {:>5.1} {:>9} {:>9} {:>5} {:>9} {:>5} {:>5} {:>7.2} {:>7.2} {:>3} {:>3} {:>3} {:>3}",
                m.minute,
                m.peak_clients,
                m.tick_ms_p95,
                m.tick_ms_max,
                m.overruns,
                m.rtt_ms_mean,
                m.rtt_ms_p95_max,
                m.loss_max * 100.0,
                m.bytes_in / 1000,
                m.bytes_out / 1000,
                m.peak_sessions,
                m.relay_bytes / 1000,
                m.relay_drops,
                m.corrections,
                m.frame_ms_p95,
                m.frame_ms_max,
                m.connects,
                m.disconnects,
                m.kicks,
                m.desyncs + m.resyncs
            );
        }
        s
    }
}

fn fmt_value(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{v:.0}")
    } else {
        format!("{v:.2}")
    }
}
