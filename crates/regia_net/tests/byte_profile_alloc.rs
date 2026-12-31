// SPDX-License-Identifier: MPL-2.0
//! The bandwidth profiler allocates nothing per tick after warm-up (ADR-3258): two identical
//! sessions, one profiled, make the same number of heap allocations tick for tick once the
//! profiled connection's rings exist. Only the calling thread counts (with one connection the
//! gather runs on it), so a runtime worker's allocation is not mistaken for the profiler's. One
//! test in this binary. The counting global allocator is the pattern of
//! `regia_framework/tests/feedback_cost.rs` (ADR-1672 names it).

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_ecs::prelude::*;
use regia_net::bits::{BitReader, BitWriter, DecodeError};
use regia_net::codec::CodecContext;
use regia_net::replication::byte_profile::{NetByteProfile, set_byte_profile};
use regia_net::replication::register_replicated;
use regia_net::settings::StateChannel;
use regia_net::testing::LoopbackHub;
use regia_net::*;

struct Counting;

thread_local! {
    /// Count this thread's allocations.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    /// This thread's allocations while counting.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

fn note_alloc() {
    // `try_with`: a thread being torn down has no counters, and must still allocate.
    let _ = COUNTING.try_with(|on| {
        if on.get() {
            let _ = ALLOCS.try_with(|n| n.set(n.get() + 1));
        }
    });
}

// SAFETY: forwards every call to the system allocator unchanged; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_alloc();
        // SAFETY: the caller's layout contract passes through.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System.alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_alloc();
        // SAFETY: as above.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[derive(Component, Clone, Debug, PartialEq, Default)]
struct Fixed(u32);

impl ReplicateCodec for Fixed {
    fn encode(&self, w: &mut BitWriter, _cx: &CodecContext) {
        w.write_bits(u64::from(self.0), 32);
    }
    fn decode(r: &mut BitReader, _cx: &CodecContext) -> Result<Self, DecodeError> {
        Ok(Self(r.read_bits(32)? as u32))
    }
    fn wire_eq(&self, other: &Self, _cx: &CodecContext) -> bool {
        self == other
    }
}

fn setup_stream(world: &mut World) {
    register_replicated::<Fixed>(world, ReplicateOptions::default());
    world.resource_mut::<NetSettings>().replication.state_channel = StateChannel::Reliable;
    if world.resource::<NetMode>().is_server() {
        install_net_interest(world);
        let mut ps = world.resource_mut::<NetProfiles>();
        ps.insert(
            "everywhere",
            NetProfile {
                relevance: RelevanceShape::World,
                linger_ticks: 0,
                ..NetProfile::default()
            },
        )
        .expect("valid test profile");
        ps.set_default("everywhere");
    }
}

fn setup_acked(world: &mut World) {
    register_replicated::<Fixed>(world, ReplicateOptions::default());
    world.resource_mut::<NetSettings>().replication.state_channel = StateChannel::Unreliable;
}

/// Allocations per tick over `ticks` steady ticks after `warm` ticks.
fn per_tick_allocs(setup: fn(&mut World), profile: bool, warm: u32, ticks: u32) -> Vec<u64> {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 11, setup);
    let ents: Vec<Entity> = (0..40u32)
        .map(|i| {
            hub.server
                .world
                .spawn((
                    Replicated {
                        transform: TransformReplication::None,
                        ..Replicated::default()
                    },
                    Fixed(i),
                ))
                .id()
        })
        .collect();
    hub.add_client();
    if profile {
        set_byte_profile(&mut hub.server.world, true);
    }
    // A rate the steady state cannot fit: starvation is recorded every tick too.
    hub.server
        .world
        .resource_mut::<NetSettings>()
        .replication
        .client_rate_bytes = 4096;
    let mut out = Vec::new();
    for t in 0..warm + ticks {
        for (i, e) in ents.iter().enumerate() {
            if (t as usize + i).is_multiple_of(2)
                && let Some(mut f) = hub.server.world.get_mut::<Fixed>(*e)
            {
                f.0 = f.0.wrapping_add(1);
            }
        }
        let before = ALLOCS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        hub.step();
        COUNTING.with(|c| c.set(false));
        if t >= warm {
            out.push(ALLOCS.with(Cell::get) - before);
        }
    }
    if profile {
        let p = hub.server.world.resource::<NetByteProfile>();
        let peer = hub.clients[0].peer;
        let c = p.conn(peer).expect("profiled");
        assert!(c.ticks_profiled >= u64::from(warm + ticks) - 1);
        assert!(c.summary(p.window_ticks()).entity_bits > 0);
    }
    out
}

#[test]
fn profiling_adds_no_allocation_per_tick_after_warm_up() {
    for setup in [setup_stream as fn(&mut World), setup_acked] {
        let off = per_tick_allocs(setup, false, 40, 60);
        let on = per_tick_allocs(setup, true, 40, 60);
        let first = on.iter().zip(&off).position(|(a, b)| a != b);
        assert_eq!(
            on, off,
            "allocations per tick, profiler on vs off (first difference at {first:?})"
        );
    }
}
