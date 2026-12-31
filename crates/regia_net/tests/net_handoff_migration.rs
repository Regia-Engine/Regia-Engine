// SPDX-License-Identifier: MPL-2.0
//! Host migration hand-off on a scripted clock through the public API only (spec 120 § 10.5,
//! ADR-8901, ADR-16149): the armed successor's lone-survivor and mass-drop takeovers, a late
//! player after a takeover, a chained migration that keeps every `PeerId`, a successor that cannot
//! bind its port, and the client's replication stream reset after it resumed to a new host.
//!
//! Runs with both default features and `--no-default-features` (`regia_net` core only).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::net::SocketAddr;

use glam::Vec3;
use regia_net::external_replication::{
    ExternalConfig, ExternalError, ExternalInterpolator, ExternalReplication, ExternalSource,
    InterpolatorConfig,
};
use regia_net::handoff::{
    HandoffAction, HandoffClient, HandoffConfig, HandoffEvent, HandoffHost, HostLink, PromotionPlan,
};
use regia_net::{FieldDef, FieldKind, FieldValue, NetTick, PeerId, ServerIdentity, SnapshotSchema};

fn addr(last: u8, port: u16) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, last], port))
}

fn identity(seed: u8) -> ServerIdentity {
    ServerIdentity::derived(&[seed; 32]).expect("key pair")
}

fn link(last_heard_ms: u64) -> HostLink {
    HostLink {
        last_heard_ms,
        ended: false,
    }
}

fn events(c: &mut HandoffClient) -> Vec<HandoffEvent> {
    std::iter::from_fn(|| c.poll_event()).collect()
}

/// Hands `host`'s rosters and grants to the clients they are for.
fn deliver(host: &mut HandoffHost, clients: &mut BTreeMap<u32, HandoffClient>) {
    for out in host.poll() {
        if let Some(c) = clients.get_mut(&out.peer.0) {
            c.on_payload(&out.bytes).expect("roster or grant");
        }
    }
}

/// A host with players `peers` at 10.0.0.(10 + id), `successors` in order, each successor
/// announcing `ports[i]` (0: its own socket), and one client state machine per player holding its
/// roster (and grant).
fn match_of(
    host: HandoffHost,
    peers: &[u32],
    successors: &[u32],
    ports: &[u16],
) -> (HandoffHost, BTreeMap<u32, HandoffClient>) {
    let mut host = host;
    let list: Vec<(PeerId, SocketAddr)> = peers
        .iter()
        .map(|i| (PeerId(*i), addr(10 + *i as u8, 5000)))
        .collect();
    host.set_peers(&list);
    host.set_successors(&successors.iter().map(|i| PeerId(*i)).collect::<Vec<_>>());
    let mut clients: BTreeMap<u32, HandoffClient> = peers
        .iter()
        .map(|i| {
            let mut c = HandoffClient::new(HandoffConfig::default()).with_identity(identity(*i as u8));
            if let Some(at) = successors.iter().position(|s| s == i) {
                c = c.with_port(ports.get(at).copied().unwrap_or(0));
            }
            c.set_peer(PeerId(*i));
            (*i, c)
        })
        .collect();
    for i in successors {
        let c = clients.get_mut(i).expect("successor is a player");
        assert!(c.set_appointed(true));
        host.on_payload(PeerId(*i), &c.poll_out().expect("announcement"))
            .expect("announce");
    }
    deliver(&mut host, &mut clients);
    (host, clients)
}

/// Two players on a listen server (the host and one client, the only successor, with a port):
/// the host goes silent, the client arms and, with nobody else to wait for, takes the match over
/// at its next poll instead of after the transport's 20 s timeout. Hearing the old host after the
/// takeover changes nothing; the old host comes back as a client on the seat kept for it.
#[test]
fn a_lone_survivor_on_a_two_player_listen_server_takes_over_at_once() {
    let host = HandoffHost::with_secret(HandoffConfig::default(), [11; 32]);
    let (host, mut clients) = match_of(host, &[1], &[1], &[7001]);
    let c = clients.get_mut(&1).expect("client");
    let Some(HandoffAction::Arm(plan)) = c.poll(1_500, link(0), true) else {
        panic!("the successor arms");
    };
    assert!(plan.adopt.is_empty(), "nobody else to hold");
    assert_eq!(plan.host_seat, PeerId(2));
    assert!(matches!(
        c.poll(1_516, link(0), true),
        Some(HandoffAction::Commit)
    ));
    assert!(c.is_host());
    assert_eq!(
        events(c),
        vec![
            HandoffEvent::HostLost { silent_ms: 1_500 },
            HandoffEvent::Armed { rank: 0 },
            HandoffEvent::Promoted {
                rank: 0,
                after_ms: 16
            },
        ]
    );
    assert!(c.status().quorum, "nobody else was expected");
    // The old host's packets arrive late: the takeover stands, and no `NoQuorum` follows.
    assert!(c.poll(2_000, link(1_900), true).is_none());
    assert!(c.poll(30_000, link(1_900), true).is_none());
    assert!(c.is_host());
    assert!(events(c).is_empty());
    // The old host is deposed (its only client is silent) and resumes to the successor with its
    // own ticket, on the seat the plan kept for it.
    assert!(host.deposed(true));
    let mut back = host.comeback(2_000).expect("a successor was announced");
    let Some(HandoffAction::Resume(target)) = back.poll(2_000, HostLink::gone(), false) else {
        panic!("the old host resumes");
    };
    assert_eq!((target.rank, target.peer), (0, PeerId(1)));
    assert_eq!(target.ticket, plan.host_ticket);
    c.peer_resumed(2_100, plan.host_seat);
    assert_eq!(
        events(c),
        vec![HandoffEvent::PeerResumed {
            peer: PeerId(2),
            after_ms: 584
        }]
    );
}

/// Five players, every other client of the host dropped with it: the armed successor waits
/// `quorum_wait_ms` (10 s) from arming, then takes the match over and says `NoQuorum` once. Until
/// then the host being heard again disarms it. A player whose own outage hid the takeover (here
/// the second successor) resumes to the promoted successor afterwards rather than promoting
/// itself, and is counted: one match, no split.
#[test]
fn an_armed_successor_takes_over_after_the_quorum_wait_when_everybody_else_dropped() {
    let armed = || {
        let host = HandoffHost::with_secret(HandoffConfig::default(), [12; 32]);
        let (_, mut clients) = match_of(host, &[1, 2, 3, 4, 5], &[1, 2], &[7001, 0]);
        let c = clients.get_mut(&1).expect("first successor");
        assert!(matches!(
            c.poll(11_500, link(10_000), true),
            Some(HandoffAction::Arm(_))
        ));
        events(c);
        clients
    };
    // The host is heard again before the wait is over, even at its last moment: disarmed.
    let mut clients = armed();
    let c = clients.get_mut(&1).expect("first successor");
    assert!(c.poll(21_499, link(10_000), true).is_none(), "still waiting");
    assert!(matches!(
        c.poll(21_500, link(21_400), true),
        Some(HandoffAction::Disarm)
    ));
    assert!(!c.is_armed() && !c.is_host());

    // Nobody comes and the host stays silent: taken over at arming + 10 s.
    let mut clients = armed();
    let c = clients.get_mut(&1).expect("first successor");
    assert!(c.poll(21_499, link(10_000), true).is_none());
    assert!(matches!(
        c.poll(21_500, link(10_000), true),
        Some(HandoffAction::Commit)
    ));
    assert!(c.is_host());
    assert_eq!(
        events(c),
        vec![
            HandoffEvent::Promoted {
                rank: 0,
                after_ms: 10_000
            },
            HandoffEvent::NoQuorum {
                resumed: 0,
                expected: 4
            },
        ]
    );
    let status = c.status();
    assert_eq!((status.role.as_str(), status.quorum), ("promoted", false));
    assert!(c.poll(40_000, link(10_000), true).is_none());
    assert!(events(c).is_empty(), "`NoQuorum` is said once");

    // The second successor's own outage hid all of this: it notices the loss late, and resumes
    // to the first successor (rank 0) instead of taking the match over itself.
    let late = clients.get_mut(&2).expect("second successor");
    assert_eq!(late.rank(), Some(1));
    let Some(HandoffAction::Resume(target)) = late.poll(23_000, link(10_000), true) else {
        panic!("a late player resumes to the promoted successor");
    };
    assert_eq!((target.rank, target.peer), (0, PeerId(1)));
    late.resumed(23_100, PeerId(2));
    assert!(!late.is_host() && !late.is_armed());
    assert_eq!(late.host_peer(), Some(PeerId(1)));
    let c = clients.get_mut(&1).expect("first successor");
    c.peer_resumed(23_100, PeerId(2));
    c.peer_resumed(23_200, PeerId(3));
    let seen = events(c);
    assert!(
        seen.contains(&HandoffEvent::Quorum { after_ms: 1_700 }),
        "{seen:?}"
    );
    assert!(c.status().quorum);
}

/// Opens the promoted successor's hand-off host from its plan, the way a game does: its epoch,
/// its own player's id, the players resumed to it (`resumed`, by id) and the next successors.
fn promoted_host(
    plan: &PromotionPlan,
    secret: u8,
    resumed: &[u32],
    successors: &[u32],
    clients: &mut BTreeMap<u32, HandoffClient>,
) -> HandoffHost {
    let mut host = HandoffHost::with_secret(HandoffConfig::default(), [secret; 32])
        .with_epoch(plan.epoch)
        .with_host_peer(plan.own_peer);
    assert_eq!(host.host_peer(), Some(plan.own_peer));
    // The session lists the host's own player too; the hand-off host leaves it out.
    let mut list: Vec<(PeerId, SocketAddr)> = resumed
        .iter()
        .map(|i| (PeerId(*i), addr(10 + *i as u8, 5000)))
        .collect();
    list.push((plan.own_peer, addr(10 + plan.own_peer.0 as u8, 5000)));
    host.set_peers(&list);
    host.set_successors(&successors.iter().map(|i| PeerId(*i)).collect::<Vec<_>>());
    for i in successors {
        let c = clients.get_mut(i).expect("successor resumed");
        assert!(c.set_appointed(true));
        host.on_payload(PeerId(*i), &c.poll_out().expect("announcement"))
            .expect("announce");
    }
    deliver(&mut host, clients);
    host
}

/// Two migrations in a row (epoch 1 to 2 to 3) keep every player's `PeerId`: the first host's
/// player gets a seat on the first promoted successor and keeps it on the second, and the first
/// promoted successor's player keeps its own id when it comes back to the second.
#[test]
fn chained_migrations_keep_every_peer_id() {
    let first = HandoffHost::with_secret(HandoffConfig::default(), [13; 32]);
    let (first, mut clients) = match_of(first, &[1, 2, 3, 4, 5], &[1, 2], &[0, 0]);

    // Epoch 1 to 2: player 1 promotes, the others resume to it, the first host comes back.
    let Some(HandoffAction::Promote(plan1)) = clients.get_mut(&1).expect("p1").poll(2_000, link(0), true)
    else {
        panic!("player 1 promotes");
    };
    assert_eq!(
        (plan1.epoch, plan1.own_peer, plan1.host_seat),
        (2, PeerId(1), PeerId(6))
    );
    for i in 2..=5 {
        let c = clients.get_mut(&i).expect("player");
        assert!(matches!(
            c.poll(2_000, link(0), true),
            Some(HandoffAction::Resume(t)) if t.peer == PeerId(1)
        ));
        c.resumed(2_100, PeerId(i));
        assert_eq!(
            c.host_peer(),
            Some(PeerId(1)),
            "player {i} knows its new host's id"
        );
    }
    let mut back = first.comeback(2_000).expect("comeback");
    let Some(HandoffAction::Resume(target)) = back.poll(2_000, HostLink::gone(), false) else {
        panic!("the first host resumes");
    };
    assert_eq!(target.ticket, plan1.host_ticket);
    back.resumed(2_100, plan1.host_seat);
    clients.insert(6, back);
    for i in 2..=6 {
        events(clients.get_mut(&i).expect("player"));
    }

    // Epoch 2 to 3: player 1's server goes silent; player 2 promotes and holds player 1 on its
    // own id, with the ticket player 1's comeback presents.
    let mut second = promoted_host(&plan1, 14, &[2, 3, 4, 5, 6], &[2, 3], &mut clients);
    assert!(second.poll().is_empty());
    for i in 2..=6 {
        let roster = clients[&i].roster().expect("epoch 2 roster");
        assert_eq!(roster.epoch, 2, "player {i}");
        assert_eq!(roster.successors[0].peer, PeerId(2));
    }
    let Some(HandoffAction::Promote(plan2)) =
        clients.get_mut(&2).expect("p2").poll(10_000, link(8_000), true)
    else {
        panic!("player 2 promotes");
    };
    assert_eq!((plan2.epoch, plan2.own_peer), (3, PeerId(2)));
    assert_eq!(plan2.host_seat, PeerId(1), "the lost host's player keeps its id");
    assert_eq!(
        plan2.adopt.iter().map(|(p, _)| p.0).collect::<Vec<_>>(),
        vec![3, 4, 5, 6],
        "every other player keeps its id, the first host's player too"
    );
    for (peer, ticket) in &plan2.adopt {
        let c = clients.get_mut(&peer.0).expect("player");
        assert_eq!(&c.roster().expect("roster").successors[0].ticket, ticket);
        assert!(matches!(
            c.poll(10_000, link(8_000), true),
            Some(HandoffAction::Resume(_))
        ));
        c.resumed(10_100, *peer);
        assert!(
            !events(c)
                .iter()
                .any(|e| matches!(e, HandoffEvent::PeerIdChanged { .. })),
            "player {} keeps its id",
            peer.0
        );
        assert_eq!(c.host_peer(), Some(PeerId(2)));
    }
    // Player 1's server is deposed and comes back as player 1.
    assert!(second.deposed(true));
    let mut back = second.comeback(10_000).expect("comeback");
    let Some(HandoffAction::Resume(target)) = back.poll(10_000, HostLink::gone(), false) else {
        panic!("player 1 resumes");
    };
    assert_eq!(target.ticket, plan2.host_ticket);
    back.resumed(10_100, plan2.host_seat);
    assert_eq!(back.peer(), Some(PeerId(1)));
    assert!(
        !events(&mut back)
            .iter()
            .any(|e| matches!(e, HandoffEvent::PeerIdChanged { .. })),
        "player 1 keeps its id"
    );
}

/// The first successor cannot bind its announced port: `promotion_failed` gives its turn up, it
/// resumes to the second successor like every other client, and the second successor takes over
/// after the first stayed silent for `takeover_ms`, holding the first successor's player too.
#[test]
fn a_successor_that_cannot_bind_hands_its_turn_to_the_next() {
    let host = HandoffHost::with_secret(HandoffConfig::default(), [15; 32]);
    let (_, mut clients) = match_of(host, &[1, 2, 3, 4], &[1, 2], &[7001, 0]);
    let first = clients.get_mut(&1).expect("first successor");
    assert_eq!(
        first.promotion_failed(1_000),
        None,
        "nothing to give up while watching"
    );
    let Some(HandoffAction::Arm(_)) = first.poll(1_500, link(0), true) else {
        panic!("the first successor arms");
    };
    events(first);
    // Binding 7001 failed.
    assert_eq!(first.promotion_failed(1_510), Some(4_510));
    assert!(!first.is_armed() && !first.is_host());
    assert_eq!(events(first), vec![HandoffEvent::SuccessorSilent { rank: 0 }]);
    let Some(HandoffAction::Resume(target)) = first.poll(1_520, link(0), true) else {
        panic!("the first successor resumes to the second");
    };
    assert_eq!((target.rank, target.peer), (1, PeerId(2)));
    let first_ticket = target.ticket;

    // The second successor tried the first, which stayed silent for 3 s, and takes over.
    let second = clients.get_mut(&2).expect("second successor");
    assert!(matches!(
        second.poll(1_500, link(0), true),
        Some(HandoffAction::Resume(t)) if t.rank == 0
    ));
    assert!(second.poll(4_499, link(0), true).is_none());
    let Some(HandoffAction::Promote(plan)) = second.poll(4_500, link(0), true) else {
        panic!("the second successor promotes");
    };
    assert_eq!((plan.rank, plan.own_peer), (1, PeerId(2)));
    let held: BTreeMap<u32, _> = plan.adopt.iter().map(|(p, t)| (p.0, *t)).collect();
    assert_eq!(held.keys().copied().collect::<Vec<_>>(), vec![1, 3, 4]);
    assert_eq!(
        held[&1], first_ticket,
        "the first successor resumes with its ticket"
    );
    assert!(events(second).contains(&HandoffEvent::SuccessorSilent { rank: 0 }));
    let first = clients.get_mut(&1).expect("first successor");
    first.resumed(4_600, PeerId(1));
    assert_eq!(first.host_peer(), Some(PeerId(2)));
}

struct One(i32);

impl ExternalSource<u32> for One {
    fn record(&self, _key: u32, out: &mut Vec<FieldValue>) {
        out.push(FieldValue::I32(self.0));
    }
}

fn i32_schema() -> SnapshotSchema {
    SnapshotSchema::new(vec![FieldDef::new("x", FieldKind::I32)]).expect("schema")
}

/// A server streaming entity 1 to client 1, with entity 2 too when `two`.
fn server(two: bool) -> ExternalReplication<u32> {
    let mut s = ExternalReplication::<u32>::new(i32_schema(), ExternalConfig::default()).expect("server");
    s.add_client(PeerId(1)).expect("add");
    s.set_viewpoints(PeerId(1), &[Vec3::ZERO]).expect("viewpoint");
    s.upsert(1, Vec3::ZERO, 0).expect("upsert");
    if two {
        s.upsert(2, Vec3::ZERO, 0).expect("upsert");
    }
    s
}

/// Streams ticks `ticks` from `server` into `interp`, acknowledging each packet, and returns the
/// last tick's packets.
fn stream(
    server: &mut ExternalReplication<u32>,
    interp: &mut ExternalInterpolator<u32>,
    ticks: std::ops::RangeInclusive<u32>,
) -> Vec<Vec<u8>> {
    let mut last = Vec::new();
    for tick in ticks {
        let mut packets = Vec::new();
        server
            .send_tick(NetTick(tick), &One(tick as i32), &mut packets)
            .expect("send");
        last.clear();
        for p in &packets {
            interp.receive(&p.bytes).expect("receive");
            server
                .ack(PeerId(1), interp.ack().expect("ack"))
                .expect("server ack");
            last.push(p.bytes.clone());
        }
    }
    last
}

/// After `reset_stream`, packets still in flight from the old host are refused (a delta, and a
/// full packet numbered past the decoder's capacity) without touching the acknowledgement or what
/// is shown; the new host's stream starts at `Seq(1)` and is acknowledged from there; an entity
/// the new host does not hold is dropped at its first complete packet.
#[test]
fn a_reset_stream_refuses_the_old_hosts_packets_and_follows_the_new_one() {
    for old_ticks in [10u32, 100] {
        let mut old = server(true);
        let mut interp = ExternalInterpolator::<u32>::new(i32_schema(), InterpolatorConfig::default());
        stream(&mut old, &mut interp, 1..=old_ticks);
        let old_seq = interp.ack().expect("ack").applied.0;
        let mut held = Vec::new();
        assert_eq!(interp.latest(1, &mut held), Some(NetTick(old_ticks)));
        // The old host's next packet (a delta against an acknowledged baseline) is still on the
        // way when the client resumes to the new host.
        let mut stale = Vec::new();
        old.send_tick(NetTick(old_ticks + 1), &One(-1), &mut stale)
            .expect("send");

        interp.reset_stream();
        assert!(interp.awaiting_stream());
        assert!(interp.ack().is_none());
        assert_eq!(interp.counters().resets, 1);
        // Still shown while the new stream has not started.
        assert_eq!(interp.keys().collect::<Vec<_>>(), vec![1, 2]);
        assert!(interp.sample(1, &mut held));
        assert_eq!(held, vec![FieldValue::I32(old_ticks as i32)]);

        for p in &stale {
            let err = interp.receive(&p.bytes).expect_err("a stale delta is refused");
            assert_eq!(err.code(), "stale_stream", "{err:?}");
        }
        // A full packet from far into the old stream (the old host re-basing its client).
        if old_ticks > 64 {
            let mut rebased = server(true);
            // Never acknowledged: every packet is full, numbered past the capacity by now.
            let mut packets = Vec::new();
            for tick in 1..=old_ticks {
                packets.clear();
                rebased
                    .send_tick(NetTick(tick), &One(-2), &mut packets)
                    .expect("send");
            }
            assert!(!packets.is_empty());
            for p in &packets {
                let err = interp
                    .receive(&p.bytes)
                    .expect_err("a stale full packet is refused");
                assert!(
                    matches!(err, ExternalError::StaleStream { seq } if seq.0 as usize > 64),
                    "{err:?}"
                );
            }
        }
        assert!(interp.awaiting_stream());
        assert!(interp.ack().is_none(), "a refused packet acknowledges nothing");
        assert!(interp.counters().stale >= 1);
        assert!(interp.sample(1, &mut held));
        assert_eq!(
            held,
            vec![FieldValue::I32(old_ticks as i32)],
            "nothing shown changed"
        );

        // The new host holds entity 1 only, and simulates on from a tick a little behind.
        let mut new = server(false);
        let resume_tick = old_ticks.saturating_sub(3).max(1);
        let mut first = Vec::new();
        new.send_tick(NetTick(resume_tick), &One(1_000), &mut first)
            .expect("send");
        let got = interp.receive(&first[0].bytes).expect("the new stream starts");
        assert_eq!(got.seq.0, 1);
        assert!(!interp.awaiting_stream());
        assert_eq!(got.removed, 1, "entity 2 is not on the new host");
        assert_eq!(interp.keys().collect::<Vec<_>>(), vec![1]);
        let ack = interp.ack().expect("ack on the new stream");
        assert_eq!((ack.baseline.0, ack.applied.0), (1, 1));
        new.ack(PeerId(1), ack).expect("ack");
        assert_eq!(interp.latest(1, &mut held), Some(NetTick(resume_tick)));
        assert_eq!(held, vec![FieldValue::I32(1_000)]);
        stream(&mut new, &mut interp, resume_tick + 1..=resume_tick + 5);
        let ack = interp.ack().expect("ack");
        assert_eq!(
            ack.applied.0, 6,
            "acknowledged on the new stream, not held at {old_seq}"
        );
        interp.advance(1.0);
        assert!(
            interp
                .playback_tick()
                .is_some_and(|t| t <= f64::from(resume_tick + 5))
        );
    }
}
