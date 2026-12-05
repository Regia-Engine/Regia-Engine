// SPDX-License-Identifier: MPL-2.0
//! Observational snapshot micro (ADR-10796); 8,192 stable transform roots.
use regia_ecs::prelude::*;
use regia_scene::{
    Transform,
    propagate::{PropagationCache, propagate_transforms},
};
use std::time::Instant;

fn main() {
    let mut world = World::new();
    for _ in 0..8192 {
        world.spawn(Transform::default());
    }
    for _ in 0..3 {
        propagate_transforms(&mut world);
    }
    let start = Instant::now();
    for _ in 0..120 {
        propagate_transforms(&mut world);
    }
    let us = start.elapsed().as_secs_f64() * 1e6 / 120.0;
    let stats = world.resource::<PropagationCache>().last_run();
    assert_eq!(stats.changed, 0);
    assert_eq!(stats.recomputed, 0);
    println!(
        "core_perf propagation roots=8192 frames=120 us/frame={us:.3} tracked={} recomputed={}",
        stats.tracked, stats.recomputed
    );
}
