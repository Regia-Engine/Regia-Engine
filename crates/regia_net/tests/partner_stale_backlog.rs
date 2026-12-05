// SPDX-License-Identifier: MPL-2.0
//! R85: a stale authenticated socket backlog cannot revive an over-timeout client.
use regia_net::prelude::*;
use regia_net::{CryptoMode, LoopbackSocket};
use std::io;
use std::net::SocketAddr;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

struct Game;
impl NetGame for Game {
    type Message = u32;
    type Input = u32;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.partner_backlog";
    const PROTOCOL_VERSION: u32 = 1;
}
struct DropSocket {
    inner: LoopbackSocket,
    discard: Arc<AtomicBool>,
}
impl DatagramSocket for DropSocket {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        if self.discard.load(Ordering::Relaxed) {
            Ok(())
        } else {
            self.inner.send_to(bytes, dest)
        }
    }
    fn recv_from(&mut self, bytes: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        self.inner.recv_from(bytes)
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

type Server = NetServer<Game, DropSocket>;
type Client = NetClient<Game, LoopbackSocket>;

fn pair() -> (Server, Client, Arc<AtomicBool>, u64) {
    pair_with_timeout(20_000)
}

fn pair_with_timeout(timeout_ms: u64) -> (Server, Client, Arc<AtomicBool>, u64) {
    pair_with(timeout_ms, 0)
}

fn pair_with(timeout_ms: u64, start_grace_ms: u64) -> (Server, Client, Arc<AtomicBool>, u64) {
    pair_with_accept_delay(timeout_ms, start_grace_ms, 0)
}

fn pair_with_accept_delay(
    timeout_ms: u64,
    start_grace_ms: u64,
    mut accept_delay_ms: u64,
) -> (Server, Client, Arc<AtomicBool>, u64) {
    let net = LoopbackNet::new();
    let addr = SocketAddr::from(([198, 51, 100, 1], 7777));
    let discard = Arc::new(AtomicBool::new(false));
    let mut server = NetServer::<Game, _>::with_secret(
        DropSocket {
            inner: net.bind(addr).expect("server socket"),
            discard: Arc::clone(&discard),
        },
        ServerConfig {
            crypto: CryptoMode::Required,
            health: regia_net::session::HealthPolicy {
                timeout_ms: 20_000,
                start_grace_ms,
                ..Default::default()
            },
            ..ServerConfig::default()
        },
        [5; 32],
    );
    let mut client = NetClient::<Game, _>::connect(
        net.bind(SocketAddr::from(([198, 51, 100, 2], 7778)))
            .expect("client socket"),
        addr,
        ClientConfig {
            crypto: CryptoMode::Required,
            timeout_ms,
            start_grace_ms,
            ..ClientConfig::default()
        },
        &(),
    )
    .expect("connect");
    let mut now = 0;
    for _ in 0..100 {
        now += 10;
        client.update(now);
        server.update(now);
        if accept_delay_ms > 0 && server.session().peers().next().is_some() && !client.is_connected() {
            // Hold the already-issued Accept unread, inside the server's startup grace.
            now += accept_delay_ms;
            accept_delay_ms = 0;
            server.update(now);
            assert!(
                server.session().peers().next().is_some(),
                "admission survives delay"
            );
        }
        if client.is_connected() {
            return (server, client, discard, now);
        }
    }
    panic!("the handshake did not complete in 100 fixed steps");
}

#[test]
fn partner_r85_stale_backlog_cannot_revive_a_timed_out_client() {
    let (mut server, mut client, discard, mut now) = pair();
    let peer = client.peer_id().expect("connected");
    // Queue authenticated traffic while the client sleeps; then lose the timeout goodbye.
    for step in 0..2_100 {
        if step == 1_000 {
            discard.store(true, Ordering::Relaxed);
        }
        now += 10;
        server.update(now);
    }
    assert!(server.session().peer(peer).is_none());
    client.receive(now);
    assert!(!client.is_connected(), "stale backlog revived the client");
    assert!(std::iter::from_fn(|| client.poll_event()).any(|e| matches!(
        e,
        ClientEvent::Ended(ClientEnd::Disconnected(DisconnectReason::Timeout))
    )));
}

/// Valid queued data remains usable below the timeout; equality is an expired local gap.
#[test]
fn partner_r85_poll_gap_boundary_preserves_short_stalls() {
    for gap in [19_999, 20_000, 20_001] {
        let (mut server, mut client, _, now) = pair();
        server
            .send(client.peer_id().expect("connected"), Channel::GAME_RPC, &42)
            .expect("queue");
        server.flush(now + 1);
        client.receive(now + gap);
        assert_eq!(client.is_connected(), gap < 20_000, "poll gap {gap}");
        if gap < 20_000 {
            assert!(
                std::iter::from_fn(|| client.poll_event())
                    .any(|event| matches!(event, ClientEvent::Message { message: 42, .. }))
            );
        }
    }
}

#[test]
fn partner_r85_poll_gap_uses_the_sanitized_timeout() {
    let (mut server, mut client, _, now) = pair_with_timeout(0);
    let minimum = regia_net::session::TimeoutPolicy::MIN_TIMEOUT_MS;
    server
        .send(client.peer_id().expect("connected"), Channel::GAME_RPC, &7)
        .expect("queue");
    server.flush(now + 1);
    client.receive(now + minimum - 1);
    assert!(
        client.is_connected(),
        "zero resolves to the policy's minimum timeout"
    );
}

/// The poll-gap check follows the silence policy's startup grace: a slow loader that stalls
/// past the timeout but inside the grace keeps its link on both ends and reads its queued
/// data; past the grace floor the same stall is a local timeout.
#[test]
fn partner_r85_poll_gap_respects_the_startup_grace() {
    for (stall, kept) in [(25_000, true), (61_000, false)] {
        let (mut server, mut client, _, now) = pair_with(20_000, 60_000);
        let peer = client.peer_id().expect("connected");
        server.send(peer, Channel::GAME_RPC, &9).expect("queue");
        server.flush(now + 1);
        client.receive(now + stall);
        assert_eq!(client.is_connected(), kept, "stall {stall}");
        if kept {
            server.update(now + stall);
            assert!(
                server.session().peer(peer).is_some(),
                "the server's grace keeps the loader too"
            );
            assert!(
                std::iter::from_fn(|| client.poll_event())
                    .any(|event| matches!(event, ClientEvent::Message { message: 9, .. }))
            );
        }
    }
}

/// Startup is directional: a client can send game data before it receives any. The server's
/// grace then ends, while the client's grace remains. A lost timeout goodbye and stale server
/// backlog must not make that forgotten session appear connected when the client wakes.
#[test]
fn review_r85_outbound_game_data_cannot_leave_a_stale_startup_link_alive() {
    let (mut server, mut client, discard, mut now) = pair_with(20_000, 30_000);
    let peer = client.peer_id().expect("connected");
    client.send(Channel::GAME_RPC, &123).expect("client hello");
    now += 10;
    client.flush(now);
    server.update(now);
    assert!(
        std::iter::from_fn(|| server.poll_event())
            .any(|event| matches!(event, ServerEvent::Message { message: 123, .. }))
    );

    // Only transport packets go toward the client, so its receive-side `started` stays false.
    for step in 0..2_100 {
        if step == 1_000 {
            discard.store(true, Ordering::Relaxed);
        }
        now += 10;
        server.update(now);
    }
    assert!(
        server.session().peer(peer).is_none(),
        "server exhausted its timeout"
    );
    client.receive(now);
    assert!(
        !client.is_connected(),
        "receive-only startup grace let stale backlog revive a peer the server already forgot: last_heard_ms={}, now_ms={now}",
        client.last_heard_ms()
    );
    assert!(std::iter::from_fn(|| client.poll_event()).any(|event| matches!(
        event,
        ClientEvent::Ended(ClientEnd::Disconnected(DisconnectReason::Timeout))
    )));
}

/// The client dates startup from reading Accept; the server dates it from admitting the peer.
/// Even without game traffic, those grace floors need not expire together.
#[test]
fn review_r85_delayed_accept_cannot_extend_grace_past_the_servers_deadline() {
    let (mut server, mut client, discard, mut now) = pair_with_accept_delay(20_000, 30_000, 25_000);
    let peer = client.peer_id().expect("connected");
    for step in 0..2_100 {
        if step == 1_000 {
            discard.store(true, Ordering::Relaxed);
        }
        now += 10;
        server.update(now);
    }
    assert!(
        server.session().peer(peer).is_none(),
        "server exhausted its grace and timeout"
    );
    client.receive(now);
    assert!(
        !client.is_connected(),
        "a late Accept gave the client grace after the server forgot its peer: last_heard_ms={}, now_ms={now}",
        client.last_heard_ms()
    );
}

struct LargeInputGame;
impl NetGame for LargeInputGame {
    type Message = u32;
    type Input = Vec<u8>;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.partner_backlog_large_input";
    const PROTOCOL_VERSION: u32 = 1;
}

/// Outbound client inputs (both the unreliable input lane and the reliable overflow lane)
/// end server-side startup grace just like `LANE_GAME`, so they must end client-side grace too.
#[test]
fn review_r85_outbound_input_cannot_leave_a_stale_startup_link_alive() {
    // Unreliable input lane (`LANE_INPUT`).
    {
        let (mut server, mut client, discard, mut now) = pair_with(20_000, 30_000);
        let peer = client.peer_id().expect("connected");
        client.send_input(1, 77).expect("unreliable input");
        now += 10;
        client.flush(now);
        server.update(now);
        assert!(
            server.session().peer(peer).is_some_and(|p| p.started),
            "server ended startup grace on inbound LANE_INPUT"
        );
        for step in 0..2_100 {
            if step == 1_000 {
                discard.store(true, Ordering::Relaxed);
            }
            now += 10;
            server.update(now);
        }
        assert!(
            server.session().peer(peer).is_none(),
            "server exhausted its timeout after unreliable input"
        );
        client.receive(now);
        assert!(
            !client.is_connected(),
            "outbound LANE_INPUT left startup grace active on the client: last_heard_ms={}, now_ms={now}",
            client.last_heard_ms()
        );
        assert!(std::iter::from_fn(|| client.poll_event()).any(|event| matches!(
            event,
            ClientEvent::Ended(ClientEnd::Disconnected(DisconnectReason::Timeout))
        )));
    }

    // Reliable input lane (`LANE_INPUT_RELIABLE` for an input larger than one datagram).
    {
        let net = LoopbackNet::new();
        let addr = SocketAddr::from(([198, 51, 100, 3], 7779));
        let discard = Arc::new(AtomicBool::new(false));
        let mut server = NetServer::<LargeInputGame, _>::with_secret(
            DropSocket {
                inner: net.bind(addr).expect("server socket"),
                discard: Arc::clone(&discard),
            },
            ServerConfig {
                crypto: CryptoMode::Required,
                health: regia_net::session::HealthPolicy {
                    timeout_ms: 20_000,
                    start_grace_ms: 30_000,
                    ..Default::default()
                },
                ..ServerConfig::default()
            },
            [6; 32],
        );
        let mut client = NetClient::<LargeInputGame, _>::connect(
            net.bind(SocketAddr::from(([198, 51, 100, 4], 7780)))
                .expect("client socket"),
            addr,
            ClientConfig {
                crypto: CryptoMode::Required,
                timeout_ms: 20_000,
                start_grace_ms: 30_000,
                ..ClientConfig::default()
            },
            &(),
        )
        .expect("connect");
        let mut now = 0;
        for _ in 0..100 {
            now += 10;
            client.update(now);
            server.update(now);
            if client.is_connected() {
                break;
            }
        }
        let peer = client.peer_id().expect("connected");
        let budget = client.input_bundle_budget().expect("budget");
        client
            .send_input(1, vec![0xAB; budget + 64])
            .expect("reliable input");
        assert_eq!(client.totals().reliable_inputs, 1);
        for _ in 0..10 {
            now += 10;
            client.flush(now);
            server.update(now);
            if server.totals().reliable_inputs == 1 {
                break;
            }
        }
        assert_eq!(server.totals().reliable_inputs, 1);
        assert!(
            server.session().peer(peer).is_some_and(|p| p.started),
            "server ended startup grace on inbound LANE_INPUT_RELIABLE"
        );
        for step in 0..2_100 {
            if step == 1_000 {
                discard.store(true, Ordering::Relaxed);
            }
            now += 10;
            server.update(now);
        }
        assert!(
            server.session().peer(peer).is_none(),
            "server exhausted its timeout after reliable input"
        );
        client.receive(now);
        assert!(
            !client.is_connected(),
            "outbound LANE_INPUT_RELIABLE left startup grace active on the client: last_heard_ms={}, now_ms={now}",
            client.last_heard_ms()
        );
        assert!(std::iter::from_fn(|| client.poll_event()).any(|event| matches!(
            event,
            ClientEvent::Ended(ClientEnd::Disconnected(DisconnectReason::Timeout))
        )));
    }
}
