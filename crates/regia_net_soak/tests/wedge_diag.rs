// SPDX-License-Identifier: MPL-2.0
//! Diagnostics (v07-net-listen-wedge, ADR-10364): the listen-uplink start. The committed
//! seeds test (`rate_control::listen_uplink_start_starves_nobody_and_keeps_the_uplink_over_seeds`)
//! guards the 2 s `no_wedged_client` bar; these print the margin it passes by (every client's
//! worst whole-second snapshot staleness, 30 ticks = 1 s) and assert nothing.

use regia_net_soak::profiles::Profile;
use regia_net_soak::workload::{self, Scenario, ServerMode};

fn diag(seed: u64) {
    let mut p = Profile::named("listen-uplink").expect("known profile");
    p.fit_to(20_000);
    let s = Scenario {
        profile: p,
        clients: 64,
        mode: ServerMode::Listen,
        seed,
        duration_ms: 20_000,
        wire: Default::default(),
    };
    let r = workload::run(&s).expect("run");
    let ends = r.ends.len();
    println!(
        "== seed {seed}: ends {ends} ({:?}), wedges {:?}",
        r.ends
            .iter()
            .map(|e| (e.client, e.cause.as_str()))
            .collect::<Vec<_>>(),
        regia_net_soak::report::wedges(&r)
            .into_iter()
            .map(|w| (w.client, w.kind, w.start_ms, w.length_ms))
            .collect::<Vec<_>>()
    );
    let mut worst = Vec::new();
    for c in &r.clients {
        let w = c.staleness_max_per_s.iter().copied().max().unwrap_or(0);
        worst.push((w, c.client));
    }
    worst.sort_unstable();
    worst.reverse();
    println!(
        "   worst staleness per client (ticks; 30 = 1 s): top 10 {:?}",
        &worst[..10.min(worst.len())]
    );
    for &(worst_ticks, client) in worst.iter().take(3) {
        let c = &r.clients[client];
        println!(
            "   client {client} (worst {worst_ticks}): per-second max {:?}",
            c.staleness_max_per_s
        );
    }
    let m = regia_net_soak::report::evaluate(&r, 0);
    println!(
        "   bars: {}",
        m.bars
            .iter()
            .filter(|b| b.gating)
            .map(|b| format!("{}={}", b.id, b.passed))
            .collect::<Vec<_>>()
            .join(" ")
    );
    println!(
        "   measures: min_entity_budget {:?} of {}, rates {:?}",
        m.metrics.min_entity_budget,
        m.measures.as_ref().map_or(0, |x| x.world_entities),
        m.measures
            .as_ref()
            .map(|x| x
                .rates
                .iter()
                .map(|c| format!("{}: {}/{} over", c.link, c.seconds_over, c.seconds_checked))
                .collect::<Vec<_>>())
            .unwrap_or_default()
    );
}

#[test]
fn listen_start_wedge_diag() {
    for seed in [36u64, 90, 177] {
        diag(seed);
    }
}

/// Margin sweep (ADR-10364, ADR-10614): listen-uplink/64 over a range of seeds
/// (`SWEEP_FROM..=SWEEP_TO`, default 1..=40), printing each seed's worst whole-second staleness of
/// any client and its margin under the 60-tick (2 s) wedge bar, every client over 25 ticks
/// (833 ms), and the sweep's smallest margin. Nothing is asserted (the committed guards are in
/// `rate_control.rs`). Ignored in normal runs: run with `cargo test -p regia_net_soak --test
/// wedge_diag --release -- --ignored listen_start_margin_sweep --nocapture` (and `SWEEP_FROM=41
/// SWEEP_TO=200` for the wider sweep).
#[test]
#[ignore = "diagnostic margin sweep (ADR-10364, ADR-10614): seeded 20 s runs, run explicitly"]
fn listen_start_margin_sweep() {
    let env = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let (from, to) = (env("SWEEP_FROM", 1), env("SWEEP_TO", 40));
    let mut sweep_worst: Vec<(u16, u64)> = Vec::new();
    let mut wedged_seeds = Vec::new();
    for seed in from..=to {
        let mut p = Profile::named("listen-uplink").expect("known profile");
        p.fit_to(20_000);
        let s = Scenario {
            profile: p,
            clients: 64,
            mode: ServerMode::Listen,
            seed,
            duration_ms: 20_000,
            wire: Default::default(),
        };
        let r = workload::run(&s).expect("run");
        let wedged = regia_net_soak::report::wedges(&r);
        let m = regia_net_soak::report::evaluate(&r, 0);
        let ends: u64 = m.metrics.ends_by_cause.values().sum();
        let mut over = Vec::new();
        let mut seed_worst = 0u16;
        for c in &r.clients {
            let w = c.staleness_max_per_s.iter().copied().max().unwrap_or(0);
            seed_worst = seed_worst.max(w);
            if w > 25 {
                over.push((c.client, w));
            }
        }
        sweep_worst.push((seed_worst, seed));
        if !wedged.is_empty() || ends > 0 {
            wedged_seeds.push(seed);
        }
        println!(
            "seed {seed}: worst {seed_worst} ticks, margin {} ticks; ends {ends}, wedges {:?}, p99 worst client {}, over 25 ticks: {:?}",
            60i32 - i32::from(seed_worst),
            wedged
                .iter()
                .map(|w| (w.client, w.kind.as_str(), w.start_ms, w.length_ms))
                .collect::<Vec<_>>(),
            m.metrics.worst_client_staleness_p99,
            over
        );
    }
    sweep_worst.sort_unstable();
    sweep_worst.reverse();
    println!(
        "sweep {from}..={to}: seeds with a wedge or an end {wedged_seeds:?}; smallest margin {} ticks; worst (ticks, seed), top 10: {:?}",
        60i32 - i32::from(sweep_worst.first().map_or(0, |w| w.0)),
        &sweep_worst[..10.min(sweep_worst.len())]
    );
}
