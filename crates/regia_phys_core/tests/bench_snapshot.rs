// SPDX-License-Identifier: MPL-2.0
//! Release benchmark for solver-world snapshot size and save / restore / hash / step cost on
//! 900 mixed bodies and 2,000 boxes, both awake and asleep (ADR-14304).
//!
//! Ignored by default; run with:
//! `cargo test --release -p regia_phys_core --test bench_snapshot -- --ignored --nocapture --test-threads 1`

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::narrow::{Capsule, Sphere};
use regia_phys_core::state;
use regia_phys_core::world_snapshot::parse_sections;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, StateHash, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn make_octahedron(r: f32) -> Hull {
    let points = [
        Vec3::new(r, 0.0, 0.0),
        Vec3::new(-r, 0.0, 0.0),
        Vec3::new(0.0, r, 0.0),
        Vec3::new(0.0, -r, 0.0),
        Vec3::new(0.0, 0.0, r),
        Vec3::new(0.0, 0.0, -r),
    ];
    let tris: [[u32; 3]; 8] = [
        [0, 2, 4],
        [4, 2, 1],
        [1, 2, 5],
        [5, 2, 0],
        [4, 3, 0],
        [1, 3, 4],
        [5, 3, 1],
        [0, 3, 5],
    ];
    Hull::from_triangles(&points, &tris).unwrap()
}

/// 900 mixed bodies (spheres, capsules, cuboids, convex hulls) arranged in a 15 x 15 x 4 grid on
/// a static plane so they collide while settling and can sleep cleanly.
fn build_mixed_900() -> World {
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    let octa = make_octahedron(0.42);
    for k in 0..900usize {
        let layer = k / 225;
        let rem = k % 225;
        let ix = rem % 15;
        let iz = rem / 15;
        let geom = match k % 4 {
            0 => Shape::Sphere(Sphere {
                center: Vec3::ZERO,
                radius: 0.45,
            }),
            1 => Shape::Capsule(Capsule {
                center1: Vec3::new(0.0, -0.2, 0.0),
                center2: Vec3::new(0.0, 0.2, 0.0),
                radius: 0.3,
            }),
            2 => Shape::cuboid(0.45, 0.45, 0.45),
            _ => Shape::Hull(octa.clone()),
        };
        let mut shape = ShapeDef::new(geom);
        shape.material.friction = 0.6;
        shape.material.rolling_resistance = 0.25;
        let p = Vec3::new(
            (ix as f32 - 7.0) * 1.15,
            0.55 + layer as f32 * 1.05,
            (iz as f32 - 7.0) * 1.15,
        );
        world
            .create_body(&BodyDef::new(BodyType::Dynamic, p, shape))
            .unwrap();
    }
    world
}

/// 2,000 unit boxes arranged as 500 4-high stacks (25 x 20 grid) on a static plane so contacts are
/// dense while awake and every stack sleeps cleanly once settled.
fn build_boxes_2000() -> World {
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    for k in 0..2000usize {
        let layer = k / 500;
        let rem = k % 500;
        let ix = rem % 25;
        let iz = rem / 25;
        let mut shape = ShapeDef::new(Shape::cuboid(0.48, 0.48, 0.48));
        shape.density = 1000.0;
        shape.material.friction = 0.6;
        let p = Vec3::new(
            (ix as f32 - 12.0) * 1.25,
            0.48 + layer as f32 * 0.962,
            (iz as f32 - 9.5) * 1.25,
        );
        world
            .create_body(&BodyDef::new(BodyType::Dynamic, p, shape))
            .unwrap();
    }
    world
}

#[expect(
    clippy::disallowed_methods,
    reason = "wall-clock benchmark only; never feeds the simulation"
)]
fn measure_ms(iters: usize, mut f: impl FnMut()) -> (f64, f64) {
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = std::time::Instant::now();
        f();
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(f64::total_cmp);
    let mean = samples.iter().sum::<f64>() / samples.len() as f64;
    let p99 = samples[(samples.len() * 99 / 100).min(samples.len() - 1)];
    (mean, p99)
}

fn bench_state(label: &str, world: &World, iters: usize) {
    let bytes = world.save_snapshot().expect("save");
    let raw = state::to_bytes(world).expect("raw");
    let (_, sections) = parse_sections(&raw).expect("sections");
    let mut sec_summary = String::new();
    for s in &sections {
        let name = std::str::from_utf8(&s.tag).unwrap_or("????");
        sec_summary.push_str(&format!("{name}={}B ", s.payload_len));
    }

    let (save_mean, save_p99) = measure_ms(iters, || {
        let b = world.save_snapshot().expect("save");
        std::hint::black_box(b);
    });
    let (restore_mean, restore_p99) = measure_ms(iters, || {
        let (_, w): (u64, World) = state::restore(&bytes).expect("restore");
        std::hint::black_box(w);
    });
    let mut target = World::new(WorldDef::default());
    let (restore_into_mean, restore_into_p99) = measure_ms(iters, || {
        target.restore_snapshot(&bytes).expect("restore_into");
    });
    let (hash_mean, hash_p99) = measure_ms(iters, || {
        let h = world.state_hash();
        std::hint::black_box(h);
    });
    let mut step_world = world.clone();
    let (step_mean, step_p99) = measure_ms(10, || {
        step_world.step(DT);
    });

    println!(
        "{label}: bodies={} awake={} sleeping_sets={} contacts={} touching={} | size={} B ({:.1} KiB, {:.1} B/body) | save={save_mean:.3}ms (p99 {save_p99:.3}) | restore={restore_mean:.3}ms (p99 {restore_p99:.3}) | restore_into={restore_into_mean:.3}ms (p99 {restore_into_p99:.3}) | hash={hash_mean:.3}ms (p99 {hash_p99:.3}) | step={step_mean:.3}ms (p99 {step_p99:.3})",
        world.body_count(),
        world.awake_body_count(),
        world.sleeping_set_count(),
        world.contact_count(),
        world.touching_contact_count(),
        bytes.len(),
        bytes.len() as f64 / 1024.0,
        bytes.len() as f64 / world.body_count() as f64,
    );
    println!("  sections: {sec_summary}");
    println!(
        "PLATFORM LEGS: world_snapshot_budget_{label} size_bytes={} save_ms={save_mean:.3} restore_ms={restore_mean:.3} hash_ms={hash_mean:.3} step_ms={step_mean:.3}",
        bytes.len()
    );
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture --test-threads 1"]
fn world_snapshot_budgets() {
    let mut mixed = build_mixed_900();
    for _ in 0..30 {
        mixed.step(DT);
    }
    bench_state("mixed_900_awake", &mixed, 25);
    for _ in 0..400 {
        mixed.step(DT);
        if mixed.awake_body_count() == 0 {
            break;
        }
    }
    bench_state("mixed_900_asleep", &mixed, 25);

    let mut boxes = build_boxes_2000();
    for _ in 0..10 {
        boxes.step(DT);
    }
    bench_state("boxes_2000_awake", &boxes, 15);
    for _ in 0..200 {
        boxes.step(DT);
        if boxes.awake_body_count() == 0 {
            break;
        }
    }
    bench_state("boxes_2000_asleep", &boxes, 15);
}
