// SPDX-License-Identifier: MPL-2.0
//! ADR-15930: the multirotor audio model and DSP synth core allocate nothing in steady state.
//!
//! Its own test binary with a counting global allocator (the pattern of `vehicle_audio_alloc.rs`).

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_audio::{RotorAudioConfig, RotorAudioInputs, RotorAudioModel, RotorSynthCore};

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

// SAFETY: forwards to the system allocator; only increments the thread-local counter.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as caller.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as caller.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as caller.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations() -> usize {
    ALLOCATIONS.with(Cell::get)
}

#[test]
fn stepping_model_and_rendering_synth_allocate_nothing_in_steady_state() {
    let cfg = RotorAudioConfig::boosted_drone();
    let mut model = RotorAudioModel::new(cfg.clone()).expect("valid");
    let mut core = RotorSynthCore::new(&cfg, 48_000);
    let mut buf = vec![0.0f32; 800];
    let dt = 1.0 / 120.0;

    let drive = |step: u32| {
        let t = step as f32 * dt;
        RotorAudioInputs::quad(
            [
                4_000.0 + (t * 2_000.0) % 10_000.0,
                4_060.0 + (t * 2_000.0) % 10_000.0,
                3_970.0 + (t * 2_000.0) % 10_000.0,
                4_030.0 + (t * 2_000.0) % 10_000.0,
            ],
            [0.2 + 0.8 * (t * 1.3).sin().abs(); 4],
            (t * 0.7).sin().max(0.0),
            (t * 25.0) % 150.0,
        )
    };

    // Warm-up.
    for step in 0..8 {
        let inputs = drive(step);
        model.step(&inputs, dt);
        core.render_mono(model.params(), 1.05, &mut buf);
    }

    let before = allocations();
    for step in 8..500 {
        let inputs = drive(step);
        model.step(&inputs, dt);
        let _ = model.parameter_digest();
        core.render_mono(model.params(), 1.0 + 0.2 * (step as f32 * 0.05).sin(), &mut buf);
    }
    let after = allocations();
    assert_eq!(
        after - before,
        0,
        "steady-state model step and synth render allocated {} times",
        after - before
    );
    assert!(buf.iter().any(|s| s.abs() > 1e-4), "synth rendered audible audio");
}
