// SPDX-License-Identifier: MPL-2.0
//! Mid-run edits through the `phys_v2` facade stay deterministic (ADR-15083): a scene stepped
//! with a fixed sequence of body/collider edits — add, remove, teleport, mass change, shape
//! change and sleep/wake — lands on the same core `StateHash` and facade digest every run, and
//! the edits move the scene (so a sync/write-back path that silently drops an edit cannot pass).
//!
//! The edits go through the ECS facade systems (`sync_added_bodies`, `sync_removed`,
//! `sync_body_properties`, `sync_collider_changes`, `sync_velocity_and_forces`), so they exercise
//! the same mirror/rebuild/mass/write-back paths the facade's `sync_bodies` walks every step.

#![cfg(all(feature = "phys_v2", not(feature = "rapier")))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::ecs::message::{MessageCursor, Messages};
use regia_ecs::prelude::Entity;
use regia_physics::{
    ActiveEvents, Collider, ColliderShape, CollisionEnded, CollisionStarted, Mass, PhysicsPlugin,
    PhysicsWorld, RigidBody, Teleport, Velocity,
};
use regia_scene::Transform;

const SETTLE: u32 = 30;
const MID: u32 = 12;
const TAIL: u32 = 20;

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

fn at(x: f32, y: f32, z: f32) -> Transform {
    Transform::from_translation(Vec3::new(x, y, z))
}

fn boxed(half: f32) -> ColliderShape {
    ColliderShape::Box {
        half_extents: Vec3::splat(half),
    }
}

fn solid(shape: ColliderShape) -> Collider {
    Collider {
        shape,
        ..Collider::default()
    }
}

fn run(app: &mut App, steps: u32) {
    for _ in 0..steps {
        app.update();
    }
}

/// The core state hash and the facade digest of the world.
fn hashes(app: &App) -> (u64, u64) {
    let physics = app.world().resource::<PhysicsWorld>();
    let core = physics
        .backend_state_hash()
        .expect("phys_v2 reports a core state hash");
    (core, physics.state_digest())
}

/// Builds the scene and steps it with the mid-run edits applied, returning the final hashes.
fn edited_scene(apply_edits: bool) -> (u64, u64) {
    let mut app = app();
    let world = app.world_mut();
    let floor = world
        .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid(boxed(20.0))))
        .id();
    let b0 = world
        .spawn((at(0.0, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
        .id();
    let b1 = world
        .spawn((at(0.0, 1.8, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
        .id();
    let b2 = world
        .spawn((at(2.0, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
        .id();
    // A body created asleep, woken later: exercises the sleep/wake write-back path.
    let b3 = world
        .spawn((
            at(3.0, 0.6, 0.0),
            RigidBody {
                start_asleep: true,
                ..RigidBody::dynamic()
            },
            solid(boxed(0.5)),
        ))
        .id();
    let _ = floor;

    run(&mut app, SETTLE);

    if apply_edits {
        // Teleport b0 straight up.
        app.world_mut().entity_mut(b0).insert(Teleport);
        app.world_mut()
            .get_mut::<Transform>(b0)
            .expect("transform")
            .translation
            .y += 5.0;
        // Mass change on b1 (explicit mass replaces the collider-derived one).
        app.world_mut().entity_mut(b1).insert(Mass::Explicit {
            mass: 3.0,
            center_of_mass: Vec3::ZERO,
            principal_inertia: Vec3::splat(1.0),
        });
        // Shape change on b2 (a larger box changes the signature and the AABB).
        app.world_mut().get_mut::<Collider>(b2).expect("collider").shape = boxed(1.0);
    }

    run(&mut app, MID);

    if apply_edits {
        // Add a new body mid-run (a fresh mirror and rebuild).
        let b4 = app
            .world_mut()
            .spawn((at(4.0, 1.0, 0.0), RigidBody::dynamic(), solid(boxed(0.4))))
            .id();
        // Remove b1 (its core body and joints leave first).
        app.world_mut().despawn(b1);
        let _ = b4;
    }

    run(&mut app, MID);

    if apply_edits {
        // Wake b3 (created asleep) with a velocity write.
        app.world_mut().entity_mut(b3).insert(Velocity {
            linear: Vec3::new(0.0, 1.5, 0.0),
            angular: Vec3::ZERO,
        });
    }

    run(&mut app, TAIL);
    hashes(&app)
}

#[test]
fn phys_v2_mid_run_edits_stay_deterministic() {
    let a = edited_scene(true);
    let b = edited_scene(true);
    assert_eq!(a, b, "two runs of the edited scene diverged");
}

#[test]
fn phys_v2_mid_run_edits_move_the_scene() {
    let edited = edited_scene(true);
    let unedited = edited_scene(false);
    assert_ne!(
        edited, unedited,
        "the edits changed nothing: a sync/write-back path dropped them"
    );
}

const EDIT_TELEPORT: u32 = 1;
const EDIT_MASS: u32 = 2;
const EDIT_SHAPE: u32 = 4;
const EDIT_ADD: u32 = 8;
const EDIT_REMOVE: u32 = 16;
const EDIT_WAKE: u32 = 32;
const EDIT_ALL: u32 = EDIT_TELEPORT | EDIT_MASS | EDIT_SHAPE | EDIT_ADD | EDIT_REMOVE | EDIT_WAKE;

/// One edit per surviving body, spaced so the bodies do not touch each other. Mass is applied to
/// a body that stays in the world: the combined scene's mass edit is on a body that is later
/// removed, so that hash alone cannot show a dropped mass write.
fn one_edit_scene(mask: u32) -> (u64, u64) {
    let mut app = app();
    let world = app.world_mut();
    let _floor = world
        .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid(boxed(80.0))))
        .id();
    let b_tele = world
        .spawn((at(0.0, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
        .id();
    let b_mass = world
        .spawn((at(8.0, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
        .id();
    let b_shape = world
        .spawn((at(16.0, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
        .id();
    let b_remove = world
        .spawn((at(24.0, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
        .id();
    let b_wake = world
        .spawn((
            at(32.0, 0.6, 0.0),
            RigidBody {
                start_asleep: true,
                ..RigidBody::dynamic()
            },
            solid(boxed(0.5)),
        ))
        .id();

    run(&mut app, SETTLE);

    if mask & EDIT_TELEPORT != 0 {
        app.world_mut().entity_mut(b_tele).insert(Teleport);
        app.world_mut()
            .get_mut::<Transform>(b_tele)
            .expect("transform")
            .translation
            .y += 5.0;
    }
    if mask & EDIT_MASS != 0 {
        app.world_mut().entity_mut(b_mass).insert(Mass::Explicit {
            mass: 8.0,
            center_of_mass: Vec3::ZERO,
            principal_inertia: Vec3::splat(2.0),
        });
    }
    if mask & EDIT_SHAPE != 0 {
        app.world_mut()
            .get_mut::<Collider>(b_shape)
            .expect("collider")
            .shape = boxed(1.25);
    }
    if mask & EDIT_REMOVE != 0 {
        app.world_mut().despawn(b_remove);
    }

    run(&mut app, MID);

    if mask & EDIT_ADD != 0 {
        app.world_mut()
            .spawn((at(40.0, 1.0, 0.0), RigidBody::dynamic(), solid(boxed(0.4))));
    }
    if mask & EDIT_WAKE != 0 {
        app.world_mut().entity_mut(b_wake).insert(Velocity {
            linear: Vec3::new(0.0, 1.5, 0.0),
            angular: Vec3::ZERO,
        });
    }

    run(&mut app, TAIL);
    hashes(&app)
}

#[test]
fn phys_v2_each_mid_run_edit_moves_the_hash() {
    let all = one_edit_scene(EDIT_ALL);
    assert_eq!(all, one_edit_scene(EDIT_ALL), "the per-edit scene diverged");
    for (bit, name) in [
        (EDIT_TELEPORT, "teleport"),
        (EDIT_MASS, "mass"),
        (EDIT_SHAPE, "shape"),
        (EDIT_ADD, "add"),
        (EDIT_REMOVE, "remove"),
        (EDIT_WAKE, "wake"),
    ] {
        let dropped = one_edit_scene(EDIT_ALL & !bit);
        assert_ne!(
            all, dropped,
            "dropping the {name} edit left the state hash unchanged"
        );
    }
}

fn read_new<M: regia_ecs::ecs::message::Message + Clone>(app: &App, cursor: &mut MessageCursor<M>) -> Vec<M> {
    cursor
        .read(app.world().resource::<Messages<M>>())
        .cloned()
        .collect()
}

fn involves(event_a: Entity, event_b: Entity, entity: Entity) -> bool {
    event_a == entity || event_b == entity
}

/// A body removed and a new body created in the same step may reuse the core slot. Contacts from
/// the removed body must not be reported on the new body, and the new body's pose must stay its
/// own.
#[test]
fn phys_v2_reused_slot_does_not_inherit_the_removed_contact() {
    let mut app = app();
    let floor = app
        .world_mut()
        .spawn((
            at(0.0, -0.5, 0.0),
            RigidBody::static_body(),
            Collider {
                shape: boxed(20.0),
                active_events: ActiveEvents {
                    collision: true,
                    contact_force: false,
                },
                ..Collider::default()
            },
        ))
        .id();
    let removed = app
        .world_mut()
        .spawn((
            at(0.0, 0.6, 0.0),
            RigidBody::dynamic(),
            Collider {
                shape: boxed(0.5),
                active_events: ActiveEvents {
                    collision: true,
                    contact_force: false,
                },
                ..Collider::default()
            },
        ))
        .id();

    let mut started = MessageCursor::<CollisionStarted>::default();
    let mut ended = MessageCursor::<CollisionEnded>::default();
    let mut saw_removed = false;
    for _ in 0..SETTLE {
        app.update();
        saw_removed |= read_new::<CollisionStarted>(&app, &mut started)
            .into_iter()
            .any(|event| {
                involves(event.entity_a, event.entity_b, removed)
                    && involves(event.entity_a, event.entity_b, floor)
            });
        let _ = read_new::<CollisionEnded>(&app, &mut ended);
    }
    assert!(saw_removed, "the removed body never contacted the floor");

    app.world_mut().despawn(removed);
    let spawned = app
        .world_mut()
        .spawn((
            at(30.0, 2.0, 0.0),
            RigidBody::dynamic(),
            Collider {
                shape: boxed(0.5),
                active_events: ActiveEvents {
                    collision: true,
                    contact_force: false,
                },
                ..Collider::default()
            },
        ))
        .id();
    app.update();

    let started_on_new = read_new::<CollisionStarted>(&app, &mut started)
        .into_iter()
        .any(|event| involves(event.entity_a, event.entity_b, spawned));
    let ended_on_new = read_new::<CollisionEnded>(&app, &mut ended)
        .into_iter()
        .any(|event| involves(event.entity_a, event.entity_b, spawned));
    assert!(
        !started_on_new,
        "a contact started on the new body in the step that created it, far from the floor"
    );
    assert!(!ended_on_new, "the removed body's contact ended on the new body");

    let x = app
        .world()
        .get::<Transform>(spawned)
        .expect("transform")
        .translation
        .x;
    assert!(
        (x - 30.0).abs() < 0.5,
        "the new body was written back at x={x}, the removed body's pose"
    );
}
