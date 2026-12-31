// SPDX-License-Identifier: MPL-2.0
//! Once an articulation is built, stepping it and asking it for its dynamics and kinematics take
//! nothing from the heap.

#![allow(clippy::unwrap_used, clippy::expect_used, unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_phys_core::articulation::{Articulation, ArticulationSet, IkOptions, JointKind, StepInput};
use regia_phys_core::{PinnedLibm, SerialExecutor, Vec3};

#[path = "support/rng.rs"]
mod rng;
#[path = "support/articulation_trees.rs"]
mod trees;

use rng::Rng;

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
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract for `layout`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract for these arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller passes a block this allocator returned with the same `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// A seeded tree of at least 8 links and 8 degrees of freedom with damping, friction, a motor and
/// limits on its axes, in a random state with joint forces and a wrench.
fn busy_tree(seed: u64) -> Articulation {
    let math = PinnedLibm;
    let mut rng = Rng::new(seed);
    let mut defs = loop {
        let defs = trees::random_tree(&mut rng, 14);
        let dofs: usize = defs.iter().map(|def| def.joint.kind.dof_count()).sum();
        if defs.len() >= 8 && dofs >= 8 {
            break defs;
        }
    };
    for def in &mut defs {
        let kind = def.joint.kind;
        let scalar = matches!(kind, JointKind::Revolute | JointKind::Prismatic);
        for axis in def.joint.axes.iter_mut().take(kind.dof_count()) {
            axis.damping = 0.1;
            axis.friction = 0.2;
            axis.enable_motor = true;
            axis.motor_speed = 0.5;
            axis.max_motor_force = 1.0;
            if scalar {
                axis.enable_limit = true;
                axis.lower = -0.5;
                axis.upper = 0.5;
            }
        }
    }
    let mut articulation = Articulation::new(&defs, &math).unwrap();
    trees::randomize_state(&mut rng, &mut articulation, 1.0, &math);
    for force in articulation.joint_forces_mut() {
        *force = 0.25;
    }
    articulation.set_link_wrench(0, Vec3::new(1.0, 2.0, 3.0), Vec3::new(0.1, 0.2, 0.3));
    articulation
}

#[test]
fn articulation_step_does_not_allocate() {
    let math = PinnedLibm;
    let gravity = Vec3::new(0.0, -9.81, 0.0);
    let input = StepInput::new(1.0 / 60.0, 4, gravity);
    let mut slow = StepInput::new(1.0 / 30.0, 2, gravity);
    slow.iterations = 8;

    let mut articulation = busy_tree(0xa110c);
    let dofs = articulation.dof_count();
    assert!(dofs >= 8, "the seeded tree only has {dofs} degrees of freedom");
    let last = articulation.link_count() - 1;
    let target = articulation.link_pose(last);
    let state = (
        articulation.positions().to_vec(),
        articulation.velocities().to_vec(),
    );
    let mut out = vec![0.0_f32; dofs];
    let wanted = vec![0.5_f32; dofs];
    let options = IkOptions {
        max_iterations: 20,
        damping: 0.1,
        ..IkOptions::default()
    };
    let mut set = ArticulationSet::new();
    set.push(busy_tree(0xa110d));
    set.push(busy_tree(0xa110e));

    // One warm-up step before the count.
    articulation.step(&input, &math);
    set.step(&input, &math, &SerialExecutor);

    let before = allocs();
    for step in 0..60 {
        articulation.step(if step % 2 == 0 { &input } else { &slow }, &math);
        if step == 20 {
            articulation.axis_mut(0).enable_motor = false;
            articulation.joint_forces_mut()[0] = -1.0;
            articulation.add_link_force_at_point(last, Vec3::X, Vec3::new(0.5, 0.0, 0.0));
        }
        if step == 40 {
            articulation.clear_link_wrenches();
        }
    }
    set.step(&input, &math, &SerialExecutor);
    articulation.forward_dynamics(gravity, &mut out).unwrap();
    articulation.inverse_dynamics(gravity, &wanted, &mut out).unwrap();
    let mass = articulation.mass_matrix().len();
    let energy = articulation.kinetic_energy() + articulation.potential_energy(gravity);
    let outcome = articulation.inverse_kinematics(last, target, &options, &math);
    articulation.set_positions(&state.0, &math).unwrap();
    articulation.set_velocities(&state.1).unwrap();
    let jacobian = articulation.link_jacobian(last).len();
    let after = allocs();

    assert_eq!(
        after - before,
        0,
        "stepping and querying allocated {} times",
        after - before
    );
    assert_eq!(mass, dofs * dofs);
    assert_eq!(jacobian, dofs);
    assert!(energy.is_finite());
    assert!(outcome.iterations <= 20);
}
