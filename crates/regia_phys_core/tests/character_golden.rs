// SPDX-License-Identifier: MPL-2.0
//! Strict/Fast scenario hashes over flat, sloped and layered floors with snapshot resumes.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::character::StepTick;
use regia_phys_core::character::walker::{
    BoundaryRule, IntegrationRule, Posture, SizeRule, SlopeRule, VelocityRule, WalkerInput, WalkerParams,
    WalkerState, step,
};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::Mix;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::query::floor::FloorQuery;
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{DetMath, Mode, PinnedLibm, StateHash};
use rng::Rng;

fn scenario(mode: Mode, kind: u32) -> u64 {
    let mut samples = Vec::new();
    for z in 0..17 {
        for x in 0..17 {
            samples.push(if kind == 0 {
                0.0
            } else {
                (x as f32 - 8.0) * 0.125 + (z as f32 - 8.0) * 0.0625
            });
        }
    }
    let frame = GridFrame {
        origin: [-16.0, -16.0],
        spacing: 2.0,
        mirror_x: false,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    let terrain =
        HeightGrid::new(frame, HeightInterp::Bilinear, 17, 17, samples).expect("valid test fixture");
    let triangles = if kind == 2 {
        vec![
            [[-8.0, 3.0, -8.0], [-8.0, 3.0, 8.0], [8.0, 3.0, 8.0]],
            [[-8.0, 3.0, -8.0], [8.0, 3.0, 8.0], [8.0, 3.0, -8.0]],
        ]
    } else {
        Vec::new()
    };
    let gp = LayeredGroundParams::default();
    let surfaces = StaticTriSet::build(&triangles, &[], &[], gp).expect("valid test fixture");
    let ground = LayeredGround::new(&terrain, Some(&surfaces), gp).with_mode(mode);
    let mut rng = Rng::new(0x4348_4152_474f + u64::from(kind));
    let mut mix = Mix::new_raw(u64::from_le_bytes(*b"CHARGOLD") + u64::from(kind));
    for integration in [
        IntegrationRule::KickDriftKick,
        IntegrationRule::DriftKickDrift,
        IntegrationRule::SemiImplicit,
    ] {
        let p = WalkerParams {
            max_speed: 3.0,
            acceleration: 7.0,
            braking: 9.0,
            air_control: 0.5,
            gravity: 8.0,
            jump_speed: 4.0,
            step_up: 0.5,
            snap_down: 0.5,
            min_floor_normal_y: 0.5,
            floor_tolerance: 0.0001,
            integration,
            size_rule: SizeRule::SquareRoot,
            slope_rule: SlopeRule::NormalY,
            velocity_rule: VelocityRule::Radial,
            boundary: BoundaryRule::Clamp {
                min: [-12.0, -12.0],
                max: [12.0, 12.0],
            },
            ..WalkerParams::default()
        };
        p.hash_into(&mut mix);
        let mut s = WalkerState {
            position: Vec3::new(0.0, if kind == 2 { 3.0 } else { 0.0 }, 0.0),
            grounded: true,
            ..WalkerState::default()
        };
        let mut input = WalkerInput::default();
        for i in 0u64..4096 {
            if i.is_multiple_of(16) {
                input.movement = [rng.f32() * 2.0 - 1.0, rng.f32() * 2.0 - 1.0];
                input.size = 0.5 + rng.f32();
                input.posture = match rng.next_u32() % 3 {
                    0 => Posture::Standing,
                    1 => Posture::Crouching,
                    _ => Posture::Prone,
                };
                input.yaw_rate = rng.f32() * 2.0 - 1.0;
            }
            input.jump = rng.next_u32().is_multiple_of(41);
            let out = step(
                &p,
                &ground,
                &mut s,
                &input,
                StepTick {
                    dt: 0.03125,
                    mode,
                    math: &PinnedLibm,
                },
            )
            .expect("valid test fixture");
            s.hash_into(&mut mix);
            mix.u64(u64::from(out.jumped));
            mix.u64(u64::from(out.ceiling_hit));
            mix.u64(u64::from(out.posture_blocked));
            mix.u64(u64::from(out.blocked));
            if let Some(impact) = out.landing {
                mix.u64(1);
                mix.f32(impact.speed);
                impact.normal.hash_into(&mut mix)
            } else {
                mix.u64(0)
            }
            if i.is_multiple_of(127) {
                let data = snapshot(&s, i).expect("valid test fixture");
                let (_, back): (u64, WalkerState) = restore(&data).expect("valid test fixture");
                assert_eq!(data, snapshot(&back, i).expect("valid test fixture"));
                s = back;
            }
            if let Some(f) = s.floor {
                assert_eq!(f.layer, ground.layer_of_point(s.position.to_array()));
            }
            assert!(DetMath::sqrt(&PinnedLibm, s.velocity.length_squared()).is_finite());
        }
    }
    mix.finish()
}
fn check_scenario(kind: u32, name: &str, expected: u64) {
    let strict = scenario(Mode::Strict, kind);
    let fast = scenario(Mode::Fast, kind);
    assert_eq!(strict, fast, "{name}");
    assert_eq!(strict, expected, "locked raw-state word for {name}");
    println!("PLATFORM LEGS: {name} 0x{strict:016x}");
}

#[test]
fn character_flat() {
    check_scenario(0, "character_flat", 0x672b_da88_1f0f_f74c);
}

#[test]
fn character_sloped() {
    check_scenario(1, "character_sloped", 0x3b5e_217f_6a50_ece0);
}

#[test]
fn character_layered() {
    check_scenario(2, "character_layered", 0xe190_bf10_1903_9019);
}
