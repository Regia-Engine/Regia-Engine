// SPDX-License-Identifier: MPL-2.0
//! Query-only colliders and complex query shapes on the rapier backend (specs/15 § 3,
//! ADR-14719): a complex ray goes through an opening the simple shape covers, a simple ray
//! stops on the simple shape, and a query-only collider is found by queries while it holds
//! nothing up and raises no contact.
//!
//! Provenance: elementary box geometry; behavior specified by Regia specs/15 and ADR-14719.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::ecs::message::{MessageCursor, Messages};
use regia_ecs::prelude::Entity;
use regia_physics::{
    ActiveEvents, CharacterBody, Collider, ColliderRole, ColliderShape, CollisionStarted, PhysicsLayers,
    PhysicsPlugin, PhysicsWorld, QueryFilter, QueryGeometry, RigidBody, TriggerEnter, WorldQueries,
    move_character,
};
use regia_scene::Transform;

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app
}

fn queries(app: &App) -> WorldQueries<'_> {
    WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        layers: app.world().get_resource::<PhysicsLayers>(),
    }
}

fn boxed(half: Vec3) -> ColliderShape {
    ColliderShape::Box { half_extents: half }
}

/// A 2 m × 2 m frame around a 0.6 m square opening at the origin, 0.2 m thick (Z).
fn frame() -> ColliderShape {
    let bar = |x: f32, y: f32, hx: f32, hy: f32| {
        (
            Transform::from_translation(Vec3::new(x, y, 0.0)),
            boxed(Vec3::new(hx, hy, 0.1)),
        )
    };
    ColliderShape::Compound {
        shapes: vec![
            bar(0.0, 0.65, 1.0, 0.35),
            bar(0.0, -0.65, 1.0, 0.35),
            bar(0.65, 0.0, 0.35, 0.3),
            bar(-0.65, 0.0, 0.35, 0.3),
        ],
    }
}

fn spawn_wall(app: &mut App) -> Entity {
    app.world_mut()
        .spawn((
            Transform::default(),
            RigidBody::static_body(),
            Collider {
                shape: boxed(Vec3::new(1.0, 1.0, 0.1)),
                query_shape: Some(frame()),
                ..Collider::default()
            },
        ))
        .id()
}

#[test]
fn complex_ray_passes_opening() {
    let mut app = app();
    let wall = spawn_wall(&mut app);
    // A second wall behind the opening, without a query shape: complex queries see its simple
    // shape.
    let back = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, 3.0)),
            RigidBody::static_body(),
            Collider {
                shape: boxed(Vec3::new(1.0, 1.0, 0.1)),
                ..Collider::default()
            },
        ))
        .id();
    for _ in 0..2 {
        app.update();
    }
    let q = queries(&app);
    let origin = Vec3::new(0.0, 0.0, -5.0);
    let simple = q
        .raycast(origin, Vec3::Z, 20.0, QueryFilter::new())
        .expect("simple ray hits the wall");
    assert_eq!(simple.entity, wall);
    assert!((simple.distance - 4.9).abs() < 1e-3, "{}", simple.distance);

    let complex_filter = || QueryFilter::new().geometry(QueryGeometry::Complex);
    let complex = q
        .raycast(origin, Vec3::Z, 20.0, complex_filter())
        .expect("complex ray reaches the back wall");
    assert_eq!(complex.entity, back, "the complex ray passes the opening");
    assert!((complex.distance - 7.9).abs() < 1e-3, "{}", complex.distance);

    // Off the opening, both geometries stop on the wall, and the hit names the wall's entity
    // whichever rapier collider answered.
    let side = Vec3::new(0.8, 0.0, -5.0);
    for filter in [QueryFilter::new(), complex_filter()] {
        let hit = q.raycast(side, Vec3::Z, 20.0, filter).expect("hits the frame");
        assert_eq!(hit.entity, wall);
        assert!((hit.distance - 4.9).abs() < 1e-3, "{}", hit.distance);
    }

    // Every hit is reported once: the wall's twin never shows up as a second hit.
    let all_simple = q.raycast_all(side, Vec3::Z, 20.0, QueryFilter::new());
    let all_complex = q.raycast_all(side, Vec3::Z, 20.0, complex_filter());
    assert_eq!(all_simple.len(), 2);
    assert_eq!(all_complex.len(), 2);

    let world = app.world().resource::<PhysicsWorld>();
    assert!(world.has_query_shape(wall));
    assert!(!world.has_query_shape(back));
    let stats = world.stats();
    assert_eq!(
        stats.colliders, 2,
        "the complex twin is not counted as a collider"
    );
    assert_eq!(stats.complex_query_shapes, 1);
    assert_eq!(stats.query_only_shapes, 0);
}

#[test]
fn query_only_no_contacts() {
    let mut app = app();
    let floor = app
        .world_mut()
        .spawn((
            Transform::default(),
            RigidBody::static_body(),
            Collider {
                shape: boxed(Vec3::new(5.0, 0.5, 5.0)),
                role: ColliderRole::QueryOnly,
                active_events: ActiveEvents::ALL,
                ..Collider::default()
            },
        ))
        .id();
    let ball = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.25 },
                active_events: ActiveEvents::ALL,
                ..Collider::default()
            },
        ))
        .id();
    // A sensor overlapping the query-only floor: no trigger either.
    app.world_mut().spawn((
        Transform::default(),
        RigidBody::static_body(),
        Collider {
            shape: boxed(Vec3::splat(1.0)),
            sensor: true,
            active_events: ActiveEvents::ALL,
            ..Collider::default()
        },
    ));

    let mut started = MessageCursor::<CollisionStarted>::default();
    let mut entered = MessageCursor::<TriggerEnter>::default();
    let mut floor_events = 0usize;
    for _ in 0..90 {
        app.update();
        let world = app.world();
        floor_events += started
            .read(world.resource::<Messages<CollisionStarted>>())
            .filter(|m| m.entity_a == floor || m.entity_b == floor)
            .count();
        floor_events += entered
            .read(world.resource::<Messages<TriggerEnter>>())
            .filter(|m| m.trigger == floor || m.other == floor)
            .count();
    }
    assert_eq!(
        floor_events, 0,
        "a query-only collider raises no contact or trigger event"
    );

    // Nothing held the ball up: 1.5 s of free fall from 2 m takes it far below the floor top.
    let y = app.world().get::<Transform>(ball).map(|t| t.translation.y);
    assert!(y.is_some_and(|y| y < -5.0), "{y:?}");

    let q = queries(&app);
    // A ray from above, missing the ball, still finds the query-only floor.
    let hit = q
        .raycast(Vec3::new(3.0, 5.0, 3.0), -Vec3::Y, 20.0, QueryFilter::new())
        .expect("queries find a query-only collider");
    assert_eq!(hit.entity, floor);
    assert!((hit.distance - 4.5).abs() < 1e-3, "{}", hit.distance);
    let overlap = q.overlap(
        &ColliderShape::Sphere { radius: 0.1 },
        Transform::from_translation(Vec3::new(3.0, 0.0, 3.0)),
        QueryFilter::new(),
    );
    assert_eq!(overlap, vec![floor]);

    // Queries that skip sensors still find it: its rapier sensor flag only hides it from the
    // engine's own sensor-skipping sweeps.
    let skipping = q
        .raycast(
            Vec3::new(3.0, 5.0, 3.0),
            -Vec3::Y,
            20.0,
            QueryFilter::new().exclude_sensors(),
        )
        .expect("a sensor-skipping query finds a query-only collider");
    assert_eq!(skipping.entity, floor);

    let world = app.world().resource::<PhysicsWorld>();
    assert!(world.is_query_only(floor));
    assert_eq!(world.stats().query_only_shapes, 1);
    assert_eq!(
        world.stats().sensors,
        1,
        "the query-only floor is not counted as a sensor"
    );

    // A character sweep passes through the query-only floor (top at y = 0.5).
    let mut world = app.world_mut().resource_mut::<PhysicsWorld>();
    let moved = move_character(
        &mut world,
        &CharacterBody::default(),
        0.3,
        0.5,
        (Vec3::new(3.0, 1.5, 3.0), Quat::IDENTITY),
        Vec3::new(0.0, -2.0, 0.0),
        0.8,
        0.0,
        0.0,
        None,
        1.0 / 60.0,
        1.0 / 60.0,
    );
    assert!(moved.translation.y < -1.9, "{:?}", moved.translation);
    assert!(!moved.grounded);
}

#[test]
fn sensor_with_query_only_is_rejected() {
    let mut app = app();
    app.world_mut().spawn((
        Transform::default(),
        RigidBody::static_body(),
        Collider {
            shape: boxed(Vec3::splat(1.0)),
            sensor: true,
            role: ColliderRole::QueryOnly,
            ..Collider::default()
        },
    ));
    app.update();
    let world = app.world().resource::<PhysicsWorld>();
    assert_eq!(world.stats().colliders, 0);
}
