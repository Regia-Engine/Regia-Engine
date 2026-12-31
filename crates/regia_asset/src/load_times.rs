// SPDX-License-Identifier: MPL-2.0
//! Per-asset load times (P-314, `book/agents/profiler.md` "Loads"): every load the
//! [`crate::AssetServer`] runs records how long it read the cooked bytes, decoded them and ran the
//! type's prepare (upload) step, with the bytes read and where they came from. The editor Profiler's
//! Loads tab and `editor.profiler_loads` list them; [`crate::AssetServer::load_times`] reads them.
//!
//! The table keeps one row per asset (its newest load; a reload replaces it) and at most
//! [`MAX_LOAD_TIMES`] rows: past that the oldest row is dropped and counted. Counted loads
//! (`load::<T>`) time their [`crate::PrepareAsset`] step as upload. Typed loads (`load_mesh`,
//! `load_model`, ...) have no prepare step here: their GPU upload is the renderer's, later, which
//! reports it with [`note_upload`]; the server adds it to the row on its next update.
//!
//! Every row also carries when its load started and ended, and when its newest renderer upload
//! ended, on one process clock ([`now_ns`]), so the loads can be drawn as a timeline.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::id::AssetId;

/// Most rows the table keeps.
pub const MAX_LOAD_TIMES: usize = 4096;

/// Most renderer uploads [`note_upload`] holds for the server; past that the oldest is dropped.
pub const MAX_PENDING_UPLOADS: usize = 4096;

/// Server updates an upload waits for a row of its asset before it is dropped (an upload of an
/// asset another server loaded, or one whose row was dropped).
pub const PENDING_UPLOAD_UPDATES: u32 = 600;

/// The clock of [`LoadTime::start_ns`], [`LoadTime::end_ns`] and [`LoadTime::uploaded_at_ns`]:
/// ns since this module first read the time in this process.
#[must_use]
pub fn now_ns() -> u64 {
    at_ns(Instant::now())
}

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// `t` on the [`now_ns`] clock (0 for an instant before the clock's start).
pub(crate) fn at_ns(t: Instant) -> u64 {
    u64::try_from(t.saturating_duration_since(epoch()).as_nanos()).unwrap_or(u64::MAX)
}

/// One asset's newest load.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct LoadTime {
    /// The asset.
    pub id: AssetId,
    /// The load's kind (`mesh`, `texture`, `image`, `material`, `model`, or a loader's kind).
    pub kind: &'static str,
    /// Cooked bytes read (the whole cooked file or pak entry).
    pub bytes: u64,
    /// Time reading the bytes, ns.
    pub read_ns: u64,
    /// Time checking and decoding them, ns.
    pub decode_ns: u64,
    /// Upload time, ns: the type's prepare step for a counted load, plus every renderer upload
    /// reported for the asset since ([`note_upload`]; 0 when there is neither).
    pub upload_ns: u64,
    /// `pak` or `cache` (empty when the read failed).
    pub source: &'static str,
    /// Whether the load succeeded.
    pub ok: bool,
    /// Loads recorded before this one by the server.
    pub seq: u64,
    /// When the load started, ns on the [`now_ns`] clock.
    pub start_ns: u64,
    /// When the server finished it (read, decode and any prepare step), ns on the [`now_ns`] clock.
    pub end_ns: u64,
    /// The part of `upload_ns` the renderer reported ([`note_upload`]), ns.
    pub renderer_upload_ns: u64,
    /// When the newest renderer upload of the asset ended, ns on the [`now_ns`] clock (0: none).
    pub uploaded_at_ns: u64,
}

impl LoadTime {
    /// Read, decode and upload together, ns.
    #[must_use]
    pub fn total_ns(&self) -> u64 {
        self.read_ns
            .saturating_add(self.decode_ns)
            .saturating_add(self.upload_ns)
    }
}

/// The server's load-time table.
#[derive(Debug, Default)]
pub struct LoadTimes {
    rows: HashMap<AssetId, LoadTime>,
    next: u64,
    dropped: u64,
    uploads_applied: u64,
}

impl LoadTimes {
    /// Records a load (replacing the asset's earlier row).
    pub fn record(&mut self, mut row: LoadTime) {
        row.seq = self.next;
        self.next += 1;
        if !self.rows.contains_key(&row.id)
            && self.rows.len() >= MAX_LOAD_TIMES
            && let Some(oldest) = self.rows.values().min_by_key(|r| r.seq).map(|r| r.id)
        {
            self.rows.remove(&oldest);
            self.dropped += 1;
        }
        self.rows.insert(row.id, row);
    }

    /// Every kept row, oldest load first.
    #[must_use]
    pub fn rows(&self) -> Vec<LoadTime> {
        let mut rows: Vec<LoadTime> = self.rows.values().cloned().collect();
        rows.sort_by_key(|r| r.seq);
        rows
    }

    /// The newest load of `id`.
    #[must_use]
    pub fn get(&self, id: AssetId) -> Option<&LoadTime> {
        self.rows.get(&id)
    }

    /// Loads recorded since the server opened.
    #[must_use]
    pub fn recorded(&self) -> u64 {
        self.next
    }

    /// Rows dropped at [`MAX_LOAD_TIMES`].
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Adds a renderer upload of `id` that took `ns` and ended at `at_ns` (on the [`now_ns`]
    /// clock) to its row. False when the table has no row for `id`.
    pub fn add_upload(&mut self, id: AssetId, ns: u64, at_ns: u64) -> bool {
        let Some(row) = self.rows.get_mut(&id) else {
            return false;
        };
        row.upload_ns = row.upload_ns.saturating_add(ns);
        row.renderer_upload_ns = row.renderer_upload_ns.saturating_add(ns);
        row.uploaded_at_ns = row.uploaded_at_ns.max(at_ns);
        self.uploads_applied += 1;
        true
    }

    /// Renderer uploads added to rows since the server opened.
    #[must_use]
    pub fn uploads_applied(&self) -> u64 {
        self.uploads_applied
    }

    /// Moves the pending renderer uploads ([`note_upload`]) of assets this table has rows for into
    /// those rows. The others wait (another server in the process may hold their rows) for
    /// [`PENDING_UPLOAD_UPDATES`] calls, then are dropped. Returns how many it applied. One lock
    /// when nothing is pending.
    pub fn apply_pending_uploads(&mut self) -> usize {
        let mut pending = pending_uploads();
        if pending.is_empty() {
            return 0;
        }
        let mut applied = 0;
        pending.retain_mut(|p| {
            if self.add_upload(p.id, p.ns, p.at_ns) {
                applied += 1;
                return false;
            }
            p.age += 1;
            p.age < PENDING_UPLOAD_UPDATES
        });
        applied
    }
}

/// A renderer upload waiting for the server ([`note_upload`]).
struct PendingUpload {
    id: AssetId,
    ns: u64,
    at_ns: u64,
    age: u32,
}

static PENDING: Mutex<Vec<PendingUpload>> = Mutex::new(Vec::new());

fn pending_uploads() -> std::sync::MutexGuard<'static, Vec<PendingUpload>> {
    // A poisoned lock only means a thread panicked while holding it; the list is still valid.
    PENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reports that the renderer spent `ns` uploading asset `id` to the GPU, ending now. Any thread
/// may call it; the server adds it to `id`'s row on its next update
/// ([`LoadTimes::apply_pending_uploads`]). At most [`MAX_PENDING_UPLOADS`] wait; past that the
/// oldest is dropped.
pub fn note_upload(id: AssetId, ns: u64) {
    let at_ns = now_ns();
    let mut pending = pending_uploads();
    if pending.len() >= MAX_PENDING_UPLOADS {
        pending.remove(0);
    }
    pending.push(PendingUpload {
        id,
        ns,
        at_ns,
        age: 0,
    });
}

thread_local! {
    /// The read time and bytes of the load in progress on this thread.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static READ: Cell<(u64, u64, &'static str)> = const { Cell::new((0, 0, "")) };
}

/// Starts timing a load on this thread: clears the read accumulator and returns the start.
pub(crate) fn begin() -> Instant {
    READ.with(|r| r.set((0, 0, "")));
    epoch();
    Instant::now()
}

/// Ns from `start` to now.
pub(crate) fn since(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Adds a read of `bytes` from `source` that took `ns` to the load in progress on this thread.
pub(crate) fn note_read(ns: u64, bytes: u64, source: &'static str) {
    READ.with(|r| {
        let (t, b, _) = r.get();
        r.set((t.saturating_add(ns), b.saturating_add(bytes), source));
    });
}

/// Times `read` as a read of the load in progress on this thread (bytes: the returned length).
pub(crate) fn timed_read<T: AsRef<[u8]>, E>(
    source: &'static str,
    read: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let start = Instant::now();
    let out = read();
    let bytes = out.as_ref().map_or(0, |b| b.as_ref().len() as u64);
    note_read(since(start), bytes, source);
    out
}

/// The row of a finished typed load that started at `start` on this thread: the reads noted since
/// [`begin`] are its read time, the rest its decode time.
pub(crate) fn finish(start: Instant, id: AssetId, kind: &'static str, ok: bool) -> LoadTime {
    let total = since(start);
    let (read_ns, bytes, source) = READ.with(Cell::get);
    let start_ns = at_ns(start);
    LoadTime {
        id,
        kind,
        bytes,
        read_ns,
        decode_ns: total.saturating_sub(read_ns),
        upload_ns: 0,
        source,
        ok,
        seq: 0,
        start_ns,
        end_ns: start_ns.saturating_add(total),
        renderer_upload_ns: 0,
        uploaded_at_ns: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: AssetId) -> LoadTime {
        LoadTime {
            id,
            kind: "mesh",
            bytes: 10,
            read_ns: 1,
            decode_ns: 2,
            upload_ns: 3,
            source: "cache",
            ok: true,
            seq: 0,
            start_ns: 100,
            end_ns: 106,
            renderer_upload_ns: 0,
            uploaded_at_ns: 0,
        }
    }

    #[test]
    fn a_reload_replaces_the_row_and_rows_list_in_load_order() {
        let (a, b) = (AssetId::new_random(), AssetId::new_random());
        let mut table = LoadTimes::default();
        table.record(row(a));
        table.record(row(b));
        table.record(LoadTime { bytes: 20, ..row(a) });
        let rows = table.rows();
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), [b, a]);
        assert_eq!(rows[1].bytes, 20);
        assert_eq!((table.recorded(), table.dropped()), (3, 0));
        assert_eq!(rows[0].total_ns(), 6);
    }

    #[test]
    fn the_table_drops_its_oldest_row_when_full() {
        let mut table = LoadTimes::default();
        let first = AssetId::new_random();
        table.record(row(first));
        for _ in 0..MAX_LOAD_TIMES {
            table.record(row(AssetId::new_random()));
        }
        assert_eq!(table.rows().len(), MAX_LOAD_TIMES);
        assert_eq!(table.dropped(), 1);
        assert!(table.get(first).is_none(), "the oldest went");
    }

    #[test]
    fn a_finished_load_splits_read_from_decode() {
        let start = begin();
        let read: Result<Vec<u8>, ()> = timed_read("pak", || Ok(vec![0u8; 64]));
        assert_eq!(read.map(|b| b.len()), Ok(64));
        let row = finish(start, AssetId::new_random(), "texture", true);
        assert_eq!((row.bytes, row.source, row.ok), (64, "pak", true));
        assert!(row.read_ns <= row.read_ns + row.decode_ns);
        assert_eq!(row.upload_ns, 0);
        assert_eq!(row.end_ns - row.start_ns, row.read_ns + row.decode_ns);
        assert!(row.end_ns <= now_ns());
    }

    #[test]
    fn a_renderer_upload_reaches_its_row_on_the_next_apply() {
        let (a, b) = (AssetId::new_random(), AssetId::new_random());
        let mut table = LoadTimes::default();
        table.record(LoadTime {
            upload_ns: 0,
            ..row(a)
        });
        note_upload(a, 500);
        note_upload(a, 250);
        note_upload(b, 40);
        let before = now_ns();
        assert!(table.apply_pending_uploads() >= 2);
        let got = table.get(a).cloned();
        assert_eq!(
            got.as_ref().map(|r| (r.upload_ns, r.renderer_upload_ns)),
            Some((750, 750))
        );
        assert!(got.is_some_and(|r| r.uploaded_at_ns > 0 && r.uploaded_at_ns <= before));
        assert_eq!(table.uploads_applied(), 2);
        assert!(
            pending_uploads().iter().any(|p| p.id == b),
            "an upload without a row here waits for another table"
        );
        let mut other = LoadTimes::default();
        other.record(row(b));
        assert_eq!(other.apply_pending_uploads(), 1);
        assert_eq!(other.get(b).map(|r| r.upload_ns), Some(43));

        // One test: the wait below ages every pending upload, so it must not run beside the above.
        let lost = AssetId::new_random();
        note_upload(lost, 1);
        let mut table = LoadTimes::default();
        for _ in 0..PENDING_UPLOAD_UPDATES {
            table.apply_pending_uploads();
        }
        assert!(!pending_uploads().iter().any(|p| p.id == lost));
        assert!(!table.add_upload(lost, 1, 1));
    }
}
