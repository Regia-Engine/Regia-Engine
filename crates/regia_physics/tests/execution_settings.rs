// SPDX-License-Identifier: MPL-2.0
//! `PhysicsSettings::execution` (ADR-16071) changes how a step runs, not its result: one scene of
//! boxes and compounds sliding over a height field ends on the same core state hash and the same
//! facade digest in strict mode and in fast mode at 1, 2, 4 and 8 workers, with the parallel
//! thresholds at one contact so the workers are used in a small scene.

#![cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
    // Under the deterministic parallel executor a default (strict) setting runs the step in fast
    // mode. These tests compare the settings themselves, so the schedule stays single-threaded.
    app.set_schedule_executor(ScheduleExecutor::SingleThreaded);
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

/// Steps the scene and returns its core state hash and facade digest.
fn run(execution: PhysicsExecution) -> (u64, u64) {
    run_scene(scene(execution), execution)
}

fn run_scene(mut app: App, execution: PhysicsExecution) -> (u64, u64) {
    for _ in 0..STEPS {
        app.update();
    }
    let physics = app.world().resource::<PhysicsWorld>();
    assert_eq!(physics.execution(), execution, "the step takes the settings");
    let core = physics.backend_state_hash().expect("a core state hash");
    (core, physics.state_digest())
}

fn strict_reference() -> (u64, u64) {
    // An automatic worker count lets a deterministic parallel schedule promote the default to Fast.
    run(PhysicsExecution {
        mode: PhysicsMode::Strict,
        workers: 1,
        ..PhysicsExecution::default()
    })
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
    assert_eq!(run_scene(app, expected), strict_reference());
}

#[test]
fn every_worker_count_matches_strict() {
    let strict = strict_reference();
    for workers in [1, 2, 4, 8] {
        let fast = PhysicsExecution {
            mode: PhysicsMode::Fast,
            workers,
            min_parallel_collisions: 1,
            min_parallel_contacts: 1,
        };
        assert_eq!(run(fast), strict, "{workers} workers");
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

#[test]
fn changing_execution_mid_run_keeps_the_result() {
    let strict = strict_reference();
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
    assert_eq!(physics.backend_state_hash(), Some(strict.0));
    assert_eq!(physics.state_digest(), strict.1);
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
