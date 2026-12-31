// SPDX-License-Identifier: MPL-2.0
//! Server send cost of the external replication (spec 120 § 8.6) for an army-sized match: one
//! dedicated host, 14 recipients on two sides, `units` moving units of about 1.75 bodies each
//! (every body moves every tick), a 60 Hz sim with a state send every third tick (20 Hz), and
//! every body relevant to every recipient (a world class: no scope reduction). Each recipient
//! acknowledges every packet at once, so sends are deltas against the newest baseline, and the
//! byte cap per recipient binds: 1 Mbit/s is 6,250 bytes per send, 256 kbit/s 1,600.
//!
//! `cargo run --release -p regia_net --no-default-features --example net_external_send_bench -- [units] [rate] [mode] [workers] [sends]`
//! (defaults 200, 125000 bytes per second, parallel, 8 workers, 200 sends after 20 warm-up sends).
//! `mode` is `serial` (`send_tick`, the reference) or `parallel` (`send_tick_parallel` on the
//! compute pool with `workers` workers). Prints one `send` line per run: medians over the sends of
//! the whole send and, in parallel mode, its phases (records, delta jobs elapsed, the jobs' summed
//! own time, publish), the amortized cost per sim tick (a send's cost over its three ticks),
//! bytes per recipient per send and allocations per send (every thread).

// The counting global allocator is an `unsafe impl` by definition (ADR-8031, as in
// `net_relevance_bench`).
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use glam::{Quat, Vec3};
use regia_core::tasks::{TaskPoolOptions, init};
use regia_net::external_replication::{
    ExternalClass, ExternalConfig, ExternalInterpolator, ExternalReplication, ExternalSource,
    InterpolatorConfig,
};
use regia_net::interest::RelevanceShape;
use regia_net::{FieldDef, FieldKind, FieldValue, NetTick, PeerId, SnapshotSchema};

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

const RECIPIENTS: u32 = 14;
const SEND_EVERY: u32 = 3;
const TICK_HZ: f64 = 60.0;

/// One body: a unit's hull or one of its attached parts (turrets, carried craft).
struct Body {
    center: Vec3,
    radius: f32,
    phase: f32,
    side: u8,
}

/// The army: bodies orbiting their own centers on a 3 km field, two sides.
struct Army {
    bodies: Vec<Body>,
    time_s: f32,
}

impl Army {
    fn new(units: u32) -> Self {
        let mut state = 0x5eed_a12e_u64;
        let mut unit = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 40) as f32 / (1u64 << 24) as f32
        };
        let mut bodies = Vec::new();
        for u in 0..units {
            let side = (u % 2) as u8;
            let x = (unit() * 2.0 - 1.0) * 1500.0;
            let z = (unit() * 2.0 - 1.0) * 1500.0;
            // 3 bodies for every 4 units on top of the hull: about 1.75 bodies per unit.
            let parts = if u % 4 == 3 { 1 } else { 2 };
            for _ in 0..parts {
                bodies.push(Body {
                    center: Vec3::new(x, 5.0 + unit() * 20.0, z),
                    radius: 20.0 + unit() * 60.0,
                    phase: unit() * std::f32::consts::TAU,
                    side,
                });
            }
        }
        Self { bodies, time_s: 0.0 }
    }

    fn angle(&self, key: u32) -> f32 {
        self.bodies
            .get(key as usize)
            .map_or(0.0, |b| b.phase + self.time_s * 0.4)
    }

    fn position(&self, key: u32) -> Vec3 {
        let Some(b) = self.bodies.get(key as usize) else {
            return Vec3::ZERO;
        };
        let a = self.angle(key);
        b.center + Vec3::new(a.cos(), 0.0, a.sin()) * b.radius
    }
}

impl ExternalSource<u32> for Army {
    fn priority(&self, _key: u32, _client: PeerId, distance: Option<f32>) -> f32 {
        // Nearer bodies matter more; the budget decides who waits.
        distance.map_or(1.0, |d| 1.0 + 1000.0 / (d + 50.0))
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let a = self.angle(key);
        let side = self.bodies.get(key as usize).map_or(0, |b| b.side);
        out.push(FieldValue::Vec3(self.position(key)));
        out.push(FieldValue::Quat(Quat::from_rotation_y(-a)));
        out.push(FieldValue::Vec3(Vec3::new(-a.sin(), 0.0, a.cos()) * 12.0));
        out.push(FieldValue::U8(side));
    }
}

fn schema() -> Result<SnapshotSchema, String> {
    SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-4096.0),
                max: Vec3::splat(4096.0),
                bits: 21,
            },
        ),
        FieldDef::new("rot", FieldKind::QuatSmallestThree { bits: 10 }),
        FieldDef::new(
            "vel",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-64.0),
                max: Vec3::splat(64.0),
                bits: 12,
            },
        ),
        FieldDef::new("side", FieldKind::U8),
    ])
    .map_err(|e| format!("schema: {e}"))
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
    let units = arg(0, 200)? as u32;
    let rate = arg(1, 125_000)? as u32;
    let parallel = match args.get(2).map(String::as_str) {
        None | Some("parallel") => true,
        Some("serial") => false,
        Some(other) => return Err(format!("mode must be serial or parallel, not {other}")),
    };
    let workers = arg(3, 8)? as usize;
    let sends = arg(4, 200)? as u32;
    let warm = 20u32;

    let pools = init(TaskPoolOptions {
        compute_threads: Some(workers.max(1)),
        ..Default::default()
    });
    let config = ExternalConfig {
        tick_hz: TICK_HZ,
        send_every_ticks: SEND_EVERY,
        rate,
        max_packet_bytes: 16_384,
        cell_m: 200.0,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::World,
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    };
    let schema = schema()?;
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema.clone(), config).map_err(|e| format!("replication: {e}"))?;
    rep.set_send_workers(workers);
    let mut army = Army::new(units);
    let bodies = army.bodies.len() as u32;
    let mut clients = Vec::new();
    for c in 0..RECIPIENTS {
        let peer = PeerId(c + 1);
        rep.add_client(peer).map_err(|e| format!("client: {e}"))?;
        // Each side's recipients look from their own half of the field.
        let side = if c % 2 == 0 { -1.0 } else { 1.0 };
        let vp = Vec3::new(side * 1000.0, 50.0, -1200.0 + 200.0 * (c / 2) as f32);
        rep.set_viewpoints(peer, &[vp])
            .map_err(|e| format!("viewpoint: {e}"))?;
        clients.push((
            peer,
            ExternalInterpolator::<u32>::new(schema.clone(), InterpolatorConfig::default()),
        ));
    }

    let mut total_ms = Vec::new();
    let mut records_ms = Vec::new();
    let mut delta_ms = Vec::new();
    let mut job_ms = Vec::new();
    let mut publish_ms = Vec::new();
    let mut allocs = Vec::new();
    let mut bytes = 0u64;
    let mut packets = Vec::new();
    let mut tick = 0u32;
    let mut sent = 0u32;
    while sent < warm + sends {
        tick += 1;
        army.time_s = tick as f32 / TICK_HZ as f32;
        for key in 0..bodies {
            rep.upsert(key, army.position(key), 0)
                .map_err(|e| format!("upsert: {e}"))?;
        }
        if !tick.is_multiple_of(SEND_EVERY) {
            continue;
        }
        packets.clear();
        let allocs_before = ALLOCS.load(Ordering::Relaxed);
        let start = Instant::now();
        if parallel {
            rep.send_tick_parallel(NetTick(tick), &army, &mut packets)
        } else {
            rep.send_tick(NetTick(tick), &army, &mut packets)
        }
        .map_err(|e| format!("send: {e}"))?;
        let elapsed = start.elapsed().as_secs_f64() * 1e3;
        let allocated = ALLOCS.load(Ordering::Relaxed) - allocs_before;
        sent += 1;
        if sent > warm {
            total_ms.push(elapsed);
            allocs.push(allocated as f64);
            bytes += packets.iter().map(|p| p.bytes.len() as u64).sum::<u64>();
            if parallel {
                let t = rep.last_send_timings();
                records_ms.push(t.records_ns as f64 / 1e6);
                delta_ms.push(t.delta_ns as f64 / 1e6);
                job_ms.push(t.job_ns as f64 / 1e6);
                publish_ms.push(t.publish_ns as f64 / 1e6);
            }
        }
        // Every recipient receives and acknowledges at once (client work, not timed).
        for packet in packets.drain(..) {
            let Some((peer, interp)) = clients.iter_mut().find(|c| c.0 == packet.peer) else {
                return Err("a packet for an unknown recipient".into());
            };
            interp
                .receive(&packet.bytes)
                .map_err(|e| format!("receive: {e}"))?;
            if let Some(ack) = interp.ack() {
                rep.ack(*peer, ack).map_err(|e| format!("ack: {e}"))?;
            }
        }
    }
    let total = median(&mut total_ms);
    println!(
        "send units={units} bodies={bodies} recipients={RECIPIENTS} rate={rate} mode={} workers={workers} pool={} \
         sends={sends} total_ms={total:.3} per_tick_ms={:.3} records_ms={:.3} delta_ms={:.3} job_sum_ms={:.3} \
         publish_ms={:.3} bytes_per_recipient={:.0} allocs_per_send={:.0}",
        if parallel { "parallel" } else { "serial" },
        pools.compute,
        total / f64::from(SEND_EVERY),
        median(&mut records_ms),
        median(&mut delta_ms),
        median(&mut job_ms),
        median(&mut publish_ms),
        bytes as f64 / f64::from(sends) / f64::from(RECIPIENTS),
        median(&mut allocs),
    );
    Ok(())
}
