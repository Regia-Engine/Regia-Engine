// SPDX-License-Identifier: MPL-2.0
//! A lockstep rejoin is judged end to end: the scripted seat return proves a lockstep resume (the
//! host resumed the seat, took its payloads and saw it at the live edge), the `+rejoin` driver
//! row records what its seat's return showed, and `reconnect_within_grace` judges that record the
//! way the replication workload judges its own. Times are virtual milliseconds. No wall clock.

use regia_net_soak::lockstep::{LockstepRecord, LockstepRejoin, REJOIN_AT_MS, run_lockstep};
use regia_net_soak::lockstep_resume::scripted_lockstep_rejoin;
use regia_net_soak::profiles::Profile;
use regia_net_soak::report::{self, Bar, RECONNECT_GRACE_MS};
use regia_net_soak::workload::{Scenario, ServerMode};

const REJOIN: &str = "lockstep-mix+rejoin";
/// Virtual milliseconds of a driver run: the drop, the transport's 20 s silence timeout, the
/// return and its catch-up all fit, with the seat back at the live edge for a while.
const RUN_MS: u64 = 60_000;

fn scenario(duration_ms: u64) -> Scenario {
    Scenario {
        profile: Profile::named(REJOIN).expect(REJOIN),
        clients: 4,
        mode: ServerMode::Dedicated,
        seed: 7,
        duration_ms,
        wire: Default::default(),
    }
}

fn record_with(rejoins: Vec<LockstepRejoin>) -> LockstepRecord {
    LockstepRecord {
        rejoins,
        ..LockstepRecord::default()
    }
}

fn reconnect_bar(rejoins: Vec<LockstepRejoin>, end_ms: u64) -> Bar {
    let result = report::evaluate_lockstep(&scenario(end_ms), &record_with(rejoins), 0, 0);
    result
        .bars
        .into_iter()
        .find(|b| b.id == "reconnect_within_grace")
        .expect("reconnect_within_grace")
}

/// A rejoin that connected in time and, being a lockstep seat, resumed and caught up.
fn returned() -> LockstepRejoin {
    LockstepRejoin {
        seat: 1,
        kind: "scripted".into(),
        start_ms: 1_000,
        link_up_ms: 1_000,
        connected_ms: Some(1_200),
        resumed_ms: Some(1_150),
        caught_up_ms: Some(1_900),
    }
}

/// A rejoin that starts at `link_up_ms` and has not connected.
fn still_out(link_up_ms: u64) -> LockstepRejoin {
    LockstepRejoin {
        seat: 1,
        kind: "scripted".into(),
        start_ms: link_up_ms,
        link_up_ms,
        connected_ms: None,
        resumed_ms: None,
        caught_up_ms: None,
    }
}

/// The scripted return is a lockstep resume: the peer that held the seat is the one that came
/// back and holds it again, the host resumed the seat, accepted its payloads after the return
/// and saw it at the live edge. The bar is judged on that record.
#[test]
fn a_scripted_lockstep_rejoin_proves_a_lockstep_resume() {
    let run = scripted_lockstep_rejoin().expect("the scripted rejoin runs");
    let (rejoin, proof) = (run.rejoin, run.proof);
    let connected = rejoin.connected_ms.expect("the seat connected again");
    let took = connected.saturating_sub(rejoin.link_up_ms);
    assert!(
        took <= RECONNECT_GRACE_MS,
        "connected {took} ms after the link was up (grace {RECONNECT_GRACE_MS})"
    );
    assert!(rejoin.link_up_ms >= rejoin.start_ms);
    // The same `PeerId` before the drop, on `PeerResumed`, and bound to the seat afterwards.
    assert_eq!(proof.peer_before, proof.peer_resumed, "{proof:?}");
    assert_eq!(proof.peer_before, proof.peer_after, "{proof:?}");
    assert!(proof.resumed_ms >= rejoin.start_ms, "{proof:?}");
    assert!(
        proof.accepted_after_return > 0,
        "the host accepted no payload from the returning seat: {proof:?}"
    );
    assert!(proof.caught_up_ms > connected, "{proof:?}");
    assert_eq!(
        (rejoin.resumed_ms, rejoin.caught_up_ms),
        (Some(proof.resumed_ms), Some(proof.caught_up_ms))
    );
    let bar = reconnect_bar(vec![rejoin], 60_000);
    assert!(bar.skipped.is_none(), "the bar is judged: {}", bar.detail);
    assert!(bar.passed, "{}", bar.detail);
    assert!(
        !bar.detail.contains("never rejoins"),
        "the bar applied to the rejoin: {}",
        bar.detail
    );
}

/// The `+rejoin` driver row: one seat is dropped, comes back on its ticket, is resumed and
/// catches up, and the run's record says so. The run's bars pass on it.
#[test]
fn the_rejoin_driver_row_records_what_the_seats_return_showed() {
    let profile = Profile::named(REJOIN).expect(REJOIN);
    assert!(profile.is_lockstep() && profile.lockstep_rejoin());
    for mode in [ServerMode::Dedicated, ServerMode::Listen] {
        let s = Scenario {
            profile: profile.clone(),
            clients: 4,
            mode,
            seed: 7,
            duration_ms: RUN_MS,
            wire: Default::default(),
        };
        // The plan's own path from the profile to the lockstep match.
        let lock = regia_net_soak::lockstep_scenario(&s).expect("a lockstep run");
        assert!(lock.rejoin, "the profile turns the script on");
        assert_eq!(
            lock.rejoin_seat().map(|s| s.0),
            Some(3),
            "the last seat is dropped"
        );
        let rec = run_lockstep(&lock).expect("the rejoin run");
        let [rejoin] = rec.rejoins.as_slice() else {
            panic!("one rejoin record: {:?}", rec.rejoins)
        };
        let started = rec.started_ms.expect("the frame clock started");
        assert_eq!(rejoin.seat, 3);
        assert_eq!(rejoin.kind, "scripted");
        assert!(
            rejoin.start_ms >= started + REJOIN_AT_MS,
            "dropped at {} and returned at {} (start {})",
            started + REJOIN_AT_MS,
            rejoin.start_ms,
            started
        );
        let connected = rejoin.connected_ms.expect("the seat connected again");
        let resumed = rejoin.resumed_ms.expect("the host resumed the seat");
        let caught_up = rejoin.caught_up_ms.expect("the seat stepped to the live edge");
        assert!(rejoin.link_up_ms >= rejoin.start_ms);
        assert!(resumed >= rejoin.start_ms && resumed <= connected, "{rejoin:?}");
        assert!(caught_up > connected && caught_up < RUN_MS, "{rejoin:?}");
        // The seat kept its seat: nothing was removed for divergence, it stepped in order to the
        // end and is a member that is not catching up, and every simulation agrees.
        assert!(rec.removed.is_empty(), "{:?}", rec.removed);
        assert!(rec.verdicts.is_empty(), "{:?}", rec.verdicts);
        assert!(
            !rec.lagging.is_empty() && rec.lagging.iter().all(|seat| *seat == 3),
            "seat 3 fell a frame log behind while it was out: {:?}",
            rec.lagging
        );
        assert!(rec.in_step, "every simulation agrees at the end");
        for seat in &rec.seats {
            assert!(seat.ended.is_none(), "seat {} lost its connection", seat.seat);
            assert!(seat.in_order, "seat {} stepped out of order", seat.seat);
            assert!(seat.status.member, "seat {} kept its seat", seat.seat);
            assert!(
                !seat.status.catching_up,
                "seat {} is still catching up",
                seat.seat
            );
            assert!(
                seat.frames_stepped + 30 >= rec.frames_built,
                "seat {} is {} frames behind",
                seat.seat,
                rec.frames_built - seat.frames_stepped
            );
        }
        let seat3 = rec.seats.iter().find(|s| s.seat == 3).expect("seat 3");
        assert!(seat3.catchups > 0, "the returning seat took a catch-up");
        assert!(
            seat3.connected_ms.expect("seat 3's first connect") < rejoin.start_ms,
            "the record keeps the seat's first connect"
        );

        let res = report::evaluate_lockstep(&s, &rec, 0, 0);
        for id in [
            "reconnect_within_grace",
            "no_wedged_client",
            "involuntary_disconnects",
            "desync_zero",
        ] {
            let b = res
                .bars
                .iter()
                .find(|b| b.id == id)
                .unwrap_or_else(|| panic!("bar {id}"));
            assert!(b.skipped.is_none() && b.passed, "{id}: {}", b.detail);
        }
        assert!(res.passed, "{:?}", res.bars);
        assert_eq!((res.metrics.reconnects, res.metrics.reconnects_ok), (1, 1));
        assert_eq!(res.reconnects.len(), 1, "{:?}", res.reconnects);
        assert_eq!(res.reconnects[0].client, 3);
        let md = report::SoakReport::new("custom", "", vec![res]).summary_md();
        assert!(
            md.contains("| 1 (") && !md.contains("| 4/4 | 0 | - |"),
            "the summary row carries the rejoin: {md}"
        );
    }
}

/// A recorded rejoin that connects after the grace fails the same bar.
#[test]
fn a_rejoin_past_the_grace_fails_reconnect_within_grace() {
    let late = LockstepRejoin {
        connected_ms: Some(1_000 + RECONNECT_GRACE_MS + 1),
        resumed_ms: Some(1_000 + RECONNECT_GRACE_MS + 2),
        caught_up_ms: Some(1_000 + RECONNECT_GRACE_MS + 3),
        ..still_out(1_000)
    };
    let bar = reconnect_bar(vec![late], 60_000);
    assert!(bar.skipped.is_none(), "{}", bar.detail);
    assert!(!bar.passed, "a late rejoin fails the bar: {}", bar.detail);
    assert!(bar.detail.contains("took"), "{}", bar.detail);
}

/// A rejoin that connected but whose seat the host did not resume is not a return.
#[test]
fn a_rejoin_whose_seat_was_not_resumed_fails_reconnect_within_grace() {
    let mut not_resumed = returned();
    not_resumed.resumed_ms = None;
    let bar = reconnect_bar(vec![not_resumed], 60_000);
    assert!(bar.skipped.is_none(), "{}", bar.detail);
    assert!(!bar.passed, "{}", bar.detail);
    assert!(bar.detail.contains("did not resume the seat"), "{}", bar.detail);
}

/// A rejoin that connected and resumed but never stepped to the live edge is not a return.
#[test]
fn a_rejoin_whose_seat_never_catches_up_fails_reconnect_within_grace() {
    let mut stuck = returned();
    stuck.caught_up_ms = None;
    let bar = reconnect_bar(vec![stuck], 60_000);
    assert!(bar.skipped.is_none(), "{}", bar.detail);
    assert!(!bar.passed, "{}", bar.detail);
    assert!(
        bar.detail.contains("never stepped to the live edge"),
        "{}",
        bar.detail
    );
}

/// A recorded rejoin that never connects fails the same bar once its grace has passed by the end
/// of the run: at the end exactly, and after it.
#[test]
fn a_rejoin_that_never_connects_fails_reconnect_within_grace() {
    let end = 60_000;
    for link_up in [end - RECONNECT_GRACE_MS, 1_000] {
        let bar = reconnect_bar(vec![still_out(link_up)], end);
        assert!(bar.skipped.is_none(), "{}", bar.detail);
        assert!(!bar.passed, "link up at {link_up}: {}", bar.detail);
        assert!(bar.detail.contains("never connected"), "{}", bar.detail);
    }
}

/// A seat still inside its reconnect grace when the run ends has not failed it: the bar does not
/// judge a rejoin whose grace is still running at the end, the way the replication workload's
/// does not.
#[test]
fn a_rejoin_still_inside_its_grace_at_the_end_is_not_judged() {
    let end = 60_000;
    for link_up in [end - RECONNECT_GRACE_MS + 1, end - 1, end] {
        let bar = reconnect_bar(vec![still_out(link_up)], end);
        assert!(bar.skipped.is_none(), "{}", bar.detail);
        assert!(bar.passed, "link up at {link_up}: {}", bar.detail);
        assert!(
            !bar.detail.contains("never connected"),
            "link up at {link_up}: {}",
            bar.detail
        );
    }
}

/// A lockstep record with no rejoins keeps the not-applicable detail.
#[test]
fn an_empty_rejoin_list_stays_not_applicable() {
    let bar = reconnect_bar(Vec::new(), 60_000);
    assert!(bar.passed, "{}", bar.detail);
    assert!(
        bar.detail.contains("never rejoins"),
        "an empty rejoin list is not a judged rejoin: {}",
        bar.detail
    );
}
