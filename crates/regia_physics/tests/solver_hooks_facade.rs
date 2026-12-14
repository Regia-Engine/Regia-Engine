// SPDX-License-Identifier: MPL-2.0
//! The facade's contact filter and pre-solve hooks (spec 15 "solver-hooks"), exercised through
//! the public facade on both backends: with no hook a dropped box rests on the floor, a filter
//! that vetoes every pair lets it fall through, and a pre-solve hook that vetoes every contact
//! lets it fall through. The hooks are a facade-only surface (`PhysicsWorld::set_contact_filter`
//! / `set_pre_solve`), so the same assertions hold on rapier and on `phys_v2`.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_physics::{Collider, ColliderShape, PhysicsPlugin, PhysicsWorld, RigidBody};
use regia_scene::Transform;

const STEPS: u32 = 120;

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins(PhysicsPlugin);
    app
}

fn floor_box_scene() -> (App, Entity) {
    let mut app = app();
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(20.0, 0.5, 20.0),
            },
            ..Collider::default()
        },
    ));
    let box_entity = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(0.5, 0.5, 0.5),
                },
                ..Collider::default()
            },
        ))
        .id();
    (app, box_entity)
}

fn box_y(app: &App, entity: Entity) -> f32 {
    app.world()
        .get::<Transform>(entity)
        .expect("the spawned box has a Transform")
        .translation
        .y
}

#[test]
fn with_no_hook_a_dropped_box_rests_on_the_floor() {
    let (mut app, box_entity) = floor_box_scene();
    for _ in 0..STEPS {
        app.update();
    }
    let y = box_y(&app, box_entity);
    assert!(y > 0.0, "the box should rest on the floor, got y = {y}");
}

#[test]
fn a_contact_filter_that_vetoes_every_pair_lets_the_box_fall_through() {
    let (mut app, box_entity) = floor_box_scene();
    app.world_mut()
        .resource_mut::<PhysicsWorld>()
        .set_contact_filter(Some(|_, _| false));
    for _ in 0..STEPS {
        app.update();
    }
    let y = box_y(&app, box_entity);
    assert!(
        y < 0.0,
        "the vetoed box should fall through the floor, got y = {y}"
    );
}

#[test]
fn a_pre_solve_hook_that_vetoes_every_contact_lets_the_box_fall_through() {
    let (mut app, box_entity) = floor_box_scene();
    app.world_mut()
        .resource_mut::<PhysicsWorld>()
        .set_pre_solve(Some(|_, _, _, _| false));
    for _ in 0..STEPS {
        app.update();
    }
    let y = box_y(&app, box_entity);
    assert!(
        y < 0.0,
        "the vetoed box should fall through the floor, got y = {y}"
    );
}

#[test]
fn backend_info_no_longer_reports_destruction_or_solver_hooks_as_unsupported() {
    let mut app = app();
    app.update();
    let info = app.world().resource::<PhysicsWorld>().backend_info();
    assert!(!info.unsupported.contains(&"destruction"), "{info:?}");
    assert!(!info.unsupported.contains(&"solver-hooks"), "{info:?}");
}
