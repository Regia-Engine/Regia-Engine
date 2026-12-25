// SPDX-License-Identifier: MPL-2.0
//! Warm caller-owned ray buffers allocate nothing on the serial ordered executor.
//! Parallel task bookkeeping is measured separately from the ray kernel.

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_detsim::par::{ChunkSize, ChunkWorkers, OrderedPar};
use regia_physics::{
    BatchOptions, Collider, ColliderShape, OrderedRayBatch, PhysicsPlugin, PhysicsWorld, RayQuery, RigidBody,
    WorldQueries,
};
use regia_scene::Transform;
use regia_test_utils::alloc_counter::{self, CountingAlloc};
use std::time::Duration;

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc::new();

#[test]
fn warm_serial_ray_batch_allocates_nothing_and_parallel_counts_are_visible() {
    let _exclusive = alloc_counter::exclusive();
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins(PhysicsPlugin);
    app.world_mut().spawn((
        RigidBody::static_body(),
        Transform::from_translation(Vec3::new(200.0, -2.0, 0.0)),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(500.0, 1.0, 5.0),
            },
            ..Collider::default()
        },
    ));
    app.finish_plugins();
    app.update();
    app.update();
    let queries = WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        layers: None,
    };
    let rays: Vec<_> = (0..432)
        .map(|i| RayQuery::new(Vec3::new(i as f32, 10.0, 0.0), Vec3::NEG_Y, 20.0))
        .collect();
    let options = BatchOptions::new();
    for chunk_size in [8, 64] {
        let mut output = OrderedRayBatch::new();
        let chunk = ChunkSize::new(chunk_size).expect("nonzero");
        let serial = OrderedPar::new(chunk).with_workers(ChunkWorkers::Serial);
        for _ in 0..8 {
            queries.raycast_batch_ordered(&rays, &options, serial, &mut output);
        }
        for _ in 0..4 {
            let (_, count) = alloc_counter::measure(|| {
                queries.raycast_batch_ordered(&rays, &options, serial, &mut output)
            });
            assert_eq!(count.allocs, 0, "warm serial query buffers and kernel");
        }
        for workers in [2, 4, 8] {
            let pool = regia_core::tasks::dedicated_pool(workers, "ordered-ray-alloc");
            let exec = OrderedPar::new(chunk).with_workers(ChunkWorkers::Pool(&pool));
            for _ in 0..8 {
                queries.raycast_batch_ordered(&rays, &options, exec, &mut output);
            }
            let ptr = output.hits().as_ptr();
            let before = alloc_counter::process_stats();
            for _ in 0..4 {
                queries.raycast_batch_ordered(&rays, &options, exec, &mut output);
            }
            let count = alloc_counter::process_stats().since(before);
            assert_eq!(output.hits().as_ptr(), ptr);
            assert!(output.hits().iter().all(Option::is_some));
            println!(
                "ordered-ray chunk {chunk_size}, {workers} workers: {} allocations / {} bytes over four warm batches (includes scoped scheduler)",
                count.allocs, count.bytes
            );
        }
    }
}
