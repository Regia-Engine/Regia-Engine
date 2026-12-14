// SPDX-License-Identifier: MPL-2.0
//! Sleep and wake messages and start-asleep bodies through the ECS facade (specs/15 § 3,
//! ADR-14785): a resting body reports `BodySlept` once, a hit reports `BodyWoke` once, and a
//! body spawned with `RigidBody::start_asleep` is asleep from its first step without a message.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::ecs::message::{MessageCursor, Messages};
use regia_ecs::prelude::Entity;
use regia_physics::{
    BodySlept, BodyWoke, Collider, ColliderShape, PhysicsPlugin, PhysicsWorld, RigidBody, Velocity,
};
use regia_scene::Transform;

fn physics_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app
}

fn floor(app: &mut App) {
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
}

fn cube(app: &mut App, at: Vec3, body: RigidBody) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(at),
            body,
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(0.5),
                },
                ..Collider::default()
            },
        ))
        .id()
}

/// Every sleep and wake message seen over `steps` updates, as `(entity, slept)`.
struct Recorder {
    slept: MessageCursor<BodySlept>,
    woke: MessageCursor<BodyWoke>,
    seen: Vec<(Entity, bool, u64)>,
}

impl Recorder {
    fn new() -> Self {
        Self {
            slept: MessageCursor::default(),
            woke: MessageCursor::default(),
            seen: Vec::new(),
        }
    }

    fn run(&mut self, app: &mut App, steps: usize) {
        for _ in 0..steps {
            app.update();
            let world = app.world();
            for m in self.slept.read(world.resource::<Messages<BodySlept>>()) {
                self.seen.push((m.entity, true, m.step));
            }
            for m in self.woke.read(world.resource::<Messages<BodyWoke>>()) {
                self.seen.push((m.entity, false, m.step));
            }
        }
    }
}

fn sleeping_dynamic(app: &App) -> usize {
    app.world().resource::<PhysicsWorld>().stats().sleeping_dynamic
}

#[test]
fn a_resting_cube_reports_slept_once() {
    let mut app = physics_app();
    floor(&mut app);
    let cube = cube(&mut app, Vec3::new(0.0, 0.5, 0.0), RigidBody::dynamic());
    let mut recorder = Recorder::new();
    recorder.run(&mut app, 600);
    assert_eq!(
        sleeping_dynamic(&app),
        1,
        "the cube rests on the floor and sleeps"
    );
    assert_eq!(recorder.seen.len(), 1, "one transition: {:?}", recorder.seen);
    assert_eq!((recorder.seen[0].0, recorder.seen[0].1), (cube, true));
    assert!(recorder.seen[0].2 > 0, "the step stamp counts steps run");
}

#[test]
fn start_asleep_reports_nothing_until_hit_then_wakes_once() {
    let mut app = physics_app();
    floor(&mut app);
    let sleeper = cube(
        &mut app,
        Vec3::new(0.0, 0.5, 0.0),
        RigidBody {
            start_asleep: true,
            ..RigidBody::dynamic()
        },
    );
    let mut recorder = Recorder::new();
    recorder.run(&mut app, 1);
    assert_eq!(sleeping_dynamic(&app), 1, "created asleep");
    recorder.run(&mut app, 60);
    assert!(
        recorder.seen.is_empty(),
        "no message while it stays asleep: {:?}",
        recorder.seen
    );

    // A ball fired along +x from 4 m away hits it within a second.
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(-4.0, 0.5, 0.0)),
        RigidBody::dynamic(),
        Collider {
            shape: ColliderShape::Sphere { radius: 0.3 },
            ..Collider::default()
        },
        Velocity {
            linear: Vec3::new(12.0, 0.0, 0.0),
            angular: Vec3::ZERO,
        },
    ));
    recorder.run(&mut app, 60);
    let woke: Vec<_> = recorder
        .seen
        .iter()
        .filter(|(e, slept, _)| *e == sleeper && !slept)
        .collect();
    assert_eq!(
        woke.len(),
        1,
        "the hit wakes the sleeper once: {:?}",
        recorder.seen
    );
}

fn height(app: &App, entity: Entity) -> f32 {
    app.world()
        .get::<Transform>(entity)
        .map_or(f32::NAN, |t| t.translation.y)
}

/// A start-asleep body sleeps where its first step left it and holds that pose: a cube on the
/// floor within the contact solver's settling of where it was placed, a free cube one step of
/// gravity lower (at most `g * dt^2`, about 2.7 mm at 60 Hz).
#[test]
fn start_asleep_bodies_hold_their_first_step_pose() {
    let mut app = physics_app();
    floor(&mut app);
    let resting = cube(
        &mut app,
        Vec3::new(0.0, 0.5, 0.0),
        RigidBody {
            start_asleep: true,
            ..RigidBody::dynamic()
        },
    );
    let hanging = cube(
        &mut app,
        Vec3::new(10.0, 3.0, 0.0),
        RigidBody {
            start_asleep: true,
            ..RigidBody::dynamic()
        },
    );
    let mut recorder = Recorder::new();
    recorder.run(&mut app, 1);
    assert_eq!(sleeping_dynamic(&app), 2, "both created asleep");
    let first = (height(&app, resting), height(&app, hanging));
    recorder.run(&mut app, 120);
    assert_eq!(sleeping_dynamic(&app), 2, "both still asleep");
    assert!(
        recorder.seen.is_empty(),
        "no message while they stay asleep: {:?}",
        recorder.seen
    );
    let last = (height(&app, resting), height(&app, hanging));
    assert_eq!(first, last, "an asleep body does not move");
    assert!(
        (last.0 - 0.5).abs() < 1.0e-3,
        "the resting cube stays on the floor: {}",
        last.0
    );
    let gravity_step = 9.81_f32 / (60.0 * 60.0);
    assert!(
        last.1 <= 3.0 && 3.0 - last.1 <= gravity_step * 1.01,
        "the hanging cube drops one step of gravity at most: {}",
        last.1
    );
}

#[test]
fn start_asleep_is_ignored_on_kinematic_and_no_sleep_bodies() {
    let mut app = physics_app();
    floor(&mut app);
    cube(
        &mut app,
        Vec3::new(0.0, 3.0, 0.0),
        RigidBody {
            start_asleep: true,
            ..RigidBody::kinematic()
        },
    );
    let falling = cube(
        &mut app,
        Vec3::new(3.0, 3.0, 0.0),
        RigidBody {
            start_asleep: true,
            can_sleep: false,
            ..RigidBody::dynamic()
        },
    );
    let mut recorder = Recorder::new();
    recorder.run(&mut app, 30);
    assert_eq!(sleeping_dynamic(&app), 0, "neither body may start asleep");
    let y = app.world().get::<Transform>(falling).map(|t| t.translation.y);
    assert!(y.is_some_and(|y| y < 3.0), "the no-sleep body falls: {y:?}");
    assert!(recorder.seen.is_empty(), "{:?}", recorder.seen);
}
