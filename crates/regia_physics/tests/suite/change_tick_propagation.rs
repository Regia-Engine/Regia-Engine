// SPDX-License-Identifier: MPL-2.0
//! A body moved by the physics step reaches its `GlobalTransform` under tick-based propagation
//! (`regia_scene::propagate::PropagationMode::ChangeTicks`): the step's `Transform` write-back moves
//! the change tick, so the propagation reads the body without a per-entity snapshot scan.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::{ChildOf, Entity};
use regia_physics::{Collider, NoInterpolation, PhysicsPlugin, PhysicsPose, RigidBody};
use regia_scene::propagate::{PropagationCache, PropagationMode, propagate_transforms};
use regia_scene::{GlobalTransform, Transform};

const HZ: f64 = 60.0;

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / HZ,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = HZ;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app.insert_resource(PropagationMode::ChangeTicks);
    app
}

fn frame(app: &mut App) {
    app.update();
    propagate_transforms(app.world_mut());
}

fn global_y(app: &App, entity: Entity) -> f32 {
    app.world()
        .get::<GlobalTransform>(entity)
        .map_or(f32::NAN, |global| global.translation().y)
}

#[test]
fn a_falling_body_propagates_in_change_ticks_mode() {
    let mut app = app();
    let body = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 10.0, 0.0)),
            RigidBody::default(),
            Collider::default(),
            NoInterpolation,
        ))
        .id();
    let marker = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            ChildOf(body),
        ))
        .id();
    // A resting static body elsewhere: never moved, never read after its first run.
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(50.0, 0.0, 0.0)),
        RigidBody::static_body(),
        Collider::default(),
    ));

    for _ in 0..30 {
        frame(&mut app);
    }
    let pose = app
        .world()
        .get::<PhysicsPose>(body)
        .map_or(f32::NAN, |pose| pose.translation.y);
    assert!(pose < 9.5, "the body falls under gravity: pose y {pose}");
    assert!(
        (global_y(&app, body) - pose).abs() < 1e-4,
        "the body's global follows the stepped pose: global {} pose {pose}",
        global_y(&app, body)
    );
    assert!(
        (global_y(&app, marker) - (pose + 1.0)).abs() < 1e-4,
        "the child follows its body: global {} pose {pose}",
        global_y(&app, marker)
    );
    let stats = app.world().resource::<PropagationCache>().last_run();
    // A frame reads at most the moving body (none when no fixed step ran).
    assert!(
        stats.changed <= 1 && stats.snapshot_gets == stats.changed,
        "only the moving body is read in a steady frame: {stats:?}"
    );
}
