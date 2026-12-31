// SPDX-License-Identifier: MPL-2.0
//! How fast the client's tick estimate and its input stream come back after a hitch (spec 120
//! § 9.1, ADR-16146).
//!
//! A server that stops ticking for `n` seconds and then runs at most 8 catch-up ticks (a
//! [`TickClock`] with a catch-up cap, the rest dropped) is `n` seconds behind the client's
//! estimate when it returns. Until the estimate meets it again every input the client stamps is
//! `n` seconds ahead, past the server's 64-tick input buffer, and dropped; and once the estimate
//! has stepped back, the inputs must resume at once, not after the estimate has climbed back
//! past the last tick stamped before the step. The same bounds hold for a client that freezes, a
//! burst of loss and a link whose queue fills and drains (bufferbloat), and for a server that
//! skips the lost ticks with `NetServer::skip_ticks` (one re-anchor, no compounding step back).
//!
//! One client and a 60 Hz server over the loopback net, the crate's conditioner on both
//! directions, 1 ms steps, seeded, virtual time (no wall clock, no sleeps). The client runs a
//! frame every 16 ms and stamps its inputs with `NetClient::due_input_ticks`.

use std::net::SocketAddr;

use regia_net::feedback::CLOCK_STEP_TICKS;
use regia_net::prelude::*;
use regia_net::{CryptoMode, LoopbackSocket};

struct Game;
impl NetGame for Game {
    type Message = Vec<u8>;
    type Input = i32;
    type JoinData = ();
    const GAME_ID: &'static str = "test.clock-stall-recovery";
    const PROTOCOL_VERSION: u32 = 1;
}

type Server = NetServer<Game, LoopbackSocket>;
type Client = NetClient<Game, LoopbackSocket>;

const SERVER: u16 = 7777;
const HZ: u32 = 60;
const FRAME_MS: u64 = 16;
/// One-way delay of the path, milliseconds (a 60 ms round trip).
const ONE_WAY_MS: u64 = 30;
/// Time from the connect to the start of a scenario: the estimate and the input lead settled.
const SETTLE_MS: u64 = 5_000;
/// Time a scenario runs on after its event ends.
const AFTER_MS: u64 = 6_000;

/// The estimate is within [`CLOCK_STEP_TICKS`] of the server's tick this long after a server
/// that stalled is back, milliseconds.
const STALL_BACK_MS: u64 = 1_000;
/// Longest run of server ticks without the client's input in time, from a server's return on.
const STALL_MISSED_RUN_TICKS: usize = 15;
/// Longest stretch a live, connected client goes without a due input tick, milliseconds.
const DUE_GAP_MS: u64 = 250;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn conditioner(seed: u64, delay: u64, loss: f64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed,
        loss,
        delay_ms: delay,
        ..ConditionerConfig::default()
    }
}

/// One connected client and its server, stepped in 1 ms steps, with what they did logged.
struct Rig {
    server: Server,
    client: Client,
    ticker: TickClock,
    now: u64,
    /// When the server last advanced its tick clock (it reads no time while it stalls).
    server_last_ms: u64,
    /// The estimate minus the server's tick at each client frame: `(ms, ticks)`.
    off: Vec<(u64, i64)>,
    /// Each server tick for the client: `(ms, missed)`.
    ticks: Vec<(u64, bool)>,
    /// Client frames on which `due_input_ticks` returned at least one tick.
    due_at: Vec<u64>,
    /// Every tick `due_input_ticks` returned, in the order it did: `(ms, tick)`.
    due: Vec<(u64, u64)>,
}

impl Rig {
    fn new(seed: u64) -> Self {
        Self::with_config(seed, ClientConfig::default())
    }

    /// A rig whose client connects with `base`, the crypto mode and the conditioner set over it.
    fn with_config(seed: u64, base: ClientConfig) -> Self {
        let net = LoopbackNet::new();
        let server_config = ServerConfig {
            crypto: CryptoMode::Required,
            tick_rate_hz: HZ,
            conditioner: conditioner(seed * 2 + 1, ONE_WAY_MS, 0.0),
            ..ServerConfig::default()
        };
        let server = NetServer::with_secret(net.bind(addr(SERVER)).expect("bind"), server_config, [7; 32]);
        let client_config = ClientConfig {
            crypto: CryptoMode::Required,
            conditioner: conditioner(seed * 2 + 2, ONE_WAY_MS, 0.0),
            ..base
        };
        let client = NetClient::connect(net.bind(addr(0)).expect("bind"), addr(SERVER), client_config, &())
            .expect("connect");
        let mut rig = Self {
            server,
            client,
            ticker: TickClock::new(HZ, 8),
            now: 0,
            server_last_ms: 0,
            off: Vec::new(),
            ticks: Vec::new(),
            due_at: Vec::new(),
            due: Vec::new(),
        };
        while !rig.client.is_connected() && rig.now < 10_000 {
            rig.step(true, true);
        }
        assert!(rig.client.is_connected(), "connects");
        rig.run(SETTLE_MS, true, true);
        rig
    }

    /// Both ends' conditioners at `delay` one way and `loss` per direction.
    fn path(&mut self, delay: u64, loss: f64, seed: u64) {
        self.server
            .set_conditioner(conditioner(seed * 2 + 1, delay, loss));
        self.client
            .set_conditioner(conditioner(seed * 2 + 2, delay, loss));
    }

    fn run(&mut self, ms: u64, server_live: bool, client_live: bool) {
        for _ in 0..ms {
            self.step(server_live, client_live);
        }
    }

    fn step(&mut self, server_live: bool, client_live: bool) {
        let now = self.now;
        if client_live && now.is_multiple_of(FRAME_MS) {
            self.client.receive(now);
            while self.client.poll_event().is_some() {}
            if self.client.is_connected() {
                let due = self.client.due_input_ticks(now);
                if !due.is_empty() {
                    self.due_at.push(now);
                }
                for tick in due {
                    self.due.push((now, tick));
                    let _ = self.client.send_input(tick, tick as i32);
                }
                let off = self.client.estimated_server_tick(now) as i64 - self.server.driver().tick() as i64;
                self.off.push((now, off));
            }
            self.client.flush(now);
        }
        if server_live {
            // A stalled host reads no time: on its return the clock runs at most 8 catch-up
            // ticks and drops the rest.
            let ticks = self.ticker.advance(now - self.server_last_ms);
            self.server_last_ms = now;
            if ticks > 0 {
                self.server.receive(now);
                while self.server.poll_event().is_some() {}
                for _ in 0..ticks {
                    let peer = self.client.peer_id();
                    let before = peer.map(|p| self.server.driver().missed(p));
                    self.server.advance_tick(|_, _| {});
                    if let (Some(p), Some(before)) = (peer, before) {
                        self.ticks.push((now, self.server.driver().missed(p) != before));
                    }
                }
                self.server.flush(now);
            }
        }
        self.now += 1;
    }

    /// Milliseconds from `from` to the last client frame at which the estimate was more than
    /// [`CLOCK_STEP_TICKS`] off the server's tick (0: never after `from`).
    fn back_after(&self, from: u64) -> u64 {
        self.off
            .iter()
            .filter(|(at, off)| *at >= from && off.unsigned_abs() > CLOCK_STEP_TICKS)
            .map(|(at, _)| at - from + 1)
            .max()
            .unwrap_or(0)
    }

    /// The longest run of consecutive server ticks from `from` on without the client's input.
    fn missed_run(&self, from: u64) -> usize {
        let mut run = 0;
        let mut worst = 0;
        for (_, missed) in self.ticks.iter().filter(|(at, _)| *at >= from) {
            run = if *missed { run + 1 } else { 0 };
            worst = worst.max(run);
        }
        worst
    }

    /// Server ticks from `from` on without the client's input.
    fn missed(&self, from: u64) -> usize {
        self.ticks.iter().filter(|(at, m)| *at >= from && *m).count()
    }

    /// The longest stretch from `from` on with no due input tick on a live client frame,
    /// milliseconds.
    fn due_gap(&self, from: u64) -> u64 {
        let mut last = from;
        let mut worst = 0;
        for at in self.due_at.iter().copied().filter(|at| *at >= from) {
            worst = worst.max(at - last);
            last = at;
        }
        worst.max(self.now.saturating_sub(last))
    }

    /// Ticks `due_input_ticks` returned more than once over the whole run, as `(ms, tick)` of each
    /// repeat.
    fn repeated_due(&self) -> Vec<(u64, u64)> {
        let mut seen = std::collections::BTreeSet::new();
        self.due
            .iter()
            .copied()
            .filter(|(_, tick)| !seen.insert(*tick))
            .collect()
    }

    fn report(&self, name: &str, from: u64) {
        println!(
            "clock-stall {name}: back after {} ms, missed {} (longest run {}), due gap {} ms, steps back {}, \
             resyncs {}, reanchors {}, most off {}",
            self.back_after(from),
            self.missed(from),
            self.missed_run(from),
            self.due_gap(from),
            self.client.clock_steps_back(),
            self.client.clock_resyncs(),
            self.client.clock_reanchors(),
            self.off
                .iter()
                .filter(|(at, _)| *at >= from)
                .map(|(_, o)| o.abs())
                .max()
                .unwrap_or(0),
        );
    }
}

/// A server that stalls `stall_ms` and, when `skip` is set, skips the ticks it dropped with
/// `NetServer::skip_ticks` on its return. Returns the rig and the instant the server came back.
fn server_stall(stall_ms: u64, skip: bool, seed: u64) -> (Rig, u64) {
    let mut rig = Rig::new(seed);
    rig.run(stall_ms, false, true);
    let back = rig.now;
    if skip {
        // The host knows the wall time it lost: the catch-up cap runs 8 of the ticks, the rest
        // are skipped.
        let lost = stall_ms * u64::from(HZ) / 1_000;
        rig.server.skip_ticks(lost.saturating_sub(8));
    }
    rig.run(AFTER_MS, true, true);
    (rig, back)
}

fn assert_server_stall(name: &str, rig: &Rig, back: u64) {
    rig.report(name, back);
    assert!(
        rig.back_after(back) <= STALL_BACK_MS,
        "{name}: the estimate meets the server within {STALL_BACK_MS} ms of its return: {} ms",
        rig.back_after(back)
    );
    assert!(
        rig.missed_run(back) <= STALL_MISSED_RUN_TICKS,
        "{name}: inputs keep reaching the server after its return: a run of {} ticks without one",
        rig.missed_run(back)
    );
    assert!(
        rig.due_gap(back) <= DUE_GAP_MS,
        "{name}: due_input_ticks resumes from the server's tick, no gap of {} ms",
        rig.due_gap(back)
    );
    assert_eq!(rig.client.clock_resyncs(), 0, "{name}: no forward resync");
}

/// A 2 s server stall: one step back within a second, and the inputs never stop.
#[test]
fn a_two_second_server_stall_is_met_within_a_second() {
    let (rig, back) = server_stall(2_000, false, 1);
    assert_server_stall("server-stall-2s", &rig, back);
    assert_eq!(rig.client.clock_steps_back(), 1, "one step back");
}

/// A 7 s server stall (past a 4 s prediction cap at 60 Hz): the same bounds as 2 s.
#[test]
fn a_seven_second_server_stall_is_met_within_a_second() {
    let (rig, back) = server_stall(7_000, false, 2);
    assert_server_stall("server-stall-7s", &rig, back);
    assert_eq!(rig.client.clock_steps_back(), 1, "one step back");
}

/// A 2 s stall whose ticks the server skips: one re-anchor, and no step back of the filter on
/// top of it (the skip and the silence describe one jump).
#[test]
fn a_skip_after_a_server_stall_reanchors_once_without_a_step_back() {
    for (stall, seed) in [(2_000, 3), (7_000, 4)] {
        let (rig, back) = server_stall(stall, true, seed);
        let name = format!("server-stall-{stall}ms-skip");
        assert_server_stall(&name, &rig, back);
        assert_eq!(rig.client.clock_reanchors(), 1, "{name}: one re-anchor");
        assert_eq!(
            rig.client.clock_steps_back(),
            0,
            "{name}: no step back on top of it"
        );
    }
}

/// A server that stalls 2 s and skips nothing (`skip_ticks(0)`: its tick stood still while wall
/// time ran): the re-anchor puts the estimate on the server's tick, and the inputs resume there.
#[test]
fn a_zero_skip_after_a_server_stall_reanchors_and_inputs_resume() {
    let mut rig = Rig::new(5);
    rig.run(2_000, false, true);
    let back = rig.now;
    rig.server.skip_ticks(0);
    rig.run(AFTER_MS, true, true);
    assert_server_stall("server-stall-2s-skip0", &rig, back);
    assert_eq!(rig.client.clock_reanchors(), 1, "one re-anchor");
    assert_eq!(rig.client.clock_steps_back(), 0, "no step back on top of it");
}

/// A client that freezes 500 ms (a hitch of its own): no step either way, and its inputs reach
/// the server on time again within a quarter second of the thaw.
#[test]
fn a_half_second_client_freeze_recovers_within_a_quarter_second() {
    let mut rig = Rig::new(6);
    rig.run(500, true, false);
    let thaw = rig.now;
    rig.run(AFTER_MS, true, true);
    rig.report("client-freeze-500ms", thaw);
    let settled = thaw + DUE_GAP_MS;
    assert_eq!(
        rig.missed(settled),
        0,
        "inputs on time from {DUE_GAP_MS} ms after the thaw"
    );
    assert_eq!(
        rig.back_after(thaw),
        0,
        "the estimate stays within a step of the server"
    );
    assert!(
        rig.due_gap(thaw) <= DUE_GAP_MS,
        "no due gap: {} ms",
        rig.due_gap(thaw)
    );
    assert_eq!(rig.client.clock_steps_back(), 0, "no step back");
    assert_eq!(rig.client.clock_resyncs(), 0, "no forward resync");
}

/// A 2 s burst of 30 % loss both ways: the estimate stays within a step, inputs stamp on, and
/// every tick from half a second after the burst has its input.
#[test]
fn a_two_second_burst_of_30_percent_loss_recovers_within_half_a_second() {
    let mut rig = Rig::new(7);
    let from = rig.now;
    rig.path(ONE_WAY_MS, 0.30, 70);
    rig.run(2_000, true, true);
    let end = rig.now;
    rig.path(ONE_WAY_MS, 0.0, 71);
    rig.run(AFTER_MS, true, true);
    rig.report("loss-burst-2s-30pct", from);
    assert_eq!(
        rig.missed(end + 500),
        0,
        "inputs on time from 500 ms after the burst"
    );
    assert_eq!(
        rig.back_after(from),
        0,
        "the estimate stays within a step of the server"
    );
    assert!(
        rig.due_gap(from) <= DUE_GAP_MS,
        "no due gap: {} ms",
        rig.due_gap(from)
    );
    assert_eq!(rig.client.clock_steps_back(), 0, "no step back");
}

/// A link whose queue fills to 300 ms more one-way delay for 3 s and then drains: no step back
/// (a queue is not a server silence), inputs never stop being due, and the estimate is within a
/// step of the server and every tick has its input from 1.5 s after the drain.
#[test]
fn a_bufferbloat_spell_recovers_within_a_second_and_a_half() {
    let mut rig = Rig::new(8);
    let from = rig.now;
    rig.path(ONE_WAY_MS + 300, 0.0, 80);
    rig.run(3_000, true, true);
    let end = rig.now;
    rig.path(ONE_WAY_MS, 0.0, 81);
    rig.run(AFTER_MS, true, true);
    rig.report("bufferbloat-300ms-3s", end);
    assert!(
        rig.back_after(end) <= 1_500,
        "estimate back: {} ms",
        rig.back_after(end)
    );
    assert_eq!(
        rig.missed(end + 1_500),
        0,
        "inputs on time from 1.5 s after the drain"
    );
    assert!(
        rig.due_gap(from) <= DUE_GAP_MS,
        "no due gap: {} ms",
        rig.due_gap(from)
    );
    assert_eq!(rig.client.clock_steps_back(), 0, "no step back");
}

/// Server stalls that make the clock step back, milliseconds.
const RESTAMP_STALLS: [u64; 2] = [700, 1_300];
/// Longest spacing of two tick syncs, milliseconds: how far the target stood past the last sync
/// when the server stopped decides how many ticks a step back meets again, so the restamp tests
/// start their stall at each client frame of one spacing.
const SYNC_SPACING_MS: u64 = 256;

/// One run per client frame of a sync spacing: a client with `config` whose server stalls
/// `stall_ms` from that frame on and comes back. Returns each rig and the instant of the return.
fn stalls_at_every_sync_phase(config: &ClientConfig, stall_ms: u64) -> Vec<(Rig, u64)> {
    (0..SYNC_SPACING_MS)
        .step_by(FRAME_MS as usize)
        .map(|phase| {
            let mut rig = Rig::with_config(9, config.clone());
            rig.run(phase, true, true);
            rig.run(stall_ms, false, true);
            let back = rig.now;
            rig.run(AFTER_MS, true, true);
            (rig, back)
        })
        .collect()
}

/// With `restamp_after_clock_step` off, a step back hands no tick out a second time: the due ticks
/// wait for the target to pass the last one returned and go on from the tick after it, without a
/// hole, and the inputs then reach the server on time again.
#[test]
fn without_restamping_no_due_tick_is_returned_twice_after_a_server_stall() {
    let config = ClientConfig::default().with_restamp_after_clock_step(false);
    for stall in RESTAMP_STALLS {
        let mut stepped = 0;
        for (rig, back) in stalls_at_every_sync_phase(&config, stall) {
            let name = format!("server-stall-{stall}ms-no-restamp at {back} ms");
            rig.report(&name, back);
            stepped += rig.client.clock_steps_back();
            let repeated = rig.repeated_due();
            assert!(
                repeated.is_empty(),
                "{name}: {} ticks returned twice, the first at (ms, tick) {:?}",
                repeated.len(),
                repeated.first()
            );
            for pair in rig.due.windows(2) {
                assert_eq!(
                    pair[1].1,
                    pair[0].1 + 1,
                    "{name}: no tick skipped at {} ms",
                    pair[1].0
                );
            }
            // The estimate ran ahead by the stall at most, so by then it is past the old ticks.
            let settled = back + stall + STALL_BACK_MS;
            assert!(
                rig.due_gap(settled) <= DUE_GAP_MS,
                "{name}: the due ticks resume: a gap of {} ms",
                rig.due_gap(settled)
            );
            assert_eq!(
                rig.missed(settled),
                0,
                "{name}: inputs on time once the target passed the last tick stamped"
            );
        }
        assert!(stepped > 0, "{stall} ms: the clock steps back");
    }
}

/// By default a step back restarts the due ticks at the new target, once: ticks already returned
/// are returned a second time (ADR-16146). The runs are those of the test above, so each stall
/// there is one that repeats ticks with the setting on.
#[test]
fn by_default_due_ticks_restart_after_a_server_stall() {
    let config = ClientConfig::default();
    assert!(config.restamp_after_clock_step, "on by default");
    for stall in RESTAMP_STALLS {
        let mut repeats = 0;
        for (rig, back) in stalls_at_every_sync_phase(&config, stall) {
            let name = format!("server-stall-{stall}ms-restamp at {back} ms");
            rig.report(&name, back);
            repeats += rig.repeated_due().len();
            let restarts = rig.due.windows(2).filter(|p| p[1].1 <= p[0].1).count() as u64;
            assert!(
                restarts <= rig.client.clock_steps_back(),
                "{name}: {restarts} restarts, at most one for each step back"
            );
        }
        assert!(
            repeats > 0,
            "{stall} ms: ticks at and after the new target are returned again"
        );
    }
}
