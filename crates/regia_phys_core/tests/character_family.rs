// SPDX-License-Identifier: MPL-2.0
//! Behavioral contract for the deterministic character family.

use regia_phys_core::character::walker::{
    BoundaryRule, IntegrationRule, Posture, SizeRule, SlopeRule, WalkerInput, WalkerParams, WalkerState,
    capped_velocity, step,
};
use regia_phys_core::character::{CharacterPolicy, StepTick};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{Mode, PinnedLibm, StateHash};

#[derive(Clone, Copy)]
struct Ground {
    slope: f32,
    roof: Option<f32>,
    bridge: Option<f32>,
    edge: f32,
    body: bool,
}
impl Default for Ground {
    fn default() -> Self {
        Self {
            slope: 0.0,
            roof: None,
            bridge: None,
            edge: f32::INFINITY,
            body: false,
        }
    }
}
impl FloorQuery for Ground {
    fn floor_under(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        if xz[0] > self.edge {
            return None;
        }
        let height = self.bridge.filter(|h| y >= *h).unwrap_or(self.slope * xz[0]);
        Some(FloorSample {
            y: height,
            normal: Vec3::new(-self.slope, 1.0, 0.0).normalize().to_array(),
            kind: if self.body {
                FloorKind::Body
            } else {
                FloorKind::Surface
            },
            layer: u32::from(self.roof.is_some_and(|h| y < h)),
            hit_id: if self.body {
                FloorHitId::Body(7)
            } else {
                FloorHitId::Triangle(3)
            },
            rule: FloorRule::SurfaceInReach,
        })
    }
    fn raw_ground(&self, xz: [f32; 2]) -> Option<FloorSample> {
        self.floor_under(xz, 0.0)
    }
    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }
    fn rest_floor(&self, xz: [f32; 2], y: f32, _: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }
    fn ceiling_over(&self, _: [f32; 2], y: f32) -> Option<f32> {
        self.roof.filter(|r| *r >= y)
    }
    fn layer_of_point(&self, p: [f32; 3]) -> u32 {
        u32::from(self.roof.is_some_and(|h| p[1] < h))
    }
}
fn tick(dt: f32) -> StepTick<'static> {
    StepTick {
        dt,
        mode: Mode::Strict,
        math: &PinnedLibm,
    }
}
fn moving() -> WalkerParams {
    WalkerParams {
        max_speed: 8.0,
        acceleration: 16.0,
        braking: 16.0,
        gravity: 8.0,
        jump_speed: 4.0,
        step_up: 0.5,
        snap_down: 0.5,
        ..WalkerParams::default()
    }
}
fn resting() -> WalkerState {
    WalkerState {
        grounded: true,
        ..WalkerState::default()
    }
}
fn forward() -> WalkerInput {
    WalkerInput {
        movement: [1.0, 0.0],
        ..WalkerInput::default()
    }
}

#[test]
fn neutral_default_has_no_gameplay_forces_or_speed() {
    let p = WalkerParams::default();
    assert_eq!(
        (p.max_speed, p.gravity, p.acceleration, p.jump_speed),
        (0.0, 0.0, 0.0, 0.0)
    );
    let mut s = resting();
    let before = s;
    step(&p, &Ground::default(), &mut s, &forward(), tick(0.25)).expect("valid test fixture");
    assert_eq!(s.position, before.position);
    assert_eq!(s.velocity, Vec3::ZERO);
}
#[test]
fn kick_drift_kick_and_drift_kick_drift_follow_exact_equations() {
    for rule in [
        IntegrationRule::KickDriftKick,
        IntegrationRule::DriftKickDrift,
        IntegrationRule::SemiImplicit,
    ] {
        let p = WalkerParams {
            integration: rule,
            gravity: 8.0,
            ..WalkerParams::default()
        };
        let mut s = WalkerState {
            position: Vec3::new(0.0, 8.0, 0.0),
            velocity: Vec3::new(0.0, 2.0, 0.0),
            ..WalkerState::default()
        };
        step(
            &p,
            &Ground::default(),
            &mut s,
            &WalkerInput::default(),
            tick(0.25),
        )
        .expect("valid test fixture");
        assert_eq!(s.velocity.y.to_bits(), 0.0f32.to_bits());
        assert_eq!(
            s.position.y,
            if rule == IntegrationRule::SemiImplicit {
                8.0
            } else {
                8.25
            }
        );
    }
}
#[test]
fn desired_velocity_is_radially_capped_and_brakes_to_rest() {
    let p = moving();
    let mut s = resting();
    let input = WalkerInput {
        movement: [1.0, 1.0],
        ..forward()
    };
    for _ in 0..40 {
        step(&p, &Ground::default(), &mut s, &input, tick(0.125)).expect("valid test fixture");
    }
    assert!(s.velocity.length() <= p.max_speed + 0.00001);
    for _ in 0..10 {
        step(
            &p,
            &Ground::default(),
            &mut s,
            &WalkerInput::default(),
            tick(0.125),
        )
        .expect("valid test fixture");
    }
    assert_eq!(s.velocity, Vec3::ZERO);
}
#[test]
fn posture_waits_for_standing_headroom_and_changes_speed() {
    let p = moving();
    let roof = Ground {
        roof: Some(0.75),
        ..Ground::default()
    };
    let mut s = resting();
    let crouch = WalkerInput {
        posture: Posture::Crouching,
        ..forward()
    };
    step(&p, &roof, &mut s, &crouch, tick(0.125)).expect("valid test fixture");
    assert_eq!(s.posture, Posture::Crouching);
    let out = step(&p, &roof, &mut s, &forward(), tick(0.125)).expect("valid test fixture");
    assert!(out.posture_blocked);
    assert_eq!(s.posture, Posture::Crouching);
    step(&p, &Ground::default(), &mut s, &forward(), tick(0.125)).expect("valid test fixture");
    assert_eq!(s.posture, Posture::Standing);
}
#[test]
fn bridge_and_lower_layer_remain_distinct() {
    let g = Ground {
        bridge: Some(4.0),
        roof: Some(3.0),
        ..Ground::default()
    };
    for y in [0.0, 4.0] {
        let mut s = WalkerState {
            position: Vec3::new(0.0, y, 0.0),
            ..resting()
        };
        step(&moving(), &g, &mut s, &forward(), tick(0.125)).expect("valid test fixture");
        assert_eq!(s.position.y, y);
    }
}
#[test]
fn downhill_following_and_ledge_drop() {
    let g = Ground {
        slope: -0.25,
        edge: 2.0,
        ..Ground::default()
    };
    let mut s = resting();
    for _ in 0..4 {
        step(&moving(), &g, &mut s, &forward(), tick(0.125)).expect("valid test fixture");
        if s.position.x <= 2.0 {
            assert!(s.grounded);
            assert_eq!(s.position.y, -0.25 * s.position.x);
        }
    }
    for _ in 0..5 {
        step(&moving(), &g, &mut s, &forward(), tick(0.125)).expect("valid test fixture");
    }
    assert!(!s.grounded);
    assert!(s.velocity.y < 0.0);
}
#[test]
fn landing_reports_impact_once_and_never_applies_damage() {
    let mut s = WalkerState {
        position: Vec3::new(0.0, 0.5, 0.0),
        velocity: Vec3::new(0.0, -4.0, 0.0),
        ..WalkerState::default()
    };
    let out = step(
        &moving(),
        &Ground::default(),
        &mut s,
        &WalkerInput::default(),
        tick(0.25),
    )
    .expect("valid test fixture");
    let impact = out.landing.expect("valid test fixture");
    assert!(impact.speed >= 4.0);
    assert_eq!(impact.normal, Vec3::Y);
    assert_eq!(s.position.y, 0.0);
    assert!(s.grounded);
    assert!(
        step(
            &moving(),
            &Ground::default(),
            &mut s,
            &WalkerInput::default(),
            tick(0.25)
        )
        .expect("valid test fixture")
        .landing
        .is_none()
    );
}
#[test]
fn jump_does_not_snap_back_to_floor() {
    let mut s = resting();
    let input = WalkerInput {
        jump: true,
        ..WalkerInput::default()
    };
    let out = step(&moving(), &Ground::default(), &mut s, &input, tick(0.125)).expect("valid test fixture");
    assert!(out.jumped);
    assert!(!s.grounded);
    assert!(s.position.y > 0.0);
}
#[test]
fn ceilings_cancel_upward_motion() {
    let mut s = resting();
    let g = Ground {
        roof: Some(1.25),
        ..Ground::default()
    };
    let input = WalkerInput {
        jump: true,
        ..WalkerInput::default()
    };
    let out = step(&moving(), &g, &mut s, &input, tick(0.25)).expect("valid test fixture");
    assert!(out.ceiling_hit);
    assert!(s.position.y <= 0.25);
    assert_eq!(s.velocity.y, 0.0);
}
#[test]
fn solver_body_floor_is_an_obstacle_and_cannot_be_ridden() {
    let mut s = WalkerState {
        position: Vec3::new(0.0, 1.0, 0.0),
        ..WalkerState::default()
    };
    step(
        &moving(),
        &Ground {
            body: true,
            ..Ground::default()
        },
        &mut s,
        &WalkerInput::default(),
        tick(0.125),
    )
    .expect("valid test fixture");
    assert!(!s.grounded);
    assert!(s.floor.is_none());
}
#[test]
fn invalid_steps_are_transactional() {
    for dt in [0.0, -1.0, f32::INFINITY, f32::NAN] {
        let mut s = resting();
        let before = s;
        assert!(step(&moving(), &Ground::default(), &mut s, &forward(), tick(dt)).is_err());
        assert_eq!(s, before);
    }
    let mut s = resting();
    let before = s;
    let p = WalkerParams {
        gravity: -1.0,
        ..moving()
    };
    assert!(step(&p, &Ground::default(), &mut s, &forward(), tick(0.1)).is_err());
    assert_eq!(s, before);
}
#[test]
fn size_slope_and_boundary_rules_are_explicit() {
    let mut p = moving();
    p.size_rule = SizeRule::Linear;
    p.slope_rule = SlopeRule::NormalY;
    p.boundary = BoundaryRule::Wrap {
        min: [-1.0, -1.0],
        max: [1.0, 1.0],
    };
    let mut s = resting();
    let input = WalkerInput {
        size: 2.0,
        ..forward()
    };
    for _ in 0..20 {
        step(&p, &Ground::default(), &mut s, &input, tick(0.125)).expect("valid test fixture");
        assert!(s.position.x >= -1.0 && s.position.x < 1.0);
    }
}
#[test]
fn snapshot_resume_and_hash_cover_saved_state() {
    let p = moving();
    let g = Ground::default();
    let mut a = resting();
    for _ in 0..12 {
        step(&p, &g, &mut a, &forward(), tick(0.125)).expect("valid test fixture");
    }
    let bytes = snapshot(&a, 12).expect("valid test fixture");
    let (t, mut b): (u64, WalkerState) = restore(&bytes).expect("valid test fixture");
    assert_eq!(t, 12);
    assert_eq!(a.state_hash(), b.state_hash());
    for _ in 0..20 {
        step(&p, &g, &mut a, &forward(), tick(0.125)).expect("valid test fixture");
        step(&p, &g, &mut b, &forward(), tick(0.125)).expect("valid test fixture");
        assert_eq!(a.state_hash(), b.state_hash());
    }
}
#[test]
fn trait_dispatch_keeps_family_results() {
    let p = moving();
    let mut a = resting();
    let mut b = a;
    let g = Ground::default();
    let direct = step(&p, &g, &mut a, &forward(), tick(0.125));
    let shared = CharacterPolicy::step(&p, &g, &mut b, &forward(), tick(0.125));
    assert_eq!(direct, shared);
    assert_eq!(a, b);
}

#[test]
fn uphill_steps_stop_at_the_configured_limit() {
    let g = Ground {
        slope: 0.5,
        ..Ground::default()
    };
    let mut p = moving();
    p.velocity_rule = regia_phys_core::character::walker::VelocityRule::Desired;
    let mut small = resting();
    p.step_up = 0.125;
    let out = step(&p, &g, &mut small, &forward(), tick(0.125)).expect("valid test fixture");
    assert!(out.blocked);
    assert_eq!(small.position, Vec3::ZERO);
    let mut enough = resting();
    p.step_up = 0.5;
    step(&p, &g, &mut enough, &forward(), tick(0.125)).expect("valid test fixture");
    assert_eq!(enough.position, Vec3::new(1.0, 0.5, 0.0));
}
#[test]
fn steep_slopes_do_not_become_support() {
    let g = Ground {
        slope: 2.0,
        ..Ground::default()
    };
    let mut s = resting();
    let p = WalkerParams {
        min_floor_normal_y: 0.75,
        ..moving()
    };
    step(&p, &g, &mut s, &forward(), tick(0.125)).expect("valid test fixture");
    assert!(!s.grounded);
}
#[test]
fn obstacle_hook_stops_a_character_without_world_impulses() {
    use regia_phys_core::character::walker::{WalkerError, WalkerMotion, WalkerMove, step_with_motion};
    struct Wall;
    impl WalkerMotion for Wall {
        fn constrain(&self, m: &mut WalkerMove, _: StepTick<'_>) -> Result<(), WalkerError> {
            if m.position.x > 0.25 {
                m.position.x = 0.25;
                m.velocity.x = 0.0;
            }
            Ok(())
        }
    }
    let p = WalkerParams {
        velocity_rule: regia_phys_core::character::walker::VelocityRule::Desired,
        ..moving()
    };
    let mut s = resting();
    step_with_motion(&p, &Ground::default(), &Wall, &mut s, &forward(), tick(0.25))
        .expect("valid test fixture");
    assert_eq!(s.position.x, 0.25);
    assert_eq!(s.velocity.x, 0.0);
}
#[test]
fn nonfinite_obstacle_output_and_finite_overflow_leave_state_unchanged() {
    use regia_phys_core::character::walker::{WalkerError, WalkerMotion, WalkerMove, step_with_motion};
    struct Invalid;
    impl WalkerMotion for Invalid {
        fn constrain(&self, m: &mut WalkerMove, _: StepTick<'_>) -> Result<(), WalkerError> {
            m.position.x = f32::NAN;
            Ok(())
        }
    }
    let mut s = resting();
    let before = s;
    assert_eq!(
        step_with_motion(
            &moving(),
            &Ground::default(),
            &Invalid,
            &mut s,
            &forward(),
            tick(0.125)
        ),
        Err(WalkerError::BadResult)
    );
    assert_eq!(s, before);
    let p = WalkerParams {
        max_speed: f32::MAX,
        velocity_rule: regia_phys_core::character::walker::VelocityRule::Desired,
        size_rule: SizeRule::Linear,
        ..moving()
    };
    assert!(
        step(
            &p,
            &Ground::default(),
            &mut s,
            &WalkerInput {
                size: 8.0,
                ..forward()
            },
            tick(0.125)
        )
        .is_err()
    );
    assert_eq!(s, before);
}
#[test]
fn settings_snapshot_round_trips_rule_variants_and_refuses_bad_domains() {
    use regia_phys_core::character::walker::{VelocityRule, YawRule};
    let p = WalkerParams {
        slope_rule: SlopeRule::Directional {
            offset: 1.0,
            factor: 0.5,
            min: 0.25,
            max: 2.0,
        },
        integration: IntegrationRule::DriftKickDrift,
        velocity_rule: VelocityRule::PerAxis,
        size_rule: SizeRule::SquareRoot,
        jump_size_rule: SizeRule::Linear,
        boundary: BoundaryRule::Clamp {
            min: [-4.0, -2.0],
            max: [4.0, 2.0],
        },
        yaw_rule: YawRule::Wrap { min: -2.0, max: 2.0 },
        ..moving()
    };
    let (_, back): (u64, WalkerParams) =
        restore(&snapshot(&p, 0).expect("valid test fixture")).expect("valid test fixture");
    assert_eq!(p, back);
    assert_eq!(p.state_hash(), back.state_hash());
    let bad = WalkerParams {
        boundary: BoundaryRule::Wrap {
            min: [0.0, 0.0],
            max: [0.0, 1.0],
        },
        ..p
    };
    assert!(restore::<WalkerParams>(&snapshot(&bad, 0).expect("valid test fixture")).is_err());
}
#[test]
fn every_persistent_state_field_changes_the_hash() {
    use regia_phys_core::character::walker::{Posture, WalkerAttitude};
    let mut s = resting();
    step(&moving(), &Ground::default(), &mut s, &forward(), tick(0.125)).expect("valid test fixture");
    let baseline = s.state_hash();
    let mut variants = Vec::new();
    let mut x = s;
    x.position.x += 1.0;
    variants.push(x);
    let mut x = s;
    x.velocity.z += 1.0;
    variants.push(x);
    let mut x = s;
    x.yaw += 1.0;
    variants.push(x);
    let mut x = s;
    x.posture = Posture::Prone;
    variants.push(x);
    let mut x = s;
    x.grounded = !x.grounded;
    variants.push(x);
    let mut x = s;
    x.floor = None;
    variants.push(x);
    let mut x = s;
    x.floor.as_mut().expect("valid test fixture").layer += 1;
    variants.push(x);
    let mut x = s;
    x.attitude = Some(WalkerAttitude::level(0.0, &PinnedLibm));
    variants.push(x);
    assert!(variants.iter().all(|v| v.state_hash() != baseline));
}

#[test]
fn zero_jump_speed_disables_jump_events() {
    let mut s = resting();
    let out = step(
        &WalkerParams::default(),
        &Ground::default(),
        &mut s,
        &WalkerInput {
            jump: true,
            ..WalkerInput::default()
        },
        tick(0.125),
    )
    .expect("valid test fixture");
    assert!(!out.jumped);
    assert!(out.landing.is_none());
    assert!(s.grounded);
}

#[test]
fn boundary_resolution_keeps_support_at_the_final_coordinate() {
    use regia_phys_core::character::walker::VelocityRule;
    let ground = Ground {
        slope: -0.25,
        ..Ground::default()
    };
    let p = WalkerParams {
        boundary: BoundaryRule::Clamp {
            min: [-0.25, -1.0],
            max: [0.25, 1.0],
        },
        velocity_rule: VelocityRule::Desired,
        ..moving()
    };
    let mut s = resting();
    step(&p, &ground, &mut s, &forward(), tick(0.25)).expect("valid test fixture");
    assert_eq!(s.position.x, 0.25);
    assert_eq!(s.position.y, -0.0625);
    assert_eq!(s.floor.expect("valid test fixture").y, s.position.y);
    assert!(s.grounded);
}
#[test]
fn nearby_upper_floor_does_not_replace_current_support_before_moving() {
    let ground = Ground {
        bridge: Some(0.25),
        ..Ground::default()
    };
    let p = moving();
    let mut s = resting();
    let out = step(&p, &ground, &mut s, &WalkerInput::default(), tick(0.125)).expect("valid test fixture");
    assert!(!out.jumped);
    assert!(out.landing.is_none());
    assert!(s.grounded);
}

#[test]
fn custom_character_policy_is_a_full_step_escape_hatch() {
    struct Custom;
    impl CharacterPolicy<Ground> for Custom {
        type State = WalkerState;
        type Input = f32;
        type Output = ();
        fn step(&self, _: &Ground, s: &mut WalkerState, speed: &f32, t: StepTick<'_>) {
            let _fp = t.mode.enter_step();
            s.position.x += *speed * t.dt;
        }
    }
    let mut state = WalkerState::default();
    CharacterPolicy::step(&Custom, &Ground::default(), &mut state, &2.0, tick(0.25));
    assert_eq!(state.position.x, 0.5);
}

#[test]
fn cap_helper_limits_horizontal_length_without_changing_vertical_velocity() {
    let capped = capped_velocity(Vec3::new(3.0, -7.0, 4.0), 2.5, &PinnedLibm);
    assert_eq!(capped, Vec3::new(1.5, -7.0, 2.0));
    assert_eq!(
        capped_velocity(Vec3::new(-0.0, -7.0, 0.0), 0.0, &PinnedLibm)
            .x
            .to_bits(),
        (-0.0f32).to_bits()
    );
}

#[test]
fn desired_velocity_replacement_does_not_lose_low_bits_to_subtraction() {
    use regia_phys_core::character::walker::VelocityRule;
    let p = WalkerParams {
        max_speed: 1.0,
        velocity_rule: VelocityRule::Desired,
        ..WalkerParams::default()
    };
    let mut s = WalkerState {
        velocity: Vec3::new(1.0e10, 0.0, 0.0),
        ..resting()
    };
    step(&p, &Ground::default(), &mut s, &forward(), tick(0.125)).expect("valid test fixture");
    assert_eq!(s.velocity.x.to_bits(), 1.0f32.to_bits());
    assert_eq!(s.position.x.to_bits(), 0.125f32.to_bits());
}
#[test]
fn overflowing_radial_length_is_rejected_before_obstacle_queries() {
    use regia_phys_core::character::walker::WalkerError;
    let p = WalkerParams {
        max_speed: f32::MAX,
        acceleration: f32::MAX,
        ..WalkerParams::default()
    };
    let mut s = resting();
    let before = s;
    assert_eq!(
        step(&p, &Ground::default(), &mut s, &forward(), tick(1.0)),
        Err(WalkerError::BadResult)
    );
    assert_eq!(s, before);
}

#[test]
fn posture_speed_and_acceleration_factors_are_independent() {
    use regia_phys_core::character::walker::VelocityRule;
    let mut p = moving();
    p.postures.crouching.speed_scale = 0.25;
    p.postures.crouching.acceleration_scale = 0.5;
    p.postures.prone.speed_scale = 0.125;
    p.postures.prone.acceleration_scale = 0.25;
    for (posture, speed, accelerated) in [
        (Posture::Standing, 8.0, 2.0),
        (Posture::Crouching, 2.0, 1.0),
        (Posture::Prone, 1.0, 0.5),
    ] {
        let input = WalkerInput { posture, ..forward() };
        let mut direct = resting();
        p.velocity_rule = VelocityRule::Desired;
        step(&p, &Ground::default(), &mut direct, &input, tick(0.125)).expect("posture speed");
        assert_eq!(direct.velocity.x, speed);
        let mut gradual = resting();
        p.velocity_rule = VelocityRule::Radial;
        step(&p, &Ground::default(), &mut gradual, &input, tick(0.125)).expect("posture acceleration");
        assert_eq!(gradual.velocity.x, accelerated);
    }
}

#[test]
fn size_slope_and_analog_scales_use_their_parameters() {
    use regia_phys_core::character::walker::desired_velocity;
    let mut p = moving();
    p.input_limit = 0.5;
    p.postures.crouching.speed_scale = 0.25;
    p.slope_rule = SlopeRule::NormalY;
    let input = WalkerInput {
        size: 4.0,
        ..forward()
    };
    let normal = Vec3::new(0.0, 0.5, regia_phys_core::DetMath::sqrt(&PinnedLibm, 0.75));
    for (rule, expected) in [
        (SizeRule::None, 0.5),
        (SizeRule::Linear, 2.0),
        (SizeRule::SquareRoot, 1.0),
    ] {
        p.size_rule = rule;
        assert_eq!(
            desired_velocity(&p, &input, Posture::Crouching, normal, &PinnedLibm).x,
            expected
        );
    }
    p.size_rule = SizeRule::None;
    p.slope_rule = SlopeRule::Directional {
        offset: 1.0,
        factor: 0.5,
        min: 0.0,
        max: 2.0,
    };
    assert_eq!(
        desired_velocity(&p, &input, Posture::Crouching, Vec3::X, &PinnedLibm).x,
        1.5
    );
    p.slope_rule = SlopeRule::Directional {
        offset: 1.0,
        factor: 2.0,
        min: 0.0,
        max: 2.0,
    };
    assert_eq!(
        desired_velocity(&p, &input, Posture::Crouching, Vec3::X, &PinnedLibm).x,
        2.0
    );
}

#[test]
fn a_zero_radial_cap_holds_velocity_when_the_squared_change_underflows_or_overflows() {
    // 1e-23 squared is below the smallest subnormal; 1e20 squared is above the largest finite value.
    for speed in [1.0e-23_f32, -1.0e-23, 1.0, 1.0e20] {
        let p = WalkerParams {
            air_control: 0.0,
            ..moving()
        };
        let mut s = WalkerState {
            position: Vec3::new(0.0, 100.0, 0.0),
            velocity: Vec3::new(speed, 0.0, speed),
            ..WalkerState::default()
        };
        step(
            &p,
            &Ground::default(),
            &mut s,
            &WalkerInput::default(),
            tick(0.125),
        )
        .expect("a zero cap accepts every finite velocity");
        assert_eq!(s.velocity.x.to_bits(), speed.to_bits(), "{speed}");
        assert_eq!(s.velocity.z.to_bits(), speed.to_bits(), "{speed}");
    }
    let held = capped_velocity(Vec3::new(1.0e-23, 3.0, -1.0e-23), 0.0, &PinnedLibm);
    assert_eq!(held, Vec3::new(0.0, 3.0, 0.0));
}
