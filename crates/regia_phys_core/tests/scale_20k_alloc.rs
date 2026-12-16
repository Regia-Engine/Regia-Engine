// SPDX-License-Identifier: MPL-2.0
//! Steady-state per-step allocation checks for moving broadphase proxies and sliding bodies.
//!
//! After warm-up, updating moving proxies in [`BroadPhasePairs`] and stepping spaced sliding
//! bodies in [`World`] (whose fat AABBs repeatedly refit and trigger tree rebuilds without
//! adding or removing contacts) must perform zero heap allocations on the stepping thread.
//!
//! This test target opts out of the crate's `unsafe_code` deny for its counting allocator
//! (`docs/04-conventions.md` § 5).

#![allow(clippy::unwrap_used, clippy::expect_used, unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_phys_core::linalg::Aabb;
use regia_phys_core::pairs::{BroadPhasePairs, PairFilter, ProxyKind};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, ExecConfig, Mode, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
};

struct Counting;

thread_local! {
    // `const`-initialized with no destructor so the allocator can increment it safely at any time.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "the pthread-backed TLS macro places this const initializer in a non-const helper"
        )
    )]
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

fn bump() {
    let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
}

fn allocs() -> u64 {
    ALLOCS.with(Cell::get)
}

// SAFETY: every method forwards to `System` with the caller's arguments unchanged; the counter is a
// thread-local `Cell` that never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract, passed through unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: as for `alloc`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` through this allocator with `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        // SAFETY: `ptr` came from `System` through this allocator with `layout`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const DT: f32 = 1.0 / 60.0;

fn box_aabb(center: Vec3, half: f32) -> Aabb {
    let e = Vec3::new(half, half, half);
    Aabb {
        lower: center - e,
        upper: center + e,
    }
}

#[test]
fn moving_broadphase_update_has_zero_steady_allocations() {
    let mut bp = BroadPhasePairs::new();
    // One large static floor plus a 6x6x4 grid of dynamic proxies; adjacent pairs in X overlap
    // slightly so both leaf-subtree and internal-subtree cross-pair walks run without changing
    // the active pair set during small oscillations.
    bp.create_proxy(
        0,
        Aabb {
            lower: Vec3::new(-100.0, -2.0, -100.0),
            upper: Vec3::new(100.0, 0.0, 100.0),
        },
        ProxyKind::Static,
        PairFilter::DEFAULT,
        0,
    )
    .unwrap();

    let mut base_centers = Vec::new();
    let mut id = 1u32;
    for iz in 0..4 {
        for iy in 0..6 {
            for ix in 0..6 {
                let c = Vec3::new(ix as f32 * 1.4, 0.6 + iy as f32 * 2.0, iz as f32 * 2.0);
                bp.create_proxy(id, box_aabb(c, 0.75), ProxyKind::Dynamic, PairFilter::DEFAULT, id)
                    .unwrap();
                base_centers.push((id, c));
                id += 1;
            }
        }
    }

    let mut begun = Vec::with_capacity(512);
    let mut ended = Vec::with_capacity(512);
    bp.update_pairs(&mut begun);
    bp.end_disjoint_pairs(&mut ended);

    // Warm up move/refit/cross-pair/rebuild scratch storage.
    for step in 0..8usize {
        let sign = if step.is_multiple_of(2) { 1.0 } else { -1.0 };
        for &(pid, c) in &base_centers {
            if (pid as usize + step).is_multiple_of(3) {
                let offset = Vec3::new(0.0, 0.02 * sign, 0.02 * sign);
                bp.move_proxy(pid, box_aabb(c + offset, 0.75)).unwrap();
            }
        }
        begun.clear();
        ended.clear();
        bp.update_pairs(&mut begun);
        bp.end_disjoint_pairs(&mut ended);
    }

    let before = allocs();
    for step in 0..32usize {
        let sign = if step.is_multiple_of(2) { 1.0 } else { -1.0 };
        for &(pid, c) in &base_centers {
            if (pid as usize + step).is_multiple_of(3) {
                let offset = Vec3::new(0.0, 0.02 * sign, 0.02 * sign);
                bp.move_proxy(pid, box_aabb(c + offset, 0.75)).unwrap();
            }
        }
        begun.clear();
        ended.clear();
        bp.update_pairs(&mut begun);
        bp.end_disjoint_pairs(&mut ended);
        assert!(begun.is_empty(), "unexpected new pair during oscillation");
        assert!(ended.is_empty(), "unexpected ended pair during oscillation");
    }
    let measured = allocs() - before;
    assert_eq!(
        measured, 0,
        "BroadPhasePairs moving updates allocated {measured} times in steady state"
    );
}

fn build_sliding_grid(mode: Mode) -> (World, Vec<BodyId>) {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        wide_solver: true,
        worker_count: 1,
        ..ExecConfig::default()
    });

    let mut floor = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
    floor.material.friction = 0.0;
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, floor))
        .unwrap();

    let mut ids = Vec::with_capacity(64);
    for iz in 0..8 {
        for ix in 0..8 {
            let mut box_shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            box_shape.density = 1000.0;
            box_shape.material.friction = 0.0;
            let mut def = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(ix as f32 * 4.0, 0.5, iz as f32 * 4.0),
                box_shape,
            );
            def.linear_velocity = Vec3::new(3.0, 0.0, 0.0);
            ids.push(world.create_body(&def).unwrap());
        }
    }
    (world, ids)
}

fn measure_sliding_world(mode: Mode) -> (u64, u64) {
    let (mut world, ids) = build_sliding_grid(mode);
    // Warm up contacts, fat-AABB enlargements, broadphase trees and solver scratch buffers.
    for step in 0..40usize {
        if step.is_multiple_of(10) {
            let vx = if (step / 10).is_multiple_of(2) { 3.0 } else { -3.0 };
            for &id in &ids {
                world.set_linear_velocity(id, Vec3::new(vx, 0.0, 0.0));
            }
        }
        world.step(DT);
    }

    let before = allocs();
    for step in 0..60usize {
        if step.is_multiple_of(10) {
            let vx = if (step / 10).is_multiple_of(2) { 3.0 } else { -3.0 };
            for &id in &ids {
                world.set_linear_velocity(id, Vec3::new(vx, 0.0, 0.0));
            }
        }
        world.step(DT);
    }
    let measured = allocs() - before;
    (measured, world.state_hash())
}

#[test]
fn sliding_boxes_steady_state_has_zero_per_step_allocations() {
    let (strict_allocs, strict_hash) = measure_sliding_world(Mode::Strict);
    let (fast_allocs, fast_hash) = measure_sliding_world(Mode::Fast);
    assert_eq!(strict_hash, fast_hash, "Fast hash differs from Strict");
    assert_eq!(
        strict_allocs, 0,
        "Strict sliding boxes allocated {strict_allocs} times in steady state"
    );
    assert_eq!(
        fast_allocs, 0,
        "Fast sliding boxes allocated {fast_allocs} times in steady state"
    );
}
