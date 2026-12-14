// SPDX-License-Identifier: MPL-2.0
//! The optional `EVTS` and `SNSR` world snapshot sections: event-free worlds and worlds whose
//! sensors are idle write neither section, so their bytes and hashes match the required-section
//! layout; worlds with event or sensor state round-trip through them; and a section holding only
//! defaults is refused.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::state::{self, DetReadLimits, restore, snapshot};
use regia_phys_core::world_snapshot::{SECTION_TAGS, TAG_EVENTS, TAG_SENSORS, parse_sections};
use regia_phys_core::{BodyDef, BodyId, BodyType, Shape, ShapeDef, StateHash, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn tags(world: &World) -> Vec<[u8; 4]> {
    let raw = state::to_bytes(world).unwrap();
    let (_, sections) = parse_sections(&raw).unwrap();
    sections.iter().map(|s| s.tag).collect()
}

/// A floor, a static sensor box above it, and a sensor-visiting sphere that falls through the
/// sensor onto the floor. The sphere is still above the sensor after the first step.
fn sensor_drop_world() -> (World, BodyId, BodyId) {
    let mut world = World::new(WorldDef::default());
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    let sensor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, 1.0, 0.0),
            ShapeDef::sensor(Shape::cuboid(1.0, 0.5, 1.0)),
        ))
        .unwrap();
    // A visitor reports sensor overlaps only when its own shape opts in.
    let mut ball_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 4.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.25)),
    );
    ball_def.shape.enable_sensor_events = true;
    let ball = world.create_body(&ball_def).unwrap();
    (world, sensor, ball)
}

#[test]
fn event_free_and_idle_sensor_worlds_write_only_the_required_sections() {
    let mut plain = World::new(WorldDef::default());
    for i in 0..4 {
        plain
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, 0.5 + i as f32 * 1.1, 0.0),
                ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
            ))
            .unwrap();
    }
    for _ in 0..30 {
        plain.step(DT);
    }
    let plain_tags = tags(&plain);
    assert!(!plain_tags.contains(&TAG_EVENTS) && !plain_tags.contains(&TAG_SENSORS));
    assert_eq!(&plain_tags[..SECTION_TAGS.len()], &SECTION_TAGS[..]);

    let (mut world, _, _) = sensor_drop_world();
    world.step(DT);
    assert!(world.sensor_events().begin.is_empty());
    let idle_tags = tags(&world);
    assert!(
        !idle_tags.contains(&TAG_EVENTS) && !idle_tags.contains(&TAG_SENSORS),
        "an idle sensor is rebuilt on load and needs neither section: {idle_tags:?}"
    );
}

#[test]
fn idle_sensor_rebuilt_on_load_reports_the_same_events() {
    let (mut world, sensor, ball) = sensor_drop_world();
    world.step(DT);
    let bytes = snapshot(&world, world.step_count()).unwrap();
    let (_, mut back): (u64, World) = restore(&bytes).unwrap();
    back.validate().unwrap();
    assert_eq!(world.state_hash(), back.state_hash());
    let mut begins = 0;
    for _ in 0..120 {
        world.step(DT);
        back.step(DT);
        assert_eq!(world.state_hash(), back.state_hash());
        let (a, b) = (world.sensor_events(), back.sensor_events());
        assert_eq!(a.begin, b.begin);
        assert_eq!(a.end, b.end);
        for e in a.begin {
            assert_eq!(e.sensor_body_id, sensor);
            assert_eq!(e.visitor_body_id, ball);
            begins += 1;
        }
    }
    assert_eq!(begins, 1, "the falling ball enters the sensor exactly once");
}

#[test]
fn occupied_sensor_and_slot_reuse_round_trip_through_the_optional_sections() {
    let (mut world, _, ball) = sensor_drop_world();
    let mut steps = 0;
    while world.sensor_events().begin.is_empty() {
        world.step(DT);
        steps += 1;
        assert!(steps < 120, "ball never reached the sensor");
    }
    let spare = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(8.0, 0.5, 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .unwrap();
    let spare_shape = world.shape_id(spare).unwrap();
    assert!(world.destroy_body(spare));
    world.set_body_user_data(ball, 41);
    let present = tags(&world);
    assert!(
        present.contains(&TAG_EVENTS) && present.contains(&TAG_SENSORS),
        "{present:?}"
    );

    let bytes = snapshot(&world, world.step_count()).unwrap();
    let (_, mut back): (u64, World) = restore(&bytes).unwrap();
    back.validate().unwrap();
    assert_eq!(world.state_hash(), back.state_hash());
    assert_eq!(back.body_user_data(ball), 41);
    let def = BodyDef::new(
        BodyType::Static,
        Vec3::new(-8.0, 0.5, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    );
    let a = world.create_body(&def).unwrap();
    let b = back.create_body(&def).unwrap();
    assert_eq!(a, b);
    assert_eq!(
        a.index(),
        spare.index(),
        "the destroyed slot is reused after restore"
    );
    // `BodyId` names the slot only; the shape handle carries the generation.
    let a_shape = world.shape_id(a).unwrap();
    assert_ne!(a_shape, spare_shape, "a reused slot carries a new generation");
    assert_eq!(back.shape_id(b), Some(a_shape));
    assert!(!world.is_shape_alive(spare_shape) && !back.is_shape_alive(spare_shape));
    for _ in 0..120 {
        world.step(DT);
        back.step(DT);
        assert_eq!(world.state_hash(), back.state_hash());
        assert_eq!(world.sensor_events().end, back.sensor_events().end);
    }
}

#[test]
fn an_event_section_holding_only_defaults_is_refused() {
    const MARK: u64 = 0x0123_4567_89AB_CDEF;
    let (mut world, _, ball) = sensor_drop_world();
    world.set_body_user_data(ball, MARK);
    let mut raw = state::to_bytes(&world).unwrap();
    state::from_bytes::<World>(&raw, DetReadLimits::DEFAULT).unwrap();
    let (_, sections) = parse_sections(&raw).unwrap();
    let events = sections.iter().find(|s| s.tag == TAG_EVENTS).unwrap();
    let payload = &raw[events.payload_offset..events.payload_end()];
    let at = payload
        .windows(8)
        .position(|w| w == MARK.to_le_bytes())
        .expect("user data is stored in the event section");
    let pos = events.payload_offset + at;
    // Clearing the only non-default value leaves a section that should not have been written.
    raw[pos..pos + 8].copy_from_slice(&0u64.to_le_bytes());
    let error = state::from_bytes::<World>(&raw, DetReadLimits::DEFAULT).unwrap_err();
    assert_eq!(error.code(), "bad_value");
}
