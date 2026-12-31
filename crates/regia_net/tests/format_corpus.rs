// SPDX-License-Identifier: MPL-2.0
//! `.netcapture` against the old-bytes corpus (ADR-2743, ADR-8221, ADR-8890):
//! `crates/regia_agent/tests/fixtures/format-corpus/netcapture/`. The fuzz-target registry cannot reach the
//! reader (`COVERED_ELSEWHERE`), so the four checks run here: every fixture loads at the current version, its
//! re-encoding reads back equal, a second pass changes nothing, and a copy patched to the next version is refused
//! with `capture_version`.

#[path = "../../regia_agent/tests/format_corpus_support/mod.rs"]
mod format_corpus_support;

use regia_net::capture::{CAPTURE_FORMAT_VERSION, CaptureFile, CaptureRecord, CaptureStats};

/// A small capture with every record kind, built from constants (the frozen current-version fixture).
fn example() -> CaptureFile {
    let records = vec![
        CaptureRecord::Session {
            game: "regia.corpus.netcapture".into(),
            protocol: 0x0123_4567_89ab_cdef,
        },
        CaptureRecord::Receive { at_ms: 1_000 },
        CaptureRecord::Flush { at_ms: 1_000 },
        CaptureRecord::Receive { at_ms: 1_016 },
        CaptureRecord::Deny {
            datagram: vec![3, 1, 2, 3],
        },
        CaptureRecord::Accept {
            sealed: true,
            datagram: vec![2, 9, 8, 7, 6, 5],
        },
        CaptureRecord::Packet {
            bytes: vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        },
        CaptureRecord::Input {
            tick: 42,
            bytes: vec![1, 0],
        },
        CaptureRecord::Flush { at_ms: 1_016 },
        CaptureRecord::Frame {
            at_ms: 1_032,
            digest: 0xfeed_beef_0bad_f00d,
        },
        CaptureRecord::Goodbye { reason: Some(4) },
        CaptureRecord::Ended {
            code: "server_shutdown".into(),
        },
    ];
    CaptureFile {
        label: "format corpus: every record kind".into(),
        stats: CaptureStats::default(),
        records,
    }
}

fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    CaptureFile::from_bytes(bytes)
        .map(|f| f.to_bytes())
        .map_err(|e| e.to_string())
}

#[test]
fn bless_missing_current_fixtures() {
    if !format_corpus_support::blessing() {
        return;
    }
    format_corpus_support::bless_current(
        "netcapture",
        CAPTURE_FORMAT_VERSION,
        "bin",
        &example().to_bytes(),
        "built by crates/regia_net/tests/format_corpus.rs `example()`: every record kind of format_version 1",
    );
}

#[test]
fn every_netcapture_fixture_loads_round_trips_and_refuses_the_future() {
    let problems = format_corpus_support::check_format("netcapture", CAPTURE_FORMAT_VERSION, &load);
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The example reads back equal through the reader, so the fixture the bless writes is a whole file.
#[test]
fn the_example_reads_back_equal() {
    let file = example();
    let back = CaptureFile::from_bytes(&file.to_bytes()).expect("reads");
    assert_eq!(back.label, file.label);
    assert_eq!(back.records, file.records);
}

#[test]
fn handoff_route_corpus_migrates_and_refuses_unknown_tail_versions() {
    use regia_net::handoff::migrate_handoff_route_payload;
    let indexes = format_corpus_support::load_all_indexes();
    let entries = indexes.get("handoff-route").expect("route corpus index");
    assert_eq!(entries.len(), 4);
    for entry in entries {
        let path = format_corpus_support::corpus_dir()
            .join("handoff-route")
            .join(&entry.file);
        let bytes = std::fs::read(path).expect("route fixture");
        let migrated = migrate_handoff_route_payload(&bytes).expect("migrate");
        assert_eq!(migrated, bytes, "legacy direct bytes and relay tails are stable");
        assert_eq!(
            migrate_handoff_route_payload(&migrated).expect("idempotent"),
            migrated
        );
        let mut future = bytes.clone();
        if entry.version == 1 {
            future.extend_from_slice(b"R\x03");
        } else {
            let tail = if bytes[0] == 0x48 { 35 } else { 77 };
            assert_eq!(future[tail], b'R');
            future[tail + 1] = 3;
        }
        let error = migrate_handoff_route_payload(&future).expect_err("unknown version");
        assert!(error.to_string().contains("version"));
    }
}

/// `.rgnt` (ADR-16174): one file with every record kind and every event kind, built from constants.
fn rgnt_example() -> Vec<u8> {
    use regia_net::playtest::format::{
        ClientRow, ClientSecond, EventRecord, FileHeader, RelaySecond, RelaySessionRow, ServerSecond,
        encode_header, encode_record,
    };
    use regia_net::playtest::{EventKind, Record, Role};
    let event = |t_ms, kind| Record::Event(EventRecord { t_ms, kind });
    let records = vec![
        event(
            10,
            EventKind::Connect {
                peer: 1,
                addr_hash: 0x0bad_cafe_dead_beef,
            },
        ),
        Record::Server(ServerSecond {
            t_ms: 1_000,
            ticks: 60,
            tick_ms_p50: 1.25,
            tick_ms_p95: 2.5,
            tick_ms_max: 7.75,
            overruns: 1,
            clients: vec![ClientRow {
                peer: 1,
                addr_hash: 0x0bad_cafe_dead_beef,
                rtt_ms: 42.5,
                rtt_p95_ms: 61.0,
                jitter_ms: 3.5,
                loss_out: 0.015625,
                loss_in: 0.0,
                bytes_in: 1_920,
                bytes_out: 24_576,
                update_age_ms: 48,
                queue_delay_ms: 4.0,
                send_queue: 3,
                inputs_late: 0.0625,
            }],
        }),
        Record::Relay(RelaySecond {
            t_ms: 1_000,
            sessions: 2,
            bytes_forwarded: 65_536,
            packets_forwarded: 512,
            drops: 4,
            top_sessions: vec![RelaySessionRow {
                session_hash: 0x1234_5678_9abc_def0,
                bytes: 40_000,
                packets: 300,
                drops: 4,
            }],
        }),
        Record::Client(ClientSecond {
            t_ms: 1_000,
            rtt_ms: 40.0,
            jitter_ms: 2.0,
            loss_out: 0.0,
            loss_in: 0.03125,
            corrections: 6,
            snaps: 1,
            rubber_bands: 2,
            frames: 120,
            frame_ms_p50: 8.25,
            frame_ms_p95: 11.5,
            frame_ms_max: 33.0,
        }),
        event(
            1_100,
            EventKind::Disconnect {
                peer: 1,
                reason: "timeout".into(),
            },
        ),
        event(
            1_200,
            EventKind::Kick {
                peer: 2,
                reason: "idle".into(),
            },
        ),
        event(
            1_300,
            EventKind::Migration {
                reason: "host_lost".into(),
            },
        ),
        event(1_400, EventKind::Resync { peer: 3, tick: 900 }),
        event(1_500, EventKind::Desync { peer: 3, tick: 901 }),
        event(
            1_600,
            EventKind::RelayOpen {
                session_hash: 0x1234_5678_9abc_def0,
            },
        ),
        event(
            1_700,
            EventKind::RelayClose {
                session_hash: 0x1234_5678_9abc_def0,
                reason: "idle".into(),
            },
        ),
        event(1_800, EventKind::Snap { error: 1.5 }),
        event(
            1_900,
            EventKind::Mark {
                text: "round 2".into(),
            },
        ),
        event(2_000, EventKind::Reconnect { peer: 1 }),
        event(
            2_100,
            EventKind::Refused {
                reason: "server_full".into(),
            },
        ),
    ];
    let mut bytes = encode_header(&FileHeader {
        role: Role::Server,
        run_id: 0x0123_4567_89ab_cdef,
        seq: 0,
        start_unix_ms: 1_800_000_000_000,
        label: "format corpus: every record kind".into(),
    });
    for r in &records {
        encode_record(r, &mut bytes);
    }
    bytes
}

fn rgnt_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    use regia_net::playtest::format::{decode, encode_header, encode_record};
    let file = decode(bytes).map_err(|e| e.to_string())?;
    if file.truncated {
        return Err("the file ends inside a record".into());
    }
    let mut out = encode_header(&file.header);
    for r in &file.records {
        encode_record(r, &mut out);
    }
    Ok(out)
}

#[test]
fn bless_missing_rgnt_fixtures() {
    if !format_corpus_support::blessing() {
        return;
    }
    format_corpus_support::bless_current(
        regia_net::playtest::format::FORMAT_NAME,
        u32::from(regia_net::playtest::format::FORMAT_VERSION),
        "bin",
        &rgnt_example(),
        "built by crates/regia_net/tests/format_corpus.rs `rgnt_example()`: every record and event kind of format_version 1",
    );
}

#[test]
fn every_rgnt_fixture_loads_round_trips_and_refuses_the_future() {
    let problems = format_corpus_support::check_format(
        regia_net::playtest::format::FORMAT_NAME,
        u32::from(regia_net::playtest::format::FORMAT_VERSION),
        &rgnt_load,
    );
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The example re-encodes to itself, so the fixture the bless writes is a whole file.
#[test]
fn the_rgnt_example_reads_back_equal() {
    let bytes = rgnt_example();
    assert_eq!(rgnt_load(&bytes), Ok(bytes));
}
