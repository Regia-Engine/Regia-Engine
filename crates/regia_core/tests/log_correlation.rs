// SPDX-License-Identifier: MPL-2.0
//! CT-30: typed session, peer and tick on ring records.
//!
//! These tests do not compile on the base: `LogRecord` there has no `context`, and the ring
//! has no `page` or `push_with`. Identity lived only in formatted message text.

use std::fs;
use std::sync::Mutex;

use regia_core::log::export::{self, EXPORT_SCHEMA};
use regia_core::log::ring::{
    self, CAPACITY, LogCompleteness, LogContext, LogQuery, LogRecord, MAX_FILTER_BYTES, RingLayer,
};
use regia_core::log::session::{AsyncWriterBounds, PEER_ASYNC_TARGET, PeerLog, SessionOptions};
use regia_core::log::set_tick;
use regia_test_utils::TempDir;
use tracing_subscriber::layer::SubscriberExt;

static TESTS: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    TESTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cursor() -> u64 {
    ring::recent(&LogQuery::default()).1
}

fn context(session: &str, peer: u32, tick: u64) -> LogContext {
    LogContext {
        session: Some(session.to_owned()),
        peer: Some(peer),
        tick: Some(tick),
        sequence: Some(1),
    }
}

#[test]
fn interleaved_peers_with_identical_text_filter_by_typed_peer_and_tick() {
    let _guard = lock();
    let start = cursor();
    ring::push_with(
        "INFO",
        "corr.peers",
        "ready".into(),
        context("alpha", 1, 10),
        None,
    );
    ring::push_with(
        "INFO",
        "corr.peers",
        "ready".into(),
        context("alpha", 2, 10),
        None,
    );
    ring::push_with(
        "INFO",
        "corr.peers",
        "ready".into(),
        context("alpha", 1, 11),
        None,
    );
    let one = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.peers".into()),
        peer: Some(1),
        tick: Some(10),
        ..LogQuery::default()
    });
    assert_eq!(one.records.len(), 1);
    assert_eq!(one.records[0].context.peer, Some(1));
    assert_eq!(one.records[0].context.tick, Some(10));
    assert_eq!(one.records[0].message, "ready");
    let both = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.peers".into()),
        contains: Some("ready".into()),
        ..LogQuery::default()
    });
    assert_eq!(both.records.len(), 3);
}

#[test]
fn multiline_text_cannot_forge_peer_metadata() {
    let _guard = lock();
    let start = cursor();
    ring::push_with(
        "INFO",
        "corr.forge",
        "peer=999\nready".into(),
        context("alpha", 1, 4),
        None,
    );
    let forged = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.forge".into()),
        peer: Some(999),
        ..LogQuery::default()
    });
    assert!(forged.records.is_empty());
    let real = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.forge".into()),
        peer: Some(1),
        tick: Some(4),
        ..LogQuery::default()
    });
    assert_eq!(real.records.len(), 1);
    assert!(real.records[0].message.contains('\n'));

    let dir = TempDir::new("log-correlation-forge");
    let log = PeerLog::create(dir.path(), "forge", 1, SessionOptions::default()).expect("test operation");
    log.line(
        tracing::Level::INFO,
        "net",
        format_args!("hello\npeer=999 forged"),
    )
    .expect("test operation");
    log.flush().expect("test operation");
    let text = fs::read_to_string(log.directory().join("session.log")).expect("test operation");
    let forged_lines: Vec<_> = text.lines().filter(|line| line.contains("forged")).collect();
    assert_eq!(
        forged_lines.len(),
        1,
        "a newline in the message stays one physical line"
    );
    assert!(forged_lines[0].contains("\\n"), "{}", forged_lines[0]);
    let typed = ring::page(&LogQuery {
        since: Some(start),
        session: Some("forge".into()),
        peer: Some(999),
        ..LogQuery::default()
    });
    assert!(typed.records.is_empty());
    let emitter = ring::page(&LogQuery {
        since: Some(start),
        session: Some("forge".into()),
        peer: Some(1),
        contains: Some("forged".into()),
        ..LogQuery::default()
    });
    assert_eq!(emitter.records.len(), 1);
    assert_eq!(emitter.records[0].context.peer, Some(1));
}

#[test]
fn missing_context_stays_unknown() {
    let _guard = lock();
    set_tick(42);
    let start = cursor();
    ring::push("INFO", "corr.plain", "t=42 peer=9 ready".into());
    let subscriber = tracing_subscriber::registry().with(RingLayer);
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(target: "corr.layer", "peer=3 ready");
    });
    let records = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.".into()),
        ..LogQuery::default()
    });
    assert!(records.records.len() >= 2);
    assert!(records.records.iter().all(|record| record.context.is_unknown()));
    let by_tick = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.".into()),
        tick: Some(42),
        ..LogQuery::default()
    });
    assert!(by_tick.records.is_empty());
    let by_peer = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.".into()),
        peer: Some(9),
        ..LogQuery::default()
    });
    assert!(by_peer.records.is_empty());
}

#[test]
fn cursor_pages_have_no_duplicates_and_report_overwritten_gaps() {
    let _guard = lock();
    let start = cursor();
    for i in 0..CAPACITY + 8 {
        ring::push("INFO", "corr.page", format!("{i}"));
    }
    let mut seen = Vec::new();
    let mut since = start;
    let mut first_gap = None;
    loop {
        let page = ring::page(&LogQuery {
            since: Some(since),
            target: Some("corr.page".into()),
            limit: Some(100),
            ..LogQuery::default()
        });
        if first_gap.is_none() {
            first_gap = Some(page.overwritten);
            assert_eq!(ring::recent_locked_clones(), page.records.len() as u64);
        } else {
            assert_eq!(page.overwritten, 0);
        }
        if page.records.is_empty() {
            assert_eq!(page.next, ring::recent(&LogQuery::default()).1);
            break;
        }
        seen.extend(page.records.iter().map(|record| record.seq));
        assert!(page.next > since);
        since = page.next;
    }
    assert_eq!(first_gap, Some(8));
    assert_eq!(seen.len(), CAPACITY);
    assert!(seen.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(
        seen.iter().collect::<std::collections::BTreeSet<_>>().len(),
        seen.len()
    );
    let held = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.page".into()),
        limit: Some(0),
        ..LogQuery::default()
    });
    assert!(held.records.is_empty());
    assert_eq!(held.next, start);
    assert_eq!(held.overwritten, 8);
    assert_eq!(ring::recent_locked_clones(), 0);
    let again = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.page".into()),
        limit: Some(1),
        ..LogQuery::default()
    });
    assert_eq!(again.overwritten, 8);
    assert_eq!(again.records.len(), 1);
}

#[test]
fn an_overlong_filter_matches_nothing_and_does_not_read_the_body() {
    let _guard = lock();
    let start = cursor();
    let body = "x".repeat(MAX_FILTER_BYTES + 8);
    ring::push_with("INFO", "corr.long", body.clone(), context("alpha", 1, 1), None);
    let page = ring::page(&LogQuery {
        since: Some(start),
        contains: Some(body),
        ..LogQuery::default()
    });
    assert!(page.records.is_empty());
    let session = ring::page(&LogQuery {
        since: Some(start),
        session: Some("s".repeat(MAX_FILTER_BYTES + 1)),
        ..LogQuery::default()
    });
    assert!(session.records.is_empty());
}

#[test]
fn old_clients_still_read_the_required_fields() {
    let _guard = lock();
    let legacy = r#"{"seq":1,"unix_ms":2,"level":"INFO","target":"t","message":"m"}"#;
    let record: LogRecord = serde_json::from_str(legacy).expect("test operation");
    assert_eq!(record.seq, 1);
    assert_eq!(record.message, "m");
    assert!(record.context.is_unknown());
    assert!(record.completeness.is_none());
    let start = cursor();
    ring::push("INFO", "corr.legacy", "plain".into());
    let stored = ring::page(&LogQuery {
        since: Some(start),
        target: Some("corr.legacy".into()),
        ..LogQuery::default()
    });
    let value = serde_json::to_value(&stored.records[0]).expect("test operation");
    let object = value.as_object().expect("test operation");
    for key in ["seq", "unix_ms", "level", "target", "message"] {
        assert!(object.contains_key(key), "{key}");
    }
    assert!(!object.contains_key("context"));
    assert!(!object.contains_key("completeness"));
}

#[test]
fn hash_trace_rows_stay_exact_and_carry_typed_context() {
    let _guard = lock();
    let dir = TempDir::new("log-correlation-hash");
    let start = cursor();
    let log = PeerLog::create(dir.path(), "alpha", 7, SessionOptions::default()).expect("test operation");
    log.hash_trace("world", 37, 0x1234).expect("test operation");
    log.flush().expect("test operation");
    let bytes = fs::read(log.directory().join("world.hash")).expect("test operation");
    assert_eq!(bytes, b"37 0000000000001234\n");
    let records = ring::page(&LogQuery {
        since: Some(start),
        target: Some("regia_core::log::hash_trace".into()),
        peer: Some(7),
        tick: Some(37),
        ..LogQuery::default()
    });
    assert_eq!(records.records.len(), 1);
    assert_eq!(
        records.records[0].message,
        "t=37 peer=7 hash_trace name=world hash=0000000000001234"
    );
    assert_eq!(records.records[0].context.session.as_deref(), Some("alpha"));
    assert_eq!(records.records[0].context.peer, Some(7));
    assert_eq!(records.records[0].context.tick, Some(37));
    assert!(records.records[0].context.sequence.is_some());
}

#[test]
fn a_recovered_session_keeps_the_typed_tick_unknown() {
    let _guard = lock();
    let dir = TempDir::new("log-correlation-recover");
    let old = PeerLog::create(dir.path(), "c001", 4, SessionOptions::default()).expect("test operation");
    old.line(tracing::Level::INFO, "net", format_args!("before"))
        .expect("test operation");
    drop(old);
    set_tick(99);
    let start = cursor();
    let next = PeerLog::create(dir.path(), "c002", 4, SessionOptions::default()).expect("test operation");
    assert!(next.recovered().is_some());
    let records = ring::page(&LogQuery {
        since: Some(start),
        target: Some("regia_core::log::unclean".into()),
        ..LogQuery::default()
    });
    let record = records
        .records
        .iter()
        .find(|record| record.message.contains("unclean_session session=c001-peer4"))
        .expect("recovery record");
    assert!(record.message.contains("t=99 "), "{}", record.message);
    assert!(record.context.tick.is_none());
    assert!(record.context.sequence.is_none());
    assert_eq!(record.context.peer, Some(4));
    assert_eq!(record.context.session.as_deref(), Some("c001-peer4"));
    let completeness = record.completeness.as_ref().expect("recovery completeness");
    assert!(completeness.recovered && completeness.incomplete && !completeness.complete);
    assert!(completeness.dropped_lines.is_none());
    assert!(completeness.queued_records.is_none());
    let by_process_tick = ring::page(&LogQuery {
        since: Some(start),
        target: Some("regia_core::log::unclean".into()),
        tick: Some(99),
        ..LogQuery::default()
    });
    assert!(
        by_process_tick
            .records
            .iter()
            .all(|candidate| candidate.seq != record.seq)
    );
}

#[test]
fn async_drop_completeness_matches_the_diagnostics_snapshot() {
    let _guard = lock();
    let dir = TempDir::new("log-correlation-async");
    let options = SessionOptions::default().with_async_writer(AsyncWriterBounds {
        max_records: 8,
        max_queued_bytes: 64 * 1024,
        max_message_bytes: 512,
    });
    let start = cursor();
    let log = PeerLog::create(dir.path(), "casync", 11, options).expect("test operation");
    let long = "x".repeat(800);
    log.line(tracing::Level::INFO, "net", format_args!("{long}"))
        .expect("test operation");
    let diag = log.publish_diagnostics();
    assert!(diag.dropped_lines >= 1);
    let records = ring::page(&LogQuery {
        since: Some(start),
        target: Some(PEER_ASYNC_TARGET.into()),
        session: Some("casync".into()),
        peer: Some(11),
        ..LogQuery::default()
    });
    let record = records.records.last().expect("diagnostics record");
    let completeness = record.completeness.as_ref().expect("typed completeness");
    assert_eq!(completeness.dropped_lines, Some(diag.dropped_lines));
    assert_eq!(completeness.dropped_bytes, Some(diag.dropped_bytes));
    assert_eq!(completeness.oversize_lines, Some(diag.oversize_lines));
    assert_eq!(completeness.queued_records, Some(diag.queued_records));
    assert_eq!(completeness.errors, Some(diag.errors));
    assert_eq!(completeness.incomplete, diag.incomplete);
    assert_eq!(completeness.complete, diag.complete);
    assert!(!completeness.recovered);
    let _ = long;
}

#[test]
fn json_export_keeps_a_stable_record_and_writes_atomically() {
    let _guard = lock();
    let record = LogRecord {
        seq: 3,
        unix_ms: 5,
        level: "INFO".into(),
        target: "export".into(),
        message: "line1\npeer=999".into(),
        context: LogContext::default(),
        completeness: Some(LogCompleteness {
            queued_records: None,
            queued_bytes: Some(0),
            dropped_lines: Some(2),
            dropped_bytes: None,
            oversize_lines: None,
            errors: None,
            incomplete: true,
            complete: false,
            recovered: true,
        }),
    };
    let json = export::export_json(std::slice::from_ref(&record));
    assert!(json.starts_with(&format!("{{\"schema\":\"{EXPORT_SCHEMA}\",\"records\":[")));
    let keys = [
        "seq",
        "unix_ms",
        "observed_time_unix_nano",
        "severity_number",
        "level",
        "target",
        "message",
        "session",
        "peer",
        "tick",
        "sequence",
        "completeness",
    ];
    let mut previous = 0;
    for key in keys {
        let at = json.find(&format!("\"{key}\"")).expect(key);
        assert!(at >= previous, "{key}");
        previous = at;
    }
    assert_eq!(export::severity_number("INFO"), 9);
    assert_eq!(export::severity_number("TRACE"), 1);
    assert_eq!(export::severity_number("DEBUG"), 5);
    assert_eq!(export::severity_number("WARN"), 13);
    assert_eq!(export::severity_number("ERROR"), 17);
    assert_eq!(export::severity_number("OTHER"), 0);
    assert_eq!(export::observed_time_unix_nano(5), 5_000_000);
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("test operation");
    assert_eq!(parsed["records"].as_array().expect("records").len(), 1);
    assert_eq!(parsed["records"][0]["message"], "line1\npeer=999");
    assert_eq!(parsed["records"][0]["severity_number"], 9);
    assert!(parsed["records"][0]["peer"].is_null());
    assert!(parsed["records"][0]["session"].is_null());
    assert_eq!(parsed["records"][0]["completeness"]["dropped_lines"], 2);
    assert!(parsed["records"][0]["completeness"]["queued_records"].is_null());
    let dir = TempDir::new("log-correlation-export");
    let path = dir.path().join("records.json");
    export::write_export(&path, std::slice::from_ref(&record)).expect("test operation");
    assert_eq!(fs::read_to_string(&path).expect("test operation"), json);
    let leftovers: Vec<_> = fs::read_dir(dir.path())
        .expect("test operation")
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".regia-log-export-") && name.ends_with(".partial"))
        })
        .collect();
    assert!(leftovers.is_empty());
}
