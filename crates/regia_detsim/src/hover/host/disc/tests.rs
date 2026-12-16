// SPDX-License-Identifier: MPL-2.0
//! Unit tests for the `HoverFleet` ground-plane disc-parity pass (ADR-15576).

use super::*;
use crate::hover::host::{FlatFloor, FleetHull, FleetInput, HoverBody};
use crate::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
use crate::tick::tick_dt;
use regia_phys_core::event::{EventKind, EventSource, TickEvents};

fn eid(index: u32) -> EntityId {
    EntityId { index, generation: 0 }
}

fn hull_fleet(positions_and_vels: &[([f32; 3], [f32; 3])]) -> HoverFleet {
    let p = HoverParams::DEFAULT_HULL;
    let mut fleet = HoverFleet::new(vec![FleetHull::new(p, 2.0, 1.0)]);
    for &(pos, vel) in positions_and_vels {
        let mut body = HoverBody::new(pos);
        body.state.velocity = vel;
        body.state.altitude = p.ride_height;
        fleet.push(body, 0);
    }
    fleet
}

fn compat_colliders(radius_m: f32, mass_kg: f32) -> [HullDiscCollider; 1] {
    [HullDiscCollider {
        radius_m,
        mass_kg,
        role: DiscRole::Hull,
        anchor: false,
    }]
}

#[test]
fn ram_damage_formula_matches_exact_floor_arithmetic() {
    // Dynamic K = 0.25: c = 20 m/s, m = 30_000 kg -> 400 * 30_000 * 0.25 / 10_000 = 300.
    assert_eq!(ram_damage_raw(20.0, 30_000.0, 0.25, 10_000.0, u32::MAX), 300);
    // Static K = 0.375: c = 20 m/s, m = 30_000 kg -> 400 * 30_000 * 0.375 / 10_000 = 450.
    assert_eq!(ram_damage_raw(20.0, 30_000.0, 0.375, 10_000.0, u32::MAX), 450);
    // Floor truncation (never round up): 15^2 * 1234 * 0.25 / 10_000 = 6.94125 -> 6.
    assert_eq!(ram_damage_raw(15.0, 1_234.0, 0.25, 10_000.0, u32::MAX), 6);
    // Fractional value below 1 truncates to 0: 2^2 * 1000 * 0.25 / 10_000 = 0.1 -> 0.
    assert_eq!(ram_damage_raw(2.0, 1_000.0, 0.25, 10_000.0, u32::MAX), 0);
    // Cap is honored.
    assert_eq!(ram_damage_raw(20.0, 30_000.0, 0.375, 10_000.0, 200), 200);
    // Non-positive and non-finite inputs yield 0.
    for (c, m, k, d) in [
        (0.0, 1000.0, 0.25, 10_000.0),
        (-10.0, 1000.0, 0.25, 10_000.0),
        (f32::NAN, 1000.0, 0.25, 10_000.0),
        (f32::INFINITY, 1000.0, 0.25, 10_000.0),
        (10.0, 0.0, 0.25, 10_000.0),
        (10.0, f32::NAN, 0.25, 10_000.0),
        (10.0, 1000.0, 0.0, 10_000.0),
        (10.0, 1000.0, 0.25, 0.0),
    ] {
        assert_eq!(ram_damage_raw(c, m, k, d, u32::MAX), 0);
    }
    // Positive overflow saturates cleanly to max_damage.
    assert_eq!(ram_damage_raw(1.0e20, 1.0e7, 0.375, 1.0, 9999), 9999);
}

#[test]
fn ram_mass_rules_cover_all_pair_modes() {
    let mut p = RamDamageParams::compat_fixture();
    // Dynamic pair: 10 t striker hits 30 t hull at c = 20 m/s.
    // StrikerOrSelfOnStatic: A hit by B (30t -> 300), B hit by A (10t -> 100).
    assert_eq!(
        p.evaluate_pair(20.0, 10_000.0, 30_000.0, false, false),
        (30_000.0, 10_000.0, 300, 100)
    );
    // Static pair: 20 t moving A hits static B (0 kg) at c = 20 m/s with K = 0.375 -> 300.
    assert_eq!(
        p.evaluate_pair(20.0, 20_000.0, 0.0, false, true),
        (20_000.0, 20_000.0, 300, 300)
    );
    // Static A hit by moving B (20 t).
    assert_eq!(
        p.evaluate_pair(20.0, 0.0, 20_000.0, true, false),
        (20_000.0, 20_000.0, 300, 300)
    );
    // SelfMass.
    p.mass_rule = RamMassRule::SelfMass;
    assert_eq!(
        p.evaluate_pair(20.0, 10_000.0, 30_000.0, false, false),
        (10_000.0, 30_000.0, 100, 300)
    );
    // CombinedMass: 40 t -> 400.
    p.mass_rule = RamMassRule::CombinedMass;
    assert_eq!(
        p.evaluate_pair(20.0, 10_000.0, 30_000.0, false, false),
        (40_000.0, 40_000.0, 400, 400)
    );
    // MinPositiveMass: 10 t -> 100.
    p.mass_rule = RamMassRule::MinPositiveMass;
    assert_eq!(
        p.evaluate_pair(20.0, 10_000.0, 30_000.0, false, false),
        (10_000.0, 10_000.0, 100, 100)
    );
    // ReducedMass: (10000 * 30000) / 40000 = 7500 -> 400 * 7500 * 0.25 / 10000 = 75.
    p.mass_rule = RamMassRule::ReducedMass;
    assert_eq!(
        p.evaluate_pair(20.0, 10_000.0, 30_000.0, false, false),
        (7_500.0, 7_500.0, 75, 75)
    );
    // Threshold filters low closing speeds.
    p.min_closing_m_s = 10.0;
    assert_eq!(
        p.evaluate_pair(10.0, 10_000.0, 30_000.0, false, false),
        (0.0, 0.0, 0, 0)
    );
}

#[test]
fn hull_vs_hull_and_hull_vs_building_emit_exact_exchange_and_ram_damage() {
    // Hull A (30 t) rams stationary Hull B (10 t) at 20 m/s under compat preset.
    let p = HoverParams::DEFAULT_HULL;
    let mut fleet = HoverFleet::new(vec![FleetHull::new(p, 2.0, 1.0), FleetHull::new(p, 2.0, 1.0)]);
    let mut a = HoverBody::new([0.0, 0.0, 0.0]);
    a.state.velocity = [20.0, 0.0, 0.0];
    let b = HoverBody::new([4.8, 0.0, 0.0]);
    fleet.push(a, 0);
    fleet.push(b, 1);

    let colliders = [
        HullDiscCollider {
            radius_m: 2.5,
            mass_kg: 30_000.0,
            role: DiscRole::Hull,
            anchor: false,
        },
        HullDiscCollider {
            radius_m: 2.5,
            mass_kg: 10_000.0,
            role: DiscRole::Hull,
            anchor: false,
        },
    ];
    let setup = HoverDiscSetup {
        colliders: &colliders,
        ..HoverDiscSetup::compat_fixture()
    };
    let mut scratch = HoverDiscScratch::default();
    let mut out = HoverDiscOutput::default();
    let stats = fleet
        .resolve_disc_contacts_with(
            LibmBare,
            &setup,
            &mut [],
            &mut scratch,
            &mut |_, _| true,
            &mut |_, _| true,
            &mut out,
        )
        .expect("valid pass");

    assert_eq!((stats.push.pushed, stats.rams, stats.crushes), (1, 1, 0));
    assert!((fleet.body(0).state.velocity[0] - 5.0).abs() < 1e-4);
    assert!((fleet.body(1).state.velocity[0] - 15.0).abs() < 1e-4);
    assert!(fleet.body(0).state.velocity[2].abs() > 1.0, "slide applied");
    let ram = out.rams[0];
    assert!(!ram.is_static);
    assert_eq!(ram.closing_m_s, 20.0);
    // StrikerOrSelfOnStatic: A hit by 10 t -> 100; B hit by 30 t -> 300.
    assert_eq!((ram.damage_a, ram.damage_b), (100, 300));

    // Hull slamming a building: static rebound 0.25 and static K = 0.375 -> 450 damage.
    let mut fleet2 = hull_fleet(&[([8.0, 0.0, 0.0], [20.0, 0.0, 0.0])]);
    let c2 = compat_colliders(2.5, 30_000.0);
    let mut actors = [DiscActor::building(eid(901), [12.0, 0.0, 0.0], 9.0, 0)];
    let setup2 = HoverDiscSetup {
        colliders: &c2,
        ..HoverDiscSetup::compat_fixture()
    };
    out.clear();
    let stats2 = fleet2
        .resolve_disc_contacts_with(
            LibmBare,
            &setup2,
            &mut actors,
            &mut scratch,
            &mut |_, _| true,
            &mut |_, _| true,
            &mut out,
        )
        .expect("valid pass");
    assert_eq!((stats2.push.pushed, stats2.rams), (1, 1));
    assert_eq!(actors[0].body.pos[0], 12.0, "building never moves");
    assert!((fleet2.body(0).pos[0] - 0.5).abs() < 1e-4, "pushed fully clear");
    assert!(
        (fleet2.body(0).state.velocity[0] + 5.0).abs() < 1e-4,
        "static rebound 0.25"
    );
    assert!(out.rams[0].is_static);
    assert_eq!((out.rams[0].damage_a, out.rams[0].damage_b), (450, 450));
}

#[test]
fn parked_and_mobile_anchor_rules_hold() {
    let colliders = compat_colliders(2.5, 20_000.0);
    let mut scratch = HoverDiscScratch::default();
    let mut out = HoverDiscOutput::default();

    // 1. Ordinary hull hitting parked hull: parked stays put, ordinary hull rebounds with static K.
    let mut fleet = hull_fleet(&[
        ([0.0, 0.0, 0.0], [10.0, 0.0, 0.0]),
        ([4.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
    ]);
    let states = [
        HullDiscState::default(),
        HullDiscState {
            parked: true,
            ..HullDiscState::default()
        },
    ];
    let setup = HoverDiscSetup {
        colliders: &colliders,
        hull_states: &states,
        ..HoverDiscSetup::compat_fixture()
    };
    let stats = fleet
        .resolve_disc_contacts(&setup, &mut [], &mut scratch, &mut out)
        .expect("valid");
    assert_eq!(stats.push.pushed, 1);
    assert_eq!(fleet.body(1).pos[0], 4.0, "parked hull does not move");
    assert!(
        (fleet.body(0).pos[0] + 1.0).abs() < 1e-4,
        "moving hull takes full push"
    );
    assert!(out.rams[0].is_static, "parked collision uses static_k");
    // c = 10, m = 20_000, K = 0.375 -> 100 * 20000 * 0.375 / 10000 = 75.
    assert_eq!(out.rams[0].damage_a, 75);

    // 2. Mobile anchor pushing parked hull: anchor stays put, parked hull yields!
    let mut fleet = hull_fleet(&[
        ([0.0, 0.0, 0.0], [6.0, 0.0, 0.0]),
        ([4.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
    ]);
    let states = [
        HullDiscState {
            anchor: Some(true),
            ..HullDiscState::default()
        },
        HullDiscState {
            parked: true,
            ..HullDiscState::default()
        },
    ];
    let setup = HoverDiscSetup {
        colliders: &colliders,
        hull_states: &states,
        ..HoverDiscSetup::compat_fixture()
    };
    out.clear();
    let stats = fleet
        .resolve_disc_contacts(&setup, &mut [], &mut scratch, &mut out)
        .expect("valid");
    assert_eq!(stats.push.pushed, 1);
    assert_eq!(fleet.body(0).pos[0], 0.0, "mobile anchor holds its ground");
    assert!(
        (fleet.body(1).pos[0] - 5.0).abs() < 1e-4,
        "parked hull yields to anchor"
    );

    // 3. Mobile anchor hitting building: anchor yields to building.
    let mut fleet = hull_fleet(&[([8.0, 0.0, 0.0], [6.0, 0.0, 0.0])]);
    let states = [HullDiscState {
        anchor: Some(true),
        ..HullDiscState::default()
    }];
    let mut actors = [DiscActor::building(eid(900), [12.0, 0.0, 0.0], 9.0, 0)];
    let setup = HoverDiscSetup {
        colliders: &colliders,
        hull_states: &states,
        ..HoverDiscSetup::compat_fixture()
    };
    out.clear();
    fleet
        .resolve_disc_contacts(&setup, &mut actors, &mut scratch, &mut out)
        .expect("valid");
    assert_eq!(actors[0].body.pos[0], 12.0, "building never moves");
    assert!(fleet.body(0).pos[0] < 1.0, "mobile anchor yields to building");

    // 4. Two mobile anchors never collide.
    let mut fleet = hull_fleet(&[
        ([0.0, 0.0, 0.0], [5.0, 0.0, 0.0]),
        ([2.0, 0.0, 0.0], [-5.0, 0.0, 0.0]),
    ]);
    let states = [
        HullDiscState {
            anchor: Some(true),
            ..HullDiscState::default()
        },
        HullDiscState {
            anchor: Some(true),
            ..HullDiscState::default()
        },
    ];
    let setup = HoverDiscSetup {
        colliders: &colliders,
        hull_states: &states,
        ..HoverDiscSetup::compat_fixture()
    };
    out.clear();
    let stats = fleet
        .resolve_disc_contacts(&setup, &mut [], &mut scratch, &mut out)
        .expect("valid");
    assert_eq!((stats.push.overlapping, stats.push.pushed), (1, 0));
}

#[test]
fn tunnel_floors_and_airborne_pilots_obey_clearance_rules() {
    let colliders = compat_colliders(2.5, 10_000.0);
    let mut scratch = HoverDiscScratch::default();
    let mut out = HoverDiscOutput::default();

    // Tunnel floor bands: hull in tunnel at y = -30 (layer 1) does not meet surface hull at y = 0 (layer 0).
    let mut fleet = hull_fleet(&[
        ([0.0, -30.0, 0.0], [5.0, 0.0, 0.0]),
        ([1.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
    ]);
    let states = [
        HullDiscState {
            layer: 1,
            ..HullDiscState::default()
        },
        HullDiscState {
            layer: 0,
            ..HullDiscState::default()
        },
    ];
    let setup = HoverDiscSetup {
        colliders: &colliders,
        hull_states: &states,
        ..HoverDiscSetup::compat_fixture()
    };
    let stats = fleet
        .resolve_disc_contacts(&setup, &mut [], &mut scratch, &mut out)
        .expect("valid");
    assert_eq!(stats.push.pushed, 0, "separate tunnel bands do not collide");

    // Moving tunnel hull to y = -8 overlaps [-8 - 4, -8 + 6] = [-12, -2] with [0 - 4, 0 + 6] = [-4, 6].
    fleet.get_mut(0).expect("slot 0").pos[1] = -8.0;
    let stats = fleet
        .resolve_disc_contacts(&setup, &mut [], &mut scratch, &mut out)
        .expect("valid");
    assert_eq!(stats.push.pushed, 1, "overlapping tunnel bands collide");

    // Airborne pilot clears moving hull past 3.5 m, hits within 3.5 m.
    let mut fleet = hull_fleet(&[([0.0, 0.0, 0.0], [8.0, 0.0, 0.0])]);
    let setup = HoverDiscSetup {
        colliders: &colliders,
        ..HoverDiscSetup::compat_fixture()
    };
    let mut high_pilot = [DiscActor::foot(eid(50), [0.5, 4.0, 0.0], [0.0; 3], 0.35, true, 0)];
    out.clear();
    let stats = fleet
        .resolve_disc_contacts(&setup, &mut high_pilot, &mut scratch, &mut out)
        .expect("valid");
    assert_eq!(stats.push.pushed, 0, "airborne pilot 4 m above hull passes over");
    // Crush still checks crush_layer_gap_m (6 m); at 7 m it is not crushed either.
    assert_eq!(stats.crushes, 1);

    let mut very_high_pilot = [DiscActor::foot(eid(51), [0.5, 7.0, 0.0], [0.0; 3], 0.35, true, 0)];
    out.clear();
    let stats = fleet
        .resolve_disc_contacts(&setup, &mut very_high_pilot, &mut scratch, &mut out)
        .expect("valid");
    assert_eq!((stats.push.pushed, stats.crushes), (0, 0));

    // Airborne pilot against fixed wreck clears past 12 m, collides at 10 m.
    let mut empty = HoverFleet::new(vec![]);
    let mut actors_clear = [
        DiscActor::wreck(eid(60), [0.0, 0.0, 0.0], 3.0, false, 0),
        DiscActor::foot(eid(61), [1.0, 12.5, 0.0], [0.0; 3], 0.35, true, 0),
    ];
    out.clear();
    let stats = empty
        .resolve_disc_contacts(&setup, &mut actors_clear, &mut scratch, &mut out)
        .expect("valid");
    assert_eq!(
        stats.push.pushed, 0,
        "airborne pilot clears fixed wreck past 12 m"
    );

    let mut actors_hit = [
        DiscActor::wreck(eid(60), [0.0, 0.0, 0.0], 3.0, false, 0),
        DiscActor::foot(eid(61), [1.0, 10.0, 0.0], [0.0; 3], 0.35, true, 0),
    ];
    out.clear();
    let stats = empty
        .resolve_disc_contacts(&setup, &mut actors_hit, &mut scratch, &mut out)
        .expect("valid");
    assert_eq!(
        stats.push.pushed, 1,
        "airborne pilot hits fixed wreck inside 12 m"
    );

    // Pilot on foot never collides with a building's disc or a mobile anchor's disc.
    let mut fleet_anchor = hull_fleet(&[([0.0, 0.0, 0.0], [0.0; 3])]);
    let anchor_states = [HullDiscState {
        anchor: Some(true),
        ..HullDiscState::default()
    }];
    let mut foot_and_bldg = [
        DiscActor::building(eid(70), [0.0, 0.0, 0.0], 5.0, 0),
        DiscActor::foot(eid(71), [0.5, 0.0, 0.0], [1.0, 0.0, 0.0], 0.35, false, 0),
    ];
    let setup_anchor = HoverDiscSetup {
        colliders: &colliders,
        hull_states: &anchor_states,
        check_crush: false,
        ..HoverDiscSetup::compat_fixture()
    };
    out.clear();
    let stats = fleet_anchor
        .resolve_disc_contacts(&setup_anchor, &mut foot_and_bldg, &mut scratch, &mut out)
        .expect("valid");
    // Only the anchor vs building pair collides (anchor yields); foot vs anchor and foot vs building skip.
    assert_eq!(stats.push.pushed, 1);
    assert_eq!(
        foot_and_bldg[1].body.pos[0], 0.5,
        "foot untouched by anchor and building"
    );
}

#[test]
fn hull_airborne_state_syncs_automatically_from_hover_body() {
    let colliders = compat_colliders(2.5, 10_000.0);
    let mut fleet = hull_fleet(&[([0.0, 4.5, 0.0], [5.0, 0.0, 0.0])]);
    fleet.get_mut(0).expect("slot 0").state.airborne = true;
    let mut foot = [DiscActor::foot(
        eid(90),
        [0.5, 0.0, 0.0],
        [0.0; 3],
        0.35,
        false,
        0,
    )];
    let setup = HoverDiscSetup {
        colliders: &colliders,
        check_crush: false,
        ..HoverDiscSetup::compat_fixture()
    };
    let mut scratch = HoverDiscScratch::default();
    let mut out = HoverDiscOutput::default();
    let stats = fleet
        .resolve_disc_contacts(&setup, &mut foot, &mut scratch, &mut out)
        .expect("valid");
    assert_eq!(
        stats.push.pushed, 0,
        "airborne flag read from HoverBody::state.airborne lets foot pass under"
    );
}

#[test]
fn resolve_contacts_mode_dispatches_obb_and_disc_and_emits_tick_events() {
    let p = HoverParams::DEFAULT_HULL;
    let mut fleet_obb = HoverFleet::new(vec![FleetHull::new(p, 2.0, 1.0)]);
    let a = fleet_obb.push(HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &p), 0);
    let b = fleet_obb.push(HoverBody::at_rest([1.0, 0.0, 0.0], 0.0, &p), 0);
    let mut obb_contacts = Vec::new();
    let summary = fleet_obb
        .resolve_contacts_mode(FleetContactRequest::Obb {
            setup: &HullContactSetup::default(),
            contacts: &mut obb_contacts,
        })
        .expect("obb mode");
    assert!(matches!(summary, FleetContactSummary::Obb(n) if n > 0));
    assert!(fleet_obb.body(a).pos[0] < 0.0 && fleet_obb.body(b).pos[0] > 1.0);

    let mut fleet_disc = hull_fleet(&[
        ([0.0, 0.0, 0.0], [10.0, 0.0, 0.0]),
        ([3.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
    ]);
    let mut foot = [DiscActor::foot(
        eid(99),
        [0.5, 0.0, 0.0],
        [0.0; 3],
        0.35,
        false,
        0,
    )];
    let mut scratch = HoverDiscScratch::default();
    let mut out = HoverDiscOutput::default();
    let setup = HoverDiscSetup::compat_fixture();
    let req = FleetContactRequest::Disc {
        setup: &setup,
        actors: &mut foot,
        scratch: &mut scratch,
        output: &mut out,
    };
    assert_eq!(req.mode(), FleetContactMode::Disc);
    let summary = fleet_disc.resolve_contacts_mode(req).expect("disc mode");
    let FleetContactSummary::Disc(stats) = summary else {
        panic!("expected disc summary");
    };
    assert!(stats.push.pushed >= 1 && stats.crushes == 1);

    let mut events = TickEvents::new();
    events.begin_tick(1);
    out.push_to_tick_events(&mut events);
    events.finish();
    assert!(
        events
            .events()
            .iter()
            .all(|e| e.kind == EventKind::Hit && e.source == EventSource::Disc)
    );
    assert!(events.events().iter().any(|e| e.feature == DISC_FEATURE_PUSH));
    assert!(events.events().iter().any(|e| e.feature == DISC_FEATURE_CRUSH));
}

#[test]
fn validation_refuses_bad_inputs_without_mutating_state() {
    let mut fleet = hull_fleet(&[
        ([0.0, 0.0, 0.0], [5.0, 0.0, 0.0]),
        ([1.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
    ]);
    let before: Vec<_> = fleet.bodies().to_vec();
    let mut scratch = HoverDiscScratch::default();
    let mut out = HoverDiscOutput::default();

    // Bad collider radius.
    let bad_c = [HullDiscCollider {
        radius_m: 0.0,
        ..HullDiscCollider::DEFAULT
    }];
    let e = fleet
        .resolve_disc_contacts(
            &HoverDiscSetup {
                colliders: &bad_c,
                ..HoverDiscSetup::default()
            },
            &mut [],
            &mut scratch,
            &mut out,
        )
        .expect_err("bad collider");
    assert_eq!((e.code(), e.field()), ("bad_disc_collider", "radius_m"));

    // State length mismatch.
    let one_state = [HullDiscState::default()];
    let e = fleet
        .resolve_disc_contacts(
            &HoverDiscSetup {
                hull_states: &one_state,
                ..HoverDiscSetup::default()
            },
            &mut [],
            &mut scratch,
            &mut out,
        )
        .expect_err("length mismatch");
    assert_eq!(e.code(), "disc_state_length_mismatch");

    // Duplicate entity id between hull and actor.
    let mut dup_actor = [DiscActor::building(eid(1), [1.0, 0.0, 0.0], 2.0, 0)];
    let e = fleet
        .resolve_disc_contacts(&HoverDiscSetup::default(), &mut dup_actor, &mut scratch, &mut out)
        .expect_err("duplicate id");
    assert_eq!(e.code(), "duplicate_disc_id");

    // Bad actor mass.
    let mut bad_actor = [DiscActor::new(
        DiscBody::new(eid(99), [0.0; 3], [0.0; 3], 1.0),
        -1.0,
    )];
    let e = fleet
        .resolve_disc_contacts(&HoverDiscSetup::default(), &mut bad_actor, &mut scratch, &mut out)
        .expect_err("bad actor");
    assert_eq!((e.code(), e.field()), ("bad_disc_actor", "mass_kg"));

    // Bad ram divisor.
    let e = fleet
        .resolve_disc_contacts(
            &HoverDiscSetup {
                ram: Some(RamDamageParams {
                    divisor: 0.0,
                    ..RamDamageParams::default()
                }),
                ..HoverDiscSetup::default()
            },
            &mut [],
            &mut scratch,
            &mut out,
        )
        .expect_err("bad ram");
    assert_eq!((e.code(), e.field()), ("bad_ram_params", "divisor"));

    // Bad disc params.
    let e = fleet
        .resolve_disc_contacts(
            &HoverDiscSetup {
                disc: DiscPushParams {
                    push_share: 1.5,
                    ..DiscPushParams::default()
                },
                ..HoverDiscSetup::default()
            },
            &mut [],
            &mut scratch,
            &mut out,
        )
        .expect_err("bad disc");
    assert_eq!((e.code(), e.field()), ("bad_disc_params", "push_share"));

    assert_eq!(fleet.bodies(), &before[..], "nothing changed on error");
    assert!(out.contacts.is_empty() && out.rams.is_empty() && out.crushes.is_empty());
}

#[test]
fn step_and_disc_mode_is_deterministic_across_runs() {
    let run = || {
        let p = HoverParams::DEFAULT_HULL;
        let mut fleet = HoverFleet::new(vec![FleetHull::new(p, 2.0, 1.0)]);
        let a = fleet.push(
            HoverBody::at_rest([-20.0, 0.0, 0.0], core::f32::consts::FRAC_PI_2, &p),
            0,
        );
        let b = fleet.push(HoverBody::at_rest([0.0, 0.0, -20.0], 0.0, &p), 0);
        let inputs = [
            FleetInput::new(a, [1.0, 0.0, 0.0]),
            FleetInput::new(b, [1.0, 0.0, 0.0]),
        ];
        let colliders = compat_colliders(2.5, 25_000.0);
        let setup = HoverDiscSetup {
            colliders: &colliders,
            ..HoverDiscSetup::compat_fixture()
        };
        let mut scratch = HoverDiscScratch::default();
        let mut out = HoverDiscOutput::default();
        let mut total_rams = 0_u32;
        for _ in 0..300 {
            fleet.step_all(
                &inputs,
                &FlatFloor(0.0),
                &WorldPhysics::EARTH,
                &HoverLimits::DEFAULT,
                &ClimbTuning::AIR_TIME,
                tick_dt(),
            );
            out.clear();
            let stats = fleet
                .resolve_disc_contacts_with(
                    LibmBare,
                    &setup,
                    &mut [],
                    &mut scratch,
                    &mut |_, _| true,
                    &mut |_, _| true,
                    &mut out,
                )
                .expect("valid");
            total_rams += stats.rams;
        }
        assert!(total_rams > 0, "crossing hulls collide and emit ram damage");
        fleet
            .bodies()
            .iter()
            .flat_map(|h| h.pos.into_iter().chain(h.state.velocity).map(f32::to_bits))
            .collect::<Vec<u32>>()
    };
    assert_eq!(run(), run());
}

#[test]
fn ram_damage_params_hash_covers_every_field() {
    let base = RamDamageParams::compat_fixture();
    let default = RamDamageParams::default();
    assert_ne!(base.state_hash(), default.state_hash());
    type RamEdit = (&'static str, fn(&mut RamDamageParams));
    let edits: [RamEdit; 7] = [
        ("dynamic_k", |p| p.dynamic_k += 0.1),
        ("static_k", |p| p.static_k += 0.1),
        ("divisor", |p| p.divisor += 1.0),
        ("min_closing_m_s", |p| p.min_closing_m_s += 1.0),
        ("max_damage", |p| p.max_damage = 500),
        ("mass_rule", |p| p.mass_rule = RamMassRule::SelfMass),
        ("include_foot", |p| p.include_foot = true),
    ];
    for (name, edit) in edits {
        let mut p = base;
        edit(&mut p);
        assert_ne!(p.state_hash(), base.state_hash(), "{name}");
    }
    assert_ne!(
        FleetContactMode::Obb.state_hash(),
        FleetContactMode::Disc.state_hash()
    );
    assert_ne!(
        DiscPassOrder::ByEntityId.state_hash(),
        DiscPassOrder::FleetThenActors.state_hash()
    );
}
