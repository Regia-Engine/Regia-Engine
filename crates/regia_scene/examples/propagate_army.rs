// SPDX-License-Identifier: MPL-2.0
//! Many-unit propagation micro: `units` roots, each with three parts (a turret with a barrel, and a
//! hull plate), where every root moves and every turret turns each frame, so the whole hierarchy is
//! recomputed every run. Prints one line per worker setting:
//!
//! ```text
//! cargo run -p regia_scene --release --example propagate_army -- [units] [frames]
//! ```
//!
//! Observational only: it asserts that every entity was recomputed, never a time.
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_scene::Transform;
use regia_scene::components::Visibility;
use regia_scene::propagate::{
    PropagationCache, PropagationMode, PropagationParallelConfig, propagate_transforms,
};
use std::time::Instant;

fn build(
    units: usize,
    mode: PropagationMode,
    max_workers: Option<usize>,
) -> (World, Vec<Entity>, Vec<Entity>) {
    let mut world = World::new();
    world.insert_resource(mode);
    world.insert_resource(PropagationParallelConfig {
        max_workers,
        ..PropagationParallelConfig::default()
    });
    let mut roots = Vec::with_capacity(units);
    let mut turrets = Vec::with_capacity(units);
    for i in 0..units {
        let x = (i % 32) as f32 * 4.0;
        let z = (i / 32) as f32 * 4.0;
        let root = world
            .spawn((
                Transform::from_translation(Vec3::new(x, 0.0, z)),
                Visibility::Visible,
            ))
            .id();
        let turret = world
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
                ChildOf(root),
            ))
            .id();
        world.spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, 1.5)),
            ChildOf(turret),
        ));
        world.spawn((
            Transform::from_translation(Vec3::new(0.0, 0.4, -0.5)),
            ChildOf(root),
        ));
        roots.push(root);
        turrets.push(turret);
    }
    (world, roots, turrets)
}

fn step(world: &mut World, roots: &[Entity], turrets: &[Entity], frame: usize) {
    let t = frame as f32 * 0.016;
    for (i, &root) in roots.iter().enumerate() {
        if let Some(mut transform) = world.get_mut::<Transform>(root) {
            transform.translation.x += 0.01 + (i % 7) as f32 * 0.001;
            transform.rotation = Quat::from_rotation_y(t + i as f32 * 0.1);
        }
    }
    for (i, &turret) in turrets.iter().enumerate() {
        if let Some(mut transform) = world.get_mut::<Transform>(turret) {
            transform.rotation = Quat::from_rotation_y(t * 2.0 - i as f32 * 0.05);
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let units: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(800);
    let frames: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(240);
    let threads = regia_core::tasks::init(regia_core::tasks::TaskPoolOptions::default()).compute;
    for mode in [PropagationMode::Snapshot, PropagationMode::ChangeTicks] {
        for max_workers in [Some(1), Some(2), Some(4), Some(8), None] {
            let (mut world, roots, turrets) = build(units, mode, max_workers);
            for frame in 0..8 {
                step(&mut world, &roots, &turrets, frame);
                propagate_transforms(&mut world);
            }
            let mut total = 0.0;
            for frame in 0..frames {
                step(&mut world, &roots, &turrets, frame + 8);
                let start = Instant::now();
                propagate_transforms(&mut world);
                total += start.elapsed().as_secs_f64();
            }
            let stats = world.resource::<PropagationCache>().last_run();
            let workers = world.resource::<PropagationCache>().last_run_workers();
            assert_eq!(stats.recomputed, units * 4);
            println!(
                "propagate_army mode={mode:?} units={units} entities={} max_workers={max_workers:?} pool={threads} \
                 us/frame={:.1} roots={} visited={} workers={}",
                units * 4,
                total * 1e6 / frames as f64,
                stats.roots,
                stats.visited,
                workers,
            );
        }
    }
}
