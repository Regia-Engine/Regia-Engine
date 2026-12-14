// SPDX-License-Identifier: MPL-2.0
//! Benchmark of 20,000 sleeping boxes per step (solver-set sleep cost).
//!
//! Run in release mode:
//! `cargo test --release -p regia_phys_core --test bench_sleeping_20k -- --ignored --nocapture --test-threads 1`

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Instant;

use regia_phys_core::{BodyDef, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

#[test]
#[ignore = "timing benchmark; run explicitly in release mode"]
#[expect(
    clippy::disallowed_methods,
    reason = "a wall-clock benchmark; the timing never feeds the simulation"
)]
fn bench_20000_sleeping_boxes() {
    let mut world = World::new(WorldDef::default());
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();

    // 20,000 unit boxes arranged on a 200 x 100 grid resting on the ground, created awake and
    // stepped until every box settles into its own sleeping solver set with a live ground contact.
    let cube = Shape::cuboid(0.5, 0.5, 0.5);
    let cols = 200usize;
    let rows = 100usize;
    for r in 0..rows {
        for c in 0..cols {
            let def = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(c as f32 * 2.0, 0.5, r as f32 * 2.0),
                ShapeDef::new(cube.clone()),
            );
            world.create_body(&def).unwrap();
        }
    }
    assert_eq!(world.body_count(), 20_001);

    let mut settle_steps = 0usize;
    while world.awake_body_count() > 0 && settle_steps < 180 {
        world.step(DT);
        settle_steps += 1;
    }
    assert_eq!(
        world.awake_body_count(),
        0,
        "all 20,000 boxes should sleep within {settle_steps} steps"
    );
    assert_eq!(world.sleeping_set_count(), 20_000);
    assert_eq!(world.contact_count(), 20_000);
    world.validate().unwrap();

    // Warmup
    for _ in 0..10 {
        world.step(DT);
    }

    let steps = 1000usize;
    let t0 = Instant::now();
    for _ in 0..steps {
        world.step(DT);
    }
    let elapsed = t0.elapsed();
    let ms_per_step = elapsed.as_secs_f64() * 1000.0 / steps as f64;
    println!(
        "sleeping 20k boxes (settled in {settle_steps} steps, {} sleeping contacts): {steps} steps in {:.3} ms ({ms_per_step:.5} ms/step), awake={}, sleeping_sets={}",
        world.contact_count(),
        elapsed.as_secs_f64() * 1000.0,
        world.awake_body_count(),
        world.sleeping_set_count()
    );
    assert_eq!(world.awake_body_count(), 0);
    assert_eq!(world.sleeping_set_count(), 20_000);
    assert_eq!(world.contact_count(), 20_000);
}
