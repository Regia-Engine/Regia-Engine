// SPDX-License-Identifier: MPL-2.0
//! ADR-16267: what a client allocates to receive and apply a spawn burst on the acknowledged state
//! channel: a thousand new copies in one server tick, each a transform and one small component of
//! five distinct values, after a removal burst of as many. Its own test binary: it installs a
//! counting global allocator and holds a single test, so no other test allocates while it
//! measures. Counts, not time.
//!
//! The spawn burst after the removal burst reuses the removed copies' version deques and component
//! lists, and the spawn records whose entries carry the same bits share one decoded list and its
//! values, so the burst allocates less than once per copy (growth of the entity map, the ECS table
//! and the per-frame buffers). When every copy decoded and stored its own entries and took a new
//! version deque, it allocated more than twice per copy.

// A counting global allocator is an `unsafe impl` by definition (ADR-8031, as
// `state_send_alloc.rs` does).
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::replication::{ConnWire, ServerReplication, register_replicated};
use regia_net::runtime::{NetEntities, NetNode, net_apply, net_receive, net_send, server_add_peer};
use regia_net::*;
use regia_scene::transform::Transform;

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
        // SAFETY: `ptr` came from `System` with this layout.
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

/// A spawned item's replicated state.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct ItemNet {
    value: u32,
}

/// Copies per burst.
const BURST: usize = 1000;
/// Ticks to let a burst arrive and be acknowledged.
const SETTLE: u32 = 40;

fn setup(world: &mut World, mode: NetMode, peer: PeerId) {
    world.insert_resource(mode);
    world.insert_resource(LocalPeer(Some(peer)));
    let mut settings = NetSettings::default();
    settings.replication.send_every_ticks = 1;
    settings.replication.client_rate_bytes = 1 << 26;
    settings.replication.spawns_per_send = 4096;
    world.insert_resource(settings);
    register_replicated::<ItemNet>(world, ReplicateOptions::default());
    regia_net::runtime::ensure_resources(world);
}

fn spawn_burst(server: &mut World, round: usize) -> Vec<Entity> {
    (0..BURST)
        .map(|i| {
            let p = Vec3::new((i % 40) as f32, round as f32, (i / 40) as f32);
            server
                .spawn((
                    Replicated::default(),
                    Transform::from_translation(p),
                    ItemNet {
                        value: 1 + (i % 5) as u32,
                    },
                ))
                .id()
        })
        .collect()
}

/// Runs `ticks` server and client ticks; returns the client's receive + apply allocations summed.
fn run(server: &mut World, client: &mut World, ticks: u32) -> u64 {
    let peer = PeerId(1);
    let mut spent = 0;
    for _ in 0..ticks {
        net_receive(server);
        net_apply(server);
        net_send(server);
        let down = std::mem::take(&mut server.resource_mut::<NetNode>().outbox);
        for mut d in down {
            d.peer = PeerId::SERVER;
            client.resource_mut::<NetNode>().inbox.push(d);
        }
        let before = ALLOCS.load(Ordering::Relaxed);
        net_receive(client);
        net_apply(client);
        spent += ALLOCS.load(Ordering::Relaxed) - before;
        net_send(client);
        let up = std::mem::take(&mut client.resource_mut::<NetNode>().outbox);
        for mut d in up {
            d.peer = peer;
            server.resource_mut::<NetNode>().inbox.push(d);
        }
    }
    spent
}

#[test]
fn a_spawn_burst_after_a_removal_burst_allocates_a_few_times_per_copy() {
    let peer = PeerId(1);
    let mut server = World::new();
    setup(&mut server, NetMode::DedicatedServer, PeerId::SERVER);
    server_add_peer(&mut server, peer);
    server
        .resource_mut::<ServerReplication>()
        .set_wire(peer, ConnWire::Acked);
    let mut client = World::new();
    setup(&mut client, NetMode::Client, peer);
    run(&mut server, &mut client, 10);
    let first = spawn_burst(&mut server, 0);
    let cold = run(&mut server, &mut client, SETTLE);
    assert_eq!(
        client.resource::<NetEntities>().len(),
        BURST,
        "the first burst arrived"
    );
    let steady = run(&mut server, &mut client, SETTLE);
    for e in first {
        server.despawn(e);
    }
    let removal = run(&mut server, &mut client, SETTLE);
    assert_eq!(
        client.resource::<NetEntities>().len(),
        0,
        "the removal burst arrived"
    );
    spawn_burst(&mut server, 1);
    let warm = run(&mut server, &mut client, SETTLE);
    assert_eq!(
        client.resource::<NetEntities>().len(),
        BURST,
        "the second burst arrived"
    );
    let per_copy = warm as f64 / BURST as f64;
    eprintln!(
        "client allocations: first burst {cold}, idle {steady}, removal burst {removal}, \
         spawn burst after removal {warm} ({per_copy:.2} per copy)"
    );
    assert!(
        per_copy <= 1.0,
        "{warm} allocations to apply a spawn burst of {BURST} copies after a removal burst"
    );
}
