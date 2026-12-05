// SPDX-License-Identifier: MPL-2.0
//! Observational ECS audio micro (ADR-10796), CPU-only offline backend.
use regia_app::{App, TimeUpdateStrategy};
use regia_audio::{AudioEmitter, AudioListener, AudioPlugin, AudioSettings};
use regia_ecs::ecs::schedule::{Schedules, SingleThreadedExecutor};
use regia_scene::Transform;
use regia_test_utils::alloc_counter::{self, CountingAlloc};
use std::time::{Duration, Instant};
#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// The micro's world: one listener and 256 named, non-autoplay emitters on the offline backend.
fn named_emitters_app() -> App {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    app.add_plugins(AudioPlugin);
    app.world_mut()
        .spawn((Transform::default(), AudioListener::default()));
    for i in 0..256 {
        app.world_mut().spawn((
            Transform::default(),
            AudioEmitter {
                autoplay: false,
                sound_name: format!("sound_{i}"),
                cue_name: format!("cue_{i}"),
                bus: Some("World".into()),
                ..AudioEmitter::default()
            },
        ));
    }
    app
}

#[test]
#[ignore = "observational audio micro; no wall-clock assertion"]
fn core_perf_audio_micro() {
    let mut app = named_emitters_app();
    for _ in 0..3 {
        app.update();
    }
    let before = alloc_counter::process_stats();
    let start = Instant::now();
    for _ in 0..120 {
        app.update();
    }
    let us = start.elapsed().as_secs_f64() * 1e6 / 120.0;
    let cost = alloc_counter::process_stats().since(before);
    println!(
        "core_perf audio named_emitters=256 frames=120 us/frame={us:.3} allocations={} bytes={}",
        cost.allocs, cost.bytes
    );
}

/// Allocations of 120 frames on this thread after 120 warm ones, every schedule on the
/// single-threaded executor, measured on two fresh worlds that must agree: the `perf-count` line of
/// the `audio_emitter_sync_allocs` row in `docs/perf/budgets.ron` (ADR-10860). The pre-reuse emitter
/// and listener sync rebuilt its frame vectors and name keys every frame.
#[test]
#[ignore = "perf-budgets count; run with --ignored --nocapture perf_count"]
fn perf_count_audio_emitter_sync_allocs() {
    const FRAMES: u64 = 120;
    let measure = || {
        let mut app = named_emitters_app();
        let mut schedules = app.world_mut().resource_mut::<Schedules>();
        for (_, schedule) in schedules.iter_mut() {
            schedule.set_executor(SingleThreadedExecutor::new());
        }
        for _ in 0..FRAMES {
            app.update();
        }
        let start = alloc_counter::thread_stats();
        for _ in 0..FRAMES {
            app.update();
        }
        let used = alloc_counter::thread_stats().since(start);
        (used.allocs, used.bytes)
    };
    let (allocs, bytes) = measure();
    assert_eq!((allocs, bytes), measure(), "the count repeats");
    println!("perf-count audio_emitter_sync_allocs: ops={FRAMES} allocs={allocs} bytes={bytes}");
}
