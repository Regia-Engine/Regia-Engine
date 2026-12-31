// SPDX-License-Identifier: MPL-2.0
//! A warm prediction step (ADR-14720) allocates nothing beyond what `World::step` itself allocates:
//! the checkpoint ring, the history and the command store reuse their buffers once the window has
//! filled.
//!
//! Its own binary: a counting global allocator (the test-code exemption in the unsafe policy).
//! Allocations are counted per thread, so other tests in the process do not disturb the count.

#![allow(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_phys_core::predict::{PredictionSettings, Predictor};
use regia_phys_core::{BodyDef, BodyType, Shape, ShapeDef, StateHash, Vec3, World, WorldDef};

struct Counting;

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: forwards to the system allocator; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations() -> usize {
    ALLOCATIONS.with(Cell::get)
}

const DT: f32 = 1.0 / 60.0;

/// A ground plane and a loose grid of spheres and boxes dropped onto it, sleeping on.
fn scene() -> World {
    let mut world = World::new(WorldDef {
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    for k in 0..16usize {
        let x = ((k % 4) as f32 - 1.5) * 1.3;
        let z = ((k / 4) as f32 - 1.5) * 1.3;
        let y = 0.8 + (k % 3) as f32 * 1.4;
        let geom = if k % 2 == 0 {
            Shape::sphere(Vec3::ZERO, 0.45)
        } else {
            Shape::cuboid(0.4, 0.4, 0.4)
        };
        let mut shape = ShapeDef::new(geom);
        shape.density = 1000.0;
        world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(x, y, z), shape))
            .unwrap();
    }
    world
}

#[test]
fn warm_step_allocates_no_more_than_world_step() {
    let mut plain = scene();
    let mut world = scene();
    let mut predictor = Predictor::new(PredictionSettings {
        dt: DT,
        ..PredictionSettings::default()
    })
    .unwrap();
    predictor.track_all(&world);

    // Warm up: fill the checkpoint ring and the history, growing every buffer.
    for tick in 0..120u64 {
        plain.step(DT);
        predictor.step(&mut world, tick, &[]).unwrap();
    }
    for tick in 120..200u64 {
        let a0 = allocations();
        plain.step(DT);
        let plain_allocations = allocations() - a0;
        let b0 = allocations();
        predictor.step(&mut world, tick, &[]).unwrap();
        let predicted_allocations = allocations() - b0;
        assert!(
            predicted_allocations <= plain_allocations,
            "tick {tick}: the driver allocated {predicted_allocations} times, World::step {plain_allocations}"
        );
    }
    assert_eq!(world.state_hash(), plain.state_hash());
}
