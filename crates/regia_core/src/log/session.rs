// SPDX-License-Identifier: MPL-2.0
//! Opt-in peer logs, diffable checkpoints, and evidence of an unfinished previous session.
//!
//! The caller supplies a sortable, unique session name and a peer id. Hold the [`PeerLog`]
//! until shutdown, and call [`PeerLog::finish`] only after the host finishes teardown.
//! Dropping it flushes buffers but deliberately does not mark the session clean.
//!
//! Writes run on the caller unless [`SessionOptions::with_async_writer`] installs one ordered
//! worker. [`PeerLog::flush`] and [`PeerLog::finish`] bound their wait by the queued-record
//! counter: they return `WouldBlock` without waiting on the sink when more records are queued than
//! the drain bound. The default bound is one below [`AsyncWriterBounds::max_records`], so a
//! saturated queue (the state a stalled sink leaves behind) is refused without waiting;
//! [`PeerLog::set_drain_bound`], [`PeerLog::flush_bounded`] and [`PeerLog::finish_bounded`] set
//! another bound (`usize::MAX` drains a full queue of a sink the caller knows is healthy).
//! Drop never waits on a write or sync in progress: it drops unstarted queued records, accounts
//! for an in-flight record, publishes the dropped count to [`PEER_ASYNC_TARGET`], leaves a busy
//! worker to exit on its own while it still holds the session lease, and does not publish
//! `clean`. A human line that does not fit the line or file cap is
//! truncated and counted. A human line that does not fit an async queue is counted and
//! dropped. A checkpoint that cannot be queued or written marks the session incomplete, so
//! `finish` does not publish `clean`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Arguments;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle, ThreadId};

use parking_lot::{Condvar, Mutex};

use super::retention::{self, HashSlot, SegmentIndex};

pub use super::retention::{
    MetadataFaultGuard, PruneReport, RETENTION_TARGET, RecoveryScan, RetentionCounters, RetentionHook,
    RetentionObserver, RetentionPolicy, RetentionStatus, SessionInspect, effective_policy,
    inject_metadata_failures, inspect_sessions, ordered_hash, ordered_human, prune, prune_observed,
    prune_preview, retention_status, tree_bytes,
};

/// `logs.read` target for queue, drop, error and completeness counters.
pub const PEER_ASYNC_TARGET: &str = "regia_core::log::peer_async";

/// Configurable resource bounds for a peer session and its recovery report.
#[derive(Debug, Clone, Copy)]
pub struct SessionOptions {
    /// Maximum distinct named checkpoint files per peer (default 64).
    pub max_hash_traces: usize,
    /// Maximum bytes read from the previous session log, and the maximum length of the
    /// scrubbed tail written afterwards (default 512 KiB). A request above
    /// [`RECOVERY_REPORT_BYTE_CAP`] is clamped to that cap. The cap is applied after
    /// privacy replacement, and a line that would be cut is omitted whole.
    pub tail_bytes: u64,
    /// Maximum nonempty lines retained in an unclean report (default 50).
    pub tail_lines: usize,
    /// Opt-in ordered worker. `None` (the default) keeps synchronous writes on the caller.
    pub async_writer: Option<AsyncWriterBounds>,
    /// Session-count, byte, line, and scan caps. Project and host RON files override this.
    pub retention: super::retention::RetentionPolicy,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            max_hash_traces: 64,
            tail_bytes: 512 * 1024,
            tail_lines: 50,
            async_writer: None,
            retention: super::retention::RetentionPolicy::default(),
        }
    }
}

impl SessionOptions {
    /// Returns options that queue accepted records onto one owned worker.
    ///
    /// A bound of zero is raised to one so the session can accept its begin line.
    #[must_use]
    pub fn with_async_writer(mut self, bounds: AsyncWriterBounds) -> Self {
        self.async_writer = Some(bounds.normalized());
        self
    }
}

/// Caps for the opt-in peer writer. The queue is bounded by records and by bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncWriterBounds {
    /// Maximum accepted records waiting on the worker, including one write in progress.
    pub max_records: usize,
    /// Maximum payload bytes charged to the queue.
    pub max_queued_bytes: usize,
    /// Maximum encoded bytes of one record, including its trailing newline.
    /// A longer human line is dropped. A longer checkpoint is rejected.
    pub max_message_bytes: usize,
}

impl Default for AsyncWriterBounds {
    fn default() -> Self {
        Self {
            max_records: 256,
            max_queued_bytes: 256 * 1024,
            max_message_bytes: 8 * 1024,
        }
    }
}

impl AsyncWriterBounds {
    fn normalized(self) -> Self {
        Self {
            max_records: self.max_records.max(1),
            max_queued_bytes: self.max_queued_bytes.max(1),
            max_message_bytes: self.max_message_bytes.max(1),
        }
    }
}

/// Tick and per-peer sequence captured when a record was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerEnqueue {
    /// Tick stored for this record. Checkpoint ticks are the `hash_trace` argument.
    pub tick: u64,
    /// Per-peer sequence. The session-begin line is sequence 1.
    pub sequence: u64,
}

/// Queue, drop, error and completeness counters for one peer session.
///
/// `queued_*` is zero for the synchronous writer. `complete` is true only after `finish`
/// publishes `clean`. `incomplete` means a checkpoint was lost or a write failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerLogDiagnostics {
    /// Records accepted and not yet finished by the worker.
    pub queued_records: u64,
    /// Payload bytes charged for [`Self::queued_records`].
    pub queued_bytes: u64,
    /// Records the writer accepted into the log or a checkpoint file.
    pub written_records: u64,
    /// Payload bytes counted in [`Self::written_records`].
    pub written_bytes: u64,
    /// Human lines that were not queued.
    pub dropped_lines: u64,
    /// Encoded bytes of [`Self::dropped_lines`].
    pub dropped_bytes: u64,
    /// Human lines dropped because they exceeded the message cap. They are included in
    /// [`Self::dropped_lines`].
    pub oversize_lines: u64,
    /// Checkpoint rejections and write failures.
    pub errors: u64,
    /// A lost checkpoint or a failed write. `finish` will not publish `clean`.
    pub incomplete: bool,
    /// `finish` published the clean marker.
    pub complete: bool,
    /// Tick last stored by `set_tick` or `line_at`.
    pub tick: u64,
    /// Sequence number the next accepted record will receive.
    pub next_sequence: u64,
}

struct State {
    log: BufWriter<File>,
    log_bytes: u64,
    segments: SegmentIndex,
    hashes: BTreeMap<String, HashSlot>,
    tick: u64,
    next_sequence: u64,
    finished: bool,
    failed: bool,
    written_records: u64,
    written_bytes: u64,
    errors: u64,
    last_enqueue: HashMap<ThreadId, PeerEnqueue>,
}

struct Diag {
    queued_records: u64,
    queued_bytes: u64,
    written_records: u64,
    written_bytes: u64,
    dropped_lines: u64,
    dropped_bytes: u64,
    oversize_lines: u64,
    errors: u64,
    incomplete: bool,
    complete: bool,
    failed: bool,
    finished: bool,
    closing: bool,
    tick: u64,
    next_sequence: u64,
    written_through: u64,
    trace_names: BTreeSet<String>,
}

impl Diag {
    fn new() -> Self {
        Self {
            queued_records: 0,
            queued_bytes: 0,
            written_records: 0,
            written_bytes: 0,
            dropped_lines: 0,
            dropped_bytes: 0,
            oversize_lines: 0,
            errors: 0,
            incomplete: false,
            complete: false,
            failed: false,
            finished: false,
            closing: false,
            tick: 0,
            next_sequence: 1,
            written_through: 0,
            trace_names: BTreeSet::new(),
        }
    }
}

struct Waiter {
    through: u64,
    ack: mpsc::Sender<io::Result<()>>,
}

struct QueueState {
    jobs: VecDeque<Job>,
    wake: bool,
    in_flight: bool,
    /// The worker is inside `persist` (flush + sync) for a waiter. `Drop` does not join it then.
    persisting: bool,
    dropped: bool,
    worker_done: bool,
}

struct Shared {
    gate: Mutex<()>,
    diag: Mutex<Diag>,
    queue: Mutex<QueueState>,
    queue_cv: Condvar,
    last_enqueue: Mutex<HashMap<ThreadId, PeerEnqueue>>,
    waiters: Mutex<Vec<Waiter>>,
    bounds: AsyncWriterBounds,
    drain_bound: AtomicUsize,
    max_hash_traces: usize,
    session: String,
    peer: u32,
    rotations: AtomicU64,
    /// The session lease, moved here by `Drop`. The worker releases it after its last write, so
    /// `active.lock` stays locked while a detached worker can still touch the session files.
    lease: Mutex<Option<File>>,
}

enum Job {
    Line {
        sequence: u64,
        nbytes: u64,
        line: Vec<u8>,
        level: String,
        target: String,
        ring: String,
        context: super::ring::LogContext,
    },
    Hash {
        sequence: u64,
        nbytes: u64,
        name: String,
        row: Vec<u8>,
        line: Vec<u8>,
        ring: String,
        context: super::ring::LogContext,
    },
}

enum LogOut {
    File(BufWriter<File>),
    Sink(Box<dyn Write + Send>),
}

impl LogOut {
    fn persist(&mut self) -> io::Result<()> {
        match self {
            Self::File(writer) => {
                writer.flush()?;
                writer.get_ref().sync_all()
            }
            Self::Sink(writer) => writer.flush(),
        }
    }
}

struct SessionIo {
    log: LogOut,
    log_bytes: u64,
    segments: SegmentIndex,
    hashes: BTreeMap<String, HashSlot>,
    directory: PathBuf,
    max_hash_traces: usize,
    max_file_bytes: u64,
}

struct AsyncPeer {
    shared: std::sync::Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

enum PeerInner {
    Sync(Mutex<State>),
    Async(AsyncPeer),
}

/// A peer's session directory, log, and checkpoint files.
///
/// The default writer runs on the caller, under one mutex. [`SessionOptions::with_async_writer`]
/// moves accepted records to a single worker owned by this value. `flush` and `finish` bound
/// their wait by the queued-record counter and return `WouldBlock` when more records are queued
/// than [`PeerLog::drain_bound`] (default one below [`AsyncWriterBounds::max_records`], so a
/// saturated queue is refused). Drop drops unstarted queued records, accounts for an in-flight
/// record without waiting on the sink, publishes the dropped count, keeps the session lease until
/// a busy worker exits, and still does not publish `clean`.
pub struct PeerLog {
    directory: PathBuf,
    session: String,
    peer: u32,
    options: SessionOptions,
    policy: super::retention::RetentionPolicy,
    truncated_lines: AtomicU64,
    rotations: AtomicU64,
    // Kept open and locked for the entire lifetime, including after finish. The async writer's
    // `Drop` moves it to the worker so the lock outlives a write that is still in progress.
    lease: Mutex<Option<File>>,
    recovered: Option<UncleanSession>,
    inner: PeerInner,
}

impl PeerLog {
    /// Creates a fresh `<session>-peer<id>` directory and recovers the newest inactive older
    /// session for this peer. Existing directories are never reused or truncated.
    /// Session and trace names must be 1–96 ASCII letters, digits, hyphens or underscores.
    /// Session prefixes `unclean-` and `pending-` are reserved (case insensitive).
    pub fn create(root: &Path, session: &str, peer: u32, options: SessionOptions) -> io::Result<Self> {
        Self::create_inner(
            root,
            session,
            peer,
            options,
            None,
            &retention::RetentionObserver::default(),
        )
    }

    /// [`Self::create`] that reports the new directory and each prune removal to `observer`.
    pub fn create_observed(
        root: &Path,
        session: &str,
        peer: u32,
        options: SessionOptions,
        observer: &retention::RetentionObserver,
    ) -> io::Result<Self> {
        Self::create_inner(root, session, peer, options, None, observer)
    }

    /// [`Self::create`] with the session log bytes written to `sink` by the async worker.
    ///
    /// `options.async_writer` is required. Checkpoint files still go to the session directory.
    /// The worker owns `sink`. `flush` and `finish` bound their wait by the queued-record count
    /// ([`Self::set_drain_bound`], [`Self::flush_bounded`], [`Self::finish_bounded`]), and drop
    /// records dropped counts instead of waiting on a write or flush in progress.
    pub fn create_with_log_sink(
        root: &Path,
        session: &str,
        peer: u32,
        options: SessionOptions,
        sink: Box<dyn Write + Send>,
    ) -> io::Result<Self> {
        if options.async_writer.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a log sink requires SessionOptions::with_async_writer",
            ));
        }
        Self::create_inner(
            root,
            session,
            peer,
            options,
            Some(sink),
            &retention::RetentionObserver::default(),
        )
    }

    fn create_inner(
        root: &Path,
        session: &str,
        peer: u32,
        options: SessionOptions,
        sink: Option<Box<dyn Write + Send>>,
        observer: &retention::RetentionObserver,
    ) -> io::Result<Self> {
        validate_session(session)?;
        fs::create_dir_all(root)?;
        let (policy, _) = retention::effective_policy(root, options.retention)?;
        let mut options = options;
        options.retention = policy;
        retention::enforce_on_create(root, &policy, observer)?;
        let scan = scan_previous(root, session, peer, options)?;
        if !scan.complete {
            return Err(io::Error::new(
                io::ErrorKind::QuotaExceeded,
                "recovery scan incomplete",
            ));
        }
        let recovered = scan.found;
        let directory = root.join(format!("{session}-peer{peer}"));
        let dir_name = format!("{session}-peer{peer}");
        fs::create_dir(&directory)?;
        if let Some(callback) = &observer.after_session_dir {
            callback(&dir_name);
        }
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(directory.join("active.lock"))?;
        lease.lock()?;
        retention::publish_owner(&directory, session, peer)?;
        let log_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join("session.log"))?;
        let segments = retention::publish_initial_segments(&directory)?;
        // Recovery must not race the gap between creating the lease file and locking it.
        // Publish readiness only once the lock, ownership marker, and log exist. An
        // interrupted creation without this marker is skipped, so it cannot block later launches.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join("ready"))?;
        let inner = match options.async_writer {
            Some(bounds) => {
                let bounds = bounds.normalized();
                let log_out = match sink {
                    Some(sink) => LogOut::Sink(sink),
                    None => LogOut::File(BufWriter::new(log_file)),
                };
                PeerInner::Async(spawn_async(
                    session,
                    peer,
                    bounds,
                    SessionIo {
                        log: log_out,
                        log_bytes: 0,
                        segments,
                        hashes: BTreeMap::new(),
                        directory: directory.clone(),
                        max_hash_traces: options.max_hash_traces,
                        max_file_bytes: policy.max_file_bytes,
                    },
                )?)
            }
            None => {
                if sink.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a log sink requires SessionOptions::with_async_writer",
                    ));
                }
                PeerInner::Sync(Mutex::new(State {
                    log: BufWriter::new(log_file),
                    log_bytes: 0,
                    segments,
                    hashes: BTreeMap::new(),
                    tick: 0,
                    next_sequence: 1,
                    finished: false,
                    failed: false,
                    written_records: 0,
                    written_bytes: 0,
                    errors: 0,
                    last_enqueue: HashMap::new(),
                }))
            }
        };
        let logger = Self {
            directory,
            session: session.to_owned(),
            peer,
            options,
            policy,
            truncated_lines: AtomicU64::new(0),
            rotations: AtomicU64::new(0),
            lease: Mutex::new(Some(lease)),
            recovered,
            inner,
        };
        logger.emit(
            tracing::Level::INFO,
            "regia_core::log::session",
            &format!("session begin dev_env_enabled={}", super::devenv::ENABLED),
            false,
            None,
        )?;
        Ok(logger)
    }

    /// Directory containing `session.log`, named `.hash` files and lifecycle markers.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Evidence recovered at creation, if the newest inactive older session was unclean.
    pub fn recovered(&self) -> Option<&UncleanSession> {
        self.recovered.as_ref()
    }

    /// Human-line truncations and segment rotations accepted by this session.
    #[must_use]
    pub fn retention_counters(&self) -> retention::RetentionCounters {
        let rotations = match &self.inner {
            PeerInner::Sync(_) => self.rotations.load(Ordering::Relaxed),
            PeerInner::Async(async_peer) => async_peer.shared.rotations.load(Ordering::Relaxed),
        };
        retention::RetentionCounters {
            truncated_lines: self.truncated_lines.load(Ordering::Relaxed),
            rotations,
        }
    }

    /// Sets the tick stamped on subsequent human log lines for this peer only.
    pub fn set_tick(&self, tick: u64) {
        match &self.inner {
            PeerInner::Sync(state) => state.lock().tick = tick,
            PeerInner::Async(async_peer) => {
                let _gate = async_peer.shared.gate.lock();
                async_peer.shared.diag.lock().tick = tick;
            }
        }
    }

    /// Writes one event, redacting local network identifiers and escaping control characters
    /// so every physical line has a tick.
    /// The same message is visible through the existing `logs.read` protocol method after
    /// a synchronous write, or after [`Self::flush`] when the async worker is enabled.
    /// A human line that does not fit an async queue is dropped, counted and returns `Ok`.
    pub fn line(&self, level: tracing::Level, target: &str, message: Arguments<'_>) -> io::Result<()> {
        self.emit(level, target, &message.to_string(), true, None)
    }

    /// [`Self::line`] after storing `tick` and accepting the record under one lock.
    ///
    /// Concurrent producers use this when the tick must be the one paired with the message.
    /// The stored tick is also what a later [`Self::line`] on this peer will stamp.
    pub fn line_at(
        &self,
        tick: u64,
        level: tracing::Level,
        target: &str,
        message: Arguments<'_>,
    ) -> io::Result<()> {
        self.emit(level, target, &message.to_string(), true, Some(tick))
    }

    /// Appends an exact `tick hash` checkpoint: decimal tick and 16 lowercase hex digits.
    /// Files are peer-local and created exclusively. No wall time or peer id contaminates
    /// the diffable bytes. This does not alter this peer's current human-log tick.
    ///
    /// With the async worker, a checkpoint that does not fit the queue returns an error and
    /// marks the session incomplete. A later write error surfaces from [`Self::flush`].
    pub fn hash_trace(&self, name: &str, tick: u64, hash: u64) -> io::Result<()> {
        let _span = tracing::trace_span!("peer_hash_trace").entered();
        validate_name(name)?;
        let row = format!("{tick} {hash:016x}\n");
        let (text, truncated) = fit_private_human_line(
            &format!(
                "t={tick} peer={} hash_trace name={name} hash={hash:016x}",
                self.peer
            ),
            self.policy.max_line_bytes,
            self.policy.max_file_bytes,
        );
        if truncated {
            self.truncated_lines.fetch_add(1, Ordering::Relaxed);
        }
        match &self.inner {
            PeerInner::Sync(state) => {
                let mut state = state.lock();
                self.sync_hash(&mut state, name, tick, &row, &text)
            }
            PeerInner::Async(async_peer) => {
                let outcome = {
                    let _gate = async_peer.shared.gate.lock();
                    if let Err(error) = reserve_trace(async_peer, name) {
                        EnqueueOutcome {
                            result: Err(error),
                            diag: None,
                            warn: false,
                        }
                    } else {
                        enqueue_hash(async_peer, tick, name, row, text)
                    }
                };
                publish_outcome(&self.session, self.peer, &outcome);
                outcome.result.map(|_| ())
            }
        }
    }

    /// Queue, drop, error and completeness counters. This does not wait for the worker.
    #[must_use]
    pub fn diagnostics(&self) -> PeerLogDiagnostics {
        match &self.inner {
            PeerInner::Sync(state) => sync_diagnostics(&state.lock()),
            PeerInner::Async(async_peer) => async_diagnostics(&async_peer.shared.diag.lock()),
        }
    }

    /// Tick and sequence of the calling thread's latest accepted record.
    #[must_use]
    pub fn last_enqueue(&self) -> Option<PeerEnqueue> {
        let id = thread::current().id();
        match &self.inner {
            PeerInner::Sync(state) => state.lock().last_enqueue.get(&id).copied(),
            PeerInner::Async(async_peer) => async_peer.shared.last_enqueue.lock().get(&id).copied(),
        }
    }

    /// Pushes [`Self::diagnostics`] to the `logs.read` ring and returns the same snapshot.
    ///
    /// The target is [`PEER_ASYNC_TARGET`]. The message carries `queued_records`,
    /// `queued_bytes`, `written_records`, `written_bytes`, `dropped_lines`, `dropped_bytes`,
    /// `oversize_lines`, `errors`, `incomplete`, `complete` and `sequence`.
    pub fn publish_diagnostics(&self) -> PeerLogDiagnostics {
        let diag = self.diagnostics();
        publish_async_diag(
            &self.session,
            self.peer,
            &diag,
            diag.incomplete || diag.errors > 0 || diag.dropped_lines > 0,
        );
        diag
    }

    /// Sets the queued-record drain bound used by [`Self::flush`] and [`Self::finish`] on the
    /// async writer (default `max_records - 1`, see [`Self::drain_bound`]). When queued records
    /// exceed this bound, `flush` and `finish` return [`io::ErrorKind::WouldBlock`] without
    /// waiting on the sink. No-op for the synchronous writer.
    pub fn set_drain_bound(&self, max_records: usize) {
        if let PeerInner::Async(async_peer) = &self.inner {
            async_peer
                .shared
                .drain_bound
                .store(max_records, Ordering::Release);
        }
    }

    /// Current queued-record drain bound for [`Self::flush`] and [`Self::finish`] (`0` for the
    /// synchronous writer).
    ///
    /// The default is one below [`AsyncWriterBounds::max_records`]. The record count includes the
    /// write in progress, and the producer drops records once it reaches `max_records`, so a
    /// queue at that depth behind a stalled sink stays there: the default refuses it instead of
    /// waiting for the sink to move.
    #[must_use]
    pub fn drain_bound(&self) -> usize {
        match &self.inner {
            PeerInner::Sync(_) => 0,
            PeerInner::Async(async_peer) => async_peer.shared.drain_bound.load(Ordering::Acquire),
        }
    }

    /// Flushes and syncs all files. A failure prevents a later clean marker.
    ///
    /// On the async writer, waits only when queued records do not exceed [`Self::drain_bound`]
    /// (by default a saturated queue exceeds it); otherwise returns
    /// [`io::ErrorKind::WouldBlock`] without waiting on the sink. Does not publish `clean`.
    pub fn flush(&self) -> io::Result<()> {
        self.flush_bounded(self.drain_bound())
    }

    /// [`Self::flush`] with an explicit queued-record wait bound (a counter, not a clock).
    ///
    /// On the async writer, if the number of queued records exceeds `max_records`, returns
    /// [`io::ErrorKind::WouldBlock`] immediately without waiting on the sink. `usize::MAX` waits
    /// for every accepted record, including a full queue, for a caller whose sink cannot stall.
    pub fn flush_bounded(&self, max_records: usize) -> io::Result<()> {
        let _span = tracing::trace_span!("peer_log_flush").entered();
        match &self.inner {
            PeerInner::Sync(state) => {
                let mut state = state.lock();
                let result = sync_state(&mut state);
                if result.is_err() {
                    let diag = sync_diagnostics(&state);
                    drop(state);
                    publish_async_diag(&self.session, self.peer, &diag, true);
                }
                result
            }
            PeerInner::Async(async_peer) => {
                let result = drain_async(async_peer, false, max_records);
                if result.is_err() {
                    let _ = self.publish_diagnostics();
                }
                result
            }
        }
    }

    /// Syncs all evidence, then atomically publishes `clean`. Idempotent after success;
    /// further lines/checkpoints are rejected. Never call this from a panic handler.
    ///
    /// On the async writer, waits only when queued records do not exceed [`Self::drain_bound`]
    /// (by default a saturated queue exceeds it); otherwise marks the session incomplete,
    /// refuses `clean`, and returns [`io::ErrorKind::WouldBlock`] without waiting on the sink.
    /// A dropped human line does not by itself refuse the marker. A lost checkpoint or a failed
    /// write does.
    pub fn finish(&self) -> io::Result<()> {
        self.finish_bounded(self.drain_bound())
    }

    /// [`Self::finish`] with an explicit queued-record wait bound (a counter, not a clock).
    ///
    /// On the async writer, if the number of queued records exceeds `max_records`, marks the
    /// session incomplete, refuses `clean`, and returns [`io::ErrorKind::WouldBlock`] immediately
    /// without waiting on the sink.
    pub fn finish_bounded(&self, max_records: usize) -> io::Result<()> {
        let _span = tracing::trace_span!("peer_log_finish").entered();
        match &self.inner {
            PeerInner::Sync(state) => self.finish_sync(state),
            PeerInner::Async(async_peer) => self.finish_async(async_peer, max_records),
        }
    }

    fn emit(
        &self,
        level: tracing::Level,
        target: &str,
        message: &str,
        lossy: bool,
        tick: Option<u64>,
    ) -> io::Result<()> {
        let _span = tracing::trace_span!("peer_log_line").entered();
        match &self.inner {
            PeerInner::Sync(state) => {
                let mut state = state.lock();
                if let Some(tick) = tick {
                    state.tick = tick;
                }
                let failed_before = state.failed;
                let result = self.sync_line(&mut state, level, target, message);
                let publish = result.is_err() && !failed_before;
                let diag = sync_diagnostics(&state);
                drop(state);
                if publish {
                    publish_async_diag(&self.session, self.peer, &diag, true);
                }
                result
            }
            PeerInner::Async(async_peer) => {
                let outcome = {
                    let _gate = async_peer.shared.gate.lock();
                    let stamped = {
                        let mut diag = async_peer.shared.diag.lock();
                        if let Some(tick) = tick {
                            diag.tick = tick;
                        }
                        diag.tick
                    };
                    let (text, truncated) = fit_private_human_line(
                        &format!(
                            "t={stamped} peer={} {level} {} {}",
                            self.peer,
                            escaped(target),
                            escaped(message)
                        ),
                        self.policy.max_line_bytes,
                        self.policy.max_file_bytes,
                    );
                    if truncated {
                        self.truncated_lines.fetch_add(1, Ordering::Relaxed);
                    }
                    enqueue_line(async_peer, lossy, stamped, level, target, text)
                };
                publish_outcome(&self.session, self.peer, &outcome);
                outcome.result.map(|_| ())
            }
        }
    }

    fn sync_line(
        &self,
        state: &mut State,
        level: tracing::Level,
        target: &str,
        message: &str,
    ) -> io::Result<()> {
        ensure_open(state)?;
        let (text, truncated) = fit_private_human_line(
            &format!(
                "t={} peer={} {level} {} {}",
                state.tick,
                self.peer,
                escaped(target),
                escaped(message)
            ),
            self.policy.max_line_bytes,
            self.policy.max_file_bytes,
        );
        if truncated {
            self.truncated_lines.fetch_add(1, Ordering::Relaxed);
        }
        let nbytes = text.len() + 1;
        match retention::rotate_human_if_needed(
            &self.directory,
            &mut state.log,
            &mut state.log_bytes,
            &mut state.segments,
            nbytes as u64,
            self.policy.max_file_bytes,
        ) {
            Ok(added) => {
                self.rotations.fetch_add(added, Ordering::Relaxed);
            }
            Err(error) => {
                state.failed = true;
                state.errors += 1;
                return Err(error);
            }
        }
        let result = writeln!(state.log, "{text}");
        if result.is_err() {
            state.failed = true;
            state.errors += 1;
            return result;
        }
        state.log_bytes = state.log_bytes.saturating_add(nbytes as u64);
        let tick = state.tick;
        let sequence = note_sync_accept(state, tick, nbytes);
        super::ring::push_with(
            level.as_str(),
            target,
            text,
            typed_context(&self.session, self.peer, Some(tick), Some(sequence)),
            None,
        );
        Ok(())
    }

    fn sync_hash(&self, state: &mut State, name: &str, tick: u64, row: &str, text: &str) -> io::Result<()> {
        ensure_open(state)?;
        if state.hashes.len() >= self.options.max_hash_traces && !state.hashes.contains_key(name) {
            // A new name over the cap is a caller error. Existing traces can still be
            // appended, and finish can still publish clean.
            return Err(io::Error::other("checkpoint file limit reached"));
        }
        if retention::hash_row_too_wide(row.len() as u64, self.policy.max_file_bytes) {
            state.failed = true;
            state.errors += 1;
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "checkpoint row exceeds max_file_bytes",
            ));
        }
        let added = match accept_hash_row(
            &self.directory,
            &mut state.hashes,
            &mut state.segments,
            name,
            row.as_bytes(),
            self.policy.max_file_bytes,
        ) {
            Ok(added) => added,
            Err(error) => {
                state.failed = true;
                state.errors += 1;
                return Err(error);
            }
        };
        self.rotations.fetch_add(added, Ordering::Relaxed);
        let nbytes = text.len() + 1;
        match retention::rotate_human_if_needed(
            &self.directory,
            &mut state.log,
            &mut state.log_bytes,
            &mut state.segments,
            nbytes as u64,
            self.policy.max_file_bytes,
        ) {
            Ok(human_added) => {
                self.rotations.fetch_add(human_added, Ordering::Relaxed);
            }
            Err(error) => {
                state.failed = true;
                state.errors += 1;
                return Err(error);
            }
        }
        let result = writeln!(state.log, "{text}");
        if result.is_err() {
            state.failed = true;
            state.errors += 1;
            return result;
        }
        state.log_bytes = state.log_bytes.saturating_add(nbytes as u64);
        let sequence = note_sync_accept(state, tick, row.len() + nbytes);
        super::ring::push_with(
            "INFO",
            "regia_core::log::hash_trace",
            text.to_owned(),
            typed_context(&self.session, self.peer, Some(tick), Some(sequence)),
            None,
        );
        Ok(())
    }

    fn finish_sync(&self, state: &Mutex<State>) -> io::Result<()> {
        let mut state = state.lock();
        if state.finished {
            return Ok(());
        }
        ensure_open(&state)?;
        sync_state(&mut state)?;
        if let Err(error) = retention::publish_clean(&self.directory) {
            state.failed = true;
            state.errors += 1;
            return Err(error);
        }
        state.finished = true;
        let tick = state.tick;
        let diag = sync_diagnostics(&state);
        drop(state);
        let sequence = diag.next_sequence.saturating_sub(1);
        super::ring::push_with(
            "INFO",
            "regia_core::log::session",
            format!("t={tick} peer={} session end clean=1", self.peer),
            typed_context(&self.session, self.peer, Some(tick), Some(sequence)),
            None,
        );
        publish_async_diag(&self.session, self.peer, &diag, false);
        self.publish_retention_line();
        Ok(())
    }

    fn finish_async(&self, async_peer: &AsyncPeer, max_records: usize) -> io::Result<()> {
        if async_peer.shared.diag.lock().finished {
            return Ok(());
        }
        let result = drain_async(async_peer, true, max_records);
        if result.is_err() {
            let _ = self.publish_diagnostics();
            return result;
        }
        let diag = async_diagnostics(&async_peer.shared.diag.lock());
        if diag.incomplete {
            publish_async_diag(&self.session, self.peer, &diag, true);
            return Err(io::Error::other("peer session had an IO failure"));
        }
        if let Err(error) = retention::publish_clean(&self.directory) {
            let _gate = async_peer.shared.gate.lock();
            let mut diag = async_peer.shared.diag.lock();
            diag.failed = true;
            diag.incomplete = true;
            diag.errors += 1;
            let snap = async_diagnostics(&diag);
            drop(diag);
            drop(_gate);
            publish_async_diag(&self.session, self.peer, &snap, true);
            self.publish_retention_line();
            return Err(error);
        }
        let tick = {
            let _gate = async_peer.shared.gate.lock();
            let mut diag = async_peer.shared.diag.lock();
            diag.finished = true;
            diag.complete = true;
            diag.tick
        };
        let sequence = {
            let diag = async_diagnostics(&async_peer.shared.diag.lock());
            diag.next_sequence.saturating_sub(1)
        };
        super::ring::push_with(
            "INFO",
            "regia_core::log::session",
            format!("t={tick} peer={} session end clean=1", self.peer),
            typed_context(&self.session, self.peer, Some(tick), Some(sequence)),
            None,
        );
        let _ = self.publish_diagnostics();
        self.publish_retention_line();
        Ok(())
    }

    fn publish_retention_line(&self) {
        let counters = self.retention_counters();
        super::ring::push(
            "INFO",
            retention::RETENTION_TARGET,
            format!(
                "t=0 peer={} retention truncated_lines={} rotations={}",
                self.peer, counters.truncated_lines, counters.rotations
            ),
        );
    }
}

impl Drop for PeerLog {
    fn drop(&mut self) {
        match &mut self.inner {
            PeerInner::Sync(state) => {
                // Flush while the lease is still held. Field drop order alone would unlock before
                // BufWriter's best-effort flush and let recovery read an incomplete tail.
                let state = state.get_mut();
                let _ = state.log.flush();
                for slot in state.hashes.values_mut() {
                    let _ = slot.writer.flush();
                }
            }
            PeerInner::Async(async_peer) => {
                // The worker releases the lease after its last touch of the session files. Field
                // drop order would unlock it here, while a detached worker can still be writing.
                if let Some(lease) = self.lease.get_mut().take() {
                    *async_peer.shared.lease.lock() = Some(lease);
                }
                let (busy, snap) = {
                    let _gate = async_peer.shared.gate.lock();
                    let mut diag = async_peer.shared.diag.lock();
                    let mut queue = async_peer.shared.queue.lock();
                    diag.closing = true;
                    queue.dropped = true;
                    let mut dropped_now = 0u64;
                    while let Some(job) = queue.jobs.pop_front() {
                        let (nbytes, is_hash) = match job {
                            Job::Line { nbytes, .. } => (nbytes, false),
                            Job::Hash { nbytes, .. } => (nbytes, true),
                        };
                        diag.queued_records = diag.queued_records.saturating_sub(1);
                        diag.queued_bytes = diag.queued_bytes.saturating_sub(nbytes);
                        diag.dropped_lines += 1;
                        diag.dropped_bytes += nbytes;
                        dropped_now += 1;
                        if is_hash {
                            diag.incomplete = true;
                            diag.errors += 1;
                        }
                    }
                    if queue.in_flight {
                        diag.queued_records = diag.queued_records.saturating_sub(1);
                        diag.dropped_lines += 1;
                        diag.incomplete = true;
                        dropped_now += 1;
                    }
                    // A worker inside a write or a persist can stay there as long as the sink
                    // does. It is not joined: it sees `dropped` when that call returns and exits,
                    // releasing the lease it now holds.
                    let busy = queue.in_flight || queue.persisting;
                    for waiter in async_peer.shared.waiters.lock().drain(..) {
                        let _ = waiter.ack.send(Err(io::Error::other("peer log dropped")));
                    }
                    async_peer.shared.queue_cv.notify_all();
                    let snap = (dropped_now > 0 || busy).then(|| async_diagnostics(&diag));
                    (busy, snap)
                };
                if let Some(snap) = snap {
                    publish_async_diag(&self.session, self.peer, &snap, true);
                }
                if let Some(handle) = async_peer.worker.lock().take()
                    && !busy
                {
                    let _ = handle.join();
                }
            }
        }
    }
}

fn note_sync_accept(state: &mut State, tick: u64, nbytes: usize) -> u64 {
    let sequence = state.next_sequence;
    state.next_sequence += 1;
    state.written_records += 1;
    state.written_bytes += nbytes as u64;
    state
        .last_enqueue
        .insert(thread::current().id(), PeerEnqueue { tick, sequence });
    sequence
}

fn typed_context(
    session: &str,
    peer: u32,
    tick: Option<u64>,
    sequence: Option<u64>,
) -> super::ring::LogContext {
    super::ring::LogContext {
        session: Some(session.to_owned()),
        peer: Some(peer),
        tick,
        sequence,
    }
}

fn completeness_from(diag: &PeerLogDiagnostics) -> super::ring::LogCompleteness {
    super::ring::LogCompleteness {
        queued_records: Some(diag.queued_records),
        queued_bytes: Some(diag.queued_bytes),
        dropped_lines: Some(diag.dropped_lines),
        dropped_bytes: Some(diag.dropped_bytes),
        oversize_lines: Some(diag.oversize_lines),
        errors: Some(diag.errors),
        incomplete: diag.incomplete,
        complete: diag.complete,
        recovered: false,
    }
}

fn sync_diagnostics(state: &State) -> PeerLogDiagnostics {
    PeerLogDiagnostics {
        queued_records: 0,
        queued_bytes: 0,
        written_records: state.written_records,
        written_bytes: state.written_bytes,
        dropped_lines: 0,
        dropped_bytes: 0,
        oversize_lines: 0,
        errors: state.errors,
        incomplete: state.failed,
        complete: state.finished,
        tick: state.tick,
        next_sequence: state.next_sequence,
    }
}

fn async_diagnostics(diag: &Diag) -> PeerLogDiagnostics {
    PeerLogDiagnostics {
        queued_records: diag.queued_records,
        queued_bytes: diag.queued_bytes,
        written_records: diag.written_records,
        written_bytes: diag.written_bytes,
        dropped_lines: diag.dropped_lines,
        dropped_bytes: diag.dropped_bytes,
        oversize_lines: diag.oversize_lines,
        errors: diag.errors,
        incomplete: diag.incomplete,
        complete: diag.complete,
        tick: diag.tick,
        next_sequence: diag.next_sequence,
    }
}

fn publish_async_diag(session: &str, peer: u32, diag: &PeerLogDiagnostics, warn: bool) {
    let level = if warn { "WARN" } else { "INFO" };
    let sequence = diag.next_sequence.saturating_sub(1);
    super::ring::push_with(
        level,
        PEER_ASYNC_TARGET,
        format!(
            "t={} peer={peer} peer_async queued_records={} queued_bytes={} written_records={} written_bytes={} dropped_lines={} dropped_bytes={} oversize_lines={} errors={} incomplete={} complete={} sequence={}",
            diag.tick,
            diag.queued_records,
            diag.queued_bytes,
            diag.written_records,
            diag.written_bytes,
            diag.dropped_lines,
            diag.dropped_bytes,
            diag.oversize_lines,
            diag.errors,
            u8::from(diag.incomplete),
            u8::from(diag.complete),
            sequence,
        ),
        typed_context(session, peer, Some(diag.tick), Some(sequence)),
        Some(completeness_from(diag)),
    );
}

struct EnqueueOutcome {
    result: io::Result<Option<PeerEnqueue>>,
    diag: Option<PeerLogDiagnostics>,
    warn: bool,
}

impl EnqueueOutcome {
    fn ok(receipt: Option<PeerEnqueue>) -> Self {
        Self {
            result: Ok(receipt),
            diag: None,
            warn: false,
        }
    }
}

fn publish_outcome(session: &str, peer: u32, outcome: &EnqueueOutcome) {
    if let Some(diag) = &outcome.diag {
        publish_async_diag(session, peer, diag, outcome.warn);
    }
}

fn enqueue_line(
    async_peer: &AsyncPeer,
    lossy: bool,
    tick: u64,
    level: tracing::Level,
    target: &str,
    text: String,
) -> EnqueueOutcome {
    let nbytes = (text.len() + 1) as u64;
    let line = {
        let mut bytes = Vec::with_capacity(text.len() + 1);
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(b'\n');
        bytes
    };
    let ring = text;
    let session = async_peer.shared.session.clone();
    let peer = async_peer.shared.peer;
    decide_enqueue(async_peer, lossy, nbytes, tick, |sequence| Job::Line {
        sequence,
        nbytes,
        line,
        level: level.as_str().to_owned(),
        target: target.to_owned(),
        ring,
        context: typed_context(&session, peer, Some(tick), Some(sequence)),
    })
}

fn reserve_trace(async_peer: &AsyncPeer, name: &str) -> io::Result<()> {
    let mut diag = async_peer.shared.diag.lock();
    if diag.trace_names.contains(name) {
        return Ok(());
    }
    if diag.trace_names.len() >= async_peer.shared.max_hash_traces {
        return Err(io::Error::other("checkpoint file limit reached"));
    }
    diag.trace_names.insert(name.to_owned());
    Ok(())
}

fn enqueue_hash(async_peer: &AsyncPeer, tick: u64, name: &str, row: String, text: String) -> EnqueueOutcome {
    let nbytes = (row.len() + text.len() + 1) as u64;
    let ring = text.clone();
    let line = {
        let mut bytes = Vec::with_capacity(text.len() + 1);
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(b'\n');
        bytes
    };
    let row = row.into_bytes();
    let name = name.to_owned();
    let session = async_peer.shared.session.clone();
    let peer = async_peer.shared.peer;
    decide_enqueue(async_peer, false, nbytes, tick, |sequence| Job::Hash {
        sequence,
        nbytes,
        name,
        row,
        line,
        ring,
        context: typed_context(&session, peer, Some(tick), Some(sequence)),
    })
}

fn decide_enqueue(
    async_peer: &AsyncPeer,
    lossy: bool,
    nbytes: u64,
    tick: u64,
    build: impl FnOnce(u64) -> Job,
) -> EnqueueOutcome {
    let mut diag = async_peer.shared.diag.lock();
    if diag.finished || diag.closing {
        return EnqueueOutcome {
            result: Err(io::Error::other("peer session already finished")),
            diag: None,
            warn: false,
        };
    }
    if diag.failed || diag.incomplete {
        return EnqueueOutcome {
            result: Err(io::Error::other("peer session had an IO failure")),
            diag: None,
            warn: false,
        };
    }
    let bounds = async_peer.shared.bounds;
    if nbytes > bounds.max_message_bytes as u64 || nbytes > bounds.max_queued_bytes as u64 {
        return reject_enqueue(&mut diag, lossy, nbytes, true);
    }
    let full = diag.queued_records >= bounds.max_records as u64
        || diag.queued_bytes.saturating_add(nbytes) > bounds.max_queued_bytes as u64;
    if full {
        return reject_enqueue(&mut diag, lossy, nbytes, false);
    }
    let sequence = diag.next_sequence;
    let job = build(sequence);
    {
        let mut queue = async_peer.shared.queue.lock();
        if queue.dropped || queue.worker_done {
            drop(queue);
            diag.failed = true;
            diag.incomplete = true;
            diag.errors += 1;
            let snap = async_diagnostics(&diag);
            return EnqueueOutcome {
                result: Err(io::Error::other("peer log worker stopped")),
                diag: Some(snap),
                warn: true,
            };
        }
        queue.jobs.push_back(job);
        async_peer.shared.queue_cv.notify_one();
    }
    diag.queued_records += 1;
    diag.queued_bytes += nbytes;
    diag.next_sequence += 1;
    let receipt = PeerEnqueue { tick, sequence };
    drop(diag);
    async_peer
        .shared
        .last_enqueue
        .lock()
        .insert(thread::current().id(), receipt);
    EnqueueOutcome::ok(Some(receipt))
}

fn reject_enqueue(diag: &mut Diag, lossy: bool, nbytes: u64, oversize: bool) -> EnqueueOutcome {
    if lossy {
        diag.dropped_lines += 1;
        diag.dropped_bytes += nbytes;
        if oversize {
            diag.oversize_lines += 1;
        }
        let snap = async_diagnostics(diag);
        return EnqueueOutcome {
            result: Ok(None),
            diag: Some(snap),
            warn: true,
        };
    }
    diag.failed = true;
    diag.incomplete = true;
    diag.errors += 1;
    let snap = async_diagnostics(diag);
    let message = if oversize {
        "async writer record exceeds max_message_bytes"
    } else {
        "async writer queue is full"
    };
    EnqueueOutcome {
        result: Err(io::Error::other(message)),
        diag: Some(snap),
        warn: true,
    }
}

fn drain_async(async_peer: &AsyncPeer, closing: bool, max_wait_records: usize) -> io::Result<()> {
    let (ack_tx, ack_rx) = mpsc::channel();
    {
        let _gate = async_peer.shared.gate.lock();
        let mut diag = async_peer.shared.diag.lock();
        if diag.finished {
            return Ok(());
        }
        let mut queue = async_peer.shared.queue.lock();
        if queue.dropped || queue.worker_done {
            return Err(io::Error::other("peer log worker stopped"));
        }
        let queued = diag.queued_records;
        if queued > max_wait_records as u64 {
            if closing {
                diag.closing = true;
                diag.incomplete = true;
                diag.errors += 1;
            }
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("async writer queue depth {queued} exceeds drain bound {max_wait_records}"),
            ));
        }
        if closing {
            diag.closing = true;
        }
        let through = diag
            .next_sequence
            .saturating_sub(1)
            .min(diag.written_through.saturating_add(max_wait_records as u64));
        async_peer
            .shared
            .waiters
            .lock()
            .push(Waiter { through, ack: ack_tx });
        queue.wake = true;
        async_peer.shared.queue_cv.notify_one();
    }
    match ack_rx.recv() {
        Ok(result) => result,
        Err(_) => Err(io::Error::other("peer log worker stopped")),
    }
}

/// Starts the peer's writer thread over `io` (the open log, its segment index and limits).
/// One below `max_records`: a queue at `max_records` is saturated (the producer drops the next
/// record), which is where a stalled sink leaves it.
fn default_drain_bound(bounds: AsyncWriterBounds) -> usize {
    bounds.max_records.saturating_sub(1)
}

fn spawn_async(session: &str, peer: u32, bounds: AsyncWriterBounds, io: SessionIo) -> io::Result<AsyncPeer> {
    let max_hash_traces = io.max_hash_traces;
    let shared = std::sync::Arc::new(Shared {
        gate: Mutex::new(()),
        diag: Mutex::new(Diag::new()),
        queue: Mutex::new(QueueState {
            jobs: VecDeque::with_capacity(bounds.max_records),
            wake: false,
            in_flight: false,
            persisting: false,
            dropped: false,
            worker_done: false,
        }),
        queue_cv: Condvar::new(),
        last_enqueue: Mutex::new(HashMap::new()),
        waiters: Mutex::new(Vec::new()),
        bounds,
        drain_bound: AtomicUsize::new(default_drain_bound(bounds)),
        max_hash_traces,
        session: session.to_owned(),
        peer,
        rotations: AtomicU64::new(0),
        lease: Mutex::new(None),
    });
    let thread_shared = std::sync::Arc::clone(&shared);
    let worker = thread::Builder::new()
        .name("regia-peer-log".into())
        .spawn(move || {
            worker_loop(thread_shared, io);
        })?;
    Ok(AsyncPeer {
        shared,
        worker: Mutex::new(Some(worker)),
    })
}

fn worker_loop(shared: std::sync::Arc<Shared>, mut io: SessionIo) {
    loop {
        enum Next {
            Job(Job),
            Wake,
            Exit,
        }
        let next = {
            let mut queue = shared.queue.lock();
            while !queue.dropped && !queue.wake && queue.jobs.is_empty() {
                shared.queue_cv.wait(&mut queue);
            }
            if queue.dropped {
                Next::Exit
            } else if let Some(job) = queue.jobs.pop_front() {
                queue.in_flight = true;
                Next::Job(job)
            } else {
                queue.wake = false;
                Next::Wake
            }
        };
        match next {
            Next::Exit => break,
            Next::Wake => poke(&shared, &mut io),
            Next::Job(Job::Line {
                sequence,
                nbytes,
                line,
                level,
                target,
                ring,
                context,
            }) => {
                let result = write_human(&mut io, &line);
                if let Ok(added) = result {
                    shared.rotations.fetch_add(added, Ordering::Relaxed);
                }
                if account(&shared, sequence, nbytes, result.is_ok()) {
                    break;
                }
                if result.is_ok() {
                    super::ring::push_with(&level, &target, ring, context, None);
                } else {
                    let snap = async_diagnostics(&shared.diag.lock());
                    publish_async_diag(&shared.session, shared.peer, &snap, true);
                }
                poke(&shared, &mut io);
            }
            Next::Job(Job::Hash {
                sequence,
                nbytes,
                name,
                row,
                line,
                ring,
                context,
            }) => {
                let result = append_hash(&mut io, &name, &row).and_then(|hash_added| {
                    write_human(&mut io, &line).map(|human_added| hash_added + human_added)
                });
                if let Ok(added) = result {
                    shared.rotations.fetch_add(added, Ordering::Relaxed);
                }
                if account(&shared, sequence, nbytes, result.is_ok()) {
                    break;
                }
                if result.is_ok() {
                    super::ring::push_with("INFO", "regia_core::log::hash_trace", ring, context, None);
                } else {
                    let snap = async_diagnostics(&shared.diag.lock());
                    publish_async_diag(&shared.session, shared.peer, &snap, true);
                }
                poke(&shared, &mut io);
            }
        }
    }
    {
        let _gate = shared.gate.lock();
        let mut queue = shared.queue.lock();
        queue.in_flight = false;
        queue.worker_done = true;
        for waiter in shared.waiters.lock().drain(..) {
            let _ = waiter.ack.send(Err(io::Error::other("peer log worker stopped")));
        }
    }
    // Hand buffered bytes to the OS while the lease is still held, then release the lease, then
    // drop the writers. No sync and no sink flush: `Drop` may be waiting in `join`, and a sink
    // already flushes after every line.
    if let LogOut::File(writer) = &mut io.log {
        let _ = writer.flush();
    }
    for slot in io.hashes.values_mut() {
        let _ = slot.writer.flush();
    }
    drop(shared.lease.lock().take());
    drop(io);
}

/// Accounts for one completed worker write and returns `true` when `Drop` already detached the
/// worker while the write was in flight.
fn account(shared: &Shared, sequence: u64, nbytes: u64, ok: bool) -> bool {
    let _gate = shared.gate.lock();
    let mut diag = shared.diag.lock();
    let mut queue = shared.queue.lock();
    queue.in_flight = false;
    if queue.dropped {
        return true;
    }
    diag.queued_records = diag.queued_records.saturating_sub(1);
    diag.queued_bytes = diag.queued_bytes.saturating_sub(nbytes);
    diag.written_through = sequence;
    if ok {
        diag.written_records += 1;
        diag.written_bytes += nbytes;
    } else {
        diag.errors += 1;
        diag.failed = true;
        diag.incomplete = true;
    }
    false
}

fn append_hash(io: &mut SessionIo, name: &str, row: &[u8]) -> io::Result<u64> {
    if io.hashes.len() >= io.max_hash_traces && !io.hashes.contains_key(name) {
        return Err(io::Error::other("checkpoint file limit reached"));
    }
    if retention::hash_row_too_wide(row.len() as u64, io.max_file_bytes) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "checkpoint row exceeds max_file_bytes",
        ));
    }
    accept_hash_row(
        &io.directory,
        &mut io.hashes,
        &mut io.segments,
        name,
        row,
        io.max_file_bytes,
    )
}

fn accept_hash_row(
    dir: &Path,
    hashes: &mut BTreeMap<String, HashSlot>,
    segments: &mut SegmentIndex,
    name: &str,
    row: &[u8],
    max_file_bytes: u64,
) -> io::Result<u64> {
    let cap = max_file_bytes.max(2);
    let mut rotations = 0u64;
    if !hashes.contains_key(name) {
        let file_name = retention::hash_file_name(name, 1);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(&file_name))?;
        segments.note_hash(name, 1, &file_name);
        retention::publish_hash_meta(dir, name, 1, &file_name)?;
        retention::publish_manifest(dir, segments)?;
        hashes.insert(
            name.to_owned(),
            HashSlot {
                writer: BufWriter::new(file),
                bytes: 0,
                seq: 1,
            },
        );
    } else {
        let bytes = hashes.get(name).map_or(0, |slot| slot.bytes);
        if bytes > 0 && bytes.saturating_add(row.len() as u64) > cap {
            let seq = hashes.get(name).map_or(1, |slot| slot.seq);
            let next = seq.saturating_add(1);
            let file_name = retention::hash_file_name(name, next);
            let Some(slot) = hashes.get_mut(name) else {
                return Err(io::Error::other("checkpoint file missing"));
            };
            slot.writer.flush()?;
            slot.writer.get_ref().sync_all()?;
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(&file_name))?;
            slot.writer = BufWriter::new(file);
            slot.bytes = 0;
            slot.seq = next;
            segments.note_hash(name, next, &file_name);
            retention::publish_hash_meta(dir, name, next, &file_name)?;
            retention::publish_manifest(dir, segments)?;
            rotations = 1;
        }
    }
    let Some(slot) = hashes.get_mut(name) else {
        return Err(io::Error::other("checkpoint file missing"));
    };
    slot.writer.write_all(row)?;
    slot.bytes = slot.bytes.saturating_add(row.len() as u64);
    Ok(rotations)
}

fn poke(shared: &Shared, io: &mut SessionIo) {
    let through = shared.diag.lock().written_through;
    let due = {
        let mut waiters = shared.waiters.lock();
        let mut due = Vec::new();
        let mut keep = Vec::new();
        for waiter in waiters.drain(..) {
            if waiter.through <= through {
                due.push(waiter);
            } else {
                keep.push(waiter);
            }
        }
        *waiters = keep;
        due
    };
    if due.is_empty() {
        return;
    }
    {
        // Set under the queue lock so `Drop` sees either `dropped` here or `persisting` there.
        let mut queue = shared.queue.lock();
        if queue.dropped {
            drop(queue);
            for waiter in due {
                let _ = waiter.ack.send(Err(io::Error::other("peer log dropped")));
            }
            return;
        }
        queue.persisting = true;
    }
    let persist_result = persist(io);
    shared.queue.lock().persisting = false;
    let failed = {
        let mut diag = shared.diag.lock();
        if persist_result.is_err() {
            diag.errors += 1;
            diag.failed = true;
            diag.incomplete = true;
        }
        diag.failed || diag.incomplete
    };
    let detail = persist_result.err().map(|err| err.to_string());
    for waiter in due {
        let result = if failed {
            Err(io::Error::other(
                detail
                    .clone()
                    .unwrap_or_else(|| "peer session had an IO failure".to_owned()),
            ))
        } else {
            Ok(())
        };
        let _ = waiter.ack.send(result);
    }
}

fn persist(io: &mut SessionIo) -> io::Result<()> {
    io.log.persist()?;
    for slot in io.hashes.values_mut() {
        slot.writer.flush()?;
        slot.writer.get_ref().sync_all()?;
    }
    Ok(())
}

fn write_human(io: &mut SessionIo, line: &[u8]) -> io::Result<u64> {
    match &mut io.log {
        LogOut::Sink(writer) => {
            writer.write_all(line)?;
            writer.flush()?;
            Ok(0)
        }
        LogOut::File(writer) => {
            let added = retention::rotate_human_if_needed(
                &io.directory,
                writer,
                &mut io.log_bytes,
                &mut io.segments,
                line.len() as u64,
                io.max_file_bytes,
            )?;
            writer.write_all(line)?;
            io.log_bytes = io.log_bytes.saturating_add(line.len() as u64);
            Ok(added)
        }
    }
}

fn ensure_open(state: &State) -> io::Result<()> {
    if state.finished {
        return Err(io::Error::other("peer session already finished"));
    }
    if state.failed {
        return Err(io::Error::other("peer session had an IO failure"));
    }
    Ok(())
}

fn sync_state(state: &mut State) -> io::Result<()> {
    let result = (|| {
        state.log.flush()?;
        state.log.get_ref().sync_all()?;
        for slot in state.hashes.values_mut() {
            slot.writer.flush()?;
            slot.writer.get_ref().sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        state.failed = true;
        state.errors += 1;
    }
    result
}

fn validate_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 96
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid session or trace name",
        ));
    }
    Ok(())
}

/// Session names are 1–96 ASCII letters, digits, hyphens or underscores.
/// `unclean-` and `pending-` are reserved, case insensitive.
///
/// # Errors
/// `InvalidInput` when the name is empty, too long, has another character, or uses a reserved prefix.
pub(super) fn validate_session(name: &str) -> io::Result<()> {
    validate_name(name)?;
    let folded = name.to_ascii_lowercase();
    if folded.starts_with("unclean-") || folded.starts_with("pending-") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reserved session prefix",
        ));
    }
    Ok(())
}

fn escaped(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            let _ = write!(out, "{}", c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Policy name in `privacy.txt`. Report-source and outbox jobs treat only this name as a
/// sanitized recovery payload.
pub const RECOVERY_PRIVACY_POLICY: &str = "regia.recovery.privacy";

/// `privacy.txt` schema. A reader accepts this version; older directories have no manifest.
pub const RECOVERY_PRIVACY_POLICY_VERSION: u32 = 1;

/// Upper bound on bytes read from a session log and on bytes written to `lastlines.log`,
/// applied after privacy replacement. `SessionOptions::tail_bytes` is clamped to this.
pub const RECOVERY_REPORT_BYTE_CAP: u64 = 8 * 1024 * 1024;

/// File names a published recovery report may contain. Anything else is unknown content.
pub const RECOVERY_REPORT_FILES: [&str; 3] = ["report.txt", "lastlines.log", "privacy.txt"];

/// Evidence of a previous peer session without a successful clean completion.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UncleanSession {
    /// Previous session directory name, including the peer suffix.
    pub session: String,
    /// Atomically published `unclean-<session>-peer<id>` directory.
    pub directory: PathBuf,
    /// Number of nonempty human log lines retained in the published tail.
    pub lines: usize,
    /// Report fields and tail lines passed through `privacy::scrub_report` before publication.
    pub sanitized: bool,
    /// The published tail kept every selected line: no partial line, no invalid UTF-8, and the
    /// scrubbed text fit in the byte cap without dropping a line.
    pub complete: bool,
    /// [`RECOVERY_PRIVACY_POLICY_VERSION`] written into `privacy.txt`.
    pub policy_version: u32,
}

/// Parsed `privacy.txt` for one published recovery directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryManifest {
    /// [`RECOVERY_PRIVACY_POLICY`] when the file is one of ours.
    pub policy: String,
    /// [`RECOVERY_PRIVACY_POLICY_VERSION`] the file claims.
    pub policy_version: u32,
    /// Report text was passed through the privacy scrubber.
    pub sanitized: bool,
    /// See [`UncleanSession::complete`].
    pub complete: bool,
    /// The selected window was not valid UTF-8. Replacement characters are explicit.
    pub invalid_utf8: bool,
    /// The byte window started mid-line and that fragment was omitted.
    pub partial_line: bool,
    /// Byte length of the published `lastlines.log`, measured after scrubbing and the cap.
    pub published_bytes: u64,
    /// Bytes read from `session.log` for this report, at most the clamped tail cap.
    pub source_bytes: u64,
    /// Nonempty scrubbed lines in `lastlines.log`.
    pub lines: u64,
}

/// Arms the next recovery publication to fail after the staged files are synced and before
/// the directory is renamed. Staging is removed. One shot. Hosts do not call this.
#[doc(hidden)]
pub fn arm_recovery_publish_interrupt() {
    PUBLISH_INTERRUPT.store(true, Ordering::SeqCst);
}

/// Whether `dir` is a finished sanitized recovery report an outbox job may select.
///
/// True only when the directory name starts with `unclean-`, the directory is a real directory,
/// and `privacy.txt` names [`RECOVERY_PRIVACY_POLICY`] at [`RECOVERY_PRIVACY_POLICY_VERSION`]
/// with `sanitized=1`. A `pending-*` staging directory is not published. Tail completeness is
/// [`RecoveryManifest::complete`] and is not required here.
#[must_use]
pub fn is_published_recovery_report(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !name.starts_with("unclean-") {
        return false;
    }
    match read_recovery_manifest(dir) {
        Ok(manifest) => {
            manifest.sanitized
                && manifest.policy == RECOVERY_PRIVACY_POLICY
                && manifest.policy_version == RECOVERY_PRIVACY_POLICY_VERSION
        }
        Err(_) => false,
    }
}

/// Reads one allowlisted report file. Symlinks, other file types, names outside
/// [`RECOVERY_REPORT_FILES`] and paths that resolve outside `dir` are refused.
/// The returned bytes are whatever the file holds; publication writes only scrubbed text.
///
/// # Errors
/// Returns an error when the name is unknown, the file is a link or not a regular file,
/// the file resolves outside `dir`, or it is larger than [`RECOVERY_REPORT_BYTE_CAP`].
pub fn read_recovery_file(dir: &Path, name: &str) -> io::Result<Vec<u8>> {
    if !RECOVERY_REPORT_FILES.contains(&name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown recovery report file",
        ));
    }
    let (file, len) = open_regular_inside(dir, name)?;
    if len > RECOVERY_REPORT_BYTE_CAP {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery report file exceeds the byte cap",
        ));
    }
    let mut bytes = Vec::new();
    file.take(RECOVERY_REPORT_BYTE_CAP + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RECOVERY_REPORT_BYTE_CAP {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery report file exceeds the byte cap",
        ));
    }
    Ok(bytes)
}

/// Parses `privacy.txt` in a recovery directory.
///
/// # Errors
/// Returns an error when the directory or the manifest is a link, not a regular file,
/// outside the directory, or not the key set this version writes.
pub fn read_recovery_manifest(dir: &Path) -> io::Result<RecoveryManifest> {
    let dir_meta = fs::symlink_metadata(dir)?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery report directory is a link or not a directory",
        ));
    }
    let bytes = read_recovery_file(dir, "privacy.txt")?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "recovery manifest is not utf-8"))?;
    let mut policy = None;
    let mut policy_version = None;
    let mut sanitized = None;
    let mut complete = None;
    let mut invalid_utf8 = None;
    let mut partial_line = None;
    let mut published_bytes = None;
    let mut source_bytes = None;
    let mut lines = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "recovery manifest line",
            ));
        };
        let parsed_flag = match value {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        };
        match key {
            "policy" => policy = Some(value.to_owned()),
            "policy_version" => {
                policy_version = Some(value.parse::<u32>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "recovery manifest policy_version")
                })?);
            }
            "sanitized" => sanitized = parsed_flag,
            "complete" => complete = parsed_flag,
            "invalid_utf8" => invalid_utf8 = parsed_flag,
            "partial_line" => partial_line = parsed_flag,
            "published_bytes" => {
                published_bytes = Some(value.parse::<u64>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "recovery manifest published_bytes")
                })?);
            }
            "source_bytes" => {
                source_bytes = Some(value.parse::<u64>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "recovery manifest source_bytes")
                })?);
            }
            "lines" => {
                lines =
                    Some(value.parse::<u64>().map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "recovery manifest lines")
                    })?);
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unknown recovery manifest field",
                ));
            }
        }
    }
    Ok(RecoveryManifest {
        policy: policy.ok_or_else(manifest_field)?,
        policy_version: policy_version.ok_or_else(manifest_field)?,
        sanitized: sanitized.ok_or_else(manifest_field)?,
        complete: complete.ok_or_else(manifest_field)?,
        invalid_utf8: invalid_utf8.ok_or_else(manifest_field)?,
        partial_line: partial_line.ok_or_else(manifest_field)?,
        published_bytes: published_bytes.ok_or_else(manifest_field)?,
        source_bytes: source_bytes.ok_or_else(manifest_field)?,
        lines: lines.ok_or_else(manifest_field)?,
    })
}

fn manifest_field() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "recovery manifest field")
}

/// Checks the newest older inactive session for this peer. Active OS leases are skipped.
/// Existing evidence is not overwritten. IO failures are returned, never called a clean exit.
/// A marker contains `report.txt`, bounded `lastlines.log` and `privacy.txt`. It uploads nothing.
/// Report fields and tail lines are scrubbed; the peer's `session.log` and `.hash` files are not.
///
/// When the root has more entries than [`SessionOptions::retention`]'s scan budget, this
/// returns `QuotaExceeded` (`recovery scan incomplete`) and publishes no marker.
pub fn check_previous(
    root: &Path,
    current: &str,
    peer: u32,
    options: SessionOptions,
) -> io::Result<Option<UncleanSession>> {
    let scan = scan_previous(root, current, peer, options)?;
    if !scan.complete {
        return Err(io::Error::new(
            io::ErrorKind::QuotaExceeded,
            "recovery scan incomplete",
        ));
    }
    Ok(scan.found)
}

/// Like [`check_previous`], but reports a partial listing instead of failing it.
///
/// `found` is set only when `complete` is true. A partial listing publishes no marker,
/// because a newer session may be among the entries that were not classified.
///
/// # Errors
/// Returns directory and tail IO errors. An incomplete scan is `Ok` with `complete: false`.
pub fn scan_previous(
    root: &Path,
    current: &str,
    peer: u32,
    options: SessionOptions,
) -> io::Result<retention::RecoveryScan> {
    let _span = tracing::trace_span!("recover_peer_session").entered();
    validate_session(current)?;
    let policy = options.retention.normalized();
    let listed = retention::list_root(root, policy.max_scan_entries)?;
    if !listed.complete {
        return Ok(retention::RecoveryScan {
            found: None,
            complete: false,
            entries_visited: listed.entries_visited,
            entries_budget: policy.max_scan_entries,
            names_retained: listed.names_retained,
        });
    }
    let suffix = format!("-peer{peer}");
    let mut candidates = Vec::new();
    for entry in &listed.entries {
        if entry.is_symlink || !entry.is_dir {
            continue;
        }
        let Some(session) = entry.name.strip_suffix(&suffix) else {
            continue;
        };
        if session < current && validate_session(session).is_ok() {
            candidates.push((session.to_owned(), entry.name.clone()));
        }
    }
    // Sort identifiers, not the directory suffix: "a-" follows "a", but
    // "a--peer0" sorts before "a-peer0".
    candidates.sort();
    for (_, name) in candidates.into_iter().rev() {
        let source = root.join(&name);
        if !source.join("ready").try_exists()? {
            continue;
        }
        let lease = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(source.join("active.lock"))
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue, // creation not complete
            Err(e) => return Err(e),
        };
        match super::platform::try_lease(&lease) {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(e)) => return Err(e),
        }
        let marker = root.join(format!("unclean-{name}"));
        if source.join("clean").try_exists()? || marker.try_exists()? {
            return Ok(complete_scan(None, &listed, policy.max_scan_entries));
        }
        let prepared = prepare_report(&source, options)?;
        let found = UncleanSession {
            session: name.clone(),
            directory: marker,
            lines: prepared.lines.len(),
            sanitized: true,
            complete: prepared.complete,
            policy_version: RECOVERY_PRIVACY_POLICY_VERSION,
        };
        publish_report(root, &found, &prepared)?;
        let notice = crate::privacy::scrub_report(&format!(
            "t={} peer={peer} unclean_session session={name} lines={} sanitized=1 complete={} policy_version={} invalid_utf8={} partial_line={}",
            super::tick(),
            found.lines,
            u8::from(prepared.complete),
            RECOVERY_PRIVACY_POLICY_VERSION,
            u8::from(prepared.invalid_utf8),
            u8::from(prepared.partial_line),
        ));
        super::ring::push_with(
            "WARN",
            "regia_core::log::unclean",
            notice,
            super::ring::LogContext {
                session: Some(found.session.clone()),
                peer: Some(peer),
                tick: None,
                sequence: None,
            },
            Some(super::ring::LogCompleteness {
                queued_records: None,
                queued_bytes: None,
                dropped_lines: None,
                dropped_bytes: None,
                oversize_lines: None,
                errors: None,
                incomplete: true,
                complete: false,
                recovered: true,
            }),
        );
        return Ok(complete_scan(Some(found), &listed, policy.max_scan_entries));
    }
    Ok(complete_scan(None, &listed, policy.max_scan_entries))
}

fn complete_scan(
    found: Option<UncleanSession>,
    listed: &retention::RootList,
    budget: u64,
) -> retention::RecoveryScan {
    retention::RecoveryScan {
        found,
        complete: true,
        entries_visited: listed.entries_visited,
        entries_budget: budget,
        names_retained: listed.names_retained,
    }
}

static PUBLISH_INTERRUPT: AtomicBool = AtomicBool::new(false);

struct PreparedReport {
    lines: Vec<String>,
    source_bytes: u64,
    published_bytes: u64,
    invalid_utf8: bool,
    partial_line: bool,
    complete: bool,
}

fn tail_cap(requested: u64) -> u64 {
    requested.min(RECOVERY_REPORT_BYTE_CAP)
}

fn prepare_report(dir: &Path, options: SessionOptions) -> io::Result<PreparedReport> {
    let cap = tail_cap(options.tail_bytes);
    let (mut file, len) = match open_regular_inside(dir, "session.log") {
        // A process that ended inside a rotation can leave only the closed segments.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some(closed) = retention::newest_closed_human(dir) else {
                return Err(error);
            };
            open_regular_inside(dir, &closed)?
        }
        opened => opened?,
    };
    let from = len.saturating_sub(cap);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes)?;
    let source_bytes = bytes.len() as u64;
    let invalid_utf8 = std::str::from_utf8(&bytes).is_err();
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    let partial_line = if from > 0 {
        match text.split_once('\n') {
            Some((_, rest)) => text = rest.to_owned(),
            None => text.clear(),
        }
        true
    } else {
        false
    };
    let all: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    let window = &all[all.len().saturating_sub(options.tail_lines)..];
    let scrubbed: Vec<String> = window
        .iter()
        .map(|line| crate::privacy::scrub_report(line))
        .collect();
    let (lines, dropped) = cap_scrubbed(scrubbed, cap);
    let published_bytes = published_len(&lines);
    let complete = !invalid_utf8 && !partial_line && !dropped;
    Ok(PreparedReport {
        lines,
        source_bytes,
        published_bytes,
        invalid_utf8,
        partial_line,
        complete,
    })
}

fn published_len(lines: &[String]) -> u64 {
    lines.iter().map(|line| line.len() as u64 + 1).sum()
}

/// Drops oldest scrubbed lines until the tail fits. A single over-long line is omitted
/// whole so a cap cannot cut through a replacement token.
fn cap_scrubbed(mut lines: Vec<String>, max_bytes: u64) -> (Vec<String>, bool) {
    let mut dropped = false;
    loop {
        if published_len(&lines) <= max_bytes {
            return (lines, dropped);
        }
        dropped = true;
        if lines.len() <= 1 {
            lines.clear();
            return (lines, true);
        }
        lines.remove(0);
    }
}

fn open_regular_inside(dir: &Path, name: &str) -> io::Result<(File, u64)> {
    if name.is_empty() || name.contains(['/', '\\', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery report source name",
        ));
    }
    let dir_meta = fs::symlink_metadata(dir)?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery report directory is a link or not a directory",
        ));
    }
    let path = dir.join(name);
    let meta = fs::symlink_metadata(&path)?;
    let kind = meta.file_type();
    if kind.is_symlink() || !kind.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery report source is a link or not a regular file",
        ));
    }
    let root = fs::canonicalize(dir)?;
    let canon = fs::canonicalize(&path)?;
    if !canon.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery report source is outside the session directory",
        ));
    }
    let file = File::open(&path)?;
    Ok((file, meta.len()))
}

fn publish_report(root: &Path, found: &UncleanSession, prepared: &PreparedReport) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let staging = root.join(format!(
        "pending-{}-{}-{}",
        found.session,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&staging)?;
    let result = (|| {
        let report_body = crate::privacy::scrub_report(&format!(
            "REGIA UNCLEAN SESSION\nsession={}\nlines={}\npolicy={}\npolicy_version={}\nsanitized=1\ncomplete={}\nNo successful clean completion marker.\n",
            found.session,
            found.lines,
            RECOVERY_PRIVACY_POLICY,
            found.policy_version,
            u8::from(prepared.complete),
        ));
        {
            let mut report = File::create(staging.join("report.txt"))?;
            report.write_all(report_body.as_bytes())?;
            report.sync_all()?;
        }
        {
            let mut tail = File::create(staging.join("lastlines.log"))?;
            for line in &prepared.lines {
                writeln!(tail, "{line}")?;
            }
            tail.sync_all()?;
        }
        let manifest = crate::privacy::scrub_report(&format!(
            "policy={}\npolicy_version={}\nsanitized=1\ncomplete={}\ninvalid_utf8={}\npartial_line={}\npublished_bytes={}\nsource_bytes={}\nlines={}\n",
            RECOVERY_PRIVACY_POLICY,
            found.policy_version,
            u8::from(prepared.complete),
            u8::from(prepared.invalid_utf8),
            u8::from(prepared.partial_line),
            prepared.published_bytes,
            prepared.source_bytes,
            prepared.lines.len(),
        ));
        {
            let mut file = File::create(staging.join("privacy.txt"))?;
            file.write_all(manifest.as_bytes())?;
            file.sync_all()?;
        }
        if PUBLISH_INTERRUPT.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("recovery publication interrupted"));
        }
        fs::rename(&staging, &found.directory)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

// Centralize redaction before every human-line budget, including targets and hash-trace
// labels. The separately written exact checkpoint row never goes through this helper.
fn fit_private_human_line(text: &str, max_line_bytes: u64, max_file_bytes: u64) -> (String, bool) {
    let text = crate::privacy::redact_local_network(text);
    retention::fit_human_line(&text, max_line_bytes, max_file_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::TempDir;

    #[test]
    #[cfg(target_os = "linux")]
    fn a_disk_full_flush_never_publishes_clean() {
        let _serial = crate::log::ring::RING_TESTS.lock();
        let root = TempDir::new("peer-disk-full");
        let log = PeerLog::create(&root, "001", 0, SessionOptions::default()).expect("test operation");
        let PeerInner::Sync(state) = &log.inner else {
            panic!("the default writer is synchronous");
        };
        state.lock().log = BufWriter::new(
            OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .expect("test operation"),
        );
        log.line(tracing::Level::INFO, "net", format_args!("buffered event"))
            .expect("test operation");
        assert!(log.flush().is_err());
        assert!(log.finish().is_err());
        assert!(!log.directory().join("clean").exists());
        assert!(
            log.line(tracing::Level::INFO, "net", format_args!("after failure"))
                .is_err()
        );
    }

    #[test]
    fn failed_recovery_does_not_publish_a_partial_marker() {
        let _serial = crate::log::ring::RING_TESTS.lock();
        let root = TempDir::new("peer-recovery-error");
        let log = PeerLog::create(&root, "001", 0, SessionOptions::default()).expect("test operation");
        let directory = log.directory().to_owned();
        drop(log);
        fs::remove_file(directory.join("session.log")).expect("test operation");
        assert!(check_previous(&root, "002", 0, SessionOptions::default()).is_err());
        assert!(!root.join("unclean-001-peer0").exists());
    }

    /// The tail recovered from session `001`. Another test of this binary that starts a process holds a
    /// copy of the dropped lease until the new program runs, so a busy lease is asked again.
    fn recovered_tail(root: &Path) -> String {
        for _ in 0..500 {
            let found =
                check_previous(root, "002", 0, SessionOptions::default()).expect("the session is recovered");
            if let Some(found) = found {
                return fs::read_to_string(found.directory.join("lastlines.log")).expect("test operation");
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the lease of the dropped session stayed busy");
    }

    /// Options that move `session.log` aside after about one line.
    fn small_segments() -> SessionOptions {
        let mut options = SessionOptions::default();
        options.retention.max_file_bytes = 60;
        options
    }

    #[test]
    fn a_failed_rotation_keeps_the_live_file_and_its_tail() {
        let _serial = crate::log::ring::RING_TESTS.lock();
        let root = TempDir::new("peer-rotate-fail");
        let log = PeerLog::create(&root, "001", 0, small_segments()).expect("test operation");
        log.line(
            tracing::Level::INFO,
            "net",
            format_args!("before the failed rotation"),
        )
        .expect("test operation");
        let logs = || {
            let mut names: Vec<_> = fs::read_dir(log.directory())
                .expect("test operation")
                .map(|entry| entry.expect("test operation").file_name())
                .filter(|name| name.to_string_lossy().ends_with(".log"))
                .collect();
            names.sort();
            names
        };
        let before = logs();
        retention::FAIL_LIVE_REPLACEMENT.set(true);
        let refused = log.line(tracing::Level::INFO, "net", format_args!("does not fit any more"));
        retention::FAIL_LIVE_REPLACEMENT.set(false);
        assert!(refused.is_err());
        let live = fs::read_to_string(log.directory().join("session.log")).expect("the live file stays");
        assert!(live.contains("before the failed rotation"), "{live}");
        assert_eq!(logs(), before, "no segment of the failed rotation is left");
        drop(log);
        let tail = recovered_tail(&root);
        assert!(tail.contains("before the failed rotation"), "{tail}");
    }

    #[test]
    fn recovery_reads_the_closed_segment_when_a_rotation_was_cut_short() {
        let _serial = crate::log::ring::RING_TESTS.lock();
        let root = TempDir::new("peer-rotate-cut");
        let log = PeerLog::create(&root, "001", 0, SessionOptions::default()).expect("test operation");
        log.line(
            tracing::Level::INFO,
            "net",
            format_args!("last line before the kill"),
        )
        .expect("test operation");
        let directory = log.directory().to_owned();
        drop(log);
        // Killed after the live file moved and before the next one took its name.
        fs::write(directory.join("session.000001.log"), "older segment\n").expect("test operation");
        fs::rename(
            directory.join("session.log"),
            directory.join("session.000002.log"),
        )
        .expect("test operation");
        let tail = recovered_tail(&root);
        assert!(tail.contains("last line before the kill"), "{tail}");
    }

    #[test]
    fn dropping_flushes_before_releasing_the_lease_without_claiming_clean() {
        let _serial = crate::log::ring::RING_TESTS.lock();
        let root = TempDir::new("peer-drop");
        let log = PeerLog::create(&root, "001", 0, SessionOptions::default()).expect("test operation");
        log.set_tick(9);
        log.line(tracing::Level::INFO, "net", format_args!("last buffered event"))
            .expect("test operation");
        drop(log);
        let found = check_previous(&root, "002", 0, SessionOptions::default())
            .expect("test operation")
            .expect("test operation");
        let tail = fs::read_to_string(found.directory.join("lastlines.log")).expect("test operation");
        assert!(tail.ends_with("t=9 peer=0 INFO net last buffered event\n"));
        assert!(!root.join("001-peer0/clean").exists());
    }

    /// Flushes stall until released once `armed` is set; writes never stall. Dropping it reports
    /// on `dropped`, which the worker does only after it released the lease.
    struct StallFlushSink {
        armed: std::sync::Arc<AtomicBool>,
        entered: Option<mpsc::Sender<()>>,
        release: Option<mpsc::Receiver<()>>,
        dropped: mpsc::Sender<()>,
    }

    impl Write for StallFlushSink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.armed.load(Ordering::SeqCst) {
                if let Some(entered) = self.entered.take() {
                    let _ = entered.send(());
                }
                if let Some(release) = self.release.take() {
                    let _ = release.recv();
                }
            }
            Ok(())
        }
    }

    impl Drop for StallFlushSink {
        fn drop(&mut self) {
            let _ = self.dropped.send(());
        }
    }

    fn lease_is_held(directory: &Path) -> bool {
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.join("active.lock"))
            .expect("open lease file");
        match crate::log::platform::try_lease(&probe) {
            Ok(()) => false,
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(err)) => panic!("lease probe failed: {err}"),
        }
    }

    /// KI-CR-001: a worker inside `persist` (a waiter's flush + sync) is not joined by `Drop`,
    /// and the session lease stays locked until that worker has exited.
    #[test]
    fn ki_cr_001_drop_does_not_join_a_worker_inside_persist() {
        let _serial = crate::log::ring::RING_TESTS.lock();
        let root = TempDir::new("peer-drop-persist");
        let armed = std::sync::Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (dropped_tx, dropped_rx) = mpsc::channel();
        let sink = StallFlushSink {
            armed: std::sync::Arc::clone(&armed),
            entered: Some(entered_tx),
            release: Some(release_rx),
            dropped: dropped_tx,
        };
        let options = SessionOptions::default().with_async_writer(AsyncWriterBounds::default());
        let log =
            PeerLog::create_with_log_sink(&root, "001", 5, options, Box::new(sink)).expect("test operation");
        log.flush()
            .expect("the begin line drains before the flush stalls");
        let directory = log.directory().to_owned();
        let PeerInner::Async(async_peer) = &log.inner else {
            panic!("a log sink needs the async writer");
        };
        // A waiter for records already written sends the worker straight into `persist`.
        armed.store(true, Ordering::SeqCst);
        let (ack_tx, _ack_rx) = mpsc::channel();
        let through = async_peer.shared.diag.lock().written_through;
        async_peer
            .shared
            .waiters
            .lock()
            .push(Waiter { through, ack: ack_tx });
        async_peer.shared.queue.lock().wake = true;
        async_peer.shared.queue_cv.notify_one();
        entered_rx
            .recv()
            .expect("worker stalled in the sink flush of persist");

        drop(log);
        assert!(
            lease_is_held(&directory),
            "the lease must outlive a worker still inside persist"
        );
        release_tx.send(()).expect("release the sink flush");
        dropped_rx.recv().expect("worker exited and dropped the sink");
        assert!(
            !lease_is_held(&directory),
            "the worker releases the lease when it exits"
        );
        assert!(!directory.join("clean").exists());
    }
}
