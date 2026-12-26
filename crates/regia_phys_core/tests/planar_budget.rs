// SPDX-License-Identifier: MPL-2.0
//! Planar acceptance test 7 (`planar_budget_2k`): 2,000 awake planar bodies at 60 Hz for 600
//! steps with sleep off, proving which solver ran and comparing against the 3D `boxes_2k` core
//! step in the same session and host (ADR-15433).
//!
//! Ignored by default; run in release with:
//! `cargo test --release -p regia_phys_core --features parallel --test planar_budget -- --ignored --nocapture`

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/planar_timer.rs"]
mod planar_timer;
#[cfg(feature = "parallel")]
#[path = "support/threads.rs"]
#[expect(
    dead_code,
    reason = "this benchmark passes its executor to `step_with` and registers no default"
)]
mod threads;

use std::time::Instant;

use regia_phys_core::float::det_max;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, DEFAULT_PLANAR_SLAB, ExecConfig, Mode, PlanarDef, Shape, ShapeDef, SimdWidth,
    StateHash, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;
const STEPS: usize = 600;

struct BenchReport {
    mean_ms: f64,
    p50_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    touching_pairs: usize,
    total_points: usize,
    pts_per_pair: f64,
    used_wide: bool,
    wide_constraints: usize,
    hash: u64,
}

fn print_host_header() {
    let host = std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let loadavg = std::fs::read_to_string("/proc/loadavg")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "n/a".to_string());
    println!(
        "HOST={host} LOADAVG=\"{loadavg}\" COMMIT={}",
        option_env!("REGIA_BENCH_COMMIT").unwrap_or("not supplied")
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "a wall-clock benchmark; the timing never feeds the simulation"
)]
fn measure_world(mut world: World, ids: &[BodyId], worker_count: usize) -> BenchReport {
    // Scoped threads start on every call, so times above one worker include thread start-up.
    #[cfg(feature = "parallel")]
    let exec = threads::ScopedThreads(worker_count.max(1));
    #[cfg(not(feature = "parallel"))]
    let exec = {
        let _ = worker_count;
        regia_phys_core::SerialExecutor
    };

    let mut times = Vec::with_capacity(STEPS);
    for _ in 0..STEPS {
        let t0 = Instant::now();
        world.step_with(DT, &exec);
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    let mut touching_pairs = 0usize;
    let mut total_points = 0usize;
    for c in world.contacts() {
        if c.touching {
            touching_pairs += 1;
            for m in c.manifolds {
                total_points += m.point_count;
            }
        }
    }
    let nonfinite = ids.iter().filter(|&&id| !world.position(id).is_finite()).count();
    assert_eq!(nonfinite, 0, "non-finite body position in budget run");

    let mean_ms = times.iter().sum::<f64>() / (STEPS as f64);
    times.sort_by(f64::total_cmp);
    let p50_ms = times[STEPS / 2];
    let p99_ms = times[(STEPS * 99) / 100];
    let max_ms = times[STEPS - 1];
    let pts_per_pair = if touching_pairs > 0 {
        (total_points as f64) / (touching_pairs as f64)
    } else {
        0.0
    };

    BenchReport {
        mean_ms,
        p50_ms,
        p99_ms,
        max_ms,
        touching_pairs,
        total_points,
        pts_per_pair,
        used_wide: world.last_step_used_wide_solver(),
        wide_constraints: world.last_wide_constraints(),
        hash: world.state_hash(),
    }
}

/// 2,000 awake planar boxes in 5-high staggered stacks (`400` wide x `5` high, pitch `1.5` m,
/// shift `0.25` m on odd layers, finite planar floor prism) — the exact 2D counterpart of
/// `tests/bench_boxes.rs`'s `20 x 5 x 20` 3D `boxes_2k` scene (~2,000 contact pairs, 4,000 points).
fn build_planar_2k_columns(
    mode: Mode,
    wide_solver: bool,
    worker_count: usize,
    simd_width: SimdWidth,
) -> (World, Vec<BodyId>) {
    let slab = DEFAULT_PLANAR_SLAB;
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        planar: Some(PlanarDef::new(slab)),
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        wide_solver,
        worker_count,
        simd_width,
        ..ExecConfig::default()
    });
    let nx = 400usize;
    let ny = 5usize;
    let pitch = 1.5f32;
    let half_x = nx as f32 * pitch * 0.5;
    let mut ground_sdef = ShapeDef::new(Shape::planar_box(half_x + 20.0, 0.5, slab).unwrap());
    ground_sdef.material.friction = 0.8;
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ground_sdef,
        ))
        .unwrap();

    let box_shape = Shape::planar_box(0.5, 0.5, slab).unwrap();
    let mut ids = Vec::with_capacity(nx * ny);
    for iy in 0..ny {
        let shift = if iy.is_multiple_of(2) { 0.0 } else { 0.25 };
        for ix in 0..nx {
            let x = ix as f32 * pitch - half_x + shift;
            let y = 1.0 + iy as f32 * pitch;
            let mut sdef = ShapeDef::new(box_shape.clone());
            sdef.material.friction = 0.6;
            let id = world
                .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(x, y, 0.0), sdef))
                .unwrap();
            ids.push(id);
        }
    }
    (world, ids)
}

/// 2,000 awake planar boxes in a dense walled 2D pile (`50` wide x `40` high) with horizontal
/// neighbor contacts.
fn build_planar_2k_walled_pile(
    mode: Mode,
    wide_solver: bool,
    worker_count: usize,
    simd_width: SimdWidth,
) -> (World, Vec<BodyId>) {
    let slab = DEFAULT_PLANAR_SLAB;
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        planar: Some(PlanarDef::new(slab)),
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        wide_solver,
        worker_count,
        simd_width,
        ..ExecConfig::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::planar_half_space([0.0, 1.0], 0.0).unwrap()),
        ))
        .unwrap();
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::planar_half_space([1.0, 0.0], -27.0).unwrap()),
        ))
        .unwrap();
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::planar_half_space([-1.0, 0.0], -27.0).unwrap()),
        ))
        .unwrap();

    let box_shape = Shape::planar_box(0.5, 0.5, slab).unwrap();
    let cols = 50usize;
    let rows = 40usize;
    let mut ids = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        for c in 0..cols {
            let x = -25.0 + (c as f32) * 1.02 + if r.is_multiple_of(2) { 0.0 } else { 0.25 };
            let y = 0.5 + (r as f32) * 1.02;
            let id = world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(x, y, 0.0),
                    ShapeDef::new(box_shape.clone()),
                ))
                .unwrap();
            ids.push(id);
        }
    }
    (world, ids)
}

/// Same-session 3D `boxes_2k` reference (identical geometry to `tests/bench_boxes.rs`: 20 x 5 x 20
/// boxes, pitch 1.5 m, 60 Hz, 600 steps, sleep off) for exact cross-host ratio comparison (§ 8.2).
fn build_3d_boxes_2k(
    mode: Mode,
    wide_solver: bool,
    worker_count: usize,
    simd_width: SimdWidth,
) -> (World, Vec<BodyId>) {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        wide_solver,
        worker_count,
        simd_width,
        ..ExecConfig::default()
    });
    let [nx, ny, nz] = [20usize, 5, 20];
    let pitch = 1.5f32;
    let half_x = nx as f32 * pitch * 0.5;
    let half_z = nz as f32 * pitch * 0.5;
    let floor_extent = det_max(half_x, half_z) + 20.0;
    let mut ground_shape = ShapeDef::new(Shape::cuboid(floor_extent, 0.5, floor_extent));
    ground_shape.material.friction = 0.8;
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ground_shape,
        ))
        .unwrap();

    let box_shape = Shape::cuboid(0.5, 0.5, 0.5);
    let mut ids = Vec::with_capacity(nx * ny * nz);
    for iy in 0..ny {
        let shift = if iy.is_multiple_of(2) { 0.0 } else { 0.25 };
        for iz in 0..nz {
            for ix in 0..nx {
                let x = ix as f32 * pitch - half_x + shift;
                let y = 1.0 + iy as f32 * pitch;
                let z = iz as f32 * pitch - half_z + shift;
                let mut sdef = ShapeDef::new(box_shape.clone());
                sdef.material.friction = 0.6;
                let id = world
                    .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(x, y, z), sdef))
                    .unwrap();
                ids.push(id);
            }
        }
    }
    (world, ids)
}

fn print_row(label: &str, r: &BenchReport) {
    println!(
        "{label:<44} mean={:7.3} ms  p50={:7.3} ms  p99={:7.3} ms  max={:7.3} ms  pairs={:4}  pts={:5}  pts/pair={:.2}  wide={}({})  hash=0x{:016x}",
        r.mean_ms,
        r.p50_ms,
        r.p99_ms,
        r.max_ms,
        r.touching_pairs,
        r.total_points,
        r.pts_per_pair,
        r.used_wide,
        r.wide_constraints,
        r.hash,
    );
}

#[test]
#[ignore = "release throughput benchmark; run with --release --features parallel -- --ignored --nocapture"]
fn planar_budget_2k() {
    print_host_header();

    // 1. Planar 2K columns (apples-to-apples ~2,000 contact pairs with bench_boxes::boxes_2k).
    let (w, ids) = build_planar_2k_columns(Mode::Fast, true, 1, SimdWidth::Auto);
    let p2k_w1 = measure_world(w, &ids, 1);
    assert!(p2k_w1.used_wide, "planar Fast wide w=1 MUST use the wide solver");
    assert!(p2k_w1.wide_constraints > 0, "wide_constraints must be > 0");
    assert!(p2k_w1.pts_per_pair <= 2.001, "planar pts/pair must be <= 2.0");
    print_row("planar_2k_cols  Fast+wide(Auto)  w=1", &p2k_w1);

    let (w, ids) = build_planar_2k_columns(Mode::Fast, true, 4, SimdWidth::Auto);
    let p2k_w4 = measure_world(w, &ids, 4);
    assert!(p2k_w4.used_wide && p2k_w4.wide_constraints > 0);
    assert_eq!(p2k_w4.hash, p2k_w1.hash, "wide w=4 hash must match wide w=1");
    print_row("planar_2k_cols  Fast+wide(Auto)  w=4", &p2k_w4);

    let (w, ids) = build_planar_2k_columns(Mode::Fast, true, 8, SimdWidth::Auto);
    let p2k_w8 = measure_world(w, &ids, 8);
    assert!(p2k_w8.used_wide && p2k_w8.wide_constraints > 0);
    assert_eq!(p2k_w8.hash, p2k_w1.hash, "wide w=8 hash must match wide w=1");
    print_row("planar_2k_cols  Fast+wide(Auto)  w=8", &p2k_w8);

    let (w, ids) = build_planar_2k_columns(Mode::Fast, false, 1, SimdWidth::Scalar4);
    let p2k_fast_scalar = measure_world(w, &ids, 1);
    assert!(!p2k_fast_scalar.used_wide && p2k_fast_scalar.wide_constraints == 0);
    print_row("planar_2k_cols  Fast+scalar      w=1", &p2k_fast_scalar);

    let (w, ids) = build_planar_2k_columns(Mode::Strict, false, 1, SimdWidth::Scalar4);
    let p2k_strict = measure_world(w, &ids, 1);
    assert!(!p2k_strict.used_wide && p2k_strict.wide_constraints == 0);
    assert_eq!(
        p2k_strict.hash, p2k_fast_scalar.hash,
        "planar Strict must match Fast scalar bit-for-bit"
    );
    print_row("planar_2k_cols  Strict+scalar    w=1", &p2k_strict);

    // 2. Planar 2K dense walled pile (`50 x 40` with side walls).
    let (w, ids) = build_planar_2k_walled_pile(Mode::Fast, true, 1, SimdWidth::Auto);
    let pile_w1 = measure_world(w, &ids, 1);
    assert!(pile_w1.used_wide && pile_w1.wide_constraints > 0);
    assert!(pile_w1.pts_per_pair <= 2.001);
    print_row("planar_2k_pile  Fast+wide(Auto)  w=1", &pile_w1);

    let (w, ids) = build_planar_2k_walled_pile(Mode::Fast, true, 4, SimdWidth::Auto);
    let pile_w4 = measure_world(w, &ids, 4);
    assert!(pile_w4.used_wide && pile_w4.wide_constraints > 0);
    assert_eq!(pile_w4.hash, pile_w1.hash);
    print_row("planar_2k_pile  Fast+wide(Auto)  w=4", &pile_w4);

    let (w, ids) = build_planar_2k_walled_pile(Mode::Strict, false, 1, SimdWidth::Scalar4);
    let pile_strict = measure_world(w, &ids, 1);
    assert!(!pile_strict.used_wide);
    print_row("planar_2k_pile  Strict+scalar    w=1", &pile_strict);

    // 3. Same-session 3D `boxes_2k` reference for exact cross-host ratio (§ 8.2).
    let (w, ids) = build_3d_boxes_2k(Mode::Fast, true, 1, SimdWidth::Auto);
    let b3d_w1 = measure_world(w, &ids, 1);
    assert!(b3d_w1.used_wide && b3d_w1.wide_constraints > 0);
    print_row("3d_boxes_2k     Fast+wide(Auto)  w=1", &b3d_w1);

    let (w, ids) = build_3d_boxes_2k(Mode::Fast, true, 4, SimdWidth::Auto);
    let b3d_w4 = measure_world(w, &ids, 4);
    assert!(b3d_w4.used_wide && b3d_w4.wide_constraints > 0);
    print_row("3d_boxes_2k     Fast+wide(Auto)  w=4", &b3d_w4);

    let (w, ids) = build_3d_boxes_2k(Mode::Strict, false, 1, SimdWidth::Scalar4);
    let b3d_strict = measure_world(w, &ids, 1);
    assert!(!b3d_strict.used_wide);
    print_row("3d_boxes_2k     Strict+scalar    w=1", &b3d_strict);

    println!(
        "RATIOS (planar_2k_cols / 3d_boxes_2k): Fast+wide w=1: {:.3}x ({} pts vs {} pts) | Fast+wide w=4: {:.3}x | Strict+scalar w=1: {:.3}x",
        p2k_w1.mean_ms / b3d_w1.mean_ms,
        p2k_w1.total_points,
        b3d_w1.total_points,
        p2k_w4.mean_ms / b3d_w4.mean_ms,
        p2k_strict.mean_ms / b3d_strict.mean_ms,
    );
}

/// Scalar comparison independent of wide-solver row integration.
#[test]
#[ignore = "release scalar throughput benchmark; run with --release -- --ignored --nocapture"]
fn planar_budget_2k_scalar() {
    print_host_header();
    let (world, ids) = build_planar_2k_columns(Mode::Fast, false, 1, SimdWidth::Scalar4);
    let planar_fast = measure_world(world, &ids, 1);
    assert!(!planar_fast.used_wide && planar_fast.wide_constraints == 0);
    assert!(planar_fast.touching_pairs > 0 && planar_fast.pts_per_pair <= 2.0);
    print_row("planar_2k_cols  Fast+scalar      w=1", &planar_fast);
    let (world, ids) = build_planar_2k_columns(Mode::Strict, false, 1, SimdWidth::Scalar4);
    let planar_strict = measure_world(world, &ids, 1);
    assert!(!planar_strict.used_wide && planar_strict.wide_constraints == 0);
    assert_eq!(planar_fast.hash, planar_strict.hash);
    print_row("planar_2k_cols  Strict+scalar    w=1", &planar_strict);
    let (world, ids) = build_planar_2k_walled_pile(Mode::Strict, false, 1, SimdWidth::Scalar4);
    let pile = measure_world(world, &ids, 1);
    assert!(!pile.used_wide && pile.wide_constraints == 0);
    assert!(pile.touching_pairs > 0 && pile.pts_per_pair <= 2.0);
    print_row("planar_2k_pile  Strict+scalar    w=1", &pile);
    let (world, ids) = build_3d_boxes_2k(Mode::Fast, false, 1, SimdWidth::Scalar4);
    let reference_fast = measure_world(world, &ids, 1);
    print_row("3d_boxes_2k     Fast+scalar      w=1", &reference_fast);
    let (world, ids) = build_3d_boxes_2k(Mode::Strict, false, 1, SimdWidth::Scalar4);
    let reference_strict = measure_world(world, &ids, 1);
    print_row("3d_boxes_2k     Strict+scalar    w=1", &reference_strict);
    println!(
        "SCALAR RATIOS planar/3D: Fast {:.3}x, Strict {:.3}x; points {} / {}",
        planar_fast.mean_ms / reference_fast.mean_ms,
        planar_strict.mean_ms / reference_strict.mean_ms,
        planar_strict.total_points,
        reference_strict.total_points,
    );
}

/// Trace separate passes so subscriber overhead does not contaminate budget measurements.
#[test]
#[ignore = "release phase profiling; run with --release -- --ignored --nocapture"]
fn planar_budget_2k_profile() {
    print_host_header();
    for (pile, wide) in [(false, false), (true, false), (false, true), (true, true)] {
        let mode = if wide { Mode::Fast } else { Mode::Strict };
        let width = if wide { SimdWidth::Auto } else { SimdWidth::Scalar4 };
        let (mut world, _) = if pile {
            build_planar_2k_walled_pile(mode, wide, 1, width)
        } else {
            build_planar_2k_columns(mode, wide, 1, width)
        };
        let timer = planar_timer::SpanTimer::default();
        tracing::subscriber::with_default(timer.clone(), || {
            for _ in 0..STEPS {
                world.step(DT);
            }
        });
        assert_eq!(world.last_step_used_wide_solver(), wide);
        assert_eq!(world.last_wide_constraints() > 0, wide);
        for phase in ["step", "pairs", "collide", "solve", "finalize"] {
            println!(
                "PROFILE pile={pile} wide={wide} {phase} mean={:.3} ms",
                timer.avg_us(&format!("phys_core.{phase}")) / 1000.0
            );
        }
    }
}
