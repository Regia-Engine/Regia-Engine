// SPDX-License-Identifier: MPL-2.0
//! The pending-reach expiry (ADR-11098) runs from the original ask and
//! is not extended by approval, with a 5 s default (`HubLimits::ask_timeout_ms`). An owner who
//! approves by hand (`HubClientConfig::auto_approve` is off by default) after 5 s, or a member
//! whose planned path takes longer than 5 s to settle (connectivity checks retransmit at
//! `NAT_CHECK_RTO_MS` and a punch session may run `NAT_SESSION_LIFETIME_MS`), loses a join that
//! nobody abandoned. These tests fail on the integration head and pass once a live exchange can
//! complete under the default limits.

use regia_net::lobby::LobbySpec;
use regia_net::lobby::hub::{HubEvent, HubServer, HubSettings, ReachKind, ReachOffer};
use regia_net::nat::{Candidate, CandidateKind, NAT_SESSION_LIFETIME_MS};

fn mapped_offer() -> ReachOffer {
    // `ReachOffer` is `non_exhaustive` (ADR-10378): another crate assigns its fields.
    let mut offer = ReachOffer::default();
    offer.candidates = vec![Candidate::new(
        CandidateKind::Mapped,
        "203.0.113.1:7777".parse().expect("address"),
    )];
    offer
}

/// A hub with default limits, an owner with a reach offer, and a member that asked at 0 ms.
fn asked() -> (
    HubServer,
    regia_net::lobby::MemberId,
    regia_net::lobby::MemberId,
    regia_net::lobby::LobbyId,
) {
    let mut hub = HubServer::with_secret(HubSettings::default(), [82; 32]);
    let owner = hub.connect("owner", 0).expect("owner");
    let asker = hub.connect("asker", 0).expect("asker");
    let lobby = hub.create(owner, &LobbySpec::default(), 0).expect("room");
    hub.offer_reach(owner, lobby, mapped_offer(), 0).expect("offer");
    hub.join(asker, lobby, None, 0).expect("membership");
    hub.ask_reach(asker, lobby, ReachOffer::default(), 0)
        .expect("pending ask");
    drop(hub.take_events(owner));
    drop(hub.take_events(asker));
    (hub, owner, asker, lobby)
}

/// An owner who approves by hand six seconds after the ask (both sessions alive and talking to
/// the hub the whole time) still gets a plan, and the member is not told its ask was denied.
#[test]
fn review_b_a_manual_approval_after_five_seconds_still_plans() {
    let (mut hub, owner, asker, lobby) = asked();
    for now in (1_000..=6_000).step_by(1_000) {
        hub.heartbeat(owner, now).expect("owner alive");
        hub.heartbeat(asker, now).expect("asker alive");
    }
    let plan = hub.approve(owner, lobby, asker, true, 6_000);
    let denied = hub
        .take_events(asker)
        .iter()
        .any(|e| matches!(e, HubEvent::ReachDenied { lobby: l } if *l == lobby));
    assert!(
        matches!(plan, Ok(Some(_))),
        "the owner's approval at 6 s was refused: {plan:?} (the live ask expired at 5 s)"
    );
    assert!(
        !denied,
        "the member was sent ReachDenied for an ask its owner was approving"
    );
}

/// A planned exchange whose path settles inside the punch session lifetime (here 6 s after the
/// ask, under `NAT_SESSION_LIFETIME_MS`) can report it: the owner learns the member arrived.
#[test]
fn review_b_a_planned_path_that_settles_after_five_seconds_can_report() {
    let (mut hub, owner, asker, lobby) = asked();
    hub.approve(owner, lobby, asker, true, 100)
        .expect("approved at once")
        .expect("a plan");
    drop(hub.take_events(owner));
    drop(hub.take_events(asker));
    let settled = 6_000;
    assert!(settled < NAT_SESSION_LIFETIME_MS);
    for now in (1_000..=settled).step_by(1_000) {
        hub.heartbeat(owner, now).expect("owner alive");
        hub.heartbeat(asker, now).expect("asker alive");
    }
    let done = hub.reach_done(asker, lobby, ReachKind::Mapped, 3, settled);
    let denied = hub
        .take_events(asker)
        .iter()
        .any(|e| matches!(e, HubEvent::ReachDenied { lobby: l } if *l == lobby));
    assert!(
        done.is_ok(),
        "reach_done at 6 s was refused: {done:?} (the planned exchange expired at 5 s)"
    );
    assert!(!denied, "a member mid-punch was sent ReachDenied");
}
