// SPDX-License-Identifier: MPL-2.0
//! `PhysicsSettings::execution` (ADR-16071) changes how a step runs, not its result: one scene of
//! boxes and compounds sliding over a height field ends on the same core state hash and the same
//! facade digest in strict mode and in fast mode at 1, 2, 4 and 8 workers, with the parallel
//! thresholds at one contact so the workers are used in a small scene.
//!
//! Settings left at their default are not a request: under a multi-thread `DeterministicParallel`
//! schedule the step promotes them to fast mode (ADR-16467), and that schedule is the desktop default
//! (ADR-16525). The strict reference therefore names its worker count, which the step keeps as given.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::{App, FixedTime, ScheduleExecutor, ScheduleExecutorSetting, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_physics::execution::LOCKSTEP_REFUSES_FAST_MODE;
use regia_physics::{
    Collider, ColliderShape, PhysicsExecution, PhysicsMode, PhysicsPlugin, PhysicsSettings, PhysicsWorld,
    RigidBody, Velocity,
};
use regia_scene::Transform;

const STEPS: usize = 180;

fn at(x: f32, y: f32, z: f32) -> Transform {
    Transform::from_translation(Vec3::new(x, y, z))
}

fn collider(shape: ColliderShape) -> Collider {
    Collider {
        shape,
        ..Collider::default()
    }
}

fn boxed(x: f32, y: f32, z: f32) -> ColliderShape {
    ColliderShape::Box {
        half_extents: Vec3::new(x, y, z),
    }
}

fn scene(execution: PhysicsExecution) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins(PhysicsPlugin);
    app.insert_resource(PhysicsSettings {
        execution,
        ..PhysicsSettings::default()
    });
    let world = app.world_mut();
    let samples = 25_u8;
    let heights = (0..samples)
        .flat_map(|x| (0..samples).map(move |z| 0.12 * f32::from((x * 3 + z * 5) % 4)))
        .collect();
    world.spawn((
        Transform::IDENTITY,
        RigidBody::static_body(),
        collider(ColliderShape::HeightField {
            nx: usize::from(samples),
            nz: usize::from(samples),
            heights,
            scale: Vec3::new(36.0, 1.0, 36.0),
        }),
    ));
    for i in 0..5 {
        world.spawn((
            at(-6.0 + 3.0 * i as f32, 0.8, 3.0),
            RigidBody::static_body(),
            collider(boxed(0.4, 1.4, 0.4)),
        ));
    }
    for i in 0..30_u8 {
        let (column, row) = (f32::from(i % 6), f32::from(i / 6));
        let shape = if i % 2 == 0 {
            boxed(0.35, 0.25, 0.45)
        } else {
            ColliderShape::Compound {
                shapes: vec![
                    (at(-0.3, 0.0, 0.0), boxed(0.3, 0.2, 0.3)),
                    (at(0.3, 0.0, 0.0), boxed(0.3, 0.2, 0.3)),
                    (at(0.0, 0.35, 0.0), boxed(0.3, 0.2, 0.3)),
                ],
            }
        };
        world.spawn((
            at(-5.0 + 1.5 * column, 1.4 + 0.1 * row, -6.0 + 1.4 * row),
            RigidBody::dynamic(),
            collider(shape),
            Velocity {
                linear: Vec3::new(1.0 - 0.4 * column, 0.0, 6.0 + row),
                angular: Vec3::ZERO,
            },
        ));
    }
    app
}

/// Strict mode asked for by name: one worker, so the settings differ from the default and no
/// schedule promotes them.
fn strict() -> PhysicsExecution {
    PhysicsExecution {
        mode: PhysicsMode::Strict,
        workers: 1,
        ..PhysicsExecution::default()
    }
}

/// Steps `app` and returns the execution the last step used, its core state hash and facade digest.
fn run_app(mut app: App) -> (PhysicsExecution, (u64, u64)) {
    for _ in 0..STEPS {
        app.update();
    }
    let physics = app.world().resource::<PhysicsWorld>();
    let core = physics.backend_state_hash().expect("a core state hash");
    (physics.execution(), (core, physics.state_digest()))
}

/// Steps `app`, asserts the step ran with `execution`, and returns its core state hash and facade
/// digest.
fn run_scene(app: App, execution: PhysicsExecution) -> (u64, u64) {
    let (used, hashes) = run_app(app);
    assert_eq!(used, execution, "the step takes the settings");
    hashes
}

/// Steps the scene and returns the execution the last step used, its core state hash and facade
/// digest.
fn run_any(execution: PhysicsExecution) -> (PhysicsExecution, (u64, u64)) {
    run_app(scene(execution))
}

/// Steps the scene with settings the step must take as given and returns its core state hash and
/// facade digest.
fn run(execution: PhysicsExecution) -> (u64, u64) {
    assert_ne!(
        execution,
        PhysicsExecution::default(),
        "default settings are open to promotion"
    );
    run_scene(scene(execution), execution)
}

#[test]
fn an_explicit_strict_request_steps_strict_on_one_worker() {
    let mut app = scene(strict());
    app.update();
    let used = app.world().resource::<PhysicsWorld>().execution();
    assert_eq!(used, strict());
    assert_eq!(used.resolved().mode, PhysicsMode::Strict);
    assert_eq!(used.resolved().workers, 1);
}

#[test]
fn parallel_schedule_defaults_match_the_strict_reference() {
    let mut app = scene(PhysicsExecution::default());
    app.set_schedule_executor(ScheduleExecutor::DeterministicParallel);
    app.world_mut()
        .resource_mut::<ScheduleExecutorSetting>()
        .deterministic_threads = 4;
    let expected = if LOCKSTEP_REFUSES_FAST_MODE {
        PhysicsExecution::default()
    } else {
        PhysicsExecution {
            mode: PhysicsMode::Fast,
            workers: 4,
            min_parallel_collisions: 64,
            min_parallel_contacts: 256,
        }
    };
    assert_eq!(run_scene(app, expected), run(strict()));
}

#[test]
fn every_worker_count_matches_strict() {
    let reference = run(strict());
    for workers in [1, 2, 4, 8] {
        let fast = PhysicsExecution {
            mode: PhysicsMode::Fast,
            workers,
            min_parallel_collisions: 1,
            min_parallel_contacts: 1,
        };
        assert_eq!(run(fast), reference, "{workers} workers");
    }
}

/// Fast steps split their stages on the engine's compute pool: building the plugin registers it as
/// the core's default executor, so a later registration is refused.
#[cfg(feature = "parallel")]
#[test]
fn the_plugin_registers_the_compute_pool_as_the_core_executor() {
    let _app = scene(PhysicsExecution::default());
    assert!(
        !regia_phys_core::set_default_executor(&regia_phys_core::SerialExecutor),
        "the physics plugin registers its executor before the first step"
    );
}

/// Default settings step strict or, under a multi-thread `DeterministicParallel` schedule, fast on
/// that schedule's threads. Either way the result is the strict one.
#[test]
fn default_settings_match_strict_whatever_the_schedule_promotes_them_to() {
    let (used, hashes) = run_any(PhysicsExecution::default());
    let promoted = used != PhysicsExecution::default();
    assert!(
        !(promoted && LOCKSTEP_REFUSES_FAST_MODE),
        "lockstep builds never promote: {used:?}"
    );
    if promoted {
        assert_eq!(used.mode, PhysicsMode::Fast, "{used:?}");
        assert!(used.workers > 1, "{used:?}");
    }
    assert_eq!(hashes, run(strict()), "{used:?}");
}

#[test]
fn changing_execution_mid_run_keeps_the_result() {
    let reference = run(strict());
    let mut app = scene(PhysicsExecution::default());
    for step in 0..STEPS {
        app.world_mut().resource_mut::<PhysicsSettings>().execution = PhysicsExecution {
            mode: if step % 3 == 0 {
                PhysicsMode::Strict
            } else {
                PhysicsMode::Fast
            },
            workers: 1 + step % 4,
            min_parallel_collisions: 1,
            min_parallel_contacts: 1,
        };
        app.update();
    }
    let physics = app.world().resource::<PhysicsWorld>();
    assert_eq!(physics.backend_state_hash(), Some(reference.0));
    assert_eq!(physics.state_digest(), reference.1);
}

#[test]
fn stats_split_the_last_step() {
    let mut app = scene(PhysicsExecution::default());
    for _ in 0..30 {
        app.update();
    }
    let stats = app.world().resource::<PhysicsWorld>().stats();
    let times = stats.step_times;
    assert!(times.narrowphase_ms > 0.0 && times.solver_ms > 0.0, "{times:?}");
    let parts = times.sync_ms
        + times.broadphase_ms
        + times.narrowphase_ms
        + times.solver_ms
        + times.finalize_ms
        + times.events_ms;
    assert!(
        parts <= stats.last_step_ms + 1.0e-3,
        "{times:?} adds up to more than the step, {} ms",
        stats.last_step_ms
    );
}

#[test]
fn lockstep_builds_stay_strict() {
    let resolved = PhysicsExecution {
        mode: PhysicsMode::Fast,
        workers: 4,
        ..PhysicsExecution::default()
    }
    .resolved();
    assert_eq!(resolved.mode == PhysicsMode::Strict, LOCKSTEP_REFUSES_FAST_MODE);
}
