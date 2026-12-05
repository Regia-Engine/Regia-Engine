// SPDX-License-Identifier: MPL-2.0
//! Fifty stage changes in one process (ADR-11184): the carried device is the same object
//! throughout, every stage's own world (entities, resources, systems, plugins) is dropped, and the
//! process's live heap after the last change is where it was after the tenth (each stage builds the
//! same shape, so anything a change leaks would add up over forty changes).
//!
//! Its own test binary: it installs the shared counting global allocator (ADR-3291) and reads the
//! process's live bytes, so it runs its one test alone.
//!
//! `cargo test -p regia_app --test stage_cycles`

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_app::prelude::*;
use regia_app::stage::{
    CurrentStage, RequestStage, StageHooks, carry_resource, change_stage, install, take_request,
};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// Stage changes the test makes.
const CHANGES: u64 = 50;
/// The change whose heap is the baseline (the first changes fill process-wide caches: type names,
/// the task pools, tracing's callsite registry).
const BASELINE: u64 = 10;
/// Live heap bytes the last change may be above the baseline: noise of the task-pool threads and
/// of hash-map growth. A leak of 13 KiB per change (far less than one stage's world, its 256
/// props, its 8 KiB level and its schedules) over the forty measured changes is over it.
const SLACK_BYTES: i64 = 512 * 1024;

/// Stand-in for a GPU device: process lifetime, carried.
#[derive(Resource)]
struct Device(Arc<()>);

/// Stand-in for what a stage builds from its data: a few kilobytes per stage.
#[derive(Resource)]
struct Level {
    _bytes: Vec<u8>,
}

#[derive(Component)]
struct Prop {
    _payload: [f32; 16],
}

/// Plugins of a stage that live and die with it.
static PLUGINS_DROPPED: AtomicUsize = AtomicUsize::new(0);

struct StagePlugin;

impl Plugin for StagePlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Startup, spawn_props)
            .add_systems(Update, next_after_two_frames);
    }
}

impl Drop for StagePlugin {
    fn drop(&mut self) {
        PLUGINS_DROPPED.fetch_add(1, Ordering::SeqCst);
    }
}

fn spawn_props(mut commands: Commands) {
    for i in 0..256 {
        commands.spawn(Prop {
            _payload: [i as f32; 16],
        });
    }
}

fn next_after_two_frames(
    mut frames: Local<u32>,
    stage: Res<CurrentStage>,
    mut out: MessageWriter<RequestStage>,
) {
    *frames += 1;
    if *frames == 2 {
        let next = if stage.name == "menu" { "match" } else { "menu" };
        out.write(RequestStage::new(next));
    }
}

fn stage(name: &str, app: &mut App) {
    if !app.world().contains_resource::<Device>() {
        app.insert_resource(Device(Arc::new(())));
    }
    carry_resource::<Device>(app);
    app.insert_resource(Level {
        _bytes: vec![name.len() as u8; 8 * 1024],
    });
    app.add_plugins(StagePlugin);
}

#[test]
fn fifty_stage_changes_keep_the_device_and_a_flat_heap() {
    let mut app = App::new();
    install(&mut app, "menu", 0);
    stage("menu", &mut app);
    app.finish_plugins();
    let device = Arc::clone(&app.world().resource::<Device>().0);
    let mut baseline = None;
    let mut changes = 0;
    while changes < CHANGES {
        app.update();
        let Some(next) = take_request(app.world_mut()) else {
            continue;
        };
        let report = change_stage(&mut app, &next, &mut stage, StageHooks::default());
        changes += 1;
        assert_eq!(report.changes, changes);
        assert_eq!(report.to, next);
        assert!(
            report.entities_dropped >= 256,
            "change {changes}: the old stage's props went with its world ({})",
            report.entities_dropped
        );
        assert!(Arc::ptr_eq(&device, &app.world().resource::<Device>().0));
        // Only the test's handle and the world's: no stage kept a copy.
        assert_eq!(Arc::strong_count(&device), 2, "change {changes}");
        assert_eq!(
            PLUGINS_DROPPED.load(Ordering::SeqCst),
            changes as usize,
            "change {changes}: the old stage's plugin dropped"
        );
        if changes == BASELINE {
            baseline = Some(alloc_counter::process_live_bytes());
        }
    }
    let last = alloc_counter::process_live_bytes();
    let baseline = baseline.expect("the baseline change ran");
    assert!(
        last - baseline <= SLACK_BYTES,
        "the live heap grew by {} bytes from change {BASELINE} to change {CHANGES}",
        last - baseline
    );
    assert_eq!(app.world().resource::<CurrentStage>().changes, CHANGES);
}
