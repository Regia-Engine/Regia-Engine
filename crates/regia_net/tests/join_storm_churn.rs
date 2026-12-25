// SPDX-License-Identifier: MPL-2.0
//! Join storm and churn: a public test opens with every player joining in the same second, then
//! players keep leaving and joining. The server and the relay must take that without growing a
//! table per departed peer, without refusing a valid join below capacity, and without one server
//! pass doing every joiner's key exchange at once.
//!
//! The rig is in-process (`LoopbackNet`), every link sealed (the clients are on non-loopback
//! addresses), and the server sends an army-sized state (200 positions) to every peer every tick.
//! Two routes: direct, and through a relay's protocol 2 allocations (one relay port per client).
//!
//! Time is a step counter (10 ms per step). Every assertion reads counters and table sizes, never
//! the wall clock; the wall-clock pass times, handshake cost and RSS are printed as a report (run
//! with `--nocapture`). The heavy variants (`#[ignore]`) run ten virtual minutes of churn:
//! `cargo test -p regia_net --release --test join_storm_churn -- --ignored --nocapture`.

mod common;

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::rc::Rc;
use std::time::Instant;

use common::{Duel, DuelMsg, Move, Team};
use regia_net::prelude::*;
use regia_net::relay::{
    RelayConfig, RelayCore, RelayReply, RelayServer, encode_allocate, encode_lookup, encode_register,
    encode_register_with_cookie,
};
use regia_net::{CryptoMode, HealthPolicy, LoopbackNet, LoopbackSocket, ServerTables};

const STEP_MS: u64 = 10;
const STEPS_PER_SECOND: u64 = 1_000 / STEP_MS;
const TICK_HZ: u32 = 30;
/// Positions in one army state: two messages of 100 each per tick.
const ARMY_UNITS: usize = 200;
const SERVER_PORT: u16 = 7777;
const RELAY_PORT: u16 = 3478;
const RELAY_POOL: u16 = 512;
/// Player slots. The burst fills half; churn, link cuts waiting for their timeout and dormant
/// holds use part of the rest.
const MAX_PEERS: usize = 160;
const BURST: usize = 64;
/// The relay's per-host cap: the most players churn keeps at once (a quarter over the burst) and
/// a margin, the way an operator sizes it to a server's player count.
const RELAY_CLIENTS_PER_HOST: u32 = 96;

fn server_addr() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), SERVER_PORT)
}

fn relay_ip() -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 200, 0, 1))
}

/// Client `i`'s address: its own IPv4 address, so no per-address cap applies.
fn client_addr(i: usize) -> SocketAddr {
    let i = u32::try_from(i).expect("client index fits");
    SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(10, (1 + i / 250) as u8, 0, (i % 250 + 1) as u8)),
        40_000,
    )
}

/// Deterministic generator (xorshift64*): the churn schedule is the same every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn range(&mut self, lo: u64, hi_inclusive: u64) -> u64 {
        lo + self.next() % (hi_inclusive - lo + 1)
    }
}

/// The host's game socket. Relay notices (`ClientJoined`) arriving on it are kept aside instead of
/// reaching the game server, as a host reads its relay's notices.
struct HostSocket {
    inner: Rc<RefCell<LoopbackSocket>>,
    relay: Option<SocketAddr>,
    notices: Rc<RefCell<u64>>,
}

impl DatagramSocket for HostSocket {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        self.inner.borrow_mut().send_to(bytes, dest)
    }
    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        loop {
            let got = self.inner.borrow_mut().recv_from(buf)?;
            match got {
                Some((_, from)) if Some(from) == self.relay => *self.notices.borrow_mut() += 1,
                other => return Ok(other),
            }
        }
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.borrow().local_addr()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Direct,
    Relayed,
}

/// One run's shape.
#[derive(Debug, Clone, Copy)]
struct Plan {
    route: Route,
    /// Virtual seconds of churn after the burst.
    churn_s: u64,
    /// Server silence timeout.
    timeout_ms: u64,
    /// Dormant grace of a timed-out player.
    resume_grace_ms: u64,
    seed: u64,
}

impl Plan {
    /// Virtual seconds after churn for every hold to end: the silence timeout, the dormant grace,
    /// the relay's idle allocation expiry and the cookie window, with margin.
    fn settle_s(&self) -> u64 {
        let relay_idle = match self.route {
            Route::Direct => 0,
            Route::Relayed => regia_net::relay::RELAY_FLOW_IDLE_MS,
        };
        let holds = self.timeout_ms + self.resume_grace_ms + relay_idle;
        let cookie_window = 2 * regia_net::handshake::COOKIE_BUCKET_MS;
        holds.max(cookie_window) / 1_000 + 15
    }
}

/// One player's client and what it saw.
struct Player {
    client: NetClient<Duel, LoopbackSocket>,
    addr_index: usize,
    /// The relay allocation port it joined through (relayed route).
    relay_port: Option<u16>,
    /// It took a freed address of an earlier player.
    reused: bool,
    started_step: u64,
    connected_step: Option<u64>,
    first_state_step: Option<u64>,
}

/// What a run measured.
#[derive(Debug, Default)]
struct Report {
    /// Wall-clock microseconds of each server pass (receive, tick, broadcast, flush), burst window.
    burst_pass_us: Vec<u64>,
    /// The same, churn window.
    churn_pass_us: Vec<u64>,
    /// Key exchanges completed in the busiest single server pass.
    max_handshakes_per_pass: u64,
    /// Wall-clock microseconds of the passes that completed a key exchange, and how many.
    handshake_pass_us: u64,
    handshakes: u64,
    /// Steps from `connect` to the first army state, per joined player.
    first_state_steps: Vec<u64>,
    /// Joins whose first state took over 500 ms: start ms, ms to connect and to the first state,
    /// and whether the address was reused.
    slow_joins: Vec<(u64, Option<u64>, u64, bool)>,
    /// Refusals by reason (a deny code, `connect_timeout`, `relay_full`).
    refused: BTreeMap<String, u64>,
    /// Join attempts made while live peers and holds were below capacity.
    joins: u64,
    clean_leaves: u64,
    link_cuts: u64,
    /// Table sizes once the burst settled, before churn.
    baseline: ServerTables,
    /// Table sizes after churn returned to the burst's population and every hold ended.
    settled: ServerTables,
    /// The largest table sizes seen during churn.
    peak_connections: usize,
    peak_dormant: usize,
    peak_pending: usize,
    /// Relay allocations: baseline, peak during churn, settled.
    relay_baseline: usize,
    relay_peak: usize,
    relay_settled: usize,
    /// The relay's counters at the end (refusals by cap, early reclaims).
    relay_status: String,
    /// Settled allocations no live player joined through, then the same five seconds later
    /// (port, client address, bytes each way): what still keeps them alive.
    stale_allocations: Vec<(u16, String, u64, u64)>,
    stale_later: Vec<(u16, String, u64, u64)>,
    /// Process RSS in KiB at the baseline, at each churn minute and settled (Linux only).
    rss_kib: Vec<(String, u64)>,
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let at = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[at.min(sorted.len() - 1)]
}

fn summary(label: &str, values: &[u64]) -> String {
    let mut v = values.to_vec();
    v.sort_unstable();
    format!(
        "{label}: n={} p50={} p95={} p99={} max={}",
        v.len(),
        percentile(&v, 0.50),
        percentile(&v, 0.95),
        percentile(&v, 0.99),
        v.last().copied().unwrap_or(0)
    )
}

/// The process's resident set in KiB (`VmRSS`); `None` off Linux.
fn rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
}

struct Rig {
    net: LoopbackNet,
    plan: Plan,
    server: NetServer<Duel, HostSocket>,
    relay: Option<RelayServer<LoopbackSocket>>,
    relay_addr: SocketAddr,
    bind_key: [u8; 16],
    players: Vec<Player>,
    /// Addresses whose client left, oldest first: a join may take one again.
    freed: VecDeque<usize>,
    next_addr: usize,
    next_name: u64,
    step: u64,
    next_tick_ms: u64,
    report: Report,
    in_burst: bool,
}

impl Rig {
    fn new(plan: Plan) -> Self {
        let net = LoopbackNet::new();
        let relay_addr = SocketAddr::new(relay_ip(), RELAY_PORT);
        let host_inner = Rc::new(RefCell::new(net.bind(server_addr()).expect("bind server")));
        let notices = Rc::new(RefCell::new(0));
        let host = HostSocket {
            inner: host_inner.clone(),
            relay: (plan.route == Route::Relayed).then_some(relay_addr),
            notices,
        };
        let config = ServerConfig {
            max_peers: MAX_PEERS,
            tick_rate_hz: TICK_HZ,
            crypto: CryptoMode::Required,
            resume_grace_ms: plan.resume_grace_ms,
            health: HealthPolicy {
                timeout_ms: plan.timeout_ms,
                ..HealthPolicy::default()
            },
            ..ServerConfig::default()
        };
        let mut server = NetServer::with_secret(host, config, [5; 32]);
        let mut relay = None;
        let mut bind_key = [0; 16];
        if plan.route == Route::Relayed {
            server.add_relay_ip(relay_ip());
            let pool = (0..RELAY_POOL)
                .map(|i| {
                    net.bind(SocketAddr::new(relay_ip(), 50_000 + i))
                        .expect("bind allocation port")
                })
                .collect();
            let relay_config = RelayConfig {
                max_clients_per_host: RELAY_CLIENTS_PER_HOST,
                ..RelayConfig::default()
            };
            let mut r = RelayServer::from_core(
                net.bind(relay_addr).expect("bind relay"),
                pool,
                RelayCore::with_config(17, [9; 32], relay_config),
            );
            // The host registers from its game socket: the challenge, then the request with its
            // cookie.
            let mut buf = [0u8; 2048];
            let mut register = |request: &[u8]| -> RelayReply {
                host_inner
                    .borrow_mut()
                    .send_to(request, relay_addr)
                    .expect("send");
                r.update(0);
                let (n, _) = host_inner
                    .borrow_mut()
                    .recv_from(&mut buf)
                    .expect("io")
                    .expect("relay answers the host");
                RelayReply::decode(&buf[..n]).expect("valid").expect("reply")
            };
            let RelayReply::RegisterChallenge(cookie) = register(&encode_register(3600, b"t").expect("fits"))
            else {
                panic!("expected a register challenge");
            };
            let RelayReply::JoinCode(code) =
                register(&encode_register_with_cookie(3600, b"t", &cookie).expect("fits"))
            else {
                panic!("expected a join code");
            };
            let mut looker = net
                .bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 99, 0, 1)), 1))
                .expect("bind looker");
            looker
                .send_to(&encode_lookup(&code).expect("code"), relay_addr)
                .expect("send");
            r.update(0);
            let (n, _) = looker.recv_from(&mut buf).expect("io").expect("host info");
            let Some(RelayReply::HostInfo { bind_key: key, .. }) =
                RelayReply::decode(&buf[..n]).expect("valid")
            else {
                panic!("expected host info");
            };
            bind_key = key;
            relay = Some(r);
        }
        Self {
            net,
            plan,
            server,
            relay,
            relay_addr,
            bind_key,
            players: Vec::new(),
            freed: VecDeque::new(),
            next_addr: 0,
            next_name: 0,
            step: 0,
            next_tick_ms: 0,
            report: Report::default(),
            in_burst: true,
        }
    }

    fn now(&self) -> u64 {
        self.step * STEP_MS
    }

    /// Slots taken: live peers and dormant holds.
    fn slots_taken(&self) -> usize {
        let t = self.server.tables();
        t.session_peers + t.session_reserved
    }

    /// Starts one join: a freed address when `reuse` and one is free, else a fresh one. A relayed
    /// join first takes an allocation (`Allocate`, its cookie, `Allocate` again).
    fn join(&mut self, reuse: bool) {
        let (addr_index, reused) = match (reuse, self.freed.pop_front()) {
            (true, Some(i)) => (i, true),
            (false, Some(i)) => {
                self.freed.push_front(i);
                (self.fresh_addr(), false)
            }
            (_, None) => (self.fresh_addr(), false),
        };
        let below_capacity = self.slots_taken() < MAX_PEERS;
        let addr = client_addr(addr_index);
        let Ok(mut socket) = self.net.bind(addr) else {
            // The address is still bound by a live client: take a fresh one.
            self.freed.push_back(addr_index);
            return self.join(false);
        };
        let now = self.now();
        let to = match self.plan.route {
            Route::Direct => server_addr(),
            Route::Relayed => match self.allocate(&mut socket, addr_index, now) {
                Some(to) => to,
                None => {
                    if below_capacity {
                        self.report.joins += 1;
                        *self.report.refused.entry("relay_full".into()).or_default() += 1;
                    }
                    self.freed.push_back(addr_index);
                    return;
                }
            },
        };
        if below_capacity {
            self.report.joins += 1;
        }
        self.next_name += 1;
        let client = NetClient::connect(
            socket,
            to,
            ClientConfig {
                name: format!("p{}", self.next_name),
                crypto: CryptoMode::Required,
                ..ClientConfig::default()
            },
            &Team((self.next_name % 2) as u8),
        )
        .expect("join fits");
        self.players.push(Player {
            client,
            addr_index,
            relay_port: (self.plan.route == Route::Relayed).then_some(to.port()),
            reused,
            started_step: self.step,
            connected_step: None,
            first_state_step: None,
        });
    }

    fn fresh_addr(&mut self) -> usize {
        self.next_addr += 1;
        self.next_addr - 1
    }

    /// A relay allocation for a client at `addr_index`; `None` when the relay refused it.
    fn allocate(&mut self, socket: &mut LoopbackSocket, addr_index: usize, now: u64) -> Option<SocketAddr> {
        let relay = self.relay.as_mut()?;
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&(addr_index as u64).to_le_bytes());
        key[8..].copy_from_slice(&self.next_name.to_le_bytes());
        let host = server_addr();
        let mut buf = [0u8; 2048];
        let mut cookie = None;
        for _ in 0..2 {
            socket
                .send_to(
                    &encode_allocate(host, &self.bind_key, &key, cookie.as_ref()),
                    self.relay_addr,
                )
                .expect("send");
            relay.update(now);
            let (n, _) = socket.recv_from(&mut buf).expect("io")?;
            match RelayReply::decode(&buf[..n]).expect("valid") {
                Some(RelayReply::Challenge(c)) => cookie = Some(c),
                Some(RelayReply::Allocated { port, .. }) => return Some(SocketAddr::new(relay_ip(), port)),
                _ => return None,
            }
        }
        None
    }

    /// Player `i` leaves: with a goodbye when `clean`, else its link is cut (the socket is
    /// dropped, nothing more is sent).
    fn leave(&mut self, i: usize, clean: bool) {
        let mut p = self.players.swap_remove(i);
        if clean {
            p.client.disconnect();
            p.client.flush(self.now());
            self.report.clean_leaves += 1;
        } else {
            self.report.link_cuts += 1;
        }
        self.freed.push_back(p.addr_index);
    }

    /// One 10 ms step: every client, the relay, the server (with its ticks) and the relay again.
    fn step(&mut self) {
        self.step += 1;
        let now = self.now();
        for p in &mut self.players {
            p.client.update(now);
        }
        if let Some(r) = self.relay.as_mut() {
            r.update(now);
        }
        let before = self.server.totals().handshakes;
        let started = Instant::now();
        self.server.receive(now);
        let ticked = self.next_tick_ms <= now;
        while self.next_tick_ms <= now {
            self.next_tick_ms += 1_000 / u64::from(TICK_HZ);
            let tick = self.server.driver().tick();
            self.server.advance_tick(|_, _| {});
            for half in 0..2 {
                let positions = (0..ARMY_UNITS / 2)
                    .map(|u| {
                        (
                            (half * ARMY_UNITS / 2 + u) as u16,
                            (tick as i32).wrapping_add(u as i32),
                        )
                    })
                    .collect();
                self.server
                    .broadcast(Channel::Unreliable, &DuelMsg::State { tick, positions })
                    .expect("army state fits");
            }
        }
        self.server.flush(now);
        let us = started.elapsed().as_micros() as u64;
        let handshakes = self.server.totals().handshakes - before;
        if handshakes > 0 {
            self.report.handshake_pass_us += us;
            self.report.handshakes += handshakes;
        }
        self.report.max_handshakes_per_pass = self.report.max_handshakes_per_pass.max(handshakes);
        if self.in_burst {
            self.report.burst_pass_us.push(us);
        } else {
            self.report.churn_pass_us.push(us);
        }
        if let Some(r) = self.relay.as_mut() {
            r.update(now);
        }
        // Every connected player sends its input for the next tick, as a game client does each
        // tick: the server counts a peer as started from its first game data, and only a started
        // peer leaves on the silence timeout instead of the longer start grace.
        if ticked {
            let next_tick = self.server.driver().tick() + 1;
            for p in &mut self.players {
                if p.client.is_connected() {
                    let _ = p.client.send_input(next_tick, Move(0));
                }
            }
        }
        while self.server.poll_event().is_some() {}
        let step = self.step;
        let mut refused = Vec::new();
        for (i, p) in self.players.iter_mut().enumerate() {
            while let Some(event) = p.client.poll_event() {
                match event {
                    ClientEvent::Connected { .. } => p.connected_step = Some(step),
                    ClientEvent::Message {
                        message: DuelMsg::State { .. },
                        ..
                    } if p.first_state_step.is_none() => {
                        p.first_state_step = Some(step);
                        self.report.first_state_steps.push(step - p.started_step);
                        if (step - p.started_step) * STEP_MS > 500 {
                            self.report.slow_joins.push((
                                p.started_step * STEP_MS,
                                p.connected_step.map(|c| (c - p.started_step) * STEP_MS),
                                (step - p.started_step) * STEP_MS,
                                p.reused,
                            ));
                        }
                    }
                    ClientEvent::Ended(end) => {
                        let why = match end {
                            ClientEnd::Denied { reason, detail } => format!("denied {reason:?} {detail}"),
                            ClientEnd::ConnectTimeout => "connect_timeout".into(),
                            other => format!("ended {other:?}"),
                        };
                        refused.push((i, why));
                    }
                    _ => {}
                }
            }
        }
        // A client that ended without leaving is a refusal (or a dropped connection): counted,
        // and its address freed.
        for (i, why) in refused.into_iter().rev() {
            *self.report.refused.entry(why).or_default() += 1;
            let p = self.players.swap_remove(i);
            self.freed.push_back(p.addr_index);
        }
    }

    fn run_steps(&mut self, n: u64) {
        for _ in 0..n {
            self.step();
        }
    }

    /// Allocations no live player joined through.
    fn stale_allocations(&self) -> Vec<(u16, String, u64, u64)> {
        let Some(r) = self.relay.as_ref() else {
            return Vec::new();
        };
        let live: Vec<u16> = self.players.iter().filter_map(|p| p.relay_port).collect();
        r.core()
            .allocations()
            .into_iter()
            .filter(|a| !live.contains(&a.port))
            .map(|a| (a.port, a.client, a.bytes_to_host, a.bytes_to_client))
            .collect()
    }

    fn relay_allocations(&self) -> usize {
        self.relay.as_ref().map_or(0, |r| r.status().allocations)
    }

    fn note_rss(&mut self, label: &str) {
        if let Some(kib) = rss_kib() {
            self.report.rss_kib.push((label.to_owned(), kib));
        }
    }
}

/// Runs a plan: a burst of [`BURST`] joins within one second, then churn, then a return to the
/// burst's population and a settle until every hold ends.
fn run(plan: Plan) -> Report {
    let mut rig = Rig::new(plan);
    let mut rng = Rng(plan.seed | 1);
    // The burst: every player starts its join at a random step of the same second.
    let mut starts: Vec<u64> = (0..BURST).map(|_| rng.range(0, STEPS_PER_SECOND - 1)).collect();
    starts.sort_unstable();
    for second_step in 0..STEPS_PER_SECOND {
        while starts.first() == Some(&second_step) {
            starts.remove(0);
            rig.join(false);
        }
        rig.step();
    }
    // Until every burst player has its first state, at most 10 s.
    for _ in 0..10 * STEPS_PER_SECOND {
        if rig.players.iter().all(|p| p.first_state_step.is_some()) {
            break;
        }
        rig.step();
    }
    let connected = rig.players.iter().filter(|p| p.connected_step.is_some()).count();
    assert_eq!(
        connected, BURST,
        "every burst join connected: {:?}",
        rig.report.refused
    );
    // Settle the burst's own holds (the cookie window, answer shares) for the baseline.
    rig.run_steps(15 * STEPS_PER_SECOND);
    rig.in_burst = false;
    rig.report.baseline = rig.server.tables();
    rig.report.relay_baseline = rig.relay_allocations();
    rig.note_rss("baseline");

    // Churn: each second 2-5 leave (half of them by a cut link) and 2-5 join (half of them on a
    // recently freed address), each at a random step of the second; the population stays within
    // a quarter of the burst's.
    for second in 0..plan.churn_s {
        let mut leaves = rng.range(2, 5) as usize;
        let mut joins = rng.range(2, 5) as usize;
        let live = rig.players.len();
        // Near the top of the band the larger count leaves; near the bottom it joins.
        let high = live + joins > BURST + BURST / 4 && joins > leaves;
        let low = live < BURST - BURST / 4 + leaves && leaves > joins;
        if high || low {
            std::mem::swap(&mut leaves, &mut joins);
        }
        let mut actions: Vec<(u64, bool)> = Vec::with_capacity(leaves + joins);
        for _ in 0..leaves {
            actions.push((rng.range(0, STEPS_PER_SECOND - 1), false));
        }
        for _ in 0..joins {
            actions.push((rng.range(0, STEPS_PER_SECOND - 1), true));
        }
        actions.sort_unstable();
        let mut next = 0;
        for s in 0..STEPS_PER_SECOND {
            while next < actions.len() && actions[next].0 == s {
                if actions[next].1 {
                    rig.join(rng.next().is_multiple_of(2));
                } else if !rig.players.is_empty() {
                    let i = (rng.next() % rig.players.len() as u64) as usize;
                    rig.leave(i, rng.next().is_multiple_of(2));
                }
                next += 1;
            }
            rig.step();
        }
        let t = rig.server.tables();
        rig.report.peak_connections = rig.report.peak_connections.max(t.connections);
        rig.report.peak_dormant = rig.report.peak_dormant.max(t.dormant);
        rig.report.peak_pending = rig.report.peak_pending.max(t.pending_handshakes);
        rig.report.relay_peak = rig.report.relay_peak.max(rig.relay_allocations());
        if (second + 1) % 60 == 0 {
            rig.note_rss(&format!("churn {}s", second + 1));
        }
    }
    // Back to the burst's population, then let every hold end.
    while rig.players.len() > BURST {
        rig.leave(0, true);
        rig.step();
    }
    while rig.players.len() < BURST {
        rig.join(false);
        rig.step();
    }
    rig.run_steps(plan.settle_s() * STEPS_PER_SECOND);
    rig.report.settled = rig.server.tables();
    rig.report.relay_settled = rig.relay_allocations();
    if let Some(r) = rig.relay.as_ref() {
        rig.report.relay_status = format!("{:?}", r.status());
    }
    rig.note_rss("settled");
    rig.report.stale_allocations = rig.stale_allocations();
    if !rig.report.stale_allocations.is_empty() {
        rig.run_steps(5 * STEPS_PER_SECOND);
        rig.report.stale_later = rig.stale_allocations();
    }
    let live = rig.players.iter().filter(|p| p.client.is_connected()).count();
    assert_eq!(live, BURST, "the settled population is connected");
    print_report(&plan, &rig.report);
    rig.report
}

fn print_report(plan: &Plan, r: &Report) {
    eprintln!(
        "== join storm + churn: {:?}, {} s churn ==",
        plan.route, plan.churn_s
    );
    eprintln!("{}", summary("burst server pass us", &r.burst_pass_us));
    eprintln!("{}", summary("churn server pass us", &r.churn_pass_us));
    eprintln!(
        "handshakes {} in passes totalling {} us ({} us per join); most in one pass {}",
        r.handshakes,
        r.handshake_pass_us,
        r.handshake_pass_us / r.handshakes.max(1),
        r.max_handshakes_per_pass
    );
    let ms: Vec<u64> = r.first_state_steps.iter().map(|s| s * STEP_MS).collect();
    eprintln!("{}", summary("time to first state ms", &ms));
    eprintln!(
        "first state over 500 ms (start ms, connect ms, first state ms, reused address): {:?}",
        r.slow_joins
    );
    eprintln!(
        "joins {} clean leaves {} link cuts {} refused {:?}",
        r.joins, r.clean_leaves, r.link_cuts, r.refused
    );
    eprintln!("baseline tables {:?}", r.baseline);
    eprintln!("settled tables  {:?}", r.settled);
    eprintln!(
        "peaks: connections {} dormant {} pending handshakes {}",
        r.peak_connections, r.peak_dormant, r.peak_pending
    );
    eprintln!(
        "relay allocations: baseline {} peak {} settled {}",
        r.relay_baseline, r.relay_peak, r.relay_settled
    );
    eprintln!("relay status {}", r.relay_status);
    if !r.stale_allocations.is_empty() {
        eprintln!("stale allocations {:?}", r.stale_allocations);
        eprintln!("  five seconds on {:?}", r.stale_later);
    }
    eprintln!("rss KiB {:?}", r.rss_kib);
}

/// Every per-peer table is back to the baseline's size and every hold table is empty.
fn assert_no_growth(r: &Report) {
    let (b, s) = (r.baseline, r.settled);
    assert_eq!(s.connections, b.connections, "connections: {s:?} vs {b:?}");
    assert_eq!(s.tokens, b.tokens, "tokens: {s:?} vs {b:?}");
    assert_eq!(s.session_peers, b.session_peers, "session: {s:?} vs {b:?}");
    assert_eq!(s.driver_peers, b.driver_peers, "driver: {s:?} vs {b:?}");
    assert_eq!(s.send_governor, b.send_governor, "send governor: {s:?} vs {b:?}");
    assert!(s.early_inputs <= s.connections, "early inputs: {s:?}");
    for (name, n) in [
        ("session_reserved", s.session_reserved),
        ("dormant", s.dormant),
        ("address_holds", s.address_holds),
        ("hold_claims", s.hold_claims),
        ("pending_handshakes", s.pending_handshakes),
        ("pending_resumes", s.pending_resumes),
        ("admitted_nonces", s.admitted_nonces),
        ("answer_prefixes", s.answer_prefixes),
        ("deferred_key_inits", s.deferred_key_inits),
        ("rejection_rows", s.rejection_rows),
    ] {
        assert_eq!(n, 0, "{name} left after every hold ended: {s:?}");
    }
    assert_eq!(
        r.relay_settled, r.relay_baseline,
        "relay allocations back to one per live relayed player"
    );
}

/// No valid join below capacity was refused.
fn assert_no_refusals(r: &Report) {
    assert!(r.refused.is_empty(), "refused joins: {:?}", r.refused);
    assert!(r.joins > BURST as u64);
}

/// The busiest server pass completed at most this many key exchanges: the curve work of a burst
/// is spread over passes instead of landing on one tick.
fn assert_pass_bound(r: &Report) {
    assert!(
        r.max_handshakes_per_pass <= regia_net::server::MAX_KEY_EXCHANGES_PER_RECEIVE as u64,
        "{} key exchanges in one pass",
        r.max_handshakes_per_pass
    );
}

const LIGHT: Plan = Plan {
    route: Route::Direct,
    churn_s: 20,
    timeout_ms: 3_000,
    resume_grace_ms: 2_000,
    seed: 0x5eed_0001,
};

const HEAVY: Plan = Plan {
    route: Route::Direct,
    churn_s: 600,
    timeout_ms: 20_000,
    resume_grace_ms: 10_000,
    seed: 0x5eed_0002,
};

#[test]
fn direct_burst_and_churn_leave_no_rows_and_refuse_no_valid_join() {
    let r = run(LIGHT);
    assert_no_refusals(&r);
    assert_no_growth(&r);
    assert_pass_bound(&r);
}

#[test]
fn relayed_burst_and_churn_leave_no_allocations_and_refuse_no_valid_join() {
    let r = run(Plan {
        route: Route::Relayed,
        ..LIGHT
    });
    assert_no_refusals(&r);
    assert_no_growth(&r);
    assert_pass_bound(&r);
}

#[test]
#[ignore = "ten virtual minutes of churn; run in release with --ignored --nocapture"]
fn heavy_direct_ten_minutes_of_churn() {
    let r = run(HEAVY);
    assert_no_refusals(&r);
    assert_no_growth(&r);
    assert_pass_bound(&r);
    assert_rss_flat(&r);
}

#[test]
#[ignore = "ten virtual minutes of churn through a relay; run in release with --ignored --nocapture"]
fn heavy_relayed_ten_minutes_of_churn() {
    let r = run(Plan {
        route: Route::Relayed,
        ..HEAVY
    });
    assert_no_refusals(&r);
    assert_no_growth(&r);
    assert_pass_bound(&r);
    assert_rss_flat(&r);
}

/// RSS after the last churn minute is within 16 MiB of the first churn minute's: memory per
/// departed peer would grow it by every one of the several thousand joins and leaves.
fn assert_rss_flat(r: &Report) {
    let first = r.rss_kib.iter().find(|(l, _)| l.starts_with("churn"));
    let last = r.rss_kib.iter().rev().find(|(l, _)| l.starts_with("churn"));
    if let (Some((_, a)), Some((_, b))) = (first, last) {
        assert!(
            *b <= a + 16 * 1024,
            "RSS grew from {a} KiB to {b} KiB over the churn"
        );
    }
}
