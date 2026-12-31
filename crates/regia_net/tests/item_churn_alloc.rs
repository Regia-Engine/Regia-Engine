// SPDX-License-Identifier: MPL-2.0
//! Steady item churn does not grow the server's heap (ADR-16163): a loopback server with
//! acknowledged state-channel connections spawns [`PER_TICK`] small items and removes as many every
//! tick, so the live set stays the same size while net ids keep rising. After a warm-up the bytes
//! the heap holds must stop rising: a structure keyed by net ids that kept an entry per removed
//! item would grow by its entry size times [`PER_TICK`] every tick. Its own test binary: it installs
//! a counting global allocator (every thread, so the gather's workers count too) and holds a single
//! test, so no other test allocates while it measures. Bytes, not time.

// A counting global allocator is an `unsafe impl` by definition (ADR-8031, as
// `state_send_alloc.rs` does); the shared one in `regia_test_utils` would pull the engine into
// this crate's dev graph.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};

use regia_ecs::prelude::*;
use regia_net::bits::{BitReader, BitWriter, DecodeError};
use regia_net::codec::CodecContext;
use regia_net::replication::{ConnWire, ServerReplication, register_replicated};
use regia_net::runtime::{NetNode, net_apply, net_receive, net_send, server_add_peer};
use regia_net::*;

struct Counting;

/// Bytes the heap holds (allocated minus freed).
static LIVE: AtomicI64 = AtomicI64::new(0);

// SAFETY: forwards every call to the system allocator unchanged; the counter is an atomic.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as i64, Ordering::Relaxed);
        // SAFETY: the caller's contract for `alloc` is passed through.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        // SAFETY: `ptr` came from `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's contract for `realloc` is passed through.
        let out = unsafe { System.realloc(ptr, layout, new_size) };
        if !out.is_null() {
            LIVE.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        }
        out
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// A small item's replicated state.
#[derive(Component, Clone, Copy, Debug, PartialEq, Default)]
struct Val(u32);

impl ReplicateCodec for Val {
    fn encode(&self, w: &mut BitWriter, _cx: &CodecContext) {
        w.write_varint(u64::from(self.0));
    }
    fn decode(r: &mut BitReader, _cx: &CodecContext) -> Result<Self, DecodeError> {
        u32::try_from(r.read_varint()?)
            .map(Self)
            .map_err(|_| DecodeError::Invalid("val"))
    }
    fn wire_eq(&self, other: &Self, _cx: &CodecContext) -> bool {
        self == other
    }
}

/// Items spawned and removed every tick.
const PER_TICK: u32 = 50;
/// Ticks an item lives: the live set is `PER_TICK * LIFETIME` items.
const LIFETIME: usize = 20;
/// Acknowledged connections.
const CONNS: u32 = 4;
/// Ticks before the first window: every buffer at its working size.
const WARMUP: u32 = 400;
/// Ticks in each measured window.
const WINDOW: u32 = 400;
/// How far the second window's peak may sit above the first's: one doubling of a buffer that
/// was just short of its working size. A leak of 16 bytes per removed item is 320 KB here.
const SLACK_BYTES: i64 = 64 * 1024;

/// The peak live heap bytes of each window, after the warm-up.
fn churn_peaks() -> (i64, i64) {
    let mut world = World::new();
    world.insert_resource(NetMode::DedicatedServer);
    world.insert_resource(LocalPeer(Some(PeerId::SERVER)));
    register_replicated::<Val>(&mut world, ReplicateOptions::default());
    regia_net::runtime::ensure_resources(&mut world);
    let mut settings = NetSettings::default();
    // Room for every record of every tick: the measure is what the churn keeps, not the budget.
    settings.replication.client_rate_bytes = 1 << 22;
    world.insert_resource(settings);
    let peers: Vec<PeerId> = (1..=CONNS).map(PeerId).collect();
    for peer in &peers {
        server_add_peer(&mut world, *peer);
        let mut rep = world.resource_mut::<ServerReplication>();
        rep.set_wire(*peer, ConnWire::Acked);
        rep.set_removal_runs(*peer, true);
    }
    let mut live: VecDeque<Vec<Entity>> = VecDeque::with_capacity(LIFETIME + 1);
    let mut next_val = 0u32;
    let mut step = |world: &mut World| {
        let batch: Vec<Entity> = (0..PER_TICK)
            .map(|_| {
                next_val = next_val.wrapping_add(1);
                world
                    .spawn((
                        Replicated {
                            transform: TransformReplication::None,
                            ..Replicated::default()
                        },
                        Val(next_val),
                    ))
                    .id()
            })
            .collect();
        live.push_back(batch);
        if live.len() > LIFETIME
            && let Some(old) = live.pop_front()
        {
            for e in old {
                world.despawn(e);
            }
        }
        net_receive(world);
        net_apply(world);
        net_send(world);
        world.resource_mut::<NetNode>().outbox.clear();
        // Every state frame arrives and is acknowledged before the next send tick.
        let mut rep = world.resource_mut::<ServerReplication>();
        for p in &peers {
            rep.ack_all_state(*p);
        }
    };
    for _ in 0..WARMUP {
        step(&mut world);
    }
    let mut peaks = [i64::MIN; 2];
    for peak in &mut peaks {
        for _ in 0..WINDOW {
            step(&mut world);
            *peak = (*peak).max(LIVE.load(Ordering::Relaxed));
        }
    }
    (peaks[0], peaks[1])
}

#[test]
fn steady_item_churn_does_not_grow_the_heap() {
    let (first, second) = churn_peaks();
    let per_tick = (second - first) as f64 / f64::from(WINDOW);
    eprintln!(
        "live heap peak: first window {first} B, second window {second} B ({per_tick:.1} B per tick, \
         {PER_TICK} items in and out per tick, {CONNS} connections)"
    );
    assert!(
        second <= first + SLACK_BYTES,
        "the heap grew by {} B over {WINDOW} ticks of steady churn ({per_tick:.1} B per tick; \
         first window peak {first} B, second {second} B)",
        second - first
    );
}
