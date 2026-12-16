// SPDX-License-Identifier: MPL-2.0
//! A stopped position-based kinematic body must not allocate more per step than a quiet
//! static body. The drain that zeros a kinematic with no new target reuses its scratch;
//! a fresh buffer on that path shows up as extra requests after warmup.
//!
//! Its own test binary: it installs the shared counting allocator (ADR-5718).

#![cfg(all(feature = "phys_v2", not(feature = "rapier")))]

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_physics::{Collider, ColliderShape, PhysicsPlugin, RigidBody};
use regia_scene::Transform;
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

const WARMUP: u32 = 120;
const STEPS: u32 = 60;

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

fn box_collider() -> Collider {
    Collider {
        shape: ColliderShape::Box {
            half_extents: Vec3::splat(0.5),
        },
        ..Collider::default()
    }
}

fn spawn(app: &mut App, body: RigidBody) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            body,
            box_collider(),
        ))
        .id()
}

/// Steps `app` through warmup, then returns allocation requests over `STEPS` further updates.
fn steady_allocs(app: &mut App) -> u64 {
    for _ in 0..WARMUP {
        app.update();
    }
    let (_, stats) = alloc_counter::measure(|| {
        for _ in 0..STEPS {
            app.update();
        }
    });
    stats.allocs
}

#[test]
fn stopped_kinematic_step_allocates_no_more_than_a_quiet_static_body() {
    let mut quiet = app();
    spawn(&mut quiet, RigidBody::static_body());
    let quiet_allocs = steady_allocs(&mut quiet);

    let mut mover = app();
    let entity = spawn(&mut mover, RigidBody::kinematic());
    for _ in 0..10 {
        mover.update();
    }
    mover
        .world_mut()
        .get_mut::<Transform>(entity)
        .expect("kinematic transform")
        .translation
        .x = 1.0;
    let mover_allocs = steady_allocs(&mut mover);

    assert!(
        mover_allocs <= quiet_allocs,
        "a stopped position kinematic allocated {mover_allocs} times across {STEPS} steady steps; a quiet static body allocated {quiet_allocs}"
    );
}
