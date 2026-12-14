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

/// A 200-box pile (5x8x5) so every parallel stage (`update_pairs`, `collide`, `solve`, `finalize`)
/// exceeds its minimum block threshold and actually splits across worker threads.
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
        },
        ExecConfig {
            wide_solver: true,
            worker_count: 4,
            simd_width: SimdWidth::Scalar4,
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

#[cfg(feature = "parallel")]
#[test]
fn bevy_task_pool_matches_reference_at_1_2_4_8_16_workers() {
    let pool = bevy_tasks::TaskPoolBuilder::new().num_threads(16).build();
    let exec = regia_phys_core::BevyTaskExecutor::new(&pool);
    let h1 = assert_matrix_matches_reference(
        "mixed_scene_bevy_tasks",
        build_mixed_scene,
        240,
        &[SimdWidth::W4, SimdWidth::W8, SimdWidth::Auto],
        &WORKER_COUNTS,
        &exec,
    );
    let h2 = assert_matrix_matches_reference(
        "box_pile_200_bevy_tasks",
        build_box_pile_200,
        120,
        &[SimdWidth::W4, SimdWidth::W8, SimdWidth::Auto],
        &WORKER_COUNTS,
        &exec,
    );
    println!(
        "PLATFORM LEGS: bevy_task_pool_matches_reference_at_1_2_4_8_16_workers mixed={h1:#018x} pile={h2:#018x}"
    );
}
