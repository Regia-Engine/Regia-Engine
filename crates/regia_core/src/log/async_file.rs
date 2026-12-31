// SPDX-License-Identifier: MPL-2.0
//! Bounded standard-session file writer. See ADR-11291.
// The browser stand-ins for file handles and locks have no destructor.
#![cfg_attr(target_arch = "wasm32", allow(clippy::drop_non_drop))]

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(any(windows, test))]
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use tracing_subscriber::fmt::MakeWriter;

/// Bounds and optional sinks for the worker. No file IO runs on event producers.
#[derive(Debug, Clone)]
pub struct AsyncFileOptions {
    /// Pending events (default 1024; zero is raised to one).
    pub queue_records: usize,
    /// Maximum formatted bytes per event (default 64 KiB); larger events are dropped whole.
    pub max_event_bytes: usize,
    /// Soft byte cap per output file (default 64 MiB); warnings/errors bypass it.
    pub max_file_bytes: u64,
    /// Optional JSONL file, created exclusively. Rows contain level, tick and message.
    pub jsonl: Option<PathBuf>,
    /// Archive inactive older session logs with this zstd executable; default off.
    /// Failure preserves the original. Runs only on the worker, never on a frame thread.
    pub zstd: Option<PathBuf>,
}

impl Default for AsyncFileOptions {
    fn default() -> Self {
        Self {
            queue_records: 1024,
            max_event_bytes: 64 * 1024,
            max_file_bytes: 64 * 1024 * 1024,
            jsonl: None,
            zstd: None,
        }
    }
}

/// Nontransactional snapshot of worker counters. Counts are events except `capped`/`failures`.
#[derive(Debug, Default, Clone, Copy, serde::Serialize)]
pub struct AsyncFileStats {
    /// Events offered, including events too large to enqueue.
    pub offered: u64,
    /// Events discarded because the queue is full or disconnected.
    pub dropped: u64,
    /// Events exceeding the event-byte bound.
    pub oversize: u64,
    /// Accepted events handled by the worker (including collapsed/capped/failed output).
    pub processed: u64,
    /// Identical events collapsed into summaries.
    pub repeated: u64,
    /// Output records omitted at a per-file cap (one event may count twice).
    pub capped: u64,
    /// Output files disabled after IO failure; each file contributes at most once.
    pub failures: u64,
    /// Older session files archived successfully.
    pub archived: u64,
    /// Archive attempts that failed; original files stay in place.
    pub archive_failures: u64,
}

#[derive(Default)]
struct Counters {
    offered: AtomicU64,
    dropped: AtomicU64,
    oversize: AtomicU64,
    processed: AtomicU64,
    repeated: AtomicU64,
    capped: AtomicU64,
    failures: AtomicU64,
    archived: AtomicU64,
    archive_failures: AtomicU64,
}
impl Counters {
    fn snapshot(&self) -> AsyncFileStats {
        AsyncFileStats {
            offered: self.offered.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            oversize: self.oversize.load(Ordering::Relaxed),
            processed: self.processed.load(Ordering::Acquire),
            repeated: self.repeated.load(Ordering::Relaxed),
            capped: self.capped.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            archived: self.archived.load(Ordering::Relaxed),
            archive_failures: self.archive_failures.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone)]
struct Record {
    text: String,
    level: &'static str,
    tick: u64,
}
impl Record {
    fn severe(&self) -> bool {
        matches!(self.level, "WARN" | "ERROR")
    }
    fn key(&self) -> String {
        // Numeric TickFormat prefixes and formatter timestamps are context, not identity.
        self.text
            .split_inclusive('\n')
            .map(|line| {
                let line = line
                    .strip_prefix("t=")
                    .and_then(|s| s.split_once(' '))
                    .filter(|(tick, _)| !tick.is_empty() && tick.bytes().all(|b| b.is_ascii_digit()))
                    .map_or(line, |(_, text)| text);
                let Some((stamp, text)) = line.split_once(' ') else {
                    return line;
                };
                let bytes = stamp.as_bytes();
                if bytes.len() >= 20
                    && bytes[4] == b'-'
                    && bytes[7] == b'-'
                    && bytes[10] == b'T'
                    && bytes[13] == b':'
                    && bytes[16] == b':'
                {
                    text
                } else {
                    line
                }
            })
            .collect()
    }
}
#[cfg(any(windows, test))]
const SLOT_EMPTY: u8 = 0;
#[cfg(any(windows, test))]
const SLOT_WRITING: u8 = 1;
#[cfg(any(windows, test))]
const SLOT_PENDING: u8 = 2;
#[cfg(any(windows, test))]
const SLOT_WRITTEN: u8 = 3;

/// Extra slots beyond `queue_records` so concurrent producers claiming a slot before `try_send`
/// do not starve the channel bound (the bounded channel still enforces `queue_records`).
#[cfg(any(windows, test))]
const EXTRA_SLOTS: usize = 64;

#[cfg(any(windows, test))]
struct PendingSlot {
    state: AtomicU8,
    seq: AtomicU64,
    entry: parking_lot::RwLock<Option<Record>>,
}

#[cfg(any(windows, test))]
impl PendingSlot {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(SLOT_EMPTY),
            seq: AtomicU64::new(0),
            entry: parking_lot::RwLock::new(None),
        }
    }
}

/// Shared pending-record slots and duplicated OS file handles so a Windows `DLL_PROCESS_DETACH`
/// callback (`ExitProcess`) can drain queued records directly on the exiting thread after the OS
/// has already terminated background worker threads.
#[cfg(any(windows, test))]
struct ExitDrain {
    slots: Box<[PendingSlot]>,
    /// Records admitted to the queue and not yet taken by the worker; at most `queue_records`.
    queued: AtomicUsize,
    queue_records: usize,
    alloc_cursor: AtomicUsize,
    next_seq: AtomicU64,
    text_file: File,
    json_file: Option<File>,
    drained: AtomicBool,
}

#[cfg(any(windows, test))]
impl ExitDrain {
    fn new(queue_records: usize, text_file: File, json_file: Option<File>) -> Self {
        let queue_records = queue_records.max(1);
        let len = queue_records.saturating_add(EXTRA_SLOTS);
        let slots = (0..len).map(|_| PendingSlot::new()).collect();
        Self {
            slots,
            queued: AtomicUsize::new(0),
            queue_records,
            alloc_cursor: AtomicUsize::new(0),
            next_seq: AtomicU64::new(1),
            text_file,
            json_file,
            drained: AtomicBool::new(false),
        }
    }

    /// Counts one record into the queue, or refuses it when the queue is full. A stalled worker
    /// leaves nearly every slot pending, so a refusal here keeps a log storm from searching all of
    /// them for each dropped event on the producer's thread.
    fn admit(&self) -> bool {
        if self.queued.load(Ordering::Relaxed) >= self.queue_records {
            return false;
        }
        if self.queued.fetch_add(1, Ordering::Relaxed) >= self.queue_records {
            self.leave_queue();
            return false;
        }
        true
    }

    /// Uncounts an admitted record: the worker took it, or it never reached the queue.
    fn leave_queue(&self) {
        self.queued.fetch_sub(1, Ordering::Relaxed);
    }

    fn store(&self, record: Record) -> Option<usize> {
        let len = self.slots.len();
        let start = self.alloc_cursor.fetch_add(1, Ordering::Relaxed) % len;
        for offset in 0..len {
            let idx = (start + offset) % len;
            let slot = &self.slots[idx];
            if slot
                .state
                .compare_exchange(SLOT_EMPTY, SLOT_WRITING, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
                *slot.entry.write() = Some(record);
                slot.seq.store(seq, Ordering::Relaxed);
                slot.state.store(SLOT_PENDING, Ordering::Release);
                return Some(idx);
            }
        }
        None
    }

    fn read_slot(&self, idx: usize) -> Option<Record> {
        self.slots[idx].entry.read().clone()
    }

    fn mark_written(&self, idx: usize) {
        self.slots[idx].state.store(SLOT_WRITTEN, Ordering::Release);
    }

    fn release_slot(&self, idx: usize) {
        let slot = &self.slots[idx];
        slot.state.store(SLOT_WRITTEN, Ordering::Release);
        *slot.entry.write() = None;
        slot.state.store(SLOT_EMPTY, Ordering::Release);
    }

    /// Drains all `SLOT_PENDING` records in FIFO order directly to the duplicated OS file handles.
    ///
    /// Performs no heap allocations, no blocking lock acquisitions, and no thread waits, so it is
    /// safe to call during Windows `DLL_PROCESS_DETACH` after `ExitProcess` has terminated all
    /// other threads. Runs at most once.
    fn emergency_drain(&self) {
        if self.drained.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut last_seq = 0u64;
        loop {
            let mut best: Option<(usize, u64)> = None;
            for (idx, slot) in self.slots.iter().enumerate() {
                if slot.state.load(Ordering::Acquire) != SLOT_PENDING {
                    continue;
                }
                let seq = slot.seq.load(Ordering::Relaxed);
                if seq <= last_seq {
                    continue;
                }
                if best.is_none_or(|(_, best_seq)| seq < best_seq) {
                    best = Some((idx, seq));
                }
            }
            let Some((idx, seq)) = best else {
                break;
            };
            last_seq = seq;
            if let Some(guard) = self.slots[idx].entry.try_read()
                && let Some(record) = guard.as_ref()
            {
                let mut text_file = &self.text_file;
                let _ = text_file.write_all(record.text.as_bytes());
                if let Some(mut json_file) = self.json_file.as_ref() {
                    let _ = write_jsonl_no_alloc(&mut json_file, record);
                }
            }
        }
    }
}

#[cfg(any(windows, test))]
fn write_json_escaped(w: &mut impl Write, text: &str) -> io::Result<()> {
    let bytes = text.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            0x08 => Some(b"\\b"),
            0x0c => Some(b"\\f"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0x00..=0x1f => None,
            _ => continue,
        };
        if start < i {
            w.write_all(&bytes[start..i])?;
        }
        if let Some(esc) = esc {
            w.write_all(esc)?;
        } else {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let buf = [
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[(b >> 4) as usize],
                HEX[(b & 0x0f) as usize],
            ];
            w.write_all(&buf)?;
        }
        start = i + 1;
    }
    if start < bytes.len() {
        w.write_all(&bytes[start..])?;
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn write_jsonl_no_alloc(w: &mut impl Write, record: &Record) -> io::Result<()> {
    write!(w, "{{\"level\":\"{}\",\"message\":\"", record.level)?;
    write_json_escaped(w, &record.text)?;
    writeln!(w, "\",\"tick\":{}}}", record.tick)
}

enum Command {
    Line(Record, Instant),
    #[cfg(any(windows, test))]
    Slot(usize, Instant),
    Flush(SyncSender<bool>),
}

/// Cloneable bounded producer for a session worker. Only the worker owns file handles during
/// normal operation; a duplicated handle is retained on Windows for emergency drain on
/// `ExitProcess`.
///
/// Event submission uses `try_send`; dropping the last producer closes the queue and the
/// worker drains it. Use `flush_within` before process exit; a kill can lose queued records.
#[derive(Clone)]
pub struct AsyncFileSink {
    tx: SyncSender<Command>,
    path: Arc<PathBuf>,
    counters: Arc<Counters>,
    max_event_bytes: usize,
    #[cfg(any(windows, test))]
    exit_drain: Option<Arc<ExitDrain>>,
}
impl std::fmt::Debug for AsyncFileSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncFileSink")
            .field("path", &self.path)
            .field("stats", &self.stats())
            .finish()
    }
}
impl AsyncFileSink {
    /// Creates the files on a new worker and returns after its initialization handshake.
    /// `max_files` retains the existing standard-session ownership and pruning policy.
    pub fn create(dir: &Path, max_files: usize, options: AsyncFileOptions) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(options.queue_records.max(1));
        let (ready, initialized) = mpsc::sync_channel(1);
        let counters = Arc::new(Counters::default());
        let shared = counters.clone();
        let dir = dir.to_path_buf();
        let max_event_bytes = options.max_event_bytes;
        let start = Instant::now();
        std::thread::Builder::new()
            .name("regia-log-file".into())
            .spawn(move || {
                let opened = (|| {
                    let (path, file) = super::FileSink::create(&dir, max_files)?.into_worker()?;
                    let json = options
                        .jsonl
                        .as_ref()
                        .map(|path| fs::OpenOptions::new().write(true).create_new(true).open(path))
                        .transpose()?;
                    #[cfg(any(windows, test))]
                    let drain = {
                        let text_clone = file.try_clone()?;
                        let json_clone = json.as_ref().map(File::try_clone).transpose()?;
                        Arc::new(ExitDrain::new(options.queue_records, text_clone, json_clone))
                    };
                    #[cfg(any(windows, test))]
                    {
                        Ok::<_, io::Error>((path, file, json, drain))
                    }
                    #[cfg(not(any(windows, test)))]
                    {
                        Ok::<_, io::Error>((path, file, json))
                    }
                })();
                #[cfg(any(windows, test))]
                let (path, file, json, drain) = match opened {
                    Ok(opened) => opened,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                #[cfg(not(any(windows, test)))]
                let (path, file, json) = match opened {
                    Ok(opened) => opened,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                #[cfg(any(windows, test))]
                if ready.send(Ok((path.clone(), drain.clone()))).is_err() {
                    return;
                }
                #[cfg(not(any(windows, test)))]
                if ready.send(Ok(path.clone())).is_err() {
                    return;
                }
                let mut archiver = options.zstd.map(|program| Archiver::new(&dir, &path, program));
                let mut policy = Policy::new(file, json, options.max_file_bytes, &shared);
                'worker: loop {
                    // Drain every already-queued command before advancing background archival so
                    // event writes and exit flush barriers never stall behind zstd.
                    loop {
                        match rx.try_recv() {
                            Ok(command) => {
                                #[cfg(any(windows, test))]
                                handle_command(command, &mut policy, &shared, start, Some(&drain));
                                #[cfg(not(any(windows, test)))]
                                handle_command(command, &mut policy, &shared, start);
                            }
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => break 'worker,
                        }
                    }

                    if let Some(active_archiver) = &mut archiver
                        && active_archiver.has_work()
                    {
                        active_archiver.step(&shared);
                    }

                    let timeout = if archiver.as_ref().is_some_and(Archiver::is_active) {
                        Duration::from_millis(10)
                    } else if archiver.as_ref().is_some_and(Archiver::has_work) {
                        continue;
                    } else {
                        Duration::from_millis(100)
                    };

                    match rx.recv_timeout(timeout) {
                        Ok(command) => {
                            #[cfg(any(windows, test))]
                            handle_command(command, &mut policy, &shared, start, Some(&drain));
                            #[cfg(not(any(windows, test)))]
                            handle_command(command, &mut policy, &shared, start);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => policy.idle(start.elapsed()),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break 'worker,
                    }
                }
                policy.flush(start.elapsed());
                if let Some(archiver) = archiver {
                    archiver.abort();
                }
            })?;
        #[cfg(any(windows, test))]
        let (path, drain) = initialized
            .recv()
            .map_err(|_| io::Error::other("log worker ended during initialization"))??;
        #[cfg(not(any(windows, test)))]
        let path = initialized
            .recv()
            .map_err(|_| io::Error::other("log worker ended during initialization"))??;
        Ok(Self {
            tx,
            path: Arc::new(path),
            counters,
            max_event_bytes,
            #[cfg(any(windows, test))]
            exit_drain: Some(drain),
        })
    }
    /// Path of the human-readable session file.
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Current counters; does not access disk or wait for the worker.
    pub fn stats(&self) -> AsyncFileStats {
        self.counters.snapshot()
    }
    /// Drains earlier accepted events and repeat summaries, bounded by `timeout`.
    /// Retries a full queue within the same deadline. Success means OS writes completed,
    /// not an extra fsync: dirty files sync at most once per second, even during flush.
    /// Call this off the frame thread.
    pub fn flush_within(&self, timeout: Duration) -> bool {
        let start = Instant::now();
        let (tx, rx) = mpsc::sync_channel(1);
        let mut command = Command::Flush(tx);
        loop {
            match self.tx.try_send(command) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(returned)) => {
                    let remaining = timeout.saturating_sub(start.elapsed());
                    if remaining.is_zero() {
                        return false;
                    }
                    command = returned;
                    std::thread::sleep(remaining.min(Duration::from_millis(1)));
                }
            }
        }
        rx.recv_timeout(timeout.saturating_sub(start.elapsed()))
            .unwrap_or(false)
    }
    /// Drains with the standard exit timeout. For a stuck disk this remains bounded.
    pub fn flush(&self) {
        self.flush_within(super::EXIT_FLUSH_TIMEOUT);
    }
    /// Drains any queued records directly to the OS file handles without waiting on the worker
    /// thread. Called by the Windows `DLL_PROCESS_DETACH` callback during `ExitProcess`.
    #[cfg(any(windows, test))]
    pub(crate) fn emergency_drain(&self) {
        if let Some(drain) = &self.exit_drain {
            drain.emergency_drain();
        }
    }
    fn enqueue(&self, record: Record) {
        self.counters.offered.fetch_add(1, Ordering::Relaxed);
        if record.text.len() > self.max_event_bytes {
            self.counters.oversize.fetch_add(1, Ordering::Relaxed);
            return;
        }
        #[cfg(any(windows, test))]
        if let Some(drain) = &self.exit_drain {
            if !drain.admit() {
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let Some(idx) = drain.store(record) else {
                drain.leave_queue();
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            };
            if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) =
                self.tx.try_send(Command::Slot(idx, Instant::now()))
            {
                drain.release_slot(idx);
                drain.leave_queue();
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) =
            self.tx.try_send(Command::Line(record, Instant::now()))
        {
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Per-event buffer. Buffering here is bounded; an oversized event is dropped whole on drop.
pub struct AsyncFileLine<'a> {
    sink: &'a AsyncFileSink,
    bytes: Vec<u8>,
    oversize: bool,
    level: &'static str,
    tick: u64,
}
impl Write for AsyncFileLine<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.bytes.len().saturating_add(bytes.len()) > self.sink.max_event_bytes {
            self.oversize = true;
            self.bytes.clear();
        } else if !self.oversize {
            self.bytes.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Drop for AsyncFileLine<'_> {
    fn drop(&mut self) {
        if self.oversize {
            self.sink.counters.offered.fetch_add(1, Ordering::Relaxed);
            self.sink.counters.oversize.fetch_add(1, Ordering::Relaxed);
        } else if !self.bytes.is_empty() {
            self.sink.enqueue(Record {
                text: String::from_utf8_lossy(&self.bytes).into_owned(),
                level: self.level,
                tick: self.tick,
            });
        }
    }
}
impl<'a> MakeWriter<'a> for AsyncFileSink {
    type Writer = AsyncFileLine<'a>;
    fn make_writer(&'a self) -> Self::Writer {
        AsyncFileLine {
            sink: self,
            bytes: Vec::new(),
            oversize: false,
            level: "INFO",
            tick: super::tick(),
        }
    }
    fn make_writer_for(&'a self, metadata: &tracing::Metadata<'_>) -> Self::Writer {
        let mut line = self.make_writer();
        line.level = metadata.level().as_str();
        line
    }
}

trait Durable: Write {
    fn sync(&mut self) -> io::Result<()>;
}
impl Durable for File {
    fn sync(&mut self) -> io::Result<()> {
        self.sync_data()
    }
}
struct Output<W> {
    writer: W,
    bytes: u64,
    failed: bool,
    dirty: bool,
    last_sync: Option<Duration>,
}
impl<W: Durable> Output<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            bytes: 0,
            failed: false,
            dirty: false,
            last_sync: None,
        }
    }
    fn failure(&mut self, stats: &Counters) {
        if !self.failed {
            self.failed = true;
            stats.failures.fetch_add(1, Ordering::Relaxed);
            // No tracing or stderr here: neither recursion nor a blocked pipe can stall us.
            super::ring::push(
                "ERROR",
                "regia_core::log::file_worker",
                "file_write_failed: one log output disabled".into(),
            );
        }
    }
    fn write(&mut self, bytes: &[u8], severe: bool, cap: u64, stats: &Counters) {
        if self.failed {
            return;
        }
        if !severe && self.bytes.saturating_add(bytes.len() as u64) > cap {
            stats.capped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.writer.write_all(bytes).is_err() {
            self.failure(stats);
            return;
        }
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        self.dirty = true;
    }
    fn flush(&mut self, now: Duration, stats: &Counters) {
        if self.failed {
            return;
        }
        if self.writer.flush().is_err() {
            self.failure(stats);
            return;
        }
        if self.dirty
            && self
                .last_sync
                .is_none_or(|last| now.saturating_sub(last) >= Duration::from_secs(1))
        {
            self.last_sync = Some(now);
            if self.writer.sync().is_err() {
                self.failure(stats);
                return;
            }
            self.dirty = false;
        }
    }
}
struct Policy<'a, W> {
    text: Output<W>,
    json: Option<Output<W>>,
    cap: u64,
    stats: &'a Counters,
    recent: HashMap<(&'static str, String), (Record, Duration, u64)>,
    order: VecDeque<(&'static str, String)>,
    last_expiry: Option<Duration>,
}
impl<'a, W: Durable> Policy<'a, W> {
    fn new(text: W, json: Option<W>, cap: u64, stats: &'a Counters) -> Self {
        Self {
            text: Output::new(text),
            json: json.map(Output::new),
            cap,
            stats,
            recent: HashMap::new(),
            order: VecDeque::new(),
            last_expiry: None,
        }
    }
    fn emit(&mut self, record: &Record) {
        self.text
            .write(record.text.as_bytes(), record.severe(), self.cap, self.stats);
        if let Some(json) = &mut self.json {
            let mut row =
                serde_json::json!({ "level": record.level, "tick": record.tick, "message": record.text })
                    .to_string();
            row.push('\n');
            json.write(row.as_bytes(), record.severe(), self.cap, self.stats);
        }
    }
    fn summary_for(&mut self, key: &(&'static str, String)) {
        if let Some((record, _, repeats)) = self.recent.remove(key)
            && repeats > 0
        {
            self.emit(&Record {
                text: format!("repeated {repeats} x: {}", record.text),
                ..record
            });
        }
    }
    fn pop_summary(&mut self) {
        if let Some(key) = self.order.pop_front() {
            self.summary_for(&key);
        }
    }
    fn expire(&mut self, now: Duration) {
        if self
            .last_expiry
            .is_some_and(|last| now >= last && now - last < Duration::from_millis(100))
        {
            return;
        }
        self.last_expiry = Some(now);
        // Producers may be descheduled immediately before enqueue, so capture times can arrive
        // out of order. Examine every bounded cache entry, rather than assuming sorted times.
        for _ in 0..self.order.len() {
            let Some(key) = self.order.pop_front() else {
                break;
            };
            if self
                .recent
                .get(&key)
                .is_some_and(|(_, first, _)| now.saturating_sub(*first) >= Duration::from_secs(5))
            {
                self.summary_for(&key);
            } else {
                self.order.push_back(key);
            }
        }
    }
    fn line(&mut self, record: Record, now: Duration) {
        self.expire(now);
        let key = (record.level, record.key());
        if let Some((_, first, repeats)) = self.recent.get_mut(&key)
            && now.abs_diff(*first) < Duration::from_secs(5)
        {
            *repeats += 1;
            self.stats.repeated.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.recent.contains_key(&key) {
            self.summary_for(&key);
            self.order.retain(|entry| entry != &key);
        }
        // A finite cache bounds memory even when every event has a different message.
        if self.recent.len() >= 256 {
            self.pop_summary();
        }
        self.emit(&record);
        self.order.push_back(key.clone());
        self.recent.insert(key, (record, now, 0));
    }
    fn sync(&mut self, now: Duration) {
        self.text.flush(now, self.stats);
        if let Some(json) = &mut self.json {
            json.flush(now, self.stats);
        }
    }
    fn idle(&mut self, now: Duration) {
        self.expire(now);
        self.sync(now);
    }
    fn flush(&mut self, now: Duration) -> bool {
        while !self.order.is_empty() {
            self.pop_summary();
        }
        self.sync(now);
        !self.text.failed && self.json.as_ref().is_none_or(|json| !json.failed)
    }
}

fn handle_command(
    command: Command,
    policy: &mut Policy<'_, File>,
    shared: &Counters,
    start: Instant,
    #[cfg(any(windows, test))] drain: Option<&ExitDrain>,
) {
    match command {
        Command::Line(record, emitted) => {
            policy.line(record, emitted.saturating_duration_since(start));
            policy.sync(start.elapsed());
            shared.processed.fetch_add(1, Ordering::Release);
        }
        #[cfg(any(windows, test))]
        Command::Slot(idx, emitted) => {
            if let Some(drain) = drain {
                drain.leave_queue();
                if let Some(record) = drain.read_slot(idx) {
                    policy.line(record, emitted.saturating_duration_since(start));
                    drain.mark_written(idx);
                    policy.sync(start.elapsed());
                    drain.release_slot(idx);
                    shared.processed.fetch_add(1, Ordering::Release);
                }
            }
        }
        Command::Flush(reply) => {
            let ok = policy.flush(start.elapsed());
            let _ = reply.send(ok);
        }
    }
}

struct ActiveArchive {
    source: PathBuf,
    _input: File,
    staged: PathBuf,
    output: File,
    destination: PathBuf,
    child: std::process::Child,
}

impl ActiveArchive {
    fn abort(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        drop(self.output);
        let _ = fs::remove_file(&self.staged);
    }

    fn finish(self, status: std::process::ExitStatus) -> io::Result<()> {
        let ActiveArchive {
            source,
            _input,
            staged,
            output,
            destination,
            child: _,
        } = self;
        let result: io::Result<()> = (|| {
            if !status.success() {
                return Err(io::Error::other("zstd failed"));
            }
            output.sync_all()?;
            // hard_link refuses to overwrite an archive another process published meanwhile.
            fs::hard_link(&staged, &destination)?;
            fs::remove_file(&source)?;
            Ok(())
        })();
        drop(output);
        let _ = fs::remove_file(&staged);
        result
    }
}

struct Archiver {
    program: PathBuf,
    pending: VecDeque<PathBuf>,
    active: Option<ActiveArchive>,
}

impl Archiver {
    fn new(dir: &Path, live: &Path, program: PathBuf) -> Self {
        let mut pending = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
                if path == live || !super::file::is_owned_log(&path) {
                    continue;
                }
                if let Some(name) = path.file_name().and_then(|n| n.to_str())
                    && let Some(source_name) = name.strip_suffix(".zst.pending")
                {
                    let source = path.with_file_name(source_name);
                    if !source.exists() {
                        let _ = remove_stale_pending(&path);
                    }
                    continue;
                }
                if path.extension().is_some_and(|ext| ext == "log") {
                    pending.push(path);
                }
            }
        }
        pending.sort();
        Self {
            program,
            pending: pending.into(),
            active: None,
        }
    }

    fn is_active(&self) -> bool {
        self.active.is_some()
    }

    fn has_work(&self) -> bool {
        self.active.is_some() || !self.pending.is_empty()
    }

    /// Advances archival by at most one non-blocking step: polls any running compressor and
    /// finalizes it if finished, or starts at most one pending archive when idle.
    fn step(&mut self, stats: &Counters) {
        if let Some(mut active) = self.active.take() {
            match active.child.try_wait() {
                Ok(None) => {
                    self.active = Some(active);
                    return;
                }
                Ok(Some(status)) => match active.finish(status) {
                    Ok(()) => {
                        stats.archived.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        stats.archive_failures.fetch_add(1, Ordering::Relaxed);
                    }
                },
                Err(_) => {
                    active.abort();
                    stats.archive_failures.fetch_add(1, Ordering::Relaxed);
                }
            }
            return;
        }
        while let Some(path) = self.pending.pop_front() {
            match start_archive(&path, &self.program) {
                Ok(Some(active)) => {
                    self.active = Some(active);
                    return;
                }
                Ok(None) => continue,
                Err(_) => {
                    stats.archive_failures.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        }
    }

    fn abort(self) {
        if let Some(active) = self.active {
            active.abort();
        }
    }
}

/// Removes an unleased owned `.log.zst.pending` staging file. Returns `false` when another live
/// archiver holds a lease on it or when `staged` is not an owned regular file.
fn remove_stale_pending(staged: &Path) -> io::Result<bool> {
    if !super::file::is_owned_log(staged) {
        return Ok(false);
    }
    let Some(stale) = (match super::platform::try_open(staged) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    }) else {
        return Ok(false);
    };
    drop(stale);
    match fs::remove_file(staged) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

/// Creates and leases a fresh `.log.zst.pending` staging inode, replacing any unleased leftover
/// from an earlier killed run without truncating a potentially hard-linked target.
fn create_staging(staged: &Path) -> io::Result<Option<File>> {
    match super::platform::create(staged) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if !super::file::is_owned_log(staged) {
                return Err(error);
            }
            if !remove_stale_pending(staged)? {
                return Ok(None);
            }
            super::platform::create(staged).map(Some)
        }
        Err(error) => Err(error),
    }
}

fn start_archive(path: &Path, program: &Path) -> io::Result<Option<ActiveArchive>> {
    let Some(input) = (match super::platform::try_open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }) else {
        return Ok(None);
    };
    let destination = path.with_extension("log.zst");
    let staged = path.with_extension("log.zst.pending");
    if destination.try_exists()? {
        // A kill after hard_link and before unlinking staged can leave a second link.
        let _ = remove_stale_pending(&staged);
        return Ok(None);
    }
    let Some(output) = create_staging(&staged)? else {
        return Ok(None);
    };
    let spawned: io::Result<std::process::Child> = (|| {
        output.set_permissions(input.metadata()?.permissions())?;
        std::process::Command::new(program)
            .args(["-q", "-c", "-T1"])
            .stdin(input.try_clone()?)
            .stdout(output.try_clone()?)
            .stderr(std::process::Stdio::null())
            .spawn()
    })();
    match spawned {
        Ok(child) => Ok(Some(ActiveArchive {
            source: path.to_path_buf(),
            _input: input,
            staged,
            output,
            destination,
            child,
        })),
        Err(error) => {
            drop(output);
            let _ = fs::remove_file(&staged);
            Err(error)
        }
    }
}

#[cfg(test)]
fn archive_one(path: &Path, program: &Path) -> io::Result<bool> {
    let Some(mut active) = start_archive(path, program)? else {
        return Ok(false);
    };
    match active.child.wait() {
        Ok(status) => active.finish(status).map(|()| true),
        Err(error) => {
            active.abort();
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Memory {
        bytes: Vec<u8>,
        syncs: usize,
        writes: usize,
        fail: bool,
        fail_flush: bool,
        fail_sync: bool,
    }
    impl Write for Memory {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            if self.fail {
                return Err(io::Error::other("injected failure"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                Err(io::Error::other("flush failure"))
            } else {
                Ok(())
            }
        }
    }
    impl Durable for Memory {
        fn sync(&mut self) -> io::Result<()> {
            self.syncs += 1;
            if self.fail_sync {
                Err(io::Error::other("sync failure"))
            } else {
                Ok(())
            }
        }
    }
    fn record(text: &str, severe: bool) -> Record {
        Record {
            text: text.into(),
            level: if severe { "WARN" } else { "INFO" },
            tick: 7,
        }
    }
    #[test]
    fn repeats_expire_at_five_seconds_and_flush_keeps_the_count() {
        let stats = Counters::default();
        let mut worker = Policy::new(Memory::default(), None, 4096, &stats);
        worker.line(record("same\n", false), Duration::ZERO);
        worker.line(record("same\n", false), Duration::from_secs(4));
        worker.line(record("same\n", false), Duration::from_secs(5));
        worker.line(record("same\n", false), Duration::from_secs(6));
        worker.flush(Duration::from_secs(6));
        let text = String::from_utf8(worker.text.writer.bytes).expect("utf8");
        assert_eq!(text, "same\nrepeated 1 x: same\nsame\nrepeated 1 x: same\n");
        assert_eq!(stats.snapshot().repeated, 2);
    }
    #[test]
    fn delayed_and_out_of_order_emissions_do_not_extend_repeat_windows() {
        let stats = Counters::default();
        let mut worker = Policy::new(Memory::default(), None, 4096, &stats);
        worker.line(record("new\n", false), Duration::from_secs(9));
        worker.line(record("old\n", false), Duration::ZERO);
        worker.line(record("old\n", false), Duration::from_secs(6));
        worker.line(record("new\n", false), Duration::ZERO);
        worker.flush(Duration::from_secs(30));
        assert_eq!(stats.snapshot().repeated, 0);
        assert_eq!(worker.text.writer.bytes, b"new\nold\nold\nnew\n");
        // Backlogged events spanning many emission seconds are written at one wall time.
        // Only one actual sync is allowed, regardless of those captured emission stamps.
        for second in 30..40 {
            worker.line(
                record(&format!("event {second}\n"), false),
                Duration::from_secs(second),
            );
            worker.sync(Duration::from_secs(30));
        }
        assert_eq!(worker.text.writer.syncs, 1);
    }

    #[test]
    fn cap_is_exact_and_warnings_still_pass_per_file() {
        let stats = Counters::default();
        let mut worker = Policy::new(Memory::default(), Some(Memory::default()), 4, &stats);
        worker.line(record("1234", false), Duration::ZERO);
        worker.line(record("discard", false), Duration::ZERO);
        worker.line(record("warning", true), Duration::ZERO);
        worker.flush(Duration::ZERO);
        assert_eq!(worker.text.writer.bytes, b"1234warning");
        assert_eq!(stats.snapshot().capped, 3); // JSON record exceeds its own cap, twice.
        let json = String::from_utf8(worker.json.as_ref().expect("json").writer.bytes.clone()).expect("utf8");
        let row: serde_json::Value = serde_json::from_str(json.trim()).expect("JSONL");
        assert_eq!(row["level"], "WARN");
        assert_eq!(row["tick"], 7);
        assert_eq!(row["message"], "warning");
    }
    #[test]
    fn failed_file_is_disabled_once_and_other_file_survives() {
        let _serial = super::super::ring::RING_TESTS.lock();
        let stats = Counters::default();
        let mut worker = Policy::new(
            Memory {
                fail: true,
                ..Memory::default()
            },
            Some(Memory::default()),
            4096,
            &stats,
        );
        worker.line(record("one", false), Duration::ZERO);
        worker.line(record("two", true), Duration::from_secs(2));
        worker.flush(Duration::from_secs(3));
        assert_eq!(stats.snapshot().failures, 1);
        assert_eq!(worker.text.writer.writes, 1);
        assert!(worker.json.as_ref().expect("json").bytes > 0);
    }
    #[test]
    fn flush_and_sync_failures_are_reported_once() {
        let _serial = super::super::ring::RING_TESTS.lock();
        for (fail_flush, fail_sync) in [(true, false), (false, true)] {
            let stats = Counters::default();
            let mut worker = Policy::new(
                Memory {
                    fail_flush,
                    fail_sync,
                    ..Default::default()
                },
                None,
                4096,
                &stats,
            );
            worker.line(record("first", true), Duration::ZERO);
            worker.sync(Duration::ZERO);
            worker.line(record("second", true), Duration::from_secs(2));
            assert!(!worker.flush(Duration::from_secs(3)));
            assert_eq!(stats.snapshot().failures, 1);
            assert_eq!(worker.text.writer.writes, 1);
        }
    }

    #[test]
    fn live_session_lease_allows_external_readers() {
        use std::io::Read;
        let dir = regia_test_utils::unique_temp_dir("lease-readers");
        let sink = super::super::FileSink::create(&dir, 1).expect("sink");
        sink.make_writer()
            .write_all(b"readable while live\n")
            .expect("event");
        let mut reader = File::open(sink.path()).expect("external open");
        let mut text = String::new();
        reader.read_to_string(&mut text).expect("external read");
        assert_eq!(text, "readable while live\n");
        assert!(
            super::super::platform::try_open(sink.path())
                .expect("lease check")
                .is_none()
        );
        drop((reader, sink));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn retention_preserves_live_leases_and_prunes_after_release() {
        let dir = regia_test_utils::unique_temp_dir("worker-live-retention");
        let first = super::super::FileSink::create(&dir, 1).expect("first");
        let path = first.path().to_path_buf();
        let second = super::super::FileSink::create(&dir, 1).expect("second");
        assert!(path.is_file());
        assert!(second.path().is_file());
        drop(first);
        let third = super::super::FileSink::create(&dir, 1).expect("third");
        assert!(!path.exists());
        assert!(second.path().is_file());
        assert!(third.path().is_file());
        drop((second, third));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sync_is_dirty_only_and_at_most_once_per_second() {
        let stats = Counters::default();
        let mut worker = Policy::new(Memory::default(), None, 4096, &stats);
        worker.line(record("one", true), Duration::ZERO);
        worker.flush(Duration::ZERO);
        worker.line(record("two", true), Duration::from_millis(999));
        worker.flush(Duration::from_millis(999));
        assert_eq!(worker.text.writer.syncs, 1);
        worker.flush(Duration::from_secs(1));
        worker.flush(Duration::from_secs(2));
        assert_eq!(worker.text.writer.syncs, 2);
    }
    #[test]
    fn queue_saturation_drops_and_counts_without_running_a_writer() {
        let (tx, _rx) = mpsc::sync_channel(2);
        let sink = AsyncFileSink {
            tx,
            path: Arc::new(PathBuf::new()),
            counters: Arc::new(Counters::default()),
            max_event_bytes: 32,
            exit_drain: None,
        };
        for _ in 0..100_000 {
            sink.enqueue(record("storm", false));
        }
        assert_eq!(sink.stats().offered, 100_000);
        assert_eq!(sink.stats().dropped, 99_998);
        assert_eq!(sink.stats().processed, 0);
        assert!(!sink.flush_within(Duration::ZERO));
        let mut line = sink.make_writer();
        line.write_all(&[b'x'; 33]).expect("write");
        drop(line);
        assert_eq!(sink.stats().oversize, 1);
    }
    #[test]
    fn repeat_cache_handles_interleaving_ticks_multiline_and_bounded_eviction() {
        let stats = Counters::default();
        let mut worker = Policy::new(Memory::default(), None, u64::MAX, &stats);
        worker.line(
            record("t=1 2026-11-28T00:00:00Z first\nt=1 second\n", false),
            Duration::ZERO,
        );
        worker.line(record("other\n", false), Duration::ZERO);
        worker.line(
            record("t=2 2026-11-28T00:00:01Z first\nt=2 second\n", false),
            Duration::ZERO,
        );
        assert_eq!(stats.snapshot().repeated, 1);
        for i in 0..300 {
            worker.line(record(&format!("unique {i}\n"), false), Duration::ZERO);
        }
        assert_eq!(worker.recent.len(), 256);
        assert_eq!(worker.order.len(), 256);
        assert!(
            String::from_utf8_lossy(&worker.text.writer.bytes)
                .contains("repeated 1 x: t=1 2026-11-28T00:00:00Z first")
        );
    }

    #[test]
    fn error_metadata_bypasses_zero_cap_and_large_events_drop_whole() {
        use tracing_subscriber::layer::SubscriberExt;
        let (tx, rx) = mpsc::sync_channel(2);
        let sink = AsyncFileSink {
            tx,
            path: Arc::new(PathBuf::new()),
            counters: Arc::new(Counters::default()),
            max_event_bytes: 64,
            exit_drain: None,
        };
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(
                tracing_subscriber::fmt::layer()
                    .without_time()
                    .with_ansi(false)
                    .with_writer(sink.clone()),
            ),
            || {
                tracing::error!("critical");
                tracing::info!("{}", "large".repeat(100));
            },
        );
        let Command::Line(line, _) = rx.recv().expect("line") else {
            panic!("event");
        };
        assert!(line.severe());
        assert_eq!(line.level, "ERROR");
        let stats = Counters::default();
        let mut worker = Policy::new(Memory::default(), None, 0, &stats);
        worker.line(line, Duration::ZERO);
        assert!(!worker.text.writer.bytes.is_empty());
        assert_eq!(sink.stats().oversize, 1);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn archive_failure_keeps_source_and_removes_staging_file() {
        let dir = regia_test_utils::unique_temp_dir("archive-failed");
        let path = dir.join("2020-01-01_00-00-00.log");
        fs::write(&path, b"keep original").expect("source");
        assert!(archive_one(&path, &dir.join("missing-zstd")).is_err());
        assert_eq!(fs::read(&path).expect("original"), b"keep original");
        assert!(!path.with_extension("log.zst.pending").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn archive_skips_live_files_and_published_archives() {
        let dir = regia_test_utils::unique_temp_dir("archive-live");
        let path = dir.join("2020-01-01_00-00-00.log");
        let file = File::create(&path).expect("source");
        file.try_lock().expect("lease");
        assert!(!archive_one(&path, Path::new("missing-zstd")).expect("skip live"));
        drop(file);
        fs::write(path.with_extension("log.zst"), b"existing archive").expect("archive");
        assert!(!archive_one(&path, Path::new("missing-zstd")).expect("skip archive"));
        assert!(path.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "requires the installed zstd executable; run explicitly on the build host"]
    fn zstd_archive_round_trip_and_retention() {
        let dir = regia_test_utils::unique_temp_dir("archive-roundtrip");
        let path = dir.join("2020-01-01_00-00-00.log");
        fs::write(&path, b"older session\n".repeat(1000)).expect("source");
        fs::write(dir.join("foreign.log"), b"keep foreign").expect("foreign");
        let worker = AsyncFileSink::create(
            &dir,
            10,
            AsyncFileOptions {
                zstd: Some(PathBuf::from("zstd")),
                ..Default::default()
            },
        )
        .expect("archive worker");
        assert!(worker.flush_within(Duration::from_secs(30)));
        let deadline = Instant::now() + Duration::from_secs(30);
        while worker.stats().archived == 0
            && worker.stats().archive_failures == 0
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(worker.stats().archived, 1);
        assert_eq!(worker.stats().archive_failures, 0);
        assert_eq!(
            fs::read(dir.join("foreign.log")).expect("foreign"),
            b"keep foreign"
        );
        assert!(!path.exists());
        let archive = path.with_extension("log.zst");
        let output = std::process::Command::new("zstd")
            .args(["-q", "-d", "-c"])
            .arg(&archive)
            .output()
            .expect("decode");
        assert!(output.status.success());
        assert_eq!(output.stdout, b"older session\n".repeat(1000));
        let sink = super::super::FileSink::create(&dir, 1).expect("prune");
        assert!(!archive.exists());
        drop((sink, worker));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "manual CPU frame-cost measurement, no timing assertions"]
    fn measure_log_storm_frame_cost() {
        use tracing_subscriber::layer::SubscriberExt;
        fn percentiles(mut values: Vec<u128>) -> (u128, u128) {
            values.sort_unstable();
            (values[values.len() / 2], values[values.len() * 99 / 100])
        }
        fn run(sink: &AsyncFileSink, label: &str) {
            let dispatch = tracing::Dispatch::new(
                tracing_subscriber::registry().with(
                    tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .event_format(super::super::TickFormat(
                            tracing_subscriber::fmt::format().with_ansi(false),
                        ))
                        .with_writer(sink.clone()),
                ),
            );
            let mut baseline = Vec::new();
            let mut storm = Vec::new();
            tracing::dispatcher::with_default(&dispatch, || {
                for frame in 0..10_000 {
                    let start = Instant::now();
                    std::hint::black_box(frame);
                    baseline.push(start.elapsed().as_nanos());
                    let start = Instant::now();
                    for i in 0..100 {
                        tracing::info!(target: "storm", frame, i, "log storm");
                    }
                    storm.push(start.elapsed().as_nanos());
                }
            });
            println!(
                "{label}: 100 events/frame, 10000 frames; baseline p50/p99 ns {:?}; storm p50/p99 ns {:?}; stats {:?}",
                percentiles(baseline),
                percentiles(storm),
                sink.stats()
            );
        }
        let dir = regia_test_utils::unique_temp_dir("log-storm-measure");
        let sink = AsyncFileSink::create(&dir, 10, AsyncFileOptions::default()).expect("sink");
        run(&sink, "active disk worker");
        sink.flush_within(Duration::from_secs(30));
        drop(sink);
        let (tx, _paused_rx) = mpsc::sync_channel(1024);
        let paused = AsyncFileSink {
            tx,
            path: Arc::new(PathBuf::new()),
            counters: Arc::new(Counters::default()),
            max_event_bytes: 64 * 1024,
            exit_drain: None,
        };
        run(&paused, "worker makes zero progress");
        assert_eq!(paused.stats().dropped, 1_000_000 - 1024);
        assert_eq!(paused.stats().processed, 0);
        let (paused, _drain, _rx) = stalled_sink_with_exit_drain(&dir, 1024);
        run(&paused, "worker makes zero progress, Windows exit slots");
        assert_eq!(paused.stats().dropped, 1_000_000 - 1024);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn tracing_worker_round_trip_and_jsonl() {
        use tracing_subscriber::layer::SubscriberExt;
        let dir = regia_test_utils::unique_temp_dir("async-session");
        let json = dir.join("events.jsonl");
        let sink = AsyncFileSink::create(
            &dir,
            10,
            AsyncFileOptions {
                jsonl: Some(json.clone()),
                ..Default::default()
            },
        )
        .expect("sink");
        let layer = tracing_subscriber::fmt::layer()
            .without_time()
            .with_ansi(false)
            .with_writer(sink.clone());
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::info!(target: "test_log", value = 42, "hello");
            tracing::warn!(target: "test_log", "warning");
        });
        assert!(sink.flush_within(Duration::from_secs(10)));
        let text = fs::read_to_string(sink.path()).expect("text");
        assert!(text.contains("hello"));
        let rows: Vec<serde_json::Value> = fs::read_to_string(json)
            .expect("json")
            .lines()
            .map(|line| serde_json::from_str(line).expect("row"))
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["level"], "WARN");
        assert_eq!(sink.stats().processed, 2);
        drop(sink);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn archive_replaces_stale_pending_file_and_cleans_up_on_error() {
        let dir = regia_test_utils::unique_temp_dir("archive-stale-pending-err");
        let path = dir.join("2020-01-01_00-00-00.log");
        let staged = path.with_extension("log.zst.pending");
        fs::write(&path, b"keep original").expect("source");
        fs::write(&staged, b"stale partial from killed run").expect("stale pending");
        assert!(archive_one(&path, &dir.join("missing-zstd")).is_err());
        assert_eq!(fs::read(&path).expect("original"), b"keep original");
        assert!(
            !staged.exists(),
            "stale .log.zst.pending must be cleaned up even on early archive failure"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn archiver_cleans_orphaned_stale_pending_when_source_is_gone() {
        let dir = regia_test_utils::unique_temp_dir("archive-orphan-pending");
        let destination = dir.join("2020-01-01_00-00-00.log.zst");
        let staged = dir.join("2020-01-01_00-00-00.log.zst.pending");
        fs::write(&destination, b"published archive").expect("archive");
        fs::hard_link(&destination, &staged).expect("hard_link");
        let sink = AsyncFileSink::create(
            &dir,
            10,
            AsyncFileOptions {
                zstd: Some(dir.join("missing-zstd")),
                ..Default::default()
            },
        )
        .expect("sink");
        assert!(sink.flush_within(Duration::from_secs(5)));
        assert!(
            !staged.exists(),
            "orphaned .log.zst.pending with no .log source must be cleaned up"
        );
        assert_eq!(fs::read(&destination).expect("archive"), b"published archive");
        assert_eq!(sink.stats().archive_failures, 0);
        drop(sink);
        let _ = fs::remove_dir_all(dir);
    }

    /// Writes an executable shell script that stands in for the compressor. Bodies copy with
    /// `cat | cat`, never a lone `cat`: between two regular files FreeBSD's `cat` calls
    /// `copy_file_range`, which on ZFS (`vfs.zfs.bclone_wait_dirty=1`) waits until a just-written
    /// source reaches the disk, up to tens of seconds on a busy pool.
    #[cfg(unix)]
    fn write_unix_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        // A shell writes the file: were it open for writing here, a child forked by another test
        // could inherit the open file, and starting the script would then fail as "text file busy".
        let written = std::process::Command::new("/bin/sh")
            .args(["-c", "printf %s \"$1\" > \"$0\""])
            .arg(&path)
            .arg(body)
            .status()
            .expect("start the shell");
        assert!(written.success(), "write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    #[cfg(unix)]
    struct ReleaseOnDrop(PathBuf);

    #[cfg(unix)]
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, b"release\n");
        }
    }

    #[cfg(unix)]
    #[test]
    fn archive_succeeds_and_removes_planted_stale_pending_file() {
        let dir = regia_test_utils::unique_temp_dir("archive-stale-pending-ok");
        let bin_dir = regia_test_utils::unique_temp_dir("archive-stale-pending-bin");
        let script = write_unix_script(&bin_dir, "fake-zstd.sh", "#!/bin/sh\ncat | cat\n");

        // Plant a stale `.log.zst.pending` alongside an unarchived `.log`.
        let path = dir.join("2020-01-01_00-00-00.log");
        let staged = path.with_extension("log.zst.pending");
        let destination = path.with_extension("log.zst");
        fs::write(&path, b"older session payload\n").expect("source");
        fs::write(&staged, b"stale partial").expect("stale pending");

        assert!(
            archive_one(&path, &script).expect("archive must replace stale pending file"),
            "archival should publish the archive"
        );
        assert!(!path.exists(), "source log must be removed after publication");
        assert!(!staged.exists(), "stale pending file must be removed");
        assert_eq!(
            fs::read(&destination).expect("published archive"),
            b"older session payload\n"
        );

        // Plant a leftover hard-linked `.log.zst.pending` when `.log.zst` already exists.
        let path2 = dir.join("2020-01-02_00-00-00.log");
        let dest2 = path2.with_extension("log.zst");
        let staged2 = path2.with_extension("log.zst.pending");
        fs::write(&path2, b"source").expect("source2");
        fs::write(&dest2, b"published archive").expect("dest2");
        fs::hard_link(&dest2, &staged2).expect("hard_link");
        assert!(!archive_one(&path2, &script).expect("existing archive must not fail or overwrite"));
        assert!(
            !staged2.exists(),
            "stale duplicate hard link must be unlinked when destination already exists"
        );
        assert_eq!(fs::read(&dest2).expect("dest2"), b"published archive");
        assert!(path2.exists());

        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(bin_dir);
    }

    #[cfg(unix)]
    #[test]
    fn archive_does_not_block_queue_or_flush_during_compression() {
        let dir = regia_test_utils::unique_temp_dir("archive-nonblocking-queue");
        let bin_dir = regia_test_utils::unique_temp_dir("archive-nonblocking-bin");
        let started = bin_dir.join("started");
        let release = bin_dir.join("release");
        let _guard = ReleaseOnDrop(release.clone());
        // The fake compressor stays blocked until this test writes `release` (or `_guard` drops on
        // a panic); the 120 s loop bound only keeps a stray script from outliving a killed run. A
        // flush that returns while it is blocked proves the queue does not wait for archival.
        let script = write_unix_script(
            &bin_dir,
            "gated-zstd.sh",
            &format!(
                "#!/bin/sh\n\
                 printf 'started\\n' >> '{}'\n\
                 i=0\n\
                 while [ ! -f '{}' ] && [ \"$i\" -lt 12000 ]; do\n\
                     sleep 0.01\n\
                     i=$((i + 1))\n\
                 done\n\
                 cat | cat\n",
                started.display(),
                release.display()
            ),
        );

        let old1 = dir.join("2020-01-01_00-00-00.log");
        let old2 = dir.join("2020-01-02_00-00-00.log");
        fs::write(&old1, b"first older session\n").expect("old1");
        fs::write(&old2, b"second older session\n").expect("old2");

        let sink = AsyncFileSink::create(
            &dir,
            10,
            AsyncFileOptions {
                queue_records: 8,
                zstd: Some(script),
                ..Default::default()
            },
        )
        .expect("sink");

        // Wait until the compressor has actually started on an older log.
        let wait_start = Instant::now() + Duration::from_secs(60);
        while !started.exists() && Instant::now() < wait_start {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started.exists(), "compressor never started");

        // While the compressor is still blocked on `release`, emit more events than the
        // 8-slot queue can hold and verify every flush completes with zero drops. The 30 s
        // timeout only bounds a regression (a blocking worker cannot answer while gated).
        for batch in 0..3 {
            for offset in 0..4 {
                let idx = batch * 4 + offset;
                let mut line = sink.make_writer();
                writeln!(line, "live event {idx}").expect("write");
            }
            assert!(
                sink.flush_within(Duration::from_secs(30)),
                "flush must not block behind in-flight zstd archival (batch {batch})"
            );
        }
        assert_eq!(sink.stats().dropped, 0);
        assert_eq!(sink.stats().processed, 12);
        let live_text = fs::read_to_string(sink.path()).expect("live log");
        assert!(live_text.contains("live event 0"));
        assert!(live_text.contains("live event 11"));

        // Release the compressor and verify both older logs finish archiving cleanly.
        fs::write(&release, b"go\n").expect("release");
        let wait_done = Instant::now() + Duration::from_secs(60);
        while sink.stats().archived < 2 && sink.stats().archive_failures == 0 && Instant::now() < wait_done {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(sink.stats().archived, 2);
        assert_eq!(sink.stats().archive_failures, 0);
        assert!(!old1.exists());
        assert!(!old2.exists());
        assert_eq!(
            fs::read(old1.with_extension("log.zst")).expect("zst1"),
            b"first older session\n"
        );
        assert_eq!(
            fs::read(old2.with_extension("log.zst")).expect("zst2"),
            b"second older session\n"
        );
        assert!(!old1.with_extension("log.zst.pending").exists());
        assert!(!old2.with_extension("log.zst.pending").exists());

        drop(sink);
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(bin_dir);
    }

    #[cfg(unix)]
    #[test]
    fn dropping_sink_during_active_archive_aborts_cleanly_and_keeps_source() {
        let dir = regia_test_utils::unique_temp_dir("archive-abort-on-drop");
        let bin_dir = regia_test_utils::unique_temp_dir("archive-abort-bin");
        let started = bin_dir.join("started");
        let release = bin_dir.join("release");
        let _guard = ReleaseOnDrop(release.clone());
        // The fake compressor stays blocked until this test writes `release` (or `_guard` drops on
        // a panic); the 120 s loop bound only keeps a stray script from outliving a killed run. A
        // flush that returns while it is blocked proves the queue does not wait for archival.
        let script = write_unix_script(
            &bin_dir,
            "gated-zstd.sh",
            &format!(
                "#!/bin/sh\n\
                 printf 'started\\n' >> '{}'\n\
                 i=0\n\
                 while [ ! -f '{}' ] && [ \"$i\" -lt 12000 ]; do\n\
                     sleep 0.01\n\
                     i=$((i + 1))\n\
                 done\n\
                 cat | cat\n",
                started.display(),
                release.display()
            ),
        );

        let old = dir.join("2020-01-01_00-00-00.log");
        let staged = old.with_extension("log.zst.pending");
        let dest = old.with_extension("log.zst");
        fs::write(&old, b"older session stays intact\n").expect("old");

        let sink = AsyncFileSink::create(
            &dir,
            10,
            AsyncFileOptions {
                zstd: Some(script),
                ..Default::default()
            },
        )
        .expect("sink");
        let live_path = sink.path().to_path_buf();

        let wait_start = Instant::now() + Duration::from_secs(60);
        while !started.exists() && Instant::now() < wait_start {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started.exists(), "compressor never started");

        {
            let mut line = sink.make_writer();
            writeln!(line, "closing session line").expect("write");
        }
        assert!(
            sink.flush_within(Duration::from_secs(30)),
            "exit flush must succeed while archival is in progress"
        );
        // Drop the sink while `release` is still absent: the worker must abort the
        // in-flight archive, remove `.log.zst.pending`, and keep the source `.log`.
        drop(sink);

        let wait_clean = Instant::now() + Duration::from_secs(60);
        while staged.exists() && Instant::now() < wait_clean {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            fs::read_to_string(&live_path)
                .expect("live")
                .contains("closing session line")
        );
        assert_eq!(fs::read(&old).expect("old"), b"older session stays intact\n");
        assert!(!staged.exists(), "aborting archive must unlink .log.zst.pending");
        assert!(!dest.exists(), "aborted archive must not publish .log.zst");

        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(bin_dir);
    }

    /// A sink whose worker never runs, with its exit slots, writing to files in `dir`.
    fn stalled_sink_with_exit_drain(
        dir: &Path,
        queue_records: usize,
    ) -> (AsyncFileSink, Arc<ExitDrain>, mpsc::Receiver<Command>) {
        let path = dir.join("session.log");
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("text file");
        let drain = Arc::new(ExitDrain::new(queue_records, file, None));
        let (tx, rx) = mpsc::sync_channel(queue_records);
        let sink = AsyncFileSink {
            tx,
            path: Arc::new(path),
            counters: Arc::new(Counters::default()),
            max_event_bytes: 64 * 1024,
            exit_drain: Some(drain.clone()),
        };
        (sink, drain, rx)
    }

    #[test]
    fn a_full_queue_refuses_an_event_without_searching_the_exit_slots() {
        let dir = regia_test_utils::unique_temp_dir("async-full-exit-slots");
        let (sink, drain, rx) = stalled_sink_with_exit_drain(&dir, 8);
        for i in 0..8 {
            sink.enqueue(record(&format!("kept {i}\n"), false));
        }
        assert_eq!(sink.stats().dropped, 0);
        let searches = drain.alloc_cursor.load(Ordering::Relaxed);
        for _ in 0..10_000 {
            sink.enqueue(record("storm\n", false));
        }
        assert_eq!(sink.stats().offered, 10_008);
        assert_eq!(sink.stats().dropped, 10_000);
        assert_eq!(
            drain.alloc_cursor.load(Ordering::Relaxed),
            searches,
            "a dropped event searched the exit slots on the producer thread"
        );

        // The worker taking one event frees one place in the queue.
        let stats = Counters::default();
        let mut policy = Policy::new(
            fs::File::create(dir.join("worker.log")).expect("worker file"),
            None,
            u64::MAX,
            &stats,
        );
        let command = rx.try_recv().expect("a queued event");
        handle_command(command, &mut policy, &sink.counters, Instant::now(), Some(&drain));
        sink.enqueue(record("after\n", false));
        sink.enqueue(record("over\n", false));
        assert_eq!(sink.stats().dropped, 10_001);

        sink.emergency_drain();
        let text = fs::read_to_string(sink.path()).expect("read text");
        let want: String = (1..8).map(|i| format!("kept {i}\n")).collect();
        assert_eq!(text, want + "after\n");
        drop((sink, drain, rx));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn emergency_drain_writes_pending_records_in_fifo_order_without_worker() {
        let dir = regia_test_utils::unique_temp_dir("async-emergency-drain");
        let text_path = dir.join("session.log");
        let json_path = dir.join("session.jsonl");
        let text_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&text_path)
            .expect("text file");
        let json_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&json_path)
            .expect("json file");
        let drain = Arc::new(ExitDrain::new(8, text_file, Some(json_file)));
        let (tx, _rx) = mpsc::sync_channel(8);
        let sink = AsyncFileSink {
            tx,
            path: Arc::new(text_path.clone()),
            counters: Arc::new(Counters::default()),
            max_event_bytes: 1024,
            exit_drain: Some(drain.clone()),
        };

        // Mark one record as already written by the worker so it is skipped on drain.
        let done_idx = drain.store(record("already-written\n", false)).expect("slot");
        drain.mark_written(done_idx);

        // Leave three records pending with no running worker (simulating ExitProcess).
        sink.enqueue(record("first line\n", false));
        sink.enqueue(record("quote \" \\ \t \x07 end\n", true));
        sink.enqueue(record("third line\n", false));

        // Drain twice; the second call must be a no-op.
        sink.emergency_drain();
        sink.emergency_drain();

        let text = fs::read_to_string(&text_path).expect("read text");
        assert_eq!(text, "first line\nquote \" \\ \t \x07 end\nthird line\n");

        let rows: Vec<serde_json::Value> = fs::read_to_string(&json_path)
            .expect("read jsonl")
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid jsonl row"))
            .collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["level"], "INFO");
        assert_eq!(rows[0]["message"], "first line\n");
        assert_eq!(rows[0]["tick"], 7);
        assert_eq!(rows[1]["level"], "WARN");
        assert_eq!(rows[1]["message"], "quote \" \\ \t \x07 end\n");
        assert_eq!(rows[2]["message"], "third line\n");

        drop(sink);
        drop(drain);
        let _ = fs::remove_dir_all(dir);
    }
}
