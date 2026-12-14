// SPDX-License-Identifier: MPL-2.0
//! Release-mode benchmark for the continuous collision pass with 100 bullets.
//!
//! Run with:
//! `cargo test --release -p regia_phys_core --test ccd_bench -- --ignored --nocapture --test-threads 1`
//!
//! Prints timings only; asserts no wall-clock budgets.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Instant;

use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn build_100_bullet_world(enable_continuous: bool) -> World {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        max_linear_speed: 1000.0,
        enable_continuous,
        enable_sleep: false,
        mode: Mode::Strict,
        ..WorldDef::default()
    });

    // Thin 0.1 m static backstop wall at x = 40.0.
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(40.0, 0.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.05, 50.0, 50.0)),
        ))
        .unwrap();

    // 20 static pillars and 20 resting dynamic targets in the bullets' flight corridor.
    for k in 0..20usize {
        let z = -19.0 + (k as f32) * 2.0;
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(20.0, -6.0, z),
                ShapeDef::new(Shape::cuboid(0.25, 2.0, 0.25)),
            ))
            .unwrap();
        world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(10.0, 0.0, z),
                ShapeDef::new(Shape::cuboid(0.25, 0.25, 0.25)),
            ))
            .unwrap();
    }

    // 100 bullets fired in a 10x10 grid at 500 m/s toward the target corridor and backstop wall.
    for i in 0..100usize {
        let row = (i / 10) as f32;
        let col = (i % 10) as f32;
        let shape = match i % 3 {
            0 => Shape::sphere(Vec3::ZERO, 0.1),
            1 => Shape::capsule(Vec3::new(0.0, -0.1, 0.0), Vec3::new(0.0, 0.1, 0.0), 0.08),
            _ => Shape::cuboid(0.1, 0.1, 0.1),
        };
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(-40.0 - row * 2.0, -4.5 + row * 1.0, -9.0 + col * 2.0),
            ShapeDef::new(shape),
        );
        def.linear_velocity = Vec3::new(500.0, 0.0, 0.0);
        def.is_bullet = true;
        world.create_body(&def).unwrap();
    }

    world
}

#[expect(
    clippy::disallowed_methods,
    reason = "a wall-clock benchmark; the timing never feeds the simulation"
)]
#[test]
#[ignore = "benchmark: run in release mode with --ignored --nocapture --test-threads 1"]
fn bench_continuous_pass_100_bullets() {
    let steps = 20usize;
    let rounds = 5usize;

    for round in 1..=rounds {
        let mut with_ccd = build_100_bullet_world(true);
        let mut total_bullets_swept = 0usize;
        let mut total_toi_hits = 0usize;
        let t0 = Instant::now();
        for _ in 0..steps {
            with_ccd.step(DT);
            let s = with_ccd.last_continuous_stats();
            total_bullets_swept += s.bullet_bodies;
            total_toi_hits += s.toi_hits;
        }
        let elapsed_ccd = t0.elapsed();

        let mut without_ccd = build_100_bullet_world(false);
        let t1 = Instant::now();
        for _ in 0..steps {
            without_ccd.step(DT);
        }
        let elapsed_no_ccd = t1.elapsed();

        let ms_ccd = elapsed_ccd.as_secs_f64() * 1_000.0 / steps as f64;
        let ms_no_ccd = elapsed_no_ccd.as_secs_f64() * 1_000.0 / steps as f64;
        let ccd_delta = ms_ccd - ms_no_ccd;
        println!(
            "round {round}: with_ccd={ms_ccd:.4} ms/step, without_ccd={ms_no_ccd:.4} ms/step, ccd_delta={ccd_delta:.4} ms/step (swept={total_bullets_swept}, toi_hits={total_toi_hits})"
        );
    }
}
