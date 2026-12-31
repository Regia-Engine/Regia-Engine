// SPDX-License-Identifier: MPL-2.0
//! `regia net telemetry-summary` (ADR-16174): the CLI wraps `regia_net::playtest::summarize_dir`
//! faithfully. The same deterministic short soak that drives the recorder's golden prints the
//! same table on stdout, JSON mode carries the summary and a folder that does not read fails with
//! its stable code.

use std::path::Path;
use std::process::{Command, Output};

use regia_net::playtest::{
    AddrHasher, ClientRecorder, ClientSample, EventKind, RelayRecorder, RelaySessionSample, RingConfig,
    ServerRecorder, summarize_dir,
};
use regia_net::quality::PeerQuality;
use regia_test_utils::temp::TempDir;

fn regia(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(args)
        .output()
        .expect("run regia")
}

fn json(out: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("one JSON object: {e}\n{stdout}"))
}

fn config(dir: &Path, run_id: u64, start: u64) -> RingConfig {
    let mut c = RingConfig::new(dir);
    c.run_id = Some(run_id);
    c.start_unix_ms = Some(start);
    c.label = "short-soak".into();
    c
}

/// The same deterministic short soak as the recorder's golden test: a server with 40 clients, a
/// relay and two clients over three minutes, with one lag spike, one loss burst, churn and a
/// desync.
fn record_short_soak(dir: &Path) {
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

#[test]
fn telemetry_summary_prints_the_summary_table_and_json() {
    let dir = TempDir::new("telemetry-summary-cli");
    record_short_soak(dir.path());
    let expected = summarize_dir(dir.path())
        .expect("summarize the short soak")
        .to_table();
    let folder = dir.path().to_str().expect("utf-8 temp path");

    let out = regia(&["net", "telemetry-summary", folder]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);

    let out = regia(&["net", "telemetry-summary", folder, "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v = json(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(
        v["summary"]["runs"].as_array().expect("runs is an array").len(),
        4
    );
    assert_eq!(
        v["summary"]["skipped"]
            .as_array()
            .expect("skipped is an array")
            .len(),
        0
    );
}

#[test]
fn telemetry_summary_refuses_a_folder_that_does_not_read() {
    let dir = TempDir::new("telemetry-summary-cli-missing");
    let missing = dir.path().join("nope");
    let out = regia(&[
        "net",
        "telemetry-summary",
        missing.to_str().expect("utf-8 temp path"),
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let v = json(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "telemetry_folder_unreadable");
}
