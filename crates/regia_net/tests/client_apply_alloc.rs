// SPDX-License-Identifier: MPL-2.0
//! ADR-16184: what a client allocates per tick to receive and apply state on the acknowledged state
//! channel, once its copies exist and every buffer is at its working size. Its own test binary: it
//! installs a counting global allocator and holds a single test, so no other test allocates while
//! it measures. Counts, not time.
//!
//! A server holds moving units (transform, velocity and a component that changes every tick) for
//! one client world on the state channel; frames go down and acknowledgements up with no delay. The
//! client's `net_receive` + `net_apply` + `net_interpolate` of a steady tick (no spawn, despawn or
//! rollback) allocate nothing: decode buffers, version rings, the per-component values and the
//! interpolation buffers are reused.

// A counting global allocator is an `unsafe impl` by definition (ADR-8031, as
// `state_send_alloc.rs` does).
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};

use glam::Vec3;
use regia_ecs::prelude::*;
use regia_net::interp::install_interpolation;
use regia_net::replication::{ConnWire, NetVelocity, ServerReplication, register_replicated};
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

/// A unit's replicated battle state; both fields change every tick.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct UnitNet {
    hp: u32,
    aim: f32,
}

/// Units the client holds; each moves every tick.
const UNITS: usize = 96;
/// Warm-up ticks: the spawns, then buffers and rings at their working size.
const WARM: u32 = 180;
/// Measured ticks.
const TICKS: u32 = 60;

fn setup(world: &mut World, mode: NetMode, peer: PeerId) {
    world.insert_resource(mode);
    world.insert_resource(LocalPeer(Some(peer)));
    let mut settings = NetSettings::default();
    settings.replication.send_every_ticks = 1;
    settings.replication.client_rate_bytes = 1 << 24;
    settings.replication.spawns_per_send = 4096;
    world.insert_resource(settings);
    register_replicated::<UnitNet>(world, ReplicateOptions::default());
    regia_net::runtime::ensure_resources(world);
}

fn unit_at(i: usize, t: u32) -> (Vec3, Vec3) {
    let a = t as f32 * 0.05 + i as f32;
    let post = Vec3::new((i % 12) as f32 * 4.0, 0.0, (i / 12) as f32 * 4.0);
    (
        post + Vec3::new(a.cos(), 0.0, a.sin()),
        Vec3::new(-a.sin(), 0.0, a.cos()) * 3.0,
    )
}

/// The client's allocations per measured tick (receive, apply and interpolate), and the copies it
/// holds at the end.
fn client_allocs_per_tick() -> (Vec<u64>, usize) {
    let peer = PeerId(1);
    let mut server = World::new();
    setup(&mut server, NetMode::DedicatedServer, PeerId::SERVER);
    server_add_peer(&mut server, peer);
    server
        .resource_mut::<ServerReplication>()
        .set_wire(peer, ConnWire::Acked);
    let ids: Vec<Entity> = (0..UNITS)
        .map(|i| {
            let (p, v) = unit_at(i, 0);
            server
                .spawn((
                    Replicated::default(),
                    Transform::from_translation(p),
                    NetVelocity(v),
                    UnitNet { hp: 100, aim: 0.0 },
                ))
                .id()
        })
        .collect();
    let mut client = World::new();
    setup(&mut client, NetMode::Client, peer);
    install_interpolation(&mut client, 60.0, 1.0);
    let mut counts = Vec::new();
    for t in 0..WARM + TICKS {
        for (i, e) in ids.iter().enumerate() {
            let (p, v) = unit_at(i, t);
            if let Some(mut tr) = server.get_mut::<Transform>(*e) {
                tr.translation = p;
            }
            if let Some(mut nv) = server.get_mut::<NetVelocity>(*e) {
                nv.0 = v;
            }
            if let Some(mut u) = server.get_mut::<UnitNet>(*e) {
                u.aim = t as f32 * 0.01 + i as f32;
                u.hp = 100 + t;
            }
        }
        net_receive(&mut server);
        net_apply(&mut server);
        net_send(&mut server);
        let down = std::mem::take(&mut server.resource_mut::<NetNode>().outbox);
        for mut d in down {
            d.peer = PeerId::SERVER;
            client.resource_mut::<NetNode>().inbox.push(d);
        }
        let before = ALLOCS.load(Ordering::Relaxed);
        net_receive(&mut client);
        net_apply(&mut client);
        net_interpolate(&mut client, f64::from(t) * 1000.0 / 60.0);
        let spent = ALLOCS.load(Ordering::Relaxed) - before;
        if t >= WARM {
            counts.push(spent);
        }
        net_send(&mut client);
        let up = std::mem::take(&mut client.resource_mut::<NetNode>().outbox);
        for mut d in up {
            d.peer = peer;
            server.resource_mut::<NetNode>().inbox.push(d);
        }
    }
    (counts, client.resource::<NetEntities>().len())
}

#[test]
fn a_steady_state_tick_allocates_nothing_on_the_client_apply_path() {
    let (counts, copies) = client_allocs_per_tick();
    assert_eq!(copies, UNITS, "the client holds every unit");
    let total: u64 = counts.iter().sum();
    eprintln!("client receive + apply + interpolate allocations per tick: {counts:?}");
    assert_eq!(
        total, 0,
        "{total} allocations over {TICKS} steady ticks on the client apply path (per tick: {counts:?})"
    );
}
