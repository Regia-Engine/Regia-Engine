// SPDX-License-Identifier: MPL-2.0
//! Mass removal of static sensor bodies (pickup items): a measurement, not a budget check.
//!
//! ```text
//! cargo test --release -p regia_physics --test mass_removal_probe -- --ignored --nocapture
//! ```
//!
//! Prints the cost per removed body for direct `PhysicsWorld::remove_body` calls and for a
//! despawn frame, at two world sizes, so a per-body cost that grows with the world shows.

use std::time::{Duration, Instant};

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_physics::{Collider, ColliderShape, PhysicsPlugin, PhysicsWorld, RigidBody, RigidBodyHandle};
use regia_scene::Transform;

fn app_with(items: usize, dynamic: usize) -> (App, Vec<Entity>) {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(200.0, 0.5, 200.0),
            },
            ..Collider::default()
        },
    ));
    for i in 0..dynamic {
        let at = Vec3::new((i % 20) as f32 * 2.0 - 20.0, 0.6, (i / 20) as f32 * 2.0 - 20.0);
        app.world_mut().spawn((
            Transform::from_translation(at),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                ..Collider::default()
            },
        ));
    }
    let mut out = Vec::with_capacity(items);
    for i in 0..items {
        let at = Vec3::new((i % 100) as f32 * 1.5 - 75.0, 0.3, (i / 100) as f32 * 1.5 - 75.0);
        out.push(
            app.world_mut()
                .spawn((
                    Transform::from_translation(at),
                    RigidBody::static_body(),
                    Collider {
                        shape: ColliderShape::Sphere { radius: 0.3 },
                        sensor: true,
                        ..Collider::default()
                    },
                ))
                .id(),
        );
    }
    for _ in 0..10 {
        app.update();
    }
    (app, out)
}

fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

#[test]
#[ignore = "timing probe; run in release with --ignored --nocapture"]
fn mass_removal_cost_per_body() {
    for items in [1000usize, 4000] {
        // Direct removal through the world API, the first 1000 items.
        let (mut app, ents) = app_with(items, 200);
        let handles: Vec<RigidBodyHandle> = ents[..1000]
            .iter()
            .filter_map(|&e| app.world().get::<RigidBodyHandle>(e).copied())
            .collect();
        let start = Instant::now();
        {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            for &h in &handles {
                physics.remove_body(h.to_handle());
            }
        }
        let direct = ms(start);
        let start = Instant::now();
        app.update();
        let after_direct = ms(start);

        // Despawn frame: 1000 entities, one update.
        let (mut app, ents) = app_with(items, 200);
        let start = Instant::now();
        app.update();
        let quiet = ms(start);
        let start = Instant::now();
        for &e in &ents[..1000] {
            app.world_mut().despawn(e);
        }
        let despawn_calls = ms(start);
        let start = Instant::now();
        app.update();
        let frame = ms(start);
        let start = Instant::now();
        app.update();
        let next = ms(start);
        println!(
            "items {items}: remove_body x1000 {direct:.2} ms ({:.2} us/body), next update {after_direct:.2}; \
             quiet frame {quiet:.2}, despawn calls {despawn_calls:.2}, despawn frame {frame:.2}, next {next:.2}",
            direct * 1000.0 / handles.len().max(1) as f64
        );
    }
}

/// The step times of the last step, one line.
fn step_line(app: &App) -> String {
    let t = app.world().resource::<PhysicsWorld>().stats().step_times;
    format!(
        "sync {:.2} broad {:.2} narrow {:.2} solve {:.2} final {:.2} events {:.2} write {:.2}",
        t.sync_ms,
        t.broadphase_ms,
        t.narrowphase_ms,
        t.solver_ms,
        t.finalize_ms,
        t.events_ms,
        t.write_back_ms
    )
}

/// Spawns 1000 sensors in one frame into a world that already holds `items` of them.
fn spawn_burst(app: &mut App, seed: usize) -> Vec<Entity> {
    (0..1000)
        .map(|i| {
            let at = Vec3::new(
                ((i * 7 + seed) % 97) as f32 * 1.1 - 50.0,
                0.3,
                ((i * 13 + seed) % 89) as f32 * 1.1 - 50.0,
            );
            app.world_mut()
                .spawn((
                    Transform::from_translation(at),
                    RigidBody::static_body(),
                    Collider {
                        shape: ColliderShape::Sphere { radius: 0.3 },
                        sensor: true,
                        ..Collider::default()
                    },
                ))
                .id()
        })
        .collect()
}

#[test]
#[ignore = "timing probe; run in release with --ignored --nocapture"]
fn mass_spawn_cost_per_body() {
    for items in [0usize, 1000, 4000] {
        let (mut app, _) = app_with(items, 200);
        for round in 0..3 {
            let start = Instant::now();
            app.update();
            let quiet = ms(start);
            let quiet_step = step_line(&app);
            let start = Instant::now();
            let burst = spawn_burst(&mut app, round);
            let spawn_calls = ms(start);
            let start = Instant::now();
            app.update();
            let frame = ms(start);
            let frame_step = step_line(&app);
            let start = Instant::now();
            app.update();
            let next = ms(start);
            let next_step = step_line(&app);
            println!(
                "items {items} round {round}: quiet {quiet:.2} [{quiet_step}]; spawn calls {spawn_calls:.2}; \
                 spawn frame {frame:.2} [{frame_step}]; next {next:.2} [{next_step}]"
            );
            let start = Instant::now();
            for e in burst {
                app.world_mut().despawn(e);
            }
            let despawn_calls = ms(start);
            let start = Instant::now();
            app.update();
            let frame = ms(start);
            println!(
                "items {items} round {round}: despawn calls {despawn_calls:.2}; removal frame {frame:.2} [{}]",
                step_line(&app)
            );
        }
    }
}
