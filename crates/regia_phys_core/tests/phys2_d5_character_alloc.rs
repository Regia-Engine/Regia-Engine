// SPDX-License-Identifier: MPL-2.0
//! The capsule character step allocates nothing per tick once its scratch has grown (ADR-14777).
//!
//! 64 characters on one shared [`ConvexSet::scan_world`] course run 8 re-simulated ticks from a
//! restored start, under a counting global allocator: the count must not move. The wall time of
//! the 64 x 8 batch is printed (not asserted; the desktop bar is read from a release run). The
//! best of 64 rounds is printed: the first rounds run while the core is still clocking up.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use regia_phys_core::character::{
    CapsuleParams, CapsuleState, CapsuleStep, CharacterInput, CharacterStep, CharacterWorld,
};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::motion::mover_world::{ConvexPiece, ConvexSet, MoverBody, MoverRole};

struct Counting;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicU64 = AtomicU64::new(0);

// SAFETY: forwards every call to the system allocator unchanged; the counter is a relaxed atomic.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: the caller's layout contract is passed through.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System.alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: as for `dealloc`, with the caller's new size.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const DT: f32 = 1.0 / 60.0;

fn course() -> ConvexSet {
    let mut set = ConvexSet::new();
    let fixed = MoverBody::fixed;
    let mut add = |c: Vec3, h: Vec3, body: MoverBody| {
        set.add(ConvexPiece::cuboid(c, h, body)).expect("piece");
    };
    add(Vec3::new(0.0, -0.5, 0.0), Vec3::new(40.0, 0.5, 40.0), fixed(1));
    for i in 0..8u64 {
        let x = -8.0 + 2.0 * i as f32;
        add(Vec3::new(x, 0.1, 3.0), Vec3::new(0.5, 0.1, 6.0), fixed(10 + i));
        add(
            Vec3::new(x + 1.0, 1.0, -6.0),
            Vec3::new(0.3, 1.0, 0.3),
            fixed(30 + i),
        );
    }
    add(
        Vec3::new(4.0, 0.5, -2.0),
        Vec3::new(1.5, 0.5, 1.5),
        MoverBody::body(90, MoverRole::Obstacle, Vec3::new(1.0, 0.0, 0.0)),
    );
    set
}

#[test]
fn sixty_four_characters_resimulate_without_allocating() {
    let set = course();
    let world = set.scan_world();
    let cw = CharacterWorld::mover(&world);
    let params = CapsuleParams::REGIA;
    let foot = params.foot_offset() + params.slide.skin;
    let mut steps: Vec<CapsuleStep> = (0..64).map(|_| CapsuleStep::new()).collect();
    let starts: Vec<CapsuleState> = (0..64)
        .map(|i| {
            let x = -9.0 + (i % 8) as f32 * 2.3;
            let z = -7.0 + (i / 8) as f32 * 1.9;
            CapsuleState::at(Vec3::new(x, foot + 0.05 * (i % 3) as f32, z))
        })
        .collect();
    let inputs: Vec<CharacterInput> = (0..64)
        .map(|i| {
            let a = i as f32 * 0.4;
            CharacterInput {
                wish: Vec3::new(4.0 * (1.0 - a * a / 50.0), 0.0, 1.5 + (i % 5) as f32 - 2.0),
                impulse: if i % 7 == 3 {
                    Vec3::new(0.0, 4.0, 0.0)
                } else {
                    Vec3::ZERO
                },
                thrust: false,
            }
        })
        .collect();
    let mut states = starts.clone();
    // Warm-up: grow every scratch buffer, then rewind and run the counted re-simulation.
    for _ in 0..16 {
        for ((step, s), input) in steps.iter_mut().zip(states.iter_mut()).zip(&inputs) {
            step.step(&params, &cw, s, input, DT);
        }
    }
    let mut best = std::time::Duration::MAX;
    for round in 0..64 {
        states.copy_from_slice(&starts);
        ALLOCS.store(0, Ordering::Relaxed);
        COUNTING.store(true, Ordering::Relaxed);
        let took = timed(|| {
            for _ in 0..8 {
                for ((step, s), input) in steps.iter_mut().zip(states.iter_mut()).zip(&inputs) {
                    step.step(&params, &cw, s, input, DT);
                }
            }
        });
        COUNTING.store(false, Ordering::Relaxed);
        best = best.min(took);
        assert_eq!(ALLOCS.load(Ordering::Relaxed), 0, "allocations in round {round}");
    }
    assert!(states.iter().all(CapsuleState::is_finite));
    println!(
        "64 characters x 8 ticks: best {:.3} ms",
        best.as_secs_f64() * 1000.0
    );
}

/// Wall time of `f`, printed as a measurement only: no test asserts on it.
#[allow(clippy::disallowed_methods)]
fn timed(f: impl FnOnce()) -> std::time::Duration {
    let t0 = std::time::Instant::now();
    f();
    t0.elapsed()
}
