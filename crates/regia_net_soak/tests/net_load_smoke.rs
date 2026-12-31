// SPDX-License-Identifier: MPL-2.0
//! The load bot's CI smoke (ADR-16178): a handful of bots against the load server on the
//! in-memory network, stepped on a fixed 10 ms clock, direct and through a relay. Proves the
//! fleet joins, plays (inputs up, snapshots down), leaves and rejoins on a schedule, that a full
//! server's refusals are counted with their reason, and that both summaries survive JSON.

use std::net::SocketAddr;

use regia_net::crypto::ServerKey;
use regia_net::prelude::*;
use regia_net::relay::{RelayConfig, RelayCore, RelayServer};
use regia_net::server_host::{JoinTicket, RelayRegistrar, relay_split};
use regia_net_soak::load::{
    BotSocket, Fleet, FleetConfig, FleetRoute, FleetSummary, LoadGame, LoadInputs, LoadServer,
    LoadServerConfig, RandomWalk, Schedule, ServerSummary,
};

const STEP_MS: u64 = 10;

fn addr(ip: [u8; 4], port: u16) -> SocketAddr {
    SocketAddr::from((ip, port))
}

fn walk() -> LoadInputs {
    LoadInputs::RandomWalk(RandomWalk::new(3, 10))
}

fn bot_factory(net: &LoopbackNet, ip: [u8; 4]) -> regia_net_soak::load::SocketFactory {
    let net = net.clone();
    Box::new(move |_bot| Ok(Box::new(net.bind(addr(ip, 0))?) as BotSocket))
}

/// Steps server and fleet until the fleet has ended and flushed, at most `limit_ms` of clock.
fn drive<S: DatagramSocket>(
    server: &mut LoadServer<S>,
    fleet: &mut Fleet<LoadGame, LoadInputs>,
    mut extra: impl FnMut(u64),
    limit_ms: u64,
) -> u64 {
    let duration = fleet.config().duration_ms;
    let mut now = 0;
    let mut ended = false;
    while now < limit_ms {
        now += STEP_MS;
        if !ended && now >= duration {
            fleet.end(now);
            ended = true;
        }
        fleet.step(now);
        extra(now);
        server.step(now);
        if ended && fleet.is_finished() {
            break;
        }
    }
    // Let the server see the last goodbyes.
    for _ in 0..50 {
        now += STEP_MS;
        extra(now);
        server.step(now);
    }
    now
}

fn round_trip(fleet: &FleetSummary, server: &ServerSummary) {
    let f = serde_json::to_string(fleet).expect("fleet summary serializes");
    assert_eq!(&serde_json::from_str::<FleetSummary>(&f).expect("parses"), fleet);
    let s = serde_json::to_string(server).expect("server summary serializes");
    let back: ServerSummary = serde_json::from_str(&s).expect("parses");
    assert_eq!(back.joins, server.joins);
    assert_eq!(back.tick_ms, server.tick_ms);
}

#[test]
fn four_bots_ramp_in_play_and_leave() {
    let net = LoopbackNet::new();
    let server_addr = addr([127, 0, 0, 1], 7777);
    let mut server = LoadServer::new(
        net.bind(server_addr).expect("bind server"),
        LoadServerConfig::default(),
        Some([7; 32]),
    );
    let config = FleetConfig::direct(server_addr, 4, Schedule::Ramp { over_ms: 400 }, 3_000);
    let mut fleet = Fleet::new(config, walk(), bot_factory(&net, [127, 0, 0, 1]));
    let end = drive(&mut server, &mut fleet, |_| {}, 6_000);

    let bots = fleet.summary(end);
    let srv = server.summary(end);
    assert_eq!(
        (bots.sessions, bots.joined, bots.refused),
        (4, 4, 0),
        "{}",
        bots.table()
    );
    assert_eq!(
        bots.ends.get("run_end"),
        Some(&4),
        "every bot left at the run's end"
    );
    assert_eq!(bots.join_latency_ms.count, 4);
    assert!(bots.inputs > 4 * 30, "inputs went up: {}", bots.inputs);
    assert!(bots.messages > 4 * 30, "messages came down: {}", bots.messages);
    assert!(bots.down_bytes_per_s.p50 > 0.0 && bots.up_bytes_per_s.p50 > 0.0);
    assert_eq!(bots.clients.len(), 4);
    assert!(
        bots.clients
            .iter()
            .all(|c| c.joins == 1 && c.connected_ms > 1_000)
    );

    assert_eq!(srv.joins, 4, "{}", srv.table());
    assert_eq!(srv.peak_peers, 4);
    assert_eq!(srv.peers_now, 0, "the goodbyes arrived");
    assert_eq!(srv.left_by_reason.values().sum::<u64>(), 4);
    assert!(srv.ticks >= 80, "30 Hz over ~3 s: {}", srv.ticks);
    assert!(srv.tick_ms.count > 0 && srv.tick_ms.max >= srv.tick_ms.p50);
    assert!(srv.snapshot_bytes > 0 && srv.down_bytes_per_s.count == 4);
    assert!(srv.down_bytes_per_s.p50 > 0.0 && srv.up_bytes_per_s.p50 > 0.0);
    // The two ends count different things. The bots count whole datagrams at their socket,
    // handshake included; the server's link counters count connection bodies only, without the
    // per-packet header, so the server reads low, most on the small upstream input packets
    // (about a fifth). It can read a little high downstream: snapshots sent after a bot stopped
    // counting. A total far outside 70..110 % means a sampling or accounting bug.
    let close = |server: u64, bots: u64| server * 10 >= bots * 7 && server * 10 <= bots * 11;
    assert!(
        close(srv.bytes_received, bots.bytes_out),
        "server received {} of the {} bytes the bots sent",
        srv.bytes_received,
        bots.bytes_out
    );
    assert!(
        close(srv.bytes_sent, bots.bytes_in),
        "server sent {} bytes, the bots received {}",
        srv.bytes_sent,
        bots.bytes_in
    );
    round_trip(&bots, &srv);
}

#[test]
fn churn_rejoins_bots_on_schedule() {
    let net = LoopbackNet::new();
    let server_addr = addr([127, 0, 0, 1], 7777);
    let mut server = LoadServer::new(
        net.bind(server_addr).expect("bind server"),
        LoadServerConfig::default(),
        Some([8; 32]),
    );
    let schedule = Schedule::Churn {
        over_ms: 200,
        session_ms: 700,
        gap_ms: 150,
    };
    let config = FleetConfig::direct(server_addr, 4, schedule, 3_000);
    let mut fleet = Fleet::new(config, walk(), bot_factory(&net, [127, 0, 0, 1]));
    let end = drive(&mut server, &mut fleet, |_| {}, 6_000);

    let bots = fleet.summary(end);
    let srv = server.summary(end);
    assert!(
        bots.sessions >= 8,
        "each bot had several sessions: {}",
        bots.table()
    );
    assert_eq!(bots.refused, 0, "{}", bots.table());
    assert!(bots.joined >= 8, "rejoins succeed: {}", bots.table());
    assert!(
        bots.ends.get("left").copied().unwrap_or(0) >= 4,
        "{}",
        bots.table()
    );
    assert!(bots.clients.iter().all(|c| c.joins >= 2));
    assert_eq!(srv.joins, bots.joined, "{}", srv.table());
    assert!(srv.left_by_reason.values().sum::<u64>() >= bots.joined - 4);
}

#[test]
fn a_full_server_refusal_is_counted_with_its_reason() {
    let net = LoopbackNet::new();
    let server_addr = addr([127, 0, 0, 1], 7777);
    let mut server = LoadServer::new(
        net.bind(server_addr).expect("bind server"),
        LoadServerConfig {
            max_peers: 2,
            ..LoadServerConfig::default()
        },
        Some([9; 32]),
    );
    let config = FleetConfig::direct(server_addr, 4, Schedule::Burst {}, 2_000);
    let mut fleet = Fleet::new(config, walk(), bot_factory(&net, [127, 0, 0, 1]));
    let end = drive(&mut server, &mut fleet, |_| {}, 5_000);

    let bots = fleet.summary(end);
    let srv = server.summary(end);
    assert_eq!((bots.joined, bots.refused), (2, 2), "{}", bots.table());
    assert_eq!(bots.refused_by_reason.len(), 1, "{}", bots.table());
    assert!(
        bots.refused_by_reason.keys().all(|k| k.starts_with("denied:")),
        "{:?}",
        bots.refused_by_reason
    );
    assert_eq!(srv.peak_peers, 2, "{}", srv.table());
    assert_eq!(srv.joins, 2);
}

/// Four bots join a relay-only host by its join code, each pinning the key `pin` makes of the
/// host's own key. The summaries of both sides and the datagrams the relay forwarded.
fn relay_run(pin: impl FnOnce(ServerKey) -> Option<ServerKey>) -> (FleetSummary, ServerSummary, u64) {
    let net = LoopbackNet::new();
    let relay_addr = addr([10, 9, 0, 1], 7780);
    let mut relay = RelayServer::from_core(
        net.bind(relay_addr).expect("bind relay"),
        (0..16)
            .map(|i| {
                net.bind(addr([10, 9, 0, 1], 50_000 + i))
                    .expect("bind allocation port")
            })
            .collect(),
        RelayCore::with_config(
            21,
            [4; 32],
            RelayConfig {
                max_allocations_per_ip: 16,
                ..RelayConfig::default()
            },
        ),
    );
    let host = net.bind(addr([10, 9, 0, 2], 7777)).expect("bind host");
    let (game, control) = relay_split(host, relay_addr);
    let mut server = LoadServer::new(game, LoadServerConfig::default(), Some([5; 32]));
    server.net_mut().add_relay_ip(relay_addr.ip());
    let ticket = JoinTicket::from_game_socket(server.net().server_key());
    // Relay-only, as `net_load_server --relay` runs: the bots cannot reach the host directly.
    let mut registrar = RelayRegistrar::new(Box::new(control), relay_addr, &ticket)
        .expect("ticket fits")
        .relay_only();

    let mut now = 0;
    let mut code = None;
    while code.is_none() && now < 5_000 {
        now += STEP_MS;
        relay.update(now);
        if registrar.update(now) {
            code = registrar.join_code().map(str::to_owned);
        }
        server.step(now);
    }
    let code = code.expect("the relay gave the host a join code");

    let mut config = FleetConfig {
        route: FleetRoute::Relay {
            relay: relay_addr,
            code,
        },
        ..FleetConfig::direct(relay_addr, 4, Schedule::Ramp { over_ms: 300 }, 3_000)
    };
    config.client.server_key = pin(server.net().server_key().expect("the host has a key"));
    let mut fleet = Fleet::new(config, walk(), bot_factory(&net, [10, 9, 1, 1]));
    // The fleet's clock starts at zero; the relay, registrar and server keep theirs.
    let offset = now;
    let mut end = 0;
    let duration = fleet.config().duration_ms;
    let mut ended = false;
    while end < 8_000 {
        end += STEP_MS;
        if !ended && end >= duration {
            fleet.end(end);
            ended = true;
        }
        fleet.step(end);
        relay.update(offset + end);
        registrar.update(offset + end);
        server.step(offset + end);
        if ended && fleet.is_finished() {
            break;
        }
    }
    let bots = fleet.summary(end);
    (bots, server.summary(offset + end), relay.status().forwarded)
}

#[test]
fn four_bots_join_through_a_relay_by_code() {
    let (bots, srv, forwarded) = relay_run(|_| None);
    assert_eq!(
        (bots.joined, bots.refused, bots.local_errors),
        (4, 0, 0),
        "{}",
        bots.table()
    );
    assert_eq!(bots.route, "relay");
    assert_eq!(bots.routes.get("relayed"), Some(&4), "{}", bots.table());
    assert!(bots.messages > 4 * 30, "{}", bots.table());
    assert_eq!(srv.joins, 4, "{}", srv.table());
    assert!(
        forwarded > 0,
        "game traffic went through the relay\n{}",
        bots.table()
    );
}

/// The caller's pinned key wins over the key in the relay's join ticket.
#[test]
fn a_pinned_server_key_holds_through_a_relay() {
    let (bots, srv, _) = relay_run(Some);
    assert_eq!((bots.joined, srv.joins), (4, 4), "{}", bots.table());

    let other = LoadServer::new(
        LoopbackNet::new()
            .bind(addr([10, 9, 0, 9], 7777))
            .expect("bind another host"),
        LoadServerConfig::default(),
        Some([6; 32]),
    )
    .net()
    .server_key();
    assert!(other.is_some());
    let (bots, srv, _) = relay_run(|own| {
        assert_ne!(Some(own), other);
        other
    });
    assert_eq!((bots.joined, srv.joins), (0, 0), "{}", bots.table());
}
