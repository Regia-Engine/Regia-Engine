// SPDX-License-Identifier: MPL-2.0
//! A full 40-player match, its spectators included, reconnecting from one public address
//! (ADR-16964): a LAN party, a dormitory or a carrier's shared address. In process on the in-memory
//! network with a stepped clock.
//!
//! - `ServerConfig::handshakes_per_ip_per_s` at its default is not what holds 56 joining peers back.
//!   `MAX_PENDING_PER_IP` is: one address has at most eight handshakes half-open, so the peers join
//!   in waves of eight, one per client resend. All of them are in before a client gives up.
//! - `ServerConfig::max_peers_per_ip` at its default does refuse them. It is a hard cap, so an
//!   operator who expects such a match raises it.

use std::net::SocketAddr;

use regia_net::crypto::MAX_PENDING_PER_IP;
use regia_net::prelude::*;
use regia_net::{LoopbackNet, LoopbackSocket};

/// 40 players and 16 spectators.
const PEERS: usize = 56;

#[derive(Debug)]
struct Game;

impl NetGame for Game {
    type Message = u8;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.handshake_storm";
    const PROTOCOL_VERSION: u32 = 1;
}

/// Joins `PEERS` clients from ports of one address at once, with a round trip of
/// `delay_ms`. Returns how many are in after `ms`, and when the last of all `PEERS` got in.
fn storm(config: ServerConfig, delay_ms: u64, ms: u64) -> (usize, Option<u64>) {
    let net = LoopbackNet::new();
    let server_addr = SocketAddr::from(([10, 0, 0, 1], 7777));
    let mut server: NetServer<Game, LoopbackSocket> =
        NetServer::with_secret(net.bind(server_addr).expect("bind server"), config, [3; 32]);
    let client_config = ClientConfig {
        conditioner: ConditionerConfig {
            enabled: delay_ms > 0,
            delay_ms,
            ..ConditionerConfig::default()
        },
        ..ClientConfig::default()
    };
    let mut clients: Vec<NetClient<Game, LoopbackSocket>> = (0..PEERS)
        .map(|k| {
            let addr = SocketAddr::from(([198, 51, 100, 7], 20_000 + k as u16));
            let socket = net.bind(addr).expect("bind client");
            NetClient::connect(socket, server_addr, client_config.clone(), &()).expect("join fits")
        })
        .collect();
    let mut all_in = None;
    let mut now = 0;
    while now < ms {
        now += 5;
        for client in &mut clients {
            client.update(now);
        }
        server.update(now);
        if all_in.is_none() && clients.iter().all(NetClient::is_connected) {
            all_in = Some(now);
        }
    }
    let connected = clients.iter().filter(|c| c.is_connected()).count();
    assert_eq!(connected, server.status().peer_count);
    (connected, all_in)
}

fn full_match() -> ServerConfig {
    ServerConfig {
        max_peers: PEERS,
        max_peers_per_ip: PEERS,
        ..ServerConfig::default()
    }
}

#[test]
fn a_full_match_behind_one_address_is_in_before_a_client_gives_up() {
    assert!(ServerConfig::default().handshakes_per_ip_per_s as usize >= PEERS);
    let give_up = ClientConfig::default().connect_timeout_ms;
    for delay_ms in [0, 200] {
        let (connected, all_in) = storm(full_match(), delay_ms, give_up);
        assert_eq!(connected, PEERS, "round trip {delay_ms} ms");
        // Half the timeout is left for lost packets.
        assert!(
            all_in.is_some_and(|t| t <= give_up / 2),
            "round trip {delay_ms} ms: {all_in:?}"
        );
    }
}

#[test]
fn one_address_joins_in_waves_of_the_half_open_cap() {
    // Before the first client resend only the first wave is in.
    let before_resend = ClientConfig::default().handshake_resend_ms - 50;
    assert_eq!(storm(full_match(), 0, before_resend), (MAX_PENDING_PER_IP, None));
}

#[test]
fn the_default_per_address_seat_cap_still_refuses_the_ninth_peer() {
    let config = ServerConfig {
        max_peers: PEERS,
        ..ServerConfig::default()
    };
    let cap = config.max_peers_per_ip;
    assert!(cap < PEERS);
    assert_eq!(storm(config, 0, 10_000), (cap, None));
}
