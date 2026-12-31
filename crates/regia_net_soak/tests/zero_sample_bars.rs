// SPDX-License-Identifier: MPL-2.0
//! A bar that measured nothing fails and says so: a short run, too few clients or an empty record
//! must never read as a pass. Each test runs a real short scenario and, where the run cannot be
//! made short enough, empties the record's samples before judging it.

use regia_net_soak::profiles::Profile;
use regia_net_soak::report::{self, Bar, ScenarioResult};
use regia_net_soak::thin::ClientPlay;
use regia_net_soak::workload::{self, RunRecord, Scenario, ServerMode};

fn record(profile: &str, clients: usize, seconds: u64) -> RunRecord {
    let mut p = Profile::named(profile).expect("known profile");
    p.fit_to(seconds * 1000);
    workload::run(&Scenario {
        profile: p,
        clients,
        mode: ServerMode::Dedicated,
        seed: 1,
        duration_ms: seconds * 1000,
        wire: Default::default(),
    })
    .expect("run")
}

fn bar<'a>(r: &'a ScenarioResult, id: &str) -> &'a Bar {
    r.bars
        .iter()
        .find(|b| b.id == id)
        .unwrap_or_else(|| panic!("{}: no bar {id}", r.label))
}

/// Bar `id` of `r` failed and its text names what was missing.
#[track_caller]
fn fails_for_want_of_samples(r: &RunRecord, id: &str, reason: &str) {
    let res = report::evaluate(r, 0);
    let b = bar(&res, id);
    assert!(
        !b.passed && b.skipped.is_none() && b.detail.contains(reason),
        "{}: {id} passed={} ({})",
        res.label,
        b.passed,
        b.detail
    );
}

#[track_caller]
fn passes(r: &RunRecord, id: &str) {
    let res = report::evaluate(r, 0);
    let b = bar(&res, id);
    assert!(b.passed, "{}: {id} ({})", res.label, b.detail);
}

#[test]
fn hostile_bars_need_a_hostile_session() {
    // The hostile peer starts at 10 s.
    let r = record("hostile", 2, 4);
    assert!(r.hostile.as_ref().is_some_and(|h| h.sessions.is_empty()));
    for id in ["hostile_dropped", "others_unaffected", "no_hijack"] {
        fails_for_want_of_samples(&r, id, "no hostile session ran");
    }
}

#[test]
fn outage_bars_need_an_outage() {
    // Its outage starts at 60 s.
    let long = record("long-outage", 2, 10);
    fails_for_want_of_samples(&long, "interrupted_once", "no outage");
    fails_for_want_of_samples(&long, "resume_same_peer", "no involuntary rejoin");
    // Its first outage starts at 15 s.
    let flappy = record("flappy", 2, 10);
    fails_for_want_of_samples(&flappy, "interrupted_once", "no outage");
    // `good-wifi` has no outage by design: its claim is that nothing is interrupted.
    passes(&record("good-wifi", 2, 10), "interrupted_once");
}

#[test]
fn address_bars_need_an_address_move() {
    // One client is never the one of ten that moves, and the first rebinding is at 30 s.
    for (profile, clients) in [("cgnat", 1), ("nat-rebind", 1)] {
        let r = record(profile, clients, 6);
        fails_for_want_of_samples(&r, "no_hijack", "no address move");
    }
    let mut cell = record("wifi-to-cell", 2, 20);
    passes(&cell, "resume_same_peer");
    cell.server.address_moves.clear();
    cell.reconnects.clear();
    fails_for_want_of_samples(&cell, "resume_same_peer", "no address move");
}

#[test]
fn rate_and_queue_bars_need_a_judged_second_and_a_datagram() {
    // Rates are judged from 5 s after each connect.
    let congested = record("congested", 2, 5);
    fails_for_want_of_samples(&congested, "rate_vs_bottleneck", "no whole second");
    let mut bloat = record("bufferbloat", 2, 8);
    passes(&bloat, "queue_delay_p95");
    let nets = bloat
        .client_net
        .iter_mut()
        .chain(std::iter::once(&mut bloat.server_net));
    for n in nets {
        n.up_queue_delay_ms = Default::default();
        n.down_queue_delay_ms = Default::default();
    }
    fails_for_want_of_samples(&bloat, "queue_delay_p95", "no datagram");
}

#[test]
fn prediction_staleness_and_tick_bars_need_a_sample() {
    let mut wifi = record("good-wifi", 2, 8);
    passes(&wifi, "corrections");
    for c in &mut wifi.clients {
        c.corrections = 0;
        c.corrections_checked = 0;
        c.staleness_ticks_link_up = Default::default();
        c.staleness_judged_settled = Default::default();
    }
    fails_for_want_of_samples(&wifi, "corrections", "no prediction was compared");
    fails_for_want_of_samples(&wifi, "staleness_p99", "no link-up snapshot sample");

    let mut mixed = record("mixed", 2, 8);
    mixed.server.tick_us.clear();
    fails_for_want_of_samples(&mixed, "tick_p99", "no server tick was timed");
}

#[test]
fn the_ping_bar_needs_an_extreme_client() {
    // The mix gives the fifth client the extreme link.
    let r = record("rtt-extreme", 4, 4);
    fails_for_want_of_samples(&r, "never_kicked_for_ping", "no rtt-extreme client");
}

#[test]
fn a_thin_client_with_no_answered_order_misses_the_order_bar() {
    let mut play = ClientPlay {
        samples: 100,
        snapshot_age_p95_ms: 50,
        orders: 10,
        order_ack_p95_ms: 100,
        input_ticks: 100,
        input_arrived: 1.0,
        ..ClientPlay::default()
    };
    assert!(play.playable(), "{:?}", play.misses());
    play.orders = 0;
    play.order_ack_p95_ms = 0;
    assert_eq!(play.misses(), ["order_ack_p95"]);
}
