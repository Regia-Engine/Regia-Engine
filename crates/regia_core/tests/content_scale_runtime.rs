// SPDX-License-Identifier: MPL-2.0
//! CT-32 runtime peer-log scale bench (ADR-8684): the logging half of the content scale proof that
//! also runs on Android (`cargo ndk -t arm64-v8a test --release -p regia_core --test
//! content_scale_runtime --no-run`, then the binary over adb with `--ignored --nocapture`). Two
//! peers take a burst of lines through the bounded asynchronous writer; the bench prints one
//! `REGIA_SCALE_ROW {json}` line per size with the per-enqueue latency percentiles. The always-on
//! test checks only the queue bound and line accounting.

use std::time::Instant;

use regia_core::log::session::{AsyncWriterBounds, PeerLog, SessionOptions};
use regia_test_utils::unique_temp_dir;

struct Burst {
    peak_records: u64,
    peak_bytes: u64,
    written: u64,
    dropped: u64,
    enqueue_ns: Vec<u64>,
}

fn burst(events: u64, bounds: AsyncWriterBounds, timed: bool) -> Burst {
    let dir = unique_temp_dir("scale-log-runtime");
    let options = SessionOptions::default().with_async_writer(bounds);
    let peers = [
        PeerLog::create(&dir, "scale-session", 1, options).expect("peer 1"),
        PeerLog::create(&dir, "scale-session", 2, options).expect("peer 2"),
    ];
    // A session writes records of its own (a header); count only this burst's lines.
    let mut baseline = 0;
    for peer in &peers {
        // The burst can leave a full queue; a file-backed writer drains it.
        peer.flush_bounded(usize::MAX).expect("flush");
        baseline += peer.diagnostics().written_records;
    }
    let mut out = Burst {
        peak_records: 0,
        peak_bytes: 0,
        written: 0,
        dropped: 0,
        enqueue_ns: Vec::with_capacity(if timed { events as usize } else { 0 }),
    };
    for i in 0..events {
        let peer = &peers[(i % 2) as usize];
        let start = timed.then(Instant::now);
        peer.line(
            tracing::Level::INFO,
            "scale",
            format_args!("peer {} event {i:06} state ok", i % 2 + 1),
        )
        .expect("enqueue");
        if let Some(start) = start {
            out.enqueue_ns.push(start.elapsed().as_nanos() as u64);
        }
        let d = peer.diagnostics();
        out.peak_records = out.peak_records.max(d.queued_records);
        out.peak_bytes = out.peak_bytes.max(d.queued_bytes);
    }
    for peer in &peers {
        // The burst can leave a full queue; a file-backed writer drains it.
        peer.flush_bounded(usize::MAX).expect("flush");
        let d = peer.diagnostics();
        assert!(!d.incomplete);
        out.written += d.written_records;
        out.dropped += d.dropped_lines;
    }
    out.written -= baseline;
    drop(peers);
    let _ = std::fs::remove_dir_all(dir);
    out
}

#[test]
fn a_burst_never_queues_past_the_bound_and_every_line_is_accounted() {
    let bounds = AsyncWriterBounds {
        max_records: 32,
        max_queued_bytes: 2_048,
        max_message_bytes: 256,
    };
    let b = burst(5_000, bounds, false);
    assert!(b.peak_records <= 32, "{}", b.peak_records);
    assert!(b.peak_bytes <= 2_048, "{}", b.peak_bytes);
    assert_eq!(b.written + b.dropped, 5_000);
}

fn rank(sorted: &[u64], p: u64) -> u64 {
    let n = sorted.len() as u64;
    if n == 0 {
        return 0;
    }
    sorted[((p * n).div_ceil(100).clamp(1, n) - 1) as usize]
}

#[test]
#[ignore = "CT-32 benchmark: prints REGIA_SCALE_ROW lines; no timing assertion"]
fn log_scale_bench() {
    let sizes: Vec<u64> = std::env::var("REGIA_SCALE_EVENTS")
        .ok()
        .map(|v| v.split(',').filter_map(|s| s.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![1_000, 10_000, 100_000]);
    let bounds = AsyncWriterBounds::default();
    for events in sizes {
        let mut b = burst(events, bounds, true);
        b.enqueue_ns.sort_unstable();
        let s = &b.enqueue_ns;
        let row = serde_json::json!({
            "workload": "log",
            "size": events,
            "status": if b.peak_records <= bounds.max_records as u64 && b.written + b.dropped == events { "complete" } else { "incomplete" },
            "detail": "runtime bench: two peers, default AsyncWriterBounds",
            "counters": {
                "elements": events,
                "work": b.written + b.dropped,
                "work_kind": "lines_accounted",
                "work_bound": events,
                "peak_charged_bytes": b.peak_bytes,
                "charged_limit_bytes": bounds.max_queued_bytes,
                "dropped": b.dropped,
                "findings": b.peak_records,
                "max_units_between_checks": bounds.max_records,
            },
            "measurement": {
                "elapsed_ns": [],
                "min_ns": s.first().copied().unwrap_or(0),
                "p50_ns": rank(s, 50),
                "p90_ns": rank(s, 90),
                "p99_ns": rank(s, 99),
                "max_ns": s.last().copied().unwrap_or(0),
                "sample_unit": "enqueue",
            },
        });
        println!("REGIA_SCALE_ROW {row}");
    }
}
