// SPDX-License-Identifier: MPL-2.0
//! Spectator connections (wire 7 N-27, ADR-11576) over the in-memory loopback network: a
//! spectator gets no seat, a delayed feed and its own cap. Time is a step counter (10 ms per
//! step, one server tick per step at 100 Hz); the links run a seeded conditioner; nothing sleeps.

mod common;

use std::net::SocketAddr;

use common::{Duel, DuelMsg, Move, Team};
use regia_net::LoopbackSocket;
use regia_net::handshake::ConnectionClass;
use regia_net::prelude::*;
use regia_net::spectator::SPECTATOR_FULL_DETAIL;
use regia_net::{LinkConfig, SendError};

type Server = NetServer<Duel, LoopbackSocket>;
type Client = NetClient<Duel, LoopbackSocket>;

const STEP_MS: u64 = 10;
/// The spectator delay under test, server ticks (300 ms at 100 Hz).
const DELAY: u16 = 30;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn home(seed: u64) -> ConditionerConfig {
    ConditionerConfig {
        seed,
        ..ConditionerConfig::from_profile("home").expect("profile")
    }
}

fn server(net: &LoopbackNet, config: ServerConfig) -> Server {
    NetServer::with_secret(net.bind(addr(7777)).expect("bind server"), config, [7; 32])
}

fn client(net: &LoopbackNet, name: &str, role: PeerRole, seed: u64) -> Client {
    let config = ClientConfig {
        name: name.into(),
        role,
        conditioner: home(seed),
        ..ClientConfig::default()
    };
    NetClient::connect(
        net.bind(addr(0)).expect("bind client"),
        addr(7777),
        config,
        &Team(0),
    )
    .expect("join fits")
}

fn step(server: &mut Server, clients: &mut [&mut Client], now: u64) {
    for c in clients.iter_mut() {
        c.update(now);
    }
    server.update(now);
}

fn run(server: &mut Server, clients: &mut [&mut Client], from: u64, max_steps: u64) -> u64 {
    let mut now = from;
    for _ in 0..max_steps {
        if clients
            .iter()
            .all(|c| !matches!(c.state(), ClientState::Connecting))
        {
            return now;
        }
        now += STEP_MS;
        step(server, clients, now);
    }
    now
}

/// [`run`] with the match ticking (one tick per step, 100 Hz), as a live server's clock does: at
/// least `min_steps`, then until no client is connecting, at most `max_steps`.
fn ticking(
    server: &mut Server,
    clients: &mut [&mut Client],
    from: u64,
    min_steps: u64,
    max_steps: u64,
) -> u64 {
    let mut now = from;
    for i in 0..max_steps {
        if i >= min_steps
            && clients
                .iter()
                .all(|c| !matches!(c.state(), ClientState::Connecting))
        {
            return now;
        }
        now += STEP_MS;
        step(server, clients, now);
        server.advance_tick(|_, _| {});
    }
    now
}

fn denied_detail(c: &Client) -> Option<(DenyReason, String)> {
    match c.state() {
        ClientState::Ended(ClientEnd::Denied { reason, detail }) => Some((*reason, detail.clone())),
        _ => None,
    }
}

/// The ticks each `DuelMsg::State` arrived after its own tick, by server tick at arrival.
fn state_lags(c: &mut Client, server_tick: u64, out: &mut Vec<u64>) {
    while let Some(event) = c.poll_event() {
        if let ClientEvent::Message {
            message: DuelMsg::State { tick, .. },
            ..
        } = event
        {
            out.push(server_tick.saturating_sub(tick));
        }
    }
}

#[test]
fn spectator_receives_delayed_state_and_sends_no_input() {
    let net = LoopbackNet::new();
    let mut s = server(
        &net,
        ServerConfig {
            tick_rate_hz: 100,
            spectator_delay_ticks: DELAY,
            max_peers_per_ip: 0,
            conditioner: home(31),
            ..ServerConfig::default()
        },
    );
    // The match is under way, past the delay, when the spectator joins: its accept and its tick
    // syncs carry a delayed tick the match has reached.
    let mut player = client(&net, "ada", PeerRole::Player, 32);
    let now = ticking(&mut s, &mut [&mut player], 0, u64::from(DELAY) + 50, 500);
    let mut spec = client(&net, "eye", PeerRole::Spectator, 33);
    let mut now = ticking(&mut s, &mut [&mut player, &mut spec], now, 0, 500);
    assert!(player.is_connected() && spec.is_connected());
    assert_eq!(player.class(), ConnectionClass::Player);
    assert_eq!(
        spec.class(),
        ConnectionClass::Spectator { delay_ticks: DELAY },
        "the accept carries the spectator's terms in its wire 7 class"
    );
    let spec_id = spec.peer_id().expect("spectator id").0;
    let (mut player_lags, mut spec_lags) = (Vec::new(), Vec::new());
    let mut clock_gaps = Vec::new();
    for _ in 0..400 {
        now += STEP_MS;
        for c in [&mut player, &mut spec] {
            c.receive(now);
            let tick = c.estimated_server_tick(now) + c.input_lead_ticks();
            c.send_input(tick, Move(1)).expect("connected");
            c.flush(now);
        }
        s.receive(now);
        s.advance_tick(|_, _| {});
        let tick = s.driver().tick();
        s.broadcast(
            Channel::Unreliable,
            &DuelMsg::State {
                tick,
                positions: vec![(1, tick as i32)],
            },
        )
        .expect("encoded");
        s.flush(now);
        state_lags(&mut player, tick, &mut player_lags);
        state_lags(&mut spec, tick, &mut spec_lags);
        if tick > 200 {
            clock_gaps.push((
                tick.saturating_sub(player.estimated_server_tick(now)),
                tick.saturating_sub(spec.estimated_server_tick(now)),
            ));
        }
    }
    assert!(
        player_lags.len() > 300 && spec_lags.len() > 300,
        "{} {}",
        player_lags.len(),
        spec_lags.len()
    );
    let player_max = player_lags.iter().copied().max().unwrap_or(0);
    let spec_min = spec_lags.iter().copied().min().unwrap_or(0);
    assert!(
        player_max < u64::from(DELAY),
        "a player's state arrives inside the delay: {player_max}"
    );
    assert!(
        spec_min >= u64::from(DELAY),
        "no spectator state arrives sooner than {DELAY} ticks after its tick: {spec_min}"
    );
    for (player_gap, spec_gap) in clock_gaps {
        assert!(
            spec_gap >= player_gap + u64::from(DELAY) - 2,
            "the spectator's clock runs on the delayed timeline: {spec_gap} vs {player_gap}"
        );
    }
    assert_eq!(spec.inputs_withheld(), 400, "every spectator input was held back");
    assert_eq!(player.inputs_withheld(), 0);
    assert!(
        s.rejections_by_peer().peer(spec_id).is_none(),
        "no spectator input reached the server to be refused"
    );
    assert_eq!(s.driver().peers().count(), 1, "the spectator has no seat");
    let status = s.spectator_status();
    assert_eq!((status.connected, status.delay_ticks), (1, DELAY));
    assert!(status.released >= 300 && status.held_messages > 0, "{status:?}");
    assert_eq!((status.shed, status.refused), (0, 0));
    assert_eq!(s.status().spectators, Some(status));
}

#[test]
fn spectator_cap_is_separate() {
    let net = LoopbackNet::new();
    let mut s = server(
        &net,
        ServerConfig {
            max_peers: 2,
            max_spectators: 2,
            max_peers_per_ip: 0,
            ..ServerConfig::default()
        },
    );
    // Spectators first: they must not take the players' slots.
    let mut e1 = client(&net, "e1", PeerRole::Spectator, 41);
    let mut e2 = client(&net, "e2", PeerRole::Spectator, 42);
    let now = run(&mut s, &mut [&mut e1, &mut e2], 0, 500);
    let mut e3 = client(&net, "e3", PeerRole::Spectator, 43);
    let now = run(&mut s, &mut [&mut e3], now, 500);
    let mut p1 = client(&net, "p1", PeerRole::Player, 44);
    let mut p2 = client(&net, "p2", PeerRole::Player, 45);
    let now = run(&mut s, &mut [&mut p1, &mut p2], now, 500);
    let mut p3 = client(&net, "p3", PeerRole::Player, 46);
    let now = run(&mut s, &mut [&mut p3], now, 500);
    assert!(e1.is_connected() && e2.is_connected());
    assert!(
        p1.is_connected() && p2.is_connected(),
        "full spectator slots leave the players' free"
    );
    assert_eq!(
        denied_detail(&e3),
        Some((DenyReason::Full, SPECTATOR_FULL_DETAIL.to_owned()))
    );
    assert_eq!(
        denied_detail(&p3),
        Some((DenyReason::Full, "server is full".to_owned()))
    );
    // A spectator leaving frees a spectator slot, not a player's.
    // Its goodbye leaves through its own conditioned link, so it keeps being flushed.
    e1.disconnect();
    let mut now = now;
    for _ in 0..20 {
        now += STEP_MS;
        step(&mut s, &mut [&mut e1, &mut e2, &mut p1, &mut p2], now);
    }
    let mut p4 = client(&net, "p4", PeerRole::Player, 47);
    let mut e4 = client(&net, "e4", PeerRole::Spectator, 48);
    run(&mut s, &mut [&mut p4, &mut e4], now, 500);
    assert_eq!(denied_detail(&p4).map(|d| d.0), Some(DenyReason::Full));
    assert!(e4.is_connected());
    let status = s.spectator_status();
    assert_eq!(
        (status.connected, status.max_spectators, status.refused_full),
        (2, 2, 1)
    );
    assert_eq!(s.session().spectator_count(), 2);
    assert_eq!(s.session().len() - s.session().spectator_count(), 2);
}

/// A player and a spectator connected on a ticking server past the delay; returns the time and the
/// spectator's server-side id.
fn joined(s: &mut Server, player: &mut Client, spec: &mut Client) -> (u64, PeerId) {
    let now = ticking(s, &mut [&mut *player], 0, u64::from(DELAY) + 50, 500);
    let now = ticking(s, &mut [&mut *player, &mut *spec], now, 0, 500);
    assert!(player.is_connected() && spec.is_connected());
    (now, spec.peer_id().expect("spectator id"))
}

/// Ticks the match `steps` times (one tick per step) and collects the spectator's chat lines.
fn chats(s: &mut Server, clients: [&mut Client; 2], from: u64, steps: u64) -> (u64, Vec<String>) {
    let [player, spec] = clients;
    let mut now = from;
    let mut lines = Vec::new();
    for _ in 0..steps {
        now += STEP_MS;
        step(s, &mut [&mut *player, &mut *spec], now);
        s.advance_tick(|_, _| {});
        while player.poll_event().is_some() {}
        while let Some(event) = spec.poll_event() {
            if let ClientEvent::Message {
                message: DuelMsg::Chat(line),
                ..
            } = event
            {
                lines.push(line);
            }
        }
    }
    (now, lines)
}

/// A spectator send its link can never take is refused at the
/// send, as a player's is, not admitted to the hold and dropped when it comes due.
#[test]
fn a_spectator_send_its_link_cannot_take_is_refused_at_the_send() {
    let net = LoopbackNet::new();
    let mut s = server(
        &net,
        ServerConfig {
            tick_rate_hz: 100,
            spectator_delay_ticks: DELAY,
            max_peers_per_ip: 0,
            link: LinkConfig {
                max_reliable_message_bytes: 2_000,
                ..LinkConfig::default()
            },
            ..ServerConfig::default()
        },
    );
    let mut player = client(&net, "ada", PeerRole::Player, 51);
    let mut spec = client(&net, "eye", PeerRole::Spectator, 52);
    let (_, spec_id) = joined(&mut s, &mut player, &mut spec);
    let player_id = player.peer_id().expect("player id");
    let big = DuelMsg::Chat("x".repeat(3_000));
    for channel in [Channel::GAME_RPC, Channel::Unreliable] {
        let to_player = s.send(player_id, channel, &big);
        assert!(
            matches!(to_player, Err(SendError::TooLarge { .. })),
            "{channel:?} to the player: {to_player:?}"
        );
        let to_spectator = s.send(spec_id, channel, &big);
        assert!(
            matches!(to_spectator, Err(SendError::TooLarge { .. })),
            "{channel:?} to the spectator is refused at the send, not dropped at release: \
             {to_spectator:?}"
        );
    }
    let status = s.spectator_status();
    assert_eq!(
        (status.held_messages, status.shed, status.refused),
        (0, 0, 0),
        "{status:?}"
    );
}

/// Reliable messages the hold admitted all reach the
/// spectator, in order, when more come due at once than the link's send window takes: the rest
/// wait in the hold for the next flush instead of being dropped.
#[test]
fn reliable_messages_the_hold_admitted_all_arrive_in_order() {
    const SENT: usize = 24;
    let net = LoopbackNet::new();
    let mut s = server(
        &net,
        ServerConfig {
            tick_rate_hz: 100,
            spectator_delay_ticks: DELAY,
            max_peers_per_ip: 0,
            link: LinkConfig {
                max_reliable_in_flight: 4,
                ..LinkConfig::default()
            },
            ..ServerConfig::default()
        },
    );
    let mut player = client(&net, "ada", PeerRole::Player, 53);
    let mut spec = client(&net, "eye", PeerRole::Spectator, 54);
    let (now, spec_id) = joined(&mut s, &mut player, &mut spec);
    let sent: Vec<String> = (0..SENT).map(|i| format!("{i:03}{}", "m".repeat(600))).collect();
    for line in &sent {
        assert_eq!(
            s.send(spec_id, Channel::GAME_RPC, &DuelMsg::Chat(line.clone())),
            Ok(()),
            "the hold admits it"
        );
    }
    let (_, got) = chats(&mut s, [&mut player, &mut spec], now, 600);
    let status = s.spectator_status();
    assert_eq!(
        got.len(),
        SENT,
        "every admitted reliable message arrived ({status:?})"
    );
    assert_eq!(got, sent, "in the order they were sent");
    assert_eq!(
        (status.shed, status.refused, status.held_messages),
        (0, 0, 0),
        "{status:?}"
    );
}

/// More unreliable bytes come due at once than the link's
/// unreliable queue holds; the hold keeps what does not fit for the next flush and counts none of
/// it shed.
#[test]
fn a_release_over_the_link_queue_waits_instead_of_shedding() {
    const SENT: u64 = 150;
    let net = LoopbackNet::new();
    let mut s = server(
        &net,
        ServerConfig {
            tick_rate_hz: 100,
            spectator_delay_ticks: DELAY,
            max_peers_per_ip: 0,
            ..ServerConfig::default()
        },
    );
    let mut player = client(&net, "ada", PeerRole::Player, 55);
    let mut spec = client(&net, "eye", PeerRole::Spectator, 56);
    let (now, spec_id) = joined(&mut s, &mut player, &mut spec);
    let released_before = s.spectator_status().released;
    // 150 x ~900 B is about twice the link's 64 KiB unreliable queue, all due at one tick.
    for i in 0..SENT {
        let line = format!("{i:03}{}", "u".repeat(900));
        assert_eq!(s.send(spec_id, Channel::Unreliable, &DuelMsg::Chat(line)), Ok(()));
    }
    let _ = chats(&mut s, [&mut player, &mut spec], now, u64::from(DELAY) + 60);
    let status = s.spectator_status();
    assert_eq!(status.shed, 0, "nothing admitted was shed at release: {status:?}");
    assert_eq!(status.held_messages, 0, "{status:?}");
    assert_eq!(status.released - released_before, SENT, "{status:?}");
}
