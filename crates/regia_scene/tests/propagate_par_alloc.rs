// SPDX-License-Identifier: MPL-2.0
//! Steady-state heap use of transform propagation (ADR-16261), counted over fixed frames with no
//! wall clock. The serial walk reuses its buffers and allocates nothing per frame. The parallel
//! walk's only per-frame allocations are the task pool's scope bookkeeping, a fixed cost per worker
//! that does not grow with the number of nodes.
//!
//! Its own test binary: it installs a counting global allocator.

use regia_core::math::{Quat, Vec3};
use regia_core::tasks::TaskPool;
use regia_ecs::prelude::*;
use regia_scene::Transform;
use regia_scene::components::Visibility;
use regia_scene::propagate::{
    PropagationMode, PropagationParallelConfig, propagate_transforms_serial, propagate_transforms_with_pool,
};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

const WARM_UP_FRAMES: usize = 8;
const MEASURED_FRAMES: usize = 24;

/// `roots` hierarchies of 17 nodes each: root, 4 assemblies, 3 leaves per assembly.
fn forest(roots: usize, mode: PropagationMode) -> (World, Vec<Entity>) {
    let mut world = World::new();
    world.insert_resource(mode);
    let mut ids = Vec::with_capacity(roots);
    for i in 0..roots {
        let root = world
            .spawn((
                Transform::from_translation(Vec3::new(i as f32, 0.0, 0.0)),
                Visibility::Inherited,
            ))
            .id();
        ids.push(root);
        for sub in 0..4u8 {
            let assembly = world
                .spawn((
                    Transform::from_translation(Vec3::new(f32::from(sub), 0.5, 0.0)),
                    Visibility::Inherited,
                    ChildOf(root),
                ))
                .id();
            for leaf in 0..3u8 {
                world.spawn((
                    Transform::from_translation(Vec3::new(0.0, f32::from(leaf), 0.25)),
                    ChildOf(assembly),
                ));
            }
        }
    }
    (world, ids)
}

/// Turns every root a little, so every subtree is dirty on the next run.
fn move_roots(world: &mut World, roots: &[Entity], frame: usize) {
    let rotation = Quat::from_rotation_y(frame as f32 * 0.01);
    for &root in roots {
        if let Some(mut transform) = world.get_mut::<Transform>(root) {
            transform.rotation = rotation;
        }
    }
}

fn pool(threads: usize) -> TaskPool {
    bevy_tasks::TaskPoolBuilder::new().num_threads(threads).build()
}

/// Mean process-wide allocations per run of `run` once the buffers have grown.
fn allocs_per_frame(world: &mut World, roots: &[Entity], mut run: impl FnMut(&mut World)) -> f64 {
    for frame in 0..WARM_UP_FRAMES {
        move_roots(world, roots, frame);
        run(world);
    }
    let mut total = 0u64;
    for frame in WARM_UP_FRAMES..WARM_UP_FRAMES + MEASURED_FRAMES {
        move_roots(world, roots, frame);
        let before = alloc_counter::process_stats();
        run(world);
        total += alloc_counter::process_stats().since(before).allocs;
    }
    total as f64 / MEASURED_FRAMES as f64
}

#[test]
fn serial_walk_allocates_nothing_in_steady_state() {
    // Held for the whole test: building the forest here would otherwise land inside the
    // parallel test's process-wide count.
    let _exclusive = alloc_counter::exclusive();
    for mode in [PropagationMode::Snapshot, PropagationMode::ChangeTicks] {
        let (mut world, roots) = forest(200, mode);
        for frame in 0..WARM_UP_FRAMES {
            move_roots(&mut world, &roots, frame);
            propagate_transforms_serial(&mut world);
        }
        for frame in WARM_UP_FRAMES..WARM_UP_FRAMES + MEASURED_FRAMES {
            move_roots(&mut world, &roots, frame);
            let ((), stats) = alloc_counter::measure(|| propagate_transforms_serial(&mut world));
            assert_eq!(stats.allocs, 0, "{mode:?} frame {frame}: {stats:?}");
        }
    }
}

#[test]
fn parallel_walk_allocations_do_not_grow_with_node_count() {
    let _exclusive = alloc_counter::exclusive();
    let pool = pool(4);
    let config = PropagationParallelConfig {
        min_dirty_roots: 1,
        min_nodes: 1,
        max_workers: Some(4),
    };
    for mode in [PropagationMode::Snapshot, PropagationMode::ChangeTicks] {
        let (mut small, small_roots) = forest(100, mode);
        let (mut large, large_roots) = forest(400, mode);
        let run = |world: &mut World| propagate_transforms_with_pool(world, &pool, config);
        let small_allocs = allocs_per_frame(&mut small, &small_roots, run);
        let large_allocs = allocs_per_frame(&mut large, &large_roots, run);
        // 4x the nodes: the scope bookkeeping stays the same, so the counts agree within the
        // harness threads' occasional requests.
        assert!(
            large_allocs <= small_allocs + 4.0,
            "{mode:?}: {small_allocs} allocs/frame at 1700 nodes, {large_allocs} at 6800"
        );
        assert!(
            large_allocs <= 128.0,
            "{mode:?}: {large_allocs} allocs/frame for a 4-worker scope"
        );
    }
}
