// SPDX-License-Identifier: MPL-2.0
//! Folding gyro samples into the pads allocates nothing in steady state: a `PreUpdate` pass that
//! drains one [`GamepadMotion`] per pad allocates no more than the same pass with no samples (a
//! Steam Input pad sends a sample every frame). Its own test binary: it installs a counting global
//! allocator (the pattern of `regia_physics`'s `force_fields_alloc.rs`), counted per thread, with
//! the schedules on the single-threaded executor so every system runs on the test thread.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Duration;

use regia_app::ScheduleExecutor;
use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_platform::{GamepadConnected, GamepadMotion};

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

/// Two pads, so the fold handles more than one device per frame.
const PADS: [u64; 2] = [3, 9];
/// Passes counted after the warm-up.
const RUNS: usize = 100;
/// Passes that grow the message buffers and the fold's scratch before counting.
const WARM_UP: usize = 5;

/// Allocations of [`RUNS`] steady-state `PreUpdate` passes; before each pass every pad sends one
/// gyro sample when `motion` is set, and nothing otherwise.
fn pre_update_allocations(motion: bool) -> usize {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.add_plugins(InputPlugin::new(InputConfig::new()));
    app.set_schedule_executor(ScheduleExecutor::SingleThreaded);
    for device in PADS {
        app.world_mut().write_message(GamepadConnected {
            device,
            name: "Test Pad".into(),
        });
    }
    for _ in 0..3 {
        app.update();
    }
    let world = app.world_mut();
    let mut before = 0;
    for pass in 0..WARM_UP + RUNS {
        if pass == WARM_UP {
            before = allocations();
        }
        // Swap the double buffer as the frame's message update would, so it never grows.
        world.resource_mut::<Messages<GamepadMotion>>().update();
        if motion {
            for device in PADS {
                world.write_message(GamepadMotion {
                    device,
                    yaw: 0.5,
                    pitch: -0.25,
                    roll: 0.1,
                    up: Some([0.0, 0.0, 1.0]),
                });
            }
        }
        world.run_schedule(PreUpdate);
    }
    let spent = allocations() - before;
    // The samples reached the pads, so the motion run measured the fold and not a no-op.
    if motion {
        for device in PADS {
            let gyro = world.resource::<Gamepads>().pad(device).and_then(|pad| pad.gyro);
            assert_eq!(
                gyro.map(|g| g.yaw),
                Some(0.5),
                "pad {device} read its gyro sample"
            );
        }
    }
    spent
}

#[test]
fn folding_gyro_samples_allocates_nothing_in_steady_state() {
    let idle = pre_update_allocations(false);
    let moving = pre_update_allocations(true);
    assert_eq!(
        moving.saturating_sub(idle),
        0,
        "{RUNS} PreUpdate passes with one gyro sample per pad allocated {moving} times, {idle} without samples"
    );
}
