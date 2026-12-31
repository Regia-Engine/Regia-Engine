// SPDX-License-Identifier: MPL-2.0
//! Per-peer send pacing at an application-chosen rate and burst depth
//! ([`NetServer::set_peer_pacing`], ADR-16453), in process: the in-memory network and a 1 ms
//! step clock. Nothing sleeps and nothing reads the wall clock.
//!
//! - One peer paced at 64 KiB/s with a 16 KiB burst receives a 1 MiB reliable message in
//!   15-17 s of simulated time, while an unpaced peer of the same server receives its copy at
//!   line rate. The paced peer's packet bodies never pass `burst + rate x elapsed` (plus one
//!   packet: control traffic may leave the bucket one packet in debt).
//! - The same limit holds with the rate controller on: the tighter of the two paces the peer.
//! - Clearing the limit restores the ordinary policy at once.
//! - Under loss, repairs keep flowing inside the limit.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use regia_net::prelude::*;
use regia_net::{LinkStats, LoopbackSocket, PeerPacing};

/// One clock step, milliseconds.
const STEP_MS: u64 = 1;
/// The paced rate: 64 KiB/s.
const RATE: u32 = 64 * 1024;
/// The paced burst depth: 16 KiB.
const BURST: u32 = 16 * 1024;
/// The large reliable message: 1 MiB.
const MIB: usize = 1024 * 1024;
/// The largest packet body (`LinkConfig::max_packet_bytes` default): control traffic may take the
/// bucket at most this far into debt.
const PACKET: u64 = 1_200;

#[derive(Debug)]
struct Game;

#[derive(Debug, Clone, PartialEq)]
enum Msg {
    /// A blob of bytes; its first byte names it.
    Blob(Vec<u8>),
}

impl NetCodec for Msg {
    fn encode(&self, w: &mut WireWriter) {
        match self {
            Msg::Blob(bytes) => {
                w.u8(0);
                w.raw(bytes);
            }
        }
    }

    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        match r.u8()? {
            0 => {
                let n = r.remaining();
                Ok(Msg::Blob(r.take(n)?.to_vec()))
            }
            _ => Err(WireError::Invalid("msg tag")),
        }
    }
}

impl NetGame for Game {
    type Message = Msg;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.peer_pacing";
    const PROTOCOL_VERSION: u32 = 1;
}

type Server = NetServer<Game, LoopbackSocket>;
type Client = NetClient<Game, LoopbackSocket>;

fn server_addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], 7777))
}

fn client_addr(k: u8) -> SocketAddr {
    SocketAddr::from(([10, 0, 1, k + 1], 5000))
}

/// A seeded lossy profile, one direction: 5 ms delay and `loss` of the datagrams.
fn lossy(seed: u64, loss: f64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed,
        loss,
        delay_ms: 5,
        ..ConditionerConfig::default()
    }
}

/// The link both ends use: room for the 1 MiB message, the rate controller as `rate`.
fn link(rate: bool) -> regia_net::LinkConfig {
    let mut link = regia_net::LinkConfig {
        max_reliable_message_bytes: 2 * MIB,
        ..regia_net::LinkConfig::default()
    };
    link.rate.enabled = rate;
    link
}

struct Rig {
    _net: LoopbackNet,
    server: Server,
    clients: Vec<Client>,
    /// Server-side peer ids by client index.
    ids: BTreeMap<usize, PeerId>,
    clock: TickClock,
    now: u64,
    /// When each client (by index) received a blob, and its length.
    arrived: BTreeMap<usize, (u64, usize)>,
}

fn rig(clients: usize, rate: bool, loss: f64) -> Rig {
    let net = LoopbackNet::new();
    let conditioner = if loss > 0.0 {
        lossy(1, loss)
    } else {
        ConditionerConfig::default()
    };
    let config = ServerConfig {
        tick_rate_hz: 60,
        conditioner,
        link: link(rate),
        ..ServerConfig::default()
    };
    let server = NetServer::with_secret(net.bind(server_addr()).expect("bind server"), config, [7; 32]);
    let clients = (0..clients)
        .map(|k| {
            let config = ClientConfig {
                name: format!("p{k}"),
                conditioner: if loss > 0.0 {
                    lossy(100 + k as u64, loss)
                } else {
                    ConditionerConfig::default()
                },
                link: link(rate),
                ..ClientConfig::default()
            };
            let socket = net.bind(client_addr(k as u8)).expect("bind client");
            NetClient::connect(socket, server_addr(), config, &()).expect("join fits")
        })
        .collect();
    Rig {
        _net: net,
        server,
        clients,
        ids: BTreeMap::new(),
        clock: TickClock::new(60, 4),
        now: 0,
        arrived: BTreeMap::new(),
    }
}

impl Rig {
    /// One 1 ms step: every client and the server receive and flush; the server ticks at 60 Hz.
    fn step(&mut self) {
        self.now += STEP_MS;
        let now = self.now;
        for (k, client) in self.clients.iter_mut().enumerate() {
            client.receive(now);
            while let Some(event) = client.poll_event() {
                if let ClientEvent::Message {
                    message: Msg::Blob(bytes),
                    ..
                } = event
                {
                    self.arrived.entry(k).or_insert((now, bytes.len()));
                }
            }
            client.flush(now);
        }
        self.server.receive(now);
        while let Some(event) = self.server.poll_event() {
            if let ServerEvent::PeerJoined { peer, name, .. } = event {
                let k: usize = name[1..].parse().expect("name");
                self.ids.insert(k, peer);
            }
        }
        for _ in 0..self.clock.advance(STEP_MS) {
            self.server.advance_tick(|_, _| {});
        }
        self.server.flush(now);
    }

    fn run_until(&mut self, until_ms: u64) {
        while self.now < until_ms {
            self.step();
        }
    }

    fn join_all(&mut self) {
        self.run_until(2_000);
        assert!(
            self.clients.iter().all(|c| c.is_connected()) && self.ids.len() == self.clients.len(),
            "every client joined"
        );
    }

    fn peer(&self, k: usize) -> PeerId {
        self.ids[&k]
    }

    /// The server's link counters for client `k`.
    fn link(&self, k: usize) -> LinkStats {
        self.server
            .session()
            .peer(self.peer(k))
            .expect("peer joined")
            .link
    }
}

/// The bound a paced sender keeps: `burst + rate x elapsed`, plus one packet of debt.
fn bound(elapsed_ms: u64) -> u64 {
    u64::from(BURST) + u64::from(RATE) * elapsed_ms / 1_000 + PACKET
}

/// Paces client 0 at [`RATE`] / [`BURST`], sends 1 MiB to every client, and runs until all of
/// them received it (or 30 s): (when each arrived after the send, ms; the largest excess of the
/// paced peer's packet bodies over the bound, which must stay at or below 0).
fn paced_megabyte(rate: bool) -> (BTreeMap<usize, u64>, i64, Rig) {
    let mut r = rig(2, rate, 0.0);
    r.join_all();
    let a = r.peer(0);
    let pacing = PeerPacing {
        bytes_per_second: RATE,
        burst_bytes: BURST,
    };
    r.server.set_peer_pacing(a, Some(pacing)).expect("peer is known");
    assert_eq!(r.server.peer_pacing(a), Some(pacing));
    let t0 = r.now;
    let sent0 = r.link(0).bytes_sent;
    let blob = Msg::Blob(vec![0x5A; MIB - 1]);
    for k in 0..2 {
        r.server
            .send(r.peer(k), Channel::GAME_RPC, &blob)
            .expect("the message fits");
    }
    let mut worst = i64::MIN;
    while r.arrived.len() < 2 && r.now < t0 + 30_000 {
        r.step();
        let sent = r.link(0).bytes_sent - sent0;
        worst = worst.max(sent as i64 - bound(r.now - t0) as i64);
    }
    for (k, (_, len)) in &r.arrived {
        assert_eq!(*len, MIB - 1, "client {k} received the whole blob");
    }
    let at = r.arrived.iter().map(|(k, (t, _))| (*k, t - t0)).collect();
    (at, worst, r)
}

fn check_paced_megabyte(rate: bool) {
    let (at, worst, r) = paced_megabyte(rate);
    let stats = r.link(0);
    println!(
        "rate controller {rate}: paced peer {:?} ms, unpaced peer {:?} ms; worst excess over the bound {worst} B; paced_bytes {} pacing_delay_ms {}",
        at.get(&0),
        at.get(&1),
        stats.paced_bytes,
        stats.pacing_delay_ms
    );
    let paced = *at
        .get(&0)
        .expect("the paced peer received the message within 30 s");
    let unpaced = *at.get(&1).expect("the unpaced peer received the message");
    assert!(
        (15_000..=17_000).contains(&paced),
        "1 MiB at 64 KiB/s with a 16 KiB burst arrived after {paced} ms (bar 15,000-17,000)"
    );
    assert!(
        unpaced * 5 < paced,
        "the unpaced peer got its copy at line rate: {unpaced} ms vs the paced {paced} ms"
    );
    assert!(
        worst <= 0,
        "the paced peer's packet bodies passed burst + rate x elapsed + one packet by {worst} B"
    );
    // The status counts what the limit counts: packet bodies.
    assert!(
        stats.paced_bytes >= MIB as u64,
        "paced_bytes counts the message's bodies: {}",
        stats.paced_bytes
    );
    assert!(
        stats.pacing_delay_ms > 10_000,
        "data waited on the limit most of the transfer: {} ms",
        stats.pacing_delay_ms
    );
    assert_eq!(
        stats.pacing,
        Some(PeerPacing {
            bytes_per_second: RATE,
            burst_bytes: BURST
        })
    );
    // The unpaced peer is untouched.
    let other = r.link(1);
    assert_eq!(other.pacing, None);
    assert_eq!(other.paced_bytes, 0);
    assert_eq!(other.pacing_delay_ms, 0);
}

#[test]
fn a_paced_peer_gets_one_mebibyte_in_15_to_17_s_while_an_unpaced_peer_gets_line_rate() {
    check_paced_megabyte(false);
}

#[test]
fn with_the_rate_controller_on_the_tighter_limit_paces_the_peer() {
    check_paced_megabyte(true);
}

#[test]
fn clearing_the_limit_restores_the_ordinary_policy() {
    let mut r = rig(1, false, 0.0);
    r.join_all();
    let a = r.peer(0);
    let pacing = PeerPacing {
        bytes_per_second: RATE,
        burst_bytes: BURST,
    };
    r.server.set_peer_pacing(a, Some(pacing)).expect("peer is known");
    let t0 = r.now;
    // 512 KiB: about 8 s at the paced rate.
    r.server
        .send(a, Channel::GAME_RPC, &Msg::Blob(vec![1; MIB / 2]))
        .expect("the message fits");
    r.run_until(t0 + 1_000);
    assert!(r.arrived.is_empty(), "still paced after 1 s");
    r.server.set_peer_pacing(a, None).expect("peer is known");
    assert_eq!(r.server.peer_pacing(a), None);
    let cleared = r.now;
    while r.arrived.is_empty() && r.now < t0 + 30_000 {
        r.step();
    }
    let (at, _) = r.arrived[&0];
    println!(
        "cleared at {} ms; arrived {} ms after the clear",
        cleared - t0,
        at - cleared
    );
    assert!(
        at - cleared < 1_000,
        "after the clear the rest left at line rate: {} ms",
        at - cleared
    );
    let stats = r.link(0);
    assert_eq!(stats.pacing, None);
    // An unknown peer is refused.
    assert!(r.server.set_peer_pacing(PeerId(9_999), Some(pacing)).is_err());
}

#[test]
fn repairs_continue_inside_the_limit_under_loss() {
    // 5 % loss each way: 256 KiB at 64 KiB/s needs about 4 s plus its repairs.
    let mut r = rig(1, false, 0.05);
    r.join_all();
    let a = r.peer(0);
    r.server
        .set_peer_pacing(
            a,
            Some(PeerPacing {
                bytes_per_second: RATE,
                burst_bytes: BURST,
            }),
        )
        .expect("peer is known");
    let t0 = r.now;
    let base = r.link(0);
    r.server
        .send(a, Channel::GAME_RPC, &Msg::Blob(vec![2; MIB / 4]))
        .expect("the message fits");
    let mut worst = i64::MIN;
    while r.arrived.is_empty() && r.now < t0 + 30_000 {
        r.step();
        let sent = r.link(0).bytes_sent - base.bytes_sent;
        worst = worst.max(sent as i64 - bound(r.now - t0) as i64);
    }
    let stats = r.link(0);
    let resends = stats.reliable_resends - base.reliable_resends;
    println!(
        "lossy: arrived {:?}; resends {resends}; worst excess {worst} B",
        r.arrived.get(&0).map(|(t, _)| t - t0)
    );
    let (at, len) = *r.arrived.get(&0).expect("the message arrived under loss");
    assert_eq!(len, MIB / 4);
    assert!(resends > 0, "the lossy path needed repairs");
    assert!(
        worst <= 0,
        "repairs stayed inside burst + rate x elapsed + one packet (excess {worst} B)"
    );
    // The bodies of 256 KiB and its repairs at 64 KiB/s, with room for the repair round trips.
    assert!(at - t0 <= 8_000, "arrived after {} ms (bar 8,000)", at - t0);
}
