// SPDX-License-Identifier: MPL-2.0
//! Penetration and ricochet rules (ADR-10747).

use super::super::{ArmoredOutput, HitBox, HitPlane, HitSphere, ImpactReason, NoHits, ProjectilePool, step};
use super::*;
use crate::math;
use crate::tick::tick_dt;

/// A straight shot: no gravity, no drag, a point.
const SHOT: ProjectileParams = ProjectileParams {
    gravity_scale: 0.0,
    drag_per_m: 0.0,
    ..ProjectileParams::DEFAULT
};

/// Defeats 2 cm of reference plate at 300 m/s; glances off at 20 degrees or less.
const RULES: PenetrationParams = PenetrationParams {
    penetration_m: 0.02,
    ref_speed_m_s: 300.0,
    ricochet_angle_deg: 20.0,
    ricochet_restitution: 0.5,
    ricochet_friction: 0.1,
    max_ricochets: 2,
};

struct Flight {
    state: ProjectileState,
    events: Vec<ContactEvent>,
    impact: Option<Impact>,
}

fn fly(
    params: &ProjectileParams,
    rules: &PenetrationParams,
    hits: &mut impl ArmoredHits,
    pos: [f32; 3],
    vel: [f32; 3],
    ticks: u32,
) -> Flight {
    let mut state = ProjectileState::launch(pos, vel, None);
    let mut events = Vec::new();
    let mut impact = None;
    for _ in 0..ticks {
        let out = step_armored(
            params,
            rules,
            &WorldPhysics::EARTH,
            [0.0; 3],
            &mut state,
            tick_dt(),
            &mut *hits,
        );
        events.extend(out.event);
        if out.impact.is_some() {
            impact = out.impact;
            break;
        }
    }
    Flight {
        state,
        events,
        impact,
    }
}

fn bits3(v: [f32; 3]) -> [u32; 3] {
    v.map(f32::to_bits)
}

/// Every bit of a flight, for the two-run comparison.
fn flight_bits(f: &Flight) -> Vec<u32> {
    let mut out = Vec::new();
    out.extend(bits3(f.state.pos));
    out.extend(bits3(f.state.vel));
    out.push(f.state.travelled_m.to_bits());
    out.push(f.state.age_ticks);
    out.push(u32::from(f.state.bounces));
    for e in &f.events {
        out.push(e.kind as u32);
        out.extend(bits3(e.point));
        out.extend(bits3(e.exit));
        out.extend(bits3(e.velocity_out));
        out.push(e.speed_in.to_bits());
        out.push(e.speed_out.to_bits());
        out.push(e.age_ticks);
    }
    if let Some(i) = &f.impact {
        out.extend(bits3(i.point));
        out.push(i.speed.to_bits());
        out.push(i.age_ticks);
    }
    out
}

/// A 1 cm steel sheet at x = 10 and a solid backstop at x = 30.
fn sheet_scene() -> ArmoredScan {
    let mut scan = ArmoredScan::default();
    scan.shapes.boxes.push(HitBox {
        min: [10.0, -5.0, -5.0],
        max: [10.01, 5.0, 5.0],
    });
    scan.box_armor.push(Some(Armor::plate(0.01)));
    scan.shapes.boxes.push(HitBox {
        min: [30.0, -5.0, -5.0],
        max: [31.0, 5.0, 5.0],
    });
    scan.box_armor.push(None);
    scan
}

/// A solid ramp through the origin rising 10 degrees toward +X.
fn slant_scene() -> (ArmoredScan, [f32; 3]) {
    let a = 10.0_f32.to_radians();
    let normal = [-math::sin(a), math::cos(a), 0.0];
    let mut scan = ArmoredScan::default();
    scan.shapes.planes.push(HitPlane { normal, offset: 0.0 });
    (scan, normal)
}

#[test]
fn projectile_penetrates_a_thin_sheet_and_ricochets_off_a_slant() {
    // Shot 1: 300 m/s square into the sheet. The v0.6 form stops it there.
    let plain = {
        let mut state = ProjectileState::launch([0.0, 0.0, 0.0], [300.0, 0.0, 0.0], None);
        let mut hits = sheet_scene().shapes;
        let mut end = None;
        for _ in 0..60 {
            end = step(
                &SHOT,
                &WorldPhysics::EARTH,
                [0.0; 3],
                &mut state,
                tick_dt(),
                &mut hits,
            );
            if end.is_some() {
                break;
            }
        }
        end.expect("the plain step ends at the sheet")
    };
    assert!((plain.point[0] - 10.0).abs() < 1e-4, "{plain:?}");

    let run = || fly(&SHOT, &RULES, &mut sheet_scene(), [0.0; 3], [300.0, 0.0, 0.0], 60);
    let first = run();
    assert_eq!(first.events.len(), 1, "{:?}", first.events);
    let pierce = first.events[0];
    assert_eq!(pierce.kind, ContactKind::Penetration);
    assert_eq!(pierce.target, HitTarget::World);
    assert!((pierce.point[0] - 10.0).abs() < 1e-4, "{pierce:?}");
    // Lambert-Jonas with p = 2: v_bl^2 = 300^2 * 0.01 / 0.02, v_r = sqrt(300^2 - v_bl^2).
    let expected = math::sqrt(300.0_f32 * 300.0 - 300.0 * 300.0 * 0.5);
    assert!((pierce.speed_out - expected).abs() < 1e-2, "{pierce:?}");
    assert!((pierce.exit[0] - 10.01).abs() < 1e-4, "{pierce:?}");
    // Its direction is unchanged.
    assert_eq!(pierce.velocity_out[1], 0.0);
    assert_eq!(pierce.velocity_out[2], 0.0);
    let end = first.impact.expect("it ends at the backstop");
    assert_eq!(end.reason, ImpactReason::Hit);
    assert!((end.point[0] - 30.0).abs() < 1e-3, "{end:?}");
    assert!((end.speed - expected).abs() < 1e-2);
    assert_eq!(
        flight_bits(&first),
        flight_bits(&run()),
        "shot 1 is bit-identical"
    );

    // Shot 2: 200 m/s level into the 10-degree ramp: a 10-degree graze is at or below 20.
    let run = || {
        let (mut scan, _) = slant_scene();
        fly(&SHOT, &RULES, &mut scan, [-50.0, 5.0, 0.0], [200.0, 0.0, 0.0], 60)
    };
    let second = run();
    assert!(second.impact.is_none(), "{:?}", second.impact);
    assert_eq!(second.events.len(), 1, "{:?}", second.events);
    let glance = second.events[0];
    assert_eq!(glance.kind, ContactKind::Ricochet);
    assert_eq!(second.state.bounces, 1);
    // The exit direction: v' = (v - n vn)(1 - f) - n vn e with vn = -200 sin a, which for a level
    // shot is (180 cos^2 a - 100 sin^2 a, 280 sin a cos a, 0).
    let a = 10.0_f64.to_radians();
    let (s, c) = (math::sin_f64(a), math::cos_f64(a));
    let want = [180.0 * c * c - 100.0 * s * s, 280.0 * s * c, 0.0];
    for (got, want) in glance.velocity_out.iter().zip(want) {
        assert!((f64::from(*got) - want).abs() < 1e-3, "{glance:?} vs {want:?}");
    }
    // It leaves at atan(e tan a / (1 - f)) from the surface: about 5.6 degrees, not the 10 it came in at.
    let (_, n) = slant_scene();
    let v = glance.velocity_out;
    let speed = math::sqrt(v[0] * v[0] + v[1] * v[1]);
    let leave = math::asin_f64(f64::from((v[0] * n[0] + v[1] * n[1]) / speed));
    let want_leave = math::atan_f64(0.5 * math::tan_f64(a) / 0.9);
    assert!((leave - want_leave).abs() < 1e-5, "{leave} vs {want_leave}");
    assert_eq!(
        flight_bits(&second),
        flight_bits(&run()),
        "shot 2 is bit-identical"
    );
}

#[test]
fn a_slanted_plate_defeats_the_shot_a_square_one_does_not() {
    let plate = Armor::plate(0.012);
    // Square: a 12 mm box plate at x = 10.
    let mut scan = ArmoredScan::default();
    scan.shapes.boxes.push(HitBox {
        min: [10.0, -5.0, -5.0],
        max: [10.012, 5.0, 5.0],
    });
    scan.box_armor.push(Some(plate));
    let square = fly(&SHOT, &RULES, &mut scan, [0.0; 3], [300.0, 0.0, 0.0], 60);
    assert_eq!(square.events.len(), 1, "{:?}", square.events);
    assert_eq!(square.events[0].kind, ContactKind::Penetration);
    // 60 degrees from the normal (a plane through (10, 0, 0) as the plate's face): twice the
    // line-of-sight thickness, past the ballistic limit, and a 30-degree graze is above the ricochet
    // angle, so the ADR-8509 contact ends it.
    let sixty = 60.0_f32.to_radians();
    let normal = [-math::cos(sixty), math::sin(sixty), 0.0];
    let mut scan = ArmoredScan::default();
    scan.shapes.planes.push(HitPlane {
        normal,
        offset: normal[0] * 10.0,
    });
    scan.plane_armor.push(Some(plate));
    let slanted = fly(&SHOT, &RULES, &mut scan, [0.0; 3], [300.0, 0.0, 0.0], 60);
    assert!(slanted.events.is_empty(), "{:?}", slanted.events);
    let end = slanted.impact.expect("stopped");
    assert_eq!(end.reason, ImpactReason::Hit);
    assert!((end.point[0] - 10.0).abs() < 1e-3);
    // The limits behind both answers.
    assert!(RULES.ballistic_limit(&plate, 1.0) < 300.0);
    assert!(RULES.ballistic_limit(&plate, 0.5) > 300.0);
    assert_eq!(RULES.ballistic_limit(&Armor::SOLID, 1.0), f32::INFINITY);
    assert_eq!(
        PenetrationParams::NONE.ballistic_limit(&plate, 1.0),
        f32::INFINITY
    );
}

#[test]
fn the_exit_point_clears_the_back_face_by_the_radius() {
    let params = ProjectileParams {
        radius_m: 0.05,
        ..SHOT
    };
    let mut scan = sheet_scene();
    let f = fly(&params, &RULES, &mut scan, [0.0; 3], [300.0, 0.0, 0.0], 60);
    let e = f.events[0];
    assert!((e.point[0] - 9.95).abs() < 1e-4, "{e:?}");
    assert!((e.exit[0] - 10.06).abs() < 1e-4, "{e:?}");
    assert_eq!(f.impact.map(|i| i.reason), Some(ImpactReason::Hit));
}

#[test]
fn no_rules_answer_the_plain_step_bit_for_bit() {
    // A bouncing, dragging, gravity shot through a box, a sphere and the ground.
    let params = ProjectileParams {
        radius_m: 0.1,
        restitution: 0.6,
        friction: 0.2,
        max_bounces: 4,
        stop_speed_m_s: 0.5,
        drag_per_m: 0.004,
        ..ProjectileParams::DEFAULT
    };
    let mut plain = LinearScanHits::default();
    plain.planes.push(HitPlane::ground(0.0));
    plain.boxes.push(HitBox {
        min: [12.0, 0.0, -1.0],
        max: [13.0, 3.0, 1.0],
    });
    plain.spheres.push(HitSphere {
        center: [6.0, 2.0, 0.0],
        radius_m: 0.5,
        body: 7,
    });
    let mut armored = ArmoredScan {
        shapes: plain.clone(),
        plane_armor: vec![Some(Armor::plate(0.01))],
        box_armor: vec![Some(Armor::plate(0.01))],
        sphere_armor: vec![None],
    };
    let mut a = ProjectileState::launch([0.0, 1.0, 0.0], [25.0, 6.0, 0.3], None);
    let mut b = a;
    for _ in 0..600 {
        let ia = step(
            &params,
            &WorldPhysics::EARTH,
            [0.0; 3],
            &mut a,
            tick_dt(),
            &mut plain,
        );
        let ib = step_armored(
            &params,
            &PenetrationParams::NONE,
            &WorldPhysics::EARTH,
            [0.0; 3],
            &mut b,
            tick_dt(),
            &mut armored,
        );
        assert_eq!(ib.event, None);
        assert_eq!(ia, ib.impact);
        assert_eq!(bits3(a.pos), bits3(b.pos));
        assert_eq!(bits3(a.vel), bits3(b.vel));
        assert_eq!(a.travelled_m.to_bits(), b.travelled_m.to_bits());
        if ia.is_some() {
            break;
        }
    }
    assert!(a.bounces > 0, "the shot bounced at least once: {a:?}");
}

#[test]
fn a_dead_surface_or_a_spent_ricochet_cap_gives_the_plain_contact() {
    let (mut scan, _) = slant_scene();
    scan.plane_armor.push(Some(Armor {
        ricochet: false,
        ..Armor::SOLID
    }));
    let f = fly(&SHOT, &RULES, &mut scan, [-50.0, 5.0, 0.0], [200.0, 0.0, 0.0], 60);
    assert!(f.events.is_empty());
    assert_eq!(f.impact.map(|i| i.reason), Some(ImpactReason::Hit));

    let (mut scan, _) = slant_scene();
    let mut state = ProjectileState::launch([-50.0, 5.0, 0.0], [200.0, 0.0, 0.0], None);
    state.bounces = RULES.max_ricochets;
    let mut ended = None;
    for _ in 0..60 {
        let out = step_armored(
            &SHOT,
            &RULES,
            &WorldPhysics::EARTH,
            [0.0; 3],
            &mut state,
            tick_dt(),
            &mut scan,
        );
        assert_eq!(out.event, None);
        if out.impact.is_some() {
            ended = out.impact;
            break;
        }
    }
    assert_eq!(ended.map(|i| i.reason), Some(ImpactReason::Hit));
}

#[test]
fn armor_from_a_closure_and_solid_geometry() {
    // The host looks the armor up by where the hit is: thin above y = 0, solid below.
    let mut ground = LinearScanHits::default();
    ground.planes.push(HitPlane {
        normal: [-1.0, 0.0, 0.0],
        offset: -10.0,
    });
    let mut hits = ArmorFn {
        hits: ground.clone(),
        armor: |hit: &Hit| (hit.point[1] > 0.0).then_some(Armor::plate(0.005)),
    };
    let above = fly(&SHOT, &RULES, &mut hits, [0.0, 1.0, 0.0], [300.0, 0.0, 0.0], 3);
    assert_eq!(
        above.events.first().map(|e| e.kind),
        Some(ContactKind::Penetration)
    );
    let below = fly(&SHOT, &RULES, &mut hits, [0.0, -1.0, 0.0], [300.0, 0.0, 0.0], 60);
    assert!(below.events.is_empty());
    let mut solid = Solid(ground);
    let f = fly(&SHOT, &RULES, &mut solid, [0.0, 1.0, 0.0], [300.0, 0.0, 0.0], 60);
    assert!(f.events.is_empty());
    let mut none = Solid(NoHits);
    let f = fly(&SHOT, &RULES, &mut none, [0.0; 3], [300.0, 0.0, 0.0], 10);
    assert!(f.events.is_empty() && f.impact.is_none());
}

#[test]
fn the_pool_reports_events_in_slot_order() {
    let mut pool = ProjectilePool::new(4);
    // Slot 1 grazes the ramp, slot 2 pierces a sheet, slot 3 runs without rules.
    let a = 10.0_f32.to_radians();
    let mut scan = ArmoredScan::default();
    scan.shapes.planes.push(HitPlane {
        normal: [-math::sin(a), math::cos(a), 0.0],
        offset: 0.0,
    });
    scan.plane_armor.push(None);
    scan.shapes.boxes.push(HitBox {
        min: [10.0, 100.0, -5.0],
        max: [10.01, 110.0, 5.0],
    });
    scan.box_armor.push(Some(Armor::plate(0.01)));
    let s1 = pool.spawn(
        SHOT,
        ProjectileState::launch([-50.0, 5.0, 0.0], [200.0, 0.0, 0.0], None),
    );
    let s2 = pool.spawn(
        SHOT,
        ProjectileState::launch([0.0, 105.0, 0.0], [300.0, 0.0, 0.0], None),
    );
    let s3 = pool.spawn(
        SHOT,
        ProjectileState::launch([0.0, 105.0, 1.0], [300.0, 0.0, 0.0], None),
    );
    assert_eq!((s1, s2, s3), (Some(1), Some(2), Some(3)));
    let mut out = ArmoredOutput::with_capacity(4);
    let mut all = Vec::new();
    for _ in 0..60 {
        out.clear();
        pool.step_all_armored(
            &WorldPhysics::EARTH,
            [0.0; 3],
            tick_dt(),
            &mut scan,
            |slot, _| (slot != 3).then_some(RULES),
            &mut out,
        );
        all.extend(out.events.iter().map(|e| (e.slot, e.kind)));
    }
    assert!(all.contains(&(1, ContactKind::Ricochet)), "{all:?}");
    assert!(all.contains(&(2, ContactKind::Penetration)), "{all:?}");
    assert!(all.iter().all(|&(slot, _)| slot != 3), "{all:?}");
    assert!(pool.get(3).is_none(), "slot 3 stopped at the sheet");
}

#[test]
fn validate_names_the_bad_field_with_its_code() {
    assert!(PenetrationParams::NONE.validate().is_ok());
    assert!(RULES.validate().is_ok());
    for (bad, field, code) in [
        (
            PenetrationParams {
                penetration_m: f32::NAN,
                ..RULES
            },
            "penetration_m",
            "not_finite",
        ),
        (
            PenetrationParams {
                ref_speed_m_s: 0.0,
                ..RULES
            },
            "ref_speed_m_s",
            "out_of_range",
        ),
        (
            PenetrationParams {
                ricochet_angle_deg: 90.0,
                ..RULES
            },
            "ricochet_angle_deg",
            "out_of_range",
        ),
        (
            PenetrationParams {
                ricochet_friction: -0.1,
                ..RULES
            },
            "ricochet_friction",
            "negative",
        ),
    ] {
        let e = bad.validate().expect_err("refused");
        assert_eq!((e.field, e.kind.code()), (field, code));
    }
    assert!(Armor::SOLID.validate().is_ok());
    assert!(Armor::plate(0.01).validate().is_ok());
    let e = Armor::plate(0.0).validate().expect_err("zero thickness");
    assert_eq!((e.field, e.kind.code()), ("thickness_m", "out_of_range"));
    let e = Armor {
        resistance: f32::INFINITY,
        ..Armor::SOLID
    }
    .validate()
    .expect_err("infinite resistance");
    assert_eq!((e.field, e.kind.code()), ("resistance", "not_finite"));
}
