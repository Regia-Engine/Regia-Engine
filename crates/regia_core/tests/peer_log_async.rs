// SPDX-License-Identifier: MPL-2.0
//! Opt-in ordered peer writer (ADR-8493, audit CT-28).
//!
//! Synchronization uses channels and barriers. A stalled sink is held until the test
//! releases it; assertions do not read the clock.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

use regia_core::log::session::{AsyncWriterBounds, PeerLog, SessionOptions};
use regia_test_utils::TempDir;

struct StallInner {
    entered: Mutex<Option<Sender<()>>>,
    release: Mutex<Option<Receiver<()>>>,
    buf: Mutex<Vec<u8>>,
    armed: AtomicBool,
}

struct StallSink {
    inner: Arc<StallInner>,
}

impl Write for StallSink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if !self.inner.armed.swap(true, Ordering::SeqCst) {
            if let Some(entered) = self
                .inner
                .entered
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take()
            {
                let _ = entered.send(());
            }
            if let Some(release) = self
                .inner
                .release
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take()
            {
                let _ = release.recv();
            }
        }
        self.inner
            .buf
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Blocks the first write until released, then fails every write. The producer can enqueue
/// while the worker is stuck; the failure is observed at flush.
struct FailSink {
    entered: Option<Sender<()>>,
    release: Option<Receiver<()>>,
    armed: bool,
}

impl Write for FailSink {
    fn write(&mut self, _data: &[u8]) -> io::Result<usize> {
        if !self.armed {
            self.armed = true;
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            if let Some(release) = self.release.take() {
                let _ = release.recv();
            }
        }
        Err(io::Error::other("injected write failure"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn bounds(max_records: usize, max_queued_bytes: usize, max_message_bytes: usize) -> SessionOptions {
    SessionOptions::default().with_async_writer(AsyncWriterBounds {
        max_records,
        max_queued_bytes,
        max_message_bytes,
    })
}

fn stall_pair() -> (StallSink, Sender<()>, Receiver<()>, Arc<StallInner>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let inner = Arc::new(StallInner {
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
        buf: Mutex::new(Vec::new()),
        armed: AtomicBool::new(false),
    });
    let sink = StallSink {
        inner: Arc::clone(&inner),
    };
    (sink, release_tx, entered_rx, inner)
}

fn sink_text(inner: &StallInner) -> String {
    let bytes = inner.buf.lock().unwrap_or_else(|err| err.into_inner()).clone();
    String::from_utf8(bytes).expect("utf8")
}

#[test]
fn a_stalled_sink_does_not_block_the_producer_and_finish_drains_in_order() {
    let root = TempDir::new("peer-async-stall");
    let (sink, release_tx, entered_rx, stalled) = stall_pair();
    let log = PeerLog::create_with_log_sink(&root, "001", 1, bounds(8, 64 * 1024, 4 * 1024), Box::new(sink))
        .expect("create");
    // Create already accepted the session-begin line. A second line must return while the
    // worker is still inside the stalled write: the caller never waits for the sink.
    log.line_at(4, tracing::Level::INFO, "net", format_args!("alpha"))
        .expect("enqueue alpha");
    log.line_at(5, tracing::Level::INFO, "net", format_args!("beta"))
        .expect("enqueue beta");
    let queued = log.diagnostics();
    assert!(queued.queued_records >= 1);
    assert!(queued.queued_bytes <= 64 * 1024);
    assert_eq!(queued.dropped_lines, 0);
    entered_rx.recv().expect("worker blocked in the sink");
    assert!(!log.directory().join("clean").exists());

    let (done_tx, done_rx) = mpsc::channel();
    let log = Arc::new(log);
    let finishing = Arc::clone(&log);
    thread::spawn(move || {
        let result = finishing.finish();
        let _ = done_tx.send(result);
    });
    assert!(
        done_rx.try_recv().is_err(),
        "finish published before the stalled worker drained"
    );
    assert!(!log.directory().join("clean").exists());
    release_tx.send(()).expect("release sink");
    done_rx.recv().expect("finish returned").expect("clean finish");
    assert!(log.directory().join("clean").exists());
    let text = sink_text(&stalled);
    let lines: Vec<_> = text.lines().collect();
    assert!(lines[0].contains("session begin"), "{lines:?}");
    let alpha = lines
        .iter()
        .position(|line| line.contains("alpha"))
        .expect("alpha");
    let beta = lines.iter().position(|line| line.contains("beta")).expect("beta");
    assert!(alpha < beta, "{lines:?}");
    assert!(lines[alpha].starts_with("t=4 "), "{lines:?}");
    assert!(lines[beta].starts_with("t=5 "), "{lines:?}");
    let after = log.diagnostics();
    assert_eq!(after.queued_records, 0);
    assert_eq!(after.queued_bytes, 0);
    assert!(after.complete);
    assert!(!after.incomplete);
    assert_eq!(after.errors, 0);
    assert_eq!(after.written_records, 3);
}

#[test]
fn byte_and_message_caps_hold_and_checkpoint_loss_refuses_clean() {
    let root = TempDir::new("peer-async-caps");
    let (sink, release_tx, entered_rx, stalled) = stall_pair();
    // One charged record is the session-begin line, so the queue is full after create.
    let log =
        PeerLog::create_with_log_sink(&root, "001", 3, bounds(1, 96, 96), Box::new(sink)).expect("create");
    entered_rx.recv().expect("begin line reached the stalled sink");
    let charged = log.diagnostics();
    assert_eq!(charged.queued_records, 1);
    assert!(charged.queued_bytes <= 96, "{}", charged.queued_bytes);
    assert!(charged.queued_bytes > 0);

    log.line(tracing::Level::INFO, "net", format_args!("fits"))
        .expect("human overflow is not a caller error");
    let long = "x".repeat(200);
    log.line(tracing::Level::INFO, "net", format_args!("{long}"))
        .expect("oversize human line is dropped");
    let overflow = log.diagnostics();
    assert_eq!(overflow.queued_records, 1, "the record cap stayed full");
    assert!(overflow.queued_bytes <= 96);
    assert_eq!(overflow.dropped_lines, 2);
    assert!(overflow.dropped_bytes > 0);
    assert_eq!(overflow.oversize_lines, 1);
    assert!(!overflow.incomplete);

    let checkpoint = log.hash_trace("world", 9, 0x00ab);
    assert!(checkpoint.is_err(), "a checkpoint that does not fit must fail");
    let lost = log.diagnostics();
    assert!(lost.incomplete);
    assert!(lost.errors >= 1);
    assert_eq!(lost.queued_records, 1);

    release_tx.send(()).expect("release");
    assert!(log.finish().is_err());
    assert!(!log.directory().join("clean").exists());
    assert!(!log.diagnostics().complete);
    assert!(log.diagnostics().incomplete);
    let text = sink_text(&stalled);
    assert!(!text.contains("fits"), "{text}");
    assert!(!text.contains(&long), "{text}");
    assert!(!log.directory().join("world.hash").exists());
    let directory = log.directory().to_owned();
    drop(log);
    // `finish` refused the saturated queue without waiting, so the worker can still be inside the
    // released sink write here; `drop` leaves it holding the session lease until it exits, and
    // recovery skips a session whose lease is held.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while lease_is_held(&directory) {
        assert!(
            std::time::Instant::now() < deadline,
            "the detached worker releases the session lease"
        );
        thread::sleep(std::time::Duration::from_millis(5));
    }
    let next = PeerLog::create(&root, "002", 3, SessionOptions::default()).expect("recover");
    let found = next.recovered().expect("checkpoint loss is unclean evidence");
    assert_eq!(found.session, "001-peer3");
}

#[test]
fn per_peer_tick_and_sequence_survive_concurrent_producers() {
    let root = TempDir::new("peer-async-race");
    let options = bounds(64, 64 * 1024, 4 * 1024);
    let left = PeerLog::create(&root, "match", 1, options).expect("peer 1");
    let right = PeerLog::create(&root, "match", 2, options).expect("peer 2");
    let barrier = Arc::new(Barrier::new(4));
    let mut receipts = Vec::new();
    thread::scope(|scope| {
        for (log, tick, hash, label) in [
            (&left, 11u64, 0x11u64, "alpha"),
            (&left, 12, 0x12, "beta"),
            (&right, 21, 0x21, "gamma"),
            (&right, 22, 0x22, "delta"),
        ] {
            let barrier = Arc::clone(&barrier);
            let (tx, rx) = mpsc::channel();
            scope.spawn(move || {
                barrier.wait();
                log.line_at(tick, tracing::Level::INFO, "net", format_args!("{label}"))
                    .expect("line");
                let line = log.last_enqueue().expect("line receipt");
                log.hash_trace(label, tick, hash).expect("hash");
                let hash_enq = log.last_enqueue().expect("hash receipt");
                tx.send((line, hash_enq)).expect("receipt");
            });
            receipts.push(rx);
        }
    });
    let left_a = receipts[0].recv().expect("left a");
    let left_b = receipts[1].recv().expect("left b");
    let right_a = receipts[2].recv().expect("right a");
    let right_b = receipts[3].recv().expect("right b");
    assert_eq!(left_a.0.tick, 11);
    assert_eq!(left_b.0.tick, 12);
    assert_eq!(right_a.0.tick, 21);
    assert_eq!(right_b.0.tick, 22);
    assert_ne!(left_a.0.sequence, left_b.0.sequence);
    assert_ne!(right_a.0.sequence, right_b.0.sequence);
    assert!(left_a.1.sequence > left_a.0.sequence);
    assert!(right_a.1.sequence > right_a.0.sequence);
    // Sequences are per peer. Both sessions start at 1 for the begin line.
    assert!(left.diagnostics().next_sequence > 1);
    assert!(right.diagnostics().next_sequence > 1);

    left.finish().expect("finish left");
    right.finish().expect("finish right");
    let left_log = std::fs::read_to_string(left.directory().join("session.log")).expect("left log");
    let right_log = std::fs::read_to_string(right.directory().join("session.log")).expect("right log");
    assert!(left_log.contains("t=11 peer=1 INFO net alpha\n"), "{left_log}");
    assert!(left_log.contains("t=12 peer=1 INFO net beta\n"), "{left_log}");
    assert!(right_log.contains("t=21 peer=2 INFO net gamma\n"), "{right_log}");
    assert!(right_log.contains("t=22 peer=2 INFO net delta\n"), "{right_log}");
    let alpha = std::fs::read_to_string(left.directory().join("alpha.hash")).expect("alpha hash");
    let beta = std::fs::read_to_string(left.directory().join("beta.hash")).expect("beta hash");
    let gamma = std::fs::read_to_string(right.directory().join("gamma.hash")).expect("gamma hash");
    let delta = std::fs::read_to_string(right.directory().join("delta.hash")).expect("delta hash");
    assert_eq!(alpha, "11 0000000000000011\n");
    assert_eq!(beta, "12 0000000000000012\n");
    assert_eq!(gamma, "21 0000000000000021\n");
    assert_eq!(delta, "22 0000000000000022\n");
    let left_alpha_at = left_log.find("name=alpha").expect("alpha log");
    let left_beta_at = left_log.find("name=beta").expect("beta log");
    if left_a.1.sequence < left_b.1.sequence {
        assert!(left_alpha_at < left_beta_at, "{left_log}");
    } else {
        assert!(left_beta_at < left_alpha_at, "{left_log}");
    }
}

#[test]
fn write_failure_leaves_unclean_evidence() {
    let root = TempDir::new("peer-async-fail");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let log = PeerLog::create_with_log_sink(
        &root,
        "001",
        4,
        bounds(8, 8 * 1024, 2 * 1024),
        Box::new(FailSink {
            entered: Some(entered_tx),
            release: Some(release_rx),
            armed: false,
        }),
    )
    .expect("create");
    log.line_at(
        3,
        tracing::Level::ERROR,
        "net",
        format_args!("will fail on the worker"),
    )
    .expect("enqueue does not wait for the sink");
    entered_rx
        .recv()
        .expect("worker blocked before the failing write");
    release_tx.send(()).expect("release");
    assert!(log.flush().is_err());
    assert!(log.finish().is_err());
    assert!(!log.directory().join("clean").exists());
    let diag = log.diagnostics();
    assert!(diag.errors >= 1);
    assert!(diag.incomplete);
    assert!(!diag.complete);
    assert_eq!(diag.queued_records, 0);
    drop(log);
    let next = PeerLog::create(&root, "002", 4, SessionOptions::default()).expect("next");
    assert!(next.recovered().is_some());
}

#[test]
fn async_hash_bytes_match_the_synchronous_contract() {
    let root = TempDir::new("peer-async-hash");
    let options = bounds(32, 32 * 1024, 2 * 1024);
    let peer_a = PeerLog::create(&root, "match-001", 1, options).expect("peer a");
    let peer_b = PeerLog::create(&root, "match-001", 2, options).expect("peer b");
    for tick in 0..12 {
        peer_a.set_tick(tick);
        peer_b.set_tick(tick);
        peer_a
            .line(tracing::Level::INFO, "net", format_args!("step"))
            .expect("line a");
        peer_b
            .line(tracing::Level::INFO, "net", format_args!("step"))
            .expect("line b");
        peer_a.hash_trace("world", tick, tick * 31).expect("hash a");
        peer_b
            .hash_trace("world", tick, tick * 31 + u64::from(tick >= 7))
            .expect("hash b");
    }
    peer_a.finish().expect("finish a");
    peer_b.finish().expect("finish b");
    let left = std::fs::read_to_string(peer_a.directory().join("world.hash")).expect("left");
    let right = std::fs::read_to_string(peer_b.directory().join("world.hash")).expect("right");
    assert_eq!(left.lines().count(), 12);
    assert_eq!(right.lines().count(), 12);
    let split = left.lines().zip(right.lines()).position(|(x, y)| x != y);
    assert_eq!(split, Some(7));
    assert_eq!(left.lines().nth(7), Some("7 00000000000000d9"));
    assert_ne!(peer_a.directory(), peer_b.directory());
    let session = std::fs::read_to_string(peer_a.directory().join("session.log")).expect("session");
    assert!(session.lines().all(|line| line.starts_with("t=")), "{session}");
    assert!(session.contains("t=7 "));
    let diag = peer_a.publish_diagnostics();
    assert!(diag.complete);
    assert_eq!(diag.dropped_lines, 0);
    assert_eq!(diag.errors, 0);
    assert_eq!(diag.queued_bytes, 0);
}

#[test]
fn an_async_checkpoint_write_failure_preserves_bytes_and_refuses_clean() {
    let root = TempDir::new("peer-async-open");
    let log = PeerLog::create(&root, "001", 0, bounds(8, 8 * 1024, 2 * 1024)).expect("create");
    let existing = log.directory().join("world.hash");
    regia_test_utils::write_atomic(&existing, b"existing evidence\n").expect("plant");
    log.hash_trace("world", 1, 0).expect("enqueue open");
    assert!(log.flush().is_err());
    assert_eq!(
        std::fs::read_to_string(&existing).expect("read"),
        "existing evidence\n"
    );
    assert!(log.finish().is_err());
    assert!(!log.directory().join("clean").exists());
    assert!(log.diagnostics().incomplete);
}

/// KI-CR-001: a full async queue bounds drop/flush/finish on the queued-record counter (not a
/// clock) and drop records dropped records instead of draining the whole stalled queue.
#[test]
fn ki_cr_001_flush_bounds_on_queue_depth() {
    use std::sync::atomic::AtomicUsize;

    struct CountingStallSink {
        entered: Mutex<Option<Sender<()>>>,
        release: Mutex<Option<Receiver<()>>>,
        writes: Arc<AtomicUsize>,
        armed: AtomicBool,
    }

    impl Write for CountingStallSink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            if !self.armed.swap(true, Ordering::SeqCst) {
                if let Some(entered) = self.entered.lock().unwrap_or_else(|err| err.into_inner()).take() {
                    let _ = entered.send(());
                }
                if let Some(release) = self.release.lock().unwrap_or_else(|err| err.into_inner()).take() {
                    let _ = release.recv();
                }
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let root = TempDir::new("ki-cr-001-queue-bound");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let writes = Arc::new(AtomicUsize::new(0));
    let sink = CountingStallSink {
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
        writes: Arc::clone(&writes),
        armed: AtomicBool::new(false),
    };
    let start_cursor = regia_core::log::ring::recent(&regia_core::log::ring::LogQuery::default()).1;
    let log = PeerLog::create_with_log_sink(
        &root,
        "ki-cr-001",
        77,
        bounds(4, 64 * 1024, 4 * 1024),
        Box::new(sink),
    )
    .expect("create");
    entered_rx.recv().expect("worker entered stalled write");
    // Fill the remaining 3 queue slots (total queued_records == 4 == max_records) and overflow by 1.
    for i in 0..4 {
        log.line_at(i + 1, tracing::Level::INFO, "net", format_args!("msg-{i}"))
            .expect("enqueue or drop");
    }
    let full = log.diagnostics();
    assert_eq!(full.queued_records, 4, "queue must be full");
    assert_eq!(full.dropped_lines, 1, "5th line dropped on full queue");

    // Bound flush and finish by a queued-record counter (2 < 4 queued records): both must return
    // WouldBlock immediately without waiting on the stalled sink.
    log.set_drain_bound(2);
    assert_eq!(log.drain_bound(), 2);
    let flush_err = log
        .flush()
        .expect_err("flush must bound wait when queued records exceed drain bound");
    assert_eq!(flush_err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(writes.load(Ordering::SeqCst), 1);

    let finish_err = log
        .finish()
        .expect_err("finish must bound wait when queued records exceed drain bound");
    assert_eq!(finish_err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    assert!(log.diagnostics().incomplete);
    assert!(!log.directory().join("clean").exists());

    // Drop while the sink is STILL stalled: must return without waiting for release_tx, drop all
    // remaining queued records + the in-flight record, and publish the dropped count.
    drop(log);
    assert_eq!(
        writes.load(Ordering::SeqCst),
        1,
        "drop must not wait on or drain remaining queued records through a stalled sink"
    );
    // Now release the detached worker so it exits cleanly before process exit.
    let _ = release_tx.send(());

    let page = regia_core::log::ring::page(&regia_core::log::ring::LogQuery {
        since: Some(start_cursor),
        target: Some(regia_core::log::session::PEER_ASYNC_TARGET.into()),
        session: Some("ki-cr-001".into()),
        peer: Some(77),
        ..regia_core::log::ring::LogQuery::default()
    });
    let dropped_reported = page.records.iter().any(|rec| {
        rec.completeness
            .as_ref()
            .and_then(|c| c.dropped_lines)
            .is_some_and(|n| n >= 4)
    });
    assert!(
        dropped_reported,
        "drop must publish the dropped record count to peer_async ring: {:?}",
        page.records
    );
    assert_eq!(
        writes.load(Ordering::SeqCst),
        1,
        "detached worker must not process dropped records after unblocking"
    );

    // When queued records stay within the drain bound, flush and finish succeed normally.
    let ok_log =
        PeerLog::create(&root, "ki-cr-001-ok", 78, bounds(4, 64 * 1024, 4 * 1024)).expect("create ok log");
    ok_log.set_drain_bound(4);
    ok_log
        .line_at(1, tracing::Level::INFO, "net", format_args!("fits-bound"))
        .expect("enqueue");
    ok_log.flush().expect("flush within drain bound");
    ok_log.finish().expect("finish within drain bound");
    assert!(ok_log.directory().join("clean").exists());
}

/// Stalls its first write until released. Dropping it reports on `dropped`; the worker drops its
/// writers only after it released the session lease.
struct LeaseProbeSink {
    entered: Option<Sender<()>>,
    release: Option<Receiver<()>>,
    dropped: Sender<()>,
    writes: Arc<std::sync::atomic::AtomicUsize>,
}

impl Write for LeaseProbeSink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
            if let Some(release) = self.release.take() {
                let _ = release.recv();
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LeaseProbeSink {
    fn drop(&mut self) {
        let _ = self.dropped.send(());
    }
}

struct LeaseProbe {
    sink: LeaseProbeSink,
    entered: Receiver<()>,
    release: Sender<()>,
    dropped: Receiver<()>,
    writes: Arc<std::sync::atomic::AtomicUsize>,
}

fn lease_probe() -> LeaseProbe {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (dropped_tx, dropped_rx) = mpsc::channel();
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    LeaseProbe {
        sink: LeaseProbeSink {
            entered: Some(entered_tx),
            release: Some(release_rx),
            dropped: dropped_tx,
            writes: Arc::clone(&writes),
        },
        entered: entered_rx,
        release: release_tx,
        dropped: dropped_rx,
        writes,
    }
}

fn lease_is_held(directory: &std::path::Path) -> bool {
    let probe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(directory.join("active.lock"))
        .expect("open lease file");
    match probe.try_lock() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(err)) => panic!("lease probe failed: {err}"),
    }
}

/// KI-CR-001: with the default drain bound, `flush` and `finish` refuse a saturated queue behind a
/// stalled sink instead of waiting for it; `flush_bounded(usize::MAX)` still drains a full queue
/// once the sink moves.
#[test]
fn ki_cr_001_default_flush_refuses_a_saturated_queue_behind_a_stalled_sink() {
    let root = TempDir::new("ki-cr-001-saturated");
    let probe = lease_probe();
    let log = PeerLog::create_with_log_sink(
        &root,
        "ki-cr-001-sat",
        79,
        bounds(4, 64 * 1024, 4 * 1024),
        Box::new(probe.sink),
    )
    .expect("create");
    probe
        .entered
        .recv()
        .expect("worker entered the stalled begin-line write");
    // The begin line is in flight; three more lines fill the queue to max_records.
    for i in 0..3 {
        log.line_at(i + 1, tracing::Level::INFO, "net", format_args!("msg-{i}"))
            .expect("enqueue");
    }
    let full = log.diagnostics();
    assert_eq!(full.queued_records, 4, "queue must be saturated");
    assert_eq!(full.dropped_lines, 0);
    assert_eq!(log.drain_bound(), 3, "default bound is one below max_records");

    let flush_err = log
        .flush()
        .expect_err("default flush must not wait on a saturated queue behind a stalled sink");
    assert_eq!(flush_err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(probe.writes.load(Ordering::SeqCst), 1);
    assert!(
        !log.diagnostics().incomplete,
        "a refused flush does not mark the session"
    );

    // The sink moves: an explicit unbounded flush drains the full queue.
    probe.release.send(()).expect("release");
    log.flush_bounded(usize::MAX)
        .expect("unbounded flush drains a full healthy queue");
    let drained = log.diagnostics();
    assert_eq!(drained.queued_records, 0);
    assert_eq!(drained.written_records, 4);
    assert_eq!(probe.writes.load(Ordering::SeqCst), 4);
    log.finish().expect("finish once drained");
    assert!(log.directory().join("clean").exists());
}

/// KI-CR-001: `finish` with the default bound refuses a saturated stalled queue, marks the session
/// incomplete and does not publish `clean`.
#[test]
fn ki_cr_001_default_finish_refuses_a_saturated_queue_behind_a_stalled_sink() {
    let root = TempDir::new("ki-cr-001-saturated-finish");
    let probe = lease_probe();
    let log = PeerLog::create_with_log_sink(
        &root,
        "ki-cr-001-satf",
        80,
        bounds(2, 64 * 1024, 4 * 1024),
        Box::new(probe.sink),
    )
    .expect("create");
    probe
        .entered
        .recv()
        .expect("worker entered the stalled begin-line write");
    log.line_at(1, tracing::Level::INFO, "net", format_args!("queued"))
        .expect("enqueue");
    assert_eq!(log.diagnostics().queued_records, 2);
    assert_eq!(log.drain_bound(), 1, "default bound is one below max_records");
    let err = log
        .finish()
        .expect_err("default finish must not wait on a saturated queue behind a stalled sink");
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert!(log.diagnostics().incomplete);
    assert!(!log.directory().join("clean").exists());
    probe.release.send(()).expect("release");
}

/// KI-CR-001: dropping a log whose worker is inside a stalled write returns without waiting, and
/// the session lease (`active.lock`) stays locked until that worker has exited, so recovery cannot
/// claim a log the detached worker is still writing.
#[test]
fn ki_cr_001_drop_keeps_the_session_lease_until_a_detached_worker_exits() {
    let root = TempDir::new("ki-cr-001-lease");
    let probe = lease_probe();
    let log = PeerLog::create_with_log_sink(
        &root,
        "ki-cr-001-lease",
        81,
        bounds(8, 64 * 1024, 4 * 1024),
        Box::new(probe.sink),
    )
    .expect("create");
    probe
        .entered
        .recv()
        .expect("worker entered the stalled begin-line write");
    let directory = log.directory().to_owned();
    drop(log);
    assert!(
        lease_is_held(&directory),
        "drop released the session lease while the detached worker was still writing"
    );
    probe.release.send(()).expect("release");
    probe.dropped.recv().expect("detached worker exited");
    assert!(
        !lease_is_held(&directory),
        "the detached worker releases the lease when it exits"
    );
    assert!(!directory.join("clean").exists());
}
