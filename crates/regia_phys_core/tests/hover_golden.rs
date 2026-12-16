// SPDX-License-Identifier: MPL-2.0
//! Strict/Fast scalar state trace over layered floors, creases and moving ground.

#[path = "support/rng.rs"]
mod rng;
#[path = "support/hover_scene.rs"]
mod scene;

use regia_phys_core::hash::Mix;
use regia_phys_core::hover::{HoverClass, HoverInput, HoverParams, HoverRules, HoverState, step_hover};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::{Mode, StateHash};

fn run(mode: Mode, flip_at: Option<u32>, throw: bool) -> u64 {
    let _fp = mode.enter_step();
    let grid = scene::terrain();
    let surfaces = scene::surfaces();
    let ground = LayeredGround::new(&grid, Some(&surfaces), Default::default());
    let mut g = scene::Moving {
        inner: &ground,
        offset: 0.0,
        rise: 0.0,
        wave: [0.125, -0.0625],
    };
    let mut states: Vec<_> = (0..8)
        .map(|i| {
            let mut s = HoverState::new(HoverClass {
                accel_jump: 4.0,
                pitch_thrust: 0.0625,
                roll_strafe: 0.0625,
                roll_steer: 0.0625,
                ..HoverClass::default()
            });
            s.pose.position = Vec3::new(-12.0 + i as f32 * 2.0, 5.0, -10.0 + i as f32);
            s
        })
        .collect();
    let p = HoverParams {
        mode,
        ground_lookahead: 0.25,
        air_drag: 0.03125,
        wave_push: 0.125,
        throw_rise: if throw {
            0.25
        } else {
            HoverParams::default().throw_rise
        },
        ..HoverParams::default()
    };
    let mut rng = rng::Rng::new(0x686f_7665_725f_676f);
    let mut mix = Mix::new_raw(u64::from_le_bytes(*b"RGHOV001"));
    let mut thrown = false;
    for tick in 0..12_000u32 {
        let old = g.offset;
        let phase = (tick % 240) as f32;
        g.offset = if phase < 120.0 {
            phase / 120.0
        } else {
            (240.0 - phase) / 120.0
        };
        g.rise = (g.offset - old) / p.dt();
        for (i, state) in states.iter_mut().enumerate() {
            let input = HoverInput {
                throttle: if tick % 600 < 400 { 1.0 } else { -0.5 },
                strafe: if (tick + i as u32) % 300 < 150 { 0.5 } else { -0.5 },
                turn: (rng.f32() - 0.5) * 0.25,
                manual: true,
                jump: (tick + i as u32) % 307 < 15,
                aim: (rng.f32() - 0.5) * 0.25,
                ..HoverInput::default()
            };
            let out =
                step_hover(state, &input, &g, &p, HoverRules::AxisSpringLaw).expect("valid golden step");
            assert!(!out.non_finite, "finite corpus must not recover");
            if flip_at == Some(tick) && i == 0 {
                state.velocity.x = f32::from_bits(state.velocity.x.to_bits() ^ 1);
            }
            thrown |= state.thrown;
            state.hash_into(&mut mix);
            mix.f32(out.hit.fall);
            mix.f32(out.hit.terrain);
        }
    }
    if throw {
        assert!(thrown, "throw corpus must activate moving-floor throw");
    }
    mix.finish()
}

#[test]
fn hover_axis_spring_golden() {
    let strict = run(Mode::Strict, None, false);
    let fast = run(Mode::Fast, None, false);
    println!("PLATFORM LEGS: hover_axis_spring_golden 0x{strict:016x}");
    assert_eq!(strict, fast, "Strict and Fast diverged");
    assert_eq!(
        strict, 0xeda7_49ac_b1f7_a20b,
        "hover trace moved: 0x{strict:016x}"
    );
}

#[test]
fn hover_axis_spring_trace_detects_a_state_bit_flip() {
    assert_ne!(
        run(Mode::Strict, None, false),
        run(Mode::Strict, Some(1800), false)
    );
}

#[test]
fn hover_floor_throw_golden() {
    let strict = run(Mode::Strict, None, true);
    let fast = run(Mode::Fast, None, true);
    println!("PLATFORM LEGS: hover_floor_throw_golden 0x{strict:016x}");
    assert_eq!(strict, fast, "Strict and Fast throw traces diverged");
    assert_eq!(
        strict, 0x021c_85ab_db58_c713,
        "throw trace moved: 0x{strict:016x}"
    );
}
