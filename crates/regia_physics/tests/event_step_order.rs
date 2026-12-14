// SPDX-License-Identifier: MPL-2.0
//! Physics messages across multi-step frames (specs/15 § 3 "Order across steps").
//!
//! A ball is teleported into contact with a static floor, and into a sensor, on every odd fixed
//! step and far away on every even one, so each step raises exactly one collision event and one
//! trigger event for the same pairs. Frames run three fixed steps (64 Hz fixed rate, 3/64 s
//! frames: both exact in binary, so the step count per frame never depends on rounding) or
//! none. An `Update` reader records what gameplay sees.

use std::time::Duration;

use regia_app::{App, FixedTime, FixedUpdate, TimeUpdateStrategy, Update};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_physics::{
    ActiveEvents, Collider, ColliderShape, CollisionEnded, CollisionStarted, PhysicsEvent, PhysicsPlugin,
    PhysicsSettings, PhysicsStep, PhysicsWorld, RigidBody, TeleportVelocity, TriggerEnter, TriggerExit,
    teleport,
};
use regia_scene::Transform;

const HZ: f64 = 64.0;

/// The ball the driver moves, and the two static colliders it meets.
#[derive(Resource, Clone, Copy)]
struct Scene {
    ball: Entity,
    floor: Entity,
    sensor: Entity,
}

/// What the `Update` reader saw, one entry per frame.
#[derive(Resource, Default)]
struct Seen {
    frames: Vec<FrameSeen>,
}

#[derive(Default, Debug)]
struct FrameSeen {
    /// Collision messages from the typed channels: (started, step, seq).
    collisions: Vec<(bool, u64, u32)>,
    /// Trigger messages from the typed channels: (enter, step, seq).
    triggers: Vec<(bool, u64, u32)>,
    /// The ordered channel.
    ordered: Vec<PhysicsEvent>,
}

/// Fixed-step driver: before step `k` runs, put the ball in contact (odd `k`) or far away (even
/// `k`), at rest.
fn drive(world: &mut World) {
    let Some(scene) = world.get_resource::<Scene>().copied() else {
        return;
    };
    let next = world.resource::<PhysicsWorld>().step_count() + 1;
    let y = if next % 2 == 1 { 0.49 } else { 5.0 };
    teleport(
        world,
        scene.ball,
        Transform::from_translation(Vec3::new(0.0, y, 0.0)),
        TeleportVelocity::Clear,
    );
}

fn record(
    mut seen: ResMut<Seen>,
    mut started: MessageReader<CollisionStarted>,
    mut ended: MessageReader<CollisionEnded>,
    mut enter: MessageReader<TriggerEnter>,
    mut exit: MessageReader<TriggerExit>,
    mut ordered: MessageReader<PhysicsEvent>,
) {
    let mut frame = FrameSeen::default();
    frame
        .collisions
        .extend(started.read().map(|m| (true, m.step, m.seq)));
    frame
        .collisions
        .extend(ended.read().map(|m| (false, m.step, m.seq)));
    frame.collisions.sort_by_key(|&(_, step, seq)| (step, seq));
    frame.triggers.extend(enter.read().map(|m| (true, m.step, m.seq)));
    frame.triggers.extend(exit.read().map(|m| (false, m.step, m.seq)));
    frame.triggers.sort_by_key(|&(_, step, seq)| (step, seq));
    frame.ordered.extend(ordered.read().copied());
    seen.frames.push(frame);
}

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(frame_of(3)));
    let mut fixed = FixedTime::default();
    fixed.hz = HZ;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app.insert_resource(PhysicsSettings {
        gravity: Vec3::ZERO,
        ..PhysicsSettings::default()
    });
    app.init_resource::<Seen>();
    app.add_systems(FixedUpdate, drive.before(PhysicsStep));
    app.add_systems(Update, record);

    let events = ActiveEvents {
        collision: true,
        contact_force: false,
    };
    let floor = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(10.0, 0.5, 10.0),
                },
                active_events: events,
                ..Collider::default()
            },
        ))
        .id();
    let sensor = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.5, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.3),
                },
                sensor: true,
                active_events: events,
                ..Collider::default()
            },
        ))
        .id();
    let ball = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.5 },
                active_events: events,
                ..Collider::default()
            },
        ))
        .id();
    app.insert_resource(Scene { ball, floor, sensor });
    app
}

/// A frame as long as `steps` fixed steps.
fn frame_of(steps: u32) -> Duration {
    Duration::from_secs_f64(1.0 / HZ) * steps
}

fn set_frame(app: &mut App, steps: u32) {
    app.insert_resource(TimeUpdateStrategy::ManualDuration(frame_of(steps)));
}

/// Runs one frame; returns the fixed steps it ran.
fn update(app: &mut App) -> u64 {
    let before = app.world().resource::<PhysicsWorld>().step_count();
    app.update();
    app.world().resource::<PhysicsWorld>().step_count() - before
}

/// Updates until a frame runs exactly three fixed steps (the clock's first frame may run fewer).
fn reach_three_step_frame(app: &mut App) {
    for _ in 0..4 {
        if update(app) == 3 {
            return;
        }
    }
    panic!("no 3-step frame at a 3/64 s frame and a 64 Hz fixed rate");
}

fn last_frame(app: &App) -> &FrameSeen {
    app.world()
        .resource::<Seen>()
        .frames
        .last()
        .expect("the reader ran")
}

#[test]
fn three_step_frame_delivers_started_ended_started_in_step_order() {
    let mut app = app();
    reach_three_step_frame(&mut app);
    // Settle on a frame that starts with an odd step, so it reads begin, end, begin.
    let first = app.world().resource::<PhysicsWorld>().step_count() + 1;
    if first.is_multiple_of(2) {
        assert_eq!(update(&mut app), 3);
    }
    let first = app.world().resource::<PhysicsWorld>().step_count() + 1;
    assert_eq!(update(&mut app), 3, "the frame runs three fixed steps");

    let frame = last_frame(&app);
    let kinds: Vec<bool> = frame.collisions.iter().map(|c| c.0).collect();
    assert_eq!(
        kinds,
        vec![true, false, true],
        "one pair begins, ends and begins again inside one frame: {frame:?}"
    );
    let steps: Vec<u64> = frame.collisions.iter().map(|c| c.1).collect();
    assert_eq!(
        steps,
        vec![first, first + 1, first + 2],
        "each event carries its own step"
    );
    let trigger_kinds: Vec<bool> = frame.triggers.iter().map(|t| t.0).collect();
    assert_eq!(trigger_kinds, vec![true, false, true], "{frame:?}");

    let scene = *app.world().resource::<Scene>();
    for event in &frame.ordered {
        let (a, b) = event.entities();
        match event {
            PhysicsEvent::CollisionStarted(_) | PhysicsEvent::CollisionEnded(_) => {
                assert!(
                    (a, b) == (scene.floor, scene.ball) || (a, b) == (scene.ball, scene.floor),
                    "{event:?}"
                );
            }
            PhysicsEvent::TriggerEnter(_) | PhysicsEvent::TriggerExit(_) => {
                assert_eq!(
                    (a, b),
                    (scene.sensor, scene.ball),
                    "the sensor is the trigger side"
                );
            }
            other => panic!("no forces or joints in this scene: {other:?}"),
        }
    }
    assert_eq!(
        app.world().resource::<PhysicsWorld>().stats().events_last_frame,
        6,
        "three steps, one collision and one trigger event each"
    );
}

#[test]
fn ordered_channel_is_step_seq_order_and_matches_the_typed_channels() {
    let mut app = app();
    reach_three_step_frame(&mut app);
    for _ in 0..3 {
        assert_eq!(update(&mut app), 3);
        let frame = last_frame(&app);
        let keys: Vec<(u64, u32)> = frame.ordered.iter().map(|e| (e.step(), e.seq())).collect();
        assert_eq!(keys.len(), 6, "{frame:?}");
        assert!(
            keys.windows(2).all(|w| w[0] < w[1]),
            "the ordered channel is strictly increasing in (step, seq): {keys:?}"
        );
        for pair in keys.chunks(2) {
            assert_eq!(pair[0].0, pair[1].0, "two events per step: {keys:?}");
            assert_eq!(
                (pair[0].1, pair[1].1),
                (0, 1),
                "seq restarts at 0 each step: {keys:?}"
            );
        }
        let mut typed: Vec<(u64, u32)> = frame
            .collisions
            .iter()
            .chain(&frame.triggers)
            .map(|&(_, step, seq)| (step, seq))
            .collect();
        typed.sort_unstable();
        assert_eq!(typed, keys, "the typed channels carry the same (step, seq) set");
        for event in &frame.ordered {
            let odd = event.step() % 2 == 1;
            let expected = matches!(
                (odd, event),
                (
                    true,
                    PhysicsEvent::CollisionStarted(_) | PhysicsEvent::TriggerEnter(_)
                ) | (
                    false,
                    PhysicsEvent::CollisionEnded(_) | PhysicsEvent::TriggerExit(_)
                )
            );
            assert!(expected, "odd steps begin, even steps end: {event:?}");
            assert!(PhysicsEvent::KIND_NAMES.contains(&event.kind_name()));
        }
    }
}

#[test]
fn zero_step_frame_gets_no_events_and_loses_none() {
    let mut app = app();
    reach_three_step_frame(&mut app);
    let mut delivered: Vec<u64> = Vec::new();
    let first_step = app.world().resource::<PhysicsWorld>().step_count() + 1;

    for steps in [3, 0, 0, 3, 0, 3] {
        set_frame(&mut app, steps);
        assert_eq!(update(&mut app), u64::from(steps), "frame of {steps} steps");
        let frame = last_frame(&app);
        if steps == 0 {
            assert!(
                frame.ordered.is_empty() && frame.collisions.is_empty() && frame.triggers.is_empty(),
                "a frame without a fixed step delivers nothing: {frame:?}"
            );
            assert_eq!(
                app.world().resource::<PhysicsWorld>().stats().events_last_frame,
                0
            );
        } else {
            assert_eq!(
                app.world().resource::<PhysicsWorld>().stats().events_last_frame,
                6
            );
        }
        delivered.extend(frame.ordered.iter().map(PhysicsEvent::step));
    }

    let last_step = app.world().resource::<PhysicsWorld>().step_count();
    let expected: Vec<u64> = (first_step..=last_step).flat_map(|step| [step, step]).collect();
    assert_eq!(
        delivered, expected,
        "every step's two events arrive exactly once, with the frame that ran the step"
    );
}
