// SPDX-License-Identifier: MPL-2.0
//! Client clock filter behavior when a listen host is CPU-starved (spec 120 § 9.1, ADR-16869).
//!
//! A starved host taking 130-500 ms per frame and ticking at 15-20 Hz instead of its nominal
//! 60 Hz continues sending tick syncs and state updates at its slow frame cadence. Without
//! rate-tracking, `ClockFilter` only slews down by `CLOCK_SLEW` (5 %) toward the highest offset
//! in its 8-sample window, so `estimated_server_tick` advances at ~0.95x real time, pulls
//! hundreds of ticks ahead of the server, stamps inputs past the server's input buffer, and
//! triggers continuous client prediction resets and large own-craft reconcile snaps.
//!
//! Deterministic virtual time (1 ms steps, no sleeps, no wall-clock budgets) over `LoopbackNet`
//! with `PredictionDriver`.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use glam::{Quat, Vec3};
use regia_net::feedback::{CLOCK_STEP_TICKS, ClockRateState};
use regia_net::predict_driver::{DriverSettings, DriverStats, PredictedSim, PredictionDriver};
use regia_net::prelude::*;
use regia_net::{CryptoMode, DatagramSocket, LoopbackSocket, NetConditioner};

struct Game;
impl NetGame for Game {
    type Message = Vec<u8>;
    type Input = Vec<u8>;
    type JoinData = ();
    const GAME_ID: &'static str = "test.clock-host-stall";
    const PROTOCOL_VERSION: u32 = 1;
}

const SERVER: u16 = 7777;
const TICK_HZ: u32 = 60;
const INPUT_BYTES: usize = 20;
const STATE_BYTES: usize = 64;
/// Healthy 60 Hz warm-up before the host stall begins, milliseconds.
const SETTLE_MS: u64 = 5_000;
/// Duration of the starved-host spell (130-500 ms frames, 15-20 Hz effective), milliseconds.
const STALL_MS: u64 = 30_000;
/// Healthy 60 Hz recovery period after the stall ends, milliseconds.
const RECOVERY_MS: u64 = 6_000;
/// Peak lead of `estimated_server_tick` over the newest received server tick across a 30 s host
/// stall. Bounded by two initial transition syncs while the slow rate is detected plus
/// `CLOCK_STEP_TICKS` (8) and one-way path delay (~2 ticks): 32 ticks stays inside the default
/// 32-tick `resim_depth` and well inside the 64-tick server input buffer.
const MAX_STALL_LEAD_TICKS: u64 = 32;
/// Steady-state lead once the rate tracker has engaged (from 2 s into the stall onward):
/// `CLOCK_STEP_TICKS` (8) plus rate-scaled one-way delay and a frame of quantization headroom.
const MAX_STEADY_STALL_LEAD_TICKS: u64 = CLOCK_STEP_TICKS + 10;
/// Single-digit bound on prediction resets over the full 41 s run (settle + 30 s stall + recovery).
const MAX_PREDICTION_RESETS: u64 = 5;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn conditioner(seed: u64, delay_ms: u64, jitter_ms: u64, loss: f64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: delay_ms > 0 || jitter_ms > 0 || loss > 0.0,
        seed,
        delay_ms,
        jitter_ms,
        loss,
        ..ConditionerConfig::default()
    }
}

/// Loopback socket backed by an independently pumped [`NetConditioner`].
///
/// Modeling delay, jitter, and loss on the wire rather than inside `NetServer::flush` ensures
/// that packets already sent by a host before a 500 ms frame stall still cross the network on
/// time instead of waiting trapped inside the blocked server until its next frame.
struct WireSocket {
    inner: Arc<Mutex<LoopbackSocket>>,
    link: Arc<Mutex<NetConditioner>>,
    clock: Arc<AtomicU64>,
    local: SocketAddr,
}

impl WireSocket {
    fn new(sock: LoopbackSocket, config: ConditionerConfig, clock: Arc<AtomicU64>) -> (Self, WirePump) {
        let local = sock.local_addr().expect("loopback local_addr");
        let inner = Arc::new(Mutex::new(sock));
        let link = Arc::new(Mutex::new(NetConditioner::new(config)));
        let pump = WirePump {
            inner: Arc::clone(&inner),
            link: Arc::clone(&link),
        };
        (
            Self {
                inner,
                link,
                clock,
                local,
            },
            pump,
        )
    }
}

struct WirePump {
    inner: Arc<Mutex<LoopbackSocket>>,
    link: Arc<Mutex<NetConditioner>>,
}

impl WirePump {
    fn release(&self, now_ms: u64) {
        let due = self.link.lock().expect("link lock").release_due(now_ms);
        if due.is_empty() {
            return;
        }
        let mut sock = self.inner.lock().expect("sock lock");
        for (bytes, dest) in due {
            let _ = sock.send_to(&bytes, dest);
        }
    }
}

impl DatagramSocket for WireSocket {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        let now = self.clock.load(Ordering::Relaxed);
        let due = self
            .link
            .lock()
            .expect("link lock")
            .process(bytes.to_vec(), dest, now);
        if !due.is_empty() {
            let mut sock = self.inner.lock().expect("sock lock");
            for (buf, to) in due {
                sock.send_to(&buf, to)?;
            }
        }
        Ok(())
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        self.inner.lock().expect("sock lock").recv_from(buf)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }
}

/// Deterministic craft input: alternating thrust so missed or reset inputs diverge visibly.
fn craft_input(tick: u64) -> f32 {
    if (tick / 30).is_multiple_of(2) { 1.0 } else { -0.5 }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Craft {
    x: f32,
    v: f32,
}

fn step_craft(c: &mut Craft, throttle: f32) {
    let dt = 1.0 / TICK_HZ as f32;
    // Target cruise speed ~20 m/s so a 1-second prediction divergence snaps by ~20 m.
    c.v = (c.v + throttle * 30.0 * dt).clamp(-20.0, 20.0);
    c.x += c.v * dt;
}

#[derive(Default)]
struct CraftSim;

impl PredictedSim for CraftSim {
    type State = Craft;
    type Input = f32;

    fn step(&mut self, s: &mut Craft, _tick: u64, throttle: &f32, _first_run: bool) {
        step_craft(s, *throttle);
    }

    fn matches(&self, p: &Craft, s: &Craft) -> bool {
        p.x.to_bits() == s.x.to_bits() && p.v.to_bits() == s.v.to_bits()
    }

    fn error_m(&self, p: &Craft, s: &Craft) -> f32 {
        (p.x - s.x).abs()
    }

    fn pose(&self, s: &Craft) -> (Vec3, Quat) {
        (Vec3::new(s.x, 0.0, 0.0), Quat::IDENTITY)
    }
}

fn encode_input(tick: u64, throttle: f32) -> Vec<u8> {
    let mut b = tick.to_le_bytes().to_vec();
    b.extend_from_slice(&throttle.to_bits().to_le_bytes());
    b.resize(INPUT_BYTES, 0);
    b
}

fn decode_input(bytes: &[u8]) -> Option<f32> {
    let w = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?);
    Some(f32::from_bits(w))
}

fn encode_state(tick: u64, c: &Craft) -> Vec<u8> {
    let mut b = tick.to_le_bytes().to_vec();
    b.extend_from_slice(&c.x.to_bits().to_le_bytes());
    b.extend_from_slice(&c.v.to_bits().to_le_bytes());
    b.resize(STATE_BYTES, 0);
    b
}

fn decode_state(bytes: &[u8]) -> Option<(u64, Craft)> {
    let tick = u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?);
    let x = f32::from_bits(u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?));
    let v = f32::from_bits(u32::from_le_bytes(bytes.get(12..16)?.try_into().ok()?));
    Some((tick, Craft { x, v }))
}

#[derive(Debug, Default)]
struct Outcome {
    /// Maximum `estimated_server_tick - newest_state_tick` over the stall and recovery.
    lag_max: u64,
    /// Maximum `estimated_server_tick - newest_state_tick` from 2 s into the stall to stall end.
    steady_stall_lag_max: u64,
    /// Maximum `stamped_input_tick - newest_state_tick` over the stall.
    stamp_lead_max: u64,
    /// Maximum `|estimated_server_tick - server_tick|` during the final 3 s after recovery.
    recovery_off_max: u64,
    /// Backward steps observed in `estimated_server_tick(now)`.
    backwards: u64,
    /// Server ticks missed in the final 3 s after recovery.
    recovery_missed: u64,
    /// Inputs refused by the server as too far ahead over the entire run.
    inputs_too_far_ahead: u64,
    /// Counted forward clock resyncs.
    clock_resyncs: u64,
    /// Counted backward clock steps.
    clock_steps_back: u64,
    /// Effective server tick rate measured during the stall window, Hz.
    stall_server_hz: f64,
    /// Prediction driver counters.
    driver: DriverStats,
    /// Lowest observed `NetClient::clock_rate()` during the stall window.
    min_clock_rate: f64,
    /// Final `NetClient::clock_rate()` at the end of recovery.
    end_clock_rate: f64,
    /// Final `NetClient::clock_rate_state()` at the end of recovery.
    end_rate_state: ClockRateState,
    /// Whether `ClockRateState::Holding` was observed during the stall.
    saw_holding: bool,
    /// Whether `ClockRateState::Slowed` was observed during the stall.
    saw_slowed: bool,
    /// Whether the client stayed connected through the full run.
    connected: bool,
}

struct Scenario<'a> {
    name: &'a str,
    seed: u64,
    delay_ms: u64,
    jitter_ms: u64,
    loss: f64,
    client_frame_ms: u64,
    /// Host frame durations (ms) cycled during the stall window; empty means healthy 60 Hz.
    stall_frames_ms: &'a [u64],
    /// Milliseconds per server tick during the stall (52-66 ms => 15-20 Hz effective).
    ms_per_stall_tick: u64,
    total_ms: u64,
}

fn run_scenario(cfg: &Scenario<'_>) -> Outcome {
    let net = LoopbackNet::new();
    let clock = Arc::new(AtomicU64::new(0));
    let (srv_sock, srv_pump) = WireSocket::new(
        net.bind(addr(SERVER)).expect("bind server"),
        conditioner(cfg.seed * 2 + 1, cfg.delay_ms, cfg.jitter_ms, cfg.loss),
        Arc::clone(&clock),
    );
    let (cli_sock, cli_pump) = WireSocket::new(
        net.bind(addr(0)).expect("bind client"),
        conditioner(cfg.seed * 2 + 2, cfg.delay_ms, cfg.jitter_ms, cfg.loss),
        Arc::clone(&clock),
    );
    let mut server: NetServer<Game, WireSocket> = NetServer::with_secret(
        srv_sock,
        ServerConfig {
            crypto: CryptoMode::Required,
            tick_rate_hz: TICK_HZ,
            ..ServerConfig::default()
        },
        [7; 32],
    );
    let mut client: NetClient<Game, WireSocket> = NetClient::connect(
        cli_sock,
        addr(SERVER),
        ClientConfig {
            crypto: CryptoMode::Required,
            ..ClientConfig::default()
        },
        &(),
    )
    .expect("connect");

    let mut driver = PredictionDriver::new(CraftSim, DriverSettings::default(), Craft::default());
    let mut ticker = TickClock::new(TICK_HZ, 8);
    let mut peer: Option<PeerId> = None;
    let mut server_craft = Craft::default();
    let mut server_last_input = 0.0f32;
    let mut newest_state_tick: Option<u64> = None;
    let mut last_est: Option<u64> = None;
    let mut out = Outcome {
        min_clock_rate: 1.0,
        end_clock_rate: 1.0,
        ..Outcome::default()
    };

    let stall_start = SETTLE_MS;
    let stall_end = if cfg.stall_frames_ms.is_empty() {
        SETTLE_MS
    } else {
        SETTLE_MS + STALL_MS
    };
    let recovery_check_start = cfg.total_ms.saturating_sub(3_000);

    let mut next_server_frame_ms: u64 = 0;
    let mut last_server_tick_ms: u64 = 0;
    let mut stall_frame_idx: usize = 0;
    let mut was_in_stall = false;
    let mut pending_stall_frame_ms: u64 = 0;
    let mut stall_ticks_start: Option<u64> = None;
    let mut stall_ticks_end: Option<u64> = None;

    for now in 0..cfg.total_ms {
        clock.store(now, Ordering::Relaxed);
        srv_pump.release(now);
        cli_pump.release(now);

        // Client frame at steady cadence.
        if now.is_multiple_of(cfg.client_frame_ms) {
            client.receive(now);
            let mut start_state: Option<(u64, Craft)> = None;
            while let Some(event) = client.poll_event() {
                let ClientEvent::Message { message, .. } = event else {
                    continue;
                };
                let Some((tick, state)) = decode_state(&message) else {
                    continue;
                };
                newest_state_tick = Some(newest_state_tick.map_or(tick, |prev| prev.max(tick)));
                if !driver.started() {
                    if start_state.is_none_or(|(prev, _)| tick >= prev) {
                        start_state = Some((tick, state));
                    }
                    continue;
                }
                let _ = driver.on_server_state(tick, &state);
            }
            if !driver.started()
                && let Some((tick, state)) = start_state
            {
                driver.start(tick, &state);
            }
            if client.is_connected() {
                let est = client.estimated_server_tick(now);
                if let Some(prev) = last_est
                    && est < prev
                {
                    out.backwards += 1;
                }
                last_est = Some(est);

                if let Some(srv_tick) = newest_state_tick {
                    let lag = est.saturating_sub(srv_tick);
                    if now >= stall_start {
                        out.lag_max = out.lag_max.max(lag);
                    }
                    if !cfg.stall_frames_ms.is_empty() && now >= stall_start + 2_000 && now < stall_end {
                        out.steady_stall_lag_max = out.steady_stall_lag_max.max(lag);
                    }
                }
                if !cfg.stall_frames_ms.is_empty() && now >= stall_start && now < stall_end {
                    out.min_clock_rate = out.min_clock_rate.min(client.clock_rate());
                    match client.clock_rate_state(now) {
                        ClockRateState::Holding => out.saw_holding = true,
                        ClockRateState::Slowed => out.saw_slowed = true,
                        ClockRateState::Nominal => {}
                    }
                }
                if now >= recovery_check_start {
                    let off = est.abs_diff(server.driver().tick());
                    out.recovery_off_max = out.recovery_off_max.max(off);
                }

                for tick in client.due_input_ticks(now) {
                    if let Some(srv_tick) = newest_state_tick
                        && now >= stall_start
                        && now < stall_end
                    {
                        out.stamp_lead_max = out.stamp_lead_max.max(tick.saturating_sub(srv_tick));
                    }
                    let throttle = craft_input(tick);
                    if driver.started() {
                        let next = driver.client_tick() + 1;
                        if tick > next {
                            driver.catch_up(tick - 1);
                        }
                        if tick == driver.client_tick() + 1 {
                            driver.predict(&throttle);
                        }
                    }
                    let _ = client.send_input(tick, encode_input(tick, throttle));
                }
                driver.advance_visual();
            }
            client.flush(now);
        }

        // Server frame: healthy 60 Hz before/after stall, 130-500 ms starved frames during stall.
        let in_stall = !cfg.stall_frames_ms.is_empty() && now >= stall_start && now < stall_end;
        if in_stall && stall_ticks_start.is_none() {
            stall_ticks_start = Some(server.driver().tick());
        }
        if !in_stall && stall_ticks_start.is_some() && stall_ticks_end.is_none() {
            stall_ticks_end = Some(server.driver().tick());
        }

        if now >= next_server_frame_ms {
            let (ticks_to_run, run_server_io) = if in_stall {
                if !was_in_stall {
                    // Begin the first starved host frame; the server blocks until it completes.
                    let frame_ms = cfg.stall_frames_ms[stall_frame_idx % cfg.stall_frames_ms.len()];
                    stall_frame_idx += 1;
                    pending_stall_frame_ms = frame_ms;
                    next_server_frame_ms = now + frame_ms;
                    was_in_stall = true;
                    (0, false)
                } else {
                    // Completed `pending_stall_frame_ms`: execute the ticks accumulated during
                    // that starved frame, then begin the next slow frame.
                    let completed_ms = pending_stall_frame_ms;
                    let next_ms = cfg.stall_frames_ms[stall_frame_idx % cfg.stall_frames_ms.len()];
                    stall_frame_idx += 1;
                    pending_stall_frame_ms = next_ms;
                    next_server_frame_ms = now + next_ms;
                    last_server_tick_ms = now;
                    ((completed_ms / cfg.ms_per_stall_tick).max(1), true)
                }
            } else if was_in_stall {
                // Completed the final stalled frame; flush its ticks and resume 60 Hz.
                let completed_ms = pending_stall_frame_ms;
                was_in_stall = false;
                last_server_tick_ms = now;
                next_server_frame_ms = now + 1;
                ((completed_ms / cfg.ms_per_stall_tick).max(1), true)
            } else {
                let elapsed = now.saturating_sub(last_server_tick_ms);
                last_server_tick_ms = now;
                next_server_frame_ms = now + 1;
                (u64::from(ticker.advance(elapsed)), true)
            };

            if ticks_to_run > 0 || run_server_io {
                server.receive(now);
                while let Some(event) = server.poll_event() {
                    if let ServerEvent::PeerJoined { peer: p, .. } = event {
                        peer = Some(p);
                    }
                }
                for _ in 0..ticks_to_run {
                    let tick = server.driver().tick();
                    let inputs = server.advance_tick(|_, _| {});
                    let got = peer
                        .and_then(|p| inputs.get(&p))
                        .and_then(|bytes| decode_input(bytes));
                    match got {
                        Some(v) => server_last_input = v,
                        None if now >= recovery_check_start && peer.is_some() => {
                            out.recovery_missed += 1;
                        }
                        None => {}
                    }
                    step_craft(&mut server_craft, server_last_input);
                    let _ = server.broadcast(Channel::Unreliable, &encode_state(tick + 1, &server_craft));
                }
                server.flush(now);
            }
        }
    }

    if let (Some(a), Some(b)) = (stall_ticks_start, stall_ticks_end) {
        out.stall_server_hz = (b.saturating_sub(a)) as f64 / (STALL_MS as f64 / 1000.0);
    }
    out.inputs_too_far_ahead = server.totals().inputs_too_far_ahead;
    out.clock_resyncs = client.clock_resyncs();
    out.clock_steps_back = client.clock_steps_back();
    out.end_clock_rate = client.clock_rate();
    out.end_rate_state = client.clock_rate_state(cfg.total_ms);
    out.driver = *driver.stats();
    out.connected = client.is_connected();
    println!(
        "clock-host-stall {}: hz={:.1} lag_max={} steady_lag={} stamp_lead_max={} resets={} cleared={} \
         max_pop_m={:.2} too_far={} backwards={} resyncs={} steps_back={} rec_off={} rec_missed={} \
         min_rate={:.3} end_rate={:.3} end_state={:?} holding={} slowed={}",
        cfg.name,
        out.stall_server_hz,
        out.lag_max,
        out.steady_stall_lag_max,
        out.stamp_lead_max,
        out.driver.resets,
        out.driver.cleared,
        out.driver.max_pop_m,
        out.inputs_too_far_ahead,
        out.backwards,
        out.clock_resyncs,
        out.clock_steps_back,
        out.recovery_off_max,
        out.recovery_missed,
        out.min_clock_rate,
        out.end_clock_rate,
        out.end_rate_state,
        out.saw_holding,
        out.saw_slowed,
    );
    out
}

fn assert_stall_bounds(name: &str, out: &Outcome) {
    assert!(out.connected, "{name}: client stayed connected");
    assert!(
        (14.0..=21.0).contains(&out.stall_server_hz),
        "{name}: stall drove server at 15-20 Hz effective rate, got {:.1} Hz",
        out.stall_server_hz
    );
    assert_eq!(
        out.backwards, 0,
        "{name}: estimated_server_tick must stay monotonically non-decreasing"
    );
    assert_eq!(
        out.clock_steps_back, 0,
        "{name}: slow-rate hold must not step backward"
    );
    assert!(
        out.lag_max <= MAX_STALL_LEAD_TICKS,
        "{name}: estimated_server_tick lead {} exceeded bound {MAX_STALL_LEAD_TICKS} ticks",
        out.lag_max
    );
    assert!(
        out.steady_stall_lag_max <= MAX_STEADY_STALL_LEAD_TICKS,
        "{name}: steady stall lead {} exceeded bound {MAX_STEADY_STALL_LEAD_TICKS} ticks",
        out.steady_stall_lag_max
    );
    assert!(
        out.driver.resets <= MAX_PREDICTION_RESETS,
        "{name}: prediction resets {} exceeded single-digit bound {MAX_PREDICTION_RESETS}",
        out.driver.resets
    );
    assert!(
        out.driver.max_pop_m < 5.0,
        "{name}: reconcile snap {:.2} m must stay small (not 32-75 m)",
        out.driver.max_pop_m
    );
    assert_eq!(
        out.inputs_too_far_ahead, 0,
        "{name}: due_input_ticks must not stamp inputs past the server's input buffer"
    );
    assert!(
        out.recovery_off_max <= CLOCK_STEP_TICKS,
        "{name}: estimate recovered within {CLOCK_STEP_TICKS} ticks of 60 Hz server, got {}",
        out.recovery_off_max
    );
    assert_eq!(
        out.recovery_missed, 0,
        "{name}: inputs arrive on time after recovery to 60 Hz"
    );
    assert!(
        out.min_clock_rate < 0.5,
        "{name}: clock_rate tracked slowed host, got min {:.3}",
        out.min_clock_rate
    );
    assert!(
        out.saw_holding,
        "{name}: clock_rate_state entered Holding while ahead of stalled host"
    );
    assert!(
        out.saw_slowed,
        "{name}: clock_rate_state entered Slowed while tracking stalled host"
    );
    assert!(
        (out.end_clock_rate - 1.0).abs() < 1e-6,
        "{name}: clock_rate recovered to 1.0, got {:.3}",
        out.end_clock_rate
    );
    assert_eq!(
        out.end_rate_state,
        ClockRateState::Nominal,
        "{name}: clock_rate_state recovered to Nominal"
    );
}

/// A 30 s starved-host spell (130-500 ms host frames, ~17 Hz effective tick rate) followed by
/// recovery to 60 Hz, for both a local listen client (0 ms delay) and a remote guest client
/// (20 ms one-way delay, ~66 fps).
#[test]
fn host_stall_bounds_clock_lead_and_prediction_resets() {
    const STALL_FRAMES: &[u64] = &[130, 210, 340, 500, 180, 420, 150, 480];
    let local = run_scenario(&Scenario {
        name: "listen-local-30s",
        seed: 11,
        delay_ms: 0,
        jitter_ms: 0,
        loss: 0.0,
        client_frame_ms: 16,
        stall_frames_ms: STALL_FRAMES,
        ms_per_stall_tick: 58,
        total_ms: SETTLE_MS + STALL_MS + RECOVERY_MS,
    });
    assert_stall_bounds("listen-local-30s", &local);

    let guest = run_scenario(&Scenario {
        name: "remote-guest-30s",
        seed: 12,
        delay_ms: 20,
        jitter_ms: 0,
        loss: 0.0,
        client_frame_ms: 15,
        stall_frames_ms: STALL_FRAMES,
        ms_per_stall_tick: 58,
        total_ms: SETTLE_MS + STALL_MS + RECOVERY_MS,
    });
    assert_stall_bounds("remote-guest-30s", &guest);
}

/// Worst-case stall onset: back-to-back 500 ms host frames over a jittery WAN link, then recovery.
#[test]
fn host_stall_500ms_onset_with_jitter_stays_bounded() {
    const HEAVY_FRAMES: &[u64] = &[500, 500, 460, 140, 380, 220];
    let wan = run_scenario(&Scenario {
        name: "wan-500ms-onset-30s",
        seed: 13,
        delay_ms: 25,
        jitter_ms: 15,
        loss: 0.01,
        client_frame_ms: 16,
        stall_frames_ms: HEAVY_FRAMES,
        ms_per_stall_tick: 60,
        total_ms: SETTLE_MS + STALL_MS + RECOVERY_MS,
    });
    assert_stall_bounds("wan-500ms-onset-30s", &wan);
}

/// Healthy 60 Hz path remains unchanged: tight clock lead, zero resets, zero resyncs or step-backs.
#[test]
fn healthy_60hz_path_is_unchanged() {
    for (name, delay_ms, jitter_ms, seed) in
        [("healthy-local-60hz", 0, 0, 21), ("healthy-wan-60hz", 20, 10, 22)]
    {
        let out = run_scenario(&Scenario {
            name,
            seed,
            delay_ms,
            jitter_ms,
            loss: 0.0,
            client_frame_ms: 16,
            stall_frames_ms: &[],
            ms_per_stall_tick: 16,
            total_ms: 15_000,
        });
        assert!(out.connected, "{name}: connected");
        assert_eq!(out.backwards, 0, "{name}: monotonic");
        assert_eq!(out.clock_resyncs, 0, "{name}: no resyncs");
        assert_eq!(out.clock_steps_back, 0, "{name}: no step backs");
        assert_eq!(out.driver.resets, 0, "{name}: no prediction resets");
        assert_eq!(out.inputs_too_far_ahead, 0, "{name}: no too-far inputs");
        assert!(
            out.lag_max <= CLOCK_STEP_TICKS,
            "{name}: healthy lead {} exceeded {CLOCK_STEP_TICKS}",
            out.lag_max
        );
        assert!(
            out.recovery_off_max <= 2,
            "{name}: healthy estimate offset {} exceeded 2 ticks",
            out.recovery_off_max
        );
        assert_eq!(out.recovery_missed, 0, "{name}: no missed inputs");
        assert!(
            (out.end_clock_rate - 1.0).abs() < 1e-6,
            "{name}: healthy clock_rate stayed 1.0, got {:.3}",
            out.end_clock_rate
        );
        assert_eq!(
            out.end_rate_state,
            ClockRateState::Nominal,
            "{name}: healthy clock_rate_state stayed Nominal"
        );
    }
}
