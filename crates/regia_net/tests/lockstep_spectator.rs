// SPDX-License-Identifier: MPL-2.0
//! Lockstep spectators (wire 7 N-27, ADR-11576): a spectator connection of a lockstep host gets
//! the agreed frames as `.lsreplay` Inputs records through the server's spectator hold, counted
//! in lockstep ticks, so each frame reaches it `spectator_delay_ticks` after the seats got it; it
//! holds no seat and sends no inputs. Seeded conditioner, virtual milliseconds, no wall clock.

use std::net::SocketAddr;

use regia_net::LoopbackSocket;
use regia_net::conditioner::ConditionerConfig;
use regia_net::lockstep::net::{
    LockstepCarrier, SeatPeers, host_receive, seat_receive, send_host, send_seat, send_spectators,
    spectator_receive,
};
use regia_net::lockstep::replay::LsRecord;
use regia_net::lockstep::{HostRole, LockstepConfig, LockstepHost, LockstepSeat, SeatId};
use regia_net::prelude::*;

const STEP_MS: u64 = 5;
const SEAT: SeatId = SeatId(1);
/// The spectator delay under test, lockstep ticks.
const DELAY: u16 = 20;

struct Game;
impl NetGame for Game {
    type Message = Vec<u8>;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "test.lockstep.spectator";
    const PROTOCOL_VERSION: u32 = 1;
}

/// Byte 0 marks a lockstep payload.
impl LockstepCarrier for Game {
    fn wrap(payload: Vec<u8>) -> Vec<u8> {
        let mut m = Vec::with_capacity(payload.len() + 1);
        m.push(0);
        m.extend(payload);
        m
    }
    fn unwrap(message: &Vec<u8>) -> Option<&[u8]> {
        match message.split_first() {
            Some((0, rest)) => Some(rest),
            _ => None,
        }
    }
}

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn link(seed: u64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed,
        delay_ms: 20,
        jitter_ms: 4,
        ..ConditionerConfig::default()
    }
}

fn client(net: &LoopbackNet, role: PeerRole, seed: u64) -> NetClient<Game, LoopbackSocket> {
    let mut c = NetClient::connect(
        net.bind(addr(0)).expect("bind client"),
        addr(7790),
        ClientConfig {
            name: format!("{role:?}"),
            role,
            ..ClientConfig::default()
        },
        &(),
    )
    .expect("join fits");
    c.set_conditioner(link(seed));
    c
}

#[test]
fn lockstep_spectator_gets_the_frames_delayed_and_holds_no_seat() {
    let net = LoopbackNet::new();
    let mut server = NetServer::<Game, _>::with_secret(
        net.bind(addr(7790)).expect("bind server"),
        ServerConfig {
            spectator_delay_ticks: DELAY,
            max_peers_per_ip: 0,
            ..ServerConfig::default()
        },
        [29; 32],
    );
    server.set_conditioner(link(3));
    let mut host = LockstepHost::<Game>::new(LockstepConfig::default(), HostRole::Observer);
    host.add_seat(SEAT);
    let mut seats = SeatPeers::default();
    let mut player = client(&net, PeerRole::Player, 5);
    let mut spec = client(&net, PeerRole::Spectator, 6);
    let mut seat = LockstepSeat::<Game>::new(LockstepConfig::default(), SEAT);
    let _ = seat.submit_input(&0);
    let mut built: Vec<u64> = Vec::new();
    // (frame tick, host tick when it reached the spectator)
    let mut fed: Vec<(u64, u64)> = Vec::new();
    let mut seat_frames = 0u64;
    let mut spectator_joins = 0;
    let mut now = 0;
    // 7 s at the 60 Hz default: about 420 lockstep ticks.
    while now < 7_000 {
        now += STEP_MS;
        // Host pass.
        server.receive(now);
        while let Some(event) = server.poll_event() {
            match event {
                ServerEvent::PeerJoined { peer, role, .. } => {
                    if role == PeerRole::Spectator {
                        spectator_joins += 1;
                    } else if seats.peer_of(SEAT).is_none() {
                        seats.bind(SEAT, peer);
                    }
                }
                ServerEvent::Message {
                    peer,
                    channel,
                    message,
                } => {
                    if let Some(s) = seats.seat_of(peer) {
                        let _ = host_receive(&mut host, s, channel, &message, now);
                    } else {
                        panic!("a lockstep payload from a connection without a seat: {peer}");
                    }
                }
                _ => {}
            }
        }
        // The match starts once the seat and the spectator are both in, so the spectator
        // watches from the first frame.
        if !host.started() && seats.peer_of(SEAT).is_some() && spectator_joins == 1 {
            host.start(now);
        }
        let mut frames = Vec::new();
        while let Some(frame) = host.poll_frame(now) {
            built.push(frame.tick);
            frames.push(frame);
        }
        let report = send_spectators(&mut server, &frames, host.tick()).expect("frames encode");
        assert_eq!(report.refused, 0);
        let peers = &seats;
        send_host(&mut server, &mut host, |s| peers.peer_of(s), now);
        server.flush(now);
        // Seat pass.
        player.receive(now);
        while let Some(event) = player.poll_event() {
            if let ClientEvent::Message { channel, message } = event {
                let _ = seat_receive(&mut seat, channel, &message, now);
            }
        }
        while seat.next_frame().is_some() {
            seat_frames += 1;
            let _ = seat.submit_input(&0);
        }
        send_seat(&mut player, &mut seat, now);
        player.flush(now);
        // Spectator pass: it reads the feed and tries to send inputs like any client.
        spec.receive(now);
        while let Some(event) = spec.poll_event() {
            if let ClientEvent::Message { message, .. } = event {
                let records = spectator_receive::<Game>(&message)
                    .expect("a lockstep payload")
                    .expect("a well-formed feed");
                for record in records {
                    match record {
                        LsRecord::Inputs(r) => fed.push((r.frame.tick, host.tick())),
                        other => panic!("only Inputs records are fed: {other:?}"),
                    }
                }
            }
        }
        if spec.is_connected() {
            let tick = spec.estimated_server_tick(now);
            spec.send_input(tick, 1).expect("connected");
        }
        spec.flush(now);
    }
    assert_eq!(spectator_joins, 1);
    assert!(
        seat_frames > 300 && built.len() > 300,
        "{seat_frames} {}",
        built.len()
    );
    assert!(fed.len() > 300, "{} frames fed", fed.len());
    // Every frame, in order, from the first, with no hole.
    let first = fed[0].0;
    assert_eq!(first, built[0], "the spectator was there from the start");
    for (i, (tick, _)) in fed.iter().enumerate() {
        assert_eq!(*tick, first + i as u64, "the feed is the agreed frames in order");
    }
    // None of them sooner than DELAY lockstep ticks after it was agreed.
    let min_lag = fed.iter().map(|(t, at)| at.saturating_sub(*t)).min().unwrap_or(0);
    assert!(
        min_lag >= u64::from(DELAY),
        "a frame reached the spectator {min_lag} ticks after its tick"
    );
    // And not much later: the hold is the delay, not a stall.
    let newest_fed = fed.last().map_or(0, |f| f.0);
    assert!(
        host.tick() - newest_fed <= u64::from(DELAY) + 10,
        "the feed keeps up: host {} fed {newest_fed}",
        host.tick()
    );
    assert!(spec.inputs_withheld() > 300, "{}", spec.inputs_withheld());
    assert_eq!(host.members().count(), 1, "the spectator holds no seat");
    let status = server.spectator_status();
    assert_eq!(
        (status.connected, status.delay_ticks, status.shed, status.refused),
        (1, DELAY, 0, 0)
    );
}
