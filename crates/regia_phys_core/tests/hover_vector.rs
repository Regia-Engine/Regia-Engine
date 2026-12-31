// SPDX-License-Identifier: MPL-2.0
//! The vector-thrust hover law: rest, acceleration limits, braking, lift, attitude, saved state and
//! refusals.

use regia_phys_core::Mode;
use regia_phys_core::hash::StateHash;
use regia_phys_core::hover::{
    HoverClass, HoverClassRange, HoverError, HoverInput, HoverRules, VectorHoverParams, VectorHoverState,
    step_hover,
};
use regia_phys_core::linalg::{Quaternion, Vec3};
use regia_phys_core::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample};
use regia_phys_core::state::{DetState, restore, snapshot};

#[path = "support/hover_ground.rs"]
mod ground;
use ground::{Flat, Rolling};

const LAW: HoverRules = HoverRules::VectorThrustLaw;

/// A plane rising along X by `slope`, or no floor at all.
struct Slope(Option<f32>);
impl FloorQuery for Slope {
    fn floor_under(&self, xz: [f32; 2], _y: f32) -> Option<FloorSample> {
        self.0.map(|slope| FloorSample {
            y: xz[0] * slope,
            normal: regia_phys_core::geom::height::normal([slope, 0.0]),
            kind: FloorKind::Terrain,
            layer: 0,
            hit_id: FloorHitId::Terrain,
            rule: FloorRule::RawGrid,
        })
    }
    fn raw_ground(&self, xz: [f32; 2]) -> Option<FloorSample> {
        self.floor_under(xz, 0.0)
    }
    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }
    fn rest_floor(&self, xz: [f32; 2], y: f32, _c: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }
    fn ceiling_over(&self, _xz: [f32; 2], _y: f32) -> Option<f32> {
        None
    }
    fn layer_of_point(&self, _p: [f32; 3]) -> u32 {
        0
    }
}
impl regia_phys_core::hover::HoverGround for Slope {}

fn craft(y: f32) -> VectorHoverState {
    VectorHoverState::new(VectorHoverState::neutral_class(), Vec3::new(0.0, y, 0.0))
}

fn run(
    s: &mut VectorHoverState,
    input: HoverInput,
    g: &impl regia_phys_core::hover::HoverGround,
    ticks: u32,
) {
    let p = VectorHoverParams::default();
    for _ in 0..ticks {
        step_hover(s, &input, g, &p, LAW).expect("valid step");
    }
}

fn saved<S: DetState>(state: &S) -> Vec<u8> {
    snapshot(state, 0).expect("the value saves")
}

fn loaded<S: DetState>(bytes: &[u8]) -> S {
    restore(bytes).expect("the value loads").1
}

fn drive(throttle: f32, strafe: f32, turn: f32) -> HoverInput {
    HoverInput {
        throttle,
        strafe,
        turn,
        ..HoverInput::default()
    }
}

#[test]
fn a_body_at_rest_clearance_stays_and_a_dropped_body_settles_there() {
    let mut s = craft(1.0);
    run(&mut s, HoverInput::default(), &Flat, 60);
    assert!((s.position.y - 1.0).abs() < 1e-4, "{:?}", s.position);
    assert!(s.velocity.length() < 1e-4);

    let mut s = craft(3.0);
    run(&mut s, HoverInput::default(), &Flat, 400);
    assert!((s.position.y - 1.0).abs() < 1e-2, "{:?}", s.position);

    let mut s = craft(1.0);
    s.powered = false;
    run(&mut s, drive(1.0, 0.0, 1.0), &Flat, 400);
    assert!((s.position.y - 0.5).abs() < 1e-2, "{:?}", s.position);
    assert_eq!(
        (s.velocity.z, s.rates.y),
        (0.0, 0.0),
        "unpowered input is ignored"
    );
}

#[test]
fn a_diagonal_command_shares_one_acceleration_limit() {
    let mut straight = craft(1.0);
    let mut diagonal = craft(1.0);
    run(&mut straight, drive(1.0, 0.0, 0.0), &Flat, 10);
    run(&mut diagonal, drive(1.0, 1.0, 0.0), &Flat, 10);
    let gained = 4.0 * 10.0 / 60.0;
    assert!(
        (straight.velocity.z - gained).abs() < 1e-3,
        "{:?}",
        straight.velocity
    );
    let across = Vec3::new(diagonal.velocity.x, 0.0, diagonal.velocity.z).length();
    assert!((across - gained).abs() < 1e-3, "{:?}", diagonal.velocity);
    assert!(diagonal.velocity.x > 0.1);

    run(&mut straight, drive(1.0, 0.0, 0.0), &Flat, 600);
    assert!(
        (straight.velocity.z - 8.0).abs() < 1e-3,
        "{:?}",
        straight.velocity
    );
}

#[test]
fn braking_uses_the_brake_limit_and_coasting_its_share() {
    let slowed = |input: HoverInput| {
        let mut s = craft(1.0);
        s.velocity = Vec3::new(0.0, 0.0, 6.0);
        run(&mut s, input, &Flat, 6);
        6.0 - s.velocity.z
    };
    assert!((slowed(drive(-1.0, 0.0, 0.0)) - 8.0 * 0.1).abs() < 1e-3);
    assert!((slowed(HoverInput::default()) - 8.0 * 0.5 * 0.1).abs() < 1e-3);
}

#[test]
fn drag_lowers_the_top_speed_of_the_whole_vector() {
    let p = VectorHoverParams::default();
    let mut s = VectorHoverState::new(
        HoverClass {
            accel_drag_full: 2.0,
            ..VectorHoverState::neutral_class()
        },
        Vec3::new(0.0, 500.0, 0.0),
    );
    s.velocity = Vec3::new(8.0, 0.0, 0.0);
    step_hover(&mut s, &HoverInput::default(), &Slope(None), &p, LAW).expect("step");
    let coast = 8.0 * p.coast_share * p.air_share / 60.0;
    assert!(
        (8.0 - s.velocity.x - coast - 2.0 / 60.0).abs() < 1e-3,
        "{:?}",
        s.velocity
    );
}

#[test]
fn the_hull_turns_right_and_follows_the_floor_normal() {
    let mut s = craft(1.0);
    run(&mut s, drive(0.0, 0.0, 1.0), &Flat, 30);
    assert!((s.rates.y - 1.0).abs() < 1e-5);
    assert!(s.rotation.rotate(Vec3::Z).x > 0.1, "positive turn faces right");
    run(&mut s, HoverInput::default(), &Flat, 60);
    assert_eq!(s.rates.y, 0.0);

    let ground = Slope(Some(0.25));
    let mut s = craft(1.0);
    run(&mut s, HoverInput::default(), &ground, 240);
    let normal = Vec3::new(-0.25, 1.0, 0.0).normalize();
    assert!(
        s.rotation.rotate(Vec3::Y).dot(normal) > 0.9999,
        "{:?}",
        s.rotation
    );

    // A capsized hull rights itself in the air.
    let mut s = craft(1.0);
    s.position.y = 500.0;
    s.rotation = Quaternion::new(Vec3::X, 0.0);
    run(&mut s, HoverInput::default(), &Slope(None), 600);
    assert!(s.rotation.rotate(Vec3::Y).y > 0.999, "{:?}", s.rotation);
}

#[test]
fn a_held_jump_climbs_at_any_height_and_a_hard_landing_reports_its_speed() {
    let mut s = craft(1.0);
    s.position.y = 50.0;
    s.class.accel_jump = 15.0;
    let jump = HoverInput {
        jump: true,
        ..HoverInput::default()
    };
    run(&mut s, jump, &Flat, 60);
    assert!((s.velocity.y - 5.0).abs() < 1e-2, "{:?}", s.velocity);

    let mut s = craft(1.0);
    s.velocity.y = -60.0;
    let out = step_hover(
        &mut s,
        &HoverInput::default(),
        &Flat,
        &VectorHoverParams::default(),
        LAW,
    )
    .expect("step");
    assert!(out.hit.terrain > 50.0, "{out:?}");
    assert_eq!(s.position.y, 0.25);
    assert_eq!(s.velocity.y, 0.0);
}

#[test]
fn strict_and_fast_agree_and_a_restored_state_continues() {
    let strict = VectorHoverParams::default();
    let fast = VectorHoverParams {
        mode: Mode::Fast,
        ..strict
    };
    let ground = Rolling::default();
    let mut a = craft(1.0);
    let mut b = a;
    for i in 0..400u32 {
        let input = drive(
            1.0,
            ((i % 90) as f32 - 45.0) / 45.0,
            ((i % 70) as f32 - 35.0) / 35.0,
        );
        step_hover(&mut a, &input, &ground, &strict, LAW).expect("strict");
        step_hover(&mut b, &input, &ground, &fast, LAW).expect("fast");
        assert_eq!(saved(&a), saved(&b), "tick {i}");
        b = loaded(&saved(&b));
        assert_eq!(a.state_hash(), b.state_hash());
    }
    assert!(a.position.is_finite() && a.position.y > 0.2);
    let odd = VectorHoverParams {
        substeps: 3,
        class_range: HoverClassRange::AnyFinite,
        ..fast
    };
    assert_eq!(loaded::<VectorHoverParams>(&saved(&odd)), odd);
    assert_eq!(loaded::<HoverRules>(&saved(&LAW)), LAW);
}

#[test]
fn bad_settings_and_the_wrong_law_are_refused_without_a_change() {
    let good = VectorHoverParams::default();
    let start = craft(1.0);
    for bad in [
        VectorHoverParams { substeps: 0, ..good },
        VectorHoverParams { substeps: 9, ..good },
        VectorHoverParams { tick_hz: 0.0, ..good },
        VectorHoverParams {
            gravity: f32::NAN,
            ..good
        },
        VectorHoverParams {
            authority_zero: 1.0,
            ..good
        },
        VectorHoverParams {
            idle_clearance: 0.0,
            ..good
        },
    ] {
        let mut s = start;
        assert_eq!(
            step_hover(&mut s, &HoverInput::default(), &Flat, &bad, LAW),
            Err(HoverError::BadParams)
        );
        assert_eq!(s, start);
    }
    let mut s = start;
    let wrong = step_hover(
        &mut s,
        &HoverInput::default(),
        &Flat,
        &good,
        HoverRules::AxisSpringLaw,
    );
    assert_eq!(wrong, Err(HoverError::LawMismatch));
    s.class.accel_thrust = -1.0;
    assert_eq!(
        step_hover(&mut s, &HoverInput::default(), &Flat, &good, LAW),
        Err(HoverError::BadParams)
    );
    let any = VectorHoverParams {
        class_range: HoverClassRange::AnyFinite,
        ..good
    };
    assert!(step_hover(&mut s, &HoverInput::default(), &Flat, &any, LAW).is_ok());
}

#[test]
fn poisoned_motion_is_cleared_and_reported() {
    let p = VectorHoverParams::default();
    let mut s = craft(1.0);
    s.velocity.x = f32::NAN;
    s.rates.y = f32::INFINITY;
    let out = step_hover(&mut s, &HoverInput::default(), &Flat, &p, LAW).expect("step");
    assert!(out.non_finite && s.velocity.is_finite() && s.rates.is_finite());

    let mut s = craft(f32::NAN);
    let out = step_hover(&mut s, &HoverInput::default(), &Flat, &p, LAW).expect("step");
    assert!(out.non_finite && s.position.y.is_nan());

    let mut s = craft(1.0);
    s.velocity.z = f32::MAX;
    let out = step_hover(&mut s, &HoverInput::default(), &Flat, &p, LAW).expect("step");
    assert!(s.position.is_finite() && s.velocity.is_finite(), "{out:?}");
}
