// SPDX-License-Identifier: MPL-2.0
//! C2 `hover_vector_1000`: 1000 ticks of full throttle from rest on flat ground, on the partner
//! hull, through `regia_detsim::hover::step_tuned`. The final pose and velocity, as the hex of
//! their f32 bits, must equal the committed `hash=` line in `fixtures/hover-1000.txt` exactly.
//!
//! A failure is a Regia bug: the hover step no longer gives the partner's bits. Re-baselining the
//! line is a product decision under ADR-14832 and needs a version bump.
//!
//! The hover step reads its transcendentals through `regia_detsim::math` (pinned libm 0.2.16). On
//! finite values that is the `LibmBare` provider bit for bit (the providers differ only in NaN
//! payloads); `the_vector_stays_finite` proves the run never meets a NaN.

use regia_detsim::hover::{ClimbTuning, FlightRules, HoverParams, HoverState, step_tuned};

const FIXTURE: &str = include_str!("fixtures/hover-1000.txt");
const DT: f32 = 1.0 / 60.0;
const GRAVITY: f32 = 9.8;
const TICKS: usize = 1000;

/// The partner hull: fixture values, never a Regia default.
pub(crate) const fn compat_fixture() -> HoverParams {
    HoverParams {
        ride_height: 1.0,
        coast_drag: 3.9,
        thrust_drag: 1.0,
        height_spring: 20.0,
        height_damper: 7.0,
        lean_pitch_per_throttle: 0.08,
        lean_pitch_per_speed: 0.17,
        lean_roll_per_strafe: 0.1001,
        lean_roll_per_yaw_rate: 0.08,
        max_forward_speed: 20.0 * 2.0,
        max_reverse_speed: 15.0,
        max_strafe_speed: 20.0,
        thrust_accel: 20.0,
        brake_accel: 27.0,
        yaw_rate_at_rest: 3.6,
        yaw_rate_at_speed: 1.5,
        yaw_response: 1.5,
        jump_speed: 20.0,
        lateral_drag: 0.0,
        thrust_taper: 0.7,
        yaw_release_response: 0.0,
        yaw_response_at_speed: 3.3,
        yaw_deadband: 0.28,
        roll_slip: 0.002,
        hover_lead: 1.0,
        slope_pull: 0.35,
        accel_drag_high: 0.0,
        drag_knee: 0.0,
        turbo_scale: 1.0,
        lat_grip: 4.7,
        turn_bleed: 0.4,
        strafe_thrust_share: 16.0 / 20.0,
        reverse_thrust_share: 10.0 / 20.0,
        coast_drop: 4.7,
        coast_drop_share: 0.33,
        roll_bank: 0.0022,
        coast_drop_tau: 0.15,
        roll_spring_omega: 2.7,
        roll_spring_zeta: 0.8,
        cushion_compress_damp_share: 5.0 / 7.0,
        cushion_terrain_share: 0.33,
        cushion_pitch_omega: 4.0,
        cushion_pitch_zeta: 0.8,
        cushion_reach_full_m: 3.5,
        cushion_reach_band_m: 6.0,
    }
}

/// The partner's climb and air-time flight numbers: fixture values, never a Regia default.
pub(crate) const fn compat_climb() -> ClimbTuning {
    ClimbTuning {
        slope_free_deg: 18.0,
        slope_band_deg: 20.0,
        fan_free_m: 2.0,
        fan_band_m: 8.0,
        air_decel: 3.5,
        lead_climb_max: 30.0,
        lead_max_rise: 25.0,
        flight: FlightRules {
            ride_max_m: 25.0,
            cut_lift_on_crest: false,
            crest_down_force: 1.0,
            hug_downhill: false,
            lift_accel_max: 18.0,
            contact_keeps_lift: true,
            fall_damped: true,
        },
    }
}

/// One step of the partner hull on a flat floor at the fixture's gravity and air.
pub(crate) fn compat_step(
    params: &HoverParams,
    state: &mut HoverState,
    input: &[f32; 3],
    floor: f32,
    dt: f32,
) {
    step_tuned(params, state, input, floor, dt, GRAVITY, 0.0, &compat_climb());
}

/// The run: final pose (x, y, z) and velocity. Pose XZ integrates `velocity * dt`; Y is
/// `floor_y + altitude`. `each` sees the state after every tick.
fn run(mut each: impl FnMut(&HoverState)) -> ([f32; 3], [f32; 3]) {
    let params = compat_fixture();
    let mut state = HoverState::default();
    let mut pose = [0.0_f32; 3];
    let floor_y = 0.0_f32;
    let input = [1.0_f32, 0.0, 0.0];
    for _ in 0..TICKS {
        compat_step(&params, &mut state, &input, floor_y, DT);
        pose[0] += state.velocity[0] * DT;
        pose[2] += state.velocity[2] * DT;
        pose[1] = floor_y + state.altitude;
        each(&state);
    }
    (pose, state.velocity)
}

/// Eight lowercase hex digits per f32 bit pattern, `px_py_pz_vx_vy_vz`.
fn pose_vel_hash(pose: [f32; 3], vel: [f32; 3]) -> String {
    format!(
        "{:08x}_{:08x}_{:08x}_{:08x}_{:08x}_{:08x}",
        pose[0].to_bits(),
        pose[1].to_bits(),
        pose[2].to_bits(),
        vel[0].to_bits(),
        vel[1].to_bits(),
        vel[2].to_bits(),
    )
}

fn committed_hash() -> &'static str {
    FIXTURE
        .lines()
        .find_map(|line| line.strip_prefix("hash="))
        .expect("hover-1000.txt holds a hash= line")
}

#[test]
fn hover_vector_1000() {
    let (pose, vel) = run(|_| {});
    let hash = pose_vel_hash(pose, vel);
    assert_eq!(
        hash,
        committed_hash(),
        "the partner's 1000-tick hover vector moved; pose={pose:?} vel={vel:?}"
    );
}

#[test]
fn the_vector_stays_finite() {
    run(|s| {
        let words = [
            s.velocity[0],
            s.velocity[1],
            s.velocity[2],
            s.vertical_vel,
            s.yaw,
            s.yaw_rate,
            s.altitude,
            s.slope,
            s.roll,
            s.roll_rate,
            s.coast_drop_left,
            s.cushion_pitch,
            s.cushion_pitch_rate,
        ];
        assert!(
            words.iter().all(|w| w.is_finite()),
            "a state word left the finite range: {s:?}"
        );
    });
}

#[test]
fn the_fixture_hull_is_valid() {
    assert!(compat_fixture().validate().is_ok());
    assert!(compat_climb().validate().is_ok());
}
