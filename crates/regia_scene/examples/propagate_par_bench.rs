// SPDX-License-Identifier: MPL-2.0
//! Transform propagation benchmark (ADR-16261): 200 and 400 root hierarchies with 16 descendants
//! each (depth 3: root -> 4 sub-assemblies -> 3 leaves each = 17 nodes/root), at 10%, 50% and
//! 100% dirty fractions, reporting median and p95 milliseconds per update for the serial reference
//! and for 1, 2, 4 and 8 parallel workers, plus a bit-exact state digest that must agree across
//! every variant of a case.
//!
//! Run: `cargo run --release -p regia_scene --example propagate_par_bench [-- --workers 1,2,4]`.

use std::time::Instant;

use regia_core::math::{Quat, Vec3};
use regia_core::tasks::TaskPool;
use regia_ecs::prelude::*;
use regia_scene::components::{InheritedVisibility, Visibility};
use regia_scene::propagate::{
    PropagationCache, PropagationMode, PropagationParallelConfig, propagate_transforms_serial,
    propagate_transforms_with_pool,
};
use regia_scene::{GlobalTransform, PreviousGlobalTransform, Transform};

const WARMUP_FRAMES: usize = 10;
const MEASURED_FRAMES: usize = 200;

struct BenchScene {
    world: World,
    roots: Vec<Entity>,
    turrets: Vec<Entity>,
    all_nodes: Vec<Entity>,
}

fn build_scene(root_count: usize, mode: PropagationMode) -> BenchScene {
    let mut world = World::new();
    world.insert_resource(mode);
    let mut roots = Vec::with_capacity(root_count);
    let mut turrets = Vec::with_capacity(root_count);
    let mut all_nodes = Vec::with_capacity(root_count * 17);

    for i in 0..root_count {
        let angle = (i as f32) * 0.031_25;
        let root = world
            .spawn((
                Transform {
                    translation: Vec3::new((i % 20) as f32 * 8.0, 0.0, (i / 20) as f32 * 8.0),
                    rotation: Quat::from_rotation_y(angle),
                    scale: Vec3::ONE,
                },
                Visibility::Inherited,
            ))
            .id();
        roots.push(root);
        all_nodes.push(root);

        for sub in 0..4usize {
            let sub_entity = world
                .spawn((
                    Transform {
                        translation: Vec3::new((sub as f32 - 1.5) * 0.75, 0.5, 0.0),
                        rotation: Quat::from_rotation_x(sub as f32 * 0.1),
                        scale: Vec3::ONE,
                    },
                    Visibility::Inherited,
                    ChildOf(root),
                ))
                .id();
            if sub == 0 {
                turrets.push(sub_entity);
            }
            all_nodes.push(sub_entity);

            for leaf in 0..3usize {
                let leaf_entity = world
                    .spawn((
                        Transform {
                            translation: Vec3::new(0.0, 0.25 * (leaf as f32 + 1.0), 0.35),
                            rotation: Quat::from_rotation_z(leaf as f32 * 0.05),
                            scale: Vec3::splat(0.95),
                        },
                        Visibility::Inherited,
                        ChildOf(sub_entity),
                    ))
                    .id();
                all_nodes.push(leaf_entity);
            }
        }
    }

    // Initial propagation + settle frame so every entity is resolved before measurement.
    propagate_transforms_serial(&mut world);
    propagate_transforms_serial(&mut world);

    BenchScene {
        world,
        roots,
        turrets,
        all_nodes,
    }
}

fn mutate_dirty(scene: &mut BenchScene, dirty_pct: usize, frame: usize) {
    let dirty_count = (scene.roots.len() * dirty_pct)
        .div_ceil(100)
        .min(scene.roots.len());
    let dt = (frame as f32 + 1.0) * 0.016_666_7;
    for i in 0..dirty_count {
        let root = scene.roots[i];
        if let Some(mut tf) = scene.world.get_mut::<Transform>(root) {
            tf.translation.x += 0.125;
            tf.translation.z += 0.0625;
            tf.rotation = Quat::from_rotation_y((i as f32) * 0.031_25 + dt);
        }
        let turret = scene.turrets[i];
        if let Some(mut tf) = scene.world.get_mut::<Transform>(turret) {
            tf.rotation = Quat::from_rotation_y(dt * 0.5);
        }
    }
}

fn digest_world(scene: &BenchScene) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bits: u32| {
        *h ^= u64::from(bits);
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for &entity in &scene.all_nodes {
        if let Some(g) = scene.world.get::<GlobalTransform>(entity) {
            for v in g.0.matrix3.to_cols_array() {
                mix(&mut hash, v.to_bits());
            }
            for v in g.0.translation.to_array() {
                mix(&mut hash, v.to_bits());
            }
        }
        if let Some(p) = scene.world.get::<PreviousGlobalTransform>(entity) {
            for v in p.0.matrix3.to_cols_array() {
                mix(&mut hash, v.to_bits());
            }
            for v in p.0.translation.to_array() {
                mix(&mut hash, v.to_bits());
            }
        }
        if let Some(v) = scene.world.get::<InheritedVisibility>(entity) {
            mix(&mut hash, u32::from(v.0));
        }
    }
    hash
}

/// One propagation variant: the serial reference, or the parallel walk capped at `n` workers.
#[derive(Clone, Copy)]
enum Variant {
    Serial,
    Workers(usize),
}

impl Variant {
    fn label(self) -> String {
        match self {
            Variant::Serial => "serial".to_string(),
            Variant::Workers(n) => n.to_string(),
        }
    }

    fn run(self, world: &mut World, pool: &TaskPool) {
        match self {
            Variant::Serial => propagate_transforms_serial(world),
            Variant::Workers(n) => propagate_transforms_with_pool(
                world,
                pool,
                PropagationParallelConfig {
                    min_dirty_roots: 1,
                    min_nodes: 1,
                    max_workers: Some(n),
                },
            ),
        }
    }
}

struct Sample {
    p50: f64,
    p95: f64,
    hash: u64,
    recomputed: usize,
    workers_used: usize,
    path: &'static str,
    mark_p50: f64,
    walk_p50: f64,
    settle_p50: f64,
    writeback_p50: f64,
    loadavg: String,
}

/// The 1, 5 and 15 minute load averages once the measured frames have finished.
fn host_loadavg() -> String {
    let text = regia_test_utils::regia::platform::procfs::load_average().unwrap_or_default();
    let mut parts = text.split_whitespace();
    match (parts.next(), parts.next(), parts.next()) {
        (Some(one), Some(five), Some(fifteen)) => format!("{one} {five} {fifteen}"),
        _ => "n/a".to_string(),
    }
}

fn median(samples: &[f64]) -> f64 {
    samples[samples.len() / 2]
}

fn measure(
    root_count: usize,
    dirty_pct: usize,
    mode: PropagationMode,
    variant: Variant,
    pool: &TaskPool,
) -> Sample {
    let mut scene = build_scene(root_count, mode);
    for frame in 0..WARMUP_FRAMES {
        mutate_dirty(&mut scene, dirty_pct, frame);
        variant.run(&mut scene.world, pool);
    }
    let mut samples_ms = Vec::with_capacity(MEASURED_FRAMES);
    let mut mark_ms = Vec::with_capacity(MEASURED_FRAMES);
    let mut walk_ms = Vec::with_capacity(MEASURED_FRAMES);
    let mut settle_ms = Vec::with_capacity(MEASURED_FRAMES);
    let mut writeback_ms = Vec::with_capacity(MEASURED_FRAMES);
    for frame in WARMUP_FRAMES..(WARMUP_FRAMES + MEASURED_FRAMES) {
        mutate_dirty(&mut scene, dirty_pct, frame);
        let t0 = Instant::now();
        variant.run(&mut scene.world, pool);
        samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        let cache = scene.world.resource::<PropagationCache>();
        mark_ms.push(cache.last_run_mark_ms());
        walk_ms.push(cache.last_run_walk_ms());
        settle_ms.push(cache.last_run_settle_ms());
        writeback_ms.push(cache.last_run_writeback_ms());
    }
    let loadavg = host_loadavg();
    samples_ms.sort_by(f64::total_cmp);
    mark_ms.sort_by(f64::total_cmp);
    walk_ms.sort_by(f64::total_cmp);
    settle_ms.sort_by(f64::total_cmp);
    writeback_ms.sort_by(f64::total_cmp);
    let (recomputed, workers_used, path) = {
        let cache = scene.world.resource::<PropagationCache>();
        (
            cache.last_run().recomputed,
            cache.last_run_workers(),
            cache.last_run_path(),
        )
    };
    Sample {
        p50: median(&samples_ms),
        p95: samples_ms[((samples_ms.len() - 1) as f64 * 0.95) as usize],
        recomputed,
        workers_used,
        path,
        mark_p50: median(&mark_ms),
        walk_p50: median(&walk_ms),
        settle_p50: median(&settle_ms),
        writeback_p50: median(&writeback_ms),
        hash: digest_world(&scene),
        loadavg,
    }
}

/// Worker counts from `--workers 1,2,4` (default 1, 2, 4 and 8). The serial reference always runs
/// first; the pool is sized to the largest count so no worker shares a pool thread.
fn worker_counts() -> Vec<usize> {
    let args: Vec<String> = std::env::args().collect();
    let list = args
        .iter()
        .position(|arg| arg == "--workers")
        .and_then(|at| args.get(at + 1));
    let Some(list) = list else {
        return vec![1, 2, 4, 8];
    };
    let counts: Vec<usize> = list
        .split(',')
        .filter_map(|part| part.trim().parse().ok())
        .filter(|&count| count > 0)
        .collect();
    if counts.is_empty() {
        eprintln!("--workers takes a comma-separated list of counts, for example 1,2,4");
        std::process::exit(2);
    }
    counts
}

fn main() {
    let counts = worker_counts();
    let threads = counts.iter().copied().max().unwrap_or(1);
    let pool = bevy_tasks::TaskPoolBuilder::new().num_threads(threads).build();
    let variants: Vec<Variant> = std::iter::once(Variant::Serial)
        .chain(counts.iter().map(|&count| Variant::Workers(count)))
        .collect();
    let mut mismatches = 0usize;
    println!(
        "| mode | roots | nodes | dirty% | workers | used | path | median_ms | p95_ms | mark_ms | walk_ms | settle_ms | writeback_ms | recomputed | digest | loadavg |"
    );
    println!("|---|---:|---:|---:|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---|---|");
    for mode in [PropagationMode::Snapshot, PropagationMode::ChangeTicks] {
        let mode_name = match mode {
            PropagationMode::ChangeTicks => "change_ticks",
            PropagationMode::Snapshot => "snapshot",
        };
        for &roots in &[200usize, 400usize] {
            let nodes = roots * 17;
            for &dirty_pct in &[10usize, 50usize, 100usize] {
                let mut reference = None;
                for &variant in &variants {
                    let s = measure(roots, dirty_pct, mode, variant, &pool);
                    let reference_hash = *reference.get_or_insert(s.hash);
                    let flag = if s.hash == reference_hash {
                        ""
                    } else {
                        mismatches += 1;
                        " MISMATCH"
                    };
                    println!(
                        "| {mode_name} | {roots} | {nodes} | {dirty_pct}% | {} | {} | {} | {:.4} | {:.4} | {:.4} | {:.4} | {:.4} | {:.4} | {} | {:016x}{flag} | {} |",
                        variant.label(),
                        s.workers_used,
                        s.path,
                        s.p50,
                        s.p95,
                        s.mark_p50,
                        s.walk_p50,
                        s.settle_p50,
                        s.writeback_p50,
                        s.recomputed,
                        s.hash,
                        s.loadavg,
                    );
                }
            }
        }
    }
    if mismatches > 0 {
        eprintln!("{mismatches} digest mismatches against the serial reference");
        std::process::exit(1);
    }
}
