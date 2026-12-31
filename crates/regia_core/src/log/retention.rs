// SPDX-License-Identifier: MPL-2.0
//! Peer-log retention: session count, total bytes, file size, line length, and scan work.
//!
//! Automatic prune removes only completed, inactive session directories this logger owns.
//! A live lease, a session without `clean`, export evidence, `unclean-*` reports,
//! `pending-*` staging, unknown files, and symlinks stay on disk. When those preserved
//! bytes still exceed the cap, session creation fails instead of deleting them.
//!
//! Checkpoint row bytes are unchanged. Segment order lives in `segments.manifest` and
//! per-file `.meta` sidecars (ADR-8552).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use super::session::UncleanSession;

/// `logs.read` target for retention counters. Distinct from the async-writer target.
pub const RETENTION_TARGET: &str = "regia_core::log::retention";

/// Project overlay. Host overlay wins when both name a field.
pub const PROJECT_POLICY_FILE: &str = "log-retention.project.ron";

/// Host overlay. A present field replaces the project value and the session value.
pub const HOST_POLICY_FILE: &str = "log-retention.host.ron";

/// Bytes reserved for the session about to be created, including a small unclean report.
pub(super) const CREATE_RESERVE_BYTES: u64 = 4096;

/// Caps for how many peer sessions a log root keeps and how large each file may grow.
///
/// A zero `max_sessions` is kept: creating another session fails when any owned session
/// remains. A zero file, line, or scan cap is raised to the minimum that can hold one record
/// (`max_file_bytes` and `max_line_bytes` to 2, `max_scan_entries` to 1). Positive values
/// are kept, including a test cap of 40 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Owned session directories allowed in the root, including unclean and live ones.
    pub max_sessions: u64,
    /// Bytes of owned session directories plus `unclean-*` and `pending-*` evidence.
    pub max_total_bytes: u64,
    /// Bytes of one human segment or one checkpoint segment before the next segment opens.
    pub max_file_bytes: u64,
    /// Bytes of one human line, including its trailing newline.
    pub max_line_bytes: u64,
    /// Directory entries one recovery or prune scan may classify.
    pub max_scan_entries: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_sessions: 128,
            max_total_bytes: 256 * 1024 * 1024,
            max_file_bytes: 8 * 1024 * 1024,
            max_line_bytes: 8 * 1024,
            max_scan_entries: 4096,
        }
    }
}

impl RetentionPolicy {
    /// Raises a zero file, line, or scan cap so one record can be stored. Session count is unchanged.
    #[must_use]
    pub fn normalized(self) -> Self {
        Self {
            max_sessions: self.max_sessions,
            max_total_bytes: self.max_total_bytes,
            max_file_bytes: self.max_file_bytes.max(2),
            max_line_bytes: self.max_line_bytes.max(2),
            max_scan_entries: self.max_scan_entries.max(1),
        }
    }
}

/// Shared hook invoked with one session directory name.
pub type RetentionHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Callbacks a test uses to freeze prune and session creation at one interleaving.
///
/// `before_unlink` runs while the victim's `active.lock` is held. `after_session_dir` runs
/// after the new directory exists and before its lease is taken.
#[derive(Clone, Default)]
pub struct RetentionObserver {
    /// Called with the directory name immediately before that directory is removed.
    pub before_unlink: Option<RetentionHook>,
    /// Called with the directory name after `create_dir` and before the lease.
    pub after_session_dir: Option<RetentionHook>,
}

impl std::fmt::Debug for RetentionObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetentionObserver")
            .field("before_unlink", &self.before_unlink.is_some())
            .field("after_session_dir", &self.after_session_dir.is_some())
            .finish()
    }
}

/// Truncation and rotation counters for one open peer session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RetentionCounters {
    /// Human lines shortened so they fit the line and file caps.
    pub truncated_lines: u64,
    /// Human and checkpoint segments opened because the live file was full.
    pub rotations: u64,
}

/// Which layer supplied the winning retention fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetentionStatus {
    /// Caps after overlays and normalization.
    pub policy: RetentionPolicy,
    /// `default`, `session`, `project`, or `host`.
    pub layer: String,
    /// Owned session directories classified by this scan.
    pub owned_sessions: u64,
    /// Owned sessions plus `unclean-*` and `pending-*` bytes.
    pub total_bytes: u64,
    /// False when the scan stopped at `max_scan_entries`.
    pub scan_complete: bool,
    /// Root entries classified.
    pub entries_visited: u64,
    /// Names retained from those entries. Equal to `entries_visited`.
    pub names_retained: u64,
}

/// One session directory as prune and inspect see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionInspect {
    /// Directory name, `<session>-peer<id>`.
    pub name: String,
    /// Session identifier without the peer suffix.
    pub session: String,
    /// Peer id parsed from the directory name.
    pub peer: u32,
    /// `logger.meta` matches the directory and `ready` is present.
    pub owned: bool,
    /// The `ready` marker exists.
    pub ready: bool,
    /// The `clean` marker exists.
    pub clean: bool,
    /// `active.lock` is held by another opener.
    pub live: bool,
    /// A name starting with `export` is present in the directory.
    pub export: bool,
    /// File bytes under the directory, not following symlinks.
    pub bytes: u64,
    /// Owned, clean, inactive, and free of export evidence.
    pub eligible: bool,
}

/// What a prune pass deleted or would delete, and what it refused to touch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PruneReport {
    /// Sessions removed, or that a preview would remove.
    pub deleted: u64,
    /// Bytes of `deleted` sessions.
    pub deleted_bytes: u64,
    /// Directory names removed, oldest session name then peer id.
    pub deleted_names: Vec<String>,
    /// Owned sessions whose lease was busy.
    pub skipped_live: u64,
    /// Owned sessions with no `clean` marker.
    pub skipped_unclean: u64,
    /// Owned clean sessions held for export.
    pub skipped_export: u64,
    /// Root entries that are not owned sessions or retention evidence.
    pub skipped_unknown: u64,
    /// Root entries classified.
    pub entries_visited: u64,
    /// Names retained from those entries. Equal to `entries_visited`.
    pub names_retained: u64,
    /// False when the root or a byte walk hit the scan budget. Nothing is deleted.
    pub scan_complete: bool,
    /// True when preserved sessions still exceed the cap after every eligible delete.
    pub refused: bool,
    /// Every eligible directory name, oldest first, including ones left under the cap.
    pub eligible_order: Vec<String>,
}

/// Bounded recovery listing. `found` is set only when `complete` is true.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecoveryScan {
    /// Newest inactive older session without `clean`, when the scan saw every root entry.
    pub found: Option<UncleanSession>,
    /// False when another root entry existed past `entries_budget`.
    pub complete: bool,
    /// Root entries classified. The extra entry that proved the budget was exceeded is not counted.
    pub entries_visited: u64,
    /// `max_scan_entries` after normalization.
    pub entries_budget: u64,
    /// Names kept from the classified entries. Equal to `entries_visited`.
    pub names_retained: u64,
}

/// Clears the calling thread's metadata fault count on drop.
#[derive(Debug)]
pub struct MetadataFaultGuard {
    _private: (),
}

impl Drop for MetadataFaultGuard {
    fn drop(&mut self) {
        META_FAULTS.set(0);
    }
}

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static META_FAULTS: Cell<u64> = const { Cell::new(0) };
}

/// The next `count` atomic metadata publications on this thread fail with `StorageFull`.
///
/// The guard clears the counter on drop. Set it after `create` and before `finish` so session
/// creation's own metadata writes are not consumed. A failed publication does not rename the
/// destination, so `clean` stays absent.
#[must_use]
pub fn inject_metadata_failures(count: u64) -> MetadataFaultGuard {
    META_FAULTS.set(count);
    MetadataFaultGuard { _private: () }
}

fn consume_fault() -> bool {
    META_FAULTS.with(|cell| {
        let left = cell.get();
        if left == 0 {
            false
        } else {
            cell.set(left - 1);
            true
        }
    })
}

/// Shortens `text` to one physical line that fits both caps, including the newline added by the writer.
///
/// The returned string has no newline. When it is shortened it ends with `~` on a char boundary
/// and the tick prefix at the start is kept while it fits. A cap below 2 is treated as 2.
#[must_use]
pub fn fit_human_line(text: &str, max_line_bytes: u64, max_file_bytes: u64) -> (String, bool) {
    let cap = max_line_bytes.max(2).min(max_file_bytes.max(2));
    let room = usize::try_from(cap - 1).unwrap_or(usize::MAX);
    if text.len() <= room {
        return (text.to_owned(), false);
    }
    let end = text.floor_char_boundary(room.saturating_sub(1));
    let mut out = String::with_capacity(end + 1);
    out.push_str(&text[..end]);
    out.push('~');
    (out, true)
}

/// File bytes under `path`. Symlinks contribute their own length and are not followed.
///
/// # Errors
/// Returns the first directory or metadata error.
pub fn tree_bytes(path: &Path) -> io::Result<u64> {
    let mut left = u64::MAX / 4;
    tree_bytes_limited(path, &mut left)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::QuotaExceeded, "tree byte walk exceeded its budget"))
}

fn tree_bytes_limited(path: &Path, left: &mut u64) -> io::Result<Option<u64>> {
    if *left == 0 {
        return Ok(None);
    }
    *left -= 1;
    let meta = fs::symlink_metadata(path)?;
    let kind = meta.file_type();
    if kind.is_symlink() || kind.is_file() {
        return Ok(Some(meta.len()));
    }
    if !kind.is_dir() {
        return Ok(Some(0));
    }
    let mut total = 0u64;
    for item in fs::read_dir(path)? {
        let entry = item?;
        match tree_bytes_limited(&entry.path(), left)? {
            Some(n) => total = total.saturating_add(n),
            None => return Ok(None),
        }
    }
    Ok(Some(total))
}

/// Human segment bytes in manifest order.
///
/// Every segment must be a regular file directly inside `dir`: a manifest name that is absolute,
/// contains a path separator, `..` or a drive prefix, or names a symlink or a directory is
/// refused, and nothing outside the session directory is read.
///
/// # Errors
/// Returns an IO error from the manifest or a segment file, or `InvalidData` for a refused
/// segment name.
pub fn ordered_human(dir: &Path) -> io::Result<String> {
    read_segments(dir, None)
}

/// Checkpoint rows for `trace` in manifest order. The bytes are the original rows.
///
/// Segment names are confined to `dir` exactly as in [`ordered_human`].
///
/// # Errors
/// Returns an IO error from the manifest or a segment file, or `InvalidData` for a refused
/// segment name.
pub fn ordered_hash(dir: &Path, trace: &str) -> io::Result<String> {
    read_segments(dir, Some(trace))
}

fn read_segments(dir: &Path, trace: Option<&str>) -> io::Result<String> {
    let names = manifest_files(dir, trace)?;
    let mut out = String::new();
    for name in names {
        let path = segment_path(dir, &name)?;
        out.push_str(&fs::read_to_string(path)?);
    }
    Ok(out)
}

/// `dir/name` when `name` is one plain file name of a regular file in `dir`. A name that could
/// leave the directory (absolute, a separator, `.`/`..`, a Windows drive or stream `:`) or that
/// names a symlink or a non-file is `InvalidData`. The entry is checked with `symlink_metadata`,
/// so a symlink is never followed.
fn segment_path(dir: &Path, name: &str) -> io::Result<PathBuf> {
    let refused = |why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("segment name {name:?} refused: {why}"),
        )
    };
    let plain = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
        && matches!(
            Path::new(name).components().collect::<Vec<_>>().as_slice(),
            [std::path::Component::Normal(part)] if *part == std::ffi::OsStr::new(name)
        );
    if !plain {
        return Err(refused("not a file name inside the session directory"));
    }
    let path = dir.join(name);
    let meta = fs::symlink_metadata(&path)?;
    if !meta.file_type().is_file() {
        return Err(refused("not a regular file (symlinks are not followed)"));
    }
    Ok(path)
}

fn manifest_files(dir: &Path, trace: Option<&str>) -> io::Result<Vec<String>> {
    let path = dir.join("segments.manifest");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(fallback_files(dir, trace));
        }
        Err(error) => return Err(error),
    };
    let mut names = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        match (trace, parts.next()) {
            (None, Some("human")) => {
                let _seq = parts.next();
                if let Some(file) = parts.next() {
                    names.push(file.to_owned());
                }
            }
            (Some(wanted), Some("hash")) => {
                let row_trace = parts.next();
                let _seq = parts.next();
                if row_trace == Some(wanted)
                    && let Some(file) = parts.next()
                {
                    names.push(file.to_owned());
                }
            }
            _ => {}
        }
    }
    Ok(names)
}

/// The newest closed segment of `session.log`, from the file names. For a directory whose live file
/// is gone.
pub(super) fn newest_closed_human(dir: &Path) -> Option<String> {
    fallback_files(dir, None)
        .into_iter()
        .rfind(|name| name != "session.log")
}

fn fallback_files(dir: &Path, trace: Option<&str>) -> Vec<String> {
    let mut numbered = Vec::new();
    let mut live = None;
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        match trace {
            None if name == "session.log" => live = Some(name),
            None if name.starts_with("session.") && name.ends_with(".log") => numbered.push(name),
            Some(trace) if name == format!("{trace}.hash") => live = Some(name),
            Some(trace) if name.starts_with(&format!("{trace}.")) && name.ends_with(".hash") => {
                numbered.push(name);
            }
            _ => {}
        }
    }
    numbered.sort();
    if let Some(live) = live {
        numbered.push(live);
    }
    numbered
}

/// Loads `base`, then `log-retention.project.ron`, then `log-retention.host.ron`.
///
/// A missing file is not an overlay. An invalid file is an error. A file whose every field is
/// absent does not change the winning layer. The returned policy is normalized.
///
/// # Errors
/// Returns an IO error, or `InvalidData` when a present overlay is not RON of this shape.
pub fn effective_policy(root: &Path, base: RetentionPolicy) -> io::Result<(RetentionPolicy, String)> {
    let mut policy = base;
    let mut layer = if base == RetentionPolicy::default() {
        "default"
    } else {
        "session"
    };
    if let Some(overlay) = read_overlay(root, PROJECT_POLICY_FILE)?
        && overlay.any()
    {
        policy = overlay.apply(policy);
        layer = "project";
    }
    if let Some(overlay) = read_overlay(root, HOST_POLICY_FILE)?
        && overlay.any()
    {
        policy = overlay.apply(policy);
        layer = "host";
    }
    Ok((policy.normalized(), layer.to_owned()))
}

/// Census of the log root. Does not delete.
///
/// # Errors
/// Returns an IO or policy-file error. An incomplete scan is `Ok` with `scan_complete: false`.
pub fn retention_status(root: &Path, base: RetentionPolicy) -> io::Result<RetentionStatus> {
    let (policy, layer) = effective_policy(root, base)?;
    let census = census(root, &policy)?;
    Ok(RetentionStatus {
        policy,
        layer,
        owned_sessions: census.owned.len() as u64,
        total_bytes: census.total_bytes,
        scan_complete: census.complete,
        entries_visited: census.entries_visited,
        names_retained: census.names_retained,
    })
}

/// Classifies session directories. `session_filter` matches a directory name or a session id.
///
/// # Errors
/// Returns an IO error from the listing. An incomplete root scan returns the sessions classified
/// before the budget and does not invent the rest.
pub fn inspect_sessions(
    root: &Path,
    session_filter: Option<&str>,
    policy: &RetentionPolicy,
) -> io::Result<Vec<SessionInspect>> {
    let policy = policy.normalized();
    let census = census(root, &policy)?;
    let mut rows = Vec::new();
    for session in census.owned {
        if let Some(filter) = session_filter
            && filter != session.name
            && filter != session.session
        {
            continue;
        }
        rows.push(session.inspect());
    }
    rows.sort_by(|a, b| a.session.cmp(&b.session).then(a.peer.cmp(&b.peer)));
    Ok(rows)
}

/// Selects sessions a prune would remove and does not delete them.
///
/// # Errors
/// Returns an IO error from the listing. An incomplete scan selects nothing.
pub fn prune_preview(root: &Path, policy: RetentionPolicy) -> io::Result<PruneReport> {
    prune_inner(root, policy, 0, 0, &RetentionObserver::default(), false)
}

/// Removes eligible sessions until both caps hold, then stops.
///
/// # Errors
/// Returns an IO error from the listing or a removal. An incomplete scan removes nothing.
pub fn prune(root: &Path, policy: RetentionPolicy) -> io::Result<PruneReport> {
    prune_observed(root, policy, &RetentionObserver::default())
}

/// `prune` with interleaving callbacks.
///
/// # Errors
/// Returns an IO error from the listing or a removal.
pub fn prune_observed(
    root: &Path,
    policy: RetentionPolicy,
    observer: &RetentionObserver,
) -> io::Result<PruneReport> {
    prune_inner(root, policy, 0, 0, observer, true)
}

/// Prunes eligible sessions, reserving one session and `CREATE_RESERVE_BYTES` for the new directory.
///
/// # Errors
/// `QuotaExceeded` when the scan is incomplete (`recovery scan incomplete`) or preserved
/// evidence still exceeds the cap (`retention_refused`).
pub(super) fn enforce_on_create(
    root: &Path,
    policy: &RetentionPolicy,
    observer: &RetentionObserver,
) -> io::Result<()> {
    let report = prune_inner(root, *policy, 1, CREATE_RESERVE_BYTES, observer, true)?;
    if !report.scan_complete {
        return Err(io::Error::new(
            io::ErrorKind::QuotaExceeded,
            "recovery scan incomplete",
        ));
    }
    if report.refused {
        return Err(io::Error::new(io::ErrorKind::QuotaExceeded, "retention_refused"));
    }
    Ok(())
}

fn prune_inner(
    root: &Path,
    policy: RetentionPolicy,
    extra_sessions: u64,
    extra_bytes: u64,
    observer: &RetentionObserver,
    apply: bool,
) -> io::Result<PruneReport> {
    let _span = tracing::trace_span!("peer_log_prune").entered();
    let policy = policy.normalized();
    let census = census(root, &policy)?;
    let mut report = PruneReport {
        deleted: 0,
        deleted_bytes: 0,
        deleted_names: Vec::new(),
        skipped_live: census.skipped_live,
        skipped_unclean: census.skipped_unclean,
        skipped_export: census.skipped_export,
        skipped_unknown: census.skipped_unknown,
        entries_visited: census.entries_visited,
        names_retained: census.names_retained,
        scan_complete: census.complete,
        refused: false,
        eligible_order: census
            .eligible
            .iter()
            .map(|session| session.name.clone())
            .collect(),
    };
    if !census.complete {
        push_prune_line(&report);
        return Ok(report);
    }
    let mut sessions_left = census.owned.len() as u64;
    let mut bytes_left = census.total_bytes;
    let mut plan = Vec::new();
    for session in &census.eligible {
        let over_count = sessions_left.saturating_add(extra_sessions) > policy.max_sessions;
        let over_bytes = bytes_left.saturating_add(extra_bytes) > policy.max_total_bytes;
        if !over_count && !over_bytes {
            break;
        }
        sessions_left = sessions_left.saturating_sub(1);
        bytes_left = bytes_left.saturating_sub(session.bytes);
        plan.push(session);
    }
    report.refused = sessions_left.saturating_add(extra_sessions) > policy.max_sessions
        || bytes_left.saturating_add(extra_bytes) > policy.max_total_bytes;
    if apply {
        for session in plan {
            match try_remove(session, observer)? {
                RemoveOutcome::Removed(bytes) => {
                    report.deleted += 1;
                    report.deleted_bytes = report.deleted_bytes.saturating_add(bytes);
                    report.deleted_names.push(session.name.clone());
                }
                RemoveOutcome::SkipLive => report.skipped_live += 1,
                RemoveOutcome::SkipUnclean => report.skipped_unclean += 1,
                RemoveOutcome::SkipExport => report.skipped_export += 1,
                RemoveOutcome::SkipUnknown => report.skipped_unknown += 1,
            }
        }
    } else {
        report.deleted = plan.len() as u64;
        report.deleted_bytes = plan
            .iter()
            .fold(0u64, |sum, session| sum.saturating_add(session.bytes));
        report.deleted_names = plan.iter().map(|session| session.name.clone()).collect();
    }
    push_prune_line(&report);
    Ok(report)
}

fn push_prune_line(report: &PruneReport) {
    super::ring::push(
        "INFO",
        RETENTION_TARGET,
        format!(
            "retention deleted={} deleted_bytes={} scan_complete={} refused={} entries_visited={}",
            report.deleted,
            report.deleted_bytes,
            u8::from(report.scan_complete),
            u8::from(report.refused),
            report.entries_visited
        ),
    );
}

enum RemoveOutcome {
    Removed(u64),
    SkipLive,
    SkipUnclean,
    SkipExport,
    SkipUnknown,
}

fn try_remove(session: &OwnedSession, observer: &RetentionObserver) -> io::Result<RemoveOutcome> {
    if !session_still_eligible(&session.path)? {
        if lease_is_live(&session.path)? {
            return Ok(RemoveOutcome::SkipLive);
        }
        if has_export(&session.path)? {
            return Ok(RemoveOutcome::SkipExport);
        }
        if !is_regular_file(&session.path.join("clean"))? {
            return Ok(RemoveOutcome::SkipUnclean);
        }
        return Ok(RemoveOutcome::SkipUnknown);
    }
    // Each lease is released when its scope ends (a block, not `drop`: on wasm32 `File` has no `Drop`
    // impl and clippy's `drop_non_drop` rejects the call, ADR-11334).
    {
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .open(session.path.join("active.lock"))?;
        match super::platform::try_lease(&lease) {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(RemoveOutcome::SkipLive),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        if let Some(callback) = &observer.before_unlink {
            callback(&session.name);
        }
    }
    {
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .open(session.path.join("active.lock"))?;
        match super::platform::try_lease(&lease) {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(RemoveOutcome::SkipLive),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    let bytes = session.bytes;
    fs::remove_dir_all(&session.path)?;
    Ok(RemoveOutcome::Removed(bytes))
}

fn session_still_eligible(path: &Path) -> io::Result<bool> {
    Ok(owner_matches(path)?
        && is_regular_file(&path.join("ready"))?
        && is_regular_file(&path.join("clean"))?
        && is_regular_file(&path.join("active.lock"))?
        && !has_export(path)?
        && !lease_is_live(path)?)
}

fn lease_is_live(path: &Path) -> io::Result<bool> {
    let lock_path = path.join("active.lock");
    if !is_regular_file(&lock_path)? {
        return Ok(false);
    }
    let file = OpenOptions::new().read(true).write(true).open(lock_path)?;
    match super::platform::try_lease(&file) {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

struct Census {
    complete: bool,
    entries_visited: u64,
    names_retained: u64,
    owned: Vec<OwnedSession>,
    eligible: Vec<OwnedSession>,
    total_bytes: u64,
    skipped_live: u64,
    skipped_unclean: u64,
    skipped_export: u64,
    skipped_unknown: u64,
}

#[derive(Clone)]
struct OwnedSession {
    name: String,
    session: String,
    peer: u32,
    path: PathBuf,
    bytes: u64,
    clean: bool,
    live: bool,
    export: bool,
    ready: bool,
    owned: bool,
}

impl OwnedSession {
    fn inspect(&self) -> SessionInspect {
        SessionInspect {
            name: self.name.clone(),
            session: self.session.clone(),
            peer: self.peer,
            owned: self.owned,
            ready: self.ready,
            clean: self.clean,
            live: self.live,
            export: self.export,
            bytes: self.bytes,
            eligible: self.owned && self.clean && !self.live && !self.export,
        }
    }
}

fn census(root: &Path, policy: &RetentionPolicy) -> io::Result<Census> {
    let listed = list_root(root, policy.max_scan_entries)?;
    let mut census = Census {
        complete: listed.complete,
        entries_visited: listed.entries_visited,
        names_retained: listed.names_retained,
        owned: Vec::new(),
        eligible: Vec::new(),
        total_bytes: 0,
        skipped_live: 0,
        skipped_unclean: 0,
        skipped_export: 0,
        skipped_unknown: 0,
    };
    if !listed.complete {
        return Ok(census);
    }
    let mut byte_budget = policy.max_scan_entries;
    for entry in &listed.entries {
        if entry.is_symlink || !entry.is_dir {
            census.skipped_unknown += 1;
            continue;
        }
        let folded = entry.name.to_ascii_lowercase();
        if folded.starts_with("unclean-") || folded.starts_with("pending-") {
            match tree_bytes_limited(&entry.path, &mut byte_budget)? {
                Some(bytes) => census.total_bytes = census.total_bytes.saturating_add(bytes),
                None => {
                    census.complete = false;
                    return Ok(census);
                }
            }
            continue;
        }
        let Some((session, peer)) = split_peer_dir(&entry.name) else {
            census.skipped_unknown += 1;
            continue;
        };
        let ready = is_regular_file(&entry.path.join("ready"))?;
        let clean = is_regular_file(&entry.path.join("clean"))?;
        let owned = ready && owner_matches(&entry.path)?;
        if !owned {
            census.skipped_unknown += 1;
            continue;
        }
        let export = has_export(&entry.path)?;
        let live = lease_is_live(&entry.path)?;
        let bytes = match tree_bytes_limited(&entry.path, &mut byte_budget)? {
            Some(bytes) => bytes,
            None => {
                census.complete = false;
                return Ok(census);
            }
        };
        census.total_bytes = census.total_bytes.saturating_add(bytes);
        if live {
            census.skipped_live += 1;
        } else if !clean {
            census.skipped_unclean += 1;
        } else if export {
            census.skipped_export += 1;
        }
        let row = OwnedSession {
            name: entry.name.clone(),
            session,
            peer,
            path: entry.path.clone(),
            bytes,
            clean,
            live,
            export,
            ready,
            owned,
        };
        if row.clean && !row.live && !row.export {
            census.eligible.push(row.clone());
        }
        census.owned.push(row);
    }
    census
        .eligible
        .sort_by(|a, b| a.session.cmp(&b.session).then(a.peer.cmp(&b.peer)));
    Ok(census)
}

fn split_peer_dir(name: &str) -> Option<(String, u32)> {
    let (session, peer) = name.rsplit_once("-peer")?;
    if peer.is_empty() || !peer.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let peer = peer.parse::<u32>().ok()?;
    if super::session::validate_session(session).is_err() {
        return None;
    }
    Some((session.to_owned(), peer))
}

fn owner_matches(dir: &Path) -> io::Result<bool> {
    let path = dir.join("logger.meta");
    if !is_regular_file(&path)? {
        return Ok(false);
    }
    let text = fs::read_to_string(path)?;
    let Some((session, peer)) = parse_owner(&text) else {
        return Ok(false);
    };
    let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
        return Ok(false);
    };
    Ok(name == format!("{session}-peer{peer}"))
}

fn parse_owner(text: &str) -> Option<(String, u32)> {
    let mut lines = text.lines();
    if lines.next() != Some("REGIA PEER LOG 1") {
        return None;
    }
    let session = lines.next()?.strip_prefix("session=")?;
    let peer = lines.next()?.strip_prefix("peer=")?;
    if session.is_empty() || super::session::validate_session(session).is_err() {
        return None;
    }
    let peer = peer.parse::<u32>().ok()?;
    Some((session.to_owned(), peer))
}

fn has_export(dir: &Path) -> io::Result<bool> {
    for item in fs::read_dir(dir)? {
        let entry = item?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with("export") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_regular_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_type().is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// One directory entry classified by a bounded root scan.
pub(super) struct RootEnt {
    /// File name, or empty when the name is not Unicode.
    pub name: String,
    /// Full path of the entry.
    pub path: PathBuf,
    /// True when `file_type` says this is a directory.
    pub is_dir: bool,
    /// True when `file_type` says this is a symlink. Symlinks are not followed.
    pub is_symlink: bool,
}

/// The root entries a scan classified, and whether another entry existed past the budget.
pub(super) struct RootList {
    /// Classified entries. The entry that proved the budget was exceeded is omitted.
    pub entries: Vec<RootEnt>,
    /// How many entries were classified.
    pub entries_visited: u64,
    /// Names retained from those entries. Equal to `entries_visited`.
    pub names_retained: u64,
    /// False when a further entry existed after `entries_visited` reached the budget.
    pub complete: bool,
}

/// Lists `root` until `budget` entries are classified. A further entry makes the list incomplete.
///
/// # Errors
/// Returns the first directory-read error. A missing root is an error. An incomplete scan is `Ok`.
pub(super) fn list_root(root: &Path, budget: u64) -> io::Result<RootList> {
    let budget = budget.max(1);
    let mut entries = Vec::new();
    let mut visited = 0u64;
    let mut iter = fs::read_dir(root)?;
    loop {
        if visited == budget {
            match iter.next() {
                None => break,
                Some(item) => {
                    item?;
                    return Ok(RootList {
                        entries,
                        entries_visited: visited,
                        names_retained: visited,
                        complete: false,
                    });
                }
            }
        }
        match iter.next() {
            None => break,
            Some(item) => {
                let entry = item?;
                visited += 1;
                let kind = entry.file_type()?;
                let name = entry.file_name().to_str().unwrap_or("").to_owned();
                if name.is_empty() {
                    entries.push(RootEnt {
                        name,
                        path: entry.path(),
                        is_dir: false,
                        is_symlink: kind.is_symlink(),
                    });
                    continue;
                }
                entries.push(RootEnt {
                    name,
                    path: entry.path(),
                    is_dir: kind.is_dir(),
                    is_symlink: kind.is_symlink(),
                });
            }
        }
    }
    Ok(RootList {
        entries,
        entries_visited: visited,
        names_retained: visited,
        complete: true,
    })
}

#[derive(Debug, Default, Deserialize)]
struct PolicyFile {
    #[serde(default)]
    max_sessions: Option<u64>,
    #[serde(default)]
    max_total_bytes: Option<u64>,
    #[serde(default)]
    max_file_bytes: Option<u64>,
    #[serde(default)]
    max_line_bytes: Option<u64>,
    #[serde(default)]
    max_scan_entries: Option<u64>,
}

impl PolicyFile {
    fn any(&self) -> bool {
        self.max_sessions.is_some()
            || self.max_total_bytes.is_some()
            || self.max_file_bytes.is_some()
            || self.max_line_bytes.is_some()
            || self.max_scan_entries.is_some()
    }

    fn apply(&self, mut policy: RetentionPolicy) -> RetentionPolicy {
        if let Some(value) = self.max_sessions {
            policy.max_sessions = value;
        }
        if let Some(value) = self.max_total_bytes {
            policy.max_total_bytes = value;
        }
        if let Some(value) = self.max_file_bytes {
            policy.max_file_bytes = value;
        }
        if let Some(value) = self.max_line_bytes {
            policy.max_line_bytes = value;
        }
        if let Some(value) = self.max_scan_entries {
            policy.max_scan_entries = value;
        }
        policy
    }
}

fn read_overlay(root: &Path, name: &str) -> io::Result<Option<PolicyFile>> {
    let path = root.join(name);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let parsed = ron::from_str::<PolicyFile>(&text).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("retention policy {name}: {error}"),
                )
            })?;
            Ok(Some(parsed))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Live checkpoint writer. Closed segments are flushed and dropped.
pub(super) struct HashSlot {
    /// Writer for the live `{trace}.hash` or numbered segment.
    pub writer: BufWriter<File>,
    /// Bytes already written to that file, including newlines.
    pub bytes: u64,
    /// Segment sequence. 1 is the unnumbered `{trace}.hash` file.
    pub seq: u32,
}

/// In-memory copy of `segments.manifest` for the session that is writing it.
#[derive(Debug, Clone)]
pub(super) struct SegmentIndex {
    human: Vec<(u32, String)>,
    hashes: BTreeMap<String, Vec<(u32, String)>>,
}

impl SegmentIndex {
    /// Index whose only human segment is the live `session.log`.
    pub(super) fn fresh() -> Self {
        Self {
            human: vec![(1, "session.log".to_owned())],
            hashes: BTreeMap::new(),
        }
    }

    fn close_human(&mut self) -> (u32, String, u32) {
        let seq = self.human.last().map_or(1, |row| row.0);
        let closed = format!("session.{seq:06}.log");
        if let Some(last) = self.human.last_mut() {
            last.1 = closed.clone();
        } else {
            self.human.push((seq, closed.clone()));
        }
        let next = seq.saturating_add(1);
        self.human.push((next, "session.log".to_owned()));
        (seq, closed, next)
    }

    /// Records one checkpoint segment in manifest order.
    pub(super) fn note_hash(&mut self, trace: &str, seq: u32, file: &str) {
        self.hashes
            .entry(trace.to_owned())
            .or_default()
            .push((seq, file.to_owned()));
    }

    fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::from("REGIA LOG SEGMENTS 1\n");
        for (seq, file) in &self.human {
            let _ = writeln!(out, "human {seq} {file}");
        }
        for (trace, rows) in &self.hashes {
            for (seq, file) in rows {
                let _ = writeln!(out, "hash {trace} {seq} {file}");
            }
        }
        out
    }
}

/// `{name}.hash` for sequence 1, otherwise `{name}.{seq:06}.hash`.
pub(super) fn hash_file_name(name: &str, seq: u32) -> String {
    if seq <= 1 {
        format!("{name}.hash")
    } else {
        format!("{name}.{seq:06}.hash")
    }
}

/// Writes `bytes` to `dir/name` via a temp sibling, `sync_all`, and `rename`.
///
/// A fault injection or an IO error removes the temp file and does not rename. After a
/// successful rename, the parent directory is synced on Unix.
pub(super) fn publish_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    if consume_fault() {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "injected metadata failure",
        ));
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp_name = format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = dir.join(&tmp_name);
    let result = (|| {
        {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, dir.join(name))?;
        sync_dir(dir)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Writes `logger.meta` so a later prune can prove this logger owns the directory.
///
/// # Errors
/// Returns the publish error. A failure leaves no renamed `logger.meta`.
pub(super) fn publish_owner(dir: &Path, session: &str, peer: u32) -> io::Result<()> {
    let body = format!("REGIA PEER LOG 1\nsession={session}\npeer={peer}\n");
    publish_atomic(dir, "logger.meta", body.as_bytes())
}

/// Writes the first human sidecar and `segments.manifest` for a new session.
///
/// # Errors
/// Returns the first publish error. The in-memory index is still returned only on success.
pub(super) fn publish_initial_segments(dir: &Path) -> io::Result<SegmentIndex> {
    let segments = SegmentIndex::fresh();
    publish_human_meta(dir, 1, "session.log")?;
    publish_manifest(dir, &segments)?;
    Ok(segments)
}

/// Publishes the `clean` marker. A failed publish does not leave a renamed marker.
///
/// # Errors
/// Returns the publish error, including an injected metadata fault.
pub(super) fn publish_clean(dir: &Path) -> io::Result<()> {
    publish_atomic(dir, "clean", b"session end clean=1\n")
}

fn publish_human_meta(dir: &Path, seq: u32, file: &str) -> io::Result<()> {
    let body = format!("REGIA LOG SEGMENT 1\nkind=human\nseq={seq}\nfile={file}\n");
    publish_atomic(dir, &format!("{file}.meta"), body.as_bytes())
}

/// Writes the sidecar that names one checkpoint segment and its row shape.
///
/// # Errors
/// Returns the publish error.
pub(super) fn publish_hash_meta(dir: &Path, trace: &str, seq: u32, file: &str) -> io::Result<()> {
    let body = format!("REGIA HASH SEGMENT 1\ntrace={trace}\nseq={seq}\nfile={file}\nrow=tick_hex16\n");
    publish_atomic(dir, &format!("{file}.meta"), body.as_bytes())
}

/// Rewrites `segments.manifest` from the in-memory index.
///
/// # Errors
/// Returns the publish error. The previous manifest stays if the rename does not happen.
pub(super) fn publish_manifest(dir: &Path, segments: &SegmentIndex) -> io::Result<()> {
    publish_atomic(dir, "segments.manifest", segments.render().as_bytes())
}

#[cfg(test)]
thread_local! {
    /// Makes this thread's next rotations fail where the empty file takes the `session.log` name.
    pub(super) static FAIL_LIVE_REPLACEMENT: Cell<bool> = const { Cell::new(false) };
}

/// Gives the empty file `next` the live name.
fn put_live(next: &Path, live: &Path) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_LIVE_REPLACEMENT.get() {
        return Err(io::Error::from(io::ErrorKind::StorageFull));
    }
    fs::rename(next, live)
}

/// Rotates `session.log` when `line_len` does not fit. Returns the number of new segments (0 or 1).
///
/// An empty live file always accepts the line. The live name stays `session.log`: the next live file
/// exists before the full one moves, and an error puts the full one back under that name.
pub(super) fn rotate_human_if_needed(
    dir: &Path,
    log: &mut BufWriter<File>,
    log_bytes: &mut u64,
    segments: &mut SegmentIndex,
    line_len: u64,
    max_file_bytes: u64,
) -> io::Result<u64> {
    let cap = max_file_bytes.max(2);
    if *log_bytes == 0 || log_bytes.saturating_add(line_len) <= cap {
        return Ok(0);
    }
    log.flush()?;
    log.get_ref().sync_all()?;
    let hold = dir.join(".rotate-hold");
    let spare = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&hold)?;
    let old = std::mem::replace(log, BufWriter::new(spare));
    drop(old);
    let (seq, closed, next) = segments.close_human();
    let live = dir.join("session.log");
    let full = dir.join(&closed);
    let swapped = fs::rename(&live, &full).and_then(|()| {
        // The writer is already on `hold`, and stays on it under the live name.
        put_live(&hold, &live).inspect_err(|_| {
            let _ = fs::rename(&full, &live);
        })
    });
    if let Err(error) = swapped {
        if let Ok(file) = OpenOptions::new().append(true).open(&live) {
            let spare = std::mem::replace(log, BufWriter::new(file));
            drop(spare);
        }
        segments.human.pop();
        if let Some(last) = segments.human.last_mut() {
            last.1 = "session.log".to_owned();
        }
        let _ = fs::remove_file(&hold);
        return Err(error);
    }
    *log_bytes = 0;
    publish_human_meta(dir, seq, &closed)?;
    publish_human_meta(dir, next, "session.log")?;
    publish_manifest(dir, segments)?;
    Ok(1)
}

/// Row length that does not fit one empty checkpoint file.
pub(super) fn hash_row_too_wide(row_len: u64, max_file_bytes: u64) -> bool {
    row_len > max_file_bytes.max(2)
}
