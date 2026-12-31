// SPDX-License-Identifier: MPL-2.0
//! Recorder and summarizer tests.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::format::{self, EventKind, Record};
use super::*;
use crate::quality::PeerQuality;

fn config(dir: &std::path::Path, run_id: u64, start: u64) -> RingConfig {
    let mut c = RingConfig::new(dir);
    c.run_id = Some(run_id);
    c.start_unix_ms = Some(start);
    c.label = "short-soak".into();
    c
}

fn read_all(dir: &std::path::Path) -> Vec<Record> {
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    paths
        .iter()
        .flat_map(|p| format::decode(&std::fs::read(p).unwrap()).unwrap().records)
        .collect()
}

#[test]
fn addresses_are_hashed_with_a_secret_key() {
    let a = AddrHasher::with_secret(b"operator secret");
    let b = AddrHasher::with_secret(b"operator secret");
    let c = AddrHasher::with_secret(b"another");
    let addr: std::net::SocketAddr = "203.0.113.7:7777".parse().unwrap();
    assert_eq!(a.hash_addr(addr), b.hash_addr(addr));
    assert_ne!(a.hash_addr(addr), c.hash_addr(addr));
    assert_ne!(a.hash_addr(addr), AddrHasher::random().hash_addr(addr));
    assert_eq!(a.hash_addr_text("redacted"), 0);
    assert_eq!(a.hash_addr_text(""), 0);
    assert_ne!(a.hash_addr_text("203.0.113.7:7777"), 0);
    // The key is not in the debug text.
    assert_eq!(format!("{a:?}"), "AddrHasher(..)");
}

#[test]
fn server_rows_carry_tick_spread_and_hashed_clients_but_no_address() {
    let dir = regia_test_utils::unique_temp_dir("playtest-server");
    let hasher = AddrHasher::with_secret(b"k");
    let mut rec = ServerRecorder::with_hasher(config(&dir, 1, 1_000), hasher.clone());
    let addr = "198.51.100.23:40000";
    let client = ClientSample {
        peer: 4,
        addr: addr.into(),
        quality: PeerQuality {
            rtt_ms: 40.0,
            sent_bps: 9000,
            ..PeerQuality::default()
        },
        recv_bps: 1200,
        update_age_ms: Some(66),
        send_queue: Some(3),
    };
    assert!(!rec.record_second(0, std::slice::from_ref(&client)));
    for i in 0..60 {
        rec.record_tick(1.0 + i as f32 * 0.1, i == 59);
    }
    assert!(!rec.due(999));
    assert!(rec.due(1000));
    assert!(rec.record_second(1000, std::slice::from_ref(&client)));
    rec.record_connect(1500, 4, addr);
    rec.record_event(
        1600,
        EventKind::Mark {
            text: "é".repeat(400),
        },
    );
    let status = rec.status();
    assert_eq!(status.records, 3);
    assert_eq!(status.events, 2);
    assert!(status.error.is_none());
    drop(rec);

    let records = read_all(&dir);
    let Record::Server(row) = &records[0] else {
        panic!("{:?}", records[0]);
    };
    assert_eq!(row.t_ms, 1000);
    assert_eq!(row.ticks, 60);
    assert_eq!(row.overruns, 1);
    assert!((row.tick_ms_max - 6.9).abs() < 1e-4);
    assert!(row.tick_ms_p50 <= row.tick_ms_p95 && row.tick_ms_p95 <= row.tick_ms_max);
    let c = &row.clients[0];
    assert_eq!(
        (c.peer, c.bytes_in, c.bytes_out, c.update_age_ms, c.send_queue),
        (4, 1200, 9000, 66, 3)
    );
    assert_eq!(c.addr_hash, hasher.hash_addr_text(addr));
    assert!(matches!(
        records[1],
        Record::Event(format::EventRecord { t_ms: 1500, kind: EventKind::Connect { peer: 4, addr_hash } })
            if addr_hash == hasher.hash_addr_text(addr)
    ));
    let Record::Event(format::EventRecord {
        kind: EventKind::Mark { text },
        ..
    }) = &records[2]
    else {
        panic!("{:?}", records[2]);
    };
    assert!(text.len() <= MAX_NOTE_BYTES);
    // No byte of any file holds the address or its IP in clear.
    for entry in std::fs::read_dir(&dir).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        for needle in [addr.as_bytes(), b"198.51.100.23".as_slice()] {
            assert!(!bytes.windows(needle.len()).any(|w| w == needle));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stalled_host_writes_one_row_not_a_backlog() {
    let dir = regia_test_utils::unique_temp_dir("playtest-stall");
    let mut rec = ClientRecorder::new(config(&dir, 2, 0));
    assert!(!rec.record_second(0, None));
    assert!(rec.record_second(9_000, None));
    assert!(!rec.record_second(9_500, None));
    assert!(rec.record_second(10_000, None));
    assert_eq!(rec.status().records, 2);
    drop(rec);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn relay_rows_keep_the_busiest_sessions() {
    let dir = regia_test_utils::unique_temp_dir("playtest-relay");
    let mut rec = RelayRecorder::with_hasher(config(&dir, 3, 0), AddrHasher::with_secret(b"k"));
    let sessions: Vec<RelaySessionSample> = (0..MAX_RELAY_SESSION_ROWS as u64 + 8)
        .map(|i| RelaySessionSample {
            key: i.to_le_bytes().to_vec(),
            bytes: i * 100,
            packets: 1,
            drops: u32::from(i == 0),
        })
        .collect();
    rec.record_second(0, 0, &[], 0);
    assert!(rec.record_second(1000, 40, &sessions, 2));
    drop(rec);
    let records = read_all(&dir);
    let Record::Relay(row) = &records[0] else {
        panic!("{:?}", records[0]);
    };
    assert_eq!(row.sessions, 40);
    assert_eq!(row.drops, 3);
    assert_eq!(row.packets_forwarded, sessions.len() as u64);
    assert_eq!(row.bytes_forwarded, sessions.iter().map(|s| s.bytes).sum::<u64>());
    assert_eq!(row.top_sessions.len(), MAX_RELAY_SESSION_ROWS);
    assert_eq!(
        row.top_sessions[0].bytes,
        (MAX_RELAY_SESSION_ROWS as u64 + 7) * 100
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A deterministic short soak: a server with 40 clients, a relay and two clients over three
/// minutes, with one lag spike, one loss burst, churn and a desync.
fn record_short_soak(dir: &std::path::Path) {
    let hasher = AddrHasher::with_secret(b"soak");
    let start = 1_800_000_000_000;
    let mut server = ServerRecorder::with_hasher(config(dir, 0x5e, start), hasher.clone());
    let mut relay = RelayRecorder::with_hasher(config(dir, 0x7e, start + 500), hasher.clone());
    let mut clients: Vec<ClientRecorder> = (0..2)
        .map(|i| ClientRecorder::new(config(dir, 0xc0 + i, start + 2_000)))
        .collect();
    let mut peers: Vec<u32> = (1..=40).collect();
    for s in 0..=180u64 {
        let now = s * 1000;
        let spike = s == 75;
        let loss_burst = (130..135).contains(&s);
        for t in 0..60u64 {
            let ms = 2.0 + ((s * 60 + t) % 7) as f32 * 0.25 + if spike && t == 30 { 40.0 } else { 0.0 };
            server.record_tick(ms, ms > 16.6);
        }
        if s == 40 {
            server.record_event(
                now + 10,
                EventKind::Disconnect {
                    peer: 40,
                    reason: "timeout".into(),
                },
            );
            peers.retain(|&p| p != 40);
        }
        if s == 41 {
            server.record_event(
                now + 20,
                EventKind::Kick {
                    peer: 39,
                    reason: "kicked: afk".into(),
                },
            );
            peers.retain(|&p| p != 39);
        }
        if s == 95 {
            server.record_connect(now + 30, 41, "192.0.2.41:5000");
            peers.push(41);
        }
        if s == 150 {
            server.record_event(now + 40, EventKind::Desync { peer: 7, tick: 9000 });
            server.record_event(now + 41, EventKind::Resync { peer: 7, tick: 9001 });
        }
        let samples: Vec<ClientSample> = peers
            .iter()
            .map(|&p| ClientSample {
                peer: p,
                addr: format!("192.0.2.{p}:5000"),
                quality: PeerQuality {
                    rtt_ms: 30.0 + p as f32 + if spike { 120.0 } else { 0.0 },
                    rtt_p95_ms: 35.0 + p as f32 + if spike { 150.0 } else { 0.0 },
                    jitter_ms: 2.0,
                    loss_out: if loss_burst && p % 4 == 0 { 0.08 } else { 0.0 },
                    sent_bps: 12_000,
                    ..PeerQuality::default()
                },
                recv_bps: 2_500,
                update_age_ms: Some(50),
                send_queue: Some(u32::from(spike) * 9),
            })
            .collect();
        server.record_second(now, &samples);

        let rnow = now.saturating_sub(500);
        let sessions: Vec<RelaySessionSample> = (0..2u8)
            .map(|i| RelaySessionSample {
                key: vec![i],
                bytes: 30_000 + u64::from(i) * 1_000,
                packets: 60,
                drops: u32::from(loss_burst && i == 1) * 3,
            })
            .collect();
        relay.record_second(rnow, 2, &sessions, 0);
        if s == 1 {
            relay.record_open(rnow, &[0]);
            relay.record_open(rnow, &[1]);
        }

        let cnow = now.saturating_sub(2_000);
        for (i, c) in clients.iter_mut().enumerate() {
            for f in 0..60u64 {
                let ms = 8.0 + ((f + i as u64) % 5) as f32 * 0.5 + if spike && f == 10 { 30.0 } else { 0.0 };
                c.record_frame(ms);
            }
            if spike {
                c.record_corrections(6, 2, 4);
            } else if s % 20 == 0 {
                c.record_corrections(1, 0, 1);
            }
            let q = PeerQuality {
                rtt_ms: 40.0,
                ..PeerQuality::default()
            };
            c.record_second(cnow, Some(&q));
        }
    }
}

/// The golden: the summary table of [`record_short_soak`].
const SHORT_SOAK_TABLE: &str = include_str!("short_soak_summary.txt");

#[test]
fn the_summary_of_a_short_soak_matches_its_golden() {
    let dir = regia_test_utils::unique_temp_dir("playtest-soak");
    record_short_soak(&dir);
    let summary = summarize_dir(&dir).unwrap();
    let table = summary.to_table();
    if std::env::var_os("REGIA_PLAYTEST_PRINT").is_some() {
        println!("{table}");
    }
    assert_eq!(summary.runs.len(), 4);
    assert!(summary.skipped.is_empty());
    assert_eq!(summary.minutes.len(), 4);
    let worst_tick = &summary.worst[0];
    assert_eq!(worst_tick.metric, "tick_ms_max");
    assert_eq!(worst_tick.minutes[0].minute, 1);
    let loss = summary.worst.iter().find(|w| w.metric == "loss").unwrap();
    assert_eq!(loss.minutes[0].minute, 2);
    assert_eq!(table, SHORT_SOAK_TABLE);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_summary_reads_past_a_corrupt_file_and_a_truncated_tail() {
    let dir = regia_test_utils::unique_temp_dir("playtest-corrupt");
    record_short_soak(&dir);
    std::fs::write(dir.join("junk.rgnt"), b"not telemetry").unwrap();
    let mut server_file = None;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        if p.file_name().unwrap().to_string_lossy().starts_with("server-") {
            server_file = Some(p);
        }
    }
    let server_file = server_file.unwrap();
    let mut bytes = std::fs::read(&server_file).unwrap();
    bytes.truncate(bytes.len() - 3);
    std::fs::write(&server_file, bytes).unwrap();
    let summary = summarize_dir(&dir).unwrap();
    assert_eq!(summary.skipped.len(), 1);
    assert_eq!(summary.skipped[0].file, "junk.rgnt");
    let server = summary.runs.iter().find(|r| r.role == "server").unwrap();
    assert_eq!(server.truncated_files, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_folder_is_an_error() {
    let dir = regia_test_utils::unique_temp_dir("playtest-missing");
    std::fs::remove_dir(&dir).unwrap();
    assert!(matches!(summarize_dir(&dir), Err(SummaryError::Folder { .. })));
}

/// The recorder's cost per server tick at 40 clients, through the same `PlaytestControl` calls
/// `ServerHost` makes: one `record_tick` per tick and, once a second, the 40-client row plus two
/// events. It prints the numbers (run with `--nocapture`) and asserts only the record counts, so a
/// loaded machine cannot fail it; the release fragment and the playtest page carry the measured
/// figures.
#[test]
fn playtest_cost_at_40_clients() {
    const TICK_HZ: u64 = 60;
    const SECONDS: u64 = 120;
    let dir = regia_test_utils::unique_temp_dir("playtest-cost");
    let control = PlaytestControl::new(Role::Server);
    let samples: Vec<ClientSample> = (1..=40u32)
        .map(|p| ClientSample {
            peer: p,
            addr: format!("192.0.2.{p}:5000"),
            quality: PeerQuality {
                rtt_ms: 30.0 + p as f32,
                rtt_p95_ms: 40.0 + p as f32,
                jitter_ms: 2.0,
                loss_out: 0.01,
                sent_bps: 12_000,
                ..PeerQuality::default()
            },
            recv_bps: 2_500,
            update_age_ms: Some(50),
            send_queue: Some(2),
        })
        .collect();

    // Off: the host's per-tick check is one atomic load.
    let off = std::time::Instant::now();
    let mut on_ticks = 0u64;
    for _ in 0..SECONDS * TICK_HZ {
        if std::hint::black_box(&control).is_running() {
            on_ticks += 1;
        }
    }
    let off_ns = off.elapsed().as_nanos() as f64 / (SECONDS * TICK_HZ) as f64;
    assert_eq!(on_ticks, 0);

    control.start(config(&dir, 0xc057, 1_800_000_000_000));
    let mut worst_second_ns = 0u128;
    let on = std::time::Instant::now();
    for tick in 0..SECONDS * TICK_HZ {
        let now_ms = tick * 1000 / TICK_HZ;
        let started = std::time::Instant::now();
        if control.is_running() {
            control.with_server(now_ms, |r| r.record_tick(2.0 + (tick % 7) as f32 * 0.25, false));
            if control.with_server(now_ms, |r| r.due(now_ms)) == Some(true) {
                control.with_server(now_ms, |r| {
                    r.record_event(now_ms, EventKind::Reconnect { peer: 3 });
                    r.record_event(
                        now_ms,
                        EventKind::Disconnect {
                            peer: 4,
                            reason: "timeout".into(),
                        },
                    );
                    r.record_second(now_ms, &samples);
                });
            }
        }
        worst_second_ns = worst_second_ns.max(started.elapsed().as_nanos());
    }
    let on_ns = on.elapsed().as_nanos() as f64 / (SECONDS * TICK_HZ) as f64;
    let status = control.stop().unwrap();
    // The first call starts the row schedule without a row (its events are written), so the run
    // holds one row fewer than its seconds and two events per second.
    assert_eq!(status.events, SECONDS * 2);
    assert_eq!(status.records, (SECONDS - 1) + SECONDS * 2);
    let bytes_per_second = status.bytes / (SECONDS - 1);
    println!(
        "playtest cost at 40 clients: off {off_ns:.1} ns/tick, on {on_ns:.0} ns/tick (mean), \
         worst tick {:.3} ms (the row second), {bytes_per_second} bytes/s on disk",
        worst_second_ns as f64 / 1e6
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A damaged or crafted file holds a record time near the end of its range. The summary counts it
/// in the last minute instead of overflowing when a second run's offset is added.
#[test]
fn a_record_time_at_the_end_of_its_range_is_summarized() {
    let file = |run_id: u64, start_unix_ms: u64, t_ms: u64| {
        let mut bytes = format::encode_header(&format::FileHeader {
            role: format::Role::Server,
            run_id,
            seq: 0,
            start_unix_ms,
            label: "late".into(),
        });
        format::encode_record(
            &Record::Event(format::EventRecord {
                t_ms,
                kind: EventKind::Mark { text: "x".into() },
            }),
            &mut bytes,
        );
        bytes
    };
    let (a, b) = (file(1, 1_000, 5), file(2, 61_000, u64::MAX));
    let out = summary::summarize_bytes([("a", a.as_slice()), ("b", b.as_slice())]);
    assert_eq!(out.minutes.last().map(|m| m.minute), Some(u32::MAX));
}
