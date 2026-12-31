// SPDX-License-Identifier: MPL-2.0
//! The server-wide flush budget (`ServerConfig::flush_budget`, ADR-16964), in process: 40 clients
//! on the in-memory network, a stepped clock, and a tap on the server's socket that records every
//! datagram it is handed. Nothing sleeps and nothing reads the wall clock.
//!
//! - 40 peers with 100 KiB each stay under the budget in every window and receive every byte,
//!   where the same server without a budget writes several times as much in one flush.
//! - The same traffic gives the same datagrams in the same order.
//! - A budget too small for one packet per peer still serves every peer in turn.
//! - Calls between the ticks drain what one tick's fan-out left over.
//! - A budget nothing reaches changes no datagram.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use regia_net::prelude::*;
use regia_net::{FlushBudget, FlushBudgetStatus, LoopbackSocket};

/// The players of the match.
const PEERS: usize = 40;
/// The budget's window, and the test's clock step, milliseconds.
const WINDOW_MS: u64 = 5;
/// The budget of the large match: 64 KiB per window.
const BUDGET: usize = 64 * 1024;

#[derive(Debug)]
struct Game;

#[derive(Debug, Clone, PartialEq)]
struct Blob(Vec<u8>);

impl NetCodec for Blob {
    fn encode(&self, w: &mut WireWriter) {
        w.raw(&self.0);
    }

    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let n = r.remaining();
        Ok(Self(r.take(n)?.to_vec()))
    }
}

impl NetGame for Game {
    type Message = Blob;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.flush_budget";
    const PROTOCOL_VERSION: u32 = 1;
}

/// Destination and size of every datagram the server sent since the last look.
type Sent = Arc<Mutex<Vec<(SocketAddr, usize)>>>;

/// The server's socket with a record of what it was handed.
struct Tap {
    inner: LoopbackSocket,
    sent: Sent,
}

impl DatagramSocket for Tap {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        self.sent.lock().expect("tap").push((dest, bytes.len()));
        self.inner.send_to(bytes, dest)
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        self.inner.recv_from(buf)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

fn server_addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], 7777))
}

fn client_addr(k: usize) -> SocketAddr {
    SocketAddr::from(([10, 0, 1, k as u8 + 1], 5000))
}

/// The bytes client `k` is to receive: its own, so a mix-up between peers shows.
fn blob(k: usize, len: usize) -> Blob {
    Blob((0..len).map(|i| (i.wrapping_mul(31) + k) as u8).collect())
}

struct Rig {
    _net: LoopbackNet,
    server: NetServer<Game, Tap>,
    clients: Vec<NetClient<Game, LoopbackSocket>>,
    ids: BTreeMap<usize, PeerId>,
    clock: TickClock,
    now: u64,
    sent: Sent,
    arrived: BTreeMap<usize, Vec<u8>>,
}

fn rig(flush_budget: FlushBudget) -> Rig {
    let net = LoopbackNet::new();
    let sent = Sent::default();
    let config = ServerConfig {
        max_peers: PEERS,
        tick_rate_hz: 60,
        flush_budget,
        ..ServerConfig::default()
    };
    let socket = Tap {
        inner: net.bind(server_addr()).expect("bind server"),
        sent: sent.clone(),
    };
    let server = NetServer::with_secret(socket, config, [7; 32]);
    let clients = (0..PEERS)
        .map(|k| {
            let config = ClientConfig {
                name: format!("p{k}"),
                ..ClientConfig::default()
            };
            let socket = net.bind(client_addr(k)).expect("bind client");
            NetClient::connect(socket, server_addr(), config, &()).expect("join fits")
        })
        .collect();
    let mut rig = Rig {
        _net: net,
        server,
        clients,
        ids: BTreeMap::new(),
        clock: TickClock::new(60, 4),
        now: 0,
        sent,
        arrived: BTreeMap::new(),
    };
    while rig.now < 3_000 {
        rig.step(true);
    }
    assert_eq!(rig.ids.len(), PEERS, "every client joined");
    rig
}

impl Rig {
    /// One clock step: the clients, then the server, which flushes when `flush` says so. Returns
    /// what the server's socket was handed.
    fn step(&mut self, flush: bool) -> Vec<(SocketAddr, usize)> {
        self.now += WINDOW_MS;
        let now = self.now;
        for (k, client) in self.clients.iter_mut().enumerate() {
            client.receive(now);
            while let Some(event) = client.poll_event() {
                if let ClientEvent::Message {
                    message: Blob(bytes), ..
                } = event
                {
                    self.arrived.insert(k, bytes);
                }
            }
            client.flush(now);
        }
        self.server.receive(now);
        while let Some(event) = self.server.poll_event() {
            if let ServerEvent::PeerJoined { peer, name, .. } = event {
                self.ids.insert(name[1..].parse().expect("name"), peer);
            }
        }
        for _ in 0..self.clock.advance(WINDOW_MS) {
            self.server.advance_tick(|_, _| {});
        }
        if flush {
            self.sent.lock().expect("tap").clear();
            self.server.flush(now);
        }
        std::mem::take(&mut *self.sent.lock().expect("tap"))
    }

    fn send_blobs(&mut self, len: usize) {
        for (k, peer) in &self.ids {
            self.server
                .send(*peer, Channel::GAME_RPC, &blob(*k, len))
                .expect("the message fits");
        }
    }

    fn budget_status(&self) -> FlushBudgetStatus {
        self.server
            .status()
            .flush_budget
            .expect("the status lists the budget while it is on")
    }

    /// Steps until every client holds its blob of `len` bytes; the datagrams of each flush.
    fn deliver(&mut self, len: usize) -> Vec<Vec<(SocketAddr, usize)>> {
        self.send_blobs(len);
        let end = self.now + 60_000;
        let mut flushes = Vec::new();
        while self.arrived.len() < PEERS && self.now < end {
            flushes.push(self.step(true));
        }
        for k in 0..PEERS {
            assert_eq!(
                self.arrived.get(&k).map(Vec::as_slice),
                Some(blob(k, len).0.as_slice()),
                "client {k} received every byte of its own message"
            );
        }
        flushes
    }
}

fn budget(bytes_per_window: usize) -> FlushBudget {
    FlushBudget {
        bytes_per_window,
        window_ms: WINDOW_MS,
    }
}

fn bytes(flush: &[(SocketAddr, usize)]) -> usize {
    flush.iter().map(|(_, len)| len).sum()
}

#[test]
fn forty_peers_with_100_kib_each_stay_under_the_budget_and_get_every_byte() {
    let mut free = rig(FlushBudget::default());
    let unlimited = free.deliver(100 * 1024);
    let largest = unlimited.iter().map(|f| bytes(f)).max().unwrap_or(0);
    assert!(
        largest > 2 * BUDGET,
        "without a budget one flush writes far more than the budget: {largest} B"
    );
    assert_eq!(free.server.status().flush_budget, None);

    let mut r = rig(budget(BUDGET));
    let flushes = r.deliver(100 * 1024);
    let largest = flushes.iter().map(|f| bytes(f)).max().unwrap_or(0);
    println!("largest flush {largest} B of {BUDGET}, {} flushes", flushes.len());
    assert!(largest <= BUDGET, "a flush wrote {largest} B, over {BUDGET}");
    assert!(
        largest > BUDGET * 9 / 10,
        "the budget is used while data waits: {largest} B of {BUDGET}"
    );
    let status = r.budget_status();
    assert_eq!(status.bytes_per_window, BUDGET);
    assert_eq!(status.peak_window_bytes, largest);
    assert!(status.deferrals > 0, "peers waited for a window");
    // Waiting for a window is not a socket drop.
    assert_eq!(r.server.status().totals.socket_drops, 0);
}

#[test]
fn the_same_traffic_gives_the_same_datagrams_in_the_same_order() {
    let trace = || rig(budget(BUDGET)).deliver(20 * 1024);
    assert_eq!(trace(), trace());
}

#[test]
fn a_budget_below_one_packet_per_peer_serves_every_peer_in_turn() {
    // Ten packets per window for forty peers.
    let mut r = rig(budget(12 * 1024));
    r.send_blobs(8 * 1024);
    let mut served = BTreeSet::new();
    for _ in 0..5 {
        let flush = r.step(true);
        assert!(bytes(&flush) <= 12 * 1024);
        served.extend(flush.iter().filter(|(_, len)| *len > 1_000).map(|(to, _)| *to));
    }
    assert_eq!(served.len(), PEERS, "five windows reach all forty peers");
}

#[test]
fn calls_between_the_ticks_send_what_one_flush_left_over() {
    const LEN: usize = 4 * 1024;
    let mut r = rig(budget(BUDGET));
    r.send_blobs(LEN);
    let first = bytes(&r.step(true));
    assert!(first <= BUDGET);
    assert!(r.budget_status().waiting_peers > 0, "one window is not enough");
    let mut windows = 1;
    while let Some(at) = r.server.next_spread_release_ms() {
        assert_eq!(at, r.now + WINDOW_MS, "the next window starts when this one ends");
        assert_eq!(r.server.release_spread(at - 1), 0, "not before the window ends");
        r.now = at;
        assert!(r.server.release_spread(at) > 0);
        let sent = bytes(&std::mem::take(&mut *r.sent.lock().expect("tap")));
        assert!(sent <= BUDGET, "a window wrote {sent} B, over {BUDGET}");
        windows += 1;
        assert!(windows < 10, "the fan-out of {} B drains", LEN * PEERS);
    }
    // No further flush: the clients only read what the windows carried.
    r.step(false);
    assert_eq!(
        r.arrived.len(),
        PEERS,
        "every client has its message after {windows} windows"
    );
}

#[test]
fn a_budget_nothing_reaches_changes_no_datagram() {
    let without = rig(FlushBudget::default()).deliver(20 * 1024);
    let with = rig(budget(1 << 30)).deliver(20 * 1024);
    assert_eq!(without, with);
}
