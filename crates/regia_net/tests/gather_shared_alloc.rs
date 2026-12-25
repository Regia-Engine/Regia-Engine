// SPDX-License-Identifier: MPL-2.0
//! ADR-16155: the staged gather without the relevance pipeline (walks, the shared stage, the
//! commits) allocates no more per send tick late in a run than early, and holds no more memory,
//! in one chunk (the default) and split over four workers.
//! The shared stage keeps per-connection version handles and the handles the commits let go of
//! until its next run; this test fails if either outlives its gather.
//! Its own test binary: it installs a counting global allocator (every thread, so the gather's
//! workers count too) and holds a single test, so no other test allocates while it measures.
//! Counts and bytes, not time.

// A counting global allocator is an `unsafe impl` by definition (ADR-8031, as
// `state_send_alloc.rs` does); the shared one in `regia_test_utils` would pull the engine into
// this crate's dev graph.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::replication::{ConnWire, ServerReplication, register_replicated};
use regia_net::runtime::{NetNode, net_apply, net_receive, net_send, server_add_peer};
use regia_net::*;
use regia_scene::transform::Transform;

struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicI64 = AtomicI64::new(0);

// SAFETY: forwards every call to the system allocator unchanged; the counters are atomics.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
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
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        LIVE.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        // SAFETY: the caller's contract for `realloc` is passed through.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Hp {
    hp: u32,
}

/// Entities every connection holds; each moves every tick, and a third change `Hp` too.
const ENTITIES: u32 = 64;
/// Connections: enough for several chunks on the workers.
const CONNS: u32 = 16;
/// Ticks in each measured window.
const WINDOW: u32 = 60;

#[test]
fn the_staged_gather_allocates_no_more_late_than_early() {
    for workers in [0, 4] {
        regia_net::testing::set_gather_workers(workers);
        measure(workers);
    }
    regia_net::testing::set_gather_workers(0);
}

/// Runs a fresh world through a warm-up and two windows with the gather split for `workers`.
fn measure(workers: usize) {
    let mut world = World::new();
    world.insert_resource(NetMode::DedicatedServer);
    world.insert_resource(LocalPeer(Some(PeerId::SERVER)));
    register_replicated::<Hp>(&mut world, ReplicateOptions::default());
    regia_net::runtime::ensure_resources(&mut world);
    let mut settings = NetSettings::default();
    // Room for every record of every tick: the count is the gather's, not the budget's.
    settings.replication.client_rate_bytes = 1 << 22;
    world.insert_resource(settings.clone());
    let ids: Vec<Entity> = (0..ENTITIES)
        .map(|i| {
            world
                .spawn((
                    Replicated::default(),
                    Transform {
                        translation: Vec3::new(i as f32, 0.0, 0.0),
                        ..Transform::default()
                    },
                    Hp { hp: i },
                ))
                .id()
        })
        .collect();
    let peers: Vec<PeerId> = (1..=CONNS).map(PeerId).collect();
    for peer in &peers {
        server_add_peer(&mut world, *peer);
        world
            .resource_mut::<ServerReplication>()
            .set_wire(*peer, ConnWire::Acked);
    }
    let every = settings.replication.send_every_ticks.max(1);
    let step = |world: &mut World, t: u32| -> bool {
        for (i, e) in ids.iter().enumerate() {
            if let Some(mut tr) = world.get_mut::<Transform>(*e) {
                tr.translation.z = (t as f32) * 0.25 + i as f32 * 0.01;
            }
            if i % 3 == 0
                && let Some(mut hp) = world.get_mut::<Hp>(*e)
            {
                hp.hp = t;
            }
        }
        let sends = u64::from(world.resource::<NetNode>().tick.0).is_multiple_of(u64::from(every));
        net_receive(world);
        net_apply(world);
        net_send(world);
        world.resource_mut::<NetNode>().outbox.clear();
        // Every state frame arrives and is acknowledged before the next send tick.
        let mut rep = world.resource_mut::<ServerReplication>();
        for p in &peers {
            rep.ack_all_state(*p);
        }
        sends
    };
    // Warm-up: spawns, buffers at their working size.
    for t in 0..WINDOW {
        step(&mut world, t);
    }
    let window = |world: &mut World, from: u32| {
        let (allocs, live) = (ALLOCS.load(Ordering::Relaxed), LIVE.load(Ordering::Relaxed));
        let mut sends = 0u32;
        for t in from..from + WINDOW {
            sends += u32::from(step(world, t));
        }
        (
            ALLOCS.load(Ordering::Relaxed) - allocs,
            LIVE.load(Ordering::Relaxed) - live,
            sends,
        )
    };
    let (early, early_live, early_sends) = window(&mut world, WINDOW);
    // A gap between the windows, so growth per tick adds up.
    for t in 2 * WINDOW..5 * WINDOW {
        step(&mut world, t);
    }
    let (late, late_live, late_sends) = window(&mut world, 5 * WINDOW);
    eprintln!(
        "workers {workers}: allocations early {early} ({early_sends} sends, live {early_live:+} \
         B), late {late} ({late_sends} sends, live {late_live:+} B)"
    );
    assert_eq!(early_sends, late_sends, "both windows hold the same send ticks");
    assert!(early_sends > 0, "the windows include send ticks");
    // The same moving world: the late window allocates what the early one did, give or take
    // a capacity doubling.
    assert!(
        late <= early + early / 50 + 16,
        "workers {workers}: the late window allocates more: early {early}, late {late}"
    );
    assert!(
        late_live <= LIVE_GROWTH_LIMIT,
        "workers {workers}: the late window holds {late_live} more bytes at its end than at its \
         start (limit {LIVE_GROWTH_LIMIT}; early window {early_live:+})"
    );
}

/// Bytes the late window may hold on to: one capacity doubling of a per-connection buffer, never
/// a version handle per connection and tick (64 entities x 16 connections x 20 send ticks of
/// retained versions is far above it).
const LIVE_GROWTH_LIMIT: i64 = 64 * 1024;
