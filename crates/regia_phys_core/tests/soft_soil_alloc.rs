// SPDX-License-Identifier: MPL-2.0
//! A soft-soil step (ADR-16973) over ground it has already touched allocates nothing: the tiles
//! exist and every scratch list has reached its size.

#![allow(clippy::unwrap_used, clippy::expect_used, unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_phys_core::soft_soil::{
    FlatSurface, Footprint, FootprintResult, SoilGrid, SoilGridConfig, SoilParams,
};
use regia_phys_core::{PinnedLibm, Vec3};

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

const DT: f32 = 1.0 / 120.0;

/// Four wheels of a car that drives out along +X and back, 3 cm into the soil, with some slip.
fn wheels(step: u32, list: &mut [Footprint; 4]) {
    let phase = step % 240;
    let (travel, speed) = if phase < 120 {
        (phase as f32 * DT * 2.0, 2.0)
    } else {
        ((240 - phase) as f32 * DT * 2.0, -2.0)
    };
    for (n, (x, z)) in [(1.3_f32, 0.8_f32), (1.3, -0.8), (-1.3, 0.8), (-1.3, -0.8)]
        .into_iter()
        .enumerate()
    {
        list[n] = Footprint::wheel(n as u64, Vec3::new(x + travel, 0.37, z), Vec3::Z, 0.4, 0.15)
            .with_velocity(Vec3::new(speed, 0.0, 0.0), Vec3::new(0.0, 0.0, -speed / 0.32));
    }
}

#[test]
fn soil_step_does_not_allocate() {
    let mut grid = SoilGrid::new(SoilGridConfig {
        cell_size: 0.04,
        ..SoilGridConfig::new(SoilParams::WET_SAND)
    })
    .unwrap();
    let mut out: Vec<FootprintResult> = Vec::new();
    let mut list = [Footprint::wheel(0, Vec3::ZERO, Vec3::Z, 0.4, 0.15); 4];
    // Warm-up: two laps out and back build every tile the path needs and size the scratch lists.
    for step in 0..480 {
        wheels(step, &mut list);
        grid.step(&PinnedLibm, &FlatSurface(0.0), DT, &list, &mut out)
            .unwrap();
    }
    let mut contact_cells = 0_u64;
    let before = allocs();
    for step in 480..960 {
        wheels(step, &mut list);
        let report = grid
            .step(&PinnedLibm, &FlatSurface(0.0), DT, &list, &mut out)
            .unwrap();
        contact_cells += u64::from(report.contact_cells);
    }
    let counted = allocs() - before;
    assert!(
        contact_cells > 10_000,
        "the measured laps touched only {contact_cells} cells"
    );
    assert_eq!(counted, 0, "{counted} allocations in 480 warm steps");
}
