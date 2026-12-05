// SPDX-License-Identifier: MPL-2.0
//! A `PhysicsLayers` table inserted at run time must reach colliders that were created before
//! it: the interaction groups of every existing rapier collider are re-applied (in handle
//! order) without rebuilding the collider, so handles and the broad-phase order are kept
//! (ADR-1347). Acceptance: a box on "props" resting on a "world" plate falls on the step after
//! a new table with that pair switched off is inserted, and every collider handle is unchanged.
//!
//! Provenance: the pipeline exercised is rapier3d (Apache-2.0); the expectations are elementary
//! mechanics (a body whose only support is filtered out accelerates under gravity).

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_physics::{
    Collider, ColliderHandle, ColliderShape, CollisionLayer, LayerEntry, LayerFile, PhysicsLayers,
    PhysicsPlugin, PhysicsPose, RigidBody,
};
use regia_scene::Transform;

fn table(collides_world_props: bool) -> PhysicsLayers {
    let mut collides = vec![("world".to_owned(), "world".to_owned())];
    if collides_world_props {
        collides.push(("world".to_owned(), "props".to_owned()));
    }
    PhysicsLayers::from_file(&LayerFile {
        layers: vec![LayerEntry::new(0, "world"), LayerEntry::new(1, "props")],
        collides,
        queries: vec![
            ("world".to_owned(), "world".to_owned()),
            ("props".to_owned(), "world".to_owned()),
        ],
    })
    .expect("test table builds")
}

/// One fixed step per update: a manual 1/60 s frame clock at a 60 Hz fixed rate.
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

fn steps(app: &mut App, count: usize) {
    for _ in 0..count {
        app.update();
    }
}

fn pose(app: &App, entity: Entity) -> Vec3 {
    app.world()
        .get::<PhysicsPose>(entity)
        .expect("physics pose")
        .translation
}

struct Pair {
    plate: Entity,
    box_entity: Entity,
}

/// A dynamic half-unit box on layer "props" (index 1) resting on a static plate on layer
/// "world" (index 0); the pair collides in the initial table.
fn resting_box(app: &mut App) -> Pair {
    app.world_mut().insert_resource(table(true));
    let plate = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(5.0, 0.05, 5.0),
                },
                layer: CollisionLayer::new(0),
                ..Collider::default()
            },
        ))
        .id();
    let box_entity = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(0.5, 0.5, 0.5),
                },
                restitution: 0.0,
                layer: CollisionLayer::new(1),
                ..Collider::default()
            },
        ))
        .id();
    steps(app, 240);
    Pair { plate, box_entity }
}

fn collider_handles(app: &App, entities: &[Entity]) -> Vec<(Entity, (u32, u32))> {
    entities
        .iter()
        .map(|&e| {
            let handle = app.world().get::<ColliderHandle>(e).expect("collider handle");
            (e, handle.to_handle().into_raw_parts())
        })
        .collect()
}

#[test]
fn a_new_layer_table_reaches_existing_colliders_without_rebuilding() {
    let mut app = app();
    let Pair { plate, box_entity } = resting_box(&mut app);

    // Base: the box rests on the plate (plate top 0.05 + half extent 0.5).
    let rest = pose(&app, box_entity);
    assert!(
        (rest.y - 0.55).abs() < 0.02,
        "the box rests on the plate, at {rest:?}"
    );
    steps(&mut app, 120);
    assert!(
        (pose(&app, box_entity).y - rest.y).abs() < 0.01,
        "still resting before the table swap"
    );
    let handles = collider_handles(&app, &[plate, box_entity]);

    // The editor's collision-matrix write at run time: a new table with the world/props pair
    // switched off replaces the resource between steps.
    app.world_mut().insert_resource(table(false));

    // The step right after the insert: the contact no longer exists and the box falls.
    steps(&mut app, 1);
    let dropped = pose(&app, box_entity);
    assert!(
        dropped.y < rest.y - 1.0e-4,
        "the box falls on the step after the new table, at {dropped:?} (rested at {rest:?})"
    );
    steps(&mut app, 240);
    assert!(
        pose(&app, box_entity).y < -1.0,
        "the box falls through the plate: {:?}",
        pose(&app, box_entity)
    );

    // No collider was rebuilt: every handle is exactly what it was.
    assert_eq!(
        collider_handles(&app, &[plate, box_entity]),
        handles,
        "collider handles are unchanged"
    );
}

#[test]
fn reinserting_an_equal_table_changes_nothing() {
    let mut app = app();
    let Pair { box_entity, .. } = resting_box(&mut app);
    let rest = pose(&app, box_entity);

    // A game re-inserting a table with identical content (a settings round-trip) must not
    // disturb the world: the box keeps resting exactly where it was.
    app.world_mut().insert_resource(table(true));
    steps(&mut app, 120);
    assert!(
        (pose(&app, box_entity).y - rest.y).abs() < 0.01,
        "an equal table leaves the resting box alone"
    );
}
