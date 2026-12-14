// SPDX-License-Identifier: MPL-2.0
//! The disc push response on the unified tick event stream (ADR-14588): `contact::push_rams`
//! reports each ram as a hit with its pre-response closing speed and impulse, in the stream's
//! pair order, and reading the rams changes no bit of the pass.

use regia_detsim::broadphase::{BroadBody, DetBroadphase};
use regia_detsim::contact::{ContactBody, ContactConfig, push_rams, resolve_all};
use regia_phys_core::arena::EntityId;
use regia_phys_core::event::{EventKind, EventSource, TickEvents};

fn body(x: f32, z: f32, radius: f32) -> BroadBody {
    BroadBody::new([x, 0.0, z], radius, [-1.0, 1.0])
}

fn mass(kg: f32) -> ContactBody {
    ContactBody {
        max_push_m: f32::INFINITY,
        friction: 0.0,
        ..ContactBody::with_mass(kg)
    }
}

/// Three pairs listed out of slot order: (1, 4) closes at 8 m/s, (0, 3) at the 6 m/s threshold
/// (not a ram), (2, 5) at 12 m/s.
fn scene() -> (Vec<BroadBody>, Vec<[f32; 3]>) {
    let bodies = vec![
        body(0.0, 0.0, 1.0),
        body(10.0, 0.0, 1.0),
        body(20.0, 0.0, 1.0),
        body(1.5, 0.0, 1.0),
        body(10.0, 1.5, 1.0),
        body(21.5, 0.0, 1.0),
    ];
    let vel = vec![
        [3.0, 0.0, 0.0],
        [0.0, 0.0, 4.0],
        [6.0, 0.0, 0.0],
        [-3.0, 0.0, 0.0],
        [0.0, 0.0, -4.0],
        [-6.0, 0.0, 0.0],
    ];
    (bodies, vel)
}

const CFG: ContactConfig = ContactConfig {
    ram_threshold_m_s: 6.0,
    bounce_min_speed_m_s: 0.0,
};

fn bits(bodies: &[BroadBody], vel: &[[f32; 3]]) -> Vec<u32> {
    bodies
        .iter()
        .flat_map(|b| b.pos.iter().map(|v| v.to_bits()))
        .chain(vel.iter().flat_map(|v| v.iter().map(|x| x.to_bits())))
        .collect()
}

/// Slots map to entities in reverse, so the stream has to reorder and flip what the pass reports.
fn entity(slot: usize) -> EntityId {
    EntityId {
        index: 100 - slot as u32,
        generation: 0,
    }
}

#[test]
fn rams_land_on_the_stream_as_hits_in_pair_order() {
    let props = [mass(1.0); 6];
    let (mut bodies, mut vel) = scene();
    let mut rams = Vec::new();
    let mut grid = DetBroadphase::default();
    resolve_all(&mut grid, &mut bodies, &props, &mut vel, &CFG, &mut rams).expect("valid scene");
    assert_eq!(rams.len(), 2);

    // The same pass with nobody reading the rams: identical bits.
    let (mut bodies_plain, mut vel_plain) = scene();
    let mut rams_plain = Vec::new();
    let mut grid_plain = DetBroadphase::default();
    resolve_all(
        &mut grid_plain,
        &mut bodies_plain,
        &props,
        &mut vel_plain,
        &CFG,
        &mut rams_plain,
    )
    .expect("valid scene");

    let before = bits(&bodies, &vel);
    let mut events = TickEvents::new();
    events.begin_tick(1);
    push_rams(&mut events, &rams, &bodies, entity);
    events.finish();
    assert_eq!(bits(&bodies, &vel), before, "pushing rams reads only");
    assert_eq!(before, bits(&bodies_plain, &vel_plain));

    let hits: Vec<_> = events
        .events()
        .iter()
        .map(|e| (e.kind, e.source, e.record.a.index, e.record.b.index))
        .collect();
    // Pair (2, 5) is entities (98, 95) and leads; pair (1, 4) is (99, 96).
    assert_eq!(
        hits,
        vec![
            (EventKind::Hit, EventSource::Disc, 95, 98),
            (EventKind::Hit, EventSource::Disc, 96, 99),
        ]
    );
    let first = events.events()[0].record;
    assert_eq!(first.closing_speed, 12.0, "closing speed before the response");
    assert_eq!(first.normal_impulse, rams[1].impulse);
    // Slot 2 -> slot 5 is +X; the stream names slot 5 first, so its normal is -X.
    assert_eq!((first.normal.x, first.normal.z), (-1.0, 0.0));
    let second = events.events()[1].record;
    assert_eq!(second.closing_speed, 8.0);
    assert_eq!(second.normal_impulse, 4.0);
    assert_eq!((second.normal.x, second.normal.z), (0.0, -1.0));
    // The push separated both pairs: no overlap left, contact point between the two surfaces.
    assert_eq!(second.penetration, 0.0);
    let (z1, z4) = (bodies[1].pos[2], bodies[4].pos[2]);
    assert!(second.point.z > z1 && second.point.z < z4, "{second:?} {z1} {z4}");
    assert_eq!(second.point.x, 10.0);
}

#[test]
fn ram_damage_rule_stays_in_the_hook() {
    let props = [mass(1.0); 6];
    let (mut bodies, mut vel) = scene();
    let mut rams = Vec::new();
    let mut grid = DetBroadphase::default();
    resolve_all(&mut grid, &mut bodies, &props, &mut vel, &CFG, &mut rams).expect("valid scene");
    let mut events = TickEvents::new();
    push_rams(&mut events, &rams, &bodies, entity);
    // A test-side rule: each side takes `per_ns * impulse` for every ram over `floor` m/s.
    let (floor, per_ns) = (10.0_f32, 2.5_f32);
    let mut damage = Vec::new();
    events.dispatch(&mut |_tick: u64, e: &regia_phys_core::event::TickEvent| {
        if e.kind == EventKind::Hit && e.record.closing_speed > floor {
            damage.push((
                e.record.a.index,
                e.record.b.index,
                per_ns * e.record.normal_impulse,
            ));
        }
    });
    assert_eq!(damage.len(), 1);
    assert_eq!((damage[0].0, damage[0].1), (95, 98));
    assert_eq!(damage[0].2, per_ns * rams[1].impulse);
}
