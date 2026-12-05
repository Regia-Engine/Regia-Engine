// SPDX-License-Identifier: MPL-2.0
//! Client prediction under random loss on internet round trips (ADR-13373): every tick the
//! client predicted with its own input must be stepped with that input on the server, and every
//! server state must reach the client while the client's prediction still holds that tick, or
//! the prediction and the server part ways and the client corrects (or restarts) its prediction.
//! The client's state acknowledgments (unreliable, one tick of lifetime) must all leave: a game
//! that sends deltas against the acknowledged state stops sending state while they are lost.
//!
//! Two clients and a 60 Hz server over the loopback net, seeded, virtual time. Each direction
//! has the crate's conditioner: half the round trip one way, 20 ms jitter, 2 % reordering and
//! 1-3 % loss. The server sends each client a state every third tick (unreliable, stamped with
//! the tick it stepped); each client answers a state with a small acknowledgment message. The
//! clients run 5 ms steps until five seconds after the connect, then frames at 120 fps for
//! 11 s; each frame sends the inputs of [`NetClient::due_input_ticks`]. Inputs are 20 bytes,
//! six redundant inputs per bundle (a game's `input_redundancy` of 6).

use std::net::SocketAddr;

use regia_net::prelude::*;
use regia_net::{CryptoMode, LoopbackSocket};

struct Game;
impl NetGame for Game {
    type Message = Vec<u8>;
    type Input = Vec<u8>;
    type JoinData = ();
    const GAME_ID: &'static str = "test.prediction-loss";
    const PROTOCOL_VERSION: u32 = 1;
}

const SERVER: u16 = 7777;
const TICK_HZ: u32 = 60;
/// Client steps before the measured frames, milliseconds.
const STEP_MS: u64 = 5;
/// Encoded input size, bytes (a craft's throttle, aim and fire keys).
const INPUT_BYTES: usize = 20;
/// The server sends each client a state every this many ticks.
const STATE_EVERY: u64 = 3;
/// State message size, bytes (a two-craft match's delta).
const STATE_BYTES: usize = 160;
/// Ticks a client's prediction keeps (a 4 s rollback ring at 60 Hz).
const PREDICTION_TICKS: u64 = 240;
/// The most ticks a client's newest state may lag the server's newest.
const MAX_STATE_LAG: u64 = 40;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn conditioner(seed: u64, loss: f64, delay_ms: u64, jitter_ms: u64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed,
        loss,
        delay_ms,
        jitter_ms,
        reorder: 0.02,
        reorder_max_ms: jitter_ms,
        ..ConditionerConfig::default()
    }
}

/// A message or input stamped with `tick`, `len` bytes.
fn stamped(tick: u64, len: usize) -> Vec<u8> {
    let mut bytes = tick.to_le_bytes().to_vec();
    bytes.resize(len.max(8), 0);
    bytes
}

/// The tick a message or input is stamped with.
fn stamp(bytes: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?))
}

/// What the first client saw in the measured time.
#[derive(Debug, Default)]
struct Outcome {
    /// Ticks from the client's first input to the measured time that the server stepped
    /// without that input or with another (the join: a game's first reconcile reads them).
    join_missing: u64,
    /// Server ticks in the measured time.
    ticks: u64,
    /// Ticks the server stepped without the client's input.
    missing: u64,
    /// Ticks the server stepped with an input other than the one the client sent for it.
    wrong: u64,
    /// Longest run of ticks without the client's input.
    worst_streak: u64,
    /// Clock resyncs of the client in the measured time.
    resyncs: u64,
    /// States received.
    states: u64,
    /// States for a tick the client had not predicted yet (its prediction restarts there).
    ahead: u64,
    /// States for a tick older than the client's prediction keeps (its prediction restarts).
    behind: u64,
    /// Largest lag of the client's newest state behind the server's tick, ticks.
    max_lag: u64,
    /// Largest gap between the client's server tick estimate and the server's tick.
    max_clock_error: u64,
    /// Most input ticks one frame made due.
    max_due: u64,
    /// The first client's unreliable messages (its state acknowledgments) that expired unsent,
    /// from the connect on.
    dropped: u64,
    connected: bool,
    lead: u64,
}

struct Sim {
    server: NetServer<Game, LoopbackSocket>,
    clients: Vec<NetClient<Game, LoopbackSocket>>,
    ticker: TickClock,
    peers: Vec<PeerId>,
    last_server_ms: u64,
    stepped: u64,
    newest_sent: Option<u64>,
    first_sent: Option<u64>,
    newest_state: Option<u64>,
    streak: u64,
    join_missing: u64,
}

impl Sim {
    fn new(rtt_ms: u64, loss: f64) -> Self {
        let net = LoopbackNet::new();
        let server = NetServer::with_secret(
            net.bind(addr(SERVER)).expect("bind"),
            ServerConfig {
                crypto: CryptoMode::Auto,
                tick_rate_hz: TICK_HZ,
                conditioner: conditioner(110, loss, rtt_ms / 2, 20),
                ..ServerConfig::default()
            },
            [7; 32],
        );
        let clients = (0..2u64)
            .map(|k| {
                NetClient::connect(
                    net.bind(addr(0)).expect("bind"),
                    addr(SERVER),
                    ClientConfig {
                        crypto: CryptoMode::Auto,
                        input_redundancy: 6,
                        conditioner: conditioner(211 + k, loss, rtt_ms / 2, 20),
                        ..ClientConfig::default()
                    },
                    &(),
                )
                .expect("connect")
            })
            .collect();
        Self {
            server,
            clients,
            ticker: TickClock::new(TICK_HZ, 8),
            peers: Vec::new(),
            last_server_ms: 0,
            stepped: 0,
            newest_sent: None,
            first_sent: None,
            newest_state: None,
            streak: 0,
            join_missing: 0,
        }
    }

    /// One frame at `now`: the clients read their states and send their due inputs, then the
    /// server steps its ticks and sends states. While `out` is given, the first client is judged.
    fn step(&mut self, now: u64, mut out: Option<&mut Outcome>) {
        let server_tick = self.server.driver().tick();
        for (k, client) in self.clients.iter_mut().enumerate() {
            client.receive(now);
            let mut newest = None;
            while let Some(event) = client.poll_event() {
                let ClientEvent::Message { message, .. } = event else {
                    continue;
                };
                let Some(tick) = stamp(&message) else {
                    continue;
                };
                newest = newest.max(Some(tick));
                if k != 0 {
                    continue;
                }
                if self.newest_state.is_some_and(|n| tick <= n) {
                    continue;
                }
                self.newest_state = Some(tick);
                if let Some(o) = out.as_deref_mut() {
                    o.states += 1;
                    match self.newest_sent {
                        Some(sent) if tick > sent => o.ahead += 1,
                        Some(sent) if sent - tick >= PREDICTION_TICKS => o.behind += 1,
                        _ => {}
                    }
                }
            }
            if client.is_connected() {
                if let Some(tick) = newest {
                    let _ = client.send(Channel::Unreliable, &stamped(tick, 9));
                }
                if k == 0
                    && let Some(o) = out.as_deref_mut()
                {
                    let estimate = client.estimated_server_tick(now);
                    o.max_clock_error = o.max_clock_error.max(estimate.abs_diff(server_tick));
                }
                let due = client.due_input_ticks(now);
                if k == 0
                    && let Some(o) = out.as_deref_mut()
                {
                    o.max_due = o.max_due.max(due.end - due.start);
                }
                for tick in due {
                    if client.send_input(tick, stamped(tick, INPUT_BYTES)).is_ok() && k == 0 {
                        self.newest_sent = Some(self.newest_sent.map_or(tick, |n| n.max(tick)));
                        self.first_sent.get_or_insert(tick);
                    }
                }
            }
            client.flush(now);
        }
        self.server.receive(now);
        while let Some(event) = self.server.poll_event() {
            if let ServerEvent::PeerJoined { peer, .. } = event {
                self.peers.push(peer);
            }
        }
        for _ in 0..self.ticker.advance(now - self.last_server_ms) {
            let tick = self.server.driver().tick();
            let inputs = self.server.advance_tick(|_, _| {});
            self.stepped += 1;
            if self.stepped.is_multiple_of(STATE_EVERY) {
                for &peer in &self.peers {
                    let _ = self
                        .server
                        .send(peer, Channel::Unreliable, &stamped(tick, STATE_BYTES));
                }
            }
            if out.is_none()
                && let Some(p) = self.peers.first()
                && self.first_sent.is_some_and(|first| tick >= first)
            {
                self.join_missing += u64::from(inputs.get(p).and_then(|i| stamp(i)) != Some(tick));
            }
            if let Some(o) = out.as_deref_mut()
                && let Some(p) = self.peers.first()
            {
                o.ticks += 1;
                match inputs.get(p) {
                    Some(input) => {
                        self.streak = 0;
                        o.wrong += u64::from(stamp(input) != Some(tick));
                    }
                    None => {
                        o.missing += 1;
                        self.streak += 1;
                        o.worst_streak = o.worst_streak.max(self.streak);
                    }
                }
            }
        }
        self.last_server_ms = now;
        self.server.flush(now);
        if let Some(o) = out {
            let lag = self
                .server
                .driver()
                .tick()
                .saturating_sub(self.newest_state.unwrap_or(0));
            o.max_lag = o.max_lag.max(lag);
        }
    }
}

fn run(rtt_ms: u64, loss_pct: u32) -> Outcome {
    let mut sim = Sim::new(rtt_ms, f64::from(loss_pct) / 100.0);
    let mut out = Outcome::default();
    // Connect (within 6 s), then five seconds before the frames.
    let mut now = 0u64;
    let mut synced_at = None;
    while now < 6_000 && synced_at.is_none() {
        now += STEP_MS;
        sim.step(now, None);
        if sim.clients.iter().all(NetClient::is_connected) {
            synced_at = Some(now);
        }
    }
    assert!(
        synced_at.is_some(),
        "rtt={rtt_ms} loss={loss_pct}%: the clients connected"
    );
    let end = now + 5_000;
    while now < end {
        now += STEP_MS;
        sim.step(now, None);
    }
    // 120 fps; the first second locks the frame phase, the next ten are measured.
    let start = now as f64;
    let mut resyncs_before = sim.clients[0].clock_resyncs();
    for frame in 1..=1320u32 {
        let at = (start + f64::from(frame) * 1000.0 / 120.0).floor() as u64;
        if frame == 121 {
            resyncs_before = sim.clients[0].clock_resyncs();
        }
        sim.step(at, (frame > 120).then_some(&mut out));
    }
    out.resyncs = sim.clients[0].clock_resyncs() - resyncs_before;
    out.join_missing = sim.join_missing;
    out.dropped = sim.clients[0].status().link.map_or(0, |s| s.unreliable_dropped);
    out.connected = sim.clients[0].is_connected();
    out.lead = sim.clients[0].input_lead_ticks();
    out
}

/// Every tick the server steps in the measured time has the client's own input, and every
/// state reaches the client while its prediction holds that tick, on the internet profiles a
/// game's impairment test runs (60, 120 and 200 ms round trip, 1-3 % random loss each way).
#[test]
fn prediction_holds_under_random_loss() {
    let mut failures = Vec::new();
    for rtt in [60, 120, 200] {
        for loss in [1, 2, 3] {
            let o = run(rtt, loss);
            println!(
                "prediction-loss rtt={rtt} loss={loss}% connected={} dropped={} join_missing={} ticks={} missing={} wrong={} worst_streak={} resyncs={} states={} ahead={} behind={} max_lag={} clock_error={} max_due={} lead={}",
                o.connected,
                o.dropped,
                o.join_missing,
                o.ticks,
                o.missing,
                o.wrong,
                o.worst_streak,
                o.resyncs,
                o.states,
                o.ahead,
                o.behind,
                o.max_lag,
                o.max_clock_error,
                o.max_due,
                o.lead
            );
            if !o.connected
                || o.dropped > 0
                || o.join_missing > 0
                || o.ticks == 0
                || o.missing > 0
                || o.wrong > 0
                || o.resyncs > 0
                || o.states == 0
                || o.ahead > 0
                || o.behind > 0
                || o.max_lag > MAX_STATE_LAG
            {
                failures.push(format!("rtt={rtt} loss={loss}%: {o:?}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "the prediction lost ticks:\n{}",
        failures.join("\n")
    );
}
