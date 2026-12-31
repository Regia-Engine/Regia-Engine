// SPDX-License-Identifier: MPL-2.0
//! The snapping gamepad cursor allocates nothing per frame, at rest on a node or easing among many.
//! Counted with a counting global allocator (bytes) around direct, single-threaded
//! `drive_soft_cursor` runs at a fixed step. One test per binary, so no other test's allocations
//! are counted.

// The counting global allocator is the only unsafe code (ADR-3147; the pattern of
// `ui_component_alloc.rs`).
#![allow(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_app::prelude::*;
use regia_ecs::ecs::system::{IntoSystem, System as _};
use regia_platform::{GamepadAxis, GamepadAxisChanged};
use regia_ui::UiScales;
use regia_ui::prelude::*;
use regia_ui::soft_cursor::{SoftCursor, drive_soft_cursor};

struct Counting;

static BYTES: AtomicU64 = AtomicU64::new(0);

// SAFETY: forwards to the system allocator; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static A: Counting = Counting;

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app.update();
    app
}

#[test]
fn a_resting_or_easing_cursor_allocates_nothing() {
    let mut app = app();
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_millis(16),
    ));
    app.update();
    let world = app.world_mut();
    for i in 0..200_u16 {
        let rect = [f32::from(i % 20) * 60.0, f32::from(i / 20) * 60.0, 50.0, 50.0];
        world.spawn((
            Focusable::default(),
            Interactable::default(),
            ComputedNode {
                rect,
                clip_rect: rect,
                ..Default::default()
            },
        ));
    }
    world.resource_mut::<UiScales>().window_size = [1280.0, 720.0];
    let mut cursor = world.resource_mut::<SoftCursor>();
    cursor.enabled = true;
    cursor.place([305.0, 305.0]);

    let mut system = IntoSystem::into_system(drive_soft_cursor);
    system.initialize(world);
    let mut frames = |world: &mut World, stick: f32| {
        world.write_message(GamepadAxisChanged {
            device: 1,
            axis: GamepadAxis::RightStickX,
            value: stick,
        });
        // The first frames read the message and settle the cursor.
        for _ in 0..3 {
            system.run((), world).expect("the cursor system runs");
        }
        let before = BYTES.load(Ordering::Relaxed);
        for _ in 0..60 {
            system.run((), world).expect("the cursor system runs");
        }
        let bytes = BYTES.load(Ordering::Relaxed) - before;
        let cursor = world.resource::<SoftCursor>();
        assert!(cursor.snap_target().is_some(), "a node holds the cursor");
        bytes
    };
    assert_eq!(frames(world, 0.3), 0, "easing");
    assert_eq!(frames(world, 0.0), 0, "at rest");
}
