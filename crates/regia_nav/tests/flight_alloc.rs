// SPDX-License-Identifier: MPL-2.0
//! Zero steady-state allocation verification for volumetric flight crowd steering and time-sliced
//! query stepping (ADR-17305).

#![allow(unsafe_code)] // A `GlobalAlloc` impl is unsafe by definition (ADR-2704).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

use regia_core::math::Vec3;
use regia_nav::{
    FlightAgentParams, FlightCrowd, FlightCrowdConfig, FlightNavParams, FlightQueryConstraints,
    FlightTileCache,
};

static ALLOC_OPS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static COUNTING: Cell<bool> = const { Cell::new(false) };
}

struct CountAlloc;

fn count() {
    if COUNTING.with(Cell::get) {
        ALLOC_OPS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: forwards directly to the system allocator and increments a relaxed atomic counter.
unsafe impl GlobalAlloc for CountAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: delegates to System with identical layout contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: delegates to System with identical pointer/layout contract.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        // SAFETY: delegates to System with identical realloc contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountAlloc = CountAlloc;

fn push_box(tris: &mut Vec<[Vec3; 3]>, lo: Vec3, hi: Vec3) {
    let v = [
        Vec3::new(lo.x, lo.y, lo.z),
        Vec3::new(hi.x, lo.y, lo.z),
        Vec3::new(hi.x, hi.y, lo.z),
        Vec3::new(lo.x, hi.y, lo.z),
        Vec3::new(lo.x, lo.y, hi.z),
        Vec3::new(hi.x, lo.y, hi.z),
        Vec3::new(hi.x, hi.y, hi.z),
        Vec3::new(lo.x, hi.y, hi.z),
    ];
    let faces = [
        [0, 1, 2, 3],
        [5, 4, 7, 6],
        [4, 0, 3, 7],
        [1, 5, 6, 2],
        [4, 5, 1, 0],
        [3, 2, 6, 7],
    ];
    for f in faces {
        tris.push([v[f[0]], v[f[1]], v[f[2]]]);
        tris.push([v[f[0]], v[f[2]], v[f[3]]]);
    }
}

#[test]
fn flight_crowd_200_flyers_zero_steady_state_allocations() {
    let mut tris = Vec::new();
    push_box(&mut tris, Vec3::new(0.0, 0.0, 0.0), Vec3::new(128.0, 1.0, 128.0));
    push_box(&mut tris, Vec3::new(56.0, 1.0, 32.0), Vec3::new(72.0, 32.0, 96.0));
    let cache = FlightTileCache::build(
        FlightNavParams {
            voxel_size: 1.0,
            tile_voxels: 32,
            agent_radius: 0.5,
            bounds_min: Some(Vec3::ZERO),
            bounds_max: Some(Vec3::new(127.0, 63.0, 127.0)),
            ..Default::default()
        },
        &tris,
    )
    .expect("cache");

    let n = 200usize;
    let mut crowd = FlightCrowd::new(FlightCrowdConfig {
        max_agents: n,
        min_altitude: Some(2.0),
        max_altitude: Some(60.0),
        ..Default::default()
    })
    .expect("crowd");

    let constraints = FlightQueryConstraints {
        min_altitude: Some(2.0),
        max_altitude: Some(60.0),
        ..Default::default()
    };
    let params = FlightAgentParams::default();
    for k in 0..n {
        let row = (k / 10) as f32;
        let col = (k % 10) as f32;
        let side = k.is_multiple_of(2);
        let start = if side {
            Vec3::new(8.0 + col * 3.5, 6.0 + (k % 5) as f32 * 5.0, 12.0 + row * 5.0)
        } else {
            Vec3::new(120.0 - col * 3.5, 6.0 + (k % 5) as f32 * 5.0, 116.0 - row * 5.0)
        };
        let goal = if side {
            Vec3::new(
                118.0 - col * 2.5,
                10.0 + ((k + 2) % 5) as f32 * 5.0,
                114.0 - row * 4.5,
            )
        } else {
            Vec3::new(
                10.0 + col * 2.5,
                10.0 + ((k + 2) % 5) as f32 * 5.0,
                14.0 + row * 4.5,
            )
        };
        let id = crowd.add_agent(start, params).expect("add");
        crowd.set_target(&cache, id, goal, &constraints).expect("target");
    }

    // Warm-up steps so reusable buffers reach steady-state capacity.
    for _ in 0..5 {
        crowd.step(&cache);
    }

    // Confirm allocator hook actually counts real allocations.
    COUNTING.with(|c| c.set(true));
    let probe = vec![1u8; 64];
    COUNTING.with(|c| c.set(false));
    assert!(
        ALLOC_OPS.load(Ordering::Relaxed) > 0,
        "allocator counter must observe allocations"
    );
    drop(probe);

    // Measure 30 steady-state fixed steps for 200 active 3D flyers.
    ALLOC_OPS.store(0, Ordering::Relaxed);
    COUNTING.with(|c| c.set(true));
    for _ in 0..30 {
        crowd.step(&cache);
    }
    COUNTING.with(|c| c.set(false));
    let allocs = ALLOC_OPS.load(Ordering::Relaxed);
    assert!(
        crowd.stats().orca_solves > 0,
        "3D ORCA must run during measured steps"
    );
    assert_eq!(
        allocs, 0,
        "steady-state FlightCrowd::step allocated {allocs} times over 30 frames for {n} flyers"
    );
}
