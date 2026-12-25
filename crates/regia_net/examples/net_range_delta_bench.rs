// SPDX-License-Identifier: MPL-2.0
//! Cost of [`RangeDeltaBatch`] for an army-sized match: one dedicated host, 14 recipients on two
//! sides, `units` units of about 1.75 bodies each, a 60 Hz sim with a state send every third tick
//! (20 Hz). The canonical snapshot holds one keyed range per body (position, heading, velocity,
//! health, flags: 23 bytes); about 70 % of the units move between sends, health changes now and then,
//! and every send one unit dies and one spawns. Each side has a view adding private ranges for a tenth
//! of its own units; twelve recipients take their side's view and two take the shared snapshot.
//! Recipients acknowledge with a lag of one to three sends, and one recipient a send rejoins with a
//! full snapshot.
//!
//! `cargo run --release -p regia_net --no-default-features --example net_range_delta_bench -- [units] [workers] [sends]`
//! (defaults 200, 8, 200 sends after 20 warm-up sends; `workers` 1 is the serial reference). Prints
//! one `range` line: medians over the sends of the canonical build (snapshot and both views), the
//! batch's elapsed time and its jobs' summed own time, the bases' materialization (app-side
//! bookkeeping), bytes per recipient per send, ranges per snapshot, the batch's amortized cost per sim
//! tick and allocations per send (every thread).

// The counting global allocator is an `unsafe impl` by definition (ADR-8031, as in
// `net_relevance_bench`).
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use regia_core::tasks::{TaskPoolOptions, init};
use regia_net::range_delta::{
    DeltaTarget, RangeDeltaBatch, RangeDeltaConfig, RangeKey, RangeSnapshot, RangeView, RecipientDelta,
};

/// Counts allocations on every thread (the pool's workers too).
struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);

// SAFETY: forwards every call to the system allocator unchanged; the counter is an atomic.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller's contract for `alloc` is passed through.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System.alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller's contract for `realloc` is passed through.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const RECIPIENTS: usize = 14;
const SEND_EVERY: u32 = 3;
const HISTORY: usize = 4;
const BODY: u32 = 1;
const PRIVATE: u32 = 2;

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

/// One unit: integer state, as a deterministic sim would keep it.
struct Unit {
    id: u64,
    side: u8,
    parts: u8,
    pos: [i32; 3],
    vel: [i16; 3],
    heading: u16,
    health: u16,
    moving: bool,
}

impl Unit {
    fn spawn(rng: &mut Rng, id: u64) -> Self {
        Self {
            id,
            side: (id % 2) as u8,
            parts: if rng.below(4) < 3 { 2 } else { 1 },
            pos: [
                rng.below(300_000) as i32,
                rng.below(300_000) as i32,
                rng.below(2_000) as i32,
            ],
            vel: [0; 3],
            heading: rng.below(65_536) as u16,
            health: 1_000,
            moving: rng.below(10) < 7,
        }
    }

    fn step(&mut self, rng: &mut Rng) {
        if rng.below(90) == 0 {
            self.moving = !self.moving;
        }
        if self.moving {
            if rng.below(20) == 0 || self.vel == [0; 3] {
                self.vel = [rng.below(200) as i16 - 100, rng.below(200) as i16 - 100, 0];
                self.heading = self.heading.wrapping_add(rng.below(4_000) as u16);
            }
            for (p, v) in self.pos.iter_mut().zip(self.vel) {
                *p += i32::from(v);
            }
        } else {
            self.vel = [0; 3];
        }
        if rng.below(400) == 0 {
            self.health = self.health.saturating_sub(rng.below(120) as u16);
        }
    }

    /// The body range of part `part`: position, heading, velocity, health, flags.
    fn body(&self, part: u8, out: &mut Vec<u8>) {
        out.clear();
        for (axis, p) in self.pos.iter().enumerate() {
            let offset = if part == 0 { 0 } else { 150 * (axis as i32 + 1) };
            out.extend_from_slice(&(p + offset).to_le_bytes());
        }
        out.extend_from_slice(&self.heading.to_le_bytes());
        for v in self.vel {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.health.to_le_bytes());
        out.push(self.side | (u8::from(self.moving) << 1) | (part << 2));
    }
}

/// One send's snapshots as the recipients hold them after applying it.
#[derive(Default)]
struct Held {
    shared: RangeSnapshot,
    sides: [RangeSnapshot; 2],
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize, default: u64| -> Result<u64, String> {
        args.get(i).map_or(Ok(default), |s| {
            s.parse().map_err(|e| format!("argument {i} ({s}): {e}"))
        })
    };
    let units = arg(0, 200)?;
    let workers = arg(1, 8)? as usize;
    let sends = arg(2, 200)? as usize;
    let warm = 20usize;

    let pools = init(TaskPoolOptions {
        compute_threads: Some(workers.max(1)),
        ..Default::default()
    });
    let mut rng = Rng(0xA4D1_7E55_0000_0001 ^ units);
    let mut army: Vec<Unit> = (0..units).map(|id| Unit::spawn(&mut rng, id)).collect();
    let mut batch = RangeDeltaBatch::new(RangeDeltaConfig::default());
    batch.set_workers(workers);
    let mut shared = RangeSnapshot::new();
    let mut views = [RangeView::new(), RangeView::new()];
    let mut history: Vec<Held> = (0..HISTORY).map(|_| Held::default()).collect();
    let mut scratch = Vec::with_capacity(64);
    let mut private = [0u8; 16];

    let mut build = Vec::new();
    let mut elapsed = Vec::new();
    let mut jobs = Vec::new();
    let mut held_ms = Vec::new();
    let mut bytes = Vec::new();
    let mut allocs = Vec::new();
    let mut failures = 0usize;
    let mut ranges = 0usize;

    for send in 0..warm + sends {
        for _ in 0..SEND_EVERY {
            for unit in &mut army {
                unit.step(&mut rng);
            }
        }
        // One unit dies and one spawns per send.
        let dead = rng.below(army.len() as u64) as usize;
        army.remove(dead);
        army.push(Unit::spawn(&mut rng, units + send as u64));

        let allocs_before = ALLOCS.load(Ordering::Relaxed);
        let start = Instant::now();
        shared.clear();
        views[0].clear();
        views[1].clear();
        for unit in &army {
            for part in 0..unit.parts {
                unit.body(part, &mut scratch);
                shared
                    .push(RangeKey::new(BODY, unit.id * 4 + u64::from(part)), &scratch)
                    .map_err(|e| e.to_string())?;
            }
        }
        for unit in army.iter().filter(|u| u.id % 10 == 0) {
            private[..8].copy_from_slice(&unit.id.to_le_bytes());
            private[8..12].copy_from_slice(&unit.pos[0].to_le_bytes());
            private[12..].copy_from_slice(&unit.pos[1].to_le_bytes());
            views[usize::from(unit.side)]
                .set(RangeKey::new(PRIVATE, unit.id), &private)
                .map_err(|e| e.to_string())?;
        }
        let built = Instant::now();

        let rejoin = send % RECIPIENTS;
        let recipients: Vec<RecipientDelta<'_>> = (0..RECIPIENTS)
            .map(|i| {
                let side = usize::from(i >= RECIPIENTS / 2);
                let spectator = i == RECIPIENTS / 2 - 1 || i == RECIPIENTS - 1;
                let lag = 1 + i % 3;
                let base = if i == rejoin || send < lag {
                    None
                } else {
                    let held = &history[(send - lag) % HISTORY];
                    Some(if spectator {
                        &held.shared
                    } else {
                        &held.sides[side]
                    })
                };
                let target = if spectator {
                    DeltaTarget::Shared
                } else {
                    DeltaTarget::View(&views[side])
                };
                RecipientDelta { base, target }
            })
            .collect();
        batch.run(&shared, &recipients);
        let timings = batch.last_timings();
        drop(recipients);
        let ran = Instant::now();

        let held = &mut history[send % HISTORY];
        held.shared
            .assign_target(&shared, DeltaTarget::Shared)
            .map_err(|e| e.to_string())?;
        for (side, view) in views.iter().enumerate() {
            held.sides[side]
                .assign_target(&shared, DeltaTarget::View(view))
                .map_err(|e| e.to_string())?;
        }
        let kept = Instant::now();
        let allocs_after = ALLOCS.load(Ordering::Relaxed);

        let mut total = 0usize;
        for i in 0..RECIPIENTS {
            match batch.result(i) {
                Some(Ok(stats)) => total += stats.bytes,
                _ => failures += 1,
            }
        }
        if send >= warm {
            build.push((built - start).as_secs_f64() * 1e3);
            elapsed.push(timings.elapsed_ns as f64 / 1e6);
            jobs.push(timings.job_ns as f64 / 1e6);
            held_ms.push((kept - ran).as_secs_f64() * 1e3);
            bytes.push(total as f64 / RECIPIENTS as f64);
            allocs.push((allocs_after - allocs_before) as f64);
            ranges = shared.len();
        }
    }
    let batch_ms = median(&mut elapsed);
    println!(
        "range units={units} ranges={ranges} recipients={RECIPIENTS} workers={workers} pool={} sends={sends} \
         build_ms={:.4} batch_ms={batch_ms:.4} job_sum_ms={:.4} held_ms={:.4} per_tick_ms={:.4} \
         bytes_per_recipient={:.0} allocs_per_send={:.0} failures={failures}",
        pools.compute,
        median(&mut build),
        median(&mut jobs),
        median(&mut held_ms),
        batch_ms / f64::from(SEND_EVERY),
        median(&mut bytes),
        median(&mut allocs),
    );
    Ok(())
}
