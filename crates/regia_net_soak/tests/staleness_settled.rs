// SPDX-License-Identifier: MPL-2.0
//! O-STALE wired (ADR-10889 (5), ADR-10948 (3)): `staleness_p99` gates by default and judges each
//! group's settled link-up samples beyond the way's floor (5 s after each connect, each at its true
//! age, the one-way latency and a queue that cross traffic keeps standing taken off: ADR-10914,
//! ADR-11011 (1)) against the unchanged limits, 8 ticks for congested clients and 4 for the rest. The join transient (the world blob's arrival after the
//! connect) is reported beside it, not judged.

use regia_net_soak::impair::Direction;
use regia_net_soak::profiles::Profile;
use regia_net_soak::report::{self, Bar, ScenarioResult};
use regia_net_soak::workload::{self, RunRecord, Scenario, ServerMode, TICK_HZ, standing_cross_queue_ms};
use regia_net_soak::{DEFAULT_SEED, GATE_SECONDS};

fn record(profile: &str, clients: usize, mode: ServerMode, seconds: u64) -> RunRecord {
    let mut p = Profile::named(profile).expect("known profile");
    p.fit_to(seconds * 1000);
    workload::run(&Scenario {
        profile: p,
        clients,
        mode,
        seed: DEFAULT_SEED,
        duration_ms: seconds * 1000,
        wire: Default::default(),
    })
    .expect("virtual-time run")
}

fn stale(r: &ScenarioResult) -> &Bar {
    r.bars
        .iter()
        .find(|b| b.id == "staleness_p99")
        .expect("staleness_p99 is reported on every run")
}

/// The gate's default list holds the bar, and a run's bar is gating.
#[test]
fn staleness_gates_by_default() {
    assert!(report::GATING_BARS.contains(&"staleness_p99"));
    let r = report::evaluate(&record("clean", 4, ServerMode::Dedicated, 15), 0);
    let b = stale(&r);
    assert!(b.gating, "{b:?}");
    assert!(b.passed && b.skipped.is_none(), "{}", b.detail);
}

/// The congested rows' link-up p99 (14 ticks at the gate seed) holds the join's queue; the settled
/// samples beyond the path stay inside 8, and the bar passes. Its limit is still 8, not moved.
#[test]
fn congested_rows_pass_on_their_settled_samples() {
    for mode in [ServerMode::Dedicated, ServerMode::Listen] {
        let r = report::evaluate(&record("congested", 8, mode, GATE_SECONDS), 0);
        let m = r.measures.as_ref().expect("v2 measures");
        for g in &m.staleness {
            println!("congested/8/{mode:?}: {g:?}");
            assert_eq!(g.limit_ticks, 8, "the congested limit is 8 ticks");
            assert!(g.settled_samples > 0 && g.joins > 0, "{g:?}");
            assert!(g.judged_p99_ticks <= g.limit_ticks, "{g:?}");
        }
        let b = stale(&r);
        assert!(b.passed && b.gating, "congested/8/{mode:?}: {}", b.detail);
    }
}

/// A high-rtt path's one-way latency is the profile: the link-up p99 counts it, the judged number
/// does not, and the bar passes at its limit of 4.
#[test]
fn a_long_path_is_reported_not_judged() {
    let r = report::evaluate(&record("high-rtt", 8, ServerMode::Dedicated, GATE_SECONDS), 0);
    let m = r.measures.as_ref().expect("v2 measures");
    let g = m.staleness.first().expect("one group");
    println!("high-rtt/8: {g:?}");
    assert_eq!(g.limit_ticks, 4);
    assert!(
        g.p99_ticks > g.limit_ticks,
        "the path shows in the link-up p99: {g:?}"
    );
    assert!(g.judged_p99_ticks <= g.limit_ticks, "{g:?}");
    assert!(stale(&r).passed, "{}", stale(&r).detail);
}

/// asym-bufferbloat's downlink queue is kept full by cross traffic alone: its standing delay is a
/// path no sender can beat (1 s: 500,000 bytes at 4 Mbit/s), and a queue cross traffic does not
/// fill stands for nothing.
#[test]
fn a_queue_cross_traffic_keeps_full_is_part_of_the_path() {
    let p = Profile::named("asym-bufferbloat").expect("profile");
    assert_eq!(standing_cross_queue_ms(&p.down), 1_000);
    assert_eq!(standing_cross_queue_ms(&p.up), 0);
    let congested = Profile::named("congested").expect("profile");
    assert_eq!(standing_cross_queue_ms(&congested.down), 0, "no cross traffic");
    let under = Direction {
        bandwidth_bps: 4_000_000,
        cross_bps: 3_000_000,
        queue_bytes: 500_000,
        ..Direction::clean()
    };
    assert_eq!(
        standing_cross_queue_ms(&under),
        0,
        "cross traffic under the bandwidth fills nothing"
    );
    let r = report::evaluate(
        &record("asym-bufferbloat", 8, ServerMode::Dedicated, GATE_SECONDS),
        0,
    );
    for g in &r.measures.as_ref().expect("v2 measures").staleness {
        println!("asym-bufferbloat/8: {g:?}");
    }
    println!("asym-bufferbloat/8: {}", stale(&r).detail);
    // ADR-11011 (1): the bar counts each settled sample at its true age (ADR-10914), so the
    // standing queue is taken off but snapshots lost to the full queue are not; the server spreads
    // a tick's datagrams on this path (ADR-12283) and the row passes
    // (`staleness_bars::asym_bufferbloat_passes_beyond_its_standing_queue`).
    let b = stale(&r);
    assert!(b.passed && b.known_blockers.is_empty(), "{}", b.detail);
}

/// The bar reads the settled samples beyond the path: a settled tail over the limit fails it,
/// whatever the link-up total says. The join transient is reported in the bar's detail and in the
/// group, and a slow join does not change the verdict (ADR-10948 (3): at O-STALE's 0.75 s it fails
/// rows on their path alone).
#[test]
fn a_settled_tail_fails_the_bar_and_the_join_is_reported() {
    let base = record("good-wifi", 4, ServerMode::Dedicated, 15);
    let r = report::evaluate(&base, 0);
    assert!(stale(&r).passed);
    let g = &r.measures.as_ref().expect("v2 measures").staleness[0];
    assert!(g.joins >= 4 && g.join_world_p99_ms > 0, "{g:?}");
    assert!(
        stale(&r).detail.contains("join world p99"),
        "{}",
        stale(&r).detail
    );

    let mut slow_settled = base.clone();
    for c in &mut slow_settled.clients {
        let n = c.staleness_judged_settled.count().max(1);
        for _ in 0..n {
            c.staleness_judged_settled.add(5);
        }
    }
    let r = report::evaluate(&slow_settled, 0);
    let b = stale(&r);
    assert!(!b.passed && b.gating, "{}", b.detail);
    assert!(
        b.detail.contains("settled staleness p99 5 ticks beyond the path"),
        "{}",
        b.detail
    );

    let mut slow_join = base;
    for c in &mut slow_join.clients {
        c.world_after_connect_ms = vec![5_000];
    }
    let r = report::evaluate(&slow_join, 0);
    assert!(stale(&r).passed, "{}", stale(&r).detail);
    assert!(
        stale(&r).detail.contains("join world p99 5000 ms"),
        "{}",
        stale(&r).detail
    );
    assert_eq!(TICK_HZ, 30, "the limits are in 30 Hz ticks");
}
