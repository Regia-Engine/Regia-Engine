// SPDX-License-Identifier: MPL-2.0
//! Mass removal bench: what taking many static item bodies out of the simulation in one tick
//! costs, by despawning them (the removal sync and the backend drain) or by disabling them in
//! place (`RigidBody::set_enabled(false)` through the physics world), or by disabling them and
//! despawning them on the next tick, against a tick with none of these.
//!
//! ```text
//! cargo bench -p regia_physics --bench body_removal -- [--items N] [--units N] [--runs N]
//! ```
//!
//! The scene is a ground box, `--units` dynamic boxes resting on it and `--items` static spheres
//! in a cluster among them, stepped through the engine's ECS path at a fixed 60 Hz. Each run
//! builds the scene, steps it 30 ticks, then times the tick the action falls on (offset 0) and the
//! three ticks after it, the action calls and the update apart. The result is the median over
//! the runs per offset, in milliseconds.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_physics::{Collider, ColliderShape, PhysicsPlugin, PhysicsWorld, RigidBody, RigidBodyHandle};
use regia_scene::Transform;

/// The fixed step rate.
const STEP_HZ: f64 = 60.0;
/// Ticks before the action.
const WARMUP: usize = 30;
/// Ticks timed after the action tick.
const AFTER: usize = 3;

/// What the timed tick does to the items.
#[derive(Clone, Copy, Debug)]
enum Action {
    /// Nothing: the steady tick.
    None,
    /// Despawn every item entity.
    Despawn,
    /// Disable every item body in place.
    Disable,
    /// Disable every item body, then despawn the items at the start of the next tick: the total
    /// of taking bodies out at once and removing them later.
    DisableThenDespawn,
}

/// Builds the scene: ground, `units` dynamic boxes, `items` static spheres. Returns the items.
fn scene(units: usize, items: usize) -> (App, Vec<Entity>) {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / STEP_HZ,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = STEP_HZ;
    app.insert_resource(fixed);
    app.add_plugins(PhysicsPlugin);
    let world = app.world_mut();
    world.spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(200.0, 0.5, 200.0),
            },
            ..Collider::default()
        },
    ));
    let side = (units as f32).sqrt().ceil().max(1.0) as usize;
    for index in 0..units {
        let x = (index % side) as f32 * 3.0 - side as f32 * 1.5;
        let z = (index / side) as f32 * 3.0 - side as f32 * 1.5;
        world.spawn((
            Transform::from_translation(Vec3::new(x, 0.5, z)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                ..Collider::default()
            },
        ));
    }
    let item_side = (items as f32).sqrt().ceil().max(1.0) as usize;
    let mut out = Vec::with_capacity(items);
    for index in 0..items {
        let x = (index % item_side) as f32 * 0.6 - item_side as f32 * 0.3;
        let z = (index / item_side) as f32 * 0.6 - item_side as f32 * 0.3;
        out.push(
            world
                .spawn((
                    Transform::from_translation(Vec3::new(x, 0.25, z)),
                    RigidBody::static_body(),
                    Collider {
                        shape: ColliderShape::Sphere { radius: 0.25 },
                        ..Collider::default()
                    },
                ))
                .id(),
        );
    }
    (app, out)
}

/// One run, per offset (0 = the action tick, then the [`AFTER`] ticks): the milliseconds of the
/// action done before the update at that offset (the ECS despawns or the disable calls), and of
/// the update itself.
fn run(units: usize, items: usize, action: Action) -> [[f64; AFTER + 1]; 2] {
    let (mut app, entities) = scene(units, items);
    for _ in 0..WARMUP {
        app.update();
    }
    let mut action_ms = [0.0; AFTER + 1];
    let mut update_ms = [0.0; AFTER + 1];
    for (offset, (action_slot, update_slot)) in action_ms.iter_mut().zip(update_ms.iter_mut()).enumerate() {
        let start = Instant::now();
        match (action, offset) {
            (Action::Despawn, 0) | (Action::DisableThenDespawn, 1) => despawn(&mut app, &entities),
            (Action::Disable | Action::DisableThenDespawn, 0) => disable(&mut app, &entities),
            _ => {}
        }
        let updated = Instant::now();
        app.update();
        *action_slot = (updated - start).as_secs_f64() * 1000.0;
        *update_slot = updated.elapsed().as_secs_f64() * 1000.0;
    }
    [action_ms, update_ms]
}

/// Disables every item body in place through the physics world.
fn disable(app: &mut App, entities: &[Entity]) {
    let world = app.world_mut();
    let handles: Vec<RigidBodyHandle> = entities
        .iter()
        .filter_map(|e| world.get::<RigidBodyHandle>(*e).copied())
        .collect();
    let mut physics = world.resource_mut::<PhysicsWorld>();
    for handle in handles {
        if let Some(body) = physics.bodies.get_mut(handle.to_handle()) {
            body.set_enabled(false);
        }
    }
}

/// Despawns every item entity.
fn despawn(app: &mut App, entities: &[Entity]) {
    let world = app.world_mut();
    for entity in entities {
        world.despawn(*entity);
    }
}

/// The middle value (upper middle for an even count).
fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

fn main() -> ExitCode {
    let mut items = 1000;
    let mut units = 200;
    let mut runs = 7;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = |v: Option<String>| v.and_then(|v| v.parse::<usize>().ok());
        match arg.as_str() {
            "--items" => items = value(args.next()).unwrap_or(items),
            "--units" => units = value(args.next()).unwrap_or(units),
            "--runs" => runs = value(args.next()).unwrap_or(runs).max(1),
            // `cargo bench` passes `--bench`.
            "--bench" => {}
            other => {
                eprintln!("body_removal: unknown argument {other}");
                return ExitCode::FAILURE;
            }
        }
    }
    println!(
        "body_removal items={items} units={units} runs={runs} (ms, median per offset; offset 0 = action tick)"
    );
    for action in [
        Action::None,
        Action::Despawn,
        Action::Disable,
        Action::DisableThenDespawn,
    ] {
        let mut columns: Vec<Vec<f64>> = (0..2 * (AFTER + 1)).map(|_| Vec::with_capacity(runs)).collect();
        for _ in 0..runs {
            for (index, ms) in run(units, items, action).into_iter().flatten().enumerate() {
                if let Some(column) = columns.get_mut(index) {
                    column.push(ms);
                }
            }
        }
        let medians: Vec<String> = columns
            .into_iter()
            .map(|column| format!("{:.3}", median(column)))
            .collect();
        let (before, update) = medians.split_at(AFTER + 1);
        println!(
            "{action:?}: action {} | update {}",
            before.join(" "),
            update.join(" ")
        );
    }
    ExitCode::SUCCESS
}
