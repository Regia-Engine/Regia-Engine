// SPDX-License-Identifier: MPL-2.0
//! Hover hull contact (ADR-10747).

use super::super::{FlatFloor, FleetInput};
use super::*;
use crate::float::det_max;
use crate::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
use crate::tick::tick_dt;

const TICKS: u32 = 600;

/// Two default hulls 30 m from the origin, one heading +X, one heading +Z, both at full throttle:
/// they meet at the crossing.
fn crossing() -> (HoverFleet, [FleetInput; 2]) {
    let p = HoverParams::DEFAULT_HULL;
    let mut fleet = HoverFleet::new(vec![FleetHull::new(p, 2.0, 1.0)]);
    let a = fleet.push(
        HoverBody::at_rest([-30.0, 0.0, 0.0], core::f32::consts::FRAC_PI_2, &p),
        0,
    );
    let b = fleet.push(HoverBody::at_rest([0.0, 0.0, -30.0], 0.0, &p), 0);
    (
        fleet,
        [
            FleetInput::new(a, [1.0, 0.0, 0.0]),
            FleetInput::new(b, [1.0, 0.0, 0.0]),
        ],
    )
}

fn step(fleet: &mut HoverFleet, inputs: &[FleetInput]) {
    let report = fleet.step_all(
        inputs,
        &FlatFloor(0.0),
        &WorldPhysics::EARTH,
        &HoverLimits::DEFAULT,
        &ClimbTuning::AIR_TIME,
        tick_dt(),
    );
    assert_eq!(report.recovered, 0);
}

/// Run the crossing with the contact pass; answer every hull's position bits per tick, the
/// contacts and the deepest overlap left after a tick's pass.
fn run_with_contacts() -> (Vec<[u32; 3]>, Vec<HullContact>, f32) {
    let (mut fleet, inputs) = crossing();
    let setup = HullContactSetup::default();
    let mut contacts = Vec::with_capacity(64);
    let mut all = Vec::new();
    let mut trace = Vec::new();
    let mut deepest_left = 0.0_f32;
    for _ in 0..TICKS {
        step(&mut fleet, &inputs);
        contacts.clear();
        fleet
            .resolve_contacts(&setup, &mut contacts)
            .expect("valid setup");
        all.extend_from_slice(&contacts);
        deepest_left = det_max(deepest_left, fleet.hull_overlap(&[], 0, 1));
        for body in fleet.bodies() {
            trace.push(body.pos.map(f32::to_bits));
        }
    }
    (trace, all, deepest_left)
}

#[test]
fn hoverfleet_hulls_collide() {
    // The control: without the contact pass the hulls drive through each other.
    let (mut fleet, inputs) = crossing();
    let mut deepest = 0.0_f32;
    for _ in 0..TICKS {
        step(&mut fleet, &inputs);
        deepest = det_max(deepest, fleet.hull_overlap(&[], 0, 1));
    }
    assert!(deepest > 1.0, "the crossing overlaps without contacts: {deepest}");

    let (trace, contacts, deepest_left) = run_with_contacts();
    assert!(!contacts.is_empty(), "a contact is reported");
    let first = contacts[0];
    assert_eq!(first.hull, 0);
    assert_eq!(first.other, HullContactOther::Hull(1));
    assert!(first.impulse > 0.0 && first.closing_m_s > 0.0, "{first:?}");
    // The pass keeps them apart: what is left after a tick is a fraction of the uncorrected overlap.
    assert!(deepest_left < 0.5, "{deepest_left}");
    let (trace2, contacts2, _) = run_with_contacts();
    assert_eq!(trace, trace2, "positions match a second run bit for bit");
    assert_eq!(contacts.len(), contacts2.len());
    for (a, b) in contacts.iter().zip(&contacts2) {
        assert_eq!(a.impulse.to_bits(), b.impulse.to_bits());
        assert_eq!(a.point.map(f32::to_bits), b.point.map(f32::to_bits));
    }
}

#[test]
fn a_hull_stops_at_a_wall_and_a_hopping_hull_clears_a_low_one() {
    let p = HoverParams::DEFAULT_HULL;
    let mut fleet = HoverFleet::new(vec![FleetHull::new(p, 2.0, 1.0)]);
    let a = fleet.push(HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &p), 0);
    let wall = StaticBox {
        center: [0.0, 20.0],
        yaw: 0.0,
        half_length_m: 0.5,
        half_width_m: 10.0,
        y_min: -1.0,
        y_max: 5.0,
    };
    let obstacles = [wall];
    let setup = HullContactSetup {
        obstacles: &obstacles,
        ..HullContactSetup::default()
    };
    let inputs = [FleetInput::new(a, [1.0, 0.0, 0.0])];
    let mut contacts = Vec::new();
    let mut hit_wall = false;
    for _ in 0..TICKS {
        step(&mut fleet, &inputs);
        contacts.clear();
        fleet.resolve_contacts(&setup, &mut contacts).expect("valid");
        hit_wall |= contacts.iter().any(|c| c.other == HullContactOther::Obstacle(0));
    }
    assert!(hit_wall);
    // The wall's face is at z = 19.5 and the hull is 2 m long: it ends up short of it.
    assert!(fleet.body(a).pos[2] < 19.5 - 2.0 + 0.5, "{:?}", fleet.body(a).pos);

    // Two hulls in the same spot but 5 m apart in height never touch.
    let mut fleet = HoverFleet::new(vec![FleetHull::new(p, 2.0, 1.0)]);
    fleet.push(HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &p), 0);
    fleet.push(HoverBody::at_rest([0.0, 5.0, 0.0], 0.0, &p), 0);
    let mut contacts = Vec::new();
    let n = fleet
        .resolve_contacts(&HullContactSetup::default(), &mut contacts)
        .expect("valid");
    assert_eq!(n, 0);
}

#[test]
fn a_heavy_hull_moves_less_than_a_light_one() {
    let p = HoverParams::DEFAULT_HULL;
    let mut fleet = HoverFleet::new(vec![FleetHull::new(p, 2.0, 1.0), FleetHull::new(p, 2.0, 1.0)]);
    let light = fleet.push(HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &p), 0);
    let heavy = fleet.push(HoverBody::at_rest([1.5, 0.0, 0.0], 0.0, &p), 1);
    let colliders = [
        HullCollider::DEFAULT,
        HullCollider {
            mass_kg: 9000.0,
            ..HullCollider::DEFAULT
        },
    ];
    let setup = HullContactSetup {
        colliders: &colliders,
        ..HullContactSetup::default()
    };
    let mut contacts = Vec::new();
    fleet.resolve_contacts(&setup, &mut contacts).expect("valid");
    let moved_light = -fleet.body(light).pos[0];
    let moved_heavy = fleet.body(heavy).pos[0] - 1.5;
    assert!(moved_light > 0.0 && moved_heavy > 0.0);
    assert!(moved_light > 8.0 * moved_heavy, "{moved_light} vs {moved_heavy}");
}

#[test]
fn a_bad_config_or_collider_is_refused_with_its_code() {
    let (mut fleet, _) = crossing();
    let before: Vec<_> = fleet.bodies().to_vec();
    let mut contacts = Vec::new();
    let bad = HullContactSetup {
        config: HullContactConfig {
            iterations: 9,
            ..HullContactConfig::DEFAULT
        },
        ..HullContactSetup::default()
    };
    let e = fleet.resolve_contacts(&bad, &mut contacts).expect_err("refused");
    assert_eq!((e.code(), e.field()), ("bad_config", "iterations"));
    let colliders = [HullCollider {
        mass_kg: f32::NAN,
        ..HullCollider::DEFAULT
    }];
    let bad = HullContactSetup {
        colliders: &colliders,
        ..HullContactSetup::default()
    };
    let e = fleet.resolve_contacts(&bad, &mut contacts).expect_err("refused");
    assert_eq!((e.code(), e.field()), ("bad_collider", "mass_kg"));
    assert_eq!(fleet.bodies(), &before[..]);
    assert!(contacts.is_empty());
}

/// The lightest mass a collider may have still has a finite inverse: two such hulls at rest push
/// apart to finite places. Anything lighter is refused before a body moves.
#[test]
fn a_mass_without_a_finite_inverse_is_refused() {
    let resolve = |mass_kg: f32| {
        let (mut fleet, _) = crossing();
        let hull = HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &HoverParams::DEFAULT_HULL);
        fleet.bodies_mut()[0] = hull;
        fleet.bodies_mut()[1] = HoverBody {
            pos: [0.5, 0.0, 0.0],
            ..hull
        };
        let colliders = [HullCollider {
            mass_kg,
            ..HullCollider::DEFAULT
        }];
        let setup = HullContactSetup {
            colliders: &colliders,
            ..HullContactSetup::default()
        };
        let result = fleet.resolve_contacts(&setup, &mut Vec::new());
        assert!(
            fleet
                .bodies()
                .iter()
                .all(|b| b.pos.iter().all(|v| v.is_finite()) && b.state.yaw_rate.is_finite()),
            "mass {mass_kg}: {:?}",
            fleet.bodies()
        );
        result
    };
    for mass in [1.0e-6, 1.0, 1.0e7] {
        assert!(resolve(mass).expect("valid") > 0, "mass {mass}");
    }
    for mass in [1.0e-40, 1.0e-38, 9.0e-7] {
        let err = resolve(mass).expect_err("refused");
        assert_eq!((err.code(), err.field()), ("bad_collider", "mass_kg"));
    }
}
