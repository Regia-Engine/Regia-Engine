// SPDX-License-Identifier: MPL-2.0
//! ADR-10867: the rate-control known issues as seeded virtual-time tests. KI-NT-031 (the
//! listen-uplink overshoot), KI-NT-033 (`congested` missed input beside bulk), KI-NT-035 (the
//! staleness stages of the gate rows, for the queue/path bar, O-STALE) and PO-271
//! (`rate_vs_bottleneck` on congested/8 on a listen server). KI-NT-031 and PO-271 are fixed by
//! ADR-10889; KI-NT-033 no longer reproduces.

use regia_net_soak::profiles::Profile;
use regia_net_soak::report::{self, Bar, ScenarioResult, StalenessStageGroup};
use regia_net_soak::workload::{self, STALENESS_STAGES, Scenario, ServerMode, TICK_HZ};

/// The gate plan's seed (`0x5EED0001`).
const GATE_SEED: u64 = 0x5EED_0001;

fn run(profile: &str, clients: usize, mode: ServerMode, seconds: u64, seed: u64) -> ScenarioResult {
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
    report::evaluate(&workload::run(&s).expect("run"), 0)
}

fn bar<'a>(r: &'a ScenarioResult, id: &str) -> &'a Bar {
    r.bars.iter().find(|b| b.id == id).unwrap_or_else(|| {
        panic!(
            "{}: no bar {id} in {:?}",
            r.label,
            r.bars.iter().map(|b| &b.id).collect::<Vec<_>>()
        )
    })
}

/// Every judged link of a run whose worst second went over its cap: `(link, seconds over of
/// judged, worst bit/s, cap)`.
fn over(r: &ScenarioResult) -> Vec<(String, u64, u64, u64, u64)> {
    r.measures
        .as_ref()
        .map(|m| {
            m.rates
                .iter()
                .filter(|c| c.seconds_over > 0)
                .map(|c| {
                    (
                        c.link.clone(),
                        c.seconds_over,
                        c.seconds_checked,
                        c.worst_bps,
                        c.cap_bps,
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Test 1, KI-NT-031: the listen-uplink overshoot. ADR-10097 left whole seconds over the host's
/// uplink on listen-uplink/64 at 20 s on 7 of 400 seeds; its three named seeds (30, 150, 386) no
/// longer go over, but seeds 2, 163, 246 and 257 do (one second each, 100.07 to
/// 100.34 %, found by `ki031_sweep`): an estimate set over the uplink by one burst held the
/// aggregate at 102 % of it (ADR-10889). No second of the server's uplink may be over its shaped
/// cap.
#[test]
fn listen_uplink_stays_inside_the_shaped_cap() {
    let mut failed = Vec::new();
    for seed in [30, 150, 386, 2, 163, 246, 257] {
        let r = run("listen-uplink", 64, ServerMode::Listen, 20, seed);
        let o: Vec<_> = over(&r)
            .into_iter()
            .filter(|(link, ..)| link.starts_with("server"))
            .collect();
        for (link, n, of, worst, cap) in &o {
            let first = r
                .measures
                .as_ref()
                .and_then(|m| m.rates.iter().find(|c| &c.link == link))
                .and_then(|c| c.first_over_s);
            println!(
                "seed {seed}: {link} {n} of {of} s over (first at {first:?} s), worst {worst} bit/s of {cap} ({:.2} %)",
                100.0 * *worst as f64 / *cap as f64
            );
        }
        if o.is_empty() {
            println!("seed {seed}: no second over the uplink");
        } else {
            failed.push((seed, o));
        }
    }
    assert!(
        failed.is_empty(),
        "KI-NT-031 seconds over the host's uplink: {failed:?}"
    );
}

/// The run's missed input: (ticks missed, ticks judged).
fn missed(r: &ScenarioResult) -> (u64, u64) {
    let m = r.measures.as_ref().expect("measures");
    (m.input_ticks_missed, m.input_ticks_judged)
}

/// Test 3, KI-NT-033: `congested` misses more input beside a bulk transfer than without one.
/// Same seeds (6-9, ADR-8806's), congested/8 against congested+bulk/8, 60 s: beside bulk the
/// share of client ticks without their input at the server must not be higher than idle.
#[test]
fn congested_missed_input_matches_the_idle_grade() {
    let (mut idle, mut bulk) = ((0u64, 0u64), (0u64, 0u64));
    for seed in 6..=9 {
        let a = missed(&run("congested", 8, ServerMode::Dedicated, 60, seed));
        let with_bulk = run("congested+bulk", 8, ServerMode::Dedicated, 60, seed);
        let transfer = with_bulk
            .measures
            .as_ref()
            .and_then(|m| m.rpc_with_bulk.clone())
            .expect("the +bulk run reports its transfer");
        println!(
            "seed {seed}: bulk from {} ms to {} ms, {} commands during it (p95 {} ms)",
            transfer.bulk_start_ms, transfer.bulk_end_ms, transfer.bulk_n, transfer.bulk_p95_ms
        );
        assert!(
            transfer.bulk_end_ms > transfer.bulk_start_ms && transfer.bulk_n > 0,
            "seed {seed}: the bulk transfer ran: {transfer:?}"
        );
        let b = missed(&with_bulk);
        println!(
            "seed {seed}: idle {:.3} % ({} of {}), beside bulk {:.3} % ({} of {})",
            100.0 * a.0 as f64 / a.1.max(1) as f64,
            a.0,
            a.1,
            100.0 * b.0 as f64 / b.1.max(1) as f64,
            b.0,
            b.1
        );
        idle = (idle.0 + a.0, idle.1 + a.1);
        bulk = (bulk.0 + b.0, bulk.1 + b.1);
    }
    let fi = idle.0 as f64 / idle.1.max(1) as f64;
    let fb = bulk.0 as f64 / bulk.1.max(1) as f64;
    println!(
        "seeds 6-9: idle {:.3} %, beside bulk {:.3} %",
        100.0 * fi,
        100.0 * fb
    );
    assert!(
        fb <= fi,
        "KI-NT-033: beside bulk {:.3} % of client ticks missed their input, idle {:.3} %",
        100.0 * fb,
        100.0 * fi
    );
}

fn stage_line(g: &StalenessStageGroup) -> String {
    let t = &g.tail;
    let stages = [
        t.sender_hold,
        t.queue,
        t.serialize,
        t.path,
        t.receiver_hold,
        t.wait,
        t.estimate,
    ];
    let named: Vec<String> = STALENESS_STAGES
        .iter()
        .zip(stages)
        .map(|(n, v)| format!("{n} {v:.2}"))
        .collect();
    format!(
        "limit {} p99 {} settled p99 {} over {} of {} | tail ({} samples): {}",
        g.limit_ticks,
        g.p99_ticks,
        g.settled_p99_ticks,
        g.over_limit_samples,
        g.samples,
        g.tail_samples,
        named.join(", ")
    )
}

/// Test 4, KI-NT-035 / O-STALE: the seven ADR-10145 stages of the gate rows' judged tails (the
/// mean ticks of the samples at or over each group's p99), recorded for the queue/path bars.
/// The bar stays where it is: 8 ticks for congested clients and 4 for every other group.
/// Lowering either fails here.
#[test]
fn staleness_queue_and_path_bars_are_proposed_not_moved() {
    let rows: [(&str, usize, ServerMode); 6] = [
        ("congested", 8, ServerMode::Dedicated),
        ("congested+bulk", 8, ServerMode::Dedicated),
        ("congested", 8, ServerMode::Listen),
        ("asym-bufferbloat", 8, ServerMode::Dedicated),
        ("good-wifi", 8, ServerMode::Dedicated),
        ("mixed", 32, ServerMode::Dedicated),
    ];
    for (profile, clients, mode) in rows {
        let r = run(profile, clients, mode, 60, GATE_SEED);
        let groups = &r.measures.as_ref().expect("measures").staleness_stages;
        assert!(!groups.is_empty(), "{}: no staleness stages recorded", r.label);
        for g in groups {
            println!("{} | {}", r.label, stage_line(g));
            assert!(g.samples > 0, "{}: a group without traced samples", r.label);
            assert!(
                g.limit_ticks == 4 || g.limit_ticks == 8,
                "{}: staleness_p99 limit moved to {} (it is 4, or 8 for congested clients)",
                r.label,
                g.limit_ticks
            );
        }
        let congested = groups.iter().filter(|g| g.limit_ticks == 8).count();
        if profile.starts_with("congested") {
            assert_eq!(congested, 1, "{}: the congested limit is 8 ticks", r.label);
        }
        let b = bar(&r, "staleness_p99");
        println!("{}: staleness_p99 {} ({})", r.label, b.passed, b.detail);
    }
    println!("one tick is {} ms", 1_000 / TICK_HZ);
}

/// Test 5, PO-271: congested/8 on a listen server at the gate seed. v061-net-fixes-c's strict
/// majority for `host_queue_ms` (fix B) put a client's downlink over 256 kbit/s for 2 of 54 s
/// (worst 269,776 bit/s; A/B-confirmed against the 4-witness rule). An honest even split (every
/// client at its own slow downlink) gives the host's queue signal no majority, and each peer's
/// own controller lets one second through. Fixed by ADR-10889: a listen server's peers read
/// their delay as a shared uplink's only while its aggregate holds a target. `rate_vs_bottleneck`
/// must pass.
#[test]
fn rate_vs_bottleneck_listen_names_the_po271_split() {
    let r = run("congested", 8, ServerMode::Listen, 60, GATE_SEED);
    let b = bar(&r, "rate_vs_bottleneck");
    for (link, n, of, worst, cap) in over(&r) {
        println!("{link}: {n} of {of} s over, worst {worst} bit/s of {cap}");
    }
    println!("rate_vs_bottleneck: {} ({})", b.passed, b.detail);
    assert!(
        b.passed && b.skipped.is_none(),
        "PO-271: {} {:?}",
        b.detail,
        over(&r)
    );
}

/// Both the recovery from a queued startup and a reconnect under a host share must
/// keep the client's offered wire rate below its bottleneck.
#[test]
fn startup_recovery_and_reconnection_hold_the_listen_downlink_rate() {
    for seed in [74, 75] {
        let result = run("congested", 8, ServerMode::Listen, 60, seed);
        let rate = bar(&result, "rate_vs_bottleneck");
        assert!(
            rate.skipped.is_none() && rate.passed,
            "seed {seed}: {} {:?}",
            rate.detail,
            over(&result)
        );
    }
}

/// Exploration aid for KI-NT-031 (not a bar): `KI031_SEEDS=N` runs listen-uplink/64 at 20 s over
/// seeds 1..=N and prints every seed with a second over the host's uplink, `--nocapture`.
#[test]
fn ki031_sweep() {
    let Some(seeds) = std::env::var("KI031_SEEDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    let mut over_seeds = 0;
    let mut worst = 0.0f64;
    for seed in 1..=seeds {
        let r = run("listen-uplink", 64, ServerMode::Listen, 20, seed);
        for (link, n, of, w, cap) in over(&r) {
            if link.starts_with("server") {
                let pct = 100.0 * w as f64 / cap as f64;
                worst = worst.max(pct);
                over_seeds += 1;
                println!("seed {seed}: {link} {n} of {of} s over, worst {pct:.2} %");
            }
        }
    }
    println!("listen-uplink/64 20 s seeds 1-{seeds}: {over_seeds} seeds over the uplink, worst {worst:.2} %");
}

/// Exploration aid for PO-271 (not a bar): `PO271_SEEDS=N` runs congested/8 for 60 s over seeds
/// 1..=N on a listen server (and on a dedicated one with `PO271_DEDICATED=1`) and prints each
/// seed's seconds over a client's downlink, `--nocapture`.
#[test]
fn po271_sweep() {
    let Some(seeds) = std::env::var("PO271_SEEDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    let mode = if std::env::var("PO271_DEDICATED").is_ok() {
        ServerMode::Dedicated
    } else {
        ServerMode::Listen
    };
    let first = std::env::var("PO271_FIRST")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1);
    let (mut over_seeds, mut over_seconds, mut worst) = (0, 0, 0.0f64);
    for seed in first..=seeds {
        let r = run("congested", 8, mode, 60, seed);
        let mut any = false;
        for c in r.measures.as_ref().map(|m| m.rates.clone()).unwrap_or_default() {
            if c.seconds_over > 0 && c.link.starts_with("client") {
                any = true;
                over_seconds += c.seconds_over;
                let pct = 100.0 * c.worst_bps as f64 / c.cap_bps as f64;
                worst = worst.max(pct);
                println!(
                    "seed {seed}: {} {} of {} s over, first at {:?} s, worst {pct:.2} %",
                    c.link, c.seconds_over, c.seconds_checked, c.first_over_s
                );
            }
        }
        over_seeds += usize::from(any);
    }
    println!(
        "congested/8 {mode:?} seeds {first}-{seeds}: {over_seeds} seeds over a client's downlink, {over_seconds} s, worst {worst:.2} %"
    );
}
