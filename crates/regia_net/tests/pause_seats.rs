// SPDX-License-Identifier: MPL-2.0
//! The match seats of a server-run pause (spec 124 § 2: a seat is the `MatchSeat` value, rules
//! games use `team << 8 | slot`; ADR-11890 item 4): the game installs a connection's seat before or
//! after the authority first sees it, and budgets, charges and roles land on that seat.
#![cfg(feature = "ecs")]

use regia_ecs::prelude::*;
use regia_net::pause::NetPause;
use regia_net::pause::rules::{PauseCtl, PausePolicy, PauseRight, PauseRoles};
use regia_net::testing::LoopbackHub;
use regia_net::*;

/// Team 1, slot 2.
const SEAT_A: u16 = (1 << 8) | 2;
/// Team 2, slot 1.
const SEAT_B: u16 = (2 << 8) | 1;

fn setup(world: &mut World) {
    let policy = PausePolicy {
        rights: vec![PauseRight::Role("captain".into())],
        ..PausePolicy::network_default()
    };
    if world.resource::<NetMode>().is_server() {
        world.insert_resource(NetPause::server(policy.resolve(60), policy.hash(), "seats"));
    } else {
        world.insert_resource(NetPause::client());
    }
}

fn server_pause(hub: &mut LoopbackHub) -> Mut<'_, NetPause> {
    hub.server.world.resource_mut::<NetPause>()
}

fn seat_of(hub: &LoopbackHub, peer: PeerId) -> Option<u16> {
    hub.server
        .world
        .resource::<NetPause>()
        .authority()
        .and_then(|a| a.seat_of(peer))
}

fn run_until(hub: &mut LoopbackHub, max: usize, mut done: impl FnMut(&LoopbackHub) -> bool) -> bool {
    for _ in 0..max {
        if done(hub) {
            return true;
        }
        hub.step();
    }
    done(hub)
}

fn captain(seat: u16) -> PauseRoles {
    let mut roles = PauseRoles::default();
    roles.roles.insert(seat, vec!["captain".into()]);
    roles
}

/// Client `c` presses Pause; the charge and the row land on `seat`, and no auto seat has a row.
fn pause_lands_on(hub: &mut LoopbackHub, c: usize, seat: u16) {
    // Past the policy's minimum running time (`min_running_s` 5 s = 300 ticks at 60 Hz).
    hub.run(400);
    hub.clients[c]
        .world
        .resource_mut::<NetPause>()
        .press(PauseCtl::Pause { name: "Ada".into() });
    assert!(
        run_until(hub, 200, |h| h.server.world.resource::<NetPause>().is_frozen()),
        "the captain's press pauses"
    );
    let view = hub.server.world.resource::<NetPause>().view();
    let row = view
        .rows
        .iter()
        .find(|r| r.seat == seat)
        .expect("a row for the match seat");
    assert_eq!(row.pauses, 1, "the pause is charged to the match seat");
    assert!(
        view.rows.iter().all(|r| r.seat == seat || r.pauses == 0),
        "no other seat was charged: {:?}",
        view.rows
    );
    assert!(
        run_until(hub, 200, |h| h.clients[c]
            .world
            .resource::<NetPause>()
            .view()
            .seat
            == Some(seat)),
        "the client's role summary names its match seat"
    );
}

/// A seat bound before the connection appears is the seat its first step seats it at.
#[test]
fn pause_match_seat_bound_before_the_first_step() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 31, setup);
    // The game knows the peer's match seat from its join (ids are 1, 2, ... in join order).
    server_pause(&mut hub)
        .bind_seat(PeerId(1), SEAT_A)
        .expect("a free seat binds");
    server_pause(&mut hub).set_roles(captain(SEAT_A));
    hub.add_client();
    hub.run(2);
    assert_eq!(seat_of(&hub, PeerId(1)), Some(SEAT_A));
    pause_lands_on(&mut hub, 0, SEAT_A);
}

/// A connection the authority already auto-seated moves to the match seat the game installs
/// later; a seat another connection holds is refused.
#[test]
fn pause_match_seat_rebinds_an_auto_seat() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 32, setup);
    hub.add_client();
    hub.add_client();
    hub.run(3);
    let auto = seat_of(&hub, PeerId(1)).expect("auto seated");
    assert_ne!(auto, SEAT_B);
    server_pause(&mut hub)
        .bind_seat(PeerId(1), SEAT_B)
        .expect("a free seat binds");
    server_pause(&mut hub).set_roles(captain(SEAT_B));
    hub.run(2);
    assert_eq!(seat_of(&hub, PeerId(1)), Some(SEAT_B), "rebound");
    assert_eq!(
        server_pause(&mut hub).bind_seat(PeerId(2), SEAT_B),
        Err("pause_seat_taken"),
        "a seat held by another connection is refused"
    );
    pause_lands_on(&mut hub, 0, SEAT_B);
}

/// With auto seats off, a connection is seated only once the game binds it: a press before that
/// is refused for having no seat and changes nothing.
#[test]
fn pause_match_seat_waits_for_the_game_without_auto_seats() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 33, setup);
    server_pause(&mut hub).set_auto_seat(false);
    server_pause(&mut hub).set_roles(captain(SEAT_A));
    hub.add_client();
    hub.run(200);
    assert_eq!(seat_of(&hub, PeerId(1)), None, "not seated without a binding");
    hub.clients[0]
        .world
        .resource_mut::<NetPause>()
        .press(PauseCtl::Pause { name: "Ada".into() });
    hub.run(20);
    let server = hub.server.world.resource::<NetPause>();
    assert!(!server.is_frozen(), "an unseated press pauses nothing");
    assert_eq!(server.rejects().no_seat, 1, "counted as a press without a seat");
    server_pause(&mut hub)
        .bind_seat(PeerId(1), SEAT_A)
        .expect("a free seat binds");
    hub.run(2);
    assert_eq!(seat_of(&hub, PeerId(1)), Some(SEAT_A));
    pause_lands_on(&mut hub, 0, SEAT_A);
}
