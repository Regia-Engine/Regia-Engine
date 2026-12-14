// SPDX-License-Identifier: MPL-2.0
//! The solver world's frame event list (`World::set_frame_events`, ADR-14783): a host that runs
//! several steps per frame reads every step's events in step order, each stamped with its step; a
//! pair that begins, ends and begins again inside one frame appears three times; the list stops
//! allocating once warm; and the list over a pile scene is pinned for the platform legs.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::arena::EntityId;
use regia_phys_core::event::{EventKind, TickEvent, TickEvents, shape_entity};
use regia_phys_core::hash::{Mix, STATE_HASH_TAG};
use regia_phys_core::linalg::Transform;
use regia_phys_core::{BodyDef, BodyId, BodyType, Mode, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;
const STEPS_PER_FRAME: usize = 3;

fn ground(world: &mut World) -> BodyId {
    let def = BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
    );
    world.create_body(&def).unwrap()
}

fn entity(world: &World, body: BodyId) -> EntityId {
    shape_entity(world.shape_id(body).unwrap(), body, 0)
}

/// Run one host frame of `steps` steps and return its list, emptying the world's.
fn frame(world: &mut World, steps: usize) -> Vec<TickEvent> {
    for _ in 0..steps {
        world.step(DT);
    }
    let events = world.frame_events().to_vec();
    world.clear_frame_events();
    events
}

/// `(kind, step)` of every event, the shape the expected lists are written in.
fn kinds(events: &[TickEvent]) -> Vec<(EventKind, u64)> {
    events.iter().map(|e| (e.kind, e.step)).collect()
}

// ================================================================================================
// A ball through a thin sensor onto the floor, three steps per frame
// ================================================================================================

/// Zero gravity; a 0.25 m ball at 0.95 m moving down at 24 m/s (0.4 m a step) through a 0.1 m
/// sensor slab centred at 0.6 m onto a floor at 0. Returns `(world, floor, slab, ball)`.
fn sensor_drop() -> (World, BodyId, BodyId, BodyId) {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let floor = ground(&mut world);
    let slab = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, 0.6, 0.0),
            ShapeDef::sensor(Shape::cuboid(2.0, 0.05, 2.0)),
        ))
        .unwrap();
    let mut sdef = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.25));
    sdef.enable_contact_events = true;
    sdef.enable_hit_events = true;
    sdef.enable_sensor_events = true;
    sdef.material.restitution = 1.0;
    let ball = world
        .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, 0.95, 0.0), sdef))
        .unwrap();
    world.set_linear_velocity(ball, Vec3::new(0.0, -24.0, 0.0));
    (world, floor, slab, ball)
}

#[test]
fn ball_through_sensor_onto_floor_reads_in_step_order() {
    let (mut world, floor, slab, ball) = sensor_drop();
    world.set_frame_events(Some(shape_entity));
    let first = frame(&mut world, STEPS_PER_FRAME);
    let second = frame(&mut world, STEPS_PER_FRAME);

    // Enter the slab on step 1, leave it on step 2 (the continuous pass stops the ball at the
    // floor), touch and hit the floor on step 3. The full-restitution bounce carries the ball back
    // up through the slab in the next frame: sensor overlap is read after a step moves the ball,
    // so it enters on step 4 and leaves on step 5, while contacts are found from the positions the
    // previous step ended with, so the floor touch ends on step 5.
    assert_eq!(
        kinds(&first),
        vec![
            (EventKind::SensorBegin, 1),
            (EventKind::SensorEnd, 2),
            (EventKind::BeginTouch, 3),
            (EventKind::Hit, 3),
        ],
        "first frame: {first:#?}"
    );
    assert_eq!(
        kinds(&second),
        vec![
            (EventKind::SensorBegin, 4),
            (EventKind::EndTouch, 5),
            (EventKind::SensorEnd, 5),
        ],
        "second frame: {second:#?}"
    );

    let (f, s, b) = (entity(&world, floor), entity(&world, slab), entity(&world, ball));
    for e in first.iter().chain(&second) {
        let pair = (e.record.a, e.record.b);
        match e.kind {
            EventKind::SensorBegin | EventKind::SensorEnd => {
                assert_eq!(pair, (s, b), "the sensor stays `a`: {e:?}");
            }
            _ => assert_eq!(pair, (f, b), "the floor was created first: {e:?}"),
        }
    }
    assert!(first[3].record.closing_speed > 20.0, "{:?}", first[3]);
    assert!(first[3].record.normal.y > 0.99, "{:?}", first[3]);

    // The frame list is the per-step streams laid end to end.
    let (mut twin, ..) = sensor_drop();
    let mut stream = TickEvents::new();
    let mut per_step = Vec::new();
    for _ in 0..2 * STEPS_PER_FRAME {
        twin.step(DT);
        stream.begin_tick(twin.step_count());
        stream.push_world(&twin, shape_entity);
        stream.finish();
        per_step.extend_from_slice(stream.events());
    }
    let framed: Vec<TickEvent> = first.iter().chain(&second).copied().collect();
    assert_eq!(framed, per_step);
}

// ================================================================================================
// Begin, end, begin for one pair inside one frame
// ================================================================================================

#[test]
fn same_pair_twice_in_one_frame() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let floor = ground(&mut world);
    let mut bdef = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.25));
    bdef.enable_contact_events = true;
    let resting = Vec3::new(0.0, 0.249, 0.0);
    let ball = world
        .create_body(&BodyDef::new(BodyType::Dynamic, resting, bdef))
        .unwrap();
    let inside = Vec3::new(20.0, 5.0, 0.0);
    let sensor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            inside,
            ShapeDef::sensor(Shape::cuboid(1.0, 1.0, 1.0)),
        ))
        .unwrap();
    let mut vdef = ShapeDef::new(Shape::cuboid(0.2, 0.2, 0.2));
    vdef.enable_sensor_events = true;
    let visitor = world
        .create_body(&BodyDef::new(BodyType::Dynamic, inside, vdef))
        .unwrap();
    world.set_frame_events(Some(shape_entity));

    // One frame of three steps; the host moves both bodies out between steps 1 and 2 and back
    // between steps 2 and 3.
    world.step(DT);
    world.set_transform(ball, Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)));
    world.set_transform(visitor, Transform::from_translation(Vec3::new(30.0, 5.0, 0.0)));
    world.step(DT);
    world.set_transform(ball, Transform::from_translation(resting));
    world.set_transform(visitor, Transform::from_translation(inside));
    world.step(DT);

    let events = world.frame_events().to_vec();
    assert_eq!(
        kinds(&events),
        vec![
            (EventKind::BeginTouch, 1),
            (EventKind::SensorBegin, 1),
            (EventKind::EndTouch, 2),
            (EventKind::SensorEnd, 2),
            (EventKind::BeginTouch, 3),
            (EventKind::SensorBegin, 3),
        ],
        "{events:#?}"
    );
    let contact = (entity(&world, floor), entity(&world, ball));
    let sensed = (entity(&world, sensor), entity(&world, visitor));
    for (i, e) in events.iter().enumerate() {
        let pair = (e.record.a, e.record.b);
        assert_eq!(pair, if i % 2 == 0 { contact } else { sensed }, "{e:?}");
    }

    // Clearing empties the list; the next frame starts from the next step.
    world.clear_frame_events();
    assert!(world.frame_events().is_empty());
    world.step(DT);
    assert!(world.frame_events().iter().all(|e| e.step == 4));

    // Turning it off empties the list and stops recording.
    world.set_frame_events(None);
    assert!(!world.frame_events_enabled());
    world.set_transform(ball, Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)));
    world.step(DT);
    assert!(world.frame_events().is_empty());
}

// ================================================================================================
// No allocation once warm; a restore keeps the setting and empties the list
// ================================================================================================

/// The contact-event pile with a sensor slab through its middle: 18 bodies, mixed spheres and
/// boxes, some reporting contacts and some sensors.
fn pile_scene(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        mode,
        ..WorldDef::default()
    });
    ground(&mut world);
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, 1.5, 0.0),
            ShapeDef::sensor(Shape::cuboid(3.0, 0.3, 1.5)),
        ))
        .unwrap();
    for i in 0..18u32 {
        let x = ((i % 6) as f32 - 2.5) * 0.9;
        let z = (((i / 6) % 2) as f32 - 0.5) * 0.9;
        let y = 1.0 + (i / 6) as f32 * 1.6;
        let shape = if i.is_multiple_of(3) {
            Shape::sphere(Vec3::ZERO, 0.35)
        } else {
            Shape::cuboid(0.32, 0.32, 0.32)
        };
        let mut sdef = ShapeDef::new(shape);
        sdef.enable_contact_events = i % 3 != 2;
        sdef.enable_hit_events = i % 3 != 2;
        sdef.enable_sensor_events = i % 2 == 0;
        sdef.material.restitution = if i.is_multiple_of(4) { 0.3 } else { 0.0 };
        world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(x, y, z), sdef))
            .unwrap();
    }
    world
}

#[test]
fn frame_buffer_no_alloc_when_warm() {
    let mut world = pile_scene(Mode::Strict);
    world.set_frame_events(Some(shape_entity));
    let start = world.save_snapshot().unwrap();
    let frames = 120;

    let mut lists = Vec::with_capacity(frames);
    for _ in 0..frames {
        lists.push(frame(&mut world, STEPS_PER_FRAME));
    }
    let warm = world.frame_events_capacity();
    let busiest = lists.iter().map(Vec::len).max().unwrap();
    assert!(busiest > 0, "the pile produced events");
    assert!(warm >= busiest);

    // Back to step 0: the setting and the allocation survive, the list is empty.
    world.restore_snapshot(&start).unwrap();
    assert!(world.frame_events_enabled());
    assert!(world.frame_events().is_empty());
    assert_eq!(world.frame_events_capacity(), warm);

    // The same frames again: the same lists, and the list never reallocates.
    for (i, want) in lists.iter().enumerate() {
        for _ in 0..STEPS_PER_FRAME {
            world.step(DT);
        }
        assert_eq!(world.frame_events(), want.as_slice(), "frame {i}");
        assert_eq!(world.frame_events_capacity(), warm, "frame {i} reallocated");
        world.clear_frame_events();
    }
}

// ================================================================================================
// Strict pin: the frame lists of 600 pile steps
// ================================================================================================

/// The frame lists of `steps` pile steps in three-step frames, folded into one hash: per event the
/// kind, step, both entity ids and the raw bits of point and normal; per frame the event count.
/// Returns the hash and the event count per kind.
fn pile_frame_hash(mode: Mode, steps: usize) -> (u64, [usize; 7]) {
    let mut world = pile_scene(mode);
    world.set_frame_events(Some(shape_entity));
    let mut mix = Mix::new(STATE_HASH_TAG);
    let mut counts = [0usize; 7];
    for _ in 0..steps / STEPS_PER_FRAME {
        let events = frame(&mut world, STEPS_PER_FRAME);
        mix.u64(events.len() as u64);
        let mut last_step = 0u64;
        for (i, e) in events.iter().enumerate() {
            assert!(e.step >= last_step, "frame list out of step order at {i}");
            last_step = e.step;
            counts[e.kind as usize] += 1;
            mix.u64(e.kind as u64);
            mix.u64(e.step);
            for id in [e.record.a, e.record.b] {
                mix.u64(u64::from(id.index));
                mix.u64(u64::from(id.generation));
            }
            for v in [e.record.point, e.record.normal] {
                for c in [v.x, v.y, v.z] {
                    mix.u64(u64::from(c.to_bits()));
                }
            }
        }
    }
    (mix.finish(), counts)
}

/// The frame-list hash over 600 Strict pile steps. Recorded on x86_64 Linux and on aarch64 Linux
/// under qemu-user; Windows, the Steam Deck, macOS and Android legs compare against it. Pinned
/// under the `(R * I) * Rᵀ` inertia rotation order (ADR-14732, re-pinned in ADR-14849); the
/// earlier `R * (I * Rᵀ)` order gives `0xaf8a_4118_eb93_3a3a` with the same event counts.
const PILE_FRAME_HASH_600: u64 = 0xd16a_5482_ce88_cafc;

#[test]
fn pile_frame_events_strict_pin() {
    let (strict, counts) = pile_frame_hash(Mode::Strict, 600);
    let (again, _) = pile_frame_hash(Mode::Strict, 600);
    let (fast, _) = pile_frame_hash(Mode::Fast, 600);
    println!("PLATFORM LEGS: frame_event_order_pile_600 {strict:#018x} counts {counts:?}");
    assert_eq!(strict, again, "two Strict runs differed");
    assert_eq!(strict, fast, "Fast differed from Strict");
    for kind in [
        EventKind::BeginTouch,
        EventKind::EndTouch,
        EventKind::Hit,
        EventKind::SensorBegin,
        EventKind::SensorEnd,
    ] {
        assert!(counts[kind as usize] > 0, "{kind:?} missing: {counts:?}");
    }
    assert_eq!(
        strict, PILE_FRAME_HASH_600,
        "frame list hash moved: {strict:#018x}"
    );
}
