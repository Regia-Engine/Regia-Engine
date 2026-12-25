// SPDX-License-Identifier: MPL-2.0
//! Reliable messages across a host migration (spec 120 § 10.5, ADR-16169), through the public
//! API only, on a fixed-step simulated clock.
//!
//! The migration runs are an ECS-free client-server match: 8 clients, a world of 200 units, each
//! client sending a steady stream of game commands and chat lines, the host sending each client
//! a stream of its own. The real `JournalHost` keeps two successors warm through
//! `DeliveryShadow`; the real hand-off state machines detect the loss; each client drives its
//! side with `ClientMigrationPump`. The links are modelled reliable ordered streams: 3 % loss per
//! leg with retransmission, 50 ms one way per leg (100 ms round trip direct, two legs through the
//! relay), a send window that pushes back. The host is killed mid-stream; the test asserts that
//! every message either reached the surviving world or client exactly once or was reported lost
//! to the game, and prints the time-to-resume percentiles (simulated milliseconds).
//!
//! Runs with both default features and `--no-default-features` (`regia_net` core only).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;

use regia_net::handoff::pump::{ClientMigrationPump, PumpConfig, Routed};
use regia_net::handoff::reliable::{
    DeliveryLedger, DeliveryShadow, Direction, Durable, ReliableClient, ReliableConfig, ReliableError,
    ReliableEvent, ReliableHost, fuzz_reliable, fuzz_reliable_fixture, is_reliable_payload,
};
use regia_net::handoff::{HandoffAction, HandoffClient, HandoffConfig, HandoffHost, HostLink};
use regia_net::migration::{
    Candidate, JournalConfig, JournalHost, JournalSuccessor, ShadowWorld, WorldDigest,
};
use regia_net::{PeerId, SendError, ServerIdentity};

const CLIENTS: u32 = 8;
const UNITS: usize = 200;
const TICK_HZ: u64 = 30;
const LOSS_PER_MILLE: u64 = 30;
const ONE_WAY_MS: u64 = 50;
const RTO_MS: u64 = 200;
const WINDOW: usize = 64;
/// A connection opened at resume starts at the initial congestion window of ten datagrams
/// (RFC 9002 § 7.2), so the catch-up burst meets backpressure.
const INITIAL_WINDOW: usize = 10;

fn next(rng: &mut u64) -> u64 {
    *rng ^= *rng << 13;
    *rng ^= *rng >> 7;
    *rng ^= *rng << 17;
    *rng
}

fn chance(rng: &mut u64, per_mille: u64) -> bool {
    next(rng) % 1000 < per_mille
}

// ---------------------------------------------------------------------------------------------
// The world: 200 units moved by game commands, and per client the newest message id applied.
// Every message is applied in its sender's order; any other order is recorded as an anomaly.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Units {
    tick: u64,
    pos: Vec<u32>,
    last: BTreeMap<u8, u32>,
    chats: u32,
    anomalies: Vec<(u8, u32, u32)>,
}

impl Units {
    fn new() -> Self {
        Self {
            pos: (0..UNITS as u32).collect(),
            ..Self::default()
        }
    }

    /// `inputs`: the messages taken this tick, each `[len u16][body]`; a body is
    /// `[client u8][id u32][kind u8][unit u8][delta u8]` and, for a chat line, text after it.
    fn step(&mut self, tick: u64, inputs: &[u8]) -> Result<(), String> {
        self.tick = tick;
        let mut at = 0;
        while at < inputs.len() {
            let len = usize::from(u16::from_le_bytes([inputs[at], inputs[at + 1]]));
            let body = inputs.get(at + 2..at + 2 + len).ok_or("truncated inputs")?;
            at += 2 + len;
            let client = body[0];
            let id = u32::from_le_bytes([body[1], body[2], body[3], body[4]]);
            let last = self.last.entry(client).or_insert(0);
            if id != *last + 1 {
                self.anomalies.push((client, *last, id));
            }
            *last = (*last).max(id);
            match body[5] {
                0 => self.chats += 1,
                _ => {
                    let unit = usize::from(body[6]) % UNITS;
                    self.pos[unit] = self.pos[unit].wrapping_mul(31).wrapping_add(u32::from(body[7]));
                }
            }
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.tick.to_le_bytes());
        for p in &self.pos {
            out.extend_from_slice(&p.to_le_bytes());
        }
        out.extend_from_slice(&self.chats.to_le_bytes());
        out.push(self.last.len() as u8);
        for (c, l) in &self.last {
            out.push(*c);
            out.extend_from_slice(&l.to_le_bytes());
        }
        out.push(self.anomalies.len().min(255) as u8);
        for (c, a, b) in self.anomalies.iter().take(255) {
            out.push(*c);
            out.extend_from_slice(&a.to_le_bytes());
            out.extend_from_slice(&b.to_le_bytes());
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut r = bytes;
        let mut take = |n: usize| -> Result<&[u8], String> {
            if r.len() < n {
                return Err("truncated world".into());
            }
            let (a, b) = r.split_at(n);
            r = b;
            Ok(a)
        };
        let u32_of = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let tick = u64::from_le_bytes(take(8)?.try_into().map_err(|_| "tick")?);
        let mut pos = Vec::with_capacity(UNITS);
        for _ in 0..UNITS {
            pos.push(u32_of(take(4)?));
        }
        let chats = u32_of(take(4)?);
        let mut last = BTreeMap::new();
        for _ in 0..take(1)?[0] {
            let c = take(1)?[0];
            last.insert(c, u32_of(take(4)?));
        }
        let mut anomalies = Vec::new();
        for _ in 0..take(1)?[0] {
            let c = take(1)?[0];
            let a = u32_of(take(4)?);
            anomalies.push((c, a, u32_of(take(4)?)));
        }
        Ok(Self {
            tick,
            pos,
            last,
            chats,
            anomalies,
        })
    }

    fn world_digest(&self) -> WorldDigest {
        let mut d = [0u8; 32];
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for (i, b) in self.encode().iter().enumerate() {
            h = (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
            d[i % 32] ^= (h >> 24) as u8;
        }
        d
    }
}

impl ShadowWorld for Units {
    fn load_full(&mut self, _tick: u64, bytes: &[u8]) -> Result<(), String> {
        *self = Self::decode(bytes)?;
        Ok(())
    }

    fn apply(&mut self, tick: u64, inputs: &[u8], _events: &[u8]) -> Result<(), String> {
        self.step(tick, inputs)
    }

    fn digest(&self) -> WorldDigest {
        self.world_digest()
    }
}

// ---------------------------------------------------------------------------------------------
// A modelled reliable ordered link: each send's copies are lost with LOSS_PER_MILLE per leg and
// retransmitted every RTO_MS; delivery keeps the send order. A cut sender delivers only the
// copies that got through before the cut.
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
struct Link {
    legs: u64,
    window: usize,
    cut_at: Option<u64>,
    last_due: u64,
    queue: VecDeque<(u64, Vec<u8>)>,
}

impl Link {
    fn new(legs: u64) -> Self {
        Self {
            legs,
            window: if legs == 0 { usize::MAX } else { WINDOW },
            cut_at: None,
            last_due: 0,
            queue: VecDeque::new(),
        }
    }

    fn with_window(mut self, window: usize) -> Self {
        self.window = window;
        self
    }

    fn send(&mut self, now: u64, bytes: &[u8], rng: &mut u64) -> Result<(), SendError> {
        if self.queue.len() >= self.window {
            return Err(SendError::Backpressure(self.queue.len()));
        }
        let mut at = now;
        for _ in 0..30 {
            let mut lost = false;
            for _ in 0..self.legs {
                lost |= chance(rng, LOSS_PER_MILLE);
            }
            if !lost {
                break;
            }
            at += RTO_MS;
        }
        if self.cut_at.is_some_and(|cut| at >= cut) {
            return Ok(());
        }
        let due = (at + self.legs * ONE_WAY_MS).max(self.last_due);
        self.last_due = due;
        self.queue.push_back((due, bytes.to_vec()));
        Ok(())
    }

    fn recv(&mut self, now: u64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while self.queue.front().is_some_and(|(due, _)| *due <= now) {
            if let Some((_, b)) = self.queue.pop_front() {
                out.push(b);
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// The match.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Scenario {
    seed: u64,
    relay: bool,
    retained: usize,
    /// How long before the host dies its links to the players fail (0: together). Messages sent
    /// in that stretch reach the successor's ledger but no player.
    players_cut_early_ms: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    Old,
    Connecting { from: u64 },
    Switched,
}

struct Client {
    peer: u32,
    reliable: ReliableClient,
    handoff: HandoffClient,
    pump: ClientMigrationPump,
    shadow: Option<JournalSuccessor<DeliveryShadow<Units>>>,
    up: Link,
    down: Link,
    journal_down: Link,
    ack_up: Link,
    phase: Phase,
    sent: u32,
    got1: BTreeMap<u64, u32>,
    got2: Vec<u64>,
    lost: Vec<(u64, u64)>,
    rewound: Vec<(u64, u64)>,
    /// Old-host messages that reached this client from the new host.
    redelivered: u64,
    resume_ms: Option<u64>,
}

struct Host {
    world: Units,
    reliable: ReliableHost,
    journal: Option<JournalHost>,
    sent: BTreeMap<u32, u64>,
    epoch: u8,
}

struct Sim {
    sc: Scenario,
    tick: u64,
    now: u64,
    rng: u64,
    kill_ms: u64,
    stop_ms: u64,
    host: Option<Host>,
    old_sent: BTreeMap<u32, u64>,
    promoted_ledger: Option<DeliveryLedger>,
    host_events: Vec<ReliableEvent>,
    clients: Vec<Client>,
}

fn identity(seed: u8) -> ServerIdentity {
    ServerIdentity::derived(&[seed; 32]).expect("key pair")
}

fn addr(last: u8) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, last], 5000))
}

fn candidate(peer: u32) -> Candidate {
    Candidate {
        peer: PeerId(peer),
        rtt_ms: 100.0,
        jitter_ms: 2.0,
        loss_fraction: 0.03,
        interrupted: false,
        allowance_bytes_per_s: Some(4 * 1024 * 1024),
    }
}

fn host_body(epoch: u8, id: u64) -> Vec<u8> {
    let mut b = vec![epoch];
    b.extend_from_slice(&id.to_le_bytes());
    b.extend_from_slice(&[0xA5; 16]);
    b
}

fn in_ranges(ranges: &[(u64, u64)], id: u64) -> bool {
    ranges.iter().any(|(f, l)| *f <= id && id <= *l)
}

impl Sim {
    fn new(sc: Scenario) -> Self {
        let config = ReliableConfig {
            max_retained_bytes: sc.retained,
            ..ReliableConfig::default()
        };
        let legs = if sc.relay { 2 } else { 1 };
        let kill_ms = 4_000 + (sc.seed % 7) * 37;
        let players_cut = (sc.players_cut_early_ms > 0).then(|| kill_ms - sc.players_cut_early_ms);
        let mut handoff_host = HandoffHost::with_secret(HandoffConfig::default(), [21; 32]);
        let peers: Vec<(PeerId, SocketAddr)> =
            (1..=CLIENTS).map(|i| (PeerId(i), addr(10 + i as u8))).collect();
        handoff_host.set_peers(&peers);
        handoff_host.set_successors(&[PeerId(1), PeerId(2)]);
        let mut reliable = ReliableHost::new(config);
        let mut clients: Vec<Client> = (1..=CLIENTS)
            .map(|i| {
                reliable.add_peer(PeerId(i)).expect("room");
                let mut handoff =
                    HandoffClient::new(HandoffConfig::default()).with_identity(identity(i as u8));
                if i <= 2 {
                    handoff = handoff.with_port(0);
                }
                handoff.set_peer(PeerId(i));
                Client {
                    peer: i,
                    reliable: ReliableClient::new(config),
                    handoff,
                    pump: ClientMigrationPump::new(PumpConfig::default()),
                    shadow: (i <= 2).then(|| JournalSuccessor::new(DeliveryShadow::new(Units::new()))),
                    up: Link::new(legs),
                    down: Link {
                        cut_at: players_cut,
                        ..Link::new(legs)
                    },
                    journal_down: Link::new(legs),
                    ack_up: Link::new(legs),
                    phase: Phase::Old,
                    sent: 0,
                    got1: BTreeMap::new(),
                    got2: Vec::new(),
                    lost: Vec::new(),
                    rewound: Vec::new(),
                    redelivered: 0,
                    resume_ms: None,
                }
            })
            .collect();
        for c in clients.iter_mut().take(2) {
            assert!(c.handoff.set_appointed(true));
            let announcement = c.handoff.poll_out().expect("announcement");
            handoff_host
                .on_payload(PeerId(c.peer), &announcement)
                .expect("announce");
        }
        for out in handoff_host.poll() {
            clients[out.peer.0 as usize - 1]
                .handoff
                .on_payload(&out.bytes)
                .expect("roster or grant");
        }
        let journal = JournalHost::new(JournalConfig {
            tick_hz: TICK_HZ as u32,
            ..JournalConfig::default()
        });
        Self {
            sc,
            tick: 0,
            now: 0,
            rng: sc.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            kill_ms,
            stop_ms: 10_000,
            host: Some(Host {
                world: Units::new(),
                reliable,
                journal: Some(journal),
                sent: BTreeMap::new(),
                epoch: 1,
            }),
            old_sent: BTreeMap::new(),
            promoted_ledger: None,
            host_events: Vec::new(),
            clients,
        }
    }

    fn legs(&self) -> u64 {
        if self.sc.relay { 2 } else { 1 }
    }

    fn run(&mut self) {
        while self.now < 14_000 {
            self.step();
        }
    }

    fn step(&mut self) {
        self.tick += 1;
        self.now = self.tick * 1000 / TICK_HZ;
        let now = self.now;
        if now >= self.kill_ms && self.host.as_ref().is_some_and(|h| h.epoch == 1) {
            self.kill();
        }
        self.generate();
        self.step_host();
        self.step_shadows();
        self.step_clients();
    }

    /// Each client sends a game command on about half the ticks and a chat line now and then.
    fn generate(&mut self) {
        if self.now >= self.stop_ms {
            return;
        }
        let rng = &mut self.rng;
        for c in &mut self.clients {
            for (kind, per_mille) in [(1u8, 500u64), (0u8, 60u64)] {
                if !chance(rng, per_mille) {
                    continue;
                }
                let id = c.sent + 1;
                let mut body = vec![c.peer as u8];
                body.extend_from_slice(&id.to_le_bytes());
                body.extend_from_slice(&[kind, next(rng) as u8, next(rng) as u8]);
                if kind == 0 {
                    body.extend_from_slice(b"chat line, twenty-four b");
                }
                match c.reliable.send(&body) {
                    Ok(seq) => {
                        assert_eq!(seq, u64::from(id), "client numbers follow its sends");
                        c.sent = id;
                    }
                    Err(ReliableError::Full(_)) => {}
                    Err(e) => panic!("client send: {e}"),
                }
            }
        }
    }

    fn kill(&mut self) {
        let Some(host) = self.host.take() else {
            return;
        };
        let ledger = host.reliable.ledger();
        for (peer, l) in ledger.peers() {
            self.old_sent.insert(peer.0, l.sent);
        }
        for c in &mut self.clients {
            c.down.cut_at = Some(c.down.cut_at.map_or(self.kill_ms, |cut| cut.min(self.kill_ms)));
            c.journal_down.cut_at = Some(self.kill_ms);
        }
    }

    fn step_host(&mut self) {
        let now = self.now;
        let Some(host) = self.host.as_mut() else {
            return;
        };
        let rng = &mut self.rng;
        let old = host.epoch == 1;
        for c in &mut self.clients {
            let live = if old {
                c.phase != Phase::Switched
            } else {
                c.phase == Phase::Switched
            };
            if !live {
                continue;
            }
            for bytes in c.up.recv(now) {
                assert!(is_reliable_payload(&bytes));
                host.reliable
                    .on_payload(PeerId(c.peer), &bytes)
                    .unwrap_or_else(|e| panic!("host takes peer {}'s payload: {e}", c.peer));
            }
            if let Some(journal) = host.journal.as_mut() {
                for ack in c.ack_up.recv(now) {
                    let _ = journal.on_payload(PeerId(c.peer), &ack);
                }
            }
        }
        let mut inputs = Vec::new();
        while let Some((_, body)) = host.reliable.poll_message() {
            inputs.extend_from_slice(&(body.len() as u16).to_le_bytes());
            inputs.extend_from_slice(&body);
        }
        host.world.tick += 1;
        let tick = host.world.tick;
        host.world.step(tick, &inputs).expect("host step");
        let events = host
            .reliable
            .journal_events(tick, &[])
            .expect("ledger delta fits");
        if let Some(journal) = host.journal.as_mut() {
            if journal.full_wanted(now) {
                let digest = host.world.world_digest();
                journal
                    .record_tick(tick, &inputs, &events, Some(digest))
                    .expect("record_tick");
                let full = host
                    .reliable
                    .journal_full(&host.world.encode())
                    .expect("full fits");
                journal.record_full(now, tick, full, digest).expect("record_full");
            } else {
                journal
                    .record_tick(tick, &inputs, &events, None)
                    .expect("record_tick");
            }
            journal.set_candidates(now, &[candidate(1), candidate(2)]);
            for out in journal.poll(now, |_| Some(4 * 1024 * 1024)) {
                let c = &mut self.clients[out.peer.0 as usize - 1];
                if c.journal_down.send(now, &out.bytes, rng).is_err() {
                    journal.hold(out);
                }
            }
            host.reliable.set_durable(journal.durable());
        } else {
            host.reliable.set_durable(Durable::NoSuccessor);
        }
        // The host's stream stops with the clients' so the last stretch drains what is in flight.
        for peer in 1..=CLIENTS {
            if now < self.stop_ms && chance(rng, 333) {
                let id = host.sent.get(&peer).copied().unwrap_or(0) + 1;
                if host
                    .reliable
                    .send(PeerId(peer), &host_body(host.epoch, id))
                    .is_ok()
                {
                    host.sent.insert(peer, id);
                }
            }
        }
        let clients = &mut self.clients;
        host.reliable.flush(|peer, bytes| {
            let c = &mut clients[peer.0 as usize - 1];
            let live = if old {
                c.phase != Phase::Switched
            } else {
                c.phase == Phase::Switched
            };
            if !live {
                return Err(SendError::NotConnected);
            }
            c.down.send(now, bytes, rng)
        });
        while let Some(e) = host.reliable.poll_event() {
            self.host_events.push(e);
        }
    }

    fn step_shadows(&mut self) {
        let now = self.now;
        let rng = &mut self.rng;
        for c in &mut self.clients {
            let Some(shadow) = c.shadow.as_mut() else {
                continue;
            };
            for bytes in c.journal_down.recv(now) {
                let _ = shadow.on_payload(&bytes);
            }
            while let Some(ack) = shadow.poll_ack() {
                let _ = c.ack_up.send(now, &ack, rng);
            }
        }
    }

    fn promote(&mut self, index: usize) {
        let c = &mut self.clients[index];
        let shadow = c.shadow.take().expect("a successor holds a shadow");
        let promotion = shadow.promote().expect("the shadow is warm");
        let (world, ledger) = promotion.world.into_parts();
        assert_eq!(world.tick, promotion.tick);
        self.promoted_ledger = Some(ledger.clone());
        let config = ReliableConfig {
            max_retained_bytes: self.sc.retained,
            ..ReliableConfig::default()
        };
        self.host = Some(Host {
            world,
            reliable: ReliableHost::promoted(config, ledger),
            journal: None,
            sent: BTreeMap::new(),
            epoch: 2,
        });
        // Its own player is a loopback peer of the server it now runs.
        c.up = Link::new(0);
        c.down = Link::new(0);
        c.phase = Phase::Switched;
        c.pump.promoted(&mut c.reliable);
        for other in &mut self.clients {
            other.shadow = None;
        }
    }

    fn step_clients(&mut self) {
        let now = self.now;
        let legs = self.legs();
        let host_alive_old = self.host.as_ref().is_some_and(|h| h.epoch == 1);
        let new_host_up = self.host.as_ref().is_some_and(|h| h.epoch == 2);
        let mut promote = None;
        for (index, c) in self.clients.iter_mut().enumerate() {
            for bytes in c.down.recv(now) {
                match c.pump.route(&bytes, &mut c.handoff, &mut c.reliable) {
                    Ok(Routed::Reliable) => {}
                    Ok(other) => panic!("unexpected payload {other:?}"),
                    Err(e) => panic!("client {} routes: {e}", c.peer),
                }
            }
            if c.phase != Phase::Switched {
                let last_heard_ms = if host_alive_old { now } else { self.kill_ms };
                let promotable = c.shadow.as_ref().is_some_and(|s| s.promotable());
                match c.handoff.poll(
                    now,
                    HostLink {
                        last_heard_ms,
                        ended: false,
                    },
                    promotable,
                ) {
                    None => {}
                    Some(HandoffAction::Promote(_)) => promote = Some(index),
                    Some(HandoffAction::Resume(target)) => {
                        assert_eq!(
                            target.peer,
                            PeerId(1),
                            "every player resumes to the first successor"
                        );
                        if c.phase == Phase::Old {
                            c.phase = Phase::Connecting { from: now };
                        }
                    }
                    Some(other) => panic!("client {}: unexpected action {other:?}", c.peer),
                }
            }
            if let Phase::Connecting { from } = c.phase
                && new_host_up
                && now >= from + 2 * legs * ONE_WAY_MS
            {
                // The new connection is up: everything from here goes over it.
                c.up = Link::new(legs).with_window(INITIAL_WINDOW);
                c.down = Link::new(legs).with_window(INITIAL_WINDOW);
                c.phase = Phase::Switched;
                c.pump
                    .resumed(now, PeerId(c.peer), &mut c.handoff, &mut c.reliable);
            }
            let rng = &mut self.rng;
            let up = &mut c.up;
            c.pump
                .flush(&mut c.handoff, &mut c.reliable, |b| up.send(now, b, rng));
            while let Some(body) = c.reliable.poll_message() {
                let id = u64::from_le_bytes(body[1..9].try_into().expect("id"));
                match body[0] {
                    1 => {
                        *c.got1.entry(id).or_insert(0) += 1;
                        if c.phase == Phase::Switched {
                            c.redelivered += 1;
                        }
                    }
                    _ => c.got2.push(id),
                }
            }
            while let Some(e) = c.reliable.poll_event() {
                match e {
                    ReliableEvent::Lost {
                        direction: Direction::ToClient,
                        first,
                        last,
                        ..
                    } => c.lost.push((first, last)),
                    ReliableEvent::Lost { .. } => {
                        panic!("client {}: a client message was lost: {e:?}", c.peer)
                    }
                    ReliableEvent::Rewound { first, last, .. } => c.rewound.push((first, last)),
                    ReliableEvent::Resumed { .. } => {}
                }
            }
            if c.phase == Phase::Switched && c.resume_ms.is_none() && !c.pump.catching_up() {
                c.resume_ms = Some(now - self.kill_ms);
            }
        }
        if let Some(index) = promote {
            self.promote(index);
        }
    }

    /// Checks every message and returns what the run did.
    fn check(&self) -> Outcome {
        let host = self.host.as_ref().expect("the new host runs");
        assert_eq!(host.epoch, 2);
        let ledger = self.promoted_ledger.as_ref().expect("promoted");
        assert!(host.world.anomalies.is_empty(), "{:?}", host.world.anomalies);
        let mut times = Vec::new();
        let (mut lost_total, mut rewound_total, mut refused, mut redelivered) = (0, 0, 0, 0);
        for c in &self.clients {
            let who = c.peer;
            assert_eq!(c.phase, Phase::Switched, "client {who} resumed");
            times.push(c.resume_ms.expect("caught up"));
            refused += c.pump.counters().refused;
            redelivered += c.redelivered;
            // Client to host: every message applied exactly once, in order, nothing kept.
            assert_eq!(c.reliable.kept(), 0, "client {who} has unacknowledged messages");
            assert_eq!(
                host.world.last.get(&(who as u8)).copied().unwrap_or(0),
                c.sent,
                "client {who}: every message reached the surviving world"
            );
            // Host to client, old host: exactly once or reported.
            let l = ledger.peer(PeerId(who)).map_or(0, |p| p.sent);
            let s = self.old_sent.get(&who).copied().unwrap_or(0);
            for id in 1..=s {
                let got = c.got1.get(&id).copied().unwrap_or(0);
                assert!(got <= 1, "client {who}: old message {id} delivered {got} times");
                let lost = in_ranges(&c.lost, id);
                let rewound = in_ranges(&c.rewound, id);
                if id <= l {
                    assert_eq!(
                        u32::from(lost) + got,
                        1,
                        "client {who}: old message {id} (held by the successor) delivered or reported lost, once"
                    );
                    assert!(!rewound);
                } else {
                    assert!(
                        !lost,
                        "client {who}: message {id} past the successor's world reported lost"
                    );
                    assert_eq!(
                        got == 1,
                        rewound,
                        "client {who}: message {id} past the successor's world"
                    );
                }
            }
            lost_total += c.lost.iter().map(|(f, l)| l - f + 1).sum::<u64>();
            rewound_total += c.rewound.iter().map(|(f, l)| l - f + 1).sum::<u64>();
            // New host: every message exactly once, in order.
            let n = host.sent.get(&who).copied().unwrap_or(0);
            assert_eq!(
                c.got2,
                (1..=n).collect::<Vec<_>>(),
                "client {who}: new host's messages"
            );
        }
        // The host reported the same losses to its game.
        let host_lost: u64 = self
            .host_events
            .iter()
            .map(|e| match e {
                ReliableEvent::Lost {
                    direction: Direction::ToClient,
                    first,
                    last,
                    ..
                } => last - first + 1,
                ReliableEvent::Lost { .. } => panic!("a client message was lost: {e:?}"),
                _ => 0,
            })
            .sum();
        assert_eq!(host_lost, lost_total);
        Outcome {
            times,
            lost: lost_total,
            rewound: rewound_total,
            refused,
            redelivered,
        }
    }
}

fn p95(times: &mut [u64]) -> u64 {
    times.sort_unstable();
    let at = (times.len() * 95).div_ceil(100).saturating_sub(1);
    times[at]
}

/// What migration runs did, summed over their seeds.
#[derive(Debug, Default)]
struct Outcome {
    /// Per client, simulated milliseconds from the host's death to caught up.
    times: Vec<u64>,
    /// Host-to-client messages reported lost.
    lost: u64,
    /// Host-to-client messages reported rewound.
    rewound: u64,
    /// Client sends the transport pushed back.
    refused: u64,
    /// Old-host messages the new host delivered.
    redelivered: u64,
}

impl Outcome {
    fn add(&mut self, o: Outcome) {
        self.times.extend(o.times);
        self.lost += o.lost;
        self.rewound += o.rewound;
        self.refused += o.refused;
        self.redelivered += o.redelivered;
    }

    /// Prints the summary line and returns the p95 time to resume.
    fn report(&mut self, label: &str) -> u64 {
        let p = p95(&mut self.times);
        println!(
            "{label}: clients {} p50 {} ms p95 {p} ms max {} ms; lost-reported {} rewound {} redelivered {} refused-sends {}",
            self.times.len(),
            self.times[self.times.len() / 2],
            self.times[self.times.len() - 1],
            self.lost,
            self.rewound,
            self.redelivered,
            self.refused
        );
        p
    }
}

fn run_many(relay: bool, retained: usize, players_cut_early_ms: u64, seeds: std::ops::Range<u64>) -> Outcome {
    let mut all = Outcome::default();
    for seed in seeds {
        let mut sim = Sim::new(Scenario {
            seed,
            relay,
            retained,
            players_cut_early_ms,
        });
        sim.run();
        all.add(sim.check());
    }
    all
}

/// Host killed mid-stream, direct links: exactly once or reported lost for every message, and
/// every client resumed and caught up.
#[test]
fn host_killed_mid_stream_direct_loses_nothing_unreported() {
    let mut o = run_many(false, ReliableConfig::default().max_retained_bytes, 0, 1..6);
    let p = o.report("direct");
    // Detection (`host_lost_ms`) plus a reconnect and a catch-up: well under the transport's
    // 20 s timeout.
    assert!(p < HandoffConfig::default().host_lost_ms + 3_000, "p95 {p} ms");
    assert!(o.refused > 0, "the send window pushed back at least once");
}

/// The same match through the relay (two conditioned legs each way).
#[test]
fn host_killed_mid_stream_through_the_relay_loses_nothing_unreported() {
    let mut o = run_many(true, ReliableConfig::default().max_retained_bytes, 0, 1..6);
    let p = o.report("relay");
    assert!(p < HandoffConfig::default().host_lost_ms + 3_000, "p95 {p} ms");
}

/// The host's links to its players fail 300 ms before it dies: what it sent in that stretch is
/// in the successor's ledger but reached no player, and the new host redelivers all of it.
#[test]
fn messages_the_players_never_got_are_redelivered_by_the_new_host() {
    let mut o = run_many(false, ReliableConfig::default().max_retained_bytes, 300, 1..6);
    let p = o.report("players cut early");
    assert!(p < HandoffConfig::default().host_lost_ms + 3_000, "p95 {p} ms");
    assert!(o.redelivered > 0, "the new host redelivered old messages");
    assert_eq!(
        o.lost, 0,
        "the default retention budget keeps everything in flight"
    );
}

/// With a retention budget too small for what is in flight, the messages the successor could
/// not redeliver are reported lost to both the client and the new host, never dropped silently.
#[test]
fn a_small_retention_budget_reports_what_it_could_not_keep() {
    let mut o = run_many(false, 120, 300, 1..4);
    o.report("small budget");
    assert!(o.lost > 0, "some in-flight message was not retained");
}

// ---------------------------------------------------------------------------------------------
// The pieces on their own.
// ---------------------------------------------------------------------------------------------

#[test]
fn the_ledger_round_trips_and_refuses_hostile_bytes() {
    let mut host = ReliableHost::new(ReliableConfig::default());
    host.add_peer(PeerId(3)).expect("room");
    host.add_peer(PeerId(9)).expect("room");
    host.send(PeerId(3), b"one").expect("send");
    host.send(PeerId(3), b"two").expect("send");
    host.send(PeerId(9), b"three").expect("send");
    let ledger = host.ledger();
    let bytes = ledger.encode().expect("fits");
    assert_eq!(DeliveryLedger::decode(&bytes).expect("decodes"), ledger);
    for cut in 0..bytes.len() {
        assert!(
            DeliveryLedger::decode(&bytes[..cut]).is_err(),
            "truncated at {cut}"
        );
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(DeliveryLedger::decode(&trailing).is_err());
    // Every single-byte change either decodes to a consistent ledger or is refused; none panics.
    for at in 0..bytes.len() {
        for flip in [0x01u8, 0x80, 0xFF] {
            let mut b = bytes.clone();
            b[at] ^= flip;
            if let Ok(l) = DeliveryLedger::decode(&b) {
                for (_, p) in l.peers() {
                    assert!(p.acked <= p.sent);
                    assert!(p.retained.windows(2).all(|w| w[0].0 < w[1].0));
                }
            }
        }
    }
    // A delta that names a message a full state carried already keeps it once.
    let mut shadow = ledger.clone();
    shadow.apply_delta(&bytes).expect("same entries again");
    assert_eq!(shadow, ledger);
}

#[test]
fn duplicates_are_applied_once_and_acknowledged_only_when_durable() {
    let mut host = ReliableHost::new(ReliableConfig::default());
    host.add_peer(PeerId(1)).expect("room");
    let mut client = ReliableClient::new(ReliableConfig::default());
    client.send(b"a").expect("send");
    client.send(b"b").expect("send");
    let first = client.poll_out().expect("a");
    let second = client.poll_out().expect("b");
    for p in [&first, &first, &second, &first, &second] {
        host.on_payload(PeerId(1), p).expect("data");
    }
    let got: Vec<Vec<u8>> = std::iter::from_fn(|| host.poll_message().map(|(_, b)| b)).collect();
    assert_eq!(got, vec![b"a".to_vec(), b"b".to_vec()]);
    assert_eq!(host.counters().duplicates, 3);
    // Taken in tick 7; the successors hold tick 6 only: nothing is acknowledged.
    host.journal_events(7, &[]).expect("delta");
    host.set_durable(Durable::Nothing);
    assert!(host.poll_out().is_none());
    host.set_durable(Durable::Through(6));
    assert!(host.poll_out().is_none(), "tick 6 held none of them");
    host.set_durable(Durable::Through(7));
    let ack = host.poll_out().expect("acknowledged").1;
    client.on_payload(&ack).expect("ack");
    assert_eq!(client.kept(), 0);
}

#[test]
fn a_client_ahead_of_the_successor_is_told_what_was_rewound() {
    // The old host sent 5 messages; the successor's world holds only the first 3.
    let mut old = ReliableHost::new(ReliableConfig::default());
    old.add_peer(PeerId(4)).expect("room");
    let mut client = ReliableClient::new(ReliableConfig::default());
    for i in 0..5u8 {
        old.send(PeerId(4), &[i]).expect("send");
        if i == 2 {
            let ledger = old.ledger();
            let mut promoted = ReliableHost::promoted(ReliableConfig::default(), ledger);
            while let Some((_, p)) = old.poll_out() {
                client.on_payload(&p).expect("data");
            }
            for i in 3..5u8 {
                old.send(PeerId(4), &[i]).expect("send");
            }
            while let Some((_, p)) = old.poll_out() {
                client.on_payload(&p).expect("data");
            }
            assert_eq!(std::iter::from_fn(|| client.poll_message()).count(), 5);
            promoted.send(PeerId(4), b"new").expect("held until the resume");
            client.host_lost();
            client.resumed();
            let resume = client.poll_out().expect("resume");
            promoted.on_payload(PeerId(4), &resume).expect("resume");
            let mut events = Vec::new();
            while let Some(e) = promoted.poll_event() {
                events.push(e);
            }
            assert!(events.contains(&ReliableEvent::Rewound {
                peer: Some(PeerId(4)),
                first: 4,
                last: 5
            }));
            while let Some((_, p)) = promoted.poll_out() {
                client.on_payload(&p).expect("verdict and data");
            }
            assert_eq!(client.poll_message(), Some(b"new".to_vec()));
            let mut events = Vec::new();
            while let Some(e) = client.poll_event() {
                events.push(e);
            }
            assert!(events.contains(&ReliableEvent::Rewound {
                peer: None,
                first: 4,
                last: 5
            }));
            return;
        }
    }
}

#[test]
fn the_pump_keeps_order_across_backpressure() {
    let mut handoff = HandoffClient::new(HandoffConfig::default());
    let mut reliable = ReliableClient::new(ReliableConfig::default());
    let mut pump = ClientMigrationPump::new(PumpConfig { max_per_flush: 4 });
    for i in 0..10u8 {
        reliable.send(&[i]).expect("send");
    }
    let mut wire: Vec<Vec<u8>> = Vec::new();
    let mut budget = 3;
    // The transport takes three, then refuses; the refused payload goes first next time.
    pump.flush(&mut handoff, &mut reliable, |b| {
        if budget == 0 {
            return Err(SendError::Backpressure(1));
        }
        budget -= 1;
        wire.push(b.to_vec());
        Ok(())
    });
    assert!(pump.has_pending());
    let mut flushes = 0;
    while wire.len() < 10 {
        flushes += 1;
        let sent = pump.flush(&mut handoff, &mut reliable, |b| {
            wire.push(b.to_vec());
            Ok(())
        });
        assert!(sent <= 4, "at most max_per_flush per flush");
    }
    assert_eq!(flushes, 2);
    let mut host = ReliableHost::new(ReliableConfig::default());
    host.add_peer(PeerId(1)).expect("room");
    for p in &wire {
        host.on_payload(PeerId(1), p).expect("in order");
    }
    let got: Vec<u8> = std::iter::from_fn(|| host.poll_message().map(|(_, b)| b[0])).collect();
    assert_eq!(got, (0..10).collect::<Vec<_>>());
}

#[test]
fn the_journal_reports_durability() {
    let mut journal = JournalHost::new(JournalConfig::default());
    assert_eq!(journal.durable(), Durable::NoSuccessor);
    journal.set_candidates(0, &[candidate(1)]);
    assert_eq!(
        journal.durable(),
        Durable::Nothing,
        "a successor that acknowledged nothing"
    );
}

fn wire(kind: u8, numbers: &[u64], tail: &[u8]) -> Vec<u8> {
    let mut b = vec![kind];
    for n in numbers {
        b.extend_from_slice(&n.to_le_bytes());
    }
    b.extend_from_slice(tail);
    b
}

const DATA: u8 = 0x4B;
const ACK: u8 = 0x4C;
const RESUME: u8 = 0x4D;
const VERDICT: u8 = 0x4E;

fn verdict(applied: u64, sent: u64, lost: &[(u64, u64)]) -> Vec<u8> {
    let mut b = wire(VERDICT, &[applied, sent], &[lost.len() as u8]);
    for (first, last) in lost {
        b.extend_from_slice(&wire(0, &[*first, *last], &[])[1..]);
    }
    b
}

/// A host promoted from the ledger of one that sent `sent` messages to peer 1 and applied
/// `applied` of its messages.
fn promoted(sent: u8, applied: u8) -> ReliableHost {
    let mut old = ReliableHost::new(ReliableConfig::default());
    old.add_peer(PeerId(1)).expect("room");
    for i in 0..sent {
        old.send(PeerId(1), &[i]).expect("send");
    }
    for i in 0..applied {
        old.on_payload(PeerId(1), &wire(DATA, &[u64::from(i) + 1], &[i]))
            .expect("data");
        old.poll_message().expect("taken");
    }
    ReliableHost::promoted(ReliableConfig::default(), old.ledger())
}

/// A client that received `received` messages and is waiting for a new host's verdict.
fn resuming(received: u8) -> ReliableClient {
    let mut client = ReliableClient::new(ReliableConfig::default());
    for i in 0..received {
        client
            .on_payload(&wire(DATA, &[u64::from(i) + 1], &[i]))
            .expect("data");
    }
    client.host_lost();
    client.resumed();
    client
}

#[test]
fn hostile_numbers_are_refused_and_change_nothing() {
    let max = u64::MAX;
    let refused = |host: &mut ReliableHost, bytes: &[u8]| {
        let before = host.ledger();
        assert!(host.on_payload(PeerId(1), bytes).is_err(), "{bytes:02X?}");
        assert_eq!(host.ledger(), before, "{bytes:02X?}");
    };
    let mut host = promoted(3, 2);
    for bytes in [
        wire(RESUME, &[max, max, max], &[]),
        wire(RESUME, &[0, max, 1], &[]),
        wire(RESUME, &[max, 2, 1], &[]),
        wire(RESUME, &[3, 2, max], &[]),
        wire(RESUME, &[3, 2, 0], &[]),
        wire(RESUME, &[3, 2, 4], &[]),
        wire(RESUME, &[3, 2], &[]),
        wire(RESUME, &[3, 2, 3], &[0]),
        wire(DATA, &[max], b"x"),
        wire(DATA, &[0], b"x"),
        wire(DATA, &[3], &[0; 4097]),
        wire(ACK, &[max], &[]),
        verdict(0, 0, &[]),
        vec![DATA],
        vec![0x4F, 0, 0],
        Vec::new(),
    ] {
        refused(&mut host, &bytes);
    }
    assert_eq!(host.counters().refused, 16);
    // The honest resume still works after all of them.
    host.on_payload(PeerId(1), &wire(RESUME, &[3, 2, 3], &[]))
        .expect("resume");
    assert!(host.awaiting_resume().is_empty());

    // The largest numbers the wire takes are counted without wrapping, and the ledger they leave
    // is one a successor still reads.
    let top = 1u64 << 62;
    let mut host = promoted(3, 2);
    host.on_payload(PeerId(1), &wire(RESUME, &[top, top, top + 1], &[]))
        .expect("resume");
    host.send(PeerId(1), b"after").expect("numbered after");
    assert!(host.on_payload(PeerId(1), &wire(DATA, &[top + 1], b"x")).is_err());
    let bytes = host.ledger().encode().expect("fits");
    assert_eq!(DeliveryLedger::decode(&bytes).expect("decodes"), host.ledger());

    let mut client = resuming(3);
    for bytes in [
        verdict(0, max, &[]),
        verdict(max, 3, &[]),
        verdict(1, 3, &[]),
        verdict(0, 9, &[(0, 4)]),
        verdict(0, 9, &[(5, 4)]),
        verdict(0, 9, &[(4, 10)]),
        verdict(0, 9, &[(6, 7), (4, 5)]),
        verdict(0, 9, &[(4, 6), (6, 7)]),
        verdict(0, 9, &[(4, max)]),
        wire(VERDICT, &[0, 9], &[200]),
        wire(RESUME, &[0, 0, 1], &[]),
        wire(DATA, &[4], b"of the old host"),
    ] {
        assert!(client.on_payload(&bytes).is_err(), "{bytes:02X?}");
    }
    assert_eq!(client.counters().refused, 12);
    // A lost range that starts inside what the client has is counted from what it lacks.
    client.on_payload(&verdict(0, 5, &[(1, 4)])).expect("verdict");
    client
        .on_payload(&wire(DATA, &[5], b"five"))
        .expect("redelivered");
    let events: Vec<ReliableEvent> = std::iter::from_fn(|| client.poll_event()).collect();
    assert!(
        events.contains(&ReliableEvent::Lost {
            peer: None,
            direction: Direction::ToClient,
            first: 4,
            last: 4,
        }),
        "{events:?}"
    );
    assert_eq!(client.counters().lost, 1);
}

#[test]
fn mutated_payloads_never_panic() {
    let mut seed = 0x5EED_4B4E_u64;
    let shapes = [
        wire(DATA, &[3], b"body"),
        wire(ACK, &[1], &[]),
        wire(RESUME, &[2, 4, 3], &[]),
        verdict(1, 9, &[(3, 4), (6, 6)]),
    ];
    for round in 0..20_000 {
        let mut bytes = shapes[round % shapes.len()].clone();
        for _ in 0..=next(&mut seed) % 4 {
            let at = (next(&mut seed) as usize) % bytes.len();
            bytes[at] = match next(&mut seed) % 4 {
                0 => 0,
                1 => 0xFF,
                2 => 0x3F,
                _ => next(&mut seed) as u8,
            };
        }
        if chance(&mut seed, 200) {
            bytes.truncate((next(&mut seed) as usize) % bytes.len());
        }
        let mut host = promoted(3, 2);
        let mut client = resuming(2);
        for _ in 0..2 {
            let _ = host.on_payload(PeerId(1), &bytes);
            let _ = client.on_payload(&bytes);
            let _ = host.on_payload(PeerId(1), &wire(RESUME, &[2, 2, 3], &[]));
            let _ = client.on_payload(&verdict(0, 2, &[]));
        }
        host.send(PeerId(1), b"next").expect("the stream goes on");
        host.journal_events(1, &[]).expect("the ledger encodes");
        let ledger = host.ledger().encode().expect("the ledger encodes");
        DeliveryLedger::decode(&ledger).expect("a successor reads it");
    }
}

#[test]
fn the_fuzz_fixture_round_trips_and_its_mutations_never_panic() {
    let fixture = fuzz_reliable_fixture();
    assert_eq!(fuzz_reliable(&fixture).as_deref(), Ok(&fixture[..]));
    let mut seed = 0xF1C7_u64;
    for _ in 0..20_000 {
        let mut bytes = fixture.clone();
        let at = (next(&mut seed) as usize) % bytes.len();
        bytes[at] = next(&mut seed) as u8;
        if let Ok(again) = fuzz_reliable(&bytes) {
            assert_eq!(fuzz_reliable(&again).as_ref(), Ok(&again), "a fixed point");
        }
    }
}

#[test]
fn a_client_that_started_anew_is_refused_until_the_game_resets_it() {
    let mut host = promoted(2, 2);
    let mut client = ReliableClient::new(ReliableConfig::default());
    client.host_lost();
    client.send(b"first of a new stream").expect("send");
    client.resumed();
    let resume = client.poll_out().expect("resume");
    assert_eq!(
        host.on_payload(PeerId(1), &resume)
            .expect_err("other streams")
            .code(),
        "reliable_mismatch"
    );
    assert_eq!(host.awaiting_resume(), vec![PeerId(1)], "nothing changed");
    host.remove_peer(PeerId(1));
    host.add_peer(PeerId(1)).expect("room");
    let mut client = ReliableClient::new(ReliableConfig::default());
    client.send(b"first of a new stream").expect("send");
    let data = client.poll_out().expect("data");
    host.on_payload(PeerId(1), &data).expect("data");
    assert_eq!(
        host.poll_message(),
        Some((PeerId(1), b"first of a new stream".to_vec()))
    );
}

#[test]
fn a_client_that_rejoins_between_two_ticks_starts_fresh_at_the_successors() {
    let mut host = ReliableHost::new(ReliableConfig::default());
    host.add_peer(PeerId(1)).expect("room");
    let mut shadow = DeliveryLedger::default();
    let follow = |host: &mut ReliableHost, shadow: &mut DeliveryLedger, tick| {
        let events = host.journal_events(tick, &[]).expect("delta");
        if events[0] != 0 {
            let len = u32::from_le_bytes([events[1], events[2], events[3], events[4]]) as usize;
            shadow.apply_delta(&events[5..5 + len]).expect("delta");
        }
        assert_eq!(*shadow, host.ledger(), "tick {tick}");
    };
    for i in 0..3u8 {
        host.send(PeerId(1), &[i]).expect("send");
        host.on_payload(PeerId(1), &wire(DATA, &[u64::from(i) + 1], &[i]))
            .expect("data");
    }
    host.poll_message().expect("one is taken, two wait");
    follow(&mut host, &mut shadow, 1);
    host.remove_peer(PeerId(1));
    host.add_peer(PeerId(1)).expect("room");
    host.send(PeerId(1), b"new").expect("send");
    follow(&mut host, &mut shadow, 2);
    // The messages of the old streams still arrive and count for nothing in the new ones.
    assert_eq!(std::iter::from_fn(|| host.poll_message()).count(), 2);
    follow(&mut host, &mut shadow, 3);
    assert_eq!(shadow.peers().next().expect("one peer").1.applied, 0);
    // Far more clients than a ledger holds come and go inside one tick.
    for id in 100..600 {
        host.add_peer(PeerId(id)).expect("room");
        host.remove_peer(PeerId(id));
    }
    host.remove_peer(PeerId(1));
    follow(&mut host, &mut shadow, 4);
    assert_eq!(shadow.peers().count(), 0);
}

#[test]
fn a_refused_send_keeps_the_queue_and_owes_one_acknowledgment() {
    for refusal in [SendError::NotConnected, SendError::Backpressure(1)] {
        let mut host = ReliableHost::new(ReliableConfig::default());
        host.add_peer(PeerId(1)).expect("room");
        host.add_peer(PeerId(2)).expect("room");
        for i in 0..3u8 {
            host.send(PeerId(1), &[i]).expect("send");
            host.send(PeerId(2), &[i]).expect("send");
        }
        let sent = host.flush(|peer, _| {
            if peer == PeerId(1) {
                Err(refusal.clone())
            } else {
                Ok(())
            }
        });
        assert_eq!(sent, 3, "the other client goes on");
        for tick in 1..=50u64 {
            host.on_payload(PeerId(1), &wire(DATA, &[tick], b"x"))
                .expect("data");
            host.poll_message().expect("taken");
            host.journal_events(tick, &[]).expect("delta");
            host.set_durable(Durable::Through(tick));
            host.flush(|_, _| Err(refusal.clone()));
        }
        assert_eq!(host.queued(), 4, "three messages and one acknowledgment");
        let mut client = ReliableClient::new(ReliableConfig::default());
        for _ in 0..50 {
            client.send(b"x").expect("send");
        }
        host.flush(|_, bytes| {
            client.on_payload(bytes).expect("in order");
            Ok(())
        });
        let got: Vec<u8> = std::iter::from_fn(|| client.poll_message().map(|b| b[0])).collect();
        assert_eq!(got, vec![0, 1, 2]);
        assert_eq!(client.kept(), 0, "all fifty are acknowledged");
    }
}
