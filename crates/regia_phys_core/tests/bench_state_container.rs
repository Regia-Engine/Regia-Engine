// SPDX-License-Identifier: MPL-2.0
//! Release benchmark for the state container: size and save / restore cost of a full tick's state
//! (solver world, a game buffer and a 60-tick hit history) on 900 mixed bodies and 2,000 boxes
//! (ADR-14330).
//!
//! Ignored by default; run with:
//! `cargo test --release -p regia_phys_core --test bench_state_container -- --ignored --nocapture --test-threads 1`

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::container::{Container, ContainerHeader, ContainerWriter, GameBuffer};
use regia_phys_core::history::{HitHistory, HitHistorySettings, HitPart, HitSample, HitVolume};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::narrow::{Capsule, Sphere};
use regia_phys_core::state::DetReadLimits;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, Vec3, World, WorldDef};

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

fn world_def() -> WorldDef {
    WorldDef {
        mode: Mode::Strict,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    }
}

fn ground(world: &mut World) {
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
}

/// 900 mixed bodies in a 15 x 15 x 4 grid on a plane.
fn build_mixed_900() -> World {
    let mut world = World::new(world_def());
    ground(&mut world);
    let octa = make_octahedron(0.42);
    for k in 0..900usize {
        let layer = k / 225;
        let rem = k % 225;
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
            ((rem % 15) as f32 - 7.0) * 1.15,
            0.55 + layer as f32 * 1.05,
            ((rem / 15) as f32 - 7.0) * 1.15,
        );
        world
            .create_body(&BodyDef::new(BodyType::Dynamic, p, shape))
            .unwrap();
    }
    world
}

/// 2,000 boxes as 500 4-high stacks on a plane.
fn build_boxes_2000() -> World {
    let mut world = World::new(world_def());
    ground(&mut world);
    for k in 0..2000usize {
        let layer = k / 500;
        let rem = k % 500;
        let mut shape = ShapeDef::new(Shape::cuboid(0.48, 0.48, 0.48));
        shape.material.friction = 0.6;
        let p = Vec3::new(
            ((rem % 25) as f32 - 12.0) * 1.25,
            0.48 + layer as f32 * 0.962,
            ((rem / 25) as f32 - 9.5) * 1.25,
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

/// A 60-tick history of `entities` bodies with two parts each.
fn history_for(world: &World, entities: u64) -> HitHistory {
    let mut history = HitHistory::new(HitHistorySettings {
        capacity_ticks: 60,
        max_entities: 4096,
        max_parts_per_entity: 2,
    })
    .unwrap();
    let parts = [
        HitPart::new(HitVolume::Sphere { radius: 0.3 }, 1),
        HitPart::new(
            HitVolume::Capsule {
                radius: 0.25,
                half_height: 0.4,
            },
            2,
        ),
    ];
    for tick in 0..60u64 {
        let samples: Vec<HitSample<'_>> = (1..=entities)
            .filter_map(|i| world.body_at(i).map(|id| (i, id)))
            .map(|(i, id)| HitSample {
                id: i,
                pose: world.transform(id),
                parts: &parts,
            })
            .collect();
        history.record(tick, &samples).unwrap();
    }
    history
}

fn bench(label: &str, world: &World, iters: usize, entities: u64) {
    let mut game = GameBuffer::new(*b"game\0\0\0\0", 1);
    game.write(|w| {
        for i in 0..entities {
            w.u64(i);
            w.f32(i as f32);
        }
    })
    .unwrap();
    let history = history_for(world, entities);

    let mut out = Vec::new();
    let save_world_only = |out: &mut Vec<u8>| {
        let mut c = ContainerWriter::begin(
            out,
            ContainerHeader {
                game_version: 1,
                tick: 0,
            },
        );
        c.state(world);
        c.game_buffer(&game);
        c.finish().unwrap()
    };
    let info = save_world_only(&mut out);
    let (save_mean, save_p99) = measure_ms(iters, || {
        std::hint::black_box(save_world_only(&mut out));
    });
    let tick_bytes = out.clone();
    let (restore_mean, restore_p99) = measure_ms(iters, || {
        let open = Container::open(&tick_bytes, DetReadLimits::DEFAULT).unwrap();
        let w: World = open.require().unwrap();
        let mut g = GameBuffer::new(*b"game\0\0\0\0", 1);
        open.game_buffer_into(&mut g).unwrap();
        std::hint::black_box((w, g));
    });

    let mut with_history = Vec::new();
    let save_all = |out: &mut Vec<u8>| {
        let mut c = ContainerWriter::begin(
            out,
            ContainerHeader {
                game_version: 1,
                tick: 0,
            },
        );
        c.state(world);
        c.game_buffer(&game);
        c.state(&history);
        c.finish().unwrap()
    };
    let info_h = save_all(&mut with_history);
    let (save_h_mean, _) = measure_ms(iters, || {
        std::hint::black_box(save_all(&mut with_history));
    });
    let (restore_h_mean, _) = measure_ms(iters, || {
        let open = Container::open(&with_history, DetReadLimits::DEFAULT).unwrap();
        let w: World = open.require().unwrap();
        let h: HitHistory = open.require().unwrap();
        std::hint::black_box((w, h));
    });

    println!(
        "{label}: bodies={} awake={} | tick container={} B ({:.1} KiB, {} sections) save={save_mean:.3}ms (p99 {save_p99:.3}) restore={restore_mean:.3}ms (p99 {restore_p99:.3}) | +60-tick history={} B ({:.1} KiB) save={save_h_mean:.3}ms restore={restore_h_mean:.3}ms",
        world.body_count(),
        world.awake_body_count(),
        info.bytes,
        info.bytes as f64 / 1024.0,
        info.sections,
        info_h.bytes,
        info_h.bytes as f64 / 1024.0,
    );
    println!(
        "PLATFORM LEGS: state_container_budget_{label} size_bytes={} save_ms={save_mean:.3} restore_ms={restore_mean:.3} round_trip_ms={:.3} history_size_bytes={} history_save_ms={save_h_mean:.3} history_restore_ms={restore_h_mean:.3}",
        info.bytes,
        save_mean + restore_mean,
        info_h.bytes,
    );
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture --test-threads 1"]
fn state_container_budgets() {
    let mut mixed = build_mixed_900();
    for _ in 0..30 {
        mixed.step(DT);
    }
    bench("mixed_900_awake", &mixed, 25, 900);
    for _ in 0..400 {
        mixed.step(DT);
        if mixed.awake_body_count() == 0 {
            break;
        }
    }
    bench("mixed_900_asleep", &mixed, 25, 900);

    let mut boxes = build_boxes_2000();
    for _ in 0..10 {
        boxes.step(DT);
    }
    bench("boxes_2000_awake", &boxes, 15, 2000);
}
