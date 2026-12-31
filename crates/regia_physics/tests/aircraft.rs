// SPDX-License-Identifier: MPL-2.0
//! Fixed-wing aircraft (`regia_physics::aero`, ADR-3374), headless in a raw rapier world: a trimmed
//! plane holds level flight with the stick fixed, its glide matches its own polar, a right roll
//! input rolls right, the take-off run is deterministic and inside its stated range, a parked plane
//! settles without drifting, still air gives no NaN, and a high angle of attack sets the stall flag.

use regia_core::math::det::quat_normalize;
use regia_core::math::{Quat, Vec3};
use regia_physics::aero::asset::{AircraftAsset, aircraft_migration_sources, migrate_aircraft};
use regia_physics::aero::effects::{
    AeroEffects, Compressibility, Downwash, EffectReport, EffectState, EffectStep, PropellerEffects,
    StallHysteresis, evaluate_effects, far_field_downwash, ground_factor, induced_speed,
};
use regia_physics::aero::trim::{
    TrimTarget, max_lift_to_drag, max_trimmed_lift_to_drag, solve, trimmed_polar,
};
use regia_physics::aero::{
    AeroEnvironment, AeroError, Aircraft, AircraftConfig, AircraftInput, Kinematics, Loads, SurfaceState,
    ThrustModel, evaluate_loads, isa_density, trainer,
};
use regia_physics::{BodyDescriptor, ColliderDescriptor, PhysicsWorld};

const DT: f32 = 1.0 / 60.0;
const GRAVITY: Vec3 = Vec3::new(0.0, -9.81, 0.0);

fn step(physics: &mut PhysicsWorld) {
    // ADR-16908: the take-off digests pin the legacy rapier pipeline until PHYS-DROPDEPS.
    #[allow(deprecated)]
    physics.step_rapier_simulation(GRAVITY, DT);
}

/// A world with a 4 km × 200 m runway whose top is at y = 0 (none when `runway` is false).
fn world(runway: bool) -> PhysicsWorld {
    let mut physics = PhysicsWorld::default();
    if runway {
        let body = physics
            .spawn_body(&BodyDescriptor::static_body().with_translation(Vec3::new(0.0, -0.5, -1900.0)));
        physics.spawn_collider(&ColliderDescriptor::cuboid(100.0, 0.5, 2000.0), Some(body));
    }
    physics
}

fn fly(physics: &mut PhysicsWorld, plane: &mut Aircraft, input: AircraftInput, steps: usize) {
    let env = AeroEnvironment::default();
    for _ in 0..steps {
        plane
            .update_with_layers(physics, input, &env, DT, None)
            .expect("update");
        step(physics);
    }
}

#[test]
fn the_trim_holds_level_flight_for_3600_steps() {
    let speed = 50.0;
    let altitude = 1000.0;
    let trim = solve(&trainer(), &TrimTarget::level(speed, altitude)).expect("trim");
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        trainer(),
        Vec3::new(0.0, altitude, 0.0),
        trim.rotation(),
        trim.velocity(),
    )
    .expect("spawn");
    let env = AeroEnvironment::default();
    let (mut worst_dy, mut worst_dv) = (0.0_f32, 0.0_f32);
    for _ in 0..3600 {
        plane
            .update_with_layers(&mut physics, trim.input(), &env, DT, None)
            .expect("update");
        step(&mut physics);
        let state = plane.state(&physics).expect("state");
        worst_dy = worst_dy.max((state.translation.y - altitude).abs());
        worst_dv = worst_dv.max((state.linear_velocity.length() - speed).abs() / speed);
    }
    let state = plane.state(&physics).expect("state");
    println!(
        "trim {trim:?}: worst altitude change {worst_dy} m, worst speed change {} %, end {:?}",
        worst_dv * 100.0,
        state.translation
    );
    assert!(worst_dy < 2.0, "altitude moved {worst_dy} m");
    assert!(worst_dv < 0.02, "speed moved {} %", worst_dv * 100.0);
    assert!(state.bank.abs() < 0.01 && state.heading.abs() < 0.01, "{state:?}");
}

#[test]
fn the_glide_ratio_matches_the_polar() {
    let config = trainer();
    // The glide flies the trimmed polar (elevator set for zero pitching moment); the neutral-elevator
    // polar's best is printed for comparison: the gap is the trim drag of the sample's large static
    // margin (ADR-3374).
    let (neutral, _) = max_lift_to_drag(&config);
    let (best, alpha) = max_trimmed_lift_to_drag(&config);
    let (cl, _, _) = trimmed_polar(&config, alpha).expect("trims");
    let altitude = 1500.0;
    let weight = config.mass * 9.81;
    let speed = (2.0 * weight / (isa_density(altitude) * config.reference_area() * cl)).sqrt();
    let trim = solve(&config, &TrimTarget::glide(speed, altitude)).expect("glide trim");
    let mut physics = world(false);
    let start = Vec3::new(0.0, altitude, 0.0);
    let mut plane =
        Aircraft::spawn(&mut physics, config, start, trim.rotation(), trim.velocity()).expect("spawn");
    fly(&mut physics, &mut plane, trim.input(), 1800);
    let state = plane.state(&physics).expect("state");
    let moved = state.translation - start;
    let ratio = Vec3::new(moved.x, 0.0, moved.z).length() / -moved.y;
    println!(
        "best L/D trimmed {best} (neutral elevator {neutral}) at alpha {} deg, speed {speed}, trim {trim:?}, \
         simulated glide ratio {ratio}",
        alpha.to_degrees()
    );
    assert!(
        (ratio - best).abs() / best < 0.10,
        "glide {ratio} vs trimmed polar {best}"
    );
}

#[test]
fn positive_roll_input_rolls_right() {
    let trim = solve(&trainer(), &TrimTarget::level(50.0, 1000.0)).expect("trim");
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        trainer(),
        Vec3::new(0.0, 1000.0, 0.0),
        trim.rotation(),
        trim.velocity(),
    )
    .expect("spawn");
    let input = AircraftInput {
        roll: 1.0,
        ..trim.input()
    };
    fly(&mut physics, &mut plane, input, 30);
    let state = plane.state(&physics).expect("state");
    let right_tip = state.rotation * Vec3::new(5.0, 0.0, 0.0);
    let left_tip = state.rotation * Vec3::new(-5.0, 0.0, 0.0);
    println!("bank {} rad, rates {:?}", state.bank, state.body_rates);
    assert!(state.bank > 0.05, "bank {}", state.bank);
    assert!(right_tip.y < left_tip.y);
    // Right roll is rotation about the forward axis (−Z): body rate z negative.
    assert!(state.body_rates.z < 0.0);
    // And left.
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        trainer(),
        Vec3::new(0.0, 1000.0, 0.0),
        trim.rotation(),
        trim.velocity(),
    )
    .expect("spawn");
    let input = AircraftInput {
        roll: -1.0,
        ..trim.input()
    };
    fly(&mut physics, &mut plane, input, 30);
    assert!(plane.state(&physics).expect("state").bank < -0.05);
}

#[test]
fn positive_pitch_and_yaw_inputs_raise_and_turn_the_nose_right() {
    let trim = solve(&trainer(), &TrimTarget::level(50.0, 1000.0)).expect("trim");
    let run = |input: AircraftInput| {
        let mut physics = world(false);
        let mut plane = Aircraft::spawn(
            &mut physics,
            trainer(),
            Vec3::new(0.0, 1000.0, 0.0),
            trim.rotation(),
            trim.velocity(),
        )
        .expect("spawn");
        fly(&mut physics, &mut plane, input, 20);
        plane.state(&physics).expect("state")
    };
    let pulled = run(AircraftInput {
        pitch: (trim.pitch_input + 0.3).min(1.0),
        ..trim.input()
    });
    assert!(pulled.pitch > trim.pitch_attitude + 0.01, "{pulled:?}");
    let yawed = run(AircraftInput {
        yaw: 1.0,
        ..trim.input()
    });
    assert!(yawed.heading > 0.005, "{yawed:?}");
}

/// Settles the trainer on the runway with the brakes set, then runs the take-off: full throttle,
/// brakes off, pitch 0.5 above 27 m/s. Returns the lift-off distance (m) from brake release, the
/// lift-off step, and the world digest after `steps` steps.
fn take_off(steps: usize) -> (Option<f32>, Option<usize>, u64) {
    let mut physics = world(true);
    let mut plane = Aircraft::spawn(
        &mut physics,
        trainer(),
        Vec3::new(0.0, 1.25, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn");
    fly(
        &mut physics,
        &mut plane,
        AircraftInput {
            brakes: 1.0,
            ..AircraftInput::default()
        },
        120,
    );
    let start = plane.state(&physics).expect("state").translation;
    let env = AeroEnvironment::default();
    let (mut lift_off, mut lift_step, mut airborne) = (None, None, 0);
    for i in 0..steps {
        let state = plane.state(&physics).expect("state");
        let pitch = if state.air.airspeed > 27.0 { 0.5 } else { 0.0 };
        let input = AircraftInput {
            throttle: 1.0,
            pitch,
            ..AircraftInput::default()
        };
        plane
            .update_with_layers(&mut physics, input, &env, DT, None)
            .expect("update");
        step(&mut physics);
        let state = plane.state(&physics).expect("state");
        if plane.gear().iter().all(|g| !g.grounded) {
            airborne += 1;
            if airborne == 30 && lift_off.is_none() {
                lift_step = Some(i - 29);
                lift_off = Some((start.z - state.translation.z) - 29.0 * DT * state.linear_velocity.length());
            }
        } else {
            airborne = 0;
        }
    }
    (lift_off, lift_step, physics.state_digest())
}

#[test]
fn the_take_off_run_is_deterministic_and_in_range() {
    let (distance, step_a, digest_a) = take_off(1500);
    let (distance_b, step_b, digest_b) = take_off(1500);
    println!("lift-off after {distance:?} m at step {step_a:?}; digest {digest_a:#018x}");
    assert_eq!(digest_a, digest_b);
    assert_eq!(step_a, step_b);
    assert_eq!(distance.map(f32::to_bits), distance_b.map(f32::to_bits));
    let distance = distance.expect("the plane left the ground");
    assert!(
        (120.0..=500.0).contains(&distance),
        "lift-off distance {distance} m"
    );
}

/// The take-off scenario's world digest after 900 steps, captured on Linux x86_64 (ADR-3374). Rapier's
/// floats go through libm, so the number is per target, like the determinism matrix.
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    not(feature = "physics-cross-platform-determinism")
))]
const TAKE_OFF_PIN: u64 = 0xb828_c99b_6e9f_ce06;

#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    not(feature = "physics-cross-platform-determinism")
))]
#[test]
fn the_take_off_digest_is_pinned() {
    let (_, _, digest) = take_off(900);
    assert_eq!(digest, TAKE_OFF_PIN, "take-off digest is {digest:#018x}");
}

/// The take-off digest with `physics-cross-platform-determinism` on (rapier's `enhanced-determinism`
/// float path, ADR-10139). That path gives every target the same bits, so this pin has no target
/// gate: the x86-64 Linux, Windows, macOS aarch64 and Steam Deck legs all check it.
#[cfg(feature = "physics-cross-platform-determinism")]
const TAKE_OFF_PIN_ENHANCED: u64 = 0x7f40_5c6a_df45_eb31;

#[cfg(feature = "physics-cross-platform-determinism")]
#[test]
fn the_take_off_digest_is_pinned_with_enhanced_determinism() {
    let (_, _, digest) = take_off(900);
    assert_eq!(
        digest, TAKE_OFF_PIN_ENHANCED,
        "enhanced-determinism take-off digest is {digest:#018x}"
    );
}

#[test]
fn a_parked_plane_settles_without_drifting() {
    for brakes in [1.0, 0.0] {
        let mut physics = world(true);
        let mut plane = Aircraft::spawn(
            &mut physics,
            trainer(),
            Vec3::new(0.0, 1.3, 0.0),
            Quat::IDENTITY,
            Vec3::ZERO,
        )
        .expect("spawn");
        let input = AircraftInput {
            brakes,
            ..AircraftInput::default()
        };
        fly(&mut physics, &mut plane, input, 300);
        let settled = plane.state(&physics).expect("state");
        fly(&mut physics, &mut plane, input, 600);
        let later = plane.state(&physics).expect("state");
        let drift = later.translation - settled.translation;
        println!(
            "brakes {brakes}: settled at {:?}, drift {drift:?}",
            settled.translation
        );
        assert_eq!(later.grounded_gear, 3);
        assert!(drift.length() < 2.0e-3, "drifted {drift:?}");
        assert!(later.linear_velocity.length() < 1.0e-2, "{later:?}");
        assert!(settled.pitch.abs() < 0.05, "{settled:?}");
    }
}

#[test]
fn zero_airspeed_gives_no_nan() {
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        trainer(),
        Vec3::new(0.0, 100.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn");
    let input = AircraftInput {
        throttle: 1.0,
        pitch: 1.0,
        roll: -1.0,
        yaw: 1.0,
        flaps: 1.0,
        brakes: 1.0,
    };
    let env = AeroEnvironment::default();
    plane
        .update_with_layers(&mut physics, input, &env, DT, None)
        .expect("update");
    let state = plane.state(&physics).expect("state");
    assert_eq!(state.air.alpha, 0.0);
    assert_eq!(state.air.airspeed, 0.0);
    assert!(state.cl == 0.0 && state.cd == 0.0);
    // Moving with the wind: zero airspeed again.
    let wind = AeroEnvironment {
        wind: Vec3::new(0.0, 0.0, -20.0),
        ..AeroEnvironment::default()
    };
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        trainer(),
        Vec3::new(0.0, 100.0, 0.0),
        Quat::IDENTITY,
        Vec3::new(0.0, 0.0, -20.0),
    )
    .expect("spawn");
    for _ in 0..120 {
        plane
            .update_with_layers(&mut physics, input, &wind, DT, None)
            .expect("update");
        step(&mut physics);
        let state = plane.state(&physics).expect("state");
        assert!(
            state.translation.is_finite() && state.linear_velocity.is_finite(),
            "{state:?}"
        );
        assert!(state.air.alpha.is_finite() && state.air.beta.is_finite() && state.cl.is_finite());
        assert!(plane.surfaces().iter().all(|s| s.force.is_finite()));
    }
}

#[test]
fn a_high_angle_of_attack_sets_the_stall_flag() {
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        trainer(),
        Vec3::new(0.0, 500.0, 0.0),
        Quat::from_rotation_x(25.0_f32.to_radians()),
        Vec3::new(0.0, 0.0, -30.0),
    )
    .expect("spawn");
    fly(&mut physics, &mut plane, AircraftInput::default(), 1);
    let stalled = plane.state(&physics).expect("state");
    assert!(stalled.stalled, "{stalled:?}");
    assert!(stalled.air.alpha > 20.0_f32.to_radians());
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        trainer(),
        Vec3::new(0.0, 500.0, 0.0),
        Quat::from_rotation_x(10.0_f32.to_radians()),
        Vec3::new(0.0, 0.0, -30.0),
    )
    .expect("spawn");
    fly(&mut physics, &mut plane, AircraftInput::default(), 1);
    let flying = plane.state(&physics).expect("state");
    assert!(!flying.stalled);
    assert!(stalled.cl < flying.cl, "{} vs {}", stalled.cl, flying.cl);
}

#[test]
fn bad_steps_and_poses_are_named() {
    let mut physics = world(false);
    assert_eq!(
        Aircraft::spawn(
            &mut physics,
            trainer(),
            Vec3::new(f32::NAN, 0.0, 0.0),
            Quat::IDENTITY,
            Vec3::ZERO
        )
        .map(|_| ())
        .map_err(|e| e.code()),
        Err("aircraft_invalid_pose")
    );
    let mut plane =
        Aircraft::spawn(&mut physics, trainer(), Vec3::ZERO, Quat::IDENTITY, Vec3::ZERO).expect("spawn");
    let env = AeroEnvironment::default();
    assert_eq!(
        plane
            .update_with_layers(&mut physics, AircraftInput::default(), &env, 0.0, None)
            .map_err(|e| e.code()),
        Err("aircraft_invalid_time_step")
    );
    let body = plane.chassis();
    physics.remove_body(body);
    assert_eq!(
        plane
            .update_with_layers(&mut physics, AircraftInput::default(), &env, DT, None)
            .map_err(|e| e.code()),
        Err("aircraft_chassis_missing")
    );
}

/// Prints a trimmed level flight every 2 s (hand-run: `--ignored --nocapture`).
#[test]
#[ignore = "diagnostic print, no assertions"]
fn print_the_trimmed_flight() {
    let trim = solve(&trainer(), &TrimTarget::level(50.0, 1000.0)).expect("trim");
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        trainer(),
        Vec3::new(0.0, 1000.0, 0.0),
        trim.rotation(),
        trim.velocity(),
    )
    .expect("spawn");
    let env = AeroEnvironment::default();
    for i in 0..3600 {
        plane
            .update_with_layers(&mut physics, trim.input(), &env, DT, None)
            .expect("update");
        if i < 3 || i % 120 == 0 {
            let s = plane.state(&physics).expect("state");
            let l = plane.loads();
            let net = l.aero_force + l.thrust_force + GRAVITY * 1000.0;
            println!(
                "trace {i:4} y {:9.4} vy {:8.5} V {:8.4} pitch {:8.5} alpha {:8.5} q {:9.6} net {:?} torque {:?}",
                s.translation.y,
                s.linear_velocity.y,
                s.linear_velocity.length(),
                s.pitch.to_degrees(),
                s.air.alpha.to_degrees(),
                s.body_rates.x,
                net,
                l.torque
            );
        }
        step(&mut physics);
    }
}

/// FNV-1a over the bits of every load, surface state and thrust of `config` on a grid of states.
fn loads_digest(config: &AircraftConfig) -> u64 {
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let mut mix = |value: f32| {
        for byte in value.to_bits().to_le_bytes() {
            digest = (digest ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let env = AeroEnvironment {
        wind: Vec3::new(2.0, 0.0, -1.0),
        ..AeroEnvironment::default()
    };
    for i in 0..240_u8 {
        let t = f32::from(i);
        let kin = Kinematics {
            rotation: quat_normalize(Quat::from_xyzw(
                0.01 * (t % 17.0) - 0.05,
                0.02,
                0.003 * (t % 29.0),
                1.0,
            )),
            center_of_mass: Vec3::new(t, 40.0 * t, -3.0 * t),
            linear_velocity: Vec3::new(0.1 * (t % 11.0), 3.0 - 0.3 * (t % 23.0), -1.3 * t),
            angular_velocity: Vec3::new(0.02 * (t % 7.0), -0.03 * (t % 5.0), 0.1 * (t % 3.0)),
        };
        let input = AircraftInput {
            pitch: 0.1 * (t % 13.0) - 0.6,
            roll: 0.1 * (t % 19.0) - 0.9,
            yaw: 0.2 * (t % 9.0) - 0.8,
            throttle: 0.05 * (t % 21.0),
            flaps: 0.25 * (t % 5.0),
            ..AircraftInput::default()
        };
        let mut surfaces = vec![SurfaceState::default(); config.surfaces.len()];
        let mut thrusts = vec![0.0; config.engines.len()];
        let loads = evaluate_loads(config, &kin, &input, &env, &mut surfaces, &mut thrusts);
        for v in [loads.aero_force, loads.thrust_force, loads.torque] {
            v.to_array().into_iter().for_each(&mut mix);
        }
        [loads.cl, loads.cd, f32::from(u8::from(loads.stalled))]
            .into_iter()
            .for_each(&mut mix);
        for s in &surfaces {
            [
                s.alpha,
                s.deflection,
                s.coefficients.cl,
                s.coefficients.cd,
                s.coefficients.cm,
                s.dynamic_pressure,
                s.lift,
                s.drag,
            ]
            .into_iter()
            .for_each(&mut mix);
            s.force.to_array().into_iter().for_each(&mut mix);
        }
        thrusts.into_iter().for_each(&mut mix);
    }
    digest
}

/// The digest of [`loads_digest`] for the trainer, recorded from the model without any effect.
const PLAIN_LOADS_PIN: u64 = 0x49ab_7c1a_e3be_2127;

/// With every effect off the loads are the plain model's, bit for bit.
#[test]
fn effects_off_is_bit_identical() {
    let digest = loads_digest(&trainer());
    assert_eq!(digest, PLAIN_LOADS_PIN, "plain loads digest is {digest:#018x}");
}

/// A one-step evaluation of `config` flying level along −Z at `speed`, nose up by `alpha`.
struct Sample {
    loads: Loads,
    surfaces: Vec<SurfaceState>,
    report: EffectReport,
}

fn sample(
    config: &AircraftConfig,
    speed: f32,
    alpha: f32,
    throttle: f32,
    ground_height: Option<f32>,
    state: &mut EffectState,
) -> Sample {
    config.validate().expect("valid");
    let kin = Kinematics {
        center_of_mass: Vec3::ZERO,
        rotation: Quat::from_rotation_x(alpha),
        linear_velocity: Vec3::new(0.0, 0.0, -speed),
        angular_velocity: Vec3::ZERO,
    };
    let input = AircraftInput {
        throttle,
        ..AircraftInput::default()
    };
    let step = EffectStep {
        dt: DT,
        ground_height,
    };
    let mut surfaces = vec![SurfaceState::default(); config.surfaces.len()];
    let mut thrusts = vec![0.0; config.engines.len()];
    let mut report = EffectReport::default();
    let loads = evaluate_effects(
        config,
        &kin,
        &input,
        &AeroEnvironment::default(),
        &step,
        state,
        &mut surfaces,
        &mut thrusts,
        &mut report,
    );
    Sample {
        loads,
        surfaces,
        report,
    }
}

fn close(value: f32, expected: f32, relative: f32, what: &str) {
    assert!(
        (value - expected).abs() <= relative * expected.abs(),
        "{what}: {value}, expected {expected} within {relative}"
    );
}

/// The trainer with every effect on.
fn all_effects() -> AircraftConfig {
    let mut config = trainer();
    config.effects = AeroEffects {
        downwash: Some(Downwash::default()),
        ground_effect: true,
        compressibility: Some(Compressibility::default()),
        stall_hysteresis: Some(StallHysteresis::default()),
    };
    config.engines[0].propeller = Some(PropellerEffects::default());
    config
}

/// The effects' code with every correction neutral gives the plain model's loads: the two code paths
/// cannot drift apart unseen.
#[test]
fn neutral_effects_match_the_plain_model() {
    let plain = trainer();
    let mut neutral = trainer();
    neutral.effects.downwash = Some(Downwash { factor: 0.0 });
    for step in -30_i8..=30 {
        let alpha = f32::from(step).to_radians();
        let mut state = EffectState::default();
        let a = sample(&plain, 45.0, alpha, 0.7, None, &mut state);
        let b = sample(&neutral, 45.0, alpha, 0.7, None, &mut EffectState::default());
        let kin = Kinematics {
            center_of_mass: Vec3::ZERO,
            rotation: Quat::from_rotation_x(alpha),
            linear_velocity: Vec3::new(0.0, 0.0, -45.0),
            angular_velocity: Vec3::ZERO,
        };
        let input = AircraftInput {
            throttle: 0.7,
            ..AircraftInput::default()
        };
        let mut surfaces = vec![SurfaceState::default(); 4];
        let expected = evaluate_loads(
            &plain,
            &kin,
            &input,
            &AeroEnvironment::default(),
            &mut surfaces,
            &mut [0.0],
        );
        for loads in [a.loads, b.loads] {
            let force = expected.aero_force.length().max(1.0);
            assert!((loads.aero_force - expected.aero_force).length() < 1.0e-4 * force);
            assert!((loads.torque - expected.torque).length() < 1.0e-4 * force);
            assert_eq!(loads.stalled, expected.stalled, "at {step} degrees");
        }
    }
}

/// Far-field lifting-line downwash: `ε = 2·CL/(π·AR)` (R. C. Nelson, *Flight Stability and Automatic
/// Control*, § 2.3). Worked value: CL 0.5 at aspect ratio 8 gives 2 · 0.5 / (π · 8) = 0.039 789 rad =
/// 2.28°. The tail meets a change `l/V` later, in whole steps.
#[test]
fn tail_sees_wing_downwash() {
    close(far_field_downwash(0.5, 8.0), 0.039_789, 1.0e-4, "worked value");
    let mut config = trainer();
    let plain = sample(&config, 50.0, 0.05, 0.0, None, &mut EffectState::default());
    config.effects.downwash = Some(Downwash::default());
    let mut state = EffectState::default();
    let settled = sample(&config, 50.0, 0.05, 0.0, None, &mut state);
    let wing = settled.surfaces[0].coefficients.cl;
    let ar = config.surfaces[0].effective_aspect_ratio();
    let expected = 2.0 * wing / (std::f32::consts::PI * ar);
    close(
        settled.report.surfaces[2].downwash,
        expected,
        0.01,
        "downwash at the tail",
    );
    let drop = plain.surfaces[2].alpha - settled.surfaces[2].alpha;
    close(drop, expected, 0.01, "loss of angle of attack");
    assert_eq!(
        settled.surfaces[0], plain.surfaces[0],
        "the wing does not feel its own downwash"
    );

    // 4.45 m from the wing's quarter chord to the tail's at 50 m/s is 0.089 s: 5 steps of 1/60 s.
    let length = config.surfaces[2].position.z - config.surfaces[0].position.z;
    let delay = (length / 50.0 / DT).round() as u32;
    assert_eq!(delay, 5);
    assert_eq!(settled.report.downwash_delay_steps, delay);
    for age in 0..=delay {
        let pulled_up = sample(&config, 50.0, 0.10, 0.0, None, &mut state);
        let (tail, now) = (
            pulled_up.report.surfaces[2].downwash,
            pulled_up.report.wing_downwash,
        );
        assert!(now > 1.2 * expected);
        if age < delay {
            close(tail, expected, 0.01, "the old downwash is still at the tail");
        } else {
            assert_eq!(tail.to_bits(), now.to_bits(), "the new downwash has arrived");
        }
    }
}

/// Published reductions of induced drag close to the ground: 47.6 % at a height of a tenth of the span,
/// 23.5 % at a quarter and 1.4 % at one span (FAA *Pilot's Handbook of Aeronautical Knowledge*, "Ground
/// Effect"; H. H. Hurt, *Aerodynamics for Naval Aviators*). C. Wieselsberger, NACA TM-77, gives
/// `(1 − 1.32 h/b)/(1.05 + 7.4 h/b)` for 1/15 < h/b < 1/4.
#[test]
fn ground_effect_cuts_induced_drag() {
    for (ratio, reduction) in [(0.1, 0.476), (0.25, 0.235), (1.0, 0.014)] {
        let factor = ground_factor(ratio);
        assert!(
            (factor - reduction).abs() < 0.015,
            "{ratio}: {factor}, {reduction}"
        );
    }
    for ratio in [0.1_f32, 0.15, 0.2, 0.25] {
        let image = (1.0 - 1.32 * ratio) / (1.05 + 7.4 * ratio);
        assert!((ground_factor(ratio) - image).abs() < 0.03, "{ratio}: {image}");
    }
    assert_eq!(ground_factor(2.0), 0.0);
    assert_eq!(ground_factor(f32::NAN), 0.0);
    assert_eq!(ground_factor(-1.0), ground_factor(0.0));

    let mut config = trainer();
    config.effects.ground_effect = true;
    let free = sample(&config, 40.0, 0.06, 0.0, None, &mut EffectState::default());
    let low = sample(&config, 40.0, 0.06, 0.0, Some(1.2), &mut EffectState::default());
    let induced = |s: &Sample| {
        let c = s.surfaces[0].coefficients;
        (c.cd - config.surfaces[0].cd0) / (c.cl * c.cl)
    };
    let factor = low.report.surfaces[0].ground_factor;
    assert!(factor > 0.3, "wing at under a fifth of its span: {factor}");
    close(
        induced(&low) / induced(&free),
        1.0 - factor,
        1.0e-3,
        "induced drag at one lift",
    );
    assert!(low.surfaces[0].coefficients.cl > 1.02 * free.surfaces[0].coefficients.cl);
    assert_eq!(low.report.surfaces[3].ground_factor, 0.0, "the fin has no image");

    // In a world: the ray finds the runway under the plane and nothing at altitude.
    let report_at = |height: f32| {
        let mut physics = world(true);
        let at = Vec3::new(0.0, height, 0.0);
        let mut plane = Aircraft::spawn(
            &mut physics,
            config.clone(),
            at,
            Quat::IDENTITY,
            Vec3::NEG_Z * 40.0,
        )
        .expect("spawn");
        step(&mut physics);
        fly(&mut physics, &mut plane, AircraftInput::default(), 1);
        *plane.effect_report()
    };
    let near = report_at(3.0);
    assert!((near.ground_height.expect("runway below") - 3.0).abs() < 0.05);
    assert!(near.surfaces[0].ground_factor > 0.1);
    assert_eq!(report_at(300.0).ground_height, None);
}

/// Shaft torque is power over shaft speed. Worked value: 120 kW at 2400 rpm (251.327 rad/s) is
/// 477.46 N·m. A propeller turning clockwise seen from behind rolls the airframe left (FAA *Pilot's
/// Handbook of Aeronautical Knowledge*, "Torque Reaction").
#[test]
fn prop_torque_rolls_the_airframe() {
    let mut config = trainer();
    let plain = sample(&config, 40.0, 0.0, 1.0, None, &mut EffectState::default());
    let only_torque = PropellerEffects {
        slipstream: false,
        gyroscopic: false,
        ..PropellerEffects::default()
    };
    config.engines[0].propeller = Some(only_torque);
    let right_handed = sample(&config, 40.0, 0.0, 1.0, None, &mut EffectState::default());
    // A left roll is a turn about +Z (forward is −Z).
    close(
        right_handed.report.engines[0].reaction_torque.z,
        477.46,
        1.0e-3,
        "torque",
    );
    close(
        right_handed.loads.torque.z - plain.loads.torque.z,
        477.46,
        1.0e-2,
        "roll",
    );
    config.engines[0].propeller = Some(PropellerEffects {
        clockwise: false,
        ..only_torque
    });
    let left_handed = sample(&config, 40.0, 0.0, 1.0, None, &mut EffectState::default());
    close(
        left_handed.loads.torque.z - plain.loads.torque.z,
        -477.46,
        1.0e-2,
        "other hand",
    );
    let idle = sample(&config, 40.0, 0.0, 0.0, None, &mut EffectState::default());
    assert_eq!(idle.report.engines[0].reaction_torque, Vec3::ZERO);

    // Flown: hands off at full power, the left wing goes down.
    config.engines[0].propeller = Some(only_torque);
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        config,
        Vec3::Y * 500.0,
        Quat::IDENTITY,
        Vec3::NEG_Z * 45.0,
    )
    .expect("spawn");
    let full = AircraftInput {
        throttle: 1.0,
        ..AircraftInput::default()
    };
    fly(&mut physics, &mut plane, full, 30);
    let state = plane.state(&physics).expect("state");
    assert!((state.rotation * Vec3::X).y > 0.001, "the right wing rises");
}

/// Actuator-disc momentum theory (H. Glauert, *Airplane Propellers*): at rest the disc adds
/// `√(T/(2ρA))`. Worked value: 2600 N on a 0.95 m disc at sea level is 19.346 m/s, and twice that far
/// behind. The thrust equals `ρ·A·(V + v)·2v` at any speed.
#[test]
fn the_slipstream_carries_the_thrust_momentum() {
    let area = std::f32::consts::PI * 0.95 * 0.95;
    close(induced_speed(2600.0, 0.0, 1.225, 0.95), 19.346, 1.0e-3, "static");
    let v = induced_speed(1900.0, 50.0, 1.225, 0.95);
    close(1.225 * area * (50.0 + v) * 2.0 * v, 1900.0, 1.0e-3, "momentum");
    assert_eq!(induced_speed(0.0, 50.0, 1.225, 0.95), 0.0);

    let mut config = trainer();
    let plain = sample(&config, 25.0, 0.1, 1.0, None, &mut EffectState::default());
    config.engines[0].propeller = Some(PropellerEffects {
        torque: false,
        gyroscopic: false,
        ..PropellerEffects::default()
    });
    let washed = sample(&config, 25.0, 0.1, 1.0, None, &mut EffectState::default());
    let disc = washed.report.engines[0].induced_speed;
    let tail = washed.report.surfaces[2];
    assert!(tail.slipstream_fraction > 0.2 && tail.slipstream_fraction < 0.8);
    assert!(tail.slipstream_speed > 1.9 * disc && tail.slipstream_speed < 2.0 * disc);
    assert!(washed.surfaces[2].force.length() > plain.surfaces[2].force.length());
    // The two wing panels are mirror images, so the slipstream adds no roll.
    assert_eq!(
        washed.report.surfaces[0].slipstream_fraction,
        washed.report.surfaces[1].slipstream_fraction
    );
    assert!((washed.loads.torque.z - plain.loads.torque.z).abs() < 1.0);
}

/// A spinning rotor's moment on its mount is `H × ω`. Worked value: 1.5 kg·m² at 2400 rpm turning at
/// 0.5 rad/s is 188.50 N·m. For a propeller turning clockwise seen from behind, raising the nose yaws
/// it right and yawing right pushes it down (FAA *Pilot's Handbook of Aeronautical Knowledge*,
/// "Gyroscopic Action").
#[test]
fn gyroscopic_moment_has_the_right_sign() {
    let mut config = trainer();
    let gyro = PropellerEffects {
        slipstream: false,
        torque: false,
        ..PropellerEffects::default()
    };
    config.engines[0].propeller = Some(gyro);
    let moment = |config: &AircraftConfig, angular_velocity: Vec3| {
        let kin = Kinematics {
            center_of_mass: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            linear_velocity: Vec3::NEG_Z * 40.0,
            angular_velocity,
        };
        let mut report = EffectReport::default();
        let _ = evaluate_effects(
            config,
            &kin,
            &AircraftInput::default(),
            &AeroEnvironment::default(),
            &EffectStep {
                dt: DT,
                ground_height: None,
            },
            &mut EffectState::default(),
            &mut [SurfaceState::default(); 4],
            &mut [0.0],
            &mut report,
        );
        report.engines[0].gyroscopic_moment
    };
    // Nose up is a turn about +X; nose right is a turn about −Y.
    let nose_up = moment(&config, Vec3::X * 0.5);
    close(nose_up.y, -188.50, 1.0e-3, "nose up yaws right");
    let nose_right = moment(&config, Vec3::NEG_Y * 0.5);
    close(nose_right.x, -188.50, 1.0e-3, "nose right pushes the nose down");
    assert!(
        moment(&config, Vec3::NEG_Z).length() < 1.0e-3,
        "a roll does not precess"
    );
    config.engines[0].propeller = Some(PropellerEffects {
        clockwise: false,
        ..gyro
    });
    close(
        moment(&config, Vec3::X * 0.5).y,
        188.50,
        1.0e-3,
        "the other hand yaws left",
    );
}

/// Prandtl-Glauert: `1/√(1 − M²)` is 1.25 at Mach 0.6 and 1.6667 at Mach 0.8 (the isentropic-flow
/// tables of NACA Report 1135 list the same √(1 − M²)). The drag rise is Lock's fourth-power law,
/// `20·(M − Mcr)⁴`, with the drag-rise Mach number where its slope is 0.1.
#[test]
fn mach_correction_is_bounded_through_mach_one() {
    let law = Compressibility {
        drag_rise_mach: 0.8,
        drag_rise_peak: 0.05,
    };
    close(1.0 / law.beta(0.6), 1.25, 1.0e-5, "Mach 0.6");
    close(1.0 / law.beta(0.8), 1.666_667, 1.0e-5, "Mach 0.8");
    // At the drag-rise Mach number: 20 · 0.107 722⁴ = 0.002 693, slope 80 · 0.107 722³ = 0.1.
    close(law.wave_drag(0.8), 0.002_693, 1.0e-3, "drag at the drag rise");
    let slope = (law.wave_drag(0.805) - law.wave_drag(0.795)) / 0.01;
    close(slope, 0.1, 0.01, "slope at the drag rise");

    let mut config = trainer();
    config.effects.compressibility = Some(law);
    let sound = (1.4_f32 * 287.052_87 * 288.15).sqrt();
    let mut last_drag = 0.0;
    for percent in 0..=300_u16 {
        let mach = f32::from(percent) / 100.0;
        let flight = sample(
            &config,
            mach * sound,
            0.02,
            0.0,
            None,
            &mut EffectState::default(),
        );
        assert!(flight.loads.aero_force.is_finite() && flight.loads.torque.is_finite());
        let wing = flight.report.surfaces[0];
        assert!(
            wing.compressibility_factor <= 1.666_668,
            "{mach}: {}",
            wing.compressibility_factor
        );
        assert!((last_drag..=0.05).contains(&wing.wave_drag));
        last_drag = wing.wave_drag;
    }
    assert_eq!(last_drag, 0.05);
    // The slope of a finite wing: 2π·AR/(β·AR + 2).
    let slope_at = |mach: f32| {
        let cl = |alpha: f32| {
            let flight = sample(
                &config,
                mach * sound,
                alpha,
                0.0,
                None,
                &mut EffectState::default(),
            );
            (
                flight.surfaces[0].coefficients.cl,
                flight.surfaces[0].coefficients.alpha_effective,
            )
        };
        let ((a, x), (b, y)) = (cl(0.0), cl(0.02));
        (b - a) / (y - x)
    };
    let ar = config.surfaces[0].effective_aspect_ratio();
    close(
        slope_at(0.6) / slope_at(0.0001),
        (ar + 2.0) / (0.8 * ar + 2.0),
        0.01,
        "finite wing",
    );
}

/// Airfoils that stall by separation reattach only after the angle of attack falls well below the stall
/// angle (T. J. Mueller, "The influence of laminar separation and transition on low Reynolds number
/// airfoil hysteresis", *J. Aircraft* 22(9), 1985). The two angles here are the configuration's own.
#[test]
fn stall_reattaches_later_than_it_separates() {
    let mut config = trainer();
    config.effects.stall_hysteresis = Some(StallHysteresis { margin_deg: 4.0 });
    let stall = config.surfaces[0].stall_angle_deg;
    let mut state = EffectState::default();
    let mut lift = |tenths: i16| {
        let geometric = f32::from(tenths) / 10.0 - config.surfaces[0].incidence_deg;
        let flight = sample(&config, 40.0, geometric.to_radians(), 0.0, None, &mut state);
        (
            flight.report.surfaces[0].separated,
            flight.surfaces[0].coefficients.cl,
        )
    };
    let tenths = |deg: f32| (deg * 10.0).round() as i16;
    let (reattach, separate, top) = (tenths(stall - 4.0), tenths(stall), tenths(stall + 3.0));
    let up: Vec<_> = (0..=top).map(&mut lift).collect();
    let down: Vec<_> = (0..=top).rev().map(&mut lift).collect();
    let at = |deg10: i16| usize::try_from(deg10).expect("not negative");
    let down_at = |deg10: i16| down[at(top - deg10)];
    // One tenth of a degree on each side keeps the comparisons off the switching angles.
    assert!(!up[at(separate - 1)].0 && up[at(separate + 1)].0);
    assert!(down_at(reattach + 1).0 && !down_at(reattach - 1).0);
    let middle = tenths(stall - 2.0);
    assert!(!up[at(middle)].0 && down_at(middle).0);
    assert!(down_at(middle).1 < up[at(middle)].1, "the way down has less lift");
    // On the way down the lift joins the attached curve without a jump.
    assert!((down_at(reattach + 1).1 - down_at(reattach - 1).1).abs() < 0.05);
    assert_eq!(down_at(reattach - 1), up[at(reattach - 1)]);
}

/// The trim solver settles with every effect on, and the plane then flies its solution level.
#[test]
fn trim_converges_with_effects_on() {
    let config = all_effects();
    for (speed, altitude) in [(35.0, 0.0), (50.0, 1000.0), (55.0, 2500.0)] {
        solve(&config, &TrimTarget::level(speed, altitude)).expect("level");
        solve(&config, &TrimTarget::glide(speed, altitude)).expect("glide");
    }
    // 60 m/s at 2500 m is past the trainer's level top speed, with the effects (102 % throttle) and
    // without (103 %): the solver still converges there and names the throttle. A glide needs none.
    solve(&config, &TrimTarget::glide(60.0, 2500.0)).expect("glide");
    for (config, needed) in [(&config, 1.021), (&trainer(), 1.031)] {
        let error = solve(config, &TrimTarget::level(60.0, 2500.0)).expect_err("too fast");
        let AeroError::TrimUnreachable {
            control: "throttle",
            value,
        } = error
        else {
            panic!("{error:?}");
        };
        close(value, needed, 2.0e-3, "throttle needed");
    }
    let plain = solve(&trainer(), &TrimTarget::level(50.0, 1000.0)).expect("plain");
    let trim = solve(&config, &TrimTarget::level(50.0, 1000.0)).expect("trim");
    assert_ne!(plain, trim, "the effects change the trim");
    // Torque and the slipstream act in roll and yaw, which a longitudinal trim leaves alone: fly without.
    let mut config = config;
    config.engines[0].propeller = Some(PropellerEffects {
        torque: false,
        gyroscopic: false,
        ..PropellerEffects::default()
    });
    let trim = solve(&config, &TrimTarget::level(50.0, 1000.0)).expect("trim");
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        config,
        Vec3::Y * 1000.0,
        trim.rotation(),
        trim.velocity(),
    )
    .expect("spawn");
    fly(&mut physics, &mut plane, trim.input(), 1200);
    let state = plane.state(&physics).expect("state");
    assert!(
        (state.translation.y - 1000.0).abs() < 2.0,
        "{:?}",
        state.translation
    );
    assert!((state.linear_velocity.length() - 50.0).abs() < 0.5);
}

/// A restored aircraft flies on with the same bits: the downwash on its way to the tail and the
/// separation flags come back too.
#[test]
fn aircraft_snapshot_restores_effect_state() {
    let mut physics = world(false);
    let mut plane = Aircraft::spawn(
        &mut physics,
        all_effects(),
        Vec3::Y * 800.0,
        Quat::IDENTITY,
        Vec3::NEG_Z * 40.0,
    )
    .expect("spawn");
    let pull = AircraftInput {
        pitch: 1.0,
        roll: 0.1,
        throttle: 0.8,
        ..AircraftInput::default()
    };
    let mut steps = 0;
    while !plane.effect_state().separated(0) {
        fly(&mut physics, &mut plane, pull, 1);
        steps += 1;
        assert!(steps < 600, "the pull-up never stalled the wing");
    }
    let saved = plane.snapshot(&physics).expect("snapshot");
    assert_eq!(saved.effects, *plane.effect_state());
    assert!(saved.effects.separated(0));
    assert_ne!(saved.effects.past_downwash(0), saved.effects.past_downwash(10));
    let relax = AircraftInput {
        throttle: 0.8,
        ..AircraftInput::default()
    };
    let mut run = |plane: &mut Aircraft| {
        let mut bits = Vec::new();
        for _ in 0..90 {
            fly(&mut physics, plane, relax, 1);
            let end = plane.snapshot(&physics).expect("snapshot");
            bits.push((
                end.translation.to_array().map(f32::to_bits),
                end.rotation.to_array().map(f32::to_bits),
                end.linear_velocity.to_array().map(f32::to_bits),
                end.angular_velocity.to_array().map(f32::to_bits),
                end.effects,
            ));
        }
        plane.restore(&mut physics, &saved).expect("restore");
        assert_eq!(plane.snapshot(&physics).expect("snapshot"), saved);
        bits
    };
    let first = run(&mut plane);
    let second = run(&mut plane);
    assert!(first == second, "the restored flight differs");

    let mut other = saved.clone();
    other.linear_velocity.x = f32::NAN;
    let refused = plane.restore(&mut physics, &other).expect_err("not finite");
    assert_eq!(refused.code(), "aircraft_invalid_pose");
}

/// A file from before the effects or the outer shape loads as the same aircraft and migrates by its
/// version number alone.
#[test]
fn old_aircraft_file_migrates() {
    let old = "// my plane\n(format_version: 1, name: \"old\", config: (mass: 900.0))\n";
    let read = AircraftAsset::from_ron(old).expect("v1 reads");
    assert_eq!(read.format_version, 2);
    assert_eq!(read.config.mass, 900.0);
    assert!(!read.config.has_effects());
    let text = migrate_aircraft(old).expect("migrates");
    assert_eq!(text, old.replace("format_version: 1", "format_version: 2"));
    assert_eq!(migrate_aircraft(&text).expect("current"), text);
    assert_eq!(aircraft_migration_sources(), [1]);
    let mixed = "(format_version: 1, name: \"x\", config: (effects: (ground_effect: true)))";
    assert_eq!(
        AircraftAsset::from_ron(mixed)
            .expect_err("v2 field in a v1 file")
            .code(),
        "aircraft_parse"
    );
    assert!(AircraftAsset::from_ron(&mixed.replace("version: 1", "version: 2")).is_ok());

    let asset = AircraftAsset {
        config: all_effects(),
        ..AircraftAsset::default()
    };
    let back = AircraftAsset::from_ron(&asset.to_ron().expect("write")).expect("read");
    assert_eq!(back, asset);
}

/// Every field of an effect is range-checked under its own name.
#[test]
fn bad_effects_are_named() {
    let bad = |edit: &dyn Fn(&mut AircraftConfig), field: &str| {
        let mut config = all_effects();
        edit(&mut config);
        let error = config.validate().expect_err(field);
        assert!(error.to_string().contains(field), "{error}");
        assert_eq!(error.code(), "aircraft_invalid_config");
    };
    all_effects().validate().expect("valid");
    bad(
        &|c| c.effects.downwash = Some(Downwash { factor: f32::NAN }),
        "effects.downwash.factor",
    );
    bad(
        &|c| {
            c.effects.compressibility = Some(Compressibility {
                drag_rise_mach: 1.0,
                ..Compressibility::default()
            });
        },
        "effects.compressibility.drag_rise_mach",
    );
    bad(
        &|c| c.effects.stall_hysteresis = Some(StallHysteresis { margin_deg: 30.0 }),
        "effects.stall_hysteresis.margin_deg",
    );
    bad(
        &|c| {
            c.engines[0].propeller = Some(PropellerEffects {
                rpm: 0.0,
                ..PropellerEffects::default()
            });
        },
        "engines[0].propeller.rpm",
    );
    bad(
        &|c| c.engines[0].model = ThrustModel::Jet { speed_lapse: 0.3 },
        "engines[0].propeller",
    );
}

/// The digest of [`loads_digest`] with every effect on, one value on every target.
const EFFECTS_LOADS_PIN: u64 = 0x279d_e030_f049_2538;

#[test]
fn the_effects_loads_are_pinned() {
    let digest = loads_digest(&all_effects());
    assert_eq!(digest, EFFECTS_LOADS_PIN, "effects digest is {digest:#018x}");
}
