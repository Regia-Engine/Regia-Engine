// SPDX-License-Identifier: MPL-2.0
//! The typed core entry point retains every deterministic hover-law state bit.

use regia_detsim::hover::integrator::CoreHoverParams;
use regia_detsim::hover::{self, HoverParams, HoverState};
use regia_phys_core::hover::{HoverRules, step_hover};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{Mode, StateHash};

#[path = "../../regia_phys_core/tests/support/hover_ground.rs"]
mod ground;

#[test]
fn hover_step_bit_identical() {
    let mut direct = HoverState::default();
    let mut through_core = direct;
    let mut fast = direct;
    let params = CoreHoverParams::default();
    let fast_params = CoreHoverParams {
        mode: Mode::Fast,
        ..params
    };
    let g = ground::Flat;
    for tick in 0..12_000u64 {
        let input = [
            if tick % 200 < 100 { 1.0 } else { -0.5 },
            if tick % 300 < 150 { 0.25 } else { -0.25 },
            0.125,
        ];
        if tick.is_multiple_of(611) {
            hover::apply_jump(&mut direct, &params.hull);
            hover::apply_jump(&mut through_core, &params.hull);
            hover::apply_jump(&mut fast, &params.hull);
        }
        let expected = hover::step_with(
            &params.hull,
            &params.limits,
            &params.climb,
            &params.world,
            &mut direct,
            &input,
            0.0,
            params.dt,
        );
        let got = step_hover(&mut through_core, &input, &g, &params, HoverRules::DetsimLaw)
            .expect("valid test data");
        let wide =
            step_hover(&mut fast, &input, &g, &fast_params, HoverRules::DetsimLaw).expect("valid test data");
        assert_eq!(got, expected);
        assert_eq!(wide, expected);
        let bytes = snapshot(&direct, tick).expect("valid test data");
        assert_eq!(
            snapshot(&through_core, tick).expect("valid test data"),
            bytes,
            "tick {tick}"
        );
        assert_eq!(
            snapshot(&fast, tick).expect("valid test data"),
            bytes,
            "fast tick {tick}"
        );
        if tick.is_multiple_of(257) {
            let (_, back): (u64, HoverState) = restore(&bytes).expect("valid test data");
            through_core = back;
        }
    }
}

#[test]
fn hover_vector_1000() {
    let params = HoverParams::default();
    let mut old = HoverState::default();
    let mut new = old;
    let p = CoreHoverParams::default();
    for tick in 0..1000u64 {
        let input = [if tick < 500 { 1.0 } else { 0.0 }, 0.0, 0.25];
        hover::step(&params, &mut old, &input, 0.0, p.dt);
        step_hover(&mut new, &input, &ground::Flat, &p, HoverRules::DetsimLaw).expect("valid test data");
        assert_eq!(
            snapshot(&old, tick).expect("valid test data"),
            snapshot(&new, tick).expect("valid test data")
        );
        assert_eq!(old.state_hash(), new.state_hash());
    }
}

#[test]
fn hover_core_settings_are_saved_and_hashed_completely() {
    use regia_phys_core::linalg::Vec3;
    use regia_phys_core::query::floor::GroundRule;
    let mut p = CoreHoverParams {
        mode: Mode::Fast,
        position: Vec3::new(-0.0, 4.0, 2.0),
        ground_rule: GroundRule::RawGrid,
        ..CoreHoverParams::default()
    };
    p.hull.thrust_accel = 13.0;
    p.limits.hop_apex_m = 2.0;
    p.climb.flight.hug_downhill = true;
    p.climb.fan_free_m = 2.0;
    p.world.vacuum = false;
    p.world.air_density_kg_m3 = 0.5;
    let bytes = snapshot(&p, 7).expect("settings snapshot");
    let (_, back): (u64, CoreHoverParams) = restore(&bytes).expect("settings restore");
    assert_eq!(p, back);
    assert_eq!(snapshot(&back, 7).expect("settings snapshot"), bytes);
    assert_eq!(p.state_hash(), back.state_hash());
    p.climb.flight.hug_downhill = false;
    assert_ne!(p.state_hash(), back.state_hash());
}
