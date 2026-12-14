// SPDX-License-Identifier: MPL-2.0
//! An outage that ends inside a never-heard peer's join grace keeps its 1 s recovery
//! (ADR-13821, amending ADR-10107).
//!
//! When a peer's first input has not arrived yet, `PeerState::open_gap` starts the gap at
//! `joined_ms + INPUT_GRACE_MS`. An outage ending before that moment does not overlap the stored
//! span in `judged_input_gap`, so `open_gap` raises the never-heard start past the outage's
//! `INPUT_GRACE_MS` recovery window.

use regia_net_soak::profiles::Profile;
use regia_net_soak::report;
use regia_net_soak::workload::{self, INPUT_GRACE_MS, Knobs, Scenario, ServerMode, Silence, WEDGE_MS};

fn short(profile: &str, clients: usize, seconds: u64, seed: u64) -> Scenario {
    Scenario {
        profile: Profile::named(profile).expect("known profile"),
        clients,
        mode: ServerMode::Dedicated,
        seed,
        duration_ms: seconds * 1000,
        wire: Default::default(),
    }
}

fn silent(client: usize, from_ms: u64, until_ms: u64) -> Knobs {
    Knobs {
        silent_inputs: Some(Silence {
            client,
            from_ms,
            until_ms,
        }),
        ..Knobs::default()
    }
}

/// `Profile::client_link`'s per-client flap shift: `(index * 137) % 1_000`.
fn flap_shift(index: usize) -> u64 {
    (index as u64 * 137) % 1_000
}

fn bar<'a>(res: &'a report::ScenarioResult, id: &str) -> &'a report::Bar {
    res.bars
        .iter()
        .find(|b| b.id == id)
        .unwrap_or_else(|| panic!("bar {id}"))
}

fn no_input(res: &report::ScenarioResult, client: usize) -> Vec<&workload::Wedge> {
    res.wedges
        .iter()
        .filter(|w| w.client == client && w.kind == "server_no_input")
        .collect()
}

/// Schedules a single outage for client 1 that starts 200 ms after `joined` and ends 150 ms before
/// `joined + INPUT_GRACE_MS`, so its end sits inside the join grace while its recovery extends past
/// it.
fn outage_inside_the_join_grace(s: &mut Scenario, joined: u64) -> (u64, u64) {
    let out_start = joined + 200;
    let out_end = joined + INPUT_GRACE_MS - 150;
    let len = out_end - out_start;
    s.profile.flaps = Some((out_start - flap_shift(1), 100_000, len));
    assert_eq!(
        s.profile.client_link(1, s.duration_ms).outages[0],
        (out_start, out_end),
        "outage placement must match client 1's link"
    );
    (out_start, out_end)
}

#[test]
fn an_outage_ending_inside_the_join_grace_does_not_wedge_the_first_input() {
    let mut s = short("clean", 4, 12, 3);
    let joined = workload::run(&s).expect("probe").clients[1].connected[0].1;
    let (out_start, out_end) = outage_inside_the_join_grace(&mut s, joined);
    let until = joined + INPUT_GRACE_MS + WEDGE_MS + 400;
    let control = report::evaluate(&workload::run(&s).expect("control"), 0);
    assert!(
        bar(&control, "no_wedged_client").passed,
        "control: {}",
        bar(&control, "no_wedged_client").detail
    );
    let rec = workload::run_with(&s, &silent(1, 0, until)).expect("run");
    assert_eq!(
        rec.clients[1].connected[0].1, joined,
        "the outage starts after the join; the probe join time must hold"
    );
    let res = report::evaluate(&rec, 0);
    let b = bar(&res, "no_wedged_client");
    assert!(
        b.passed,
        "joined {joined}, outage {out_start}..{out_end} (recovery until {}), first input at {until}: {}",
        out_end + INPUT_GRACE_MS,
        b.detail
    );
}

#[test]
fn an_outage_ending_inside_the_join_grace_does_not_wedge_a_silence_closed_at_the_end() {
    let mut s = short("clean", 4, 20, 3);
    let joined = workload::run(&s).expect("probe").clients[1].connected[0].1;
    s.duration_ms = joined + INPUT_GRACE_MS + WEDGE_MS + 400;
    let (out_start, out_end) = outage_inside_the_join_grace(&mut s, joined);
    let rec = workload::run_with(&s, &silent(1, 0, u64::MAX)).expect("run");
    assert_eq!(rec.clients[1].connected[0].1, joined, "join time held");
    let res = report::evaluate(&rec, 0);
    let b = bar(&res, "no_wedged_client");
    assert!(
        b.passed,
        "joined {joined}, outage {out_start}..{out_end}, run ends at {}: {}",
        s.duration_ms, b.detail
    );
}

#[test]
fn silence_past_the_recovery_of_an_in_grace_outage_is_still_wedged() {
    let mut s = short("clean", 4, 12, 3);
    let joined = workload::run(&s).expect("probe").clients[1].connected[0].1;
    let (out_start, out_end) = outage_inside_the_join_grace(&mut s, joined);
    let recovery = out_end + INPUT_GRACE_MS;
    let until = recovery + WEDGE_MS + 600;
    let rec = workload::run_with(&s, &silent(1, 0, until)).expect("run");
    assert_eq!(rec.clients[1].connected[0].1, joined, "join time held");
    let res = report::evaluate(&rec, 0);
    let b = bar(&res, "no_wedged_client");
    assert!(
        !b.passed && b.gating,
        "joined {joined}, outage {out_start}..{out_end}, silent until {until}: {}",
        b.detail
    );
    let wedges = no_input(&res, 1);
    assert_eq!(wedges.len(), 1, "{wedges:?}");
    assert!(wedges[0].length_ms >= WEDGE_MS, "{wedges:?}");
    assert!(
        wedges[0].start_ms.abs_diff(recovery) <= 200,
        "wedge start {} must be within 200 ms of recovery {recovery}: {wedges:?}",
        wedges[0].start_ms
    );
}

#[test]
fn an_outage_ending_inside_the_join_grace_does_not_wedge_a_peer_leave() {
    let mut s = short("clean", 8, 15, 3);
    let joined = workload::run(&s).expect("probe").clients[5].connected[0].1;
    let leave = joined + INPUT_GRACE_MS + WEDGE_MS + 400;
    s.duration_ms = leave * 10 / 3;
    let out_start = joined + 200;
    let out_end = joined + INPUT_GRACE_MS - 150;
    let len = out_end - out_start;
    s.profile.flaps = Some((out_start - flap_shift(5), 100_000, len));
    assert_eq!(
        s.profile.client_link(5, s.duration_ms).outages[0],
        (out_start, out_end),
        "outage placement must match client 5's link"
    );
    let rec = workload::run_with(&s, &silent(5, 0, leave)).expect("run");
    assert_eq!(rec.clients[5].connected[0].1, joined, "join time held");
    assert!(
        rec.clients[5].connected.len() >= 2,
        "client 5 leaves and rejoins: {:?}",
        rec.clients[5].connected
    );
    let res = report::evaluate(&rec, 0);
    let b = bar(&res, "no_wedged_client");
    assert!(
        b.passed,
        "joined {joined}, outage {out_start}..{out_end}, leave at {leave}: {}",
        b.detail
    );
}
