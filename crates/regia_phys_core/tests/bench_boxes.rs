// SPDX-License-Identifier: MPL-2.0
//! Throughput benchmark for `boxes_2k` (2,000 boxes) and `boxes_20k` (20,000 boxes), matching the
//! A3 `solver_baseline` box-pile scenes (60 Hz, 600 steps, sleep off, staggered layers).
//!
//! Ignored by default; run in release with:
//! `cargo test --release -p regia_phys_core --test bench_boxes -- --ignored --nocapture`

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::float::det_max;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, ExecConfig, Mode, Shape, ShapeDef, SimdWidth, StateHash, Vec3, World, WorldDef,
};

/// Runs worker `0` on the calling thread and workers `1..` on scoped OS threads. The bench times
/// include the per-stage thread start, so a host pool steps faster than these numbers.
struct ScopedThreads(usize);

impl regia_phys_core::TaskExecutor for ScopedThreads {
    fn max_concurrency(&self) -> usize {
        self.0
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        let actual = worker_count.clamp(1, self.0);
        if actual <= 1 {
            f(0);
            return;
        }
        std::thread::scope(|scope| {
            for worker in 1..actual {
                scope.spawn(move || f(worker));
            }
            f(0);
        });
    }
}

const DT: f32 = 1.0 / 60.0;

fn build_box_pile(
    [nx, ny, nz]: [usize; 3],
    mode: Mode,
    worker_count: usize,
    simd_width: SimdWidth,
) -> (World, Vec<BodyId>, f32) {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        ..WorldDef::default()
    });
    if mode == Mode::Fast {
        world.set_exec_config(ExecConfig {
            wide_solver: true,
            worker_count,
            simd_width,
            force_scalar_sat: false,
            ..ExecConfig::default()
        });
    }
    let pitch = 1.5f32;
    let half_x = nx as f32 * pitch * 0.5;
    let half_z = nz as f32 * pitch * 0.5;
    let plate_half = det_max(half_x, half_z) + 20.0;

    let mut ground_shape = ShapeDef::new(Shape::cuboid(plate_half, 0.5, plate_half));
    ground_shape.material.friction = 0.8;
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ground_shape,
        ))
        .unwrap();

    let mut ids = Vec::with_capacity(nx * ny * nz);
    for y in 0..ny {
        let shift = if y % 2 == 0 { 0.0 } else { 0.25 };
        for z in 0..nz {
            for x in 0..nx {
                let at = Vec3::new(
                    x as f32 * pitch - half_x + shift,
                    1.0 + y as f32 * pitch,
                    z as f32 * pitch - half_z + shift,
                );
                let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
                shape.material.friction = 0.6;
                ids.push(
                    world
                        .create_body(&BodyDef::new(BodyType::Dynamic, at, shape))
                        .unwrap(),
                );
            }
        }
    }
    (world, ids, plate_half)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[expect(
    clippy::disallowed_methods,
    reason = "a wall-clock benchmark; the timing never feeds the simulation"
)]
fn run_scene(
    name: &str,
    dims: [usize; 3],
    mode: Mode,
    worker_count: usize,
    simd_width: SimdWidth,
    steps: usize,
    warmup: usize,
) -> u64 {
    let exec = ScopedThreads(worker_count.max(1));

    if warmup > 0 {
        let (mut w_warm, _, _) = build_box_pile(dims, mode, worker_count, simd_width);
        for _ in 0..warmup {
            w_warm.step_with(DT, &exec);
        }
    }

    let (mut world, ids, plate_half) = build_box_pile(dims, mode, worker_count, simd_width);
    let mut times = Vec::with_capacity(steps);
    for _ in 0..steps {
        let t0 = std::time::Instant::now();
        world.step_with(DT, &exec);
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    let mut nonfinite = 0usize;
    let mut fell_through = 0usize;
    for &id in &ids {
        let p = world.position(id);
        if !p.is_finite() {
            nonfinite += 1;
        } else if p.y < -2.0 && p.x.abs() < plate_half && p.z.abs() < plate_half {
            fell_through += 1;
        }
    }

    let mean = times.iter().sum::<f64>() / times.len() as f64;
    times.sort_by(|a, b| a.total_cmp(b));
    let p50 = percentile(&times, 0.50);
    let p90 = percentile(&times, 0.90);
    let p99 = percentile(&times, 0.99);
    let max = *times.last().unwrap_or(&0.0);
    let hash = world.state_hash();
    let stats = world.last_solve_stats();
    println!(
        "{name:<10} mode={mode:?} width={simd_width:?} workers={worker_count:>2}  p50={p50:7.3} ms  p90={p90:7.3} ms  p99={p99:7.3} ms  mean={mean:7.3} ms  max={max:7.3} ms  contacts={}  overflow={}  wide_rows={}  scalar_rows={}  fell={fell_through}  nonfinite={nonfinite}  hash={hash:#018x}",
        stats.constraints, stats.overflow_constraints, stats.wide_rows, stats.scalar_rows,
    );
    assert_eq!(nonfinite, 0, "{name}: non-finite bodies");
    assert_eq!(fell_through, 0, "{name}: boxes fell through ground");
    hash
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn boxes_2k_throughput() {
    let h1 = run_scene("boxes_2k", [20, 5, 20], Mode::Fast, 1, SimdWidth::Auto, 600, 60);
    for workers in [4usize, 8, 16] {
        let h = run_scene(
            "boxes_2k",
            [20, 5, 20],
            Mode::Fast,
            workers,
            SimdWidth::Auto,
            600,
            60,
        );
        assert_eq!(h, h1, "boxes_2k hash diverged at {workers} workers");
    }
    let h_strict = run_scene(
        "boxes_2k",
        [20, 5, 20],
        Mode::Strict,
        1,
        SimdWidth::Scalar4,
        600,
        0,
    );
    assert_eq!(h_strict, h1, "boxes_2k Strict hash diverged from Fast");
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn boxes_20k_throughput() {
    let h1 = run_scene("boxes_20k", [50, 8, 50], Mode::Fast, 1, SimdWidth::Auto, 600, 60);
    for workers in [4usize, 8, 16] {
        let h = run_scene(
            "boxes_20k",
            [50, 8, 50],
            Mode::Fast,
            workers,
            SimdWidth::Auto,
            600,
            60,
        );
        assert_eq!(h, h1, "boxes_20k hash diverged at {workers} workers");
    }
    let h_strict = run_scene(
        "boxes_20k",
        [50, 8, 50],
        Mode::Strict,
        1,
        SimdWidth::Scalar4,
        600,
        0,
    );
    assert_eq!(h_strict, h1, "boxes_20k Strict hash diverged from Fast");
}
