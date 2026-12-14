// SPDX-License-Identifier: MPL-2.0
//! The unified tick event stream (`event::TickEvents`, ADR-14588): the closing speed a fall or a
//! ram reports is the approach speed before the solve; the stream order depends only on what was
//! pushed; Strict and Fast give the same stream; restore-then-step gives the same stream as the
//! uninterrupted run; trigger volumes, joints and controllers land in the same order.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::response::{
    ContactRecord, NoHooks, PairFilter, ResponseParams, ResponseRule, StepParams,
};
use regia_phys_core::collide::shape::ColliderShape;
use regia_phys_core::collide::step::{ContactScratch, NoStatics, step_contacts};
use regia_phys_core::collide::{CollideBody, ContactParams};
use regia_phys_core::event::{
    EventKind, EventSource, StreamParams, TickEvent, TickEvents, TouchTracker, pack_entity, shape_entity,
    unpack_entity,
};
use regia_phys_core::float::det_max;
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::hash::{Mix, STATE_HASH_TAG};
use regia_phys_core::linalg::{Transform, sqrt};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::types::Basis3;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Mode, Quaternion, Shape, ShapeDef, StateHash, Vec3, VolumeBody, VolumeEvent,
    VolumeEvents, VolumeShape, VolumeTracker, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

type Body = CollideBody<()>;

fn id(index: u32) -> EntityId {
    EntityId { index, generation: 0 }
}

fn ground(world: &mut World) -> BodyId {
    let def = BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
    );
    world.create_body(&def).unwrap()
}

/// A dynamic body with contact and hit events on.
fn reporting_body(world: &mut World, shape: Shape, at: Vec3) -> BodyId {
    let mut sdef = ShapeDef::new(shape);
    sdef.enable_contact_events = true;
    sdef.enable_hit_events = true;
    world
        .create_body(&BodyDef::new(BodyType::Dynamic, at, sdef))
        .unwrap()
}

/// Hookable-step parameters: four passes, 1 cm slop, the legacy response.
fn step_params() -> StepParams {
    StepParams {
        contact: ContactParams::default(),
        response: ResponseParams {
            solver_passes: 4,
            restitution: 0.2,
            friction: 0.3,
            keep: 0.0,
            rest_speed: 1.0,
            slop: 0.01,
            max_push: 2.0,
            vertical_normal: 0.7,
            min_horizontal: 0.25,
            fixed_body_mass: 1500.0,
            max_separator_pairs: 4096,
            rule: ResponseRule::Legacy,
            filter: PairFilter::default(),
        },
    }
}

fn sphere_body(index: u32, at: Vec3, velocity: Vec3) -> Body {
    let mut b = CollideBody::new(
        id(index),
        at,
        Basis3::IDENTITY,
        ColliderShape::Sphere { radius: 1.0 },
        10.0,
        true,
        (),
    );
    b.velocity = velocity;
    b
}

fn integrate(bodies: &mut [Body], dt: f32) {
    for b in bodies.iter_mut().filter(|b| b.moving) {
        b.start = b.position;
        b.position += b.velocity.scale(dt);
        b.update_bounds();
    }
}

fn record(a: u32, b: u32, normal: Vec3, closing: f32, impulse: f32) -> ContactRecord {
    ContactRecord {
        a: id(a),
        b: id(b),
        normal,
        point: Vec3::ZERO,
        penetration: 0.0,
        closing_speed: closing,
        normal_impulse: impulse,
    }
}

fn stream_hash(events: &TickEvents) -> u64 {
    let mut mix = Mix::new(STATE_HASH_TAG);
    events.hash_into(&mut mix);
    mix.finish()
}

fn assert_sorted(events: &TickEvents) {
    for w in events.events().windows(2) {
        assert!(
            w[0].sort_key() <= w[1].sort_key(),
            "stream out of order: {:?} then {:?}",
            w[0],
            w[1]
        );
    }
}

// ================================================================================================
// Fall damage: the hit reports the approach speed before the solve of the landing step
// ================================================================================================

/// A test-side damage rule: speed above `safe` costs `per_m_s` per m/s. The stream reports the
/// speed; the rule is the game's.
struct FallDamage {
    victim: EntityId,
    safe: f32,
    per_m_s: f32,
    damage: f32,
    hits: usize,
}

impl FallDamage {
    fn on_event(&mut self, _tick: u64, e: &TickEvent) {
        if e.kind == EventKind::Hit && (e.record.a == self.victim || e.record.b == self.victim) {
            self.hits += 1;
            self.damage += det_max(e.record.closing_speed - self.safe, 0.0) * self.per_m_s;
        }
    }
}

#[test]
fn fall_damage_reads_the_pre_solve_speed_once() {
    let mut world = World::new(WorldDef::default());
    let g = -world.def().gravity.y;
    let floor = ground(&mut world);
    let h = 2.0_f32;
    let crate_body = reporting_body(
        &mut world,
        Shape::cuboid(0.5, 0.5, 0.5),
        Vec3::new(0.0, h + 0.5, 0.0),
    );
    let victim = shape_entity(world.shape_id(crate_body).unwrap(), crate_body, 0);
    let floor_entity = shape_entity(world.shape_id(floor).unwrap(), floor, 0);

    let mut events = TickEvents::new();
    let mut hook = FallDamage {
        victim,
        safe: 3.0,
        per_m_s: 10.0,
        damage: 0.0,
        hits: 0,
    };
    let mut landing = None;
    let mut begins = 0;
    for tick in 1..=180u64 {
        world.step(DT);
        events.begin_tick(tick);
        events.push_world(&world, shape_entity);
        events.finish();
        assert_sorted(&events);
        begins += events.of_kind(EventKind::BeginTouch).count();
        if let Some(hit) = events.of_kind(EventKind::Hit).next() {
            assert!(landing.is_none(), "a resting crate hit twice (tick {tick})");
            landing = Some((tick, *hit, world.linear_velocity(crate_body)));
        }
        events.dispatch(&mut |t, e: &TickEvent| hook.on_event(t, e));
    }

    let (tick, hit, velocity_after) = landing.expect("the crate landed");
    let expected = sqrt(2.0 * g * h);
    let rel = (hit.record.closing_speed - expected).abs() / expected;
    println!(
        "landing tick {tick}: closing {:.4} m/s, sqrt(2gh) {expected:.4}, impulse {:.4}, after-solve vy {:.4}",
        hit.record.closing_speed, hit.record.normal_impulse, velocity_after.y
    );
    assert!(
        rel < 0.02,
        "closing {} vs sqrt(2gh) {expected}",
        hit.record.closing_speed
    );
    // The pair, canonical: the floor's shape was created first, so it is `a`, and the normal
    // points from the floor up to the crate.
    assert_eq!((hit.record.a, hit.record.b), (floor_entity, victim));
    assert!(hit.record.normal.y > 0.99, "{:?}", hit.record.normal);
    assert!(hit.record.normal_impulse > 0.0);
    assert_eq!(hit.source, EventSource::World);
    // The solve took most of the speed out: the post-solve velocity is the wrong damage input.
    assert!(
        -velocity_after.y < 0.5 * expected,
        "after-solve speed {} would not tell a hard landing from a soft one",
        -velocity_after.y
    );
    assert_eq!(begins, 1, "one begin touch for the landing");
    assert_eq!(hook.hits, 1, "the hook saw the landing once");
    let want = (expected - 3.0) * 10.0;
    assert!(
        (hook.damage - want).abs() < 0.02 * want + 0.5,
        "damage {} vs {want}",
        hook.damage
    );
}

#[test]
fn begin_touch_in_the_landing_tick_carries_the_same_speed_as_the_hit() {
    let mut world = World::new(WorldDef::default());
    ground(&mut world);
    reporting_body(
        &mut world,
        Shape::sphere(Vec3::ZERO, 0.4),
        Vec3::new(0.0, 3.0, 0.0),
    );
    let mut events = TickEvents::new();
    for tick in 1..=180u64 {
        world.step(DT);
        events.begin_tick(tick);
        events.push_world(&world, shape_entity);
        events.finish();
        let begin = events.of_kind(EventKind::BeginTouch).next().copied();
        let hit = events.of_kind(EventKind::Hit).next().copied();
        if let (Some(begin), Some(hit)) = (begin, hit) {
            assert_eq!(begin.record.closing_speed, hit.record.closing_speed);
            assert_eq!(begin.record.normal_impulse, hit.record.normal_impulse);
            assert_eq!((begin.record.a, begin.record.b), (hit.record.a, hit.record.b));
            assert_eq!(begin.feature, hit.feature);
            return;
        }
    }
    panic!("the ball never landed with a begin and a hit in one tick");
}

/// The hit-event switch of a compound body reaches its children's contacts: a falling compound
/// reports its landing with the pre-solve speed, like a single-shape body.
#[test]
fn compound_landing_reports_the_pre_solve_speed() {
    let mut world = World::new(WorldDef::default());
    let g = -world.def().gravity.y;
    ground(&mut world);
    let h = 2.0_f32;
    let child = |x: f32| {
        CompoundChild::new(
            Shape::cuboid(0.5, 0.5, 0.5),
            Transform::new(Vec3::new(x, 0.0, 0.0), Quaternion::IDENTITY),
        )
    };
    let compound = Shape::compound(Compound::new(vec![child(-1.0), child(1.0)]).unwrap());
    reporting_body(&mut world, compound, Vec3::new(0.0, h + 0.5, 0.0));

    let mut events = TickEvents::new();
    for tick in 1..=180u64 {
        world.step(DT);
        events.begin_tick(tick);
        events.push_world(&world, shape_entity);
        events.finish();
        let closing = events
            .of_kind(EventKind::Hit)
            .map(|e| e.record.closing_speed)
            .fold(None, |best: Option<f32>, s| {
                Some(best.map_or(s, |b| det_max(b, s)))
            });
        if let Some(closing) = closing {
            let expected = sqrt(2.0 * g * h);
            assert!(
                (closing - expected).abs() < 0.02 * expected,
                "tick {tick}: compound closing {closing} vs sqrt(2gh) {expected}"
            );
            return;
        }
    }
    panic!("the compound landed without a hit event");
}

// ================================================================================================
// Ram damage on the hookable step: per pair, closing speed before the response, id order
// ================================================================================================

/// A test-side ram rule with its own numbers: damage to both sides is
/// `scale * closing_speed^2` above `threshold`.
#[derive(Default)]
struct RamDamage {
    log: Vec<(EntityId, EntityId, f32)>,
}

#[test]
fn ram_hits_report_each_pair_once_in_id_order() {
    // Slice order is not id order: ids 9, 5, 2. Ids 2 and 5 close at 4 m/s; id 9 touches id 2 but
    // moves away from it.
    let mut bodies = vec![
        sphere_body(9, Vec3::new(3.85, 0.0, 0.0), Vec3::new(-0.5, 0.0, 0.0)),
        sphere_body(5, Vec3::new(0.0, 0.0, 0.0), Vec3::new(3.0, 0.0, 0.0)),
        sphere_body(2, Vec3::new(1.9, 0.0, 0.0), Vec3::new(-1.0, 0.0, 0.0)),
    ];
    let params = step_params();
    let mut scratch = ContactScratch::new();
    let mut touch = TouchTracker::new();
    let mut events = TickEvents::new();
    step_contacts(&mut bodies, &NoStatics, &params, &mut NoHooks, &mut scratch);
    events.begin_tick(1);
    events.push_collide(scratch.records(), &mut touch, &StreamParams::default());
    let mut ram = RamDamage::default();
    events.dispatch(&mut |_t: u64, e: &TickEvent| {
        if e.kind == EventKind::Hit {
            let (threshold, scale) = (2.0_f32, 0.5_f32);
            let dmg = det_max(e.record.closing_speed - threshold, 0.0);
            ram.log.push((e.record.a, e.record.b, scale * dmg * dmg));
        }
    });

    let kinds: Vec<_> = events
        .events()
        .iter()
        .map(|e| (e.kind, e.record.a.index, e.record.b.index))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (EventKind::BeginTouch, 2, 5),
            (EventKind::BeginTouch, 2, 9),
            (EventKind::Hit, 2, 5),
        ]
    );
    let hit = events.of_kind(EventKind::Hit).next().unwrap();
    assert_eq!(
        hit.record.closing_speed, 4.0,
        "the approach speed before the response"
    );
    assert!(hit.record.normal_impulse > 0.0);
    assert!(
        hit.record.normal.x < -0.99,
        "normal from id 2 to id 5: {:?}",
        hit.record.normal
    );
    assert_eq!(touch.touching(), &[(id(2), id(5)), (id(2), id(9))]);
    assert_eq!(ram.log, vec![(id(2), id(5), 0.5 * 2.0 * 2.0)]);

    // The same contacts on the next tick are not new: no begin, and no end while they touch.
    let mut events2 = TickEvents::new();
    events2.begin_tick(2);
    touch.update(scratch.records(), &mut events2);
    assert!(events2.is_empty(), "{:?}", events2.events());
    // Nothing touching: both pairs end, in pair order.
    touch.update(&[], &mut events2);
    events2.finish();
    let ends: Vec<_> = events2
        .events()
        .iter()
        .map(|e| (e.kind, e.record.a.index, e.record.b.index))
        .collect();
    assert_eq!(
        ends,
        vec![(EventKind::EndTouch, 2, 5), (EventKind::EndTouch, 2, 9)]
    );
    assert!(touch.touching().is_empty());
}

#[test]
fn collide_hits_need_threshold_and_impulse() {
    let mut events = TickEvents::new();
    let mut touch = TouchTracker::new();
    let params = StreamParams { hit_threshold: 2.0 };
    let records = [
        record(1, 2, Vec3::X, 2.0, 5.0), // at the threshold: not a hit
        record(1, 3, Vec3::X, 2.5, 0.0), // no impulse: not a hit
        record(1, 4, Vec3::X, 2.5, 1.0), // hit
    ];
    events.push_collide(&records, &mut touch, &params);
    events.finish();
    let hits: Vec<_> = events.of_kind(EventKind::Hit).map(|e| e.record.b.index).collect();
    assert_eq!(hits, vec![4]);
    assert_eq!(events.of_kind(EventKind::BeginTouch).count(), 3);
}

// ================================================================================================
// Order
// ================================================================================================

fn mixed_events() -> Vec<TickEvent> {
    let mut out = TickEvents::new();
    out.push_pair(
        EventKind::Hit,
        EventSource::Collide,
        0,
        record(7, 3, Vec3::Y, 5.0, 1.0),
    );
    out.push_pair(
        EventKind::Hit,
        EventSource::Disc,
        0,
        record(3, 7, -Vec3::Y, 5.0, 1.0),
    );
    out.push_pair(
        EventKind::BeginTouch,
        EventSource::World,
        9,
        record(1, 2, Vec3::X, 0.0, 0.0),
    );
    out.push_pair(
        EventKind::BeginTouch,
        EventSource::World,
        4,
        record(1, 2, Vec3::X, 0.0, 0.0),
    );
    out.push_pair(
        EventKind::EndTouch,
        EventSource::Collide,
        0,
        record(8, 6, Vec3::ZERO, 0.0, 0.0),
    );
    out.push_pair(
        EventKind::SensorBegin,
        EventSource::Collide,
        0,
        record(20, 11, Vec3::ZERO, 0.0, 0.0),
    );
    out.push_joint_threshold(id(40), id(12), 3, 250.0);
    out.push_controller_contact(record(30, 10, Vec3::Z, 1.5, 0.0), 0);
    // Same key, different record: the record bits order them.
    out.push_pair(
        EventKind::Hit,
        EventSource::Host,
        0,
        record(3, 7, Vec3::Y, 6.0, 1.0),
    );
    out.push_pair(
        EventKind::Hit,
        EventSource::Host,
        0,
        record(3, 7, Vec3::Y, 5.5, 1.0),
    );
    out.events().to_vec()
}

#[test]
fn stream_order_depends_only_on_the_events() {
    let base = mixed_events();
    let mut forward = TickEvents::new();
    for e in &base {
        forward.push(*e);
    }
    forward.finish();
    assert_sorted(&forward);

    // Reverse and an interleaved order (two workers handing back alternate halves).
    let mut reverse = TickEvents::new();
    for e in base.iter().rev() {
        reverse.push(*e);
    }
    let mut interleaved = TickEvents::new();
    for e in base.iter().skip(1).step_by(2).chain(base.iter().step_by(2)) {
        interleaved.push(*e);
    }
    reverse.finish();
    interleaved.finish();
    assert_eq!(forward.events(), reverse.events());
    assert_eq!(forward.events(), interleaved.events());
    assert_eq!(stream_hash(&forward), stream_hash(&reverse));

    let keys: Vec<_> = forward
        .events()
        .iter()
        .map(|e| {
            (
                e.kind.name(),
                e.record.a.index,
                e.record.b.index,
                e.feature,
                e.source,
            )
        })
        .collect();
    assert_eq!(
        keys,
        vec![
            ("begin_touch", 1, 2, 4, EventSource::World),
            ("begin_touch", 1, 2, 9, EventSource::World),
            ("end_touch", 6, 8, 0, EventSource::Collide),
            ("hit", 3, 7, 0, EventSource::Collide),
            ("hit", 3, 7, 0, EventSource::Disc),
            ("hit", 3, 7, 0, EventSource::Host),
            ("hit", 3, 7, 0, EventSource::Host),
            // Sensor kinds keep the sensor in `a`: ordered by (lower, higher), reported as given.
            ("sensor_begin", 20, 11, 0, EventSource::Collide),
            ("joint_threshold", 12, 40, 3, EventSource::Host),
            ("controller_contact", 10, 30, 0, EventSource::Host),
        ]
    );
    // Canonical pairs flip the normal: the collide hit was pushed as 7 -> 3 along +Y.
    assert_eq!(forward.events()[3].record.normal, -Vec3::Y);
    // Equal keys fall back to the record bits: closing 5.5 before 6.0.
    assert_eq!(forward.events()[5].record.closing_speed, 5.5);
    assert_eq!(forward.events()[6].record.closing_speed, 6.0);
    // Controller contact is canonical too.
    assert_eq!(forward.events()[9].record.normal, -Vec3::Z);
    assert_eq!(forward.events()[8].record.normal_impulse, 250.0);
}

#[test]
fn finish_is_idempotent_and_dispatch_walks_stream_order() {
    let mut events = TickEvents::new();
    events.begin_tick(42);
    for e in mixed_events() {
        events.push(e);
    }
    assert!(!events.is_finished());
    let mut seen = Vec::new();
    events.dispatch(&mut |tick: u64, e: &TickEvent| seen.push((tick, *e)));
    assert!(events.is_finished());
    let once = events.events().to_vec();
    events.finish();
    assert_eq!(events.events(), once.as_slice());
    assert_eq!(seen.len(), once.len());
    assert!(seen.iter().zip(&once).all(|((t, a), b)| *t == 42 && a == b));
    events.begin_tick(43);
    assert!(events.is_empty() && events.tick() == 43);
}

/// Two sensor events with the sensor and visitor swapped share kind, pair, feature, source and
/// record bits; only `record.a`/`record.b` tell them apart, so the order must still not depend on
/// which one was pushed first. Entity 3 and entity 5 each own a trigger volume and a body, and
/// each body enters the other's volume in the same step.
#[test]
fn swapped_sensor_pairs_sort_the_same_in_any_push_order() {
    let (three, five) = (pack_entity(id(3)), pack_entity(id(5)));
    let enter = [
        VolumeEvent {
            volume_id: three,
            body_id: five,
        },
        VolumeEvent {
            volume_id: five,
            body_id: three,
        },
    ];
    let enter_reversed = [enter[1], enter[0]];
    let stream = |enter: &[VolumeEvent]| {
        let mut events = TickEvents::new();
        events.push_volumes(VolumeEvents { enter, exit: &[] }, unpack_entity);
        events.finish();
        events
    };
    let (forward, reverse) = (stream(&enter), stream(&enter_reversed));
    assert_eq!(forward.events(), reverse.events());
    assert_eq!(stream_hash(&forward), stream_hash(&reverse));
    let sensors: Vec<_> = forward
        .events()
        .iter()
        .map(|e| (e.record.a.index, e.record.b.index))
        .collect();
    assert_eq!(
        sensors,
        vec![(3, 5), (5, 3)],
        "ties break on the sensor, then the visitor"
    );

    // The same holds for raw pushes of any kind with `a > b`.
    let raw = |a: u32, b: u32| TickEvent {
        kind: EventKind::Hit,
        source: EventSource::Host,
        feature: 0,
        record: record(a, b, Vec3::ZERO, 2.0, 1.0),
        step: 0,
    };
    let mut first = TickEvents::new();
    first.push(raw(2, 9));
    first.push(raw(9, 2));
    let mut second = TickEvents::new();
    second.push(raw(9, 2));
    second.push(raw(2, 9));
    first.finish();
    second.finish();
    assert_eq!(first.events(), second.events());
}

// ================================================================================================
// Strict against Fast, and a Strict stream hash for the platform legs
// ================================================================================================

fn pile_scene(mode: Mode) -> World {
    let mut world = World::new(WorldDef {
        mode,
        ..WorldDef::default()
    });
    ground(&mut world);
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
        // Every third body reports nothing, so pairs with and without hit sampling mix.
        sdef.enable_contact_events = i % 3 != 2;
        sdef.enable_hit_events = i % 3 != 2;
        sdef.material.restitution = if i.is_multiple_of(4) { 0.3 } else { 0.0 };
        world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(x, y, z), sdef))
            .unwrap();
    }
    world
}

/// Per-tick stream hashes of `steps` ticks of the pile, and the event counts per kind.
fn pile_streams(mode: Mode, steps: u64) -> (Vec<u64>, [usize; 7]) {
    let mut world = pile_scene(mode);
    let mut events = TickEvents::new();
    let mut hashes = Vec::new();
    let mut counts = [0usize; 7];
    for tick in 1..=steps {
        world.step(DT);
        events.begin_tick(tick);
        events.push_world(&world, shape_entity);
        events.finish();
        assert_sorted(&events);
        for e in events.events() {
            counts[e.kind as usize] += 1;
        }
        hashes.push(stream_hash(&events));
    }
    (hashes, counts)
}

#[test]
fn strict_and_fast_give_the_same_stream() {
    let (strict, counts) = pile_streams(Mode::Strict, 300);
    let (again, _) = pile_streams(Mode::Strict, 300);
    let (fast, _) = pile_streams(Mode::Fast, 300);
    assert_eq!(strict, again, "two Strict runs differed");
    assert_eq!(strict, fast, "Fast differed from Strict");
    assert!(counts[EventKind::BeginTouch as usize] > 0, "{counts:?}");
    assert!(counts[EventKind::Hit as usize] > 0, "{counts:?}");
    let mut mix = Mix::new(STATE_HASH_TAG);
    for h in &strict {
        mix.u64(*h);
    }
    // Platform legs compare this line across targets; it is printed, not locked.
    println!(
        "PLATFORM LEGS: contact_events_pile_stream_300 {:#018x} counts {counts:?}",
        mix.finish()
    );
}

// ================================================================================================
// Restore, then step: the same stream
// ================================================================================================

/// One tick of both pipelines: step the world and the hookable step, push both into `events`.
fn both_tick(
    world: &mut World,
    bodies: &mut [Body],
    touch: &mut TouchTracker,
    events: &mut TickEvents,
    tick: u64,
) {
    world.step(DT);
    for b in bodies.iter_mut() {
        b.velocity.y -= 9.81 * DT;
        if b.position.y < 1.0 && b.velocity.y < 0.0 {
            b.velocity.y = -b.velocity.y * 0.5;
        }
    }
    integrate(bodies, DT);
    let mut scratch = ContactScratch::new();
    step_contacts(bodies, &NoStatics, &step_params(), &mut NoHooks, &mut scratch);
    events.begin_tick(tick);
    // The world's entities live in the upper half of the id space, the hookable step's bodies in
    // the lower half, so the two pipelines never name the same entity.
    events.push_world(world, |s, b, u| {
        let e = shape_entity(s, b, u);
        EntityId {
            index: e.index | 0x8000_0000,
            ..e
        }
    });
    events.push_collide(scratch.records(), touch, &StreamParams::default());
    events.finish();
}

fn crowd() -> Vec<Body> {
    (0..8u32)
        .map(|i| {
            let x = (i as f32 - 3.5) * 1.7;
            let v = if i % 2 == 0 { 2.5 } else { -2.5 };
            sphere_body(
                100 - i * 3,
                Vec3::new(x, 2.0 + (i % 3) as f32, 0.0),
                Vec3::new(v, 0.0, 0.0),
            )
        })
        .collect()
}

#[test]
fn restore_then_step_gives_the_same_stream() {
    let mut world = pile_scene(Mode::Strict);
    let mut bodies = crowd();
    let mut touch = TouchTracker::new();
    let mut events = TickEvents::new();
    for tick in 1..=40 {
        both_tick(&mut world, &mut bodies, &mut touch, &mut events, tick);
    }
    assert!(
        !touch.touching().is_empty() || !events.is_empty(),
        "the scene should be in contact"
    );

    // Save the world and the touch tracker at tick 40; the hookable step's bodies are the
    // caller's own state, cloned here.
    let world_bytes = snapshot(&world, 40).unwrap();
    let touch_bytes = snapshot(&touch, 40).unwrap();
    let (_, mut world2): (u64, World) = restore(&world_bytes).unwrap();
    let (_, mut touch2): (u64, TouchTracker) = restore(&touch_bytes).unwrap();
    assert_eq!(touch2, touch);
    assert_eq!(touch2.state_hash(), touch.state_hash());
    let mut bodies2 = bodies.clone();
    let mut events2 = TickEvents::new();

    let mut seen = [0usize; 7];
    for tick in 41..=160 {
        both_tick(&mut world, &mut bodies, &mut touch, &mut events, tick);
        both_tick(&mut world2, &mut bodies2, &mut touch2, &mut events2, tick);
        assert_eq!(
            events.events(),
            events2.events(),
            "stream diverged at tick {tick}"
        );
        assert_eq!(stream_hash(&events), stream_hash(&events2));
        for e in events.events() {
            seen[e.kind as usize] += 1;
        }
    }
    assert_eq!(touch, touch2);
    assert!(
        seen.iter().sum::<usize>() > 0,
        "the compared ticks carried events: {seen:?}"
    );
}

#[test]
fn restore_between_steps_delivers_the_queued_world_end_touch() {
    let mut world = World::new(WorldDef::default());
    ground(&mut world);
    let crate_body = reporting_body(
        &mut world,
        Shape::cuboid(0.5, 0.5, 0.5),
        Vec3::new(0.0, 0.49, 0.0),
    );
    world.step(DT);
    let mut events = TickEvents::new();
    events.push_world(&world, shape_entity);
    assert_eq!(events.of_kind(EventKind::BeginTouch).count(), 1);
    // Destroying a touching body queues its end touch for the next step; the snapshot keeps it.
    assert!(world.destroy_body(crate_body));
    let bytes = snapshot(&world, world.step_count()).unwrap();
    let (_, mut resumed): (u64, World) = restore(&bytes).unwrap();
    world.step(DT);
    resumed.step(DT);
    let (mut a, mut b) = (TickEvents::new(), TickEvents::new());
    a.push_world(&world, shape_entity);
    b.push_world(&resumed, shape_entity);
    a.finish();
    b.finish();
    assert_eq!(a.events(), b.events());
    assert_eq!(a.of_kind(EventKind::EndTouch).count(), 1, "{:?}", a.events());
}

// ================================================================================================
// Trigger volumes, joints, controllers
// ================================================================================================

#[test]
fn volumes_join_the_stream_with_packed_ids() {
    let mut tracker = VolumeTracker::new();
    let volume = pack_entity(EntityId {
        index: 7,
        generation: 2,
    });
    assert_eq!(
        unpack_entity(volume),
        EntityId {
            index: 7,
            generation: 2
        }
    );
    assert!(tracker.add_volume(volume, VolumeShape::box_at(Vec3::ZERO, Vec3::new(1.0, 1.0, 1.0))));
    let visitor = pack_entity(id(3));
    tracker.step(&[VolumeBody::point(visitor, Vec3::ZERO)]);
    let mut events = TickEvents::new();
    events.push_volumes(tracker.events(), unpack_entity);
    events.finish();
    let e = events.events()[0];
    assert_eq!(e.kind, EventKind::SensorBegin);
    assert_eq!(e.source, EventSource::Collide);
    assert_eq!((e.record.a, e.record.b), (unpack_entity(volume), id(3)));
    assert_eq!(e.lower(), id(3));

    tracker.step(&[VolumeBody::point(visitor, Vec3::new(5.0, 0.0, 0.0))]);
    events.begin_tick(2);
    events.push_volumes(tracker.events(), unpack_entity);
    events.finish();
    assert_eq!(events.len(), 1);
    assert_eq!(events.events()[0].kind, EventKind::SensorEnd);
}

#[test]
fn world_sensor_events_keep_the_sensor_first() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    // The visitor is created first, so its shape id is the lower one.
    let mut vdef = BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::cuboid(0.3, 0.3, 0.3)),
    );
    vdef.shape.enable_sensor_events = true;
    let visitor = world.create_body(&vdef).unwrap();
    let sensor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::sensor(Shape::cuboid(2.0, 2.0, 2.0)),
        ))
        .unwrap();
    world.step(DT);
    let mut events = TickEvents::new();
    events.push_world(&world, shape_entity);
    events.finish();
    let e = events
        .of_kind(EventKind::SensorBegin)
        .next()
        .copied()
        .expect("sensor begin");
    let s = shape_entity(world.shape_id(sensor).unwrap(), sensor, 0);
    let v = shape_entity(world.shape_id(visitor).unwrap(), visitor, 0);
    assert_eq!((e.record.a, e.record.b), (s, v));
    assert!(v < s, "the visitor's id is lower, yet `a` stays the sensor");
}
