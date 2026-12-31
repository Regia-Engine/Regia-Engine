// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for solver-world sensors, contact touch/hit events, body move events,
//! deterministic ordering, snapshot/restore, Strict goldens, and pipeline-side trigger volumes
//! (ADR-14302).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::hash::{Mix, STATE_HASH_TAG};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Mode, Quaternion, Shape, ShapeDef, StateHash, Vec3, VolumeBody, VolumeEvent,
    VolumeShape, VolumeTracker, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

fn box_def(body_type: BodyType, pos: Vec3, hx: f32, hy: f32, hz: f32) -> BodyDef {
    BodyDef::new(body_type, pos, ShapeDef::new(Shape::cuboid(hx, hy, hz)))
}

fn sensor_box_def(body_type: BodyType, pos: Vec3, hx: f32, hy: f32, hz: f32) -> BodyDef {
    BodyDef::new(body_type, pos, ShapeDef::sensor(Shape::cuboid(hx, hy, hz)))
}

fn ground(world: &mut World) -> BodyId {
    let mut def = BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
    );
    def.user_data = 9000;
    world.create_body(&def).unwrap()
}

/// Assert every event slice in the completed step is sorted by the contract's key and has no
/// duplicate pair transitions within the step.
fn assert_events_sorted(world: &World, step: usize) {
    let se = world.sensor_events();
    for pair in se.begin.windows(2) {
        assert!(
            pair[0].sort_key() < pair[1].sort_key(),
            "step {step}: sensor begin not strictly sorted: {:?} >= {:?}",
            pair[0].sort_key(),
            pair[1].sort_key()
        );
    }
    for pair in se.end.windows(2) {
        assert!(
            pair[0].sort_key() < pair[1].sort_key(),
            "step {step}: sensor end not strictly sorted: {:?} >= {:?}",
            pair[0].sort_key(),
            pair[1].sort_key()
        );
    }
    let ce = world.contact_events();
    for e in ce.begin {
        assert!(
            e.shape_id_a <= e.shape_id_b,
            "step {step}: contact begin not canonical"
        );
    }
    for pair in ce.begin.windows(2) {
        assert!(
            pair[0].sort_key() < pair[1].sort_key(),
            "step {step}: contact begin not strictly sorted"
        );
    }
    for e in ce.end {
        assert!(
            e.shape_id_a <= e.shape_id_b,
            "step {step}: contact end not canonical"
        );
    }
    for pair in ce.end.windows(2) {
        assert!(
            pair[0].sort_key() < pair[1].sort_key(),
            "step {step}: contact end not strictly sorted"
        );
    }
    for e in ce.hit {
        assert!(
            e.shape_id_a <= e.shape_id_b,
            "step {step}: contact hit not canonical"
        );
    }
    for pair in ce.hit.windows(2) {
        assert!(
            pair[0].sort_key() < pair[1].sort_key(),
            "step {step}: contact hit not strictly sorted"
        );
    }
    let be = world.body_events();
    for pair in be.moved.windows(2) {
        assert!(
            pair[0].body_id < pair[1].body_id,
            "step {step}: body move events not strictly sorted"
        );
    }
}

/// Fold the complete event sequence of the completed step into `mix`.
fn hash_step_events(world: &World, mix: &mut Mix) {
    let se = world.sensor_events();
    mix.u64(se.begin.len() as u64);
    for e in se.begin {
        e.hash_into(mix);
    }
    mix.u64(se.end.len() as u64);
    for e in se.end {
        e.hash_into(mix);
    }
    let ce = world.contact_events();
    mix.u64(ce.begin.len() as u64);
    for e in ce.begin {
        e.hash_into(mix);
    }
    mix.u64(ce.end.len() as u64);
    for e in ce.end {
        e.hash_into(mix);
    }
    mix.u64(ce.hit.len() as u64);
    for e in ce.hit {
        e.hash_into(mix);
    }
    let be = world.body_events();
    mix.u64(be.moved.len() as u64);
    for e in be.moved {
        e.hash_into(mix);
    }
}

// =========================================================================
// Acceptance 1: enter, inside, exit; created inside
// =========================================================================

#[test]
fn acceptance_1_enter_inside_exit_and_created_inside() {
    // Part A: a box crossing a sensor box gives exactly 1 begin, is listed inside on every step
    // between, and gives exactly 1 end, with zero deflection from the sensor.
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });

    let mut sensor_def = sensor_box_def(BodyType::Static, Vec3::ZERO, 1.0, 1.0, 1.0);
    sensor_def.user_data = 101;
    let sensor = world.create_body(&sensor_def).unwrap();
    let sensor_shape = world.shape_id(sensor).unwrap();

    let mut visitor_def = box_def(BodyType::Dynamic, Vec3::new(-3.0, 0.0, 0.0), 0.5, 0.5, 0.5);
    visitor_def.linear_velocity = Vec3::new(3.0, 0.0, 0.0);
    visitor_def.user_data = 202;
    visitor_def.shape.enable_sensor_events = true;
    let visitor = world.create_body(&visitor_def).unwrap();
    let visitor_shape = world.shape_id(visitor).unwrap();

    let mut begin_count = 0usize;
    let mut end_count = 0usize;
    let mut inside_steps = 0usize;
    let mut currently_inside = false;

    for step in 1..=160 {
        world.step(DT);
        world.validate().unwrap();
        assert_events_sorted(&world, step);

        // Sensor never generates contacts or slows the visitor.
        assert_eq!(world.contact_count(), 0);
        assert!((world.linear_velocity(visitor).x - 3.0).abs() < 1e-6);

        let se = world.sensor_events();
        for e in se.begin {
            begin_count += 1;
            assert_eq!(e.sensor_shape_id, sensor_shape);
            assert_eq!(e.sensor_body_id, sensor);
            assert_eq!(e.sensor_user_data, 101);
            assert_eq!(e.visitor_shape_id, visitor_shape);
            assert_eq!(e.visitor_body_id, visitor);
            assert_eq!(e.visitor_user_data, 202);
            currently_inside = true;
        }
        for e in se.end {
            end_count += 1;
            assert_eq!(e.sensor_shape_id, sensor_shape);
            assert_eq!(e.sensor_body_id, sensor);
            assert_eq!(e.sensor_user_data, 101);
            assert_eq!(e.visitor_shape_id, visitor_shape);
            assert_eq!(e.visitor_body_id, visitor);
            assert_eq!(e.visitor_user_data, 202);
            currently_inside = false;
        }

        let overlaps = world.sensor_overlaps(sensor);
        if currently_inside {
            inside_steps += 1;
            assert_eq!(overlaps.len(), 1, "step {step}: expected visitor inside");
            assert_eq!(overlaps[0].shape_id, visitor_shape);
            assert_eq!(overlaps[0].body_id, visitor);
            assert_eq!(overlaps[0].user_data, 202);
        } else {
            assert!(overlaps.is_empty(), "step {step}: expected no overlaps outside");
        }
    }

    assert_eq!(begin_count, 1, "expected exactly one begin event");
    assert_eq!(end_count, 1, "expected exactly one end event");
    assert!(
        inside_steps > 20,
        "expected multiple inside steps, got {inside_steps}"
    );

    // Part B: a body created inside a sensor emits a begin on the very first step.
    let mut world2 = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut sdef = sensor_box_def(BodyType::Static, Vec3::ZERO, 2.0, 2.0, 2.0);
    sdef.user_data = 10;
    let s = world2.create_body(&sdef).unwrap();

    let mut vdef = box_def(BodyType::Dynamic, Vec3::ZERO, 0.5, 0.5, 0.5);
    vdef.user_data = 20;
    vdef.shape.enable_sensor_events = true;
    let v = world2.create_body(&vdef).unwrap();

    world2.step(DT);
    assert_eq!(world2.sensor_events().begin.len(), 1);
    assert!(world2.sensor_events().end.is_empty());
    assert_eq!(world2.sensor_overlaps(s).len(), 1);
    assert_eq!(world2.sensor_overlaps(s)[0].body_id, v);

    // Next step still inside: no duplicate begin, no end.
    world2.step(DT);
    assert!(world2.sensor_events().begin.is_empty());
    assert!(world2.sensor_events().end.is_empty());
    assert_eq!(world2.sensor_overlaps(s).len(), 1);
}

// =========================================================================
// Acceptance 2: Edge cases (one dedicated test each)
// =========================================================================

#[test]
fn edge_visitor_destroyed_while_inside() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut sdef = sensor_box_def(BodyType::Static, Vec3::ZERO, 2.0, 2.0, 2.0);
    sdef.user_data = 1;
    let sensor = world.create_body(&sdef).unwrap();

    let mut vdef = box_def(BodyType::Dynamic, Vec3::ZERO, 0.5, 0.5, 0.5);
    vdef.user_data = 42;
    vdef.shape.enable_sensor_events = true;
    let visitor = world.create_body(&vdef).unwrap();
    let old_shape = world.shape_id(visitor).unwrap();

    world.step(DT);
    assert_eq!(world.sensor_events().begin.len(), 1);
    assert_eq!(world.sensor_overlaps(sensor).len(), 1);

    // Destroy visitor while inside.
    assert!(world.destroy_body(visitor));
    assert!(!world.is_body_alive(visitor));

    // Next step emits exactly one end event carrying the destroyed visitor's id and user_data.
    world.step(DT);
    world.validate().unwrap();
    let se = world.sensor_events();
    assert!(se.begin.is_empty());
    assert_eq!(se.end.len(), 1);
    assert_eq!(se.end[0].visitor_shape_id, old_shape);
    assert_eq!(se.end[0].visitor_body_id, visitor);
    assert_eq!(se.end[0].visitor_user_data, 42);
    assert!(world.sensor_overlaps(sensor).is_empty());

    // Recreating in the same slot immediately inside the sensor produces a fresh begin with higher
    // generation, and destroying + recreating in the same step produces BOTH end (old) and begin (new).
    vdef.user_data = 43;
    let visitor2 = world.create_body(&vdef).unwrap();
    assert_eq!(visitor2, visitor, "slot reused");
    let gen1_shape = world.shape_id(visitor2).unwrap();
    assert_eq!(gen1_shape.generation, old_shape.generation + 1);
    world.step(DT);
    assert_eq!(world.sensor_events().begin.len(), 1);
    assert_eq!(world.sensor_events().begin[0].visitor_shape_id, gen1_shape);

    // Destroy and immediately replace in the same slot before stepping.
    assert!(world.destroy_body(visitor2));
    vdef.user_data = 44;
    let visitor3 = world.create_body(&vdef).unwrap();
    let gen2_shape = world.shape_id(visitor3).unwrap();
    assert_eq!(gen2_shape.generation, gen1_shape.generation + 1);
    world.step(DT);
    let se = world.sensor_events();
    assert_eq!(se.end.len(), 1);
    assert_eq!(se.end[0].visitor_shape_id, gen1_shape);
    assert_eq!(se.end[0].visitor_user_data, 43);
    assert_eq!(se.begin.len(), 1);
    assert_eq!(se.begin[0].visitor_shape_id, gen2_shape);
    assert_eq!(se.begin[0].visitor_user_data, 44);
}

#[test]
fn edge_sensor_destroyed_while_visitors_inside() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut sdef = sensor_box_def(BodyType::Static, Vec3::ZERO, 2.0, 2.0, 2.0);
    sdef.user_data = 77;
    let sensor = world.create_body(&sdef).unwrap();
    let sensor_shape = world.shape_id(sensor).unwrap();

    let mut vdef = box_def(BodyType::Dynamic, Vec3::ZERO, 0.5, 0.5, 0.5);
    vdef.user_data = 88;
    vdef.shape.enable_sensor_events = true;
    let visitor = world.create_body(&vdef).unwrap();
    let visitor_shape = world.shape_id(visitor).unwrap();

    world.step(DT);
    assert_eq!(world.sensor_events().begin.len(), 1);

    // Destroy sensor while visitor is inside: end event is queued and delivered after next step.
    assert!(world.destroy_body(sensor));
    assert_eq!(world.sensor_count(), 0);
    assert!(world.sensor_overlaps(sensor).is_empty());

    world.step(DT);
    world.validate().unwrap();
    let se = world.sensor_events();
    assert!(se.begin.is_empty());
    assert_eq!(se.end.len(), 1);
    assert_eq!(se.end[0].sensor_shape_id, sensor_shape);
    assert_eq!(se.end[0].sensor_body_id, sensor);
    assert_eq!(se.end[0].sensor_user_data, 77);
    assert_eq!(se.end[0].visitor_shape_id, visitor_shape);
    assert_eq!(se.end[0].visitor_user_data, 88);

    // Subsequent step has no stale end event.
    world.step(DT);
    assert!(world.sensor_events().end.is_empty());
}

#[test]
fn edge_visitor_disabled_while_inside() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let sensor = world
        .create_body(&sensor_box_def(BodyType::Static, Vec3::ZERO, 2.0, 2.0, 2.0))
        .unwrap();

    let mut vdef = box_def(BodyType::Dynamic, Vec3::ZERO, 0.5, 0.5, 0.5);
    vdef.user_data = 55;
    vdef.shape.enable_sensor_events = true;
    let visitor = world.create_body(&vdef).unwrap();

    world.step(DT);
    assert_eq!(world.sensor_events().begin.len(), 1);
    assert_eq!(world.sensor_overlaps(sensor).len(), 1);

    // Disabling visitor emits one end event on the next step.
    assert!(world.disable_body(visitor));
    assert!(!world.is_body_enabled(visitor));
    world.step(DT);
    world.validate().unwrap();
    assert_eq!(world.sensor_events().end.len(), 1);
    assert_eq!(world.sensor_events().end[0].visitor_user_data, 55);
    assert!(world.sensor_overlaps(sensor).is_empty());

    // Re-enabling visitor while still overlapping emits one begin event.
    assert!(world.enable_body(visitor));
    assert!(world.is_body_enabled(visitor));
    world.step(DT);
    world.validate().unwrap();
    assert_eq!(world.sensor_events().begin.len(), 1);
    assert_eq!(world.sensor_overlaps(sensor).len(), 1);

    // Disabling the sensor body drops its overlaps with one end event.
    assert!(world.disable_body(sensor));
    world.step(DT);
    world.validate().unwrap();
    assert_eq!(world.sensor_events().end.len(), 1);
    assert!(world.sensor_overlaps(sensor).is_empty());
}

#[test]
fn edge_visitor_asleep_inside_sensor() {
    let mut world = World::new(WorldDef::default());
    ground(&mut world);

    // Static sensor covering the ground where the box rests.
    let sensor = world
        .create_body(&sensor_box_def(
            BodyType::Static,
            Vec3::new(0.0, 1.0, 0.0),
            2.0,
            1.0,
            2.0,
        ))
        .unwrap();

    let mut vdef = box_def(BodyType::Dynamic, Vec3::new(0.0, 0.5, 0.0), 0.5, 0.5, 0.5);
    vdef.shape.enable_sensor_events = true;
    vdef.shape.enable_contact_events = true;
    let visitor = world.create_body(&vdef).unwrap();

    let mut begins = 0usize;
    let mut ends = 0usize;
    let mut slept = false;
    for step in 1..=200 {
        world.step(DT);
        world.validate().unwrap();
        begins += world.sensor_events().begin.len();
        ends += world.sensor_events().end.len();
        assert_eq!(
            world.sensor_overlaps(sensor).len(),
            1,
            "step {step}: sleeping visitor must remain inside"
        );
        if !world.is_awake(visitor) {
            slept = true;
            // While asleep, zero sensor, contact, or move events fire.
            if step > 100 {
                assert!(world.sensor_events().begin.is_empty());
                assert!(world.sensor_events().end.is_empty());
                assert!(world.contact_events().begin.is_empty());
                assert!(world.contact_events().end.is_empty());
                assert!(world.contact_events().hit.is_empty());
                assert!(world.body_events().moved.is_empty());
            }
        }
    }
    assert!(slept, "visitor should have fallen asleep");
    assert_eq!(begins, 1, "exactly one begin, no duplicates while sleeping");
    assert_eq!(ends, 0, "no spurious exit when visitor falls asleep");
}

#[test]
fn edge_sensor_body_asleep_still_detects_visitors() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    // A dynamic body carrying a sensor, resting in zero-g so it falls asleep after TIME_TO_SLEEP.
    let mut sdef = sensor_box_def(BodyType::Dynamic, Vec3::ZERO, 1.0, 1.0, 1.0);
    sdef.user_data = 300;
    let sensor = world.create_body(&sdef).unwrap();

    for _ in 0..60 {
        world.step(DT);
    }
    assert!(!world.is_awake(sensor), "sensor body must be asleep");

    // Now launch a visitor through the sleeping sensor body.
    let mut vdef = box_def(BodyType::Dynamic, Vec3::new(-3.0, 0.0, 0.0), 0.5, 0.5, 0.5);
    vdef.linear_velocity = Vec3::new(4.0, 0.0, 0.0);
    vdef.user_data = 301;
    vdef.shape.enable_sensor_events = true;
    let _visitor = world.create_body(&vdef).unwrap();

    let mut begins = 0usize;
    let mut ends = 0usize;
    for _ in 0..120 {
        world.step(DT);
        begins += world.sensor_events().begin.len();
        ends += world.sensor_events().end.len();
    }
    assert!(!world.is_awake(sensor), "sensor stayed asleep");
    assert_eq!(begins, 1, "sleeping sensor still reports begin");
    assert_eq!(ends, 1, "sleeping sensor still reports end");
}

#[test]
fn edge_sensor_against_sensor() {
    // Upstream Box3D behavior: sensors live in the broadphase and b3SensorQueryCallback accepts any
    // other convex shape with enable_sensor_events = true on a different body, so two overlapping
    // convex sensors detect each other symmetrically with zero contact pairs.
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let mut s1_def = sensor_box_def(BodyType::Static, Vec3::ZERO, 1.0, 1.0, 1.0);
    s1_def.user_data = 11;
    let s1 = world.create_body(&s1_def).unwrap();

    let mut s2_def = sensor_box_def(BodyType::Kinematic, Vec3::new(-3.0, 0.0, 0.0), 0.5, 0.5, 0.5);
    s2_def.linear_velocity = Vec3::new(3.0, 0.0, 0.0);
    s2_def.user_data = 22;
    let s2 = world.create_body(&s2_def).unwrap();

    let mut begins = Vec::new();
    let mut ends = Vec::new();
    for step in 1..=160 {
        world.step(DT);
        assert_events_sorted(&world, step);
        assert_eq!(world.contact_count(), 0);
        begins.extend_from_slice(world.sensor_events().begin);
        ends.extend_from_slice(world.sensor_events().end);
    }

    assert_eq!(begins.len(), 2, "both sensors report entering each other");
    assert_eq!(begins[0].sensor_body_id, s1);
    assert_eq!(begins[0].visitor_body_id, s2);
    assert_eq!(begins[1].sensor_body_id, s2);
    assert_eq!(begins[1].visitor_body_id, s1);

    assert_eq!(ends.len(), 2, "both sensors report exiting each other");
    assert_eq!(ends[0].sensor_body_id, s1);
    assert_eq!(ends[0].visitor_body_id, s2);
    assert_eq!(ends[1].sensor_body_id, s2);
    assert_eq!(ends[1].visitor_body_id, s1);
}

#[test]
fn edge_sensor_on_static_body() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let sensor = world
        .create_body(&sensor_box_def(BodyType::Static, Vec3::ZERO, 1.0, 1.0, 1.0))
        .unwrap();

    let mut kdef = box_def(BodyType::Kinematic, Vec3::new(-2.5, 0.0, 0.0), 0.5, 0.5, 0.5);
    kdef.linear_velocity = Vec3::new(2.0, 0.0, 0.0);
    kdef.shape.enable_sensor_events = true;
    let k = world.create_body(&kdef).unwrap();

    let mut begins = 0;
    let mut ends = 0;
    for _ in 0..180 {
        world.step(DT);
        // Static sensor never appears in body move events.
        assert!(world.body_events().moved.iter().all(|e| e.body_id != sensor));
        begins += world.sensor_events().begin.len();
        ends += world.sensor_events().end.len();
    }
    assert_eq!(begins, 1);
    assert_eq!(ends, 1);
    assert!(world.sensor_overlaps(sensor).is_empty());
    assert!(world.position(k).x > 2.0);
}

#[test]
fn edge_fast_body_tunnels_past_thin_sensor() {
    // Sensors are discrete end-of-step overlap checks (not continuous). A body moving faster than
    // the sensor + visitor thickness in a single step can jump cleanly across it with 0 events.
    // Remedy documented in `regia_phys_core::sensor`: use a thicker sensor or a shape cast per tick.
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        max_linear_speed: 1000.0,
        ..WorldDef::default()
    });
    // Thin sensor centered at x = 0, thickness 0.1 m (x in [-0.05, 0.05]).
    let sensor = world
        .create_body(&sensor_box_def(BodyType::Static, Vec3::ZERO, 0.05, 2.0, 2.0))
        .unwrap();

    // Small box (half-width 0.05 m) starting at x = -1.0 moving at 120 m/s (+2.0 m per 1/60 s step):
    // step 0: x = -1.0; step 1: x = +1.0 — completely skips [-0.05, +0.05].
    let mut fast = box_def(BodyType::Dynamic, Vec3::new(-1.0, 0.0, 0.0), 0.05, 0.05, 0.05);
    fast.linear_velocity = Vec3::new(120.0, 0.0, 0.0);
    fast.shape.enable_sensor_events = true;
    let fast_id = world.create_body(&fast).unwrap();

    world.step(DT);
    assert!(
        world.position(fast_id).x > 0.9,
        "body crossed past the thin sensor"
    );
    assert!(
        world.sensor_events().begin.is_empty(),
        "discrete sensor missed tunneling body"
    );
    assert!(world.sensor_events().end.is_empty());
    assert!(world.sensor_overlaps(sensor).is_empty());
}

// =========================================================================
// Acceptance 3: Touch events (begin, hit with closing speed, rest, lift end)
// =========================================================================

#[test]
fn acceptance_3_touch_drop_2m_begin_hit_rest_lift_end() {
    let mut world = World::new(WorldDef::default());
    let g = -world.def().gravity.y;
    let floor = ground(&mut world);
    let floor_shape = world.shape_id(floor).unwrap();

    // Unit box (half-height 0.5) with bottom face at h = 2.0 m above y = 0.0.
    let h = 2.0_f32;
    let mut bdef = box_def(BodyType::Dynamic, Vec3::new(0.0, h + 0.5, 0.0), 0.5, 0.5, 0.5);
    bdef.user_data = 777;
    bdef.shape.enable_contact_events = true;
    bdef.shape.enable_hit_events = true;
    let box_id = world.create_body(&bdef).unwrap();
    let box_shape = world.shape_id(box_id).unwrap();

    let mut begin_count = 0usize;
    let mut end_count = 0usize;
    let mut hit_speeds = Vec::new();
    let mut saw_fell_asleep = false;

    for step in 1..=180 {
        world.step(DT);
        world.validate().unwrap();
        assert_events_sorted(&world, step);

        let ce = world.contact_events();
        for e in ce.begin {
            begin_count += 1;
            assert_eq!(e.shape_id_a, floor_shape);
            assert_eq!(e.body_id_a, floor);
            assert_eq!(e.user_data_a, 9000);
            assert_eq!(e.shape_id_b, box_shape);
            assert_eq!(e.body_id_b, box_id);
            assert_eq!(e.user_data_b, 777);
        }
        end_count += ce.end.len();
        for e in ce.hit {
            assert_eq!(e.shape_id_a, floor_shape);
            assert_eq!(e.shape_id_b, box_shape);
            assert_eq!(e.user_data_a, 9000);
            assert_eq!(e.user_data_b, 777);
            assert!(
                e.normal.y > 0.99,
                "normal from floor(0) to box(1) points +Y: {:?}",
                e.normal
            );
            assert!(
                e.point.y.abs() < 0.05,
                "hit point near ground plane: {:?}",
                e.point
            );
            hit_speeds.push(e.approach_speed);
        }
        for m in world.body_events().moved {
            if m.body_id == box_id && m.fell_asleep {
                saw_fell_asleep = true;
            }
        }
    }

    let expected_speed = regia_phys_core::linalg::sqrt(2.0 * g * h);
    assert_eq!(begin_count, 1, "expected exactly one contact begin");
    assert_eq!(end_count, 0, "expected no end while resting");
    assert_eq!(
        hit_speeds.len(),
        1,
        "expected exactly one hit event, got {hit_speeds:?}"
    );
    let rel_err = (hit_speeds[0] - expected_speed).abs() / expected_speed;
    println!(
        "2m drop hit: approach_speed = {:.4} m/s, expected sqrt(2gh) = {:.4} m/s (error {:.3}%)",
        hit_speeds[0],
        expected_speed,
        rel_err * 100.0
    );
    assert!(
        rel_err < 0.02,
        "hit speed {} differs from sqrt(2gh) = {} by {:.2}%",
        hit_speeds[0],
        expected_speed,
        rel_err * 100.0
    );
    assert!(saw_fell_asleep, "box should report fell_asleep in BodyMoveEvent");

    // Lift the box away and expect exactly one contact end event.
    world.set_linear_velocity(box_id, Vec3::new(0.0, 5.0, 0.0));
    let mut lift_ends = 0usize;
    let mut lift_begins = 0usize;
    for _ in 0..30 {
        world.step(DT);
        lift_begins += world.contact_events().begin.len();
        lift_ends += world.contact_events().end.len();
    }
    assert_eq!(lift_begins, 0);
    assert_eq!(lift_ends, 1, "expected exactly one end when lifted away");
}

#[test]
fn acceptance_3_resting_stack_no_hit_events_and_threshold() {
    // Part A: a resting 5-box stack emits no hit events.
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    ground(&mut world);
    for k in 0..5 {
        let mut def = box_def(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.5 + k as f32, 0.0),
            0.5,
            0.5,
            0.5,
        );
        def.shape.enable_contact_events = true;
        def.shape.enable_hit_events = true;
        world.create_body(&def).unwrap();
    }
    for _ in 0..60 {
        world.step(DT);
        assert!(
            world.contact_events().hit.is_empty(),
            "resting stack must not emit hit events"
        );
    }

    // Part B: hit events below WorldDef::hit_event_threshold are not sent; changing the threshold
    // controls whether a 2 m/s impact fires.
    let run_impact = |threshold: f32| -> usize {
        let mut w = World::new(WorldDef {
            gravity: Vec3::ZERO,
            hit_event_threshold: threshold,
            ..WorldDef::default()
        });
        ground(&mut w);
        let mut def = box_def(BodyType::Dynamic, Vec3::new(0.0, 0.7, 0.0), 0.5, 0.5, 0.5);
        def.linear_velocity = Vec3::new(0.0, -2.0, 0.0);
        def.shape.enable_hit_events = true;
        w.create_body(&def).unwrap();
        let mut hits = 0;
        for _ in 0..30 {
            w.step(DT);
            hits += w.contact_events().hit.len();
        }
        hits
    };
    assert_eq!(
        run_impact(3.0),
        0,
        "2 m/s impact below 3 m/s threshold must not fire"
    );
    assert_eq!(run_impact(1.0), 1, "2 m/s impact above 1 m/s threshold must fire");

    // Runtime threshold setter clamps negative to 0 and ignores NaN.
    world.set_hit_event_threshold(-5.0);
    assert_eq!(world.hit_event_threshold(), 0.0);
    world.set_hit_event_threshold(2.5);
    assert_eq!(world.hit_event_threshold(), 2.5);
    world.set_hit_event_threshold(f32::NAN);
    assert_eq!(world.hit_event_threshold(), 2.5);
}

#[test]
fn acceptance_3_contact_and_hit_switches_default_off() {
    let mut world = World::new(WorldDef::default());
    ground(&mut world);
    let def = box_def(BodyType::Dynamic, Vec3::new(0.0, 2.5, 0.0), 0.5, 0.5, 0.5);
    let _b = world.create_body(&def).unwrap();
    for _ in 0..90 {
        world.step(DT);
        assert!(world.contact_events().begin.is_empty());
        assert!(world.contact_events().end.is_empty());
        assert!(world.contact_events().hit.is_empty());
    }
}

// =========================================================================
// Acceptance 4: Order — 200 bodies falling through 20 overlapping sensors
// =========================================================================

fn build_200_20_scene(mode: Mode, reverse_creation: bool) -> World {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        ..WorldDef::default()
    });

    // Build specifications with fixed BodyIds (0..20 sensors, 20..220 dynamic bodies).
    let mut specs: Vec<(BodyId, BodyDef)> = Vec::with_capacity(220);

    // 20 overlapping sensors stacked in a staggered grid from y = 0.0 to y = 10.0.
    for s in 0..20u32 {
        let sx = ((s % 5) as f32 - 2.0) * 1.4;
        let sy = 1.0 + (s / 5) as f32 * 2.2;
        let sz = ((s % 4) as f32 - 1.5) * 1.4;
        let mut def = sensor_box_def(BodyType::Static, Vec3::new(sx, sy, sz), 2.5, 1.5, 2.5);
        def.user_data = 10_000 + u64::from(s);
        specs.push((BodyId::from_index(s), def));
    }

    // 200 dynamic bodies falling from y = 12..20 down through the overlapping sensors.
    for i in 0..200u32 {
        let col = i % 10;
        let row = (i / 10) % 10;
        let layer = i / 100;
        let x = (col as f32 - 4.5) * 0.95;
        let z = (row as f32 - 4.5) * 0.95;
        let y = 11.5 + layer as f32 * 2.5 + ((i * 7) % 11) as f32 * 0.15;
        let mut def = box_def(BodyType::Dynamic, Vec3::new(x, y, z), 0.3, 0.3, 0.3);
        def.user_data = 20_000 + u64::from(i);
        def.shape.enable_sensor_events = true;
        def.shape.enable_contact_events = true;
        def.shape.enable_hit_events = true;
        specs.push((BodyId::from_index(20 + i), def));
    }

    if reverse_creation {
        specs.reverse();
    }
    for (id, def) in &specs {
        world.create_body_with_id(*id, def).unwrap();
    }
    world
}

fn trace_200_20(mode: Mode, reverse_creation: bool, steps: usize) -> (Vec<u64>, usize, usize) {
    let mut world = build_200_20_scene(mode, reverse_creation);
    let mut step_hashes = Vec::with_capacity(steps);
    let mut total_begins = 0usize;
    let mut total_ends = 0usize;
    for step in 1..=steps {
        world.step(DT);
        assert_events_sorted(&world, step);
        let se = world.sensor_events();
        total_begins += se.begin.len();
        total_ends += se.end.len();
        let mut mix = Mix::new(STATE_HASH_TAG);
        hash_step_events(&world, &mut mix);
        step_hashes.push(mix.finish());
    }
    world.validate().unwrap();
    (step_hashes, total_begins, total_ends)
}

#[test]
fn acceptance_4_order_200_bodies_20_sensors_strict_fast_and_creation_order() {
    let (run_a, begins_a, ends_a) = trace_200_20(Mode::Strict, false, 150);
    let (run_b, begins_b, ends_b) = trace_200_20(Mode::Strict, false, 150);
    let (run_fast, begins_f, ends_f) = trace_200_20(Mode::Fast, false, 150);
    let (run_rev, begins_r, ends_r) = trace_200_20(Mode::Strict, true, 150);

    assert!(begins_a > 500, "expected many sensor begins, got {begins_a}");
    assert!(ends_a > 500, "expected many sensor ends, got {ends_a}");
    assert_eq!(run_a, run_b, "two Strict runs differed");
    assert_eq!(run_a, run_fast, "Fast differed from Strict");
    assert_eq!(run_a, run_rev, "reversed creation order with same ids differed");
    assert_eq!((begins_a, ends_a), (begins_b, ends_b));
    assert_eq!((begins_a, ends_a), (begins_f, ends_f));
    assert_eq!((begins_a, ends_a), (begins_r, ends_r));
}

// =========================================================================
// Acceptance 5: Scale — mixed_900 shape (600 dynamic, 150 kinematic, 150 sensors)
// =========================================================================

fn build_mixed_900(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        mode,
        ..WorldDef::default()
    });
    ground(&mut world);

    // 150 sensors arranged across a 15 x 10 grid.
    for i in 0..150u32 {
        let gx = (i % 15) as f32 * 2.5 - 17.5;
        let gz = (i / 15) as f32 * 2.5 - 11.25;
        let mut def = sensor_box_def(BodyType::Static, Vec3::new(gx, 1.5, gz), 1.0, 1.5, 1.0);
        def.user_data = 100_000 + u64::from(i);
        world.create_body(&def).unwrap();
    }

    // 150 kinematic sweepers cruising across the grid.
    for i in 0..150u32 {
        let gx = (i % 15) as f32 * 2.5 - 17.5;
        let gz = (i / 15) as f32 * 2.5 - 11.25;
        let dir = if i.is_multiple_of(2) { 1.0 } else { -1.0 };
        let mut def = box_def(BodyType::Kinematic, Vec3::new(gx, 2.0, gz), 0.35, 0.35, 0.35);
        def.linear_velocity = Vec3::new(dir * 3.0, 0.0, 0.0);
        def.user_data = 200_000 + u64::from(i);
        def.shape.enable_sensor_events = true;
        def.shape.enable_contact_events = true;
        world.create_body(&def).unwrap();
    }

    // 600 dynamic boxes falling onto the grid and sensors.
    for i in 0..600u32 {
        let gx = (i % 20) as f32 * 1.8 - 17.1;
        let gz = ((i / 20) % 15) as f32 * 1.6 - 11.2;
        let layer = i / 300;
        let y = 1.0 + layer as f32 * 2.2 + ((i * 5) % 7) as f32 * 0.25;
        let mut def = box_def(BodyType::Dynamic, Vec3::new(gx, y, gz), 0.3, 0.3, 0.3);
        def.user_data = 300_000 + u64::from(i);
        def.shape.enable_sensor_events = true;
        def.shape.enable_contact_events = true;
        def.shape.enable_hit_events = true;
        world.create_body(&def).unwrap();
    }

    world
}

fn run_mixed_900_counts(mode: Mode, steps: usize) -> [usize; 6] {
    let mut world = build_mixed_900(mode);
    let mut counts = [0usize; 6];
    for step in 1..=steps {
        world.step(DT);
        assert_events_sorted(&world, step);
        let se = world.sensor_events();
        let ce = world.contact_events();
        let be = world.body_events();
        counts[0] += se.begin.len();
        counts[1] += se.end.len();
        counts[2] += ce.begin.len();
        counts[3] += ce.end.len();
        counts[4] += ce.hit.len();
        counts[5] += be.moved.len();
    }
    world.validate().unwrap();
    counts
}

#[test]
fn acceptance_5_scale_mixed_900_event_counts_equal() {
    let a = run_mixed_900_counts(Mode::Strict, 40);
    let b = run_mixed_900_counts(Mode::Strict, 40);
    let f = run_mixed_900_counts(Mode::Fast, 40);
    assert_eq!(a, b, "mixed_900 counts differed across Strict runs");
    assert_eq!(a, f, "mixed_900 counts differed between Strict and Fast");
    assert!(a[0] > 100, "expected sensor begins in mixed_900: {a:?}");
    assert!(a[2] > 100, "expected contact begins in mixed_900: {a:?}");
    assert!(a[4] > 50, "expected hit events in mixed_900: {a:?}");
    assert!(a[5] > 1000, "expected move events in mixed_900: {a:?}");
}

// =========================================================================
// Acceptance 6: Snapshot with 10 visitors inside sensors
// =========================================================================

#[test]
fn acceptance_6_snapshot_10_visitors_inside_no_dup_no_loss() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });

    // Two sensors, 5 visitors crossing each (10 visitors inside at snapshot step).
    let s1 = world
        .create_body(&sensor_box_def(
            BodyType::Static,
            Vec3::new(0.0, 0.0, 0.0),
            2.0,
            2.0,
            2.0,
        ))
        .unwrap();
    let s2 = world
        .create_body(&sensor_box_def(
            BodyType::Static,
            Vec3::new(0.0, 0.0, 6.0),
            2.0,
            2.0,
            2.0,
        ))
        .unwrap();

    for i in 0..10u32 {
        let z = if i < 5 {
            (i as f32 - 2.0) * 0.4
        } else {
            6.0 + ((i - 5) as f32 - 2.0) * 0.4
        };
        let mut def = box_def(BodyType::Dynamic, Vec3::new(-1.0, 0.0, z), 0.25, 0.25, 0.25);
        def.linear_velocity = Vec3::new(3.0, 0.0, 0.0);
        def.user_data = 500 + u64::from(i);
        def.shape.enable_sensor_events = true;
        world.create_body(&def).unwrap();
    }

    // Step until all 10 visitors are inside the sensors.
    for _ in 0..10 {
        world.step(DT);
    }
    assert_eq!(
        world.sensor_overlaps(s1).len() + world.sensor_overlaps(s2).len(),
        10
    );

    // Save and restore while all 10 visitors are inside.
    let bytes = snapshot(&world, world.step_count()).unwrap();
    let (tick, mut resumed): (u64, World) = restore(&bytes).unwrap();
    assert_eq!(tick, world.step_count());
    assert_eq!(resumed.state_hash(), world.state_hash());
    assert_eq!(resumed.sensor_overlaps(s1), world.sensor_overlaps(s1));
    assert_eq!(resumed.sensor_overlaps(s2), world.sensor_overlaps(s2));
    resumed.validate().unwrap();

    let mut resumed_begins = 0usize;
    let mut resumed_ends = 0usize;
    for step in 1..=90 {
        world.step(DT);
        resumed.step(DT);
        assert_eq!(
            resumed.state_hash(),
            world.state_hash(),
            "post-restore hash diverged at step {step}"
        );
        assert_eq!(
            resumed.sensor_events().begin,
            world.sensor_events().begin,
            "begin events diverged at step {step}"
        );
        assert_eq!(
            resumed.sensor_events().end,
            world.sensor_events().end,
            "end events diverged at step {step}"
        );
        assert_eq!(
            resumed.body_events().moved,
            world.body_events().moved,
            "move events diverged at step {step}"
        );
        resumed_begins += resumed.sensor_events().begin.len();
        resumed_ends += resumed.sensor_events().end.len();
    }

    assert_eq!(resumed_begins, 0, "no duplicate begin events after restore");
    assert_eq!(resumed_ends, 10, "no lost end events after restore");
    assert!(resumed.sensor_overlaps(s1).is_empty());
    assert!(resumed.sensor_overlaps(s2).is_empty());
}

#[test]
fn acceptance_6_snapshot_preserves_pending_destroy_end_event() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let sensor = world
        .create_body(&sensor_box_def(BodyType::Static, Vec3::ZERO, 2.0, 2.0, 2.0))
        .unwrap();
    let mut vdef = box_def(BodyType::Dynamic, Vec3::ZERO, 0.5, 0.5, 0.5);
    vdef.user_data = 99;
    vdef.shape.enable_sensor_events = true;
    world.create_body(&vdef).unwrap();

    world.step(DT);
    assert_eq!(world.sensor_overlaps(sensor).len(), 1);

    // Destroy sensor between steps, then snapshot BEFORE the next step.
    assert!(world.destroy_body(sensor));
    let bytes = snapshot(&world, world.step_count()).unwrap();
    let (_, mut resumed): (u64, World) = restore(&bytes).unwrap();
    assert_eq!(resumed.state_hash(), world.state_hash());

    world.step(DT);
    resumed.step(DT);
    assert_eq!(resumed.sensor_events().end.len(), 1);
    assert_eq!(resumed.sensor_events().end, world.sensor_events().end);
}

// =========================================================================
// Acceptance 7: Strict golden (600-step event sequence hash)
// =========================================================================

fn golden_scene(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        mode,
        ..WorldDef::default()
    });
    ground(&mut world);

    // 4 overlapping sensors at different heights.
    for s in 0..4u32 {
        let mut def = sensor_box_def(
            BodyType::Static,
            Vec3::new((s as f32 - 1.5) * 1.2, 1.5 + (s % 2) as f32 * 1.5, 0.0),
            1.6,
            0.9,
            2.0,
        );
        def.user_data = 1000 + u64::from(s);
        world.create_body(&def).unwrap();
    }

    // 1 kinematic sweeping sensor moving back and forth.
    let mut ks = sensor_box_def(BodyType::Kinematic, Vec3::new(-4.0, 0.8, 0.0), 0.7, 0.7, 1.5);
    ks.linear_velocity = Vec3::new(1.5, 0.0, 0.0);
    ks.user_data = 1100;
    world.create_body(&ks).unwrap();

    // 24 dynamic boxes & spheres falling into the sensors and onto the ground.
    for i in 0..24u32 {
        let x = ((i % 6) as f32 - 2.5) * 0.9;
        let z = (((i / 6) % 2) as f32 - 0.5) * 0.9;
        let y = 1.0 + (i / 6) as f32 * 1.4;
        let shape = if i.is_multiple_of(3) {
            Shape::sphere(Vec3::ZERO, 0.35)
        } else {
            Shape::cuboid(0.32, 0.32, 0.32)
        };
        let mut sdef = ShapeDef::new(shape);
        sdef.enable_sensor_events = true;
        sdef.enable_contact_events = true;
        sdef.enable_hit_events = true;
        sdef.material.restitution = if i.is_multiple_of(4) { 0.3 } else { 0.0 };
        let mut bdef = BodyDef::new(BodyType::Dynamic, Vec3::new(x, y, z), sdef);
        bdef.user_data = 2000 + u64::from(i);
        world.create_body(&bdef).unwrap();
    }

    world
}

fn golden_events_hash(mode: Mode, steps: usize) -> u64 {
    let mut world = golden_scene(mode);
    let mut mix = Mix::new(STATE_HASH_TAG);
    for step in 1..=steps {
        world.step(DT);
        assert_events_sorted(&world, step);
        hash_step_events(&world, &mut mix);
    }
    world.validate().unwrap();
    world.hash_into(&mut mix);
    mix.finish()
}

/// Digest of the 600-step sensor, contact, hit and move streams plus the final world state.
const GOLDEN_EVENTS_600: u64 = 0x24c8_9f6e_93be_818e;

#[test]
fn strict_golden_sensors_and_events_600_steps() {
    let a = golden_events_hash(Mode::Strict, 600);
    let b = golden_events_hash(Mode::Strict, 600);
    let fast = golden_events_hash(Mode::Fast, 600);
    println!("PLATFORM LEGS: strict_golden_sensors_and_events_600_steps {a:#018x}");
    assert_eq!(a, b, "two Strict runs differed");
    assert_eq!(a, fast, "Fast differed from Strict");
    assert_eq!(a, GOLDEN_EVENTS_600, "golden moved: {a:#018x}");
}

// =========================================================================
// Pipeline-side sensor volumes (Box, Sphere, BelowPlane)
// =========================================================================

#[test]
fn volume_tracker_box_sphere_below_plane_order_and_snapshot() {
    let mut tracker = VolumeTracker::new();
    // Register volumes out of id order to verify ascending (volume_id, body_id) sorting.
    assert!(tracker.add_volume(30, VolumeShape::below_y(-10.0)));
    assert!(tracker.add_volume(10, VolumeShape::box_at(Vec3::ZERO, Vec3::new(1.0, 1.0, 1.0))));
    assert!(tracker.add_volume(20, VolumeShape::sphere(Vec3::new(5.0, 0.0, 0.0), 1.5)));
    assert!(
        !tracker.add_volume(10, VolumeShape::below_y(0.0)),
        "duplicate id rejected"
    );

    // Step 1: bodies supplied in descending id order; events and inside lists must be ascending.
    let bodies_step1 = [
        VolumeBody::point(300, Vec3::new(0.0, -12.0, 0.0)), // below kill plane 30
        VolumeBody::sphere(200, Vec3::new(6.0, 0.0, 0.0), 0.6), // overlaps sphere 20
        VolumeBody::point(100, Vec3::new(0.2, 0.2, 0.2)),   // inside box 10
        VolumeBody::point(50, Vec3::new(-0.5, 0.0, 0.0)),   // inside box 10
    ];
    tracker.step(&bodies_step1);
    assert_eq!(
        tracker.events().enter,
        &[
            VolumeEvent {
                volume_id: 10,
                body_id: 50
            },
            VolumeEvent {
                volume_id: 10,
                body_id: 100
            },
            VolumeEvent {
                volume_id: 20,
                body_id: 200
            },
            VolumeEvent {
                volume_id: 30,
                body_id: 300
            },
        ]
    );
    assert!(tracker.events().exit.is_empty());
    assert_eq!(tracker.inside(10), &[50, 100]);
    assert_eq!(tracker.inside(20), &[200]);
    assert_eq!(tracker.inside(30), &[300]);

    // Snapshot & restore while bodies are inside.
    let bytes = snapshot(&tracker, 1).unwrap();
    let (tick, mut resumed): (u64, VolumeTracker) = restore(&bytes).unwrap();
    assert_eq!(tick, 1);
    assert_eq!(resumed.state_hash(), tracker.state_hash());

    // Step 2: body 50 leaves box 10; body 300 is despawned (omitted from slice); body 100 stays.
    let bodies_step2 = [
        VolumeBody::sphere(200, Vec3::new(6.0, 0.0, 0.0), 0.6),
        VolumeBody::point(100, Vec3::new(0.2, 0.2, 0.2)),
        VolumeBody::point(50, Vec3::new(10.0, 0.0, 0.0)),
    ];
    tracker.step(&bodies_step2);
    resumed.step(&bodies_step2);
    assert_eq!(resumed.state_hash(), tracker.state_hash());
    assert!(resumed.events().enter.is_empty());
    assert_eq!(
        resumed.events().exit,
        &[
            VolumeEvent {
                volume_id: 10,
                body_id: 50
            },
            VolumeEvent {
                volume_id: 30,
                body_id: 300
            },
        ]
    );
    assert_eq!(resumed.inside(10), &[100]);
    assert_eq!(resumed.inside(20), &[200]);
    assert!(resumed.inside(30).is_empty());

    // Removing a volume emits exit for bodies inside it on the next step.
    assert!(resumed.remove_volume(20));
    resumed.step(&bodies_step2);
    assert_eq!(
        resumed.events().exit,
        &[VolumeEvent {
            volume_id: 20,
            body_id: 200
        }]
    );

    // Oriented box volume rotation check: 45 deg around Y (sin/cos of 22.5 deg).
    let mut rot_tracker = VolumeTracker::new();
    let q = Quaternion::new(Vec3::new(0.0, 0.382_683_43, 0.0), 0.923_879_5).normalize();
    rot_tracker.add_volume(
        1,
        VolumeShape::Box {
            center: Vec3::ZERO,
            half_extents: Vec3::new(2.0, 1.0, 0.2),
            rotation: q,
        },
    );
    rot_tracker.step(&[
        VolumeBody::point(1, Vec3::new(1.2, 0.0, -1.2)), // along rotated X axis (inside)
        VolumeBody::point(2, Vec3::new(1.2, 0.0, 1.2)),  // perpendicular to rotated X axis (outside)
    ]);
    assert_eq!(rot_tracker.inside(1), &[1]);
}

#[test]
fn canonical_hit_normal_flips_when_box_has_lower_id_than_floor() {
    let mut world = World::new(WorldDef::default());
    // Create the dynamic box FIRST (id 0) and the static floor SECOND (id 1), so contact internal
    // order (HalfSpace > Hull) is flipped relative to canonical order (shape 0 < shape 1).
    let mut bdef = box_def(BodyType::Dynamic, Vec3::new(0.0, 2.5, 0.0), 0.5, 0.5, 0.5);
    bdef.user_data = 100;
    bdef.shape.enable_hit_events = true;
    bdef.shape.enable_contact_events = true;
    let box_id = world.create_body(&bdef).unwrap();

    let mut fdef = BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
    );
    fdef.user_data = 200;
    let floor_id = world.create_body(&fdef).unwrap();

    let mut saw_hit = false;
    for _ in 0..90 {
        world.step(DT);
        for h in world.contact_events().hit {
            assert_eq!(h.body_id_a, box_id);
            assert_eq!(h.body_id_b, floor_id);
            assert_eq!(h.user_data_a, 100);
            assert_eq!(h.user_data_b, 200);
            // Normal must point from shape_id_a (box, above) toward shape_id_b (floor, below): -Y.
            assert!(
                h.normal.y < -0.99,
                "expected flipped normal pointing -Y, got {:?}",
                h.normal
            );
            saw_hit = true;
        }
    }
    assert!(saw_hit, "expected hit event with flipped normal");
}

#[test]
fn sleeping_pair_emits_no_contact_or_sensor_events() {
    let mut world = World::new(WorldDef::default());
    ground(&mut world);

    // Two dynamic boxes stacked on the ground, plus a dynamic sensor sleeping on top of a visitor.
    let mut b1 = box_def(BodyType::Dynamic, Vec3::new(0.0, 0.5, 0.0), 0.5, 0.5, 0.5);
    b1.shape.enable_contact_events = true;
    b1.shape.enable_hit_events = true;
    b1.shape.enable_sensor_events = true;
    let id1 = world.create_body(&b1).unwrap();

    let mut b2 = box_def(BodyType::Dynamic, Vec3::new(0.0, 1.5, 0.0), 0.5, 0.5, 0.5);
    b2.shape.enable_contact_events = true;
    b2.shape.enable_hit_events = true;
    b2.shape.enable_sensor_events = true;
    let id2 = world.create_body(&b2).unwrap();

    let mut sdef = sensor_box_def(BodyType::Dynamic, Vec3::new(0.0, 1.0, 0.0), 1.0, 1.0, 1.0);
    sdef.gravity_scale = 0.0;
    let sensor = world.create_body(&sdef).unwrap();

    for _ in 0..120 {
        world.step(DT);
    }
    assert!(!world.is_awake(id1) && !world.is_awake(id2) && !world.is_awake(sensor));
    assert_eq!(world.sensor_overlaps(sensor).len(), 2);

    for _ in 0..60 {
        world.step(DT);
        assert!(world.sensor_events().begin.is_empty());
        assert!(world.sensor_events().end.is_empty());
        assert!(world.contact_events().begin.is_empty());
        assert!(world.contact_events().end.is_empty());
        assert!(world.contact_events().hit.is_empty());
        assert!(world.body_events().moved.is_empty());
    }
}

#[test]
fn steady_scene_keeps_event_buffer_capacity_without_reallocating() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let _sensor = world
        .create_body(&sensor_box_def(BodyType::Static, Vec3::ZERO, 2.0, 2.0, 2.0))
        .unwrap();
    let mut bdef = box_def(BodyType::Kinematic, Vec3::new(-4.0, 0.0, 0.0), 0.5, 0.5, 0.5);
    bdef.linear_velocity = Vec3::new(6.0, 0.0, 0.0);
    bdef.shape.enable_sensor_events = true;
    let mover = world.create_body(&bdef).unwrap();

    // Run one full crossing cycle to warm event buffers.
    for _ in 0..80 {
        world.step(DT);
    }
    assert_eq!(world.body_events().moved.len(), 1);
    assert_eq!(world.body_events().moved[0].body_id, mover);
    let ptr_move_1 = world.body_events().moved.as_ptr();

    // Reverse and step again in a steady body count: body_move buffer address must stay identical.
    world.set_linear_velocity(mover, Vec3::new(-6.0, 0.0, 0.0));
    for _ in 0..80 {
        world.step(DT);
        assert_eq!(world.body_events().moved.len(), 1);
        assert_eq!(world.body_events().moved[0].body_id, mover);
        assert_eq!(
            world.body_events().moved.as_ptr(),
            ptr_move_1,
            "body_move buffer reallocated in steady scene"
        );
    }
}

#[test]
fn a_sensor_role_never_reports_contact_or_hit_events() {
    let mut by_role = box_def(BodyType::Dynamic, Vec3::ZERO, 0.5, 0.5, 0.5);
    by_role.shape.role = regia_phys_core::body::ShapeRole::Sensor;
    by_role.shape.enable_contact_events = true;
    by_role.shape.enable_hit_events = true;
    let mut by_flag = by_role.clone();
    by_flag.shape.role = regia_phys_core::body::ShapeRole::Solid;
    by_flag.shape.is_sensor = true;
    let hash = |def: &BodyDef| {
        let mut world = World::new(WorldDef::default());
        world.create_body(def).unwrap();
        let (_, copy): (_, World) = restore(&snapshot(&world, 0).unwrap()).expect("a live sensor restores");
        assert_eq!(copy.state_hash(), world.state_hash());
        world.state_hash()
    };
    assert_eq!(hash(&by_role), hash(&by_flag));
}
