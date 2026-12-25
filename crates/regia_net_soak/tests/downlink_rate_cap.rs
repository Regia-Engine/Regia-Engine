// SPDX-License-Identifier: MPL-2.0
//! The server's send rate toward a client must stay under the client's downlink bottleneck in
//! every judged second (spec 120 § 4.2, `rate_vs_bottleneck`), with a bulk transfer beside the
//! game traffic: the gate plan's `congested+bulk` row at 8 clients on a dedicated server.

use regia_net_soak::impair::IP_UDP_OVERHEAD;
use regia_net_soak::profiles::Profile;
use regia_net_soak::report::{self, ScenarioResult};
use regia_net_soak::workload::{self, RunRecord, Scenario, ServerMode};

/// The gate plan's seed (`0x5EED0001`).
const GATE_SEED: u64 = 0x5EED_0001;

fn record(profile: &str, clients: usize, mode: ServerMode, seconds: u64, seed: u64) -> RunRecord {
    let mut p = Profile::named(profile).expect("known profile");
    p.fit_to(seconds * 1000);
    let s = Scenario {
        profile: p,
        clients,
        mode,
        seed,
        duration_ms: seconds * 1000,
        wire: Default::default(),
    };
    workload::run(&s).expect("run")
}

/// Every judged link with a second over its cap: `link: n of m s over, worst w bit/s of cap`.
fn over(r: &ScenarioResult) -> Vec<String> {
    r.measures
        .as_ref()
        .map(|m| {
            m.rates
                .iter()
                .filter(|c| c.seconds_over > 0)
                .map(|c| {
                    format!(
                        "{}: {} of {} s over (first at {:?} s), worst {} bit/s of {}",
                        c.link, c.seconds_over, c.seconds_checked, c.first_over_s, c.worst_bps, c.cap_bps
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Each client's offered downlink wire rate by second (payload plus [`IP_UDP_OVERHEAD`] per
/// datagram), bit/s.
fn down_bps(r: &RunRecord) -> Vec<Vec<u64>> {
    r.client_net
        .iter()
        .map(|n| {
            n.down_offered_per_s
                .iter()
                .enumerate()
                .map(|(s, b)| {
                    let d = n.down_offered_datagrams_per_s.get(s).copied().unwrap_or(0);
                    (b + d * IP_UDP_OVERHEAD as u64) * 8
                })
                .collect()
        })
        .collect()
}

/// The gate row `congested+bulk/8/dedicated` at the gate seed: no client's downlink may carry
/// more than its 256 kbit/s in any judged second. Without a rule for the fill (ADR-16200), 5 of 8
/// clients had one second over, in the second the bulk download starts: the bulk filled a target
/// the game had grown to without using it (ADR-16192).
#[test]
fn congested_bulk_gate_row_holds_every_downlink_second() {
    let rec = record("congested+bulk", 8, ServerMode::Dedicated, 60, GATE_SEED);
    let r = report::evaluate(&rec, 0);
    let b = r
        .bars
        .iter()
        .find(|b| b.id == "rate_vs_bottleneck")
        .expect("rate_vs_bottleneck is judged on congested");
    for line in over(&r) {
        println!("{line}");
    }
    println!("rate_vs_bottleneck: {} ({})", b.passed, b.detail);
    assert!(
        b.passed && b.skipped.is_none(),
        "{}: {} {:?}",
        r.label,
        b.detail,
        over(&r)
    );
}

/// Exploration aid (not a bar): `DOWNCAP_SEEDS=N` runs `DOWNCAP_PROFILE` (default
/// `congested+bulk`) at 8 clients on a dedicated server for 60 s over seeds `DOWNCAP_FIRST..=N`
/// (`DOWNCAP_FIRST` defaults to 1; `N = 0` runs the gate seed alone) and prints every client
/// second over 240 kbit/s with its neighbors, then the bulk completion times (bulk start to the
/// whole transfer received) over every client of every seed, the bulk chunks every client
/// received by the end of the run, and the bytes delivered to the clients and dropped on their
/// links over the whole run, `--nocapture`.
#[test]
fn downcap_sweep() {
    let Some(last) = std::env::var("DOWNCAP_SEEDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    let first = std::env::var("DOWNCAP_FIRST")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1);
    let profile = std::env::var("DOWNCAP_PROFILE").unwrap_or_else(|_| "congested+bulk".into());
    let seeds: Vec<u64> = if last == 0 {
        vec![GATE_SEED]
    } else {
        (first..=last).collect()
    };
    let (mut over_seeds, mut over_seconds, mut worst) = (0, 0u64, 0u64);
    let mut done_ms = Vec::new();
    let mut unfinished = 0usize;
    let mut chunks = 0u64;
    let (mut delivered, mut dropped) = (0u64, 0u64);
    for seed in seeds {
        let rec = record(&profile, 8, ServerMode::Dedicated, 60, seed);
        let r = report::evaluate(&rec, 0);
        let lines = over(&r);
        for n in &rec.client_net {
            delivered += n.received_bytes;
            dropped += n.drops.iter().sum::<u64>();
        }
        if let Some(start) = rec.server.bulk_start_ms {
            for c in &rec.clients {
                chunks += u64::from(c.bulk_chunks);
                match c.bulk_done_ms {
                    Some(done) => done_ms.push(done.saturating_sub(start)),
                    None => unfinished += 1,
                }
            }
        }
        if !lines.is_empty() {
            over_seeds += 1;
        }
        for c in r.measures.as_ref().map(|m| m.rates.clone()).unwrap_or_default() {
            over_seconds += c.seconds_over;
            if c.seconds_over > 0 {
                worst = worst.max(c.worst_bps);
            }
        }
        for line in &lines {
            println!("seed {seed}: {line}");
        }
        if !lines.is_empty() {
            println!("seed {seed}: bulk started at {:?} ms", rec.server.bulk_start_ms);
            for (i, secs) in down_bps(&rec).iter().enumerate() {
                for (s, bps) in secs.iter().enumerate() {
                    if *bps > 240_000 {
                        let lo = s.saturating_sub(2);
                        let hi = (s + 3).min(secs.len());
                        println!(
                            "seed {seed}: client {i} s {s}: {:?} (s {lo}..{hi})",
                            &secs[lo..hi]
                        );
                    }
                }
            }
        }
    }
    println!("{profile}/8 dedicated: {over_seeds} seeds over, {over_seconds} s over, worst {worst} bit/s");
    done_ms.sort_unstable();
    let pick = |q: f64| {
        done_ms
            .get(((done_ms.len() as f64 - 1.0) * q).round() as usize)
            .copied()
            .unwrap_or(0)
    };
    println!(
        "{profile}/8 dedicated: bulk completion over {} transfers: p50 {} ms, p95 {} ms, max {} ms, {unfinished} unfinished",
        done_ms.len(),
        pick(0.5),
        pick(0.95),
        pick(1.0)
    );
    println!("{profile}/8 dedicated: bulk chunks received: {chunks}");
    println!("{profile}/8 dedicated: bytes delivered to clients: {delivered}, datagrams dropped: {dropped}");
}
