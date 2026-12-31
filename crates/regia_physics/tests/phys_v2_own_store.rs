// SPDX-License-Identifier: MPL-2.0
//! Integration tests for the `phys_v2` own handle/body/collider store (ADR-15736).
//!
//! Exercises the public `PhysicsWorld` and ECS APIs against the Regia-owned store and verifies
//! handle allocation/reuse, direct O(1) counts/membership, ECS lifecycle edits, contact/debug
//! queries, and bit-exact snapshot save/restore. (Internal raw compatibility materialization and
//! `pipeline.step` tests live in `regia_physics::tracked_sets::tests`.)

use std::time::Duration;

use regia_app::prelude::*;
use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_scene::Transform;
use regia_scene::floating_origin::Rebase;
use regia_scene::layers::LayerParked;
use regia_scene::streaming::{OriginShifted, RebaseBlockers, RebaseHolds, StreamFrozen, StreamSet};

use regia_physics::components::{BodyHandle, BodyKind, ColliderHandle};
use regia_physics::contact_query::{collider_body_motion, contact_sample};
use regia_physics::debug_draw::{PhysicsDebugKinds, collect_lines};
use regia_physics::{
    ActiveEvents, Collider, ColliderShape, CollisionLayer, ExternalForce, ExternalImpulse, Mass,
    PhysicsLayers, PhysicsPlugin, PhysicsWorld, QueryFilter, RigidBody, ShapeAxis, Teleport, Velocity,
    WorldQueries,
};

fn test_app() -> App {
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

fn step(app: &mut App, n: u32) {
    for _ in 0..n {
        app.update();
    }
}

/// Direct `body_count`, `collider_count`, `contains_body`, and `contains_collider` stay accurate
/// across ECS spawn, despawn, and slot-reuse with generation bump.
#[test]
fn own_store_len_is_empty_contains_and_generation_reuse() {
    let mut app = test_app();
    {
        let physics = app.world().resource::<PhysicsWorld>();
        assert_eq!(physics.body_count(), 0);
        assert_eq!(physics.collider_count(), 0);
    }

    let floor = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(20.0, 0.5, 20.0),
                },
                ..Collider::default()
            },
        ))
        .id();
    let box_a = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                ..Collider::default()
            },
        ))
        .id();
    let box_b = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(3.0, 2.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.4 },
                ..Collider::default()
            },
        ))
        .id();
    step(&mut app, 2);

    let h_floor = *app.world().get::<BodyHandle>(floor).expect("floor handle");
    let h_a = *app.world().get::<BodyHandle>(box_a).expect("box_a body handle");
    let c_a = *app
        .world()
        .get::<ColliderHandle>(box_a)
        .expect("box_a collider handle");
    let h_b = *app.world().get::<BodyHandle>(box_b).expect("box_b body handle");

    {
        let physics = app.world().resource::<PhysicsWorld>();
        assert_eq!(physics.body_count(), 3);
        assert_eq!(physics.collider_count(), 3);
        assert!(physics.contains_body(h_floor));
        assert!(physics.contains_body(h_a));
        assert!(physics.contains_body(h_b));
        assert!(physics.contains_collider(c_a));
    }

    app.world_mut().despawn(box_a);
    step(&mut app, 1);

    {
        let physics = app.world().resource::<PhysicsWorld>();
        assert_eq!(physics.body_count(), 2);
        assert_eq!(physics.collider_count(), 2);
        assert!(!physics.contains_body(h_a));
        assert!(!physics.contains_collider(c_a));
    }

    let box_c = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(-3.0, 2.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Capsule {
                    half_height: 0.35,
                    radius: 0.25,
                    axis: ShapeAxis::Y,
                },
                ..Collider::default()
            },
        ))
        .id();
    step(&mut app, 2);

    let h_c = *app.world().get::<BodyHandle>(box_c).expect("box_c body handle");
    let c_c = *app
        .world()
        .get::<ColliderHandle>(box_c)
        .expect("box_c collider handle");
    assert_eq!(h_c.into_raw_parts().0, h_a.into_raw_parts().0);
    assert_ne!(h_c.into_raw_parts().1, h_a.into_raw_parts().1);
    assert_eq!(c_c.into_raw_parts().0, c_a.into_raw_parts().0);
    assert_ne!(c_c.into_raw_parts().1, c_a.into_raw_parts().1);

    let physics = app.world().resource::<PhysicsWorld>();
    assert_eq!(physics.body_count(), 3);
    assert_eq!(physics.collider_count(), 3);
    assert!(physics.contains_body(h_c));
    assert!(!physics.contains_body(h_a));
    assert!(physics.contains_collider(c_c));
    assert!(!physics.contains_collider(c_a));
}

/// ECS lifecycle operations (property edits, explicit mass, teleport, layer-table replacement,
/// parking, contacts, debug draw, queries) all work cleanly through the own store.
#[test]
fn own_store_ecs_edits_teleport_layers_park_contacts_and_debug_draw() {
    let mut app = test_app();
    let floor = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(20.0, 0.5, 20.0),
                },
                active_events: ActiveEvents {
                    collision: true,
                    contact_force: false,
                },
                ..Collider::default()
            },
        ))
        .id();
    let mover = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.6, 0.0)),
            RigidBody::dynamic(),
            Mass::Explicit {
                mass: 4.0,
                center_of_mass: Vec3::ZERO,
                principal_inertia: Vec3::splat(1.5),
            },
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                layer: CollisionLayer::new(0),
                active_events: ActiveEvents {
                    collision: true,
                    contact_force: false,
                },
                ..Collider::default()
            },
        ))
        .id();
    step(&mut app, 45);

    {
        let physics = app.world().resource::<PhysicsWorld>();
        let mass = physics.body_mass_info(mover).expect("mass info");
        assert!(
            mass.mass > 4.0,
            "explicit mass adds to collider mass: {}",
            mass.mass
        );
        let sample = contact_sample(physics, mover, floor).expect("resting contact sample");
        assert!(
            sample.normal.y < -0.9,
            "mover -> floor normal: {:?}",
            sample.normal
        );
        let motion = collider_body_motion(physics, mover).expect("motion");
        assert!(motion.dynamic);
        assert!(motion.inverse_mass > 0.0);

        let mut lines = Vec::new();
        let _ = collect_lines(
            physics,
            PhysicsDebugKinds {
                contacts: true,
                joints: true,
                centers_of_mass: true,
                aero: false,
            },
            &mut lines,
        );
        assert!(!lines.is_empty(), "debug lines collected for contacts and COM");
    }

    // Edit body properties and switch Mass::Explicit -> Mass::Auto, plus Teleport.
    {
        let world = app.world_mut();
        let mut rb = world.get_mut::<RigidBody>(mover).expect("mover body");
        rb.gravity_scale = 0.25;
        rb.linear_damping = 0.5;
        *world.get_mut::<Mass>(mover).expect("mover mass") = Mass::Auto;
        world
            .get_mut::<Transform>(mover)
            .expect("mover transform")
            .translation = Vec3::new(5.0, 3.0, 0.0);
        world.entity_mut(mover).insert(Teleport);
    }
    step(&mut app, 2);

    let after_tp = app
        .world()
        .get::<Transform>(mover)
        .expect("teleported transform")
        .translation;
    assert!((after_tp.x - 5.0).abs() < 0.05, "teleport x = {}", after_tp.x);
    assert!(after_tp.y > 2.5, "teleport y = {}", after_tp.y);

    // Replace PhysicsLayers table: disable layer 0 vs layer 0 collisions, then re-enable.
    let disabled_layers = PhysicsLayers::from_file(&regia_physics::layers::LayerFile {
        layers: vec![regia_physics::layers::LayerEntry::new(0, "default")],
        collides: Vec::new(),
        queries: vec![("default".to_owned(), "default".to_owned())],
    })
    .expect("valid layer table");
    app.insert_resource(disabled_layers);
    step(&mut app, 1);

    // With layer 0's collision filter cleared, unfiltered `WorldQueries` sees no match.
    {
        let physics = app.world().resource::<PhysicsWorld>();
        let queries = WorldQueries {
            world: physics,
            layers: None,
        };
        let hit = queries.raycast(Vec3::new(5.0, 10.0, 0.0), Vec3::NEG_Y, 20.0, QueryFilter::new());
        assert_eq!(hit.map(|h| h.entity), None);
    }

    // Re-enable layer 0 self-collision live without rebuilding bodies; raycast hits again.
    let enabled_layers = PhysicsLayers::from_file(&regia_physics::layers::LayerFile {
        layers: vec![regia_physics::layers::LayerEntry::new(0, "default")],
        collides: vec![("default".to_owned(), "default".to_owned())],
        queries: vec![("default".to_owned(), "default".to_owned())],
    })
    .expect("valid layer table");
    app.insert_resource(enabled_layers);
    step(&mut app, 1);

    {
        let physics = app.world().resource::<PhysicsWorld>();
        let queries = WorldQueries {
            world: physics,
            layers: None,
        };
        let hit = queries.raycast(Vec3::new(5.0, 10.0, 0.0), Vec3::NEG_Y, 20.0, QueryFilter::new());
        assert_eq!(hit.map(|h| h.entity), Some(mover));
    }

    // Force + impulse + velocity writes work cleanly.
    app.world_mut().entity_mut(mover).insert((
        ExternalForce {
            force: Vec3::new(10.0, 0.0, 0.0),
            torque: Vec3::ZERO,
        },
        ExternalImpulse {
            impulse: Vec3::new(0.0, 2.0, 0.0),
            torque_impulse: Vec3::ZERO,
        },
        Velocity {
            linear: Vec3::new(1.0, 0.0, 0.0),
            angular: Vec3::ZERO,
        },
    ));
    step(&mut app, 5);
    assert!(
        app.world()
            .get::<Transform>(mover)
            .expect("pushed transform")
            .translation
            .x
            > 5.05
    );

    // Park and unpark.
    app.world_mut().entity_mut(mover).insert(LayerParked {
        restore: regia_scene::prelude::Visibility::Inherited,
        inherited: false,
    });
    step(&mut app, 1);
    assert_eq!(app.world().resource::<PhysicsWorld>().body_count(), 1);
    app.world_mut().entity_mut(mover).remove::<LayerParked>();
    step(&mut app, 2);
    assert_eq!(app.world().resource::<PhysicsWorld>().body_count(), 2);
}

/// Snapshot save/restore keeps `state_digest()` and `backend_state_hash()` bit-exact.
#[test]
fn own_store_save_restore_is_bit_exact() {
    let mut app = test_app();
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
    let dynamic_body = app
        .world_mut()
        .spawn((
            Transform {
                translation: Vec3::new(0.0, 3.0, 0.0),
                rotation: Quat::from_rotation_z(0.2),
                ..Transform::default()
            },
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(0.4, 0.5, 0.6),
                },
                ..Collider::default()
            },
        ))
        .id();
    step(&mut app, 15);

    let snap = app
        .world()
        .resource::<PhysicsWorld>()
        .save_backend_state()
        .expect("save");
    step(&mut app, 30);
    let expected_digest = app.world().resource::<PhysicsWorld>().state_digest();
    let expected_hash = app
        .world()
        .resource::<PhysicsWorld>()
        .backend_state_hash()
        .expect("core hash");

    // Diverge, then restore and re-step.
    {
        let handle = *app
            .world()
            .get::<BodyHandle>(dynamic_body)
            .expect("dynamic body handle");
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        assert!(physics.set_body_kind(handle, BodyKind::Dynamic, true));
        assert!(physics.set_body_linear_velocity(handle, Vec3::new(15.0, 5.0, 0.0), true));
    }
    step(&mut app, 10);
    app.world_mut()
        .resource_mut::<PhysicsWorld>()
        .restore_backend_state(&snap)
        .expect("restore");
    step(&mut app, 30);

    let got_digest = app.world().resource::<PhysicsWorld>().state_digest();
    let got_hash = app
        .world()
        .resource::<PhysicsWorld>()
        .backend_state_hash()
        .expect("core hash");
    assert_eq!(got_digest, expected_digest);
    assert_eq!(got_hash, expected_hash);
}

/// An origin shift pending for the next fixed step.
#[derive(Resource, Default)]
struct PendingShift(Option<Vec3>);

/// `StreamSet::Rebase` for the tests: shifts the root transforms and writes `OriginShifted`.
fn apply_pending_shift(
    mut pending: ResMut<PendingShift>,
    mut roots: Query<&mut Transform, Without<ChildOf>>,
    mut shifted: MessageWriter<OriginShifted>,
) {
    let Some(shift) = pending.0.take() else {
        return;
    };
    for mut transform in &mut roots {
        transform.translation -= shift;
    }
    shifted.write(OriginShifted {
        rebase: Rebase {
            cell_delta: [1, 0, 0],
            shift: shift.to_array(),
        },
        origin_cell: [1, 0, 0],
    });
}

fn streaming_app() -> App {
    let mut app = test_app();
    app.configure_sets(
        FixedUpdate,
        (StreamSet::Sources, StreamSet::Rebase, StreamSet::Plan).chain(),
    );
    app.init_resource::<RebaseBlockers>()
        .init_resource::<RebaseHolds>()
        .init_resource::<PendingShift>()
        .add_systems(FixedUpdate, apply_pending_shift.in_set(StreamSet::Rebase));
    app
}

fn spawn_unit_box(app: &mut App, at: Vec3) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(at),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                ..Collider::default()
            },
            Mass::Explicit {
                mass: 1.0,
                center_of_mass: Vec3::ZERO,
                principal_inertia: Vec3::splat(1.0 / 6.0),
            },
        ))
        .id()
}

/// The body's position and linear velocity in the store; asserts that every other reader (the pose
/// and velocity by handle) gives the same values.
fn motion(app: &App, entity: Entity) -> (Vec3, Vec3) {
    let handle = *app.world().get::<BodyHandle>(entity).expect("body handle");
    let physics = app.world().resource::<PhysicsWorld>();
    let snapshot = physics.body_snapshot(handle).expect("snapshot");
    let (translation, _) = physics.body_pose(handle).expect("pose");
    let (linear, _) = physics.body_velocity(handle).expect("velocity");
    assert_eq!(
        translation, snapshot.translation,
        "body_pose and body_snapshot disagree"
    );
    assert_eq!(
        linear, snapshot.linear_velocity,
        "body_velocity and body_snapshot disagree"
    );
    (snapshot.translation, snapshot.linear_velocity)
}

/// Regression: freezing a body removed it from the solver without saving where it was, so the store
/// kept the spawn pose and velocity, and thawing threw the body back to its start.
#[test]
fn a_frozen_body_keeps_its_pose_and_velocity_and_resumes_from_them() {
    let mut app = streaming_app();
    let body = spawn_unit_box(&mut app, Vec3::new(0.0, 100.0, 0.0));
    step(&mut app, 30);
    let (falling_at, falling_with) = motion(&app, body);
    assert!(
        falling_at.y < 99.0 && falling_with.y < -4.0,
        "the box fell: {falling_at:?}"
    );

    app.world_mut().entity_mut(body).insert(StreamFrozen);
    step(&mut app, 1);
    let (frozen_at, frozen_with) = motion(&app, body);
    assert!(
        (frozen_at - falling_at).length() < 0.2,
        "{falling_at:?} froze at {frozen_at:?}"
    );
    assert!(
        (frozen_with - falling_with).length() < 0.4,
        "{falling_with:?} froze with {frozen_with:?}"
    );
    step(&mut app, 20);
    assert_eq!(
        motion(&app, body),
        (frozen_at, frozen_with),
        "a frozen body moved"
    );
    let shown = app.world().get::<Transform>(body).expect("transform").translation;
    assert!(
        (shown - frozen_at).length() < 1e-4,
        "{shown:?} against {frozen_at:?}"
    );

    app.world_mut().entity_mut(body).remove::<StreamFrozen>();
    step(&mut app, 1);
    let (thawed_at, thawed_with) = motion(&app, body);
    assert!(
        (thawed_at - frozen_at).length() < 0.2,
        "{frozen_at:?} thawed at {thawed_at:?}"
    );
    assert!(
        (thawed_with - frozen_with).length() < 0.4,
        "{frozen_with:?} thawed with {thawed_with:?}"
    );
}

/// Regression: an origin shift moved the store's record of a frozen body but not the copy that
/// `body_pose` reads once something had read it, so the two were one shift apart.
#[test]
fn an_origin_shift_moves_a_frozen_body_for_every_reader() {
    let mut app = streaming_app();
    let body = spawn_unit_box(&mut app, Vec3::new(1000.0, 100.0, 0.0));
    step(&mut app, 10);
    app.world_mut().entity_mut(body).insert(StreamFrozen);
    step(&mut app, 2);
    let (before, velocity) = motion(&app, body);

    let shift = Vec3::new(1024.0, 0.0, 2048.0);
    app.world_mut().resource_mut::<PendingShift>().0 = Some(shift);
    step(&mut app, 2);
    let (after, still) = motion(&app, body);
    assert_eq!(after, before - shift);
    assert_eq!(still, velocity);
    let shown = app.world().get::<Transform>(body).expect("transform").translation;
    assert!((shown - after).length() < 1e-3, "{shown:?} against {after:?}");

    app.world_mut().entity_mut(body).remove::<StreamFrozen>();
    step(&mut app, 1);
    let (thawed, _) = motion(&app, body);
    assert!((thawed - after).length() < 0.2, "{after:?} thawed at {thawed:?}");
}

/// A teleport given while the body is frozen holds, and the thawed body goes on from there.
#[test]
fn a_teleport_reaches_a_frozen_body() {
    let mut app = streaming_app();
    let body = spawn_unit_box(&mut app, Vec3::new(0.0, 100.0, 0.0));
    step(&mut app, 10);
    app.world_mut().entity_mut(body).insert(StreamFrozen);
    step(&mut app, 2);

    let target = Vec3::new(50.0, 200.0, -25.0);
    app.world_mut()
        .entity_mut(body)
        .insert((Transform::from_translation(target), Teleport));
    step(&mut app, 2);
    assert_eq!(motion(&app, body).0, target);
    app.world_mut().entity_mut(body).remove::<StreamFrozen>();
    step(&mut app, 1);
    let (thawed, _) = motion(&app, body);
    assert!(
        (thawed - target).length() < 0.2,
        "{target:?} thawed at {thawed:?}"
    );
}

/// A constant `ExternalForce` is written once, when the component changes, so it has to survive a
/// freeze: the thawed body speeds up as fast as it did before.
#[test]
fn a_constant_force_acts_again_after_a_freeze() {
    let mut app = streaming_app();
    let body = spawn_unit_box(&mut app, Vec3::new(0.0, 500.0, 0.0));
    app.world_mut().entity_mut(body).insert(ExternalForce {
        force: Vec3::new(6.0, 0.0, 0.0),
        torque: Vec3::ZERO,
    });
    step(&mut app, 5);
    let start = motion(&app, body).1.x;
    step(&mut app, 30);
    let gain = motion(&app, body).1.x - start;
    // An explicit mass adds to the collider's own (1 kg here).
    let handle = *app.world().get::<BodyHandle>(body).expect("body handle");
    let physics = app.world().resource::<PhysicsWorld>();
    let mass = physics.body_snapshot(handle).expect("snapshot").mass;
    let expected = 6.0 / mass * 0.5;
    assert!(
        (gain - expected).abs() < 1.0e-3,
        "{gain} m/s in half a second, expected {expected}"
    );

    app.world_mut().entity_mut(body).insert(StreamFrozen);
    step(&mut app, 10);
    let frozen = motion(&app, body).1.x;
    app.world_mut().entity_mut(body).remove::<StreamFrozen>();
    step(&mut app, 30);
    let again = motion(&app, body).1.x - frozen;
    assert!(
        (again - gain).abs() < 0.1,
        "{gain} m/s before the freeze, {again} m/s after it"
    );
}

/// Something no physics system reads.
#[derive(Component)]
struct Unrelated;

/// The state of a heap of boxes after every box got new damping in one step. With `moved_rows`, an
/// unrelated component has moved the first boxes behind the others in the ECS tables.
fn heap_hash_after_a_damping_edit(moved_rows: bool) -> (u64, u64) {
    let mut app = test_app();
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
    let boxes: Vec<Entity> = (0_u8..12)
        .map(|i| {
            let i = f32::from(i);
            spawn_unit_box(
                &mut app,
                Vec3::new((i * 0.7).sin() * 0.4, 0.6 + i * 1.05, (i * 1.3).cos() * 0.4),
            )
        })
        .collect();
    step(&mut app, 60);
    if moved_rows {
        for &entity in &boxes[..5] {
            app.world_mut().entity_mut(entity).insert(Unrelated);
        }
    }
    for &entity in &boxes {
        let mut body = app.world_mut().get_mut::<RigidBody>(entity).expect("body");
        body.linear_damping = 0.5;
        body.angular_damping = 1.0;
    }
    step(&mut app, 60);
    let physics = app.world().resource::<PhysicsWorld>();
    (
        physics.state_digest(),
        physics.backend_state_hash().expect("core hash"),
    )
}

/// Regression: property edits reached the solver in ECS query order, so a component physics never
/// reads changed the simulation.
#[test]
fn property_edits_do_not_depend_on_the_ecs_table_order() {
    assert_eq!(
        heap_hash_after_a_damping_edit(false),
        heap_hash_after_a_damping_edit(true)
    );
}
