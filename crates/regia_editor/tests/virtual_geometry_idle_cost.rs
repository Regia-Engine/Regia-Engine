// SPDX-License-Identifier: MPL-2.0
//! The virtual geometry job poll allocates nothing while idle or waiting for its worker.

use regia_ecs::prelude::World;
use regia_editor::editor_jobs::WorkerJob;
use regia_editor::virtual_geometry::{VirtualGeometryCook, tick};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

#[test]
fn idle_and_running_cook_polls_allocate_nothing() {
    let mut world = World::new();
    tick(&mut world);
    let (_, idle) = alloc_counter::measure(|| {
        for _ in 0..1_000 {
            tick(&mut world);
        }
    });

    let (release, gate) = std::sync::mpsc::channel();
    let job = WorkerJob::spawn(
        &mut world,
        "virtual_geometry",
        "virtual_geometry",
        "waiting for meshlet cook".into(),
        "regia-vgeo-allocation-test",
        move |_context| {
            gate.recv().expect("release cook");
            Ok(regia_asset_pipeline::CookReport::default())
        },
    )
    .expect("spawn cook");
    world.insert_resource(VirtualGeometryCook { job });
    tick(&mut world);
    let (_, running) = alloc_counter::measure(|| {
        for _ in 0..1_000 {
            tick(&mut world);
        }
    });

    release.send(()).expect("release cook");
    world.resource_mut::<VirtualGeometryCook>().job.wait();
    tick(&mut world);
    assert!(!world.contains_resource::<VirtualGeometryCook>());
    assert_eq!(idle.allocs, 0, "idle polls: {idle:?}");
    assert_eq!(running.allocs, 0, "running polls: {running:?}");
}
