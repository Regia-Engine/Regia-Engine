// SPDX-License-Identifier: MPL-2.0
//! World steps and delta cost of predictive state deltas at 8, 20 and 40 seats: one predicted base per
//! seat against one [`SharedBase`] for all of them (ADR-16965), over the same synthetic world.
//!
//! The world is `units` units in integer state (23 bytes each) that push each other apart, a 60 Hz sim
//! with a state send every third tick. Two teams each have 40 private ranges and every seat has 4 of its
//! own. Every send defers 5 % of the public ranges for everyone and 5 % of the private ranges of each seat.
//! Between sends a few units get orders and one takes damage, which the prediction does not know.
//!
//! - `per_seat`: every seat's own state is stepped three ticks, its target is built and encoded with
//!   [`RangeDeltaEncoder`]. The steps are spread over the pool, one seat per job.
//! - `shared`: [`SharedBase::begin`], one step of three ticks, [`SharedBase::send`].
//!
//! The run fails when any seat's delta bytes differ between the two.
//!
//! `cargo run --release -p regia_net --no-default-features --example net_shared_base_bench -- [units] [workers] [sends]`
//! (defaults 300, 8, 100 sends after 10 warm-up sends). Prints one line per seat count and path: world
//! steps per tick, and medians over the sends of the prediction and delta times and the bytes per seat.

use std::time::Instant;

use regia_core::tasks::{TaskPoolOptions, init, par_chunks_mut};
use regia_net::range_delta::{DeltaTarget, RangeDeltaEncoder, RangeKey, RangeSnapshot};
use regia_net::shared_base::{SharedBase, SharedBaseConfig, SharedPrediction, SharedTarget};
use regia_net::{NetTick, PeerId};

const SEATS: [usize; 3] = [8, 20, 40];
const SEND_EVERY: u32 = 3;
const UNIT: u32 = 1;
/// The first private kind: team ranges, then each seat's own.
const TEAM: u32 = 8;
const OWN: u32 = 9;
const TEAM_RANGES: u64 = 40;
const OWN_RANGES: u64 = 4;

/// A deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// One unit: position, velocity, heading, health and flags.
#[derive(Clone, Copy, Default)]
struct Unit {
    id: u64,
    pos: [i32; 3],
    vel: [i16; 3],
    heading: u16,
    health: u16,
    flags: u8,
}

impl Unit {
    fn write(&self, out: &mut Vec<u8>) {
        out.clear();
        for p in self.pos {
            out.extend_from_slice(&p.to_le_bytes());
        }
        for v in self.vel {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.heading.to_le_bytes());
        out.extend_from_slice(&self.health.to_le_bytes());
        out.push(self.flags);
    }

    fn read(id: u64, bytes: &[u8]) -> Option<Self> {
        let word = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?));
        let long = |at: usize| Some(i32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
        Some(Self {
            id,
            pos: [long(0)?, long(4)?, long(8)?],
            vel: [
                word(12)?.cast_signed(),
                word(14)?.cast_signed(),
                word(16)?.cast_signed(),
            ],
            heading: word(18)?,
            health: word(20)?,
            flags: *bytes.get(22)?,
        })
    }
}

/// One tick: units push apart within 6 m, then move.
fn step(units: &mut [Unit]) {
    let before: Vec<[i32; 3]> = units.iter().map(|u| u.pos).collect();
    for unit in units.iter_mut() {
        let mut push = [0i32; 2];
        for other in &before {
            let (dx, dy) = (unit.pos[0] - other[0], unit.pos[1] - other[1]);
            if dx.abs() + dy.abs() < 6_000 {
                push[0] += dx.signum();
                push[1] += dy.signum();
            }
        }
        for (axis, p) in unit.pos.iter_mut().enumerate() {
            *p += i32::from(unit.vel[axis]) + push.get(axis).copied().unwrap_or(0);
        }
        unit.heading = unit.heading.wrapping_add_signed(unit.vel[0] / 8);
    }
}

/// A world the bench steps from ranges to ranges, reusing its buffers.
#[derive(Default)]
struct Fork {
    units: Vec<Unit>,
    bytes: Vec<u8>,
}

impl Fork {
    /// Steps the public ranges of `from` into `out`.
    fn predict(&mut self, from: &RangeSnapshot, out: &mut RangeSnapshot) -> Result<(), String> {
        self.units.clear();
        self.units.extend(
            from.iter()
                .take_while(|(key, _)| key.kind == UNIT)
                .filter_map(|(key, bytes)| Unit::read(key.sub, bytes)),
        );
        for _ in 0..SEND_EVERY {
            step(&mut self.units);
        }
        out.clear();
        for unit in &self.units {
            unit.write(&mut self.bytes);
            out.push(RangeKey::new(UNIT, unit.id), &self.bytes)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// The true private ranges of every seat with their masks, in key order: bits 0 and 1 are the teams, bit
/// `2 + seat` one seat.
fn private_ranges(seats: usize, send: u64) -> Vec<(RangeKey, u64, [u8; 16])> {
    let mut out = Vec::new();
    let mut value = |key: RangeKey, mask: u64| {
        let mut rng = Rng((key.sub << 8 | u64::from(key.kind)) + 1);
        // A range changes about every second send.
        let epoch = (send + rng.below(2)) / 2;
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&rng.next().to_le_bytes());
        bytes[8..].copy_from_slice(&epoch.to_le_bytes());
        out.push((key, mask, bytes));
    };
    for sub in 0..TEAM_RANGES * 2 {
        value(RangeKey::new(TEAM, sub), 1 << (sub / TEAM_RANGES));
    }
    for sub in 0..OWN_RANGES * seats as u64 {
        value(RangeKey::new(OWN, sub), 1 << (2 + sub / OWN_RANGES));
    }
    out
}

fn mask(seat: usize) -> u64 {
    1 << (seat % 2) | 1 << (2 + seat)
}

/// Whether range `key` is deferred at send `send` for `salt` (a seat, or everyone): 5 % of them.
fn deferred(key: RangeKey, send: u64, salt: u64) -> bool {
    Rng((key.sub << 20 ^ u64::from(key.kind) << 12 ^ send << 40 ^ salt << 4) | 1)
        .next()
        .rotate_left(23)
        .is_multiple_of(20)
}

const EVERYONE: u64 = 99;

/// One seat of the per-seat path: the state it holds, and its base and target of this send.
#[derive(Default)]
struct OwnBase {
    fork: Fork,
    state: RangeSnapshot,
    base: RangeSnapshot,
    target: RangeSnapshot,
    encoder: RangeDeltaEncoder,
    out: Vec<u8>,
    failed: bool,
}

impl OwnBase {
    fn predict(&mut self) -> Result<(), String> {
        self.fork.predict(&self.state, &mut self.base)?;
        for (key, bytes) in self.state.iter().filter(|(key, _)| key.kind != UNIT) {
            self.base.push(key, bytes).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn build(
        &mut self,
        seat: usize,
        send: u64,
        public: &RangeSnapshot,
        private: &[(RangeKey, u64, [u8; 16])],
        full: bool,
    ) -> Result<(), String> {
        self.target.clear();
        for (key, bytes) in public.iter() {
            let value = if !full && deferred(key, send, EVERYONE) {
                self.base.get(key)
            } else {
                Some(bytes)
            };
            if let Some(bytes) = value {
                self.target.push(key, bytes).map_err(|e| e.to_string())?;
            }
        }
        for (key, range_mask, bytes) in private {
            if range_mask & mask(seat) == 0 {
                continue;
            }
            let value = if !full && deferred(*key, send, seat as u64) {
                self.base.get(*key)
            } else {
                Some(&bytes[..])
            };
            if let Some(bytes) = value {
                self.target.push(*key, bytes).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

fn ms(from: Instant) -> f64 {
    from.elapsed().as_secs_f64() * 1e3
}

fn run(seats: usize, units: u64, workers: usize, sends: u64) -> Result<(), String> {
    let warm = 10u64;
    let mut rng = Rng(0x5EA7_0000_0001 ^ units);
    let mut world: Vec<Unit> = (0..units)
        .map(|id| Unit {
            id,
            pos: [rng.below(300_000) as i32, rng.below(300_000) as i32, 0],
            vel: [rng.below(200) as i16 - 100, rng.below(200) as i16 - 100, 0],
            heading: rng.next() as u16,
            health: 1_000,
            flags: (id % 2) as u8,
        })
        .collect();

    let mut own: Vec<OwnBase> = (0..seats).map(|_| OwnBase::default()).collect();
    let config = SharedBaseConfig::new(TEAM);
    let mut shared = SharedBase::new(config);
    shared.set_workers(workers);
    for seat in 0..seats {
        shared.add_seat(PeerId(seat as u32), mask(seat));
    }
    let mut target = SharedTarget::new(&config);
    let mut fork = Fork::default();
    let mut predicted = RangeSnapshot::new();
    let mut public = RangeSnapshot::new();
    let mut scratch = Vec::new();
    let (mut own_steps, mut own_predict, mut own_delta) = (0u64, Vec::new(), Vec::new());
    let (mut one_predict, mut one_delta, mut bytes) = (Vec::new(), Vec::new(), Vec::new());

    for send in 0..warm + sends {
        for _ in 0..SEND_EVERY {
            step(&mut world);
        }
        for _ in 0..units / 20 {
            if let Some(unit) = world.get_mut(rng.below(units) as usize) {
                unit.vel = [rng.below(200) as i16 - 100, rng.below(200) as i16 - 100, 0];
            }
        }
        if let Some(unit) = world.get_mut(rng.below(units) as usize) {
            unit.health = unit.health.saturating_sub(40);
        }
        public.clear();
        for unit in &world {
            unit.write(&mut scratch);
            public
                .push(RangeKey::new(UNIT, unit.id), &scratch)
                .map_err(|e| e.to_string())?;
        }
        let private = private_ranges(seats, send);
        let full = send == 0;
        let timed = send >= warm;

        // One base per seat.
        let start = Instant::now();
        if !full {
            par_chunks_mut(&mut own, seats.div_ceil(workers.max(1)), |_, part| {
                for seat in part {
                    seat.failed = seat.predict().is_err();
                }
            });
            own_steps += seats as u64 * u64::from(SEND_EVERY);
        }
        if timed {
            own_predict.push(ms(start));
        }
        let start = Instant::now();
        for (seat, own) in own.iter_mut().enumerate() {
            own.build(seat, send, &public, &private, full)?;
        }
        par_chunks_mut(&mut own, seats.div_ceil(workers.max(1)), |_, part| {
            for seat in part {
                let base = (!full).then_some(&seat.base);
                let result = seat
                    .encoder
                    .encode(&seat.target, base, DeltaTarget::Shared, &mut seat.out);
                seat.failed |= result.is_err();
            }
        });
        if timed {
            own_delta.push(ms(start));
        }
        for seat in &mut own {
            if seat.failed {
                return Err("a per-seat prediction or delta failed".to_owned());
            }
            std::mem::swap(&mut seat.state, &mut seat.target);
        }

        // One shared base.
        let tick = NetTick(send as u32 * SEND_EVERY);
        let start = Instant::now();
        let begun = shared.begin(tick).map_err(|e| e.to_string())?;
        let stepped = match begun {
            Some(input) => {
                fork.predict(input.public, &mut predicted)?;
                true
            }
            None => false,
        };
        if timed {
            one_predict.push(ms(start));
        }
        let start = Instant::now();
        target.clear();
        for (key, bytes) in public.iter() {
            target.push_public(key, bytes).map_err(|e| e.to_string())?;
            if !full && deferred(key, send, EVERYONE) {
                shared.defer_all(key);
            }
        }
        for (key, range_mask, bytes) in &private {
            target
                .push_private(*key, *range_mask, bytes)
                .map_err(|e| e.to_string())?;
            for seat in 0..seats {
                if !full && range_mask & mask(seat) != 0 && deferred(*key, send, seat as u64) {
                    shared.defer(PeerId(seat as u32), *key);
                }
            }
        }
        let prediction = stepped.then_some(SharedPrediction {
            public: &predicted,
            steps: SEND_EVERY,
        });
        shared.send(prediction, &target).map_err(|e| e.to_string())?;
        if timed {
            one_delta.push(ms(start));
        }
        let mut total = 0usize;
        for (seat, own) in own.iter().enumerate() {
            let peer = PeerId(seat as u32);
            let delta = shared.delta(peer).map(|d| d.packet.delta).unwrap_or_default();
            if delta != own.out.as_slice() {
                return Err(format!("{seats} seats, send {send}: seat {seat}'s bytes differ"));
            }
            total += delta.len();
            shared.ack(peer, tick);
        }
        if timed {
            bytes.push(total as f64 / seats as f64);
        }
    }

    let ticks = (warm + sends - 1) * u64::from(SEND_EVERY);
    let stats = shared.stats();
    let bytes = median(&mut bytes);
    for (path, steps, predict, delta) in [
        (
            "per_seat",
            own_steps as f64 / ticks as f64,
            &mut own_predict,
            &mut own_delta,
        ),
        ("shared", stats.steps_per_tick, &mut one_predict, &mut one_delta),
    ] {
        println!(
            "shared_base path={path} seats={seats} units={units} workers={workers} sends={sends} \
             world_steps_per_tick={steps:.2} predict_ms={:.4} delta_ms={:.4} bytes_per_seat={bytes:.0}",
            median(predict),
            median(delta),
        );
    }
    Ok(())
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize, default: u64| -> Result<u64, String> {
        args.get(i).map_or(Ok(default), |s| {
            s.parse().map_err(|e| format!("argument {i} ({s}): {e}"))
        })
    };
    let units = arg(0, 300)?;
    let workers = arg(1, 8)? as usize;
    let sends = arg(2, 100)?;
    init(TaskPoolOptions {
        compute_threads: Some(workers.max(1)),
        ..Default::default()
    });
    for seats in SEATS {
        run(seats, units, workers, sends)?;
    }
    Ok(())
}
