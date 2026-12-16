// SPDX-License-Identifier: MPL-2.0
//! An idle `measure_repeat_row_heights` pass over a virtualized repeat with
//! `MeasuredRowHeights` allocates nothing that grows with the collection size: it reads the
//! materialized rows only and rebuilds the per-item height table only when a height changed.
//! Counted with a counting global allocator (bytes) around direct, single-threaded calls. One
//! test per binary, so no other test's allocations are counted.

// The counting global allocator is the only unsafe code (ADR-3147; the pattern of
// `ui_component_alloc.rs`).
#![allow(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use regia_app::TimeUpdateStrategy;
use regia_app::prelude::*;
use regia_ui::authoring::{UiLibrary, spawn_ui};
use regia_ui::{NodeName, UiMigrators, ViewModelAppExt, parse_ui_ron};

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

#[derive(Reflect, Debug, Default, Clone, PartialEq)]
#[reflect(Default)]
struct Item {
    id: u32,
    name: String,
}

#[derive(Resource, Reflect, Debug, Default, Clone, PartialEq)]
#[reflect(Resource, Default)]
struct FeedVm {
    items: Vec<Item>,
}

const LIST: &str = r#"(version: 13, root: (
    style: (direction: column),
    children: [
        (name: "feed", widget: list(0, 32.0), style: (size: (180, 400)), clip: true,
            repeat: (source: "FeedVm.items", key: "id"),
            children: [
                (name: "row", style: (direction: column, size: (Percent(100), Auto)), children: [
                    (name: "label", text: (spans: ["-"], wrap: word), bindings: [(source: ".name")]),
                ]),
            ]),
    ],
))"#;

const IDLE_CALLS: u64 = 5;

/// Bytes allocated by `IDLE_CALLS` idle measuring passes over a measured repeat of `count` items.
fn idle_bytes(count: u32) -> u64 {
    let mut app = App::new();
    app.add_plugins(regia_ui::UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(100)));
    app.init_resource::<regia_ecs::prelude::AppTypeRegistry>();
    app.register_view_model::<FeedVm>();
    app.update();
    app.world_mut().resource_mut::<FeedVm>().items = (0..count)
        .map(|id| Item {
            id,
            name: format!("item {id}"),
        })
        .collect();
    let file = parse_ui_ron(LIST, "t.ui.ron", &UiMigrators::default()).expect("layout");
    let world = app.world_mut();
    world
        .resource_mut::<UiLibrary>()
        .templates
        .insert("t".to_owned(), file);
    spawn_ui(world, "t").expect("spawn");
    for _ in 0..3 {
        app.update();
    }
    let list = {
        let world = app.world_mut();
        let mut q = world.query::<(Entity, &NodeName)>();
        q.iter(world)
            .find(|(_, n)| n.0 == "feed")
            .map(|(e, _)| e)
            .expect("feed")
    };
    app.world_mut()
        .entity_mut(list)
        .insert(regia_ui::MeasuredRowHeights::new(32.0));
    // Materialize, measure and settle every visible row.
    for _ in 0..8 {
        app.update();
    }
    let world = app.world_mut();
    regia_ui::repeat::measure_repeat_row_heights(world);
    let before = BYTES.load(Ordering::Relaxed);
    for _ in 0..IDLE_CALLS {
        regia_ui::repeat::measure_repeat_row_heights(world);
    }
    BYTES.load(Ordering::Relaxed) - before
}

#[test]
fn idle_measuring_allocates_nothing_per_collection_item() {
    const SMALL: u32 = 100;
    const LARGE: u32 = 20_000;
    // Warm process-wide one-offs (type registrations, query state) before measuring.
    idle_bytes(SMALL);
    let small = idle_bytes(SMALL);
    let large = idle_bytes(LARGE);
    // One copy of the item key list in one idle pass is already 16 bytes per item.
    let one_key_copy = u64::from(LARGE) * 16;
    assert!(
        large < small + one_key_copy,
        "idle passes allocated {large} bytes over {LARGE} items and {small} bytes over {SMALL} \
         items: the item key list is copied on an idle frame"
    );
}
