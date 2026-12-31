// SPDX-License-Identifier: MPL-2.0
//! A dedicated session host and its relay without the ECS (ADR-16167).
//!
//! The host is a `SessionHostDriver` on the game half of a socket behind a symmetric `SimNat`;
//! its `HostRelay` registers relay-only from the control half, so every client plays through a
//! relay allocation. Four `SessionClientDriver`s join by code. Every endpoint drops 3 % of what it
//! sends. Then the host's network is cut until every client has timed out and the host has moved
//! each peer into its grace slot; once the network is back, each client reconnects by code with
//! `reconnect_on` and resumes the same slot.
//!
//! `regia_net`'s own tests pull dev-dependencies that turn `ecs` back on, so this target lives in
//! `regia_net_soak`.
//! `cargo test -p regia_net_soak --no-default-features --test ecs_free_relay_host` is the build
//! without the ECS. Time is a step counter; every wait is a bounded loop on a condition. Nothing
//! sleeps and no assertion reads the wall clock.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use regia_net::model::PeerId;
use regia_net::relay::{NatFiltering, NatMapping, RelayConfig, RelayCore, RelayServer, SimNat};
use regia_net::server_host::{HostRelay, HostRelayOptions, JoinRoute, relay_split};
use regia_net::session::driver::{
    ClientSetup, ConnectOptions, HostSetup, SessionClientDriver, SessionHostDriver,
};
use regia_net::session::{
    ClientSessionState, ContentManifest, HostOptions, ServerSessionEvent, SessionSettings,
};
use regia_net::socket::{DatagramSocket, LoopbackNet, LoopbackSocket};

/// Built with `--no-default-features`, `regia_net` has no ECS half. Referencing this fails the
/// build when that feature is off and `regia_net` still compiled its ECS half.
#[cfg(not(feature = "ecs"))]
const NO_ECS_IN_THIS_BUILD: () = assert!(
    !regia_net::ECS_FEATURE,
    "built with --no-default-features, regia_net has no ECS"
);

const STEP_MS: u64 = 20;
const CLIENTS: usize = 4;
/// Datagrams each endpoint drops of what it sends, per mille.
const LOSS_PER_MILLE: u64 = 30;
const RELAY_IP: [u8; 4] = [192, 0, 2, 1];

/// The content both sides load; the handshake compares its hash.
fn manifest() -> ContentManifest {
    ContentManifest::build("game", "1", 1, 0, &[])
}

fn relay_addr() -> SocketAddr {
    SocketAddr::from((RELAY_IP, 7800))
}

/// A protocol 2 relay on the in-memory network.
fn relay(net: &LoopbackNet) -> RelayServer<LoopbackSocket> {
    let control = net.bind(relay_addr()).expect("bind relay");
    let pool = (0..16u16)
        .map(|i| {
            net.bind(SocketAddr::from((RELAY_IP, 50_000 + i)))
                .expect("bind allocation port")
        })
        .collect();
    RelayServer::from_core(
        control,
        pool,
        RelayCore::with_config(23, [5; 32], RelayConfig::default()),
    )
}

/// A private socket behind a [`SimNat`]: each mapping is a public socket on the NAT's IP; inbound
/// datagrams pass where the NAT's filter lets them.
struct NatSocket {
    net: LoopbackNet,
    nat: SimNat,
    private: SocketAddr,
    public: HashMap<u16, LoopbackSocket>,
}

impl DatagramSocket for NatSocket {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        let public = self.nat.outbound(dest);
        if !self.public.contains_key(&public.port()) {
            let socket = self.net.bind(public)?;
            self.public.insert(public.port(), socket);
        }
        match self.public.get_mut(&public.port()) {
            Some(socket) => socket.send_to(bytes, dest),
            None => Ok(()),
        }
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        let mut ports: Vec<u16> = self.public.keys().copied().collect();
        ports.sort_unstable();
        for port in ports {
            let Some(socket) = self.public.get_mut(&port) else {
                continue;
            };
            while let Some((n, from)) = socket.recv_from(buf)? {
                if self.nat.inbound(from, port) {
                    return Ok(Some((n, from)));
                }
            }
        }
        Ok(None)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.private)
    }
}

/// A socket that drops [`LOSS_PER_MILLE`] of its sends on a seeded sequence, and everything in
/// both directions while `cut` is set.
struct Lossy<S> {
    inner: S,
    rng: u64,
    cut: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
}

impl<S> Lossy<S> {
    fn new(inner: S, seed: u64, cut: &Arc<AtomicBool>, dropped: &Arc<AtomicU64>) -> Self {
        Self {
            inner,
            rng: seed | 1,
            cut: cut.clone(),
            dropped: dropped.clone(),
        }
    }

    fn lose(&mut self) -> bool {
        // xorshift64: a fixed sequence per seed.
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng % 1000 < LOSS_PER_MILLE
    }
}

impl<S: DatagramSocket> DatagramSocket for Lossy<S> {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        if self.cut.load(Ordering::Relaxed) || self.lose() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        self.inner.send_to(bytes, dest)
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        while let Some(got) = self.inner.recv_from(buf)? {
            if !self.cut.load(Ordering::Relaxed) {
                return Ok(Some(got));
            }
        }
        Ok(None)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

struct World {
    net: LoopbackNet,
    relay: RelayServer<LoopbackSocket>,
    host: SessionHostDriver,
    host_relay: HostRelay,
    host_cut: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    host_events: Vec<ServerSessionEvent>,
    clients: Vec<SessionClientDriver>,
    now: u64,
    next_port: u16,
}

impl World {
    fn new() -> Self {
        let net = LoopbackNet::new();
        let relay = relay(&net);
        let host_cut = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let nat = NatSocket {
            net: net.clone(),
            nat: SimNat::new(
                NatMapping::AddressAndPortDependent,
                NatFiltering::AddressAndPortDependent,
                Ipv4Addr::new(198, 51, 100, 7),
            ),
            private: SocketAddr::from(([10, 9, 0, 2], 7777)),
            public: HashMap::new(),
        };
        let mut host_relay = HostRelay::new();
        let relay_at = host_relay
            .prepare(&relay_addr().to_string())
            .expect("a relay address is a relay spec");
        assert_eq!(relay_at, relay_addr());
        let (game_half, control) = relay_split(Lossy::new(nat, 0x5eed, &host_cut, &dropped), relay_at);
        let mut setup = HostSetup::new(SessionSettings::default(), manifest());
        setup.unix_base_s = 1_700_000_000;
        let mut host = SessionHostDriver::host_on(game_half, setup, HostOptions::default()).expect("host");
        assert!(host.is_dedicated());
        assert!(
            host.add_relay_ip(relay_at.ip()),
            "a networked host marks the relay"
        );
        let game_port = host.local_addr().expect("a networked host has an address");
        host_relay
            .start(
                relay_at,
                game_port,
                host.server_key(),
                Some(control),
                HostRelayOptions {
                    relay_only: true,
                    no_port_map: true,
                },
                0,
            )
            .expect("registrar on the game socket");
        Self {
            net,
            relay,
            host,
            host_relay,
            host_cut,
            dropped,
            host_events: Vec::new(),
            clients: Vec::new(),
            now: 0,
            next_port: 5000,
        }
    }

    /// A client socket on its own public address, with the shared loss.
    fn client_socket(&mut self, i: usize) -> Lossy<LoopbackSocket> {
        let port = self.next_port;
        self.next_port += 1;
        let octet = u8::try_from(10 + i).expect("a few clients");
        let socket = self
            .net
            .bind(SocketAddr::from(([203, 0, 113, octet], port)))
            .expect("bind a client socket");
        let never_cut = Arc::new(AtomicBool::new(false));
        Lossy::new(socket, 0xC0FFEE + u64::from(port), &never_cut, &self.dropped)
    }

    fn step(&mut self) {
        self.now += STEP_MS;
        let now = self.now;
        self.host.poll(now);
        while let Some(e) = self.host.core_mut().poll_event() {
            self.host_events.push(e);
        }
        if self.host_relay.pump(now) {
            let report = self.host_relay.report();
            assert_eq!(report.role, "host");
        }
        self.relay.update(now);
        for c in &mut self.clients {
            c.poll(now);
        }
        self.relay.update(now);
    }

    fn run(&mut self, what: &str, steps: u32, mut done: impl FnMut(&Self) -> bool) {
        for _ in 0..steps {
            if done(self) {
                return;
            }
            self.step();
        }
        let states: Vec<_> = self.clients.iter().map(|c| c.state().clone()).collect();
        panic!("{what}: did not happen within {steps} steps; clients {states:?}");
    }

    fn all_in_game(&self) -> bool {
        self.clients.len() == CLIENTS
            && self
                .clients
                .iter()
                .all(|c| *c.state() == ClientSessionState::InGame)
    }

    fn peers(&self, pick: impl Fn(&ServerSessionEvent) -> Option<PeerId>) -> BTreeSet<PeerId> {
        self.host_events.iter().filter_map(pick).collect()
    }
}

#[test]
fn an_ecs_free_host_serves_clients_through_the_relay_and_they_resume_after_the_host_drops() {
    #[cfg(not(feature = "ecs"))]
    let () = NO_ECS_IN_THIS_BUILD;
    let mut w = World::new();
    w.run("the host gets a join code", 500, |w| {
        w.host_relay.join_code().is_some()
    });
    let code = w.host_relay.join_code().expect("code").to_owned();
    assert_eq!(w.host_relay.relay_addr(), Some(relay_addr()));

    for i in 0..CLIENTS {
        let socket = w.client_socket(i);
        let mut setup = ClientSetup::new(SessionSettings::default(), manifest());
        setup.auto_level_ready = true;
        let opts = ConnectOptions {
            player_names: vec![format!("player{i}")],
            ..ConnectOptions::default()
        };
        let client = SessionClientDriver::connect_by_code_on(socket, relay_addr(), &code, setup, opts, w.now)
            .expect("join");
        assert_eq!(client.join_route(), Some(JoinRoute::Resolving));
        w.clients.push(client);
    }
    // A client is in game when it sends its last ready message; the host counts the player once
    // that message arrives, a few steps later.
    w.run("every client is in game on both sides", 3_000, |w| {
        w.all_in_game()
            && w.peers(|e| match e {
                ServerSessionEvent::PlayerJoined { peer, .. } => Some(*peer),
                _ => None,
            })
            .len()
                == CLIENTS
    });
    for c in &w.clients {
        assert!(
            matches!(c.join_route(), Some(JoinRoute::Relayed(_))),
            "a relay-only host is reached through the relay: {:?}",
            c.join_route()
        );
        assert!(c.is_sealed(), "the relayed link is encrypted");
        assert!(
            c.reconnect_token().is_some(),
            "the welcome carried a reconnect token"
        );
    }
    let joined = w.peers(|e| match e {
        ServerSessionEvent::PlayerJoined { peer, .. } => Some(*peer),
        _ => None,
    });
    assert_eq!(joined.len(), CLIENTS, "{:?}", w.host_events);
    assert_eq!(w.host.core().players_in_use(), CLIENTS as u32);
    assert!(
        w.relay.status().allocations >= CLIENTS,
        "every client has an allocation of its own"
    );
    // The session runs under loss: some of what every endpoint sent was dropped.
    let lost_while_joining = w.dropped.load(Ordering::Relaxed);
    assert!(lost_while_joining > 0, "the 3 % loss dropped datagrams");

    // The host drops off the network: every client times out, the host keeps each peer's slot.
    w.host_cut.store(true, Ordering::Relaxed);
    w.run("every client times out", 3_000, |w| {
        w.clients
            .iter()
            .all(|c| matches!(c.state(), ClientSessionState::Disconnected(_)))
    });
    w.run("the host holds every peer's slot", 3_000, |w| {
        w.peers(|e| match e {
            ServerSessionEvent::PlayerDropped { peer, .. } => Some(*peer),
            _ => None,
        })
        .len()
            == CLIENTS
    });
    assert_eq!(
        w.host.core().players_in_use(),
        CLIENTS as u32,
        "a slot in grace still holds its player"
    );

    // The host is back; each client reconnects by the same code on a fresh socket.
    w.host_cut.store(false, Ordering::Relaxed);
    for i in 0..CLIENTS {
        let socket = w.client_socket(i);
        let now = w.now;
        w.clients[i].reconnect_on(socket, now).expect("reconnect");
        assert_eq!(w.clients[i].join_route(), Some(JoinRoute::Resolving));
    }
    w.run("every client is back in game on both sides", 3_000, |w| {
        w.all_in_game()
            && w.peers(|e| match e {
                ServerSessionEvent::PlayerResumed { peer } => Some(*peer),
                _ => None,
            })
            .len()
                >= CLIENTS
    });
    let resumed = w.peers(|e| match e {
        ServerSessionEvent::PlayerResumed { peer } => Some(*peer),
        _ => None,
    });
    assert_eq!(resumed, joined, "every client resumed its own slot");
    let joined_again = w.peers(|e| match e {
        ServerSessionEvent::PlayerJoined { peer, .. } => Some(*peer),
        _ => None,
    });
    assert_eq!(joined_again, joined, "no client came back as a new player");
    assert_eq!(w.host.core().players_in_use(), CLIENTS as u32);
    for c in &w.clients {
        assert!(matches!(c.join_route(), Some(JoinRoute::Relayed(_))));
    }
    assert!(w.dropped.load(Ordering::Relaxed) > lost_while_joining);
}
