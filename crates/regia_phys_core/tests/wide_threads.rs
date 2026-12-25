// SPDX-License-Identifier: MPL-2.0
//! Wide SIMD and multi-threaded determinism acceptance suite.
//!
//! Verifies that on every golden scene (`mixed_scene`, `kinematic_scene`, `stack_20`) plus a
//! multi-block 200-box pile, [`Mode::Fast`] at worker counts `1, 2, 4, 8, 16` and lane widths `4`
//! and `8` (`Scalar4`, `Scalar8`, `W4`, `W8`, `Auto`) produces the exact state hash of the
//! single-worker `Scalar4` Fast run at EVERY step, that [`Mode::Strict`] never calls any task
//! executor and ignores [`ExecConfig`], that [`ExecConfig`] is not state, and that
//! [`WorldDef::force_overflow`] stays stable and deterministic.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::mesh::{Mesh, MeshData};
use regia_phys_core::linalg::Transform;
use regia_phys_core::narrow::{Capsule, Sphere};
use regia_phys_core::{
    BodyDef, BodyType, ExecConfig, Mode, Quaternion, SerialExecutor, Shape, ShapeDef, SimdWidth, StateHash,
    TaskExecutor, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;
const WORKER_COUNTS: [usize; 5] = [1, 2, 4, 8, 16];
const ALL_WIDTHS: [SimdWidth; 5] = [
    SimdWidth::Scalar4,
    SimdWidth::Scalar8,
    SimdWidth::W4,
    SimdWidth::W8,
    SimdWidth::Auto,
];

/// Scoped OS-thread executor for testing arbitrary worker counts (`1..=16`) even without the
/// optional `parallel` feature.
struct ScopedExecutor {
    max_workers: usize,
}

impl TaskExecutor for ScopedExecutor {
    fn max_concurrency(&self) -> usize {
        self.max_workers
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        let actual = worker_count.clamp(1, self.max_workers);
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

/// Executor that panics if invoked: proves [`Mode::Strict`] never calls into any task pool.
struct PanickingExecutor;

impl TaskExecutor for PanickingExecutor {
    fn max_concurrency(&self) -> usize {
        16
    }

    fn run_workers(&self, _worker_count: usize, _f: &(dyn Fn(usize) + Sync)) {
        panic!("Mode::Strict must never invoke a TaskExecutor");
    }
}

fn build_mixed_scene(def: WorldDef) -> World {
    let mut world = World::new(def);
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();

    let r = 0.5;
    let layer_height = core::f32::consts::FRAC_1_SQRT_2;
    for layer in 0..5 {
        let n = 5 - layer;
        let y = r + layer as f32 * layer_height;
        let off = -0.5 * (n as f32 - 1.0);
        for i in 0..n {
            for k in 0..n {
                let mut def = BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(off + i as f32, y, off + k as f32),
                    ShapeDef::new(Shape::Sphere(Sphere {
                        center: Vec3::ZERO,
                        radius: r,
                    })),
                );
                def.shape.material.rolling_resistance = 0.2;
                world.create_body(&def).unwrap();
            }
        }
    }
    for k in 0..8 {
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(6.0 + 0.2 * k as f32, 1.0 + 1.1 * k as f32, 0.1 * k as f32),
            ShapeDef::new(Shape::Capsule(Capsule {
                center1: Vec3::new(0.0, -0.5, 0.0),
                center2: Vec3::new(0.0, 0.5, 0.0),
                radius: 0.3,
            })),
        );
        def.rotation = Quaternion {
            v: Vec3::new(0.0, 0.0, 0.707_106_77),
            s: 0.707_106_77,
        };
        def.angular_velocity = Vec3::new(0.0, 0.3 * k as f32, 0.0);
        world.create_body(&def).unwrap();
    }
    let mut ball = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-6.0, 4.0, 0.0),
        ShapeDef::new(Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        })),
    );
    ball.shape.material.restitution = 0.6;
    ball.linear_velocity = Vec3::new(1.5, 0.0, 0.0);
    world.create_body(&ball).unwrap();

    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(-3.0, 0.0, 3.0),
            ShapeDef::new(Shape::Sphere(Sphere {
                center: Vec3::ZERO,
                radius: 1.0,
            })),
        ))
        .unwrap();
    for k in 0..4 {
        world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(-3.0 + 0.1 * k as f32, 2.0 + 1.2 * k as f32, 3.0),
                ShapeDef::new(Shape::Sphere(Sphere {
                    center: Vec3::ZERO,
                    radius: 0.45,
                })),
            ))
            .unwrap();
    }
    world
}

fn build_kinematic_scene(def: WorldDef) -> World {
    let mut world = World::new(def);
    let plane_def = |bt, p| BodyDef::new(bt, p, ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)));
    let sphere_def = |bt, p, r| {
        BodyDef::new(
            bt,
            p,
            ShapeDef::new(Shape::Sphere(Sphere {
                center: Vec3::ZERO,
                radius: r,
            })),
        )
    };

    // Carry scene at x0 = -10.
    let mut plane = plane_def(BodyType::Kinematic, Vec3::new(-10.0, 0.0, 0.0));
    plane.linear_velocity = Vec3::new(1.0, 0.0, 0.0);
    plane.shape.material.friction = 0.6;
    world.create_body(&plane).unwrap();
    let mut cap = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-10.0, 0.25, 0.0),
        ShapeDef::new(Shape::Capsule(Capsule {
            center1: Vec3::new(-0.5, 0.0, 0.0),
            center2: Vec3::new(0.5, 0.0, 0.0),
            radius: 0.25,
        })),
    );
    cap.shape.material.friction = 0.6;
    world.create_body(&cap).unwrap();

    // Lift scene at x0 = 0.
    let lift_plane = world
        .create_body(&plane_def(BodyType::Kinematic, Vec3::ZERO))
        .unwrap();
    world.set_linear_velocity(lift_plane, Vec3::new(0.0, 1.0, 0.0));
    for k in 0..5 {
        world
            .create_body(&sphere_def(
                BodyType::Dynamic,
                Vec3::new(0.0, 0.5 + k as f32, 0.0),
                0.5,
            ))
            .unwrap();
    }

    // Push scene at x0 = 10.
    let mut pusher = sphere_def(BodyType::Kinematic, Vec3::new(10.0, 0.5, 0.0), 0.5);
    pusher.linear_velocity = Vec3::new(2.0, 0.0, 0.0);
    pusher.angular_velocity = Vec3::new(0.0, 0.0, -4.0);
    world.create_body(&pusher).unwrap();
    world
        .create_body(&plane_def(BodyType::Static, Vec3::new(10.0, 0.0, 0.0)))
        .unwrap();
    for i in 0..3 {
        for k in 0..3 {
            let p = Vec3::new(15.0 + i as f32, 0.5, k as f32 - 1.0);
            world.create_body(&sphere_def(BodyType::Dynamic, p, 0.5)).unwrap();
        }
    }
    world
        .create_body(&sphere_def(
            BodyType::Dynamic,
            Vec3::new(15.5, 0.5 + core::f32::consts::FRAC_1_SQRT_2, -0.5),
            0.5,
        ))
        .unwrap();
    world
}

fn build_stack_20(def: WorldDef) -> World {
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..def
    });
    let mut ys = vec![-0.5f32];
    for i in 0..20 {
        ys.push(0.5 + i as f32 * 0.999 - 0.001);
    }
    for (i, &y) in ys.iter().enumerate() {
        let bt = if i == 0 {
            BodyType::Static
        } else {
            BodyType::Dynamic
        };
        let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
        shape.density = 1000.0;
        shape.material.friction = 0.6;
        world
            .create_body(&BodyDef::new(bt, Vec3::new(0.0, y, 0.0), shape))
            .unwrap();
    }
    world
}

/// A 5×8×5 pile for comparing the same small step across worker counts.
fn build_box_pile_200(def: WorldDef) -> World {
    let mut world = World::new(def);
    let mut ground_shape = ShapeDef::new(Shape::cuboid(30.0, 0.5, 30.0));
    ground_shape.material.friction = 0.8;
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ground_shape,
        ))
        .unwrap();

    let pitch = 1.3;
    for y in 0..8 {
        let shift = if y % 2 == 1 { 0.25 } else { 0.0 };
        for x in 0..5 {
            for z in 0..5 {
                let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
                shape.density = 1000.0;
                shape.material.friction = 0.6;
                shape.material.restitution = if (x + y + z) % 7 == 0 { 0.3 } else { 0.0 };
                let p = Vec3::new(
                    (x as f32 - 2.0) * pitch + shift,
                    0.55 + y as f32 * 1.15,
                    (z as f32 - 2.0) * pitch + shift,
                );
                world
                    .create_body(&BodyDef::new(BodyType::Dynamic, p, shape))
                    .unwrap();
            }
        }
    }
    world
}

fn fast_world(build: impl Fn(WorldDef) -> World, worker_count: usize, simd_width: SimdWidth) -> World {
    let mut world = build(WorldDef {
        mode: Mode::Fast,
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        wide_solver: true,
        worker_count,
        simd_width,
        force_scalar_sat: false,
        ..ExecConfig::default()
    });
    world
}

/// The reference: the Fast step on one worker with the portable 4-wide scalar lanes.
fn record_reference_hashes(mut world: World, steps: usize) -> Vec<u64> {
    let mut hashes = Vec::with_capacity(steps);
    for _ in 0..steps {
        world.step_with(DT, &SerialExecutor);
        hashes.push(world.state_hash());
    }
    world.validate().unwrap();
    hashes
}

fn assert_matrix_matches_reference(
    scene_name: &str,
    build: impl Fn(WorldDef) -> World,
    steps: usize,
    widths: &[SimdWidth],
    workers: &[usize],
    executor: &dyn TaskExecutor,
) -> u64 {
    let reference = record_reference_hashes(fast_world(&build, 1, SimdWidth::Scalar4), steps);
    let final_hash = *reference.last().unwrap();

    for &simd_width in widths {
        for &worker_count in workers {
            let mut fast = fast_world(&build, worker_count, simd_width);
            for (step, &expected) in reference.iter().enumerate() {
                fast.step_with(DT, executor);
                let got = fast.state_hash();
                assert_eq!(
                    got,
                    expected,
                    "{scene_name}: Mode::Fast ({simd_width:?}, {worker_count} workers) diverged from the one-worker Scalar4 run at step {}",
                    step + 1
                );
            }
            fast.validate().unwrap();
        }
    }
    final_hash
}

#[test]
fn strict_never_invokes_task_executor() {
    let mut world = build_box_pile_200(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        wide_solver: true,
        worker_count: 16,
        simd_width: SimdWidth::W8,
        force_scalar_sat: false,
        ..ExecConfig::default()
    });
    for _ in 0..30 {
        world.step_with(DT, &PanickingExecutor);
    }
    world.validate().unwrap();
}

/// A Strict step is the scalar reference solver on one thread whatever the [`ExecConfig`], so the
/// Strict hash does not move with the execution settings.
#[test]
fn strict_ignores_exec_config() {
    let run = |exec: ExecConfig| {
        let mut world = build_mixed_scene(WorldDef {
            mode: Mode::Strict,
            ..WorldDef::default()
        });
        world.set_exec_config(exec);
        let mut hashes = Vec::with_capacity(120);
        for _ in 0..120 {
            world.step(DT);
            hashes.push(world.state_hash());
        }
        hashes
    };
    let default = run(ExecConfig::default());
    for exec in [
        ExecConfig {
            wide_solver: true,
            worker_count: 8,
            simd_width: SimdWidth::W8,
            force_scalar_sat: true,
            ..ExecConfig::default()
        },
        ExecConfig {
            wide_solver: true,
            worker_count: 4,
            simd_width: SimdWidth::Scalar4,
            force_scalar_sat: false,
            ..ExecConfig::default()
        },
    ] {
        assert_eq!(run(exec), default, "Strict hash moved with {exec:?}");
    }
}

/// [`ExecConfig`] is local: it changes neither the state hash nor the snapshot bytes, and a restored
/// world starts from the default.
#[test]
fn exec_config_is_not_state() {
    let mut a = build_box_pile_200(WorldDef {
        mode: Mode::Fast,
        ..WorldDef::default()
    });
    let mut b = build_box_pile_200(WorldDef {
        mode: Mode::Fast,
        ..WorldDef::default()
    });
    // Both worlds take the wide solver; only the worker count and SIMD width differ.
    a.set_exec_config(ExecConfig {
        wide_solver: true,
        ..ExecConfig::default()
    });
    let exec = ExecConfig {
        wide_solver: true,
        worker_count: 8,
        simd_width: SimdWidth::W4,
        force_scalar_sat: false,
        ..ExecConfig::default()
    };
    b.set_exec_config(exec);
    assert_eq!(b.exec_config(), exec);
    let pool = ScopedExecutor { max_workers: 8 };
    for _ in 0..10 {
        a.step_with(DT, &pool);
        b.step_with(DT, &pool);
    }
    assert_eq!(a.state_hash(), b.state_hash());
    let bytes_a = a.save_snapshot().unwrap();
    let bytes_b = b.save_snapshot().unwrap();
    assert_eq!(bytes_a, bytes_b);
    b.restore_snapshot(&bytes_b).unwrap();
    assert_eq!(
        b.exec_config(),
        exec,
        "restoring into a live world keeps its local settings"
    );
    let (_, restored) = World::restore_with_mode(&bytes_b, Mode::Fast).unwrap();
    assert_eq!(restored.exec_config(), ExecConfig::default());
}

/// Two- and three-part compounds and single boxes sliding over a wave mesh into static boxes, so the
/// steps create and drop child contacts, refresh mesh caches and sweep fast bodies.
fn build_terrain_scene(def: WorldDef) -> World {
    let mut world = World::new(def);
    let ground = MeshData::create_wave(24, 24, 1.0, 0.4, 0.11, 0.17).expect("wave mesh");
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::mesh(Mesh::from_data(Arc::new(ground)))),
        ))
        .unwrap();
    for i in 0..6 {
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(-7.5 + 3.0 * i as f32, 0.6, 1.5),
                ShapeDef::new(Shape::cuboid(0.4, 1.2, 0.4)),
            ))
            .unwrap();
    }
    for i in 0..36 {
        let (column, row) = (i % 6, i / 6);
        let part = |x: f32, y: f32| {
            CompoundChild::new(
                Shape::cuboid(0.3, 0.2, 0.3),
                Transform::from_translation(Vec3::new(x, y, 0.0)),
            )
        };
        let shape = match i % 3 {
            0 => Shape::cuboid(0.35, 0.25, 0.45),
            1 => Shape::compound(Compound::new(vec![part(-0.3, 0.0), part(0.3, 0.0)]).expect("two parts")),
            _ => Shape::compound(
                Compound::new(vec![part(-0.3, 0.0), part(0.3, 0.0), part(0.0, 0.35)]).expect("three parts"),
            ),
        };
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(
                -6.0 + 1.4 * column as f32,
                1.2 + 0.1 * row as f32,
                -6.0 + 1.3 * row as f32,
            ),
            ShapeDef::new(shape),
        );
        def.linear_velocity = Vec3::new(1.5 - 0.5 * column as f32, 0.0, 6.0 + row as f32);
        world.create_body(&def).unwrap();
    }
    world
}

/// With both thresholds at one contact every stage goes to the workers even in a small scene. Each
/// worker count gives the Strict hash at every step.
#[test]
fn low_thresholds_match_strict_at_every_worker_count() {
    for (name, build) in [
        ("terrain", build_terrain_scene as fn(WorldDef) -> World),
        ("mixed_scene", build_mixed_scene),
    ] {
        let mut strict = build(WorldDef {
            mode: Mode::Strict,
            ..WorldDef::default()
        });
        let start = strict.state_hash();
        let mut reference = Vec::with_capacity(240);
        for _ in 0..240 {
            strict.step(DT);
            reference.push(strict.state_hash());
        }
        assert!(strict.touching_contact_count() > 0);
        assert_ne!(reference[239], start);
        for workers in [1, 2, 4, 8] {
            let pool = ScopedExecutor { max_workers: workers };
            let mut world = build(WorldDef {
                mode: Mode::Fast,
                ..WorldDef::default()
            });
            world.set_exec_config(ExecConfig {
                worker_count: workers,
                min_parallel_collisions: 1,
                min_parallel_contacts: 1,
                ..ExecConfig::default()
            });
            for (step, &expected) in reference.iter().enumerate() {
                world.step_with(DT, &pool);
                assert_eq!(
                    world.state_hash(),
                    expected,
                    "{name}: {workers} workers diverged from Strict at step {}",
                    step + 1
                );
            }
        }
    }
}

/// Reading a clock between the stages fills [`World::stage_times`] and changes neither the state
/// hash nor the snapshot bytes.
#[test]
fn stage_clock_is_not_state() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TICKS: AtomicU64 = AtomicU64::new(0);
    fn ticks() -> u64 {
        TICKS.fetch_add(1, Ordering::Relaxed)
    }
    let mut plain = build_terrain_scene(WorldDef::default());
    let mut timed = build_terrain_scene(WorldDef::default());
    timed.set_stage_clock(Some(ticks));
    for _ in 0..30 {
        plain.step(DT);
        timed.step(DT);
    }
    let times = timed.stage_times();
    assert!(times.broadphase > 0 && times.narrowphase > 0 && times.solver > 0);
    assert!(times.finalize > 0 && times.events > 0);
    assert_eq!(plain.stage_times(), Default::default());
    assert_eq!(plain.state_hash(), timed.state_hash());
    assert_eq!(plain.save_snapshot().unwrap(), timed.save_snapshot().unwrap());
}

#[test]
fn mixed_scene_fast_matches_reference_every_step_all_widths_and_workers() {
    let exec = ScopedExecutor { max_workers: 16 };
    let hash = assert_matrix_matches_reference(
        "mixed_scene",
        build_mixed_scene,
        600,
        &ALL_WIDTHS,
        &WORKER_COUNTS,
        &exec,
    );
    println!(
        "PLATFORM LEGS: mixed_scene_fast_matches_reference_every_step_all_widths_and_workers {hash:#018x}"
    );
}

#[test]
fn kinematic_scene_fast_matches_reference_every_step_all_widths_and_workers() {
    let exec = ScopedExecutor { max_workers: 16 };
    let hash = assert_matrix_matches_reference(
        "kinematic_scene",
        build_kinematic_scene,
        600,
        &ALL_WIDTHS,
        &WORKER_COUNTS,
        &exec,
    );
    println!(
        "PLATFORM LEGS: kinematic_scene_fast_matches_reference_every_step_all_widths_and_workers {hash:#018x}"
    );
}

#[test]
fn stack_20_fast_matches_reference_every_step_all_widths_and_workers() {
    let exec = ScopedExecutor { max_workers: 16 };
    let hash = assert_matrix_matches_reference(
        "stack_20",
        build_stack_20,
        600,
        &ALL_WIDTHS,
        &WORKER_COUNTS,
        &exec,
    );
    println!("PLATFORM LEGS: stack_20_fast_matches_reference_every_step_all_widths_and_workers {hash:#018x}");
}

#[test]
fn box_pile_200_fast_matches_reference_every_step_all_widths_and_workers() {
    let exec = ScopedExecutor { max_workers: 16 };
    let hash = assert_matrix_matches_reference(
        "box_pile_200",
        build_box_pile_200,
        120,
        &ALL_WIDTHS,
        &WORKER_COUNTS,
        &exec,
    );
    println!(
        "PLATFORM LEGS: box_pile_200_fast_matches_reference_every_step_all_widths_and_workers {hash:#018x}"
    );
}

#[test]
fn force_overflow_stays_stable_and_deterministic() {
    // `WorldDef::force_overflow` routes every contact through the scalar overflow solver instead of
    // the wide kernel; its hash is allowed to differ from the default path, but must stay stable and
    // deterministic across worker counts.
    let exec = ScopedExecutor { max_workers: 8 };
    let run = |mode, worker_count| {
        let mut w = build_mixed_scene(WorldDef {
            mode,
            force_overflow: true,
            ..WorldDef::default()
        });
        w.set_exec_config(ExecConfig {
            wide_solver: true,
            worker_count,
            ..ExecConfig::default()
        });
        let mut hashes = Vec::with_capacity(120);
        for _ in 0..120 {
            w.step_with(DT, &exec);
            hashes.push(w.state_hash());
        }
        w.validate().unwrap();
        let counts = w.color_contact_counts();
        assert!(counts[..counts.len() - 1].iter().all(|&c| c == 0));
        hashes
    };
    let h_strict_1 = run(Mode::Strict, 1);
    let h_strict_2 = run(Mode::Strict, 1);
    let h_fast_1 = run(Mode::Fast, 1);
    let h_fast_8 = run(Mode::Fast, 8);
    assert_eq!(h_strict_1, h_strict_2);
    assert_eq!(h_fast_1, h_fast_8);
}

/// Scoped OS-thread executor whose workers start late and out of order (worker 0 last), the way
/// a descheduled or busy pool thread joins a stage session.
struct StaggeredExecutor {
    max_workers: usize,
}

impl TaskExecutor for StaggeredExecutor {
    fn max_concurrency(&self) -> usize {
        self.max_workers
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        let actual = worker_count.clamp(1, self.max_workers);
        std::thread::scope(|scope| {
            for worker in 1..actual {
                scope.spawn(move || {
                    std::thread::sleep(std::time::Duration::from_micros(50 * (worker % 4) as u64));
                    f(worker);
                });
            }
            std::thread::sleep(std::time::Duration::from_micros(150));
            f(0);
        });
    }
}

#[test]
fn staggered_late_workers_match_reference() {
    let exec = StaggeredExecutor { max_workers: 16 };
    assert_matrix_matches_reference(
        "box_pile_200_staggered",
        build_box_pile_200,
        30,
        &[SimdWidth::Scalar4, SimdWidth::Auto],
        &[2, 16],
        &exec,
    );
}

/// More workers than cores: 64 workers on a host with fewer free cores. With a pure spin barrier
/// every waiting worker burns whole time slices that the worker it waits on needs; the bounded
/// spin then yield keeps the step time near the serial cost. Prints the step time for the
/// oversubscription measurement and asserts the reference hash at every step.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a wall-clock measurement of the barrier under oversubscription; the timing never feeds the simulation"
)]
fn oversubscribed_workers_match_reference_and_progress() {
    let exec = ScopedExecutor { max_workers: 64 };
    let start = std::time::Instant::now();
    assert_matrix_matches_reference(
        "box_pile_200_oversubscribed",
        build_box_pile_200,
        30,
        &[SimdWidth::Auto],
        &[64],
        &exec,
    );
    println!(
        "OVERSUBSCRIBED: 64 workers, 30 steps (plus the one-worker reference) in {:.1} ms",
        start.elapsed().as_secs_f64() * 1000.0
    );
}

/// The 16-thread executor `World::step` uses once this test binary registers it.
#[cfg(feature = "parallel")]
static DEFAULT_THREADS: ScopedExecutor = ScopedExecutor { max_workers: 16 };

/// A scene name, the builder that makes it, and how many steps the hash run takes.
#[cfg(feature = "parallel")]
type NamedScene = (&'static str, fn(WorldDef) -> World, usize);

#[cfg(feature = "parallel")]
#[test]
fn registered_default_executor_matches_reference_at_1_2_4_8_16_workers() {
    // Every other test here passes its executor to `step_with`, so this is the binary's only
    // registration and `World::step` runs its stages on `DEFAULT_THREADS`.
    assert!(regia_phys_core::set_default_executor(&DEFAULT_THREADS));
    let mut hashes = [0u64; 2];
    let scenes: [NamedScene; 2] = [
        ("mixed_scene_default_executor", build_mixed_scene, 240),
        ("box_pile_200_default_executor", build_box_pile_200, 120),
    ];
    for (slot, (scene_name, build, steps)) in hashes.iter_mut().zip(scenes) {
        let reference = record_reference_hashes(fast_world(build, 1, SimdWidth::Scalar4), steps);
        for simd_width in [SimdWidth::W4, SimdWidth::W8, SimdWidth::Auto] {
            for worker_count in WORKER_COUNTS {
                let mut fast = fast_world(build, worker_count, simd_width);
                for (step, &expected) in reference.iter().enumerate() {
                    fast.step(DT);
                    assert_eq!(
                        fast.state_hash(),
                        expected,
                        "{scene_name}: World::step ({simd_width:?}, {worker_count} workers) diverged from the one-worker Scalar4 run at step {}",
                        step + 1
                    );
                }
                fast.validate().unwrap();
            }
        }
        *slot = *reference.last().unwrap();
    }
    println!(
        "PLATFORM LEGS: registered_default_executor_matches_reference_at_1_2_4_8_16_workers mixed={:#018x} pile={:#018x}",
        hashes[0], hashes[1]
    );
}

#[test]
fn scalar_sat_preserves_native_solver_lanes_and_is_not_state() {
    let mut scalar = fast_world(build_box_pile_200, 1, SimdWidth::Scalar4);
    let mut native = fast_world(build_box_pile_200, 4, SimdWidth::Auto);
    let hash = native.state_hash();
    let snapshot = native.save_snapshot().unwrap();
    native.set_exec_config(ExecConfig {
        force_scalar_sat: true,
        ..native.exec_config()
    });
    assert_eq!(native.state_hash(), hash);
    assert_eq!(native.save_snapshot().unwrap(), snapshot);
    assert_eq!(native.exec_config().simd_width, SimdWidth::Auto);
    assert_eq!(native.exec_config().worker_count, 4);
    let pool = ScopedExecutor { max_workers: 4 };
    let mut wide_rows = 0;
    for step in 0..30 {
        scalar.step_with(DT, &pool);
        native.step_with(DT, &pool);
        assert_eq!(native.state_hash(), scalar.state_hash(), "step {step}");
        let stats = native.last_solve_stats();
        assert_eq!(stats.constraints, stats.wide_rows + stats.scalar_rows);
        assert_eq!(stats.scalar_rows, stats.overflow_constraints);
        wide_rows += stats.wide_rows;
    }
    assert!(wide_rows > 0, "native solver must still solve lane groups");
    let snapshot = native.save_snapshot().unwrap();
    let (_, restored) = World::restore_with_mode(&snapshot, Mode::Fast).unwrap();
    assert!(!restored.exec_config().force_scalar_sat);
    native.restore_snapshot(&snapshot).unwrap();
    assert!(native.exec_config().force_scalar_sat);
}

#[test]
fn solve_stats_contact_rows_exclude_joints() {
    use regia_phys_core::joint::JointProfile;
    use regia_phys_core::ragdoll::RagdollSettings;

    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    RagdollSettings::humanoid(Vec3::new(0.0, 10.0, 0.0), JointProfile::JOINT_HEAVY)
        .create_ragdoll(&mut world, 0)
        .unwrap();
    world.step(DT);
    let stats = world.last_solve_stats();
    assert!(world.joint_count() > 0);
    assert_eq!(stats.constraints, stats.scalar_rows + world.joint_count());
    assert_eq!(stats.wide_rows, 0);
}

/// Count actual session starts, including a session whose work fits in one block.
#[derive(Default)]
struct CountingExecutor(std::sync::atomic::AtomicUsize);

impl TaskExecutor for CountingExecutor {
    fn max_concurrency(&self) -> usize {
        4
    }

    fn run_workers(&self, workers: usize, f: &(dyn Fn(usize) + Sync)) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ScopedExecutor { max_workers: 4 }.run_workers(workers, f);
    }
}

fn resting_columns(nx: usize, nz: usize) -> World {
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        enable_sleep: false,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    for x in 0..nx {
        for z in 0..nz {
            for y in [0.49, 1.48] {
                world
                    .create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(2.0 * x as f32, y, 2.0 * z as f32),
                        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
                    ))
                    .unwrap();
            }
        }
    }
    world.set_exec_config(ExecConfig {
        worker_count: 4,
        ..ExecConfig::default()
    });
    world
}

#[test]
fn small_contact_batches_stay_on_the_caller() {
    let mut world = resting_columns(40, 25);
    // About 2000 contacts: below both thresholds when they are 4096, so neither the contact update
    // nor the solver may hand work to the executor.
    world.set_exec_config(ExecConfig {
        worker_count: 4,
        min_parallel_collisions: 4096,
        min_parallel_contacts: 4096,
        ..ExecConfig::default()
    });
    let pool = CountingExecutor::default();
    world.step_with(DT, &pool);
    assert_eq!(world.last_solve_stats().wide_rows, 2_000);
    assert_eq!(pool.0.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn large_multicolor_batches_use_workers_and_match_serial_steps() {
    let mut world = resting_columns(48, 48);
    // A host callback keeps collision detection serial, isolating solver worker sessions.
    world.set_pre_solve(Some(|_, _, _, _| true));
    let mut serial = world.clone();
    let pool = CountingExecutor::default();
    for _ in 0..3 {
        serial.step_with(DT, &SerialExecutor);
        world.step_with(DT, &pool);
        assert_eq!(world.last_solve_stats().wide_rows, 4_608);
        assert_eq!(world.state_hash(), serial.state_hash());
    }
    assert_eq!(
        pool.0.load(std::sync::atomic::Ordering::Relaxed),
        3,
        "expected one persistent worker session per step"
    );
}

#[test]
fn large_jointed_restitution_recovery_single_session_matches_serial() {
    use regia_phys_core::joint::JointProfile;
    use regia_phys_core::ragdoll::RagdollSettings;

    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        enable_sleep: false,
        ..WorldDef::default()
    });
    // Finite convex static ground exercises the static-slop recovery stage inside the session.
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ShapeDef::new(Shape::cuboid(120.0, 0.5, 120.0)),
        ))
        .unwrap();
    for x in 0..48usize {
        for z in 0..48usize {
            for (layer, y) in [0.49f32, 1.48].into_iter().enumerate() {
                let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
                if (x + z + layer).is_multiple_of(5) {
                    shape.material.restitution = 0.4;
                }
                if x == 0 && z == 0 && layer == 0 {
                    shape.enable_hit_events = true;
                }
                let mut def = BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(2.0 * x as f32 - 48.0, y, 2.0 * z as f32 - 48.0),
                    shape,
                );
                if (x + z + layer).is_multiple_of(5) {
                    def.linear_velocity = Vec3::new(0.0, -4.0, 0.0);
                }
                world.create_body(&def).unwrap();
            }
        }
    }
    RagdollSettings::humanoid(Vec3::new(0.0, 4.0, 0.0), JointProfile::JOINT_HEAVY)
        .create_ragdoll(&mut world, 0)
        .unwrap();
    world.set_exec_config(ExecConfig {
        worker_count: 4,
        ..ExecConfig::default()
    });
    // Keep collision detection serial to count solver worker sessions alone.
    world.set_pre_solve(Some(|_, _, _, _| true));
    let mut serial = world.clone();
    let mut staggered = world.clone();
    staggered.set_exec_config(ExecConfig {
        worker_count: 64,
        ..ExecConfig::default()
    });
    let pool = CountingExecutor::default();
    let late = StaggeredExecutor { max_workers: 64 };
    for step in 0..3 {
        serial.step_with(DT, &SerialExecutor);
        world.step_with(DT, &pool);
        staggered.step_with(DT, &late);
        let stats = world.last_solve_stats();
        assert!(stats.wide_rows >= 4_096);
        assert!(stats.scalar_rows >= 1);
        assert!(world.joint_count() > 0);
        assert_eq!(world.state_hash(), serial.state_hash(), "step {step}");
        assert_eq!(
            staggered.state_hash(),
            serial.state_hash(),
            "staggered step {step}"
        );
    }
    assert_eq!(
        pool.0.load(std::sync::atomic::Ordering::Relaxed),
        3,
        "expected one persistent worker session per step with joints, restitution, recovery and scalar rows"
    );
}

#[test]
fn large_colored_batches_match_at_every_width_and_worker_count() {
    let initial = resting_columns(48, 48);
    let mut serial = initial.clone();
    serial.step_with(DT, &SerialExecutor);
    let reference = serial.state_hash();
    let exec = ScopedExecutor { max_workers: 16 };
    for width in ALL_WIDTHS {
        for workers in WORKER_COUNTS {
            let mut world = initial.clone();
            world.set_exec_config(ExecConfig {
                worker_count: workers,
                simd_width: width,
                ..ExecConfig::default()
            });
            world.step_with(DT, &exec);
            assert_eq!(world.last_solve_stats().wide_rows, 4_608);
            assert_eq!(world.state_hash(), reference, "{width:?} workers={workers}");
        }
    }

    let mut late = initial;
    late.set_exec_config(ExecConfig {
        worker_count: 64,
        ..ExecConfig::default()
    });
    late.step_with(DT, &StaggeredExecutor { max_workers: 64 });
    assert_eq!(late.state_hash(), reference);
}

#[test]
fn compact_velocity_inputs_match_per_substep_forces_damping_and_gyro() {
    let mut staged = World::new(WorldDef {
        mode: Mode::Fast,
        enable_sleep: false,
        substeps: 6,
        ..WorldDef::default()
    });
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::cuboid(0.2, 0.8, 1.5)),
    );
    def.linear_damping = 0.7;
    def.angular_damping = 0.3;
    def.angular_velocity = Vec3::new(1.25, -2.5, 3.0);
    let id = staged.create_body(&def).unwrap();
    let mut reference = staged.clone();
    reference.set_exec_config(ExecConfig {
        wide_solver: false,
        ..ExecConfig::default()
    });
    for tick in 0..12 {
        let t = tick as f32;
        for w in [&mut staged, &mut reference] {
            w.set_gravity_scale(id, 0.25 + t * 0.125);
            w.apply_force(id, Vec3::new(-1.5, t, 0.5), Vec3::new(0.3, -0.4, 0.2), true);
            w.step(DT);
        }
        assert_eq!(staged.state_hash(), reference.state_hash(), "tick {tick}");
    }
}

/// Multi-island stacks (`>= 64` stack islands, `< 4096` contacts) exercise the unified parallel
/// support (`OP_SUPPORT_CLEAR`, `OP_SUPPORT_ISLANDS` hold/solve/rest-capture), `OP_INIT_STATES_VEL`,
/// wide substeps, `OP_FINALIZE`, and parallel `collide` path, staying bit-identical to `Mode::Strict`
/// at every thread count and across snapshot restore.
#[test]
fn multi_island_stacks_support_hold_and_capture_match_strict_across_threads() {
    let build = |mode: Mode, workers: usize| {
        let mut world = World::new(WorldDef {
            mode,
            enable_sleep: false,
            ..WorldDef::default()
        });
        world.set_exec_config(ExecConfig {
            worker_count: workers,
            ..ExecConfig::default()
        });
        let mut ground = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
        ground.material.friction = 0.7;
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ground))
            .unwrap();
        let mut box_shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
        box_shape.material.friction = 0.6;
        for gx in 0..9usize {
            for gz in 0..8usize {
                let cx = gx as f32 * 3.0;
                let cz = gz as f32 * 3.0;
                for y in 0..5usize {
                    let shift = if y.is_multiple_of(2) { 0.0 } else { 0.06 };
                    world
                        .create_body(&BodyDef::new(
                            BodyType::Dynamic,
                            Vec3::new(cx + shift, 0.5 + y as f32 * 1.005, cz),
                            box_shape.clone(),
                        ))
                        .unwrap();
                }
            }
        }
        world
    };

    let mut strict = build(Mode::Strict, 1);
    let mut strict_hashes = Vec::new();
    let mut strict_held = Vec::new();
    for _ in 0..90 {
        strict.step(DT);
        strict_hashes.push(strict.state_hash());
        strict_held.push(strict.last_solve_stats().held_islands);
    }
    assert!(
        *strict_held.last().unwrap() > 0,
        "expected settled stacks to enter hold path"
    );

    let exec = ScopedExecutor { max_workers: 16 };
    for workers in WORKER_COUNTS {
        let mut fast = build(Mode::Fast, workers);
        for step in 0..90 {
            fast.step_with(DT, &exec);
            assert_eq!(
                fast.state_hash(),
                strict_hashes[step],
                "multi-island stack hash diverged at workers={workers} step={step}"
            );
            assert_eq!(
                fast.last_solve_stats().held_islands,
                strict_held[step],
                "held_islands count diverged at workers={workers} step={step}"
            );
        }
        let snap = fast.save_snapshot().unwrap();
        let mut restored = World::new(WorldDef::default());
        restored.restore_snapshot(&snap).unwrap();
        restored.set_mode(Mode::Fast);
        restored.set_exec_config(ExecConfig {
            worker_count: workers,
            ..ExecConfig::default()
        });
        assert_eq!(restored.state_hash(), strict.state_hash());
    }
}

/// A dense single-island cluster (`>= 2,048` touching contacts) exercises intra-island parallel
/// giant-island support (`OP_GIANT_FREE_BODIES`, `OP_GIANT_FREE_CONTACTS`, `OP_GIANT_CONTACT_ROWS`)
/// and matches `Mode::Strict` bit-for-bit at every thread count.
#[test]
fn giant_island_intra_island_support_matches_strict_across_threads() {
    let build = |mode: Mode, workers: usize| {
        let mut world = World::new(WorldDef {
            mode,
            enable_sleep: false,
            ..WorldDef::default()
        });
        world.set_exec_config(ExecConfig {
            worker_count: workers,
            ..ExecConfig::default()
        });
        let mut ground = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
        ground.material.friction = 0.6;
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ground))
            .unwrap();
        let mut box_shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
        box_shape.material.friction = 0.5;
        // 12 x 12 x 7 = 1,008 tightly packed touching boxes -> 1 giant island with > 2,500 contacts.
        for y in 0..7usize {
            for z in 0..12usize {
                for x in 0..12usize {
                    world
                        .create_body(&BodyDef::new(
                            BodyType::Dynamic,
                            Vec3::new(x as f32 * 0.99, 0.495 + y as f32 * 0.99, z as f32 * 0.99),
                            box_shape.clone(),
                        ))
                        .unwrap();
                }
            }
        }
        world
    };

    let mut strict = build(Mode::Strict, 1);
    let mut strict_hashes = Vec::new();
    for _ in 0..6 {
        strict.step(DT);
        strict_hashes.push(strict.state_hash());
    }
    assert!(
        strict.touching_contact_count() >= 2_048,
        "expected >= 2048 touching contacts to trigger giant-island path, got {}",
        strict.touching_contact_count()
    );

    let exec = ScopedExecutor { max_workers: 8 };
    for workers in [1usize, 2, 4, 8] {
        let mut fast = build(Mode::Fast, workers);
        for (step, &expected_hash) in strict_hashes.iter().enumerate() {
            fast.step_with(DT, &exec);
            assert_eq!(
                fast.state_hash(),
                expected_hash,
                "giant-island hash diverged at workers={workers} step={step}"
            );
        }
    }
}
