// SPDX-License-Identifier: MPL-2.0
//! Spec 35 § 8 (ADR-7235): "The system never allocates in steady state (reused buffers)." A driver
//! core with two rigs in a long share-state blend, an overlay layer and an additive layer, a Frame
//! node and an input slot, after a warm-up, steps 300 frames without one heap allocation.
//!
//! Its own test binary: it installs a counting global allocator (per-thread counter, so the test
//! harness's other threads do not count).

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use regia_framework::camera::asset::{CameraAsset, VarValue};
use regia_framework::camera::director::CameraHooks;
use regia_framework::camera::nodes::{CameraPose, EmptyWorld};
use regia_framework::camera::runtime::{DriverCore, OverlayOptions};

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

const NODES: &str = r#"[
    Pivot(target: Point((0.0, 1.0, 0.0))), LookInput(slot: "look"), Boom(length: Literal(5.0)),
    Fov(degrees: Literal(70.0)), SmoothPosition(depth: 8.0, side: 8.0, height: 6.0),
    SmoothRotation(pitch: 9.0, yaw: 9.0, roll: 9.0), Lean(gain: 0.1, max: 0.2, speed: 6.0),
    Frame(target: Point((1.0, 1.0, -6.0)), dead_zone_deg: (2.0, 2.0), soft_zone_deg: (15.0, 10.0), speed: 3.0)
]"#;

fn asset() -> Arc<CameraAsset> {
    let text = format!(
        r#"(format_version: 1, name: "steady", variables: [(name: "go", default: Bool(false))],
            inputs: [(name: "look", kind: Axis2, speed: (90.0, 90.0))],
            rigs: [
                (name: "a", root: {NODES}),
                (name: "b", root: {NODES}),
                (name: "ov", root: [Fov(degrees: Literal(50.0))]),
                (name: "add", root: [Offset(translation: (0.0, 0.2, 0.0), space: World)]),
            ],
            transitions: [(from: Any, to: Any, blend: Linear(100000.0), share_state: true)],
            director: Rules(default: "a", rules: [(when: VarBool("go", true), rig: "b")]))"#
    );
    Arc::new(CameraAsset::from_ron(&text).expect("asset parses"))
}

#[test]
fn a_driver_core_steps_without_allocating_in_steady_state() {
    let mut core = DriverCore::new(asset(), 7, 0);
    let hooks = CameraHooks::default();
    let dt = 1.0 / 60.0;
    let step = |core: &mut DriverCore, frame: usize| {
        let look = [((frame % 7) as f32 - 3.0) * 0.1, 0.05];
        core.set_input("look", look).expect("input");
        core.step(dt, &EmptyWorld, &hooks, CameraPose::default())
    };
    for frame in 0..30 {
        step(&mut core, frame);
    }
    // A long share-state blend from `a` to `b`, an overlay and an additive layer stay active.
    core.set_var("go", VarValue::Bool(true)).expect("var");
    core.push_overlay("ov", OverlayOptions::default())
        .expect("overlay");
    core.add_additive("add", 10, None, false).expect("additive");
    for frame in 30..200 {
        step(&mut core, frame);
    }
    core.events.clear();
    let before = allocations();
    for frame in 200..500 {
        let pose = step(&mut core, frame);
        assert!(pose.is_finite());
    }
    let allocated = allocations() - before;
    assert_eq!(
        allocated, 0,
        "{allocated} heap allocations in 300 steady-state frames (spec 35 § 8: none)"
    );
}
