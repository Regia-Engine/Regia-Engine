// SPDX-License-Identifier: MPL-2.0
//! Frames that run several hidden fixed steps, or none (ADR-14717): one-shot intents
//! (`ExternalImpulse`, `Teleport`) apply once and only on a frame that steps, a continuous
//! `ExternalForce` acts on every step, and `PhysicsSettings::step_policy` reaches `FixedTime`.
//!
//! Provenance: original tests; the expected velocities are Newton's second law over the summed
//! step time.

use std::time::Duration;

use regia_app::{App, FixedTime, StepPolicy, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_physics::world::LOCKSTEP_REFUSES_EVEN_SPLIT;
use regia_physics::{
    Collider, ColliderShape, ExternalForce, ExternalImpulse, Mass, NoInterpolation, PhysicsPlugin,
    PhysicsPose, PhysicsSettings, RigidBody, Teleport, Velocity,
};
use regia_scene::Transform;

/// 50 Hz: one step is exactly 20 ms, so a 60 ms frame runs exactly three steps.
const HZ: f64 = 50.0;
const THREE_STEPS: Duration = Duration::from_millis(60);
const MASS: f32 = 2.0;

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(THREE_STEPS));
    let mut fixed = FixedTime::default();
    fixed.hz = HZ;
    fixed.max_substeps = 8;
    app.insert_resource(fixed);
    app.insert_resource(PhysicsSettings {
        gravity: Vec3::ZERO,
        ..PhysicsSettings::default()
    });
    app.add_plugins(PhysicsPlugin);
    app
}

/// Runs one frame of `delta` and returns the number of fixed steps it ran.
fn frame(app: &mut App, delta: Duration) -> usize {
    app.insert_resource(TimeUpdateStrategy::ManualDuration(delta));
    app.update();
    app.world().resource::<FixedTime>().step_lengths().len()
}

/// A free, non-colliding body of [`MASS`] kg at rest at the origin, already in the physics world
/// (frames run until one has stepped), with no time banked.
fn body_in_world(app: &mut App) -> Entity {
    let body = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::ZERO),
            RigidBody::dynamic(),
            Mass::Explicit {
                mass: MASS,
                center_of_mass: Vec3::ZERO,
                principal_inertia: Vec3::splat(0.5),
            },
            Collider {
                shape: ColliderShape::Sphere { radius: 0.05 },
                sensor: true,
                density: 0.0,
                ..Collider::default()
            },
            Velocity::default(),
            NoInterpolation,
        ))
        .id();
    for _ in 0..4 {
        if frame(app, THREE_STEPS) == 3 {
            return body;
        }
    }
    panic!("a 60 ms frame never ran three 20 ms steps");
}

fn velocity(app: &App, body: Entity) -> Vec3 {
    app.world()
        .get::<Velocity>(body)
        .map_or(Vec3::splat(f32::NAN), |v| v.linear)
}

fn position(app: &App, body: Entity) -> Vec3 {
    app.world()
        .get::<Transform>(body)
        .map_or(Vec3::splat(f32::NAN), |t| t.translation)
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

#[test]
fn impulse_before_a_three_step_frame_applies_once() {
    let mut app = app();
    let body = body_in_world(&mut app);
    app.world_mut().entity_mut(body).insert(ExternalImpulse {
        impulse: Vec3::new(MASS, 0.0, 0.0),
        torque_impulse: Vec3::ZERO,
    });
    assert_eq!(frame(&mut app, THREE_STEPS), 3);
    let v = velocity(&app, body);
    assert!(close(v.x, 1.0), "one impulse of m * 1 m/s gives 1 m/s, got {v:?}");
    assert!(
        app.world().get::<ExternalImpulse>(body).is_none(),
        "consumed after the stepping frame"
    );
}

#[test]
fn impulse_before_a_zero_step_frame_waits_for_the_next_step() {
    let mut app = app();
    let body = body_in_world(&mut app);
    app.world_mut().entity_mut(body).insert(ExternalImpulse {
        impulse: Vec3::new(MASS, 0.0, 0.0),
        torque_impulse: Vec3::ZERO,
    });
    assert_eq!(frame(&mut app, Duration::ZERO), 0);
    assert!(
        app.world().get::<ExternalImpulse>(body).is_some(),
        "a frame without a step keeps it"
    );
    assert_eq!(velocity(&app, body), Vec3::ZERO);
    assert_eq!(frame(&mut app, THREE_STEPS), 3);
    let v = velocity(&app, body);
    assert!(
        close(v.x, 1.0),
        "applied once on the next stepping frame, got {v:?}"
    );
    assert!(app.world().get::<ExternalImpulse>(body).is_none());
}

#[test]
fn force_applies_on_every_step_of_a_three_step_frame() {
    let mut app = app();
    let body = body_in_world(&mut app);
    app.world_mut().entity_mut(body).insert(ExternalForce {
        force: Vec3::new(MASS, 0.0, 0.0),
        torque: Vec3::ZERO,
    });
    assert_eq!(frame(&mut app, THREE_STEPS), 3);
    // 1 m/s² for three 20 ms steps; a force applied on one step only would give 0.02 m/s.
    let v = velocity(&app, body);
    assert!(close(v.x, 0.06), "1 m/s² over 60 ms, got {v:?}");
    assert!(
        app.world().get::<ExternalForce>(body).is_some(),
        "a force is continuous"
    );
}

#[test]
fn teleport_applies_once_before_the_frame_steps() {
    let mut app = app();
    let body = body_in_world(&mut app);
    let target = Vec3::new(10.0, 0.0, 0.0);
    {
        let mut entity = app.world_mut().entity_mut(body);
        if let Some(mut transform) = entity.get_mut::<Transform>() {
            transform.translation = target;
        }
        entity.insert((
            Teleport,
            Velocity {
                linear: Vec3::new(1.0, 0.0, 0.0),
                angular: Vec3::ZERO,
            },
        ));
    }
    // A frame without a step keeps the marker; the teleport waits for the first step.
    assert_eq!(frame(&mut app, Duration::ZERO), 0);
    assert!(app.world().get::<Teleport>(body).is_some());
    assert_eq!(frame(&mut app, THREE_STEPS), 3);
    assert!(
        app.world().get::<Teleport>(body).is_none(),
        "consumed by the stepping frame"
    );
    // Teleported before the first step, then moved for all three: a teleport re-applied on
    // each step would leave the body one step past the target (10.02).
    let p = position(&app, body);
    assert!(
        close(p.x, 10.06),
        "teleport once, then 1 m/s for 60 ms, got {p:?}"
    );
}

#[test]
fn step_policy_setting_reaches_fixed_time() {
    let mut app = app();
    let body = body_in_world(&mut app);
    app.world_mut().resource_mut::<PhysicsSettings>().step_policy = Some(StepPolicy::EvenSplit {
        max_step: Duration::from_millis(20),
    });
    app.world_mut().entity_mut(body).insert(ExternalForce {
        force: Vec3::new(MASS, 0.0, 0.0),
        torque: Vec3::ZERO,
    });
    let steps = frame(&mut app, Duration::from_millis(50));
    let fixed = app.world().resource::<FixedTime>();
    if LOCKSTEP_REFUSES_EVEN_SPLIT {
        assert_eq!(
            fixed.policy,
            StepPolicy::Fixed,
            "lockstep builds refuse EvenSplit"
        );
        return;
    }
    assert!(matches!(fixed.policy, StepPolicy::EvenSplit { .. }));
    assert_eq!(steps, 3, "50 ms at a 20 ms ceiling runs three even steps");
    let total: Duration = fixed.step_lengths().iter().sum();
    assert_eq!(total, Duration::from_millis(50), "{:?}", fixed.step_lengths());
    // The force acts over the whole 50 ms.
    let v = velocity(&app, body);
    assert!(close(v.x, 0.05), "1 m/s² over 50 ms, got {v:?}");
}

#[test]
fn even_split_frame_renders_the_latest_pose() {
    let mut app = app();
    let body = body_in_world(&mut app);
    // Interpolated from here on: the rendered `Transform` blends the last two step poses.
    app.world_mut().entity_mut(body).remove::<NoInterpolation>();
    app.world_mut().resource_mut::<PhysicsSettings>().step_policy = Some(StepPolicy::EvenSplit {
        max_step: Duration::from_millis(20),
    });
    app.world_mut().entity_mut(body).insert(ExternalImpulse {
        impulse: Vec3::new(MASS, 0.0, 0.0),
        torque_impulse: Vec3::ZERO,
    });
    if LOCKSTEP_REFUSES_EVEN_SPLIT {
        return;
    }
    for delta_ms in [50, 10, 0] {
        frame(&mut app, Duration::from_millis(delta_ms));
        let pose = app
            .world()
            .get::<PhysicsPose>(body)
            .map_or(Vec3::splat(f32::NAN), |p| p.translation);
        // Even steps end on the frame's clock, so the frame shows the last stepped pose. A
        // blend weight of 0 would show the pose one step back: 16.7 ms behind after the 50 ms
        // frame and 10 ms behind after the 10 ms one, a lag that changes every frame.
        assert_eq!(
            position(&app, body),
            pose,
            "rendered pose after a {delta_ms} ms frame"
        );
    }
    // 1 m/s for 60 ms of stepping.
    assert!(close(position(&app, body).x, 0.06), "{:?}", position(&app, body));
}
