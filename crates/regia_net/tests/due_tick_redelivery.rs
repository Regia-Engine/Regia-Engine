// SPDX-License-Identifier: MPL-2.0
//! A game applies each input tick once across a clock step (ADR-20133).
//!
//! After a server stall the client's tick estimate steps back, and the due input ticks restart at
//! the server's tick with fresh inputs (ADR-16146): ticks the game already took come due again.
//! [`NetClient::due_ticks`] marks those with [`DueTick::redelivered`]. One client and a 60 Hz
//! server over the loopback net in virtual time: 30 ms one way, a client frame every 16 ms.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use regia_net::prelude::*;
use regia_net::{CryptoMode, DueTick, LoopbackSocket};

struct Game;
impl NetGame for Game {
    type Message = Vec<u8>;
    type Input = i32;
    type JoinData = ();
    const GAME_ID: &'static str = "test.due-tick-redelivery";
    const PROTOCOL_VERSION: u32 = 1;
}

const HZ: u32 = 60;
const FRAME_MS: u64 = 16;
const SETTLE_MS: u64 = 5_000;
const AFTER_MS: u64 = 6_000;

fn conditioner(seed: u64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed,
        delay_ms: 30,
        ..ConditionerConfig::default()
    }
}

/// One client frame's due tick, as the game saw it.
#[derive(Debug, Clone, Copy)]
struct Seen {
    at_ms: u64,
    due: DueTick,
}

struct Rig {
    server: NetServer<Game, LoopbackSocket>,
    client: NetClient<Game, LoopbackSocket>,
    ticker: TickClock,
    now: u64,
    server_last_ms: u64,
    seen: Vec<Seen>,
    /// Server ticks simulated without the client's input: when.
    missed_at: Vec<u64>,
}

impl Rig {
    /// A connected, settled client. `restamp` sets the option; `None` keeps the default.
    fn new(restamp: Option<bool>) -> Self {
        let server_addr = SocketAddr::from(([127, 0, 0, 1], 7777));
        let net = LoopbackNet::new();
        let server = NetServer::with_secret(
            net.bind(server_addr).expect("bind"),
            ServerConfig {
                crypto: CryptoMode::Required,
                tick_rate_hz: HZ,
                conditioner: conditioner(3),
                ..ServerConfig::default()
            },
            [7; 32],
        );
        let mut config = ClientConfig {
            crypto: CryptoMode::Required,
            conditioner: conditioner(4),
            ..ClientConfig::default()
        };
        if let Some(on) = restamp {
            config.restamp_after_clock_step = on;
        }
        let socket = net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind");
        let client = NetClient::connect(socket, server_addr, config, &()).expect("connect");
        let mut rig = Self {
            server,
            client,
            ticker: TickClock::new(HZ, 8),
            now: 0,
            server_last_ms: 0,
            seen: Vec::new(),
            missed_at: Vec::new(),
        };
        rig.run(SETTLE_MS, true);
        assert!(rig.client.is_connected(), "connects");
        rig
    }

    fn run(&mut self, ms: u64, server_live: bool) {
        for _ in 0..ms {
            self.step(server_live);
        }
    }

    fn step(&mut self, server_live: bool) {
        let now = self.now;
        if now.is_multiple_of(FRAME_MS) {
            self.client.receive(now);
            while self.client.poll_event().is_some() {}
            for due in self.client.due_ticks(now) {
                self.seen.push(Seen { at_ms: now, due });
                self.client.send_input(due.tick, due.tick as i32).expect("queued");
            }
            self.client.flush(now);
        }
        if server_live {
            // On its return a stalled host runs at most 8 catch-up ticks and drops the rest.
            let ticks = self.ticker.advance(now - self.server_last_ms);
            self.server_last_ms = now;
            if ticks > 0 {
                self.server.receive(now);
                while self.server.poll_event().is_some() {}
                for _ in 0..ticks {
                    let peer = self.client.peer_id();
                    let before = peer.map(|p| self.server.driver().missed(p));
                    self.server.advance_tick(|_, _| {});
                    if peer.map(|p| self.server.driver().missed(p)) != before {
                        self.missed_at.push(now);
                    }
                }
                self.server.flush(now);
            }
        }
        self.now += 1;
    }

    /// Times each tick reached the game.
    fn delivered(&self) -> BTreeMap<u64, u32> {
        count(self.seen.iter().map(|s| s.due.tick))
    }

    /// The longest stretch from `from` on without a due tick, milliseconds.
    fn due_gap(&self, from: u64) -> u64 {
        let mut last = from;
        let mut worst = 0;
        for at in self.seen.iter().map(|s| s.at_ms).filter(|at| *at >= from) {
            worst = worst.max(at - last);
            last = at;
        }
        worst.max(self.now - last)
    }
}

fn count(ticks: impl Iterator<Item = u64>) -> BTreeMap<u64, u32> {
    let mut times = BTreeMap::new();
    for tick in ticks {
        *times.entry(tick).or_insert(0) += 1;
    }
    times
}

/// Each tick from the first to the last is in `applied` exactly once.
fn assert_each_once(name: &str, applied: &BTreeMap<u64, u32>) {
    let twice: Vec<_> = applied.iter().filter(|(_, n)| **n != 1).collect();
    assert!(
        twice.is_empty(),
        "{name}: {} ticks applied more than once, first {:?}",
        twice.len(),
        twice.first()
    );
    let (first, last) = (
        *applied.keys().next().expect("ticks"),
        *applied.keys().next_back().expect("ticks"),
    );
    assert_eq!(applied.len() as u64, last - first + 1, "{name}: no tick left out");
}

/// A server silent for `stall_ms`, then back; with `skip0` it starts a new tick timeline.
fn stalled(restamp: Option<bool>, stall_ms: u64, skip0: bool) -> (Rig, u64) {
    let mut rig = Rig::new(restamp);
    rig.run(stall_ms, false);
    let back = rig.now;
    if skip0 {
        rig.server.skip_ticks(0);
    }
    rig.run(AFTER_MS, true);
    (rig, back)
}

/// Restamping is the default. A consumer that applies only fresh ticks applies each one once,
/// after a step back and after a re-anchor; the flag marks the repeats and nothing else.
#[test]
fn a_clock_step_applies_each_tick_once_with_the_flag() {
    assert!(ClientConfig::default().restamp_after_clock_step);
    for (name, stall_ms, skip0) in [
        ("stall-2s", 2_000, false),
        ("stall-7s", 7_000, false),
        ("stall-2s-skip0", 2_000, true),
    ] {
        let (rig, back) = stalled(None, stall_ms, skip0);
        let jumps = (rig.client.clock_steps_back(), rig.client.clock_reanchors());
        assert_eq!(
            jumps,
            if skip0 { (0, 1) } else { (1, 0) },
            "{name}: one jump back"
        );

        let repeats = rig.delivered().values().filter(|n| **n > 1).count() as u64;
        assert!(repeats > 0, "{name}: the step makes ticks due again");
        assert_each_once(
            name,
            &count(rig.seen.iter().filter(|s| !s.due.redelivered).map(|s| s.due.tick)),
        );
        let mut before = std::collections::BTreeSet::new();
        for s in &rig.seen {
            assert_eq!(s.due.redelivered, !before.insert(s.due.tick), "{name}: {s:?}");
        }
        assert_eq!(rig.client.ticks_redelivered(), repeats, "{name}: counted");
        let timing = rig.client.input_timing().expect("connected");
        assert_eq!(timing.ticks_redelivered, repeats, "{name}: in net.status");
        // The restamp still does its work: inputs resume soon after the server is back.
        assert!(
            rig.due_gap(back) <= 250,
            "{name}: due gap {} ms",
            rig.due_gap(back)
        );
        println!(
            "{name}: {repeats} ticks redelivered, due gap {} ms",
            rig.due_gap(back)
        );
    }
}

/// With restamping off no tick comes due twice and none is flagged: the ticks wait until the
/// estimate passes the last one returned (the rule before ADR-16146), then inputs arrive again.
#[test]
fn without_restamping_no_tick_comes_due_twice() {
    for (stall_ms, skip0) in [(2_000, false), (2_000, true)] {
        let (rig, back) = stalled(Some(false), stall_ms, skip0);
        assert_eq!(
            rig.client.clock_steps_back() + rig.client.clock_reanchors(),
            1,
            "the clock still jumps back"
        );
        assert_each_once("off", &rig.delivered());
        assert!(rig.seen.windows(2).all(|w| w[1].due.tick == w[0].due.tick + 1));
        assert!(rig.seen.iter().all(|s| !s.due.redelivered));
        assert_eq!(rig.client.ticks_redelivered(), 0);
        assert!(
            rig.due_gap(back) > 500,
            "the ticks wait for the estimate: {} ms",
            rig.due_gap(back)
        );
        assert!(
            rig.missed_at.iter().all(|at| *at < back + 4_000),
            "inputs arrive again: last miss {:?}, back at {back}",
            rig.missed_at.last()
        );
        println!("off (skip0 {skip0}): due gap {} ms", rig.due_gap(back));
    }
}

/// Without a clock step nothing is flagged, whatever the option.
#[test]
fn a_steady_link_flags_nothing() {
    for restamp in [true, false] {
        let mut rig = Rig::new(Some(restamp));
        rig.run(3_000, true);
        assert_each_once("steady", &rig.delivered());
        assert!(rig.seen.iter().all(|s| !s.due.redelivered));
        assert_eq!(rig.client.ticks_redelivered(), 0);
    }
}

/// Ticks taken through `due_input_ticks` count as delivered too, so the two calls mix.
#[test]
fn the_plain_range_and_the_flagged_ticks_share_one_record() {
    let mut rig = Rig::new(None);
    let mut frames = 0;
    let mut taken = std::collections::BTreeSet::new();
    let mut again = 0;
    taken.extend(rig.seen.iter().map(|s| s.due.tick));
    for ms in 0..(2_000 + AFTER_MS) {
        let now = rig.now;
        if now.is_multiple_of(FRAME_MS) {
            rig.client.receive(now);
            frames += 1;
            if frames % 2 == 0 {
                taken.extend(rig.client.due_input_ticks(now));
            } else {
                for due in rig.client.due_ticks(now) {
                    assert_eq!(due.redelivered, !taken.insert(due.tick), "{due:?}");
                    again += u32::from(due.redelivered);
                }
            }
            rig.client.flush(now);
        }
        // The loop above polls the client; step only the server, stalled for the first 2 s.
        if ms >= 2_000 {
            let ticks = rig.ticker.advance(now - rig.server_last_ms);
            rig.server_last_ms = now;
            rig.server.receive(now);
            for _ in 0..ticks {
                rig.server.advance_tick(|_, _| {});
            }
            rig.server.flush(now);
        }
        rig.now += 1;
    }
    assert!(again > 0, "the step makes ticks due again");
}

/// Settings saved before the option existed read as its default.
#[test]
fn a_saved_config_without_the_option_restamps() {
    let mut saved = serde_json::to_value(ClientConfig::default()).expect("writes");
    let fields = saved.as_object_mut().expect("object");
    assert_eq!(fields.remove("restamp_after_clock_step"), Some(true.into()));
    let read: ClientConfig = serde_json::from_value(saved).expect("reads");
    assert_eq!(read, ClientConfig::default());
}
