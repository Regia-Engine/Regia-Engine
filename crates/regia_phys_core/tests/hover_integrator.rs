// SPDX-License-Identifier: MPL-2.0
//! Saved hover motion, neutral parameters and the controller step contracts.

use regia_phys_core::hover::{
    HoverClass, HoverGround, HoverInput, HoverParams, HoverRules, HoverState, axis_speed, coast_friction,
    ground_spring, jet_accel, quad_drag, step_hover,
};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{Mode, StateHash};

#[path = "support/hover_ground.rs"]
mod ground;

#[test]
fn hover_primitives_keep_direction_and_stop_at_zero() {
    let class = HoverClass::default();
    let p = HoverParams::default();
    assert_eq!(quad_drag(2.0, 4.0, &class).to_bits(), 1.0f32.to_bits());
    assert_eq!(quad_drag(-2.0, 4.0, &class).to_bits(), (-1.0f32).to_bits());
    assert_eq!(quad_drag(2.0, 0.0, &class).to_bits(), 0.0f32.to_bits());
    assert_eq!(coast_friction(&class, 0.0, 1.0, 2.0, &p), 2.0);
    assert_eq!(coast_friction(&class, 100.0, 1.0, 2.0, &p), 0.0);
    let axis = regia_phys_core::hover::AxisStep {
        speed: -0.01,
        wanted: 0.0,
        limits: [4.0, 4.0],
        friction: 2.0,
        shed: 8.0,
        control: 1.0,
        strafe: false,
        drive: 1.0,
    };
    assert_eq!(axis_speed(axis, &class, &p).to_bits(), 0.0f32.to_bits());
    assert_eq!(jet_accel(&class, class.altitude, &p), 0.0);
    assert_eq!(
        ground_spring(class.altitude, 0.0, class.altitude, 4.0, 1.0, 10.0),
        10.0
    );
}

#[test]
fn hover_rest_freeze_and_jump_are_saved_state() {
    let g = ground::Flat;
    let p = HoverParams::default();
    let mut state = HoverState::new(HoverClass::default());
    state.pose.position.y = state.params.altitude;
    let before = state;
    for _ in 0..120 {
        step_hover(
            &mut state,
            &HoverInput::default(),
            &g,
            &p,
            HoverRules::AxisSpringLaw,
        )
        .expect("valid test data");
    }
    assert_eq!(state.pose, before.pose);
    assert_eq!(state.velocity, Vec3::ZERO);
    let input = HoverInput {
        throttle: 1.0,
        frozen: true,
        ..HoverInput::default()
    };
    step_hover(&mut state, &input, &g, &p, HoverRules::AxisSpringLaw).expect("valid test data");
    assert_eq!(state.velocity.x, 0.0);
    assert_eq!(state.velocity.z, 0.0);
    state.params.accel_jump = 4.0;
    let jump = HoverInput {
        jump: true,
        ..HoverInput::default()
    };
    step_hover(&mut state, &jump, &g, &p, HoverRules::AxisSpringLaw).expect("valid test data");
    assert!(state.airborne && state.jumping && !state.jump_armed);
    assert!(state.velocity.y > 0.0);
    let bytes = snapshot(&state, 121).expect("valid test data");
    let (_, back): (u64, HoverState) = restore(&bytes).expect("valid test data");
    assert_eq!(state, back);
    assert_eq!(state.state_hash(), back.state_hash());
}

#[test]
fn hover_mode_and_snapshot_continuation_match_every_tick() {
    let g = ground::Rolling::default();
    let strict = HoverParams::default();
    let fast = HoverParams {
        mode: Mode::Fast,
        ..strict
    };
    let mut a = HoverState::new(HoverClass::default());
    a.pose.position = Vec3::new(0.0, 2.0, 0.0);
    let mut b = a;
    for tick in 0..12_000u32 {
        let input = HoverInput {
            throttle: if tick % 300 < 200 { 0.75 } else { -0.25 },
            strafe: if tick % 400 < 200 { 0.5 } else { -0.5 },
            turn: 0.125,
            jump: tick.is_multiple_of(170),
            manual: true,
            ..HoverInput::default()
        };
        step_hover(&mut a, &input, &g, &strict, HoverRules::AxisSpringLaw).expect("valid test data");
        step_hover(&mut b, &input, &g, &fast, HoverRules::AxisSpringLaw).expect("valid test data");
        assert_eq!(
            snapshot(&a, tick.into()).expect("valid test data"),
            snapshot(&b, tick.into()).expect("valid test data")
        );
        if tick.is_multiple_of(257) {
            let (_, back): (u64, HoverState) =
                restore(&snapshot(&b, tick.into()).expect("valid test data")).expect("valid test data");
            b = back;
        }
    }
}

#[test]
fn hover_wrong_law_and_bad_position_leave_state_unchanged() {
    let g = ground::Flat;
    let mut s = HoverState::new(HoverClass::default());
    let p = HoverParams::default();
    let old = snapshot(&s, 0).expect("valid test data");
    let error = step_hover(&mut s, &HoverInput::default(), &g, &p, HoverRules::DetsimLaw)
        .expect_err("mismatched hover law must be refused");
    assert_eq!(error.code(), "hover_law_mismatch");
    assert_eq!(snapshot(&s, 0).expect("valid test data"), old);
    s.pose.position.x = f32::NAN;
    let poisoned = snapshot(&s, 0).expect("valid test data");
    let out = step_hover(&mut s, &HoverInput::default(), &g, &p, HoverRules::AxisSpringLaw)
        .expect("valid test data");
    assert!(out.non_finite);
    assert_eq!(snapshot(&s, 0).expect("valid test data"), poisoned);
    assert!(g.hover_sample(Vec3::ZERO).is_some());
}

#[test]
fn hover_poisoned_velocity_and_attitude_report_recovery() {
    let mut s = HoverState::default();
    s.pose.position.y = 1.0;
    s.velocity = Vec3::new(f32::INFINITY, 0.0, f32::NAN);
    s.yaw_rate = f32::NAN;
    s.pitch_rate = f32::INFINITY;
    s.roll = f32::NAN;
    let out = step_hover(
        &mut s,
        &HoverInput::default(),
        &ground::Flat,
        &HoverParams::default(),
        HoverRules::AxisSpringLaw,
    )
    .expect("recoverable motion");
    assert!(out.non_finite);
    assert!(s.velocity.to_array().iter().all(|v| v.is_finite()));
    assert!(
        [s.yaw_rate, s.pitch, s.roll, s.pitch_rate, s.roll_rate]
            .iter()
            .all(|v| v.is_finite())
    );
}

#[test]
fn hover_parameter_roundtrip_and_refusal_are_explicit() {
    let p = HoverParams::default();
    let (_, back): (u64, HoverParams) =
        restore(&snapshot(&p, 0).expect("settings snapshot")).expect("settings restore");
    assert_eq!(p, back);
    assert_eq!(p.state_hash(), back.state_hash());
    for bad in [
        HoverParams { tick_hz: 0.0, ..p },
        HoverParams {
            tick_hz: f32::NAN,
            ..p
        },
        HoverParams {
            min_strafe_limit: 0.0,
            ..p
        },
        HoverParams {
            craft_max_speed: 0.0,
            ..p
        },
    ] {
        let mut s = HoverState::default();
        let before = snapshot(&s, 0).expect("state");
        let error = step_hover(
            &mut s,
            &HoverInput::default(),
            &ground::Flat,
            &bad,
            HoverRules::AxisSpringLaw,
        )
        .expect_err("invalid settings refused");
        assert_eq!(error.code(), "hover_bad_params");
        assert_eq!(snapshot(&s, 0).expect("state"), before);
    }
}

#[test]
fn hover_effective_class_does_not_rewrite_saved_class_block() {
    let base = HoverClass::default();
    let effective = HoverClass {
        accel_thrust: 16.0,
        veloc_forward: 16.0,
        ..base
    };
    let p = HoverParams {
        class_override: Some(effective),
        ..HoverParams::default()
    };
    let mut state = HoverState::new(base);
    state.pose.position.y = base.altitude;
    let input = HoverInput {
        throttle: 1.0,
        ..HoverInput::default()
    };
    for _ in 0..60 {
        step_hover(&mut state, &input, &ground::Flat, &p, HoverRules::AxisSpringLaw).expect("valid override");
    }
    assert_eq!(state.params, base);
    assert!(state.velocity.z > 4.0);
    let (_, restored): (u64, HoverParams) =
        restore(&snapshot(&p, 0).expect("settings")).expect("settings restore");
    assert_eq!(restored, p);
}

#[test]
fn hover_uses_the_selected_floor_rule_instead_of_raw_terrain() {
    use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
    use regia_phys_core::geom::tris::LayeredGroundParams;
    use regia_phys_core::query::floor::{
        FloorHitId, FloorKind, FloorRule, FloorSample, FloorUnderHook, FloorUnderRule,
    };
    use regia_phys_core::query::layered::LayeredGround;
    fn support(_xz: [f32; 2], _y: f32, _candidates: &[FloorSample]) -> Option<FloorSample> {
        Some(FloorSample {
            y: 4.0,
            normal: [0.0, 1.0, 0.0],
            kind: FloorKind::Support,
            layer: 0,
            hit_id: FloorHitId::Support(7),
            rule: FloorRule::CustomHook,
        })
    }
    fn void(_xz: [f32; 2], _y: f32, _candidates: &[FloorSample]) -> Option<FloorSample> {
        None
    }
    let grid =
        HeightGrid::new(GridFrame::default(), HeightInterp::Bilinear, 2, 2, vec![0.0; 4]).expect("grid");
    let world = LayeredGround::terrain_only(&grid, LayeredGroundParams::default())
        .with_floor_rule(FloorUnderRule::REGIA.with_hook(FloorUnderHook(support)));
    let at = Vec3::new(0.0, 5.0, 0.0);
    assert_eq!(world.hover_sample(at).expect("support").height, 4.0);
    assert_eq!(
        world
            .hover_after_motion(at, at)
            .expect("support after motion")
            .height,
        4.0
    );
    let mut state = HoverState::default();
    state.pose.position = at;
    for _ in 0..60 {
        step_hover(
            &mut state,
            &HoverInput::default(),
            &world,
            &HoverParams::default(),
            HoverRules::AxisSpringLaw,
        )
        .expect("supported hover");
    }
    assert_eq!(state.pose.position.y.to_bits(), 5.0f32.to_bits());
    let empty = world.with_floor_rule(FloorUnderRule::REGIA.with_hook(FloorUnderHook(void)));
    assert!(empty.hover_sample(at).is_none());
    assert!(empty.hover_after_motion(at, at).is_none());
    state.pose.position.y = 1.0;
    for _ in 0..60 {
        step_hover(
            &mut state,
            &HoverInput::default(),
            &empty,
            &HoverParams::default(),
            HoverRules::AxisSpringLaw,
        )
        .expect("free fall");
    }
    assert!(
        state.pose.position.y < 0.0,
        "missing floor must not snap to raw terrain"
    );
}
