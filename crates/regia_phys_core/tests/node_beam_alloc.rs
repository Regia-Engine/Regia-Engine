// SPDX-License-Identifier: MPL-2.0
//! Per-step allocation check for the node-beam frame: a steel frame crashes into the ground and a
//! wall, with beams flowing and breaking inside the measured steps, and the step must not touch
//! the heap. The same holds for a batch step on the calling thread, the digest, the rigid fit and
//! the rigid-body exchange.
//!
//! This test target opts out of the crate's `unsafe_code` deny for its counting allocator
//! (`docs/04-conventions.md` § 5).

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_phys_core::node_beam::{
    BeamMaterial, BoxFrameDef, ContactPlane, NodeBeamFrame, SolverConfig, StepInput, StiffRegion, step_frames,
};
use regia_phys_core::{Quaternion, SerialExecutor, Vec3};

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
/// Free-flight steps before the count starts.
const WARM_UP: usize = 4;
/// Counted steps: the frame reaches the ground and the wall, flows, breaks beams and settles.
const MEASURED: usize = 240;

fn crash_frame(speed: f32) -> NodeBeamFrame {
    let mut def = BoxFrameDef {
        bounds_min: Vec3::new(-0.9, -0.6, -2.2),
        bounds_max: Vec3::new(0.9, 0.6, 2.2),
        cells: [3, 2, 5],
        mass: 1200.0,
        material: BeamMaterial {
            // The crash mostly crushes the frame: tension beams stretch by a few tenths of a percent.
            // Steel this brittle breaks soon after it yields, so the crash also removes beams.
            break_strain: 0.002,
            ..BeamMaterial::STEEL_TUBE
        },
        engine_block: Some(StiffRegion {
            min: Vec3::new(-1.0, -0.7, 1.2),
            max: Vec3::new(1.0, 0.7, 2.3),
            stiffness_scale: 4.0,
            strength_scale: 4.0,
            mass: 200.0,
        }),
    }
    .build()
    .expect("box frame");
    let tilt = Quaternion::new(Vec3::new(0.05, 0.26, 0.1), 1.0).normalize();
    def.place(tilt, Vec3::new(0.0, 2.6, 0.0));
    def.set_motion(
        Vec3::new(2.0, -speed, 1.3 * speed),
        Vec3::new(0.5, 1.0, -0.3),
        Vec3::new(0.0, 2.6, 0.0),
    );
    NodeBeamFrame::new(&def, SolverConfig::default()).expect("frame")
}

#[test]
fn node_beam_step_does_not_allocate() {
    let planes = [
        ContactPlane {
            normal: Vec3::Y,
            offset: 0.0,
            friction: 0.7,
        },
        ContactPlane {
            normal: Vec3::new(0.0, 0.0, -1.0),
            offset: -4.0,
            friction: 0.4,
        },
    ];
    let input = StepInput {
        dt: DT,
        gravity: Vec3::new(0.0, -9.81, 0.0),
        planes: &planes,
    };
    let mut frame = crash_frame(13.0);
    let mut batch = [crash_frame(11.0), crash_frame(15.0)];
    for _ in 0..WARM_UP {
        frame.step(&input);
        step_frames(&mut batch, &input, &SerialExecutor);
    }
    assert!(frame.break_log().is_empty(), "the warm-up already broke beams");

    let mut digest = 0_u64;
    let before = allocs();
    for step in 0..MEASURED {
        frame
            .add_force(step % 72, Vec3::new(0.0, 50.0, 0.0))
            .expect("node");
        frame.step(&input);
        step_frames(&mut batch, &input, &SerialExecutor);
        digest ^= frame.digest();
        let fit = frame.rigid_fit();
        if step % 60 == 30 {
            frame.apply_rigid_impulse(Vec3::new(0.0, 300.0, 0.0), fit.center);
        }
    }
    let total = allocs() - before;

    assert_ne!(digest, 0);
    assert!(
        !frame.break_log().is_empty(),
        "no beam broke inside the measured steps"
    );
    assert!(
        (0..frame.beam_count()).any(|beam| frame.beam(beam).expect("beam").plastic_strain != 0.0),
        "no beam flowed inside the measured steps"
    );
    assert_eq!(total, 0, "{total} heap allocations in {MEASURED} node-beam steps");
}
