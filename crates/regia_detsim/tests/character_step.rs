// SPDX-License-Identifier: MPL-2.0
//! The shared interface retains the existing walker's exact output and every saved word.

use regia_detsim::site_physics::WorldPhysics;
use regia_detsim::walker::{
    self, CharacterStep, FlatMover, StepTick, WalkerContext, WalkerInput, WalkerParams, WalkerState,
};
use regia_phys_core::state::snapshot;
use regia_phys_core::{Mode, PinnedLibm};

#[test]
fn shared_trait_retains_legacy_step_bits() {
    let params = WalkerParams::default();
    let world = WorldPhysics::EARTH;
    let mover = FlatMover::new(0.0);
    let mut a = WalkerState::standing(&params, [0.0, 0.0]);
    let mut b = a;
    for i in 0u64..600 {
        let input = WalkerInput {
            move_x: if i % 70 < 35 { 0.5 } else { -0.5 },
            move_z: 0.75,
            jump_pressed: i.is_multiple_of(60),
            crouch: i % 80 < 20,
            sprint: i % 90 < 30,
            ..WalkerInput::default()
        };
        let direct = walker::step(&params, &world, &mover, &mut a, &input, 1.0 / 60.0);
        let adapted = CharacterStep::step(
            &params,
            &WalkerContext {
                world: &world,
                mover: &mover,
            },
            &mut b,
            &input,
            StepTick {
                dt: 1.0 / 60.0,
                mode: Mode::Strict,
                math: &PinnedLibm,
            },
        );
        assert_eq!(direct, adapted);
        for s in [&a, &b] {
            assert!(s.is_finite());
        }
        // The codec preserves every f32 word, including zero signs.
        assert_eq!(
            snapshot(&a, i).expect("valid test fixture"),
            snapshot(&b, i).expect("valid test fixture")
        );
    }
}

#[test]
fn saved_legacy_state_preserves_raw_float_bits_and_resumes() {
    use regia_phys_core::state::restore;
    let params = WalkerParams::default();
    let mut original = WalkerState::standing(&params, [0.0, 0.0]);
    original.yaw = -0.0;
    original.vel[0] = -0.0;
    let bytes = snapshot(&original, 17).expect("valid test fixture");
    let (tick, mut resumed): (u64, WalkerState) = restore(&bytes).expect("valid test fixture");
    assert_eq!(tick, 17);
    assert_eq!(resumed.yaw.to_bits(), (-0.0f32).to_bits());
    assert_eq!(resumed.vel[0].to_bits(), (-0.0f32).to_bits());
    let input = WalkerInput {
        move_x: 0.5,
        ..WalkerInput::default()
    };
    let mover = FlatMover::new(0.0);
    for i in 0..128 {
        walker::step(
            &params,
            &WorldPhysics::EARTH,
            &mover,
            &mut original,
            &input,
            0.015625,
        );
        walker::step(
            &params,
            &WorldPhysics::EARTH,
            &mover,
            &mut resumed,
            &input,
            0.015625,
        );
        assert_eq!(
            snapshot(&original, i).expect("valid test fixture"),
            snapshot(&resumed, i).expect("valid test fixture")
        );
    }
}
