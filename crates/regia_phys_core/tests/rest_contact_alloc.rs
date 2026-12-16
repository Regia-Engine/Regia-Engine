// SPDX-License-Identifier: MPL-2.0
//! Steady-state per-step allocation checks for resting contacts and jointed resting stacks.
//!
//! After warm-up, stepping a resting rigid-body stack or a jointed resting stack (including boxed
//! `SwingTwist` and `SixDof` joint variants) must perform zero heap allocations on the stepping
//! thread. `Mode::Strict` always uses scalar lanes and ignores `ExecConfig::wide_solver`.
//! `Mode::Fast` with `wide_solver` uses the wide solver. `Mode::Fast` with `wide_solver: false`
//! uses the scalar reference solver. Each run keeps `worker_count` at 1, so the step stays on
//! this thread and the thread-local counter sees every allocation.
//!
//! This test target opts out of the crate's `unsafe_code` deny for its counting allocator
//! (`docs/04-conventions.md` § 5).

#![allow(clippy::unwrap_used, clippy::expect_used, unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_phys_core::joint::{SixDofJointDef, SwingTwistJointDef, WeldJointDef};
use regia_phys_core::{
    BodyDef, BodyType, ExecConfig, Mode, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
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
const WARMUP_STEPS: usize = 60;
const MEASURED_STEPS: usize = 300;

fn build_resting_stack(mode: Mode, wide_solver: bool) -> World {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        wide_solver,
        worker_count: 1,
        ..ExecConfig::default()
    });
    let mut floor = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
    floor.material.friction = 0.6;
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, floor))
        .unwrap();
    for k in 0..20 {
        let mut box_shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
        box_shape.density = 1000.0;
        box_shape.material.friction = 0.6;
        world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, 0.5 + k as f32, 0.0),
                box_shape,
            ))
            .unwrap();
    }
    world
}

fn build_jointed_resting_stack(mode: Mode, wide_solver: bool) -> World {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        wide_solver,
        worker_count: 1,
        ..ExecConfig::default()
    });
    let mut floor = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
    floor.material.friction = 0.6;
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, floor))
        .unwrap();

    let mut ids = Vec::with_capacity(6);
    for k in 0..6 {
        let mut box_shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
        box_shape.density = 1000.0;
        box_shape.material.friction = 0.6;
        ids.push(
            world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(0.0, 0.5 + k as f32, 0.0),
                    box_shape,
                ))
                .unwrap(),
        );
    }

    let mut weld = WeldJointDef::default();
    weld.base.local_frame_a.p = Vec3::new(0.0, 0.5, 0.0);
    weld.base.local_frame_b.p = Vec3::new(0.0, -0.5, 0.0);
    world.create_weld_joint(ids[0], ids[1], &weld).unwrap();

    let mut swing_twist = SwingTwistJointDef::default();
    swing_twist.base.local_frame_a.p = Vec3::new(0.0, 0.5, 0.0);
    swing_twist.base.local_frame_b.p = Vec3::new(0.0, -0.5, 0.0);
    world
        .create_swing_twist_joint(ids[2], ids[3], &swing_twist)
        .unwrap();

    let mut six_dof = SixDofJointDef::default();
    six_dof.base.local_frame_a.p = Vec3::new(0.0, 0.5, 0.0);
    six_dof.base.local_frame_b.p = Vec3::new(0.0, -0.5, 0.0);
    world.create_six_dof_joint(ids[4], ids[5], &six_dof).unwrap();

    world
}

fn measure_steady_state(mut world: World) -> (u64, u64) {
    for _ in 0..WARMUP_STEPS {
        world.step(DT);
    }
    let before = allocs();
    for _ in 0..MEASURED_STEPS {
        world.step(DT);
    }
    let measured = allocs() - before;
    (measured, world.state_hash())
}

fn assert_steady(label: &str, strict: (u64, u64), fast_wide: (u64, u64), fast_reference: (u64, u64)) {
    let (strict_allocs, strict_hash) = strict;
    let (fast_wide_allocs, fast_wide_hash) = fast_wide;
    let (fast_reference_allocs, fast_reference_hash) = fast_reference;
    println!(
        "{label} ({MEASURED_STEPS} steady steps): strict={strict_allocs} fast_wide={fast_wide_allocs} fast_reference={fast_reference_allocs} hash={strict_hash:#018x}"
    );
    assert_eq!(
        strict_hash, fast_wide_hash,
        "{label}: Fast wide hash differs from Strict"
    );
    assert_eq!(
        strict_hash, fast_reference_hash,
        "{label}: Fast reference-solver hash differs from Strict"
    );
    assert_eq!(strict_allocs, 0, "{label}: Strict allocated {strict_allocs}");
    assert_eq!(
        fast_wide_allocs, 0,
        "{label}: Fast wide allocated {fast_wide_allocs}"
    );
    assert_eq!(
        fast_reference_allocs, 0,
        "{label}: Fast reference solver allocated {fast_reference_allocs}"
    );
}

#[test]
fn resting_stack_steady_state_has_zero_per_step_allocations() {
    assert_steady(
        "resting stack",
        measure_steady_state(build_resting_stack(Mode::Strict, true)),
        measure_steady_state(build_resting_stack(Mode::Fast, true)),
        measure_steady_state(build_resting_stack(Mode::Fast, false)),
    );
}

#[test]
fn jointed_resting_stack_steady_state_has_zero_per_step_allocations() {
    assert_steady(
        "jointed resting stack",
        measure_steady_state(build_jointed_resting_stack(Mode::Strict, true)),
        measure_steady_state(build_jointed_resting_stack(Mode::Fast, true)),
        measure_steady_state(build_jointed_resting_stack(Mode::Fast, false)),
    );
}
