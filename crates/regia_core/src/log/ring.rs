// SPDX-License-Identifier: MPL-2.0
//! In-memory ring of recent log records, for the agent protocol's `read_logs` and the editor's output
//! log. Always on; bounded ([`CAPACITY`] records); each record has a monotonically increasing sequence
//! number so readers can poll with `since`.

use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// Records kept in memory.
pub const CAPACITY: usize = 4096;

/// Most records one [`page`] returns. Equal to [`CAPACITY`], so a page never
/// clones more records than the ring holds.
pub const MAX_PAGE: usize = CAPACITY;

/// Most bytes accepted in a `target`, `contains` or `session` filter.
/// A longer needle matches nothing and is not scanned against record text.
pub const MAX_FILTER_BYTES: usize = 1024;

/// Typed correlation captured when a record is emitted.
///
/// Absent fields stay unknown. They are never parsed out of [`LogRecord::message`]
/// and never filled from the process-global diagnostic tick. A peer id in the
/// text is not this peer.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct LogContext {
    /// Session name the emitter supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Peer id the emitter supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<u32>,
    /// Tick the emitter stored for this record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick: Option<u64>,
    /// Emitter sequence captured with the record. This is not the ring cursor
    /// ([`LogRecord::seq`]) unless the emitter stored that value itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
}

impl LogContext {
    /// Whether every typed field was left unknown.
    #[must_use]
    pub fn is_unknown(&self) -> bool {
        self.session.is_none() && self.peer.is_none() && self.tick.is_none() && self.sequence.is_none()
    }
}

/// Queue, drop and recovery completeness copied onto a ring record.
///
/// A snapshot of one diagnostic publish. Unknown counters stay `None`.
/// `recovered` marks evidence of an earlier session, not the live queue.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LogCompleteness {
    /// Records accepted and not yet finished, when the publisher observed them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_records: Option<u64>,
    /// Payload bytes charged for [`Self::queued_records`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_bytes: Option<u64>,
    /// Human lines that were not queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_lines: Option<u64>,
    /// Encoded bytes of [`Self::dropped_lines`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_bytes: Option<u64>,
    /// Human lines dropped because they exceeded the message cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oversize_lines: Option<u64>,
    /// Checkpoint rejections and write failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors: Option<u64>,
    /// A lost checkpoint or a failed write.
    pub incomplete: bool,
    /// `finish` published the clean marker.
    pub complete: bool,
    /// The snapshot describes a recovered earlier session.
    pub recovered: bool,
}

/// One captured log record.
///
/// `seq`, `unix_ms`, `level`, `target` and `message` are the fields a client
/// that predates typed correlation already reads. `context` and `completeness`
/// are omitted from JSON when they carry nothing.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LogRecord {
    /// Sequence number, increasing by one per record since process start.
    pub seq: u64,
    /// Milliseconds since the Unix epoch.
    pub unix_ms: u64,
    /// `ERROR`, `WARN`, `INFO`, `DEBUG` or `TRACE`.
    pub level: String,
    /// Target (usually the crate or module).
    pub target: String,
    /// Formatted message and fields. Human text only; not a source of identity.
    pub message: String,
    /// Session, peer, tick and emitter sequence captured at emission.
    #[serde(default, skip_serializing_if = "LogContext::is_unknown")]
    pub context: LogContext,
    /// Queue, drop or recovery status when this record is a status snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completeness: Option<LogCompleteness>,
}

/// One cursor page of the ring.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LogPage {
    /// Matching records, oldest first.
    pub records: Vec<LogRecord>,
    /// Pass as `since` to read the following page.
    ///
    /// One past the last returned sequence when this page stopped early.
    /// The ring's next sequence when this page consumed every remaining match.
    /// The caller's cursor when `limit` is zero.
    pub next: u64,
    /// Ring sequences at or after the caller's cursor that the ring has already
    /// dropped, before the first record this page could return. Zero when the
    /// cursor still lands on a live sequence or the caller asked for a tail.
    pub overwritten: u64,
}

struct Ring {
    next_seq: u64,
    records: VecDeque<Arc<LogRecord>>,
}

static RING: OnceLock<Mutex<Ring>> = OnceLock::new();

fn ring() -> &'static Mutex<Ring> {
    RING.get_or_init(|| {
        Mutex::new(Ring {
            next_seq: 0,
            records: VecDeque::with_capacity(CAPACITY),
        })
    })
}

/// Filter for [`recent`] and [`page`].
///
/// `since` and `limit` select a window. The other fields select records.
/// A `target`, `contains` or `session` longer than [`MAX_FILTER_BYTES`] matches nothing.
#[derive(Debug, Clone, Default)]
pub struct LogQuery {
    /// Only records with `seq >= since`. `None` asks [`recent`] and [`page`] for a tail.
    pub since: Option<u64>,
    /// Minimum level (`error` < `warn` < `info` < `debug` < `trace`); `None` = all.
    pub min_level: Option<tracing::Level>,
    /// Only targets starting with this prefix.
    pub target: Option<String>,
    /// Only messages containing this text.
    pub contains: Option<String>,
    /// Only records whose typed session equals this string.
    pub session: Option<String>,
    /// Only records whose typed peer equals this id.
    pub peer: Option<u32>,
    /// Only records whose typed tick equals this value.
    pub tick: Option<u64>,
    /// At most this many records. [`recent`] keeps the newest. [`page`] keeps a cursor page.
    /// `None` means every match for [`recent`] and at most [`MAX_PAGE`] for [`page`].
    pub limit: Option<usize>,
}

fn level_rank(level: &str) -> u8 {
    match level {
        "ERROR" => 1,
        "WARN" => 2,
        "INFO" => 3,
        "DEBUG" => 4,
        _ => 5,
    }
}

thread_local! {
    /// [`recent`]'s `Arc` clones while the ring lock was held, on this thread.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static RECENT_LOCKED_CLONES: Cell<u64> = const { Cell::new(0) };
}

/// How many records the last [`recent`] or [`page`] on this thread cloned while it held the ring lock.
///
/// Not part of the host API. A query with `limit` clones at most that many. A zero limit clones none.
#[doc(hidden)]
#[must_use]
pub fn recent_locked_clones() -> u64 {
    RECENT_LOCKED_CLONES.with(Cell::get)
}

fn filter_unbounded(query: &LogQuery) -> bool {
    query
        .target
        .as_ref()
        .is_some_and(|text| text.len() > MAX_FILTER_BYTES)
        || query
            .contains
            .as_ref()
            .is_some_and(|text| text.len() > MAX_FILTER_BYTES)
        || query
            .session
            .as_ref()
            .is_some_and(|text| text.len() > MAX_FILTER_BYTES)
}

fn target_matches(query: &LogQuery, target: &str) -> bool {
    let Some(prefix) = query.target.as_deref() else {
        return true;
    };
    if target.starts_with(prefix) {
        return true;
    }
    // A target named with an engine crate's name from before the rename also matches the
    // renamed crate's records (ADR-1429).
    crate::brand::current_log_target(prefix).is_some_and(|current| target.starts_with(current.as_str()))
}

/// Whether `record` satisfies the typed and text filters in `query`.
///
/// `since` and `limit` are paging, not filters. An unknown typed field does not match a
/// filter that asks for a value. Message text is never read as a peer, tick or session.
#[must_use]
pub fn record_matches(query: &LogQuery, record: &LogRecord) -> bool {
    if filter_unbounded(query) {
        return false;
    }
    let max_rank = query
        .min_level
        .map(|level| level_rank(level.as_str()))
        .unwrap_or(u8::MAX);
    if level_rank(&record.level) > max_rank || !target_matches(query, &record.target) {
        return false;
    }
    if query
        .contains
        .as_deref()
        .is_some_and(|text| !record.message.contains(text))
    {
        return false;
    }
    if query
        .session
        .as_ref()
        .is_some_and(|want| record.context.session.as_ref() != Some(want))
    {
        return false;
    }
    if query.peer.is_some_and(|want| record.context.peer != Some(want)) {
        return false;
    }
    if query.tick.is_some_and(|want| record.context.tick != Some(want)) {
        return false;
    }
    true
}

fn note_clones(count: usize) {
    RECENT_LOCKED_CLONES.with(|clones| clones.set(count as u64));
}

fn overwritten_gap(ring: &Ring, since: Option<u64>) -> u64 {
    let Some(cursor) = since else {
        return 0;
    };
    let oldest = ring
        .records
        .front()
        .map(|record| record.seq)
        .unwrap_or(ring.next_seq);
    oldest.saturating_sub(cursor)
}

/// Matching records, oldest first, plus the sequence number the next record will get.
pub fn recent(query: &LogQuery) -> (Vec<LogRecord>, u64) {
    // Walk newest-first and stop after `limit` matches, so a panel that asks for 500 records
    // does not clone the rest of the ring while `push` waits. The string copies happen after
    // the lock is released. Sequence numbers increase as records are appended, so the first
    // record older than `since` ends the walk.
    let limit = query.limit.unwrap_or(usize::MAX);
    let mut picked: Vec<Arc<LogRecord>> = Vec::new();
    let next_seq = {
        let ring = ring().lock();
        if limit > 0 {
            for record in ring.records.iter().rev() {
                if query.since.is_some_and(|since| record.seq < since) {
                    break;
                }
                if !record_matches(query, record) {
                    continue;
                }
                picked.push(Arc::clone(record));
                if picked.len() == limit {
                    break;
                }
            }
        }
        note_clones(picked.len());
        ring.next_seq
    };
    picked.reverse();
    (picked.iter().map(|r| LogRecord::clone(r)).collect(), next_seq)
}

/// One cursor page of records that match `query`, oldest first.
///
/// With `since`, the page is the oldest matches at or after that cursor, and `next` resumes
/// after the last record returned. Without `since`, the page is the newest matches and `next`
/// is the ring's next sequence. `limit` of zero returns no records and keeps the caller's
/// cursor. `overwritten` counts ring sequences at or after the cursor that have already been
/// dropped. A tail request reports zero.
#[must_use]
pub fn page(query: &LogQuery) -> LogPage {
    let limit = query.limit.unwrap_or(MAX_PAGE).min(MAX_PAGE);
    let mut picked: Vec<Arc<LogRecord>> = Vec::new();
    let (next, overwritten) = {
        let ring = ring().lock();
        let overwritten = overwritten_gap(&ring, query.since);
        if limit == 0 {
            note_clones(0);
            let next = query.since.unwrap_or(ring.next_seq);
            (next, overwritten)
        } else if query.since.is_some() {
            let mut truncated = false;
            for record in ring.records.iter() {
                if query.since.is_some_and(|since| record.seq < since) {
                    continue;
                }
                if !record_matches(query, record) {
                    continue;
                }
                if picked.len() == limit {
                    truncated = true;
                    break;
                }
                picked.push(Arc::clone(record));
            }
            note_clones(picked.len());
            let next = if truncated {
                picked
                    .last()
                    .map(|record| record.seq.saturating_add(1))
                    .unwrap_or(ring.next_seq)
            } else {
                ring.next_seq
            };
            (next, overwritten)
        } else {
            for record in ring.records.iter().rev() {
                if !record_matches(query, record) {
                    continue;
                }
                picked.push(Arc::clone(record));
                if picked.len() == limit {
                    break;
                }
            }
            picked.reverse();
            note_clones(picked.len());
            (ring.next_seq, 0)
        }
    };
    LogPage {
        records: picked.iter().map(|record| LogRecord::clone(record)).collect(),
        next,
        overwritten,
    }
}

/// Visits the newest `limit` records, oldest first, **without allocating or blocking**: returns
/// `false` without calling `f` when the ring is locked (for example by the thread that crashed)
/// or was never created (nothing was logged yet; creating it would allocate).
/// For the native crash handler, which runs in a signal handler.
pub fn try_for_each_recent(limit: usize, mut f: impl FnMut(&LogRecord)) -> bool {
    let Some(ring) = RING.get().and_then(Mutex::try_lock) else {
        return false;
    };
    let skip = ring.records.len().saturating_sub(limit);
    for r in ring.records.iter().skip(skip) {
        f(r.as_ref());
    }
    true
}

/// Appends a record with unknown correlation (used by the layer and plain callers).
///
/// The message is stored as text. A `peer=` or `t=` inside it does not become [`LogContext`].
pub fn push(level: &str, target: &str, message: String) {
    push_with(level, target, message, LogContext::default(), None);
}

/// Appends a record with correlation and completeness captured by the caller.
///
/// `context` is stored as given. Local network identifiers in `message` are redacted;
/// this function does not read the process tick.
pub fn push_with(
    level: &str,
    target: &str,
    message: String,
    context: LogContext,
    completeness: Option<LogCompleteness>,
) {
    #[cfg(target_arch = "wasm32")]
    let unix_ms = crate::platform::web::unix_millis();
    #[cfg(not(target_arch = "wasm32"))]
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let message = crate::privacy::redact_local_network(&message);
    let mut ring = ring().lock();
    let seq = ring.next_seq;
    ring.next_seq += 1;
    if ring.records.len() == CAPACITY {
        ring.records.pop_front();
    }
    ring.records.push_back(Arc::new(LogRecord {
        seq,
        unix_ms,
        level: level.into(),
        target: target.into(),
        message,
        context,
        completeness,
    }));
}

#[derive(Default)]
struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else if !field.name().starts_with("log.") {
            let sep = if self.0.is_empty() { "" } else { " " };
            let _ = write!(self.0, "{sep}{}={value:?}", field.name());
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        } else if field.name() == "log.target" {
            // handled by the caller
        } else if !field.name().starts_with("log.") {
            let sep = if self.0.is_empty() { "" } else { " " };
            let _ = write!(self.0, "{sep}{}={value}", field.name());
        }
    }
}

/// Visitor that only extracts `log.target` (records bridged from the `log` crate carry their real
/// target there; the event's own target is just "log").
#[derive(Default)]
struct LogTarget(Option<String>);

impl Visit for LogTarget {
    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "log.target" {
            self.0 = Some(value.to_string());
        }
    }
}

/// `tracing` layer feeding the ring.
pub struct RingLayer;

impl<S: Subscriber> Layer<S> for RingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut message = MessageVisitor::default();
        event.record(&mut message);
        let mut log_target = LogTarget::default();
        event.record(&mut log_target);
        let meta = event.metadata();
        let target = log_target.0.unwrap_or_else(|| meta.target().to_string());
        push(
            meta.level().as_str(),
            &target,
            format!("t={} {}", super::tick(), message.0),
        );
    }
}

/// Serializes unit tests that write the process-global ring, including peer-session tests.
#[cfg(test)]
pub(crate) static RING_TESTS: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_for_each_recent_visits_newest_and_reports_a_held_lock() {
        let _serial = RING_TESTS.lock();
        push("INFO", "ring_test::signal", "one".into());
        push("INFO", "ring_test::signal", "two".into());
        let mut seen = Vec::new();
        assert!(try_for_each_recent(2, |r| seen.push(r.message.clone())));
        assert_eq!(seen, ["one", "two"]);
        let held = ring().lock();
        assert!(!try_for_each_recent(2, |_| panic!("visited a locked ring")));
        drop(held);
    }

    #[test]
    fn try_for_each_recent_visits_without_creating_and_yields_to_a_lock() {
        let _serial = RING_TESTS.lock();
        push("INFO", "ring_test::try", "visited".into());
        let mut seen = 0;
        assert!(try_for_each_recent(usize::MAX, |r| {
            if r.target == "ring_test::try" {
                seen += 1;
            }
        }));
        assert!(seen >= 1);
        // The ring exists now (`push` made it); a held lock makes the crash-path reader give up.
        let held = RING.get().map(Mutex::lock);
        assert!(held.is_some());
        assert!(!try_for_each_recent(1, |_| panic!(
            "must not visit a locked ring"
        )));
    }

    #[test]
    fn query_filters_and_limits() {
        let _serial = RING_TESTS.lock();
        let start = recent(&LogQuery::default()).1;
        push("INFO", "ring_test::a", "hello world".into());
        push("WARN", "ring_test::b", "careful".into());
        push("DEBUG", "ring_test::a", "details".into());
        let since = Some(start);
        let all = recent(&LogQuery {
            since,
            target: Some("ring_test".into()),
            ..Default::default()
        })
        .0;
        assert_eq!(all.len(), 3);
        assert!(all.windows(2).all(|w| w[0].seq < w[1].seq));
        let warn_up = LogQuery {
            since,
            target: Some("ring_test".into()),
            min_level: Some(tracing::Level::WARN),
            ..Default::default()
        };
        assert_eq!(
            recent(&warn_up)
                .0
                .iter()
                .map(|r| r.message.as_str())
                .collect::<Vec<_>>(),
            ["careful"]
        );
        let contains = LogQuery {
            since,
            contains: Some("world".into()),
            ..Default::default()
        };
        assert_eq!(recent(&contains).0.len(), 1);
        let last = LogQuery {
            since,
            target: Some("ring_test".into()),
            limit: Some(1),
            ..Default::default()
        };
        assert_eq!(recent(&last).0[0].message, "details");
    }

    #[test]
    fn a_legacy_crate_target_matches_the_renamed_crate() {
        let _serial = RING_TESTS.lock();
        let start = recent(&LogQuery::default()).1;
        let current = format!("{}agent::ring_test", crate::brand::CRATE_PREFIX);
        push("INFO", &current, "from the renamed crate".into());
        let legacy = LogQuery {
            since: Some(start),
            target: Some(format!("{}agent", crate::brand::LEGACY_CRATE_PREFIX)),
            ..Default::default()
        };
        assert_eq!(
            recent(&legacy)
                .0
                .iter()
                .map(|r| r.message.as_str())
                .collect::<Vec<_>>(),
            ["from the renamed crate"]
        );
    }

    #[test]
    fn ring_is_bounded() {
        let _serial = RING_TESTS.lock();
        for i in 0..CAPACITY + 10 {
            push("TRACE", "ring_test::bound", format!("{i}"));
        }
        let (records, next) = recent(&LogQuery::default());
        assert!(records.len() <= CAPACITY);
        assert_eq!(records.last().map(|r| r.seq + 1), Some(next));
    }

    #[test]
    fn a_limited_page_clones_only_the_records_it_returns() {
        let _serial = RING_TESTS.lock();
        let start = recent(&LogQuery::default()).1;
        for i in 0..20 {
            push("INFO", "ring_test::page", format!("n{i}"));
        }
        let first = page(&LogQuery {
            since: Some(start),
            target: Some("ring_test::page".into()),
            limit: Some(3),
            ..Default::default()
        });
        assert_eq!(first.records.len(), 3);
        assert_eq!(recent_locked_clones(), 3);
        assert_eq!(first.overwritten, 0);
        assert_eq!(first.next, first.records[0].seq + 3);
        assert!(first.records.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        let held = page(&LogQuery {
            since: Some(start),
            target: Some("ring_test::page".into()),
            limit: Some(0),
            ..Default::default()
        });
        assert!(held.records.is_empty());
        assert_eq!(held.next, start);
        assert_eq!(recent_locked_clones(), 0);
    }
}
