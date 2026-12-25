// SPDX-License-Identifier: MPL-2.0
//! The ECS-free `PredictionDriver` (ADR-16136) over a conditioned link: loss, jitter, reordering
//! and duplication both ways, no ECS anywhere.
//!
//! A 60 Hz server and one client over the loopback net, seeded, virtual time (the pattern of
//! `tests/prediction_loss.rs`). The server steps a small deterministic body with the client's
//! input for each tick (the last one again when it has none, as a missing command repeats) and
//! sends the state every second tick, stamped with the tick. The client predicts every tick it
//! sends an input for with a driver and hands it every state it receives, in arrival order: the
//! driver drops the stale and duplicated ones, confirms or corrects the rest, and re-runs the
//! unacknowledged ticks after a correction.

use std::net::SocketAddr;

use glam::{Quat, Vec3};
use regia_net::predict_driver::{DriverSettings, DriverStats, PredictedSim, PredictionDriver, Reconcile};
use regia_net::prelude::*;
use regia_net::{CryptoMode, LoopbackSocket};

struct Game;
impl NetGame for Game {
    type Message = Vec<u8>;
    type Input = Vec<u8>;
    type JoinData = ();
    const GAME_ID: &'static str = "test.predict-driver-loss";
    const PROTOCOL_VERSION: u32 = 1;
}

const SERVER: u16 = 7777;
const TICK_HZ: u32 = 60;
const STEP_MS: u64 = 5;
const INPUT_BYTES: usize = 20;
const STATE_BYTES: usize = 64;
/// The server sends the state every this many ticks.
const STATE_EVERY: u64 = 2;
/// Ticks before this one carry the default (zero) input: the client sends them before its
/// prediction starts, and a start catches up with the default input.
const SCRIPT_FROM: u64 = 400;
/// Ticks from this one on carry the default input again, so the end of a run settles.
const SCRIPT_UNTIL: u64 = 1_200;
/// An outage run drops the whole up link this often while the script runs.
const OUTAGE_EVERY_MS: u64 = 1_000;
/// Every this many state sends, the server sends the previous state again first: the connection
/// drops datagram duplicates, so a resent state is how a duplicate reaches the game.
const RESEND_EVERY: u64 = 7;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// The link of one direction.
#[derive(Debug, Clone, Copy)]
struct Link {
    loss: f64,
    duplicate: f64,
    reorder: f64,
    delay_ms: u64,
    jitter_ms: u64,
    /// The longest extra hold of a reordered datagram: past the state interval, a held state
    /// arrives after a newer one.
    reorder_hold_ms: u64,
}

fn conditioner(seed: u64, l: Link) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed,
        loss: l.loss,
        duplicate: l.duplicate,
        delay_ms: l.delay_ms,
        jitter_ms: l.jitter_ms,
        reorder: l.reorder,
        reorder_max_ms: l.reorder_hold_ms,
        ..ConditionerConfig::default()
    }
}

/// `l` with total loss for `len_ms` from the next datagram on: the server steps those ticks
/// without the client's inputs, and the redundant copies after the outage come too late.
fn outage(seed: u64, l: Link, len_ms: u64) -> ConditionerConfig {
    ConditionerConfig {
        burst_start_ms: 1,
        burst_len_ms: len_ms,
        burst_loss: 1.0,
        ..conditioner(seed, l)
    }
}

/// The input of `tick`: an acceleration that changes every tick, so a tick the server steps
/// with a repeated input mispredicts.
fn script(tick: u64) -> f32 {
    if !(SCRIPT_FROM..SCRIPT_UNTIL).contains(&tick) {
        return 0.0;
    }
    ((tick * 7_919) % 201) as f32 / 100.0 - 1.0
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Body {
    x: f32,
    v: f32,
}

/// One tick of the body: fixed-order `f32` operations, the same bits on both sides.
fn step_body(b: &mut Body, accel: f32) {
    let dt = 1.0 / TICK_HZ as f32;
    b.v = (b.v + accel * 4.0 * dt) * 0.99;
    b.x += b.v * dt;
}

#[derive(Default)]
struct BodySim {
    first_runs: u64,
    reruns: u64,
}

impl PredictedSim for BodySim {
    type State = Body;
    type Input = f32;

    fn step(&mut self, s: &mut Body, _tick: u64, accel: &f32, first_run: bool) {
        if first_run {
            self.first_runs += 1;
        } else {
            self.reruns += 1;
        }
        step_body(s, *accel);
    }

    fn matches(&self, p: &Body, s: &Body) -> bool {
        p.x.to_bits() == s.x.to_bits() && p.v.to_bits() == s.v.to_bits()
    }

    fn error_m(&self, p: &Body, s: &Body) -> f32 {
        (p.x - s.x).abs()
    }

    fn pose(&self, s: &Body) -> (Vec3, Quat) {
        (Vec3::new(s.x, 0.0, 0.0), Quat::IDENTITY)
    }

    fn checksum(&self, s: &Body) -> Option<u64> {
        Some((u64::from(s.x.to_bits()) << 32) | u64::from(s.v.to_bits()))
    }
}

fn input_bytes(tick: u64, accel: f32) -> Vec<u8> {
    let mut b = tick.to_le_bytes().to_vec();
    b.extend_from_slice(&accel.to_bits().to_le_bytes());
    b.resize(INPUT_BYTES, 0);
    b
}

fn state_bytes(tick: u64, s: &Body) -> Vec<u8> {
    let mut b = tick.to_le_bytes().to_vec();
    b.extend_from_slice(&s.x.to_bits().to_le_bytes());
    b.extend_from_slice(&s.v.to_bits().to_le_bytes());
    b.resize(STATE_BYTES, 0);
    b
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn stamp(bytes: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?))
}

fn read_input(bytes: &[u8]) -> Option<(u64, f32)> {
    Some((stamp(bytes)?, f32::from_bits(word(bytes, 8)?)))
}

fn read_state(bytes: &[u8]) -> Option<(u64, Body)> {
    Some((
        stamp(bytes)?,
        Body {
            x: f32::from_bits(word(bytes, 8)?),
            v: f32::from_bits(word(bytes, 12)?),
        },
    ))
}

/// What one run saw.
#[derive(Debug, Default, Clone, PartialEq)]
struct Outcome {
    stats: DriverStats,
    /// Ticks the server stepped without the client's input for them (it repeated the last).
    server_missing: u64,
    /// Due ticks past the next one to predict (a clock step forward): the driver caught up.
    caught_up: u64,
    /// Due ticks at or before the client tick (a clock step back): sent, not predicted again.
    behind: u64,
    /// The `(tick, checksum)` of every server state the driver took, in order.
    trace: Vec<(u64, u64)>,
    /// Corrections in the last two seconds of the run, after the script stopped.
    late_corrections: u64,
    /// The last server state the driver compared matched its prediction.
    ends_matched: bool,
}

struct Sim {
    server: NetServer<Game, LoopbackSocket>,
    client: NetClient<Game, LoopbackSocket>,
    driver: PredictionDriver<BodySim>,
    ticker: TickClock,
    peer: Option<PeerId>,
    last_server_ms: u64,
    stepped: u64,
    body: Body,
    last_input: f32,
    /// The previous state message, resent every `RESEND_EVERY` sends.
    last_state: Option<Vec<u8>>,
    sends: u64,
    out: Outcome,
}

impl Sim {
    fn new(seed: u64, up: Link, down: Link, redundancy: usize, settings: DriverSettings) -> Self {
        let net = LoopbackNet::new();
        let server = NetServer::with_secret(
            net.bind(addr(SERVER)).expect("bind"),
            ServerConfig {
                crypto: CryptoMode::Auto,
                tick_rate_hz: TICK_HZ,
                conditioner: conditioner(seed, down),
                ..ServerConfig::default()
            },
            [7; 32],
        );
        let client = NetClient::connect(
            net.bind(addr(0)).expect("bind"),
            addr(SERVER),
            ClientConfig {
                crypto: CryptoMode::Auto,
                input_redundancy: redundancy,
                conditioner: conditioner(seed + 101, up),
                ..ClientConfig::default()
            },
            &(),
        )
        .expect("connect");
        Self {
            server,
            client,
            driver: PredictionDriver::new(BodySim::default(), settings, Body::default()),
            ticker: TickClock::new(TICK_HZ, 8),
            peer: None,
            last_server_ms: 0,
            stepped: 0,
            body: Body::default(),
            last_input: 0.0,
            last_state: None,
            sends: 0,
            out: Outcome::default(),
        }
    }

    fn client_frame(&mut self, now: u64) {
        let c = &mut self.client;
        c.receive(now);
        while let Some(event) = c.poll_event() {
            let ClientEvent::Message { message, .. } = event else {
                continue;
            };
            let Some((tick, state)) = read_state(&message) else {
                continue;
            };
            if !self.driver.started() {
                self.driver.start(tick, &state);
                continue;
            }
            let r = self.driver.on_server_state(tick, &state);
            if !matches!(r, Reconcile::Stale | Reconcile::Duplicate) {
                self.out.ends_matched = r == Reconcile::Confirmed;
                let sum = self.driver.sim().checksum(&state).unwrap_or(0);
                self.out.trace.push((tick, sum));
                // After the reconcile the driver holds the server's state for the tick.
                if let Some(p) = self.driver.predicted(tick) {
                    assert_eq!(*p, state, "tick {tick}: {r:?}");
                }
            }
        }
        if !c.is_connected() {
            c.flush(now);
            return;
        }
        for tick in c.due_input_ticks(now) {
            let accel = script(tick);
            if self.driver.started() {
                let next = self.driver.client_tick() + 1;
                if tick > next {
                    self.out.caught_up += tick - next;
                    self.driver.catch_up(tick - 1);
                }
                if tick == self.driver.client_tick() + 1 {
                    self.driver.predict(&accel);
                } else {
                    self.out.behind += 1;
                }
            }
            let _ = c.send_input(tick, input_bytes(tick, accel));
        }
        c.flush(now);
        // One fixed step of the rendered offset per 60 Hz tick of the frame clock.
        self.driver.advance_visual();
    }

    fn server_frame(&mut self, now: u64) {
        self.server.receive(now);
        while let Some(event) = self.server.poll_event() {
            if let ServerEvent::PeerJoined { peer, .. } = event {
                self.peer = Some(peer);
            }
        }
        for _ in 0..self.ticker.advance(now - self.last_server_ms) {
            let tick = self.server.driver().tick();
            let inputs = self.server.advance_tick(|_, _| {});
            let got = self
                .peer
                .and_then(|p| inputs.get(&p))
                .and_then(|i| read_input(i))
                .filter(|(t, _)| *t == tick);
            match got {
                Some((_, a)) => self.last_input = a,
                None if self.peer.is_some() && tick >= SCRIPT_FROM => self.out.server_missing += 1,
                None => {}
            }
            step_body(&mut self.body, self.last_input);
            self.stepped += 1;
            if self.stepped.is_multiple_of(STATE_EVERY)
                && let Some(p) = self.peer
            {
                self.sends += 1;
                if self.sends.is_multiple_of(RESEND_EVERY)
                    && let Some(prev) = &self.last_state
                {
                    let _ = self.server.send(p, Channel::Unreliable, prev);
                }
                let bytes = state_bytes(tick, &self.body);
                let _ = self.server.send(p, Channel::Unreliable, &bytes);
                self.last_state = Some(bytes);
            }
        }
        self.last_server_ms = now;
        self.server.flush(now);
    }
}

/// Runs a seeded session: connect, then 16.7 ms frames through tick `SCRIPT_UNTIL` and two
/// seconds past it. A nonzero `outage_ms` drops the up link for that long every
/// `OUTAGE_EVERY_MS` while the script runs.
fn run(
    seed: u64,
    up: Link,
    down: Link,
    redundancy: usize,
    settings: DriverSettings,
    outage_ms: u64,
) -> Outcome {
    let mut sim = Sim::new(seed, up, down, redundancy, settings);
    let mut next_outage = None;
    let mut outages = 0u64;
    let mut now = 0u64;
    while now < 6_000 && !sim.client.is_connected() {
        now += STEP_MS;
        sim.client_frame(now);
        sim.server_frame(now);
    }
    assert!(sim.client.is_connected(), "the client connected");
    let start = now as f64;
    let mut late_from = None;
    for frame in 1..=3_000u32 {
        let at = (start + f64::from(frame) * 1000.0 / 60.0).floor() as u64;
        let tick = sim.server.driver().tick();
        if outage_ms > 0 && (SCRIPT_FROM..SCRIPT_UNTIL).contains(&tick) {
            let due = *next_outage.get_or_insert(at);
            if at >= due {
                outages += 1;
                sim.client
                    .set_conditioner(outage(seed + 1_000 + outages, up, outage_ms));
                next_outage = Some(due + OUTAGE_EVERY_MS);
            }
        }
        sim.client_frame(at);
        sim.server_frame(at);
        if late_from.is_none() && sim.server.driver().tick() >= SCRIPT_UNTIL + 120 {
            late_from = Some(sim.driver.stats().corrections);
        }
        if sim.server.driver().tick() >= SCRIPT_UNTIL + 240 {
            break;
        }
    }
    let late_from = late_from.expect("the run passed the script");
    let mut out = sim.out;
    out.stats = *sim.driver.stats();
    out.late_corrections = out.stats.corrections - late_from;
    assert_eq!(sim.driver.sim().first_runs, out.stats.predicted_ticks);
    out
}

/// An internet link: 2 % loss, 20 ms jitter, 3 % reordering (held up to 50 ms, past the 33 ms
/// state interval) and 2 % duplication each way, 120 ms round trip.
fn internet() -> Link {
    Link {
        loss: 0.02,
        duplicate: 0.02,
        reorder: 0.03,
        delay_ms: 60,
        jitter_ms: 20,
        reorder_hold_ms: 50,
    }
}

fn print(name: &str, o: &Outcome) {
    let s = &o.stats;
    println!(
        "predict-driver {name}: states={} confirmed={} corrections={} resets={} cleared={} stale={} duplicates={} \
         resim_ticks={} max_resim={} max_error_m={} snaps={} max_pop_m={} server_missing={} caught_up={} behind={}",
        s.server_states,
        s.confirmed,
        s.corrections,
        s.resets,
        s.cleared,
        s.stale,
        s.duplicates,
        s.resim_ticks,
        s.max_resim_ticks,
        s.max_error_m,
        s.snaps,
        s.max_pop_m,
        o.server_missing,
        o.caught_up,
        o.behind
    );
}

/// The internet link with six redundant inputs per bundle: the server has the client's input for
/// (almost) every tick, the driver drops the reordered and resent states, the predictions hold,
/// and nothing snaps.
#[test]
fn the_driver_holds_on_an_internet_link() {
    let o = run(7, internet(), internet(), 6, DriverSettings::default(), 0);
    print("internet", &o);
    let s = &o.stats;
    assert!(s.server_states > 300, "{o:?}");
    assert!(s.stale > 0, "reordered states reached the driver: {s:?}");
    assert!(s.duplicates > 0, "duplicated states reached the driver: {s:?}");
    // A misprediction needs a tick the server stepped without the client's input.
    assert!(s.corrections + s.resets <= o.server_missing + 1, "{o:?}");
    assert_eq!(s.cleared, 0, "{s:?}");
    assert_eq!(s.snaps, 0, "{s:?}");
    assert!(o.ends_matched, "{o:?}");
}

/// A lossy link with one input per bundle and a 150 ms up-link outage every second: the server
/// repeats inputs for real, the driver corrects, re-runs the unacknowledged ticks, and never moves
/// the drawn pose more per step than the correction speed cap (no snap). After the script stops,
/// the corrections stop.
#[test]
fn the_driver_corrects_under_heavy_loss_without_a_pop() {
    let lossy = Link {
        loss: 0.10,
        ..internet()
    };
    let settings = DriverSettings::default();
    let o = run(11, lossy, lossy, 1, settings, 150);
    print("heavy-loss", &o);
    let s = &o.stats;
    assert!(o.server_missing > 10, "{o:?}");
    assert!(s.corrections > 5, "{s:?}");
    assert!(
        s.resim_ticks >= s.corrections,
        "every correction re-ran ticks: {s:?}"
    );
    assert!(s.max_resim_ticks <= settings.resim_depth || s.resets > 0, "{s:?}");
    assert_eq!(s.snaps, 0, "{s:?}");
    let cap = settings.max_correction_speed_mps * (settings.step_ms / 1000.0) as f32;
    assert!(
        s.max_pop_m <= cap * 1.001,
        "max pop {} over the cap {cap}",
        s.max_pop_m
    );
    assert_eq!(o.late_corrections, 0, "{o:?}");
    assert!(o.ends_matched, "{o:?}");
}

/// A shallow resimulation depth turns the deeper rollbacks into resets that still re-run while
/// the ring holds the inputs.
#[test]
fn the_driver_counts_resets_at_a_shallow_depth() {
    let lossy = Link {
        loss: 0.10,
        ..internet()
    };
    let settings = DriverSettings {
        resim_depth: 2,
        ..DriverSettings::default()
    };
    let o = run(11, lossy, lossy, 1, settings, 150);
    print("shallow", &o);
    let s = &o.stats;
    assert!(s.resets > 0, "{s:?}");
    assert_eq!(s.cleared, 0, "the ring held the inputs: {s:?}");
    assert!(s.max_resim_ticks > 2, "{s:?}");
}

/// Two runs with one seed see the same states in the same order and end on the same counters:
/// the driver adds nothing that is not a function of its inputs.
#[test]
fn the_driver_is_deterministic() {
    let lossy = Link {
        loss: 0.05,
        ..internet()
    };
    let a = run(23, lossy, internet(), 2, DriverSettings::default(), 150);
    let b = run(23, lossy, internet(), 2, DriverSettings::default(), 150);
    assert!(a.trace.len() > 300, "{}", a.trace.len());
    assert_eq!(a, b);
}
