// SPDX-License-Identifier: MPL-2.0
//! C3 `hover_step_bit_identical`: the hover step's exact-equality and replay properties on the
//! partner hull ([`compat_fixture`]) and the partner climb ([`compat_climb`](crate::hover_vector)).
//! Only bit and exact-equality asserts are here: replays give the same bits, `velocity[1]`
//! mirrors `vertical_vel`, a jump and a hop set exact speeds, a coast ends at exactly 0, a hop
//! under the jump floor and the plain arc agree bit for bit. How the hull feels is the partner's
//! to test.
//!
//! A failure is a Regia bug: the hover step lost a property the partner's lockstep relies on.
//! Re-baselining is a product decision under ADR-14832 and needs a version bump.

use regia_detsim::ballistic::step_debris;
use regia_detsim::float::det_min;
use regia_detsim::hover::{
    HoverParams, HoverState, apply_hull_hop, apply_jump, hop_launch_speed, step_tuned,
};
use regia_detsim::math;
use regia_detsim::tick::tick_dt;

use crate::hover_vector::{compat_climb, compat_fixture, compat_step};

const DT: f32 = tick_dt();

fn step_world(params: &HoverParams, state: &mut HoverState, input: &[f32; 3], floor: f32, g: f32, air: f32) {
    step_tuned(params, state, input, floor, DT, g, air, &compat_climb());
}

fn forward_speed(state: &HoverState) -> f32 {
    state.velocity[0] * math::sin(state.yaw) + state.velocity[2] * math::cos(state.yaw)
}

/// A smooth synthetic crest: flat for 2 s, up 19 m over 7 s, down again over 5 s.
fn crest_ground_at(t: f32) -> f32 {
    if t < 2.0 {
        0.0
    } else if t < 9.0 {
        19.0 * (1.0 - math::cos((t - 2.0) / 7.0 * core::f32::consts::PI)) * 0.5
    } else {
        19.0 - 16.5 * det_min((t - 9.0) / 5.0, 1.0)
    }
}

#[test]
fn hover_state_default_is_idle() {
    let state = HoverState::default();
    assert_eq!(state.velocity, [0.0; 3]);
    assert!(!state.airborne);
    assert_eq!(state.altitude, 0.0);
}

#[test]
fn a_linear_coast_ends_exactly_stopped() {
    let params = HoverParams {
        accel_drag_high: 0.0,
        coast_drag: 4.0,
        ..compat_fixture()
    };
    let mut state = HoverState {
        velocity: [0.0, 0.0, 10.0],
        ..HoverState::default()
    };
    let ticks = ((2.5 / DT).ceil() as usize) + 10;
    for _ in 1..=ticks {
        compat_step(&params, &mut state, &[0.0, 0.0, 0.0], 0.0, DT);
    }
    assert_eq!(forward_speed(&state), 0.0, "coast ends fully stopped");
}

#[test]
fn hover_step_bit_identical() {
    let params = compat_fixture();
    let scripted_input = |tick: usize| -> [f32; 3] {
        let a = ((tick * 7) % 13) as f32 / 13.0 * 2.0 - 1.0;
        let b = ((tick * 5) % 11) as f32 / 11.0 * 2.0 - 1.0;
        let c = ((tick * 3) % 7) as f32 / 7.0 * 2.0 - 1.0;
        [a, b, c]
    };
    let run = || {
        let mut state = HoverState {
            velocity: [1.0, 0.0, -2.0],
            yaw: 0.4,
            ..HoverState::default()
        };
        for tick in 0..500 {
            if tick == 100 {
                apply_jump(&mut state, &params);
            }
            compat_step(&params, &mut state, &scripted_input(tick), 12.5, DT);
        }
        state
    };
    let a = run();
    let b = run();
    for i in 0..3 {
        assert_eq!(a.velocity[i].to_bits(), b.velocity[i].to_bits());
    }
    assert_eq!(a.vertical_vel.to_bits(), b.vertical_vel.to_bits());
    assert_eq!(a.yaw.to_bits(), b.yaw.to_bits());
    assert_eq!(a.yaw_rate.to_bits(), b.yaw_rate.to_bits());
    assert_eq!(a.altitude.to_bits(), b.altitude.to_bits());
    assert_eq!(a.airborne, b.airborne);
}

#[test]
fn velocity_y_mirrors_vertical_vel() {
    let params = compat_fixture();
    let mut state = HoverState::default();
    for _ in 0..10 {
        compat_step(&params, &mut state, &[0.5, 0.0, 0.0], 0.0, DT);
        assert_eq!(state.velocity[1].to_bits(), state.vertical_vel.to_bits());
    }
}

#[test]
fn a_jump_sets_the_jump_speed_once() {
    let params = compat_fixture();
    let mut state = HoverState {
        altitude: 1.0,
        ..HoverState::default()
    };
    apply_jump(&mut state, &params);
    assert!(state.airborne);
    assert_eq!(state.vertical_vel, params.jump_speed);
    apply_jump(&mut state, &params);
    assert_eq!(
        state.vertical_vel, params.jump_speed,
        "a second jump in the air is a no-op"
    );
}

#[test]
fn free_fall_uses_map_gravity_and_a_hop_matches_the_plain_arc() {
    let params = compat_fixture();
    for g in [1.315, 3.71, 9.81] {
        let mut falling = HoverState {
            airborne: true,
            altitude: 20.0,
            vertical_vel: -2.0,
            ..HoverState::default()
        };
        let expected = step_debris([0.0, -2.0, 0.0], g, 0.3, DT);
        step_world(&params, &mut falling, &[0.0; 3], 0.0, g, 0.3);
        assert_eq!(falling.vertical_vel, expected[1], "free fall uses map g");
    }
    let mut hop = HoverState {
        altitude: 1.0,
        ..HoverState::default()
    };
    apply_hull_hop(&mut hop, hop_launch_speed(9.81, 0.99, DT));
    let mut old = hop;
    old.jump_active = false;
    for _ in 0..150 {
        step_world(&params, &mut hop, &[0.0; 3], 0.0, 9.81, 0.99);
        step_world(&params, &mut old, &[0.0; 3], 0.0, 9.81, 0.99);
        assert_eq!(hop.altitude.to_bits(), old.altitude.to_bits());
        assert_eq!(hop.vertical_vel.to_bits(), old.vertical_vel.to_bits());
        assert_eq!(hop.airborne, old.airborne);
    }
    assert!(!hop.jump_active, "landing clears the jump arc");
}

#[test]
fn hull_hop_is_one_pulse_per_press_with_a_cooldown() {
    let mut state = HoverState::default();
    let launch = hop_launch_speed(1.315, 0.0, DT);
    assert!(apply_hull_hop(&mut state, launch));
    let v = state.vertical_vel;
    assert!(!apply_hull_hop(&mut state, launch), "no second pulse in the air");
    assert_eq!(state.vertical_vel, v);
    state.airborne = false;
    assert!(!apply_hull_hop(&mut state, launch), "cooldown refuses a re-press");
    state.hop_cooldown = 0.0;
    assert!(apply_hull_hop(&mut state, launch));
}

#[test]
fn auto_level_and_roll_replay_bit_identical() {
    let run = || {
        let params = compat_fixture();
        let mut st = HoverState {
            altitude: params.ride_height,
            ..HoverState::default()
        };
        let mut h = 0u32;
        for i in 0..900u32 {
            st.level_off = (i / 120) % 2 == 1;
            st.pitch = 0.9 * math::sin(i as f32 * 0.01);
            if i % 200 == 10 {
                apply_hull_hop(&mut st, 7.7);
            }
            let input = [
                1.0,
                if (i / 45).is_multiple_of(2) { 1.0 } else { -0.5 },
                math::sin(i as f32 * 0.03),
            ];
            compat_step(&params, &mut st, &input, 0.0, DT);
            for v in [
                st.roll,
                st.roll_rate,
                st.velocity[0],
                st.velocity[2],
                st.vertical_vel,
                st.yaw,
                st.coast_drop_left,
            ] {
                h = h.rotate_left(7) ^ v.to_bits();
            }
        }
        h
    };
    assert_eq!(run(), run());
}

#[test]
fn the_cushion_attitude_replays_bit_identical() {
    let run = || {
        let params = compat_fixture();
        let mut st = HoverState {
            altitude: params.ride_height,
            ..HoverState::default()
        };
        let mut h = 0u32;
        for i in 0..900u32 {
            let t = i as f32 * DT;
            st.ground_pitch = 0.3 * math::sin(t * 0.7);
            st.ground_roll = 0.2 * math::cos(t * 1.1);
            st.level_off = (i / 150) % 2 == 1;
            if i % 240 == 30 {
                apply_hull_hop(&mut st, 7.7);
            }
            compat_step(
                &params,
                &mut st,
                &[1.0, math::sin(t), 0.3],
                crest_ground_at(det_min(t, 13.0)),
                DT,
            );
            for v in [
                st.cushion_pitch,
                st.cushion_pitch_rate,
                st.roll,
                st.altitude,
                st.vertical_vel,
            ] {
                h = h.rotate_left(7) ^ v.to_bits();
            }
        }
        h
    };
    assert_eq!(run(), run());
}

#[test]
fn classic_and_modern_yaw_replay_exactly() {
    let params = compat_fixture();
    let run = |modern: bool| {
        let mut st = HoverState {
            altitude: params.ride_height,
            yaw_modern: modern,
            ..HoverState::default()
        };
        let mut rates = Vec::new();
        for i in 0..240u32 {
            let steer = if (i / 80).is_multiple_of(2) { 1.0 } else { 0.0 };
            compat_step(&params, &mut st, &[1.0, 0.0, steer], 0.0, DT);
            rates.push(st.yaw_rate.to_bits());
        }
        rates
    };
    assert_eq!(run(false), run(false));
    assert_eq!(run(true), run(true));
}
