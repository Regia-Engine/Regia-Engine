// SPDX-License-Identifier: MPL-2.0
//! Joint/mesh throughput and fixed-step convergence controls for contact routing.

#![allow(clippy::expect_used)]

#[path = "support/threads.rs"]
mod threads;

use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::geom::mesh::{Mesh, MeshData, MeshDef};
use regia_phys_core::joint::JointProfile;
use regia_phys_core::ragdoll::RagdollSettings;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, DetMath, ExecConfig, Mode, PinnedLibm, Shape, ShapeDef, StateHash, Vec3,
    World, WorldDef,
};
use std::sync::Arc;

const DT: f32 = 1.0 / 60.0;

#[derive(Clone, Copy, Debug)]
enum Scene {
    Ragdolls,
    MeshBoxes,
    Stack,
}

fn scene(kind: Scene, mode: Mode, overflow: bool, workers: usize) -> (World, Vec<BodyId>) {
    threads::register();
    let mut world = World::new(WorldDef {
        mode,
        force_overflow: overflow,
        enable_sleep: false,
        substeps: if matches!(kind, Scene::Ragdolls) {
            JointProfile::JOINT_HEAVY.substeps as usize
        } else {
            4
        },
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        worker_count: workers,
        ..ExecConfig::default()
    });
    let floor = if matches!(kind, Scene::MeshBoxes) {
        let mut grid = MeshData::create_grid(40, 40, 1.0, 1, true).expect("mesh");
        // A central depression gives the box over it distinct contact normals on one mesh body.
        grid.vertices[20 * 41 + 20].y = -0.2;
        let indices: Vec<_> = grid
            .triangles
            .iter()
            .flat_map(|t| [t.index1, t.index2, t.index3])
            .collect();
        let mesh = MeshData::build(&MeshDef::new(&grid.vertices, &indices)).expect("folded mesh");
        Shape::mesh(Mesh::from_data(Arc::new(mesh)))
    } else {
        Shape::cuboid(40.0, 0.5, 40.0)
    };
    let height = if matches!(kind, Scene::MeshBoxes) {
        0.0
    } else {
        -0.5
    };
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, height, 0.0),
            ShapeDef::new(floor),
        ))
        .expect("floor");
    let mut ids = Vec::new();
    match kind {
        Scene::Ragdolls => {
            for i in 0..30 {
                let layer = i / 6;
                let slot = i % 6;
                let origin = Vec3::new(
                    (slot % 3) as f32 * 1.4 - 1.4,
                    0.5 + layer as f32 * 2.0,
                    (slot / 3) as f32 * 1.4 - 0.7,
                );
                let ragdoll = RagdollSettings::humanoid(origin, JointProfile::JOINT_HEAVY)
                    .create_ragdoll(&mut world, i)
                    .expect("ragdoll");
                if i.is_multiple_of(3) {
                    world.set_hit_events_enabled(ragdoll.body_ids()[0], true);
                }
                ids.extend_from_slice(ragdoll.body_ids());
            }
        }
        Scene::MeshBoxes | Scene::Stack => {
            let (width, height) = if matches!(kind, Scene::Stack) {
                (1, 12)
            } else {
                (20, 5)
            };
            for y in 0..height {
                for z in 0..width {
                    for x in 0..width {
                        let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
                        shape.material.friction = 0.6;
                        // The stack's middle row needs the scalar hit-event store.
                        shape.enable_hit_events = matches!(kind, Scene::Stack) && y == 5;
                        let position = Vec3::new(
                            (x as f32 - width as f32 * 0.5) * 1.5,
                            0.49 + y as f32 * 1.05,
                            (z as f32 - width as f32 * 0.5) * 1.5,
                        );
                        ids.push(
                            world
                                .create_body(&BodyDef::new(BodyType::Dynamic, position, shape))
                                .expect("box"),
                        );
                    }
                }
            }
        }
    }
    (world, ids)
}

fn metrics(world: &World, ids: &[BodyId]) -> (f32, f32, f32) {
    let speed_sq = ids
        .iter()
        .map(|&id| world.linear_velocity(id).length_squared())
        .sum::<f32>();
    let min_y = ids
        .iter()
        .map(|&id| world.position(id).y)
        .fold(f32::INFINITY, det_min);
    let mut penetration = 0.0f32;
    for contact in world.contacts().filter(|contact| contact.touching) {
        for manifold in contact.manifolds {
            for point in manifold.points.iter().take(manifold.point_count) {
                penetration = det_max(penetration, -point.separation);
            }
        }
    }
    (PinnedLibm.sqrt(speed_sq / ids.len() as f32), min_y, penetration)
}

#[test]
#[ignore = "fixed-step routing/convergence measurement"]
fn same_color_and_overflow_convergence() {
    for kind in [Scene::Stack, Scene::Ragdolls] {
        for overflow in [false, true] {
            let (mut world, ids) = scene(kind, Mode::Strict, overflow, 1);
            for step in 1..=600 {
                world.step(DT);
                if [60, 180, 600].contains(&step) {
                    let (speed, min_y, penetration) = metrics(&world, &ids);
                    println!(
                        "CONVERGENCE {kind:?} overflow={overflow} step={step} rms_speed={speed:.8} min_y={min_y:.8} max_manifold_penetration={penetration:.8}"
                    );
                }
            }
            world.validate().expect("world invariants");
            assert!(ids.iter().all(|&id| world.position(id).is_finite()));
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "wall-clock measurement never affects simulation"
)]
fn time_scene(kind: Scene, mode: Mode, workers: usize) -> u64 {
    let (mut world, ids) = scene(kind, mode, false, workers);
    for _ in 0..60 {
        world.step(DT);
    }
    let mut times = Vec::with_capacity(600);
    for _ in 0..600 {
        let start = std::time::Instant::now();
        world.step(DT);
        times.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    let stats = world.last_solve_stats();
    let (speed, min_y, penetration) = metrics(&world, &ids);
    let multiple_manifolds = world
        .contacts()
        .filter(|c| c.touching && c.manifolds.len() > 1)
        .count();
    if matches!(kind, Scene::MeshBoxes) {
        assert!(
            multiple_manifolds > 0,
            "mesh benchmark must exercise several manifolds per contact"
        );
        assert!(stats.scalar_rows > 0 && stats.wide_rows > 0);
    }
    println!(
        "CORE_EXTRA {kind:?} mode={mode:?} workers={workers} p50_ms={:.6} p99_ms={:.6} wide_rows={} scalar_rows={} multi_contacts={multiple_manifolds} rms_speed={speed:.8} min_y={min_y:.8} max_manifold_penetration={penetration:.8}",
        times[299], times[593], stats.wide_rows, stats.scalar_rows
    );
    world.validate().expect("world invariants");
    assert!(ids.iter().all(|&id| world.position(id).is_finite()));
    world.state_hash()
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn joints_and_mesh_throughput() {
    for kind in [Scene::Ragdolls, Scene::MeshBoxes] {
        let strict = time_scene(kind, Mode::Strict, 1);
        for workers in [1, 4, 8] {
            assert_eq!(
                strict,
                time_scene(kind, Mode::Fast, workers),
                "{kind:?}, {workers} workers"
            );
        }
    }
}
