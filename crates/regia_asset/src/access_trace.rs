// SPDX-License-Identifier: MPL-2.0
//! Opt-in asset I/O diagnostics (ADR-8160, ADR-11555).
//!
//! Set `REGIA_ASSET_TRACE` to an append-only log path before starting the process.
//! Unset or empty disables tracing. Configuration is sampled on first use, including
//! [`snapshot`]. Set `REGIA_ASSET_TRACE_MAX_BYTES` to override the per-file rotation cap
//! (default [`DEFAULT_MAX_FILE_BYTES`]; `0` disables rotation) and `REGIA_ASSET_TRACE_MAX_FILES`
//! to set how many rotated generations (`.1`..`.N`) are retained (default
//! [`DEFAULT_MAX_ROTATED_FILES`]). Rotation is driven purely by the written byte counter, never
//! a clock. Sink failures never replace an asset result. See `book/agents/asset-access-trace.md`
//! for coverage and the diagnostic text syntax.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use parking_lot::Mutex;
use serde::Serialize;

/// Maximum recent rows retained in memory; the file receives every row until a sink error.
pub const RECENT_CAPACITY: usize = 256;
/// Maximum UTF-8 bytes retained per diagnostic path in the in-memory view.
pub const RECENT_PATH_BYTES: usize = 4096;
/// Default byte cap per log file before counter-based rotation (16 MiB). Set
/// `REGIA_ASSET_TRACE_MAX_BYTES=0` to disable rotation.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Default number of rotated log generations retained (`.1` through `.4`).
pub const DEFAULT_MAX_ROTATED_FILES: u32 = 4;
/// Upper bound on `REGIA_ASSET_TRACE_MAX_FILES` so a misconfigured environment cannot spin.
const MAX_ROTATED_FILES_CAP: u32 = 100;

/// One completed asset access, in process-local completion order.
#[derive(Clone, Debug, Serialize)]
pub struct AccessEvent {
    /// One-based sequence number within this process (saturating).
    pub sequence: u64,
    /// `ok`, `miss` (not found or not a directory), or `err` (any other failure).
    pub outcome: &'static str,
    /// `open` (loose read or pak open), `pak` (payload), `resolve` (manifest lookup),
    /// `manifest` (manifest file read), `vfs` (platform VFS read/stream), or `stat` (existence probe).
    pub operation: &'static str,
    /// Absolute loose-file path, pak name plus `#` and asset id, VFS path, or logical manifest path.
    pub path: String,
    /// The recent view shortened the path; the log still receives its full display text.
    pub path_truncated: bool,
}

/// Read-only view of the process trace. Querying never reads the log file.
#[derive(Clone, Debug, Default, Serialize)]
pub struct AccessTraceSnapshot {
    /// A nonempty `REGIA_ASSET_TRACE` was configured, even if opening it failed.
    pub enabled: bool,
    /// The sink is open and has not reported a write or rotation failure.
    pub sink_available: bool,
    /// `asset_trace_open`, `asset_trace_write`, or `asset_trace_rotate`; `None` when healthy.
    pub sink_error: Option<&'static str>,
    /// Number of completed traced operations (saturating).
    pub total: u64,
    /// Number of full rows successfully written to the sink (saturating).
    pub written: u64,
    /// Rows evicted from the bounded recent view (saturating).
    pub evicted: u64,
    /// Number of byte-cap log rotations completed in this process (saturating).
    pub rotations: u64,
    /// Configured byte cap per log file (`0` when rotation is disabled or tracing is off).
    pub max_bytes: u64,
    /// Newest requested rows, in ascending sequence order; at most [`RECENT_CAPACITY`].
    pub events: Vec<AccessEvent>,
}

struct Trace {
    path: PathBuf,
    file: Option<File>,
    bytes_in_file: u64,
    max_bytes: u64,
    max_files: u32,
    rotations: u64,
    error: Option<&'static str>,
    total: u64,
    written: u64,
    recent: VecDeque<AccessEvent>,
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn env_max_files() -> u32 {
    std::env::var("REGIA_ASSET_TRACE_MAX_FILES")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_MAX_ROTATED_FILES)
        .clamp(1, MAX_ROTATED_FILES_CAP)
}

fn rotated_path(base: &Path, index: u32) -> PathBuf {
    let mut name = OsString::from(base.as_os_str());
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

/// Rotates `trace.path` -> `trace.path.1` (shifting older generations up to `max_files`) and
/// opens a fresh active file. Purely counter-driven; no clocks.
fn rotate_sink(trace: &mut Trace) -> io::Result<()> {
    // Drop the open handle before renaming (required on Windows).
    trace.file = None;
    let oldest = rotated_path(&trace.path, trace.max_files);
    if let Err(err) = std::fs::remove_file(&oldest)
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(err);
    }
    for generation in (1..trace.max_files).rev() {
        let from = rotated_path(&trace.path, generation);
        let to = rotated_path(&trace.path, generation + 1);
        if let Err(err) = std::fs::rename(&from, &to)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(err);
        }
    }
    std::fs::rename(&trace.path, rotated_path(&trace.path, 1))?;
    let fresh = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&trace.path)?;
    trace.file = Some(fresh);
    trace.bytes_in_file = 0;
    trace.rotations = trace.rotations.saturating_add(1);
    Ok(())
}

fn trace() -> Option<&'static Mutex<Trace>> {
    static TRACE: OnceLock<Option<Mutex<Trace>>> = OnceLock::new();
    TRACE
        .get_or_init(|| {
            let path = PathBuf::from(std::env::var_os("REGIA_ASSET_TRACE").filter(|s| !s.is_empty())?);
            let max_bytes = env_u64("REGIA_ASSET_TRACE_MAX_BYTES", DEFAULT_MAX_FILE_BYTES);
            let max_files = env_max_files();
            let (file, bytes_in_file, error) = match OpenOptions::new().create(true).append(true).open(&path)
            {
                Ok(file) => {
                    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                    (Some(file), len, None)
                }
                Err(_) => (None, 0, Some("asset_trace_open")),
            };
            Some(Mutex::new(Trace {
                path,
                file,
                bytes_in_file,
                max_bytes,
                max_files,
                rotations: 0,
                error,
                total: 0,
                written: 0,
                recent: VecDeque::with_capacity(RECENT_CAPACITY),
            }))
        })
        .as_ref()
}

/// Whether `REGIA_ASSET_TRACE` is configured in this process.
fn is_enabled() -> bool {
    trace().is_some()
}

/// Installs the `regia_platform::Vfs` observer so platform VFS reads and existence probes enter
/// the asset access trace when `REGIA_ASSET_TRACE` is enabled (ADR-11555). Idempotent; called
/// automatically by [`crate::AssetServer::open`], [`crate::AssetPlugin`], and [`snapshot`].
pub fn install_vfs_hook() {
    let _ = regia_platform::set_access_observer(regia_platform::VfsAccessObserver {
        is_enabled,
        record: note_vfs,
    });
}

/// Returns up to `limit` recent events (clamped to [`RECENT_CAPACITY`]).
///
/// Disabled tracing returns an empty snapshot without opening a file. A zero limit
/// reports counters only. This call does not itself produce a trace row.
#[must_use]
pub fn snapshot(limit: usize) -> AccessTraceSnapshot {
    install_vfs_hook();
    let Some(trace) = trace() else {
        return AccessTraceSnapshot::default();
    };
    let trace = trace.lock();
    AccessTraceSnapshot {
        enabled: true,
        sink_available: trace.file.is_some(),
        sink_error: trace.error,
        total: trace.total,
        written: trace.written,
        evicted: trace.total.saturating_sub(trace.recent.len() as u64),
        rotations: trace.rotations,
        max_bytes: trace.max_bytes,
        events: trace
            .recent
            .iter()
            .skip(trace.recent.len().saturating_sub(limit))
            .cloned()
            .collect(),
    }
}

fn record(operation: &'static str, outcome: &'static str, path: impl FnOnce() -> String) {
    let Some(trace) = trace() else { return };
    let _span = tracing::debug_span!("asset_access_trace", operation).entered();
    let mut path = path();
    let mut trace = trace.lock();
    trace.total = trace.total.saturating_add(1);
    // String Debug escapes line breaks, quotes and control characters. Build one row
    // before write_all; the mutex serializes threads, not independent processes.
    if trace.file.is_some() {
        let line = format!("{outcome} {operation} {path:?}\n");
        let line_bytes = line.len() as u64;
        if trace.max_bytes > 0
            && trace.bytes_in_file > 0
            && trace.bytes_in_file.saturating_add(line_bytes) > trace.max_bytes
            && rotate_sink(&mut trace).is_err()
        {
            trace.file = None;
            trace.error = Some("asset_trace_rotate");
        }
        if let Some(file) = trace.file.as_mut() {
            match file.write_all(line.as_bytes()) {
                Ok(()) => {
                    trace.written = trace.written.saturating_add(1);
                    trace.bytes_in_file = trace.bytes_in_file.saturating_add(line_bytes);
                }
                Err(_) => {
                    trace.file = None;
                    trace.error = Some("asset_trace_write");
                }
            }
        }
    }
    let path_truncated = path.len() > RECENT_PATH_BYTES;
    if path_truncated {
        // Allocate the bounded prefix: truncate alone would retain an arbitrarily
        // large caller-supplied path allocation in every history slot.
        path = path[..path.floor_char_boundary(RECENT_PATH_BYTES)].to_owned();
    }
    let sequence = trace.total;
    if trace.recent.len() == RECENT_CAPACITY {
        trace.recent.pop_front();
    }
    trace.recent.push_back(AccessEvent {
        sequence,
        operation,
        outcome,
        path,
        path_truncated,
    });
}

fn io_outcome(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => "miss",
        _ => "err",
    }
}

fn display_path(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub(crate) fn note_io<T>(path: &Path, result: &io::Result<T>) {
    record("open", result.as_ref().err().map_or("ok", io_outcome), || {
        display_path(path)
    });
}

pub(crate) fn note_manifest<T>(path: &Path, result: &io::Result<T>) {
    record("manifest", result.as_ref().err().map_or("ok", io_outcome), || {
        display_path(path)
    });
}

fn note_vfs(operation: &'static str, outcome: &'static str, path: &str) {
    record(operation, outcome, || path.to_owned());
}

pub(crate) fn note_pak<T>(path: &str, id: crate::AssetId, result: &Result<T, crate::PakError>) {
    let outcome = match result {
        Ok(_) => "ok",
        Err(crate::PakError::NotFound(_)) => "miss",
        Err(crate::PakError::Io(error)) => io_outcome(error),
        Err(_) => "err",
    };
    record("pak", outcome, || format!("{path}#{id}"));
}

pub(crate) fn note_resolve(path: &str, found: bool) {
    record("resolve", if found { "ok" } else { "miss" }, || path.to_owned());
}
