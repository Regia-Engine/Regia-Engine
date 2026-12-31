// SPDX-License-Identifier: MPL-2.0
//! Drive, turn, brake and suspension-travel goldens for the facade ray-cast vehicle.
//!
//! One scripted run on a flat plane: 300 settle steps, 120 full-throttle steps, 90 steered
//! steps at part throttle, then 180 brake steps. The facade steps the Regia solver. Bit pins
//! are the Strict `phys_v2` digests (ADR-15624). The rapier stepper pins were retired with that
//! stepper (ADR-15726). Two runs of the same script match.
use regia_core::math::{Quat, Vec3};
use regia_physics::vehicle::{Vehicle, VehicleConfig, VehicleInput};
use regia_physics::{BodyDescriptor, ColliderDescriptor, PhysicsWorld};

/// The fixed step every test runs at.
const DT: f32 = 1.0 / 60.0;
/// Gravity used by the bare-world helper (the engine default).
const GRAVITY: Vec3 = Vec3::new(0.0, -9.81, 0.0);
/// phys_v2 Strict digest pins: settle, drive, turn, brake. Identical on every architecture
/// with `physics-cross-platform-determinism` (`glam/scalar-math`), and on x86_64 SSE2
/// (ADR-15624, ADR-15669, ADR-15671).
const PHYS_V2_PINS: [u64; 4] = [
    0x5170_feb4_1aeb_3dd7,
    0xdd28_4ca9_f1c7_24ed,
    0xc49e_8944_88a1_0627,
    0xdef2_a09a_9556_44df,
];
/// phys_v2 Strict digest pins on aarch64 with `glam` NEON SIMD active (without
/// `physics-cross-platform-determinism`): `settle` and `drive` match `PHYS_V2_PINS`, while
/// `turn` and `brake` differ in the last bits from NEON `vfmsq_f32` in `glam::Vec3A::cross`
/// inside rapier's controller (ADR-15671).
const PHYS_V2_AARCH64_SIMD_PINS: [u64; 4] = [
    0x5170_feb4_1aeb_3dd7,
    0xdd28_4ca9_f1c7_24ed,
    0xacce_4b9a_790f_6074,
    0x8a80_b498_ed48_6f6e,
];
/// Steps the selected backend once.
fn step(physics: &mut PhysicsWorld) {
    physics.step_simulation(GRAVITY, DT);
}
/// Adds a fixed box whose top face is at y = 0.
fn ground_box(physics: &mut PhysicsWorld, half_x: f32, half_z: f32) {
    let body = physics.spawn_body(&BodyDescriptor::static_body().with_translation(Vec3::new(0.0, -0.5, 0.0)));
    physics.spawn_collider(&ColliderDescriptor::cuboid(half_x, 0.5, half_z), Some(body));
}
/// Height the default car's chassis centre rests at.
fn rest_height(config: &VehicleConfig) -> f32 {
    let wheel = &config.wheels[0];
    let wheels = config.wheels.len() as f32;
    let compression = GRAVITY.length() / (wheels * wheel.suspension_stiffness);
    -wheel.position.y + (wheel.suspension_rest_length - compression) + wheel.radius
}
/// Drives `vehicle` for `steps` fixed steps with a constant input.
fn drive(physics: &mut PhysicsWorld, vehicle: &mut Vehicle, input: VehicleInput, steps: usize) {
    for _ in 0..steps {
        vehicle.update(physics, input, DT).expect("vehicle update");
        step(physics);
    }
}
/// FNV-1a over the world digest, the vehicle digest and each wheel's suspension length and
/// compression. The world digest covers the chassis pose; the wheel words are the suspension travel.
fn checkpoint(physics: &PhysicsWorld, vehicle: &Vehicle) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut write = |value: u32| {
        for byte in value.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let world = physics.state_digest();
    write(world as u32);
    write((world >> 32) as u32);
    let vehicle_digest = vehicle.state_digest();
    write(vehicle_digest as u32);
    write((vehicle_digest >> 32) as u32);
    for wheel in vehicle.wheel_states(physics).expect("wheels") {
        write(wheel.suspension_length.to_bits());
        write(wheel.compression.to_bits());
    }
    hash
}
/// Yaw of the chassis' forward axis (−Z) around +Y.
fn heading_yaw(physics: &PhysicsWorld, vehicle: &Vehicle) -> f32 {
    let forward = vehicle.state(physics).expect("state").forward;
    (-forward.x).atan2(-forward.z)
}
/// The pins this build compares, or none when the build is not a pinned configuration.
fn expected_pins() -> Option<[u64; 4]> {
    if cfg!(any(
        feature = "physics-cross-platform-determinism",
        target_arch = "x86_64"
    )) {
        Some(PHYS_V2_PINS)
    } else if cfg!(all(
        target_arch = "aarch64",
        not(feature = "physics-cross-platform-determinism")
    )) {
        Some(PHYS_V2_AARCH64_SIMD_PINS)
    } else {
        None
    }
}
/// Settle, drive, turn and brake. Returns the four checkpoint hashes.
fn scripted_run() -> [u64; 4] {
    let mut physics = PhysicsWorld::default();
    ground_box(&mut physics, 200.0, 200.0);
    let config = VehicleConfig::default();
    let at = Vec3::new(0.0, rest_height(&config) + 0.05, 0.0);
    let mut vehicle = Vehicle::spawn(&mut physics, config.clone(), at, Quat::IDENTITY).expect("spawn");
    drive(&mut physics, &mut vehicle, VehicleInput::default(), 300);

    let expected_compression = GRAVITY.length() / (4.0 * config.wheels[0].suspension_stiffness);
    let wheels = vehicle.wheel_states(&physics).expect("wheels");
    assert_eq!(wheels.len(), 4);
    for wheel in &wheels {
        assert!(wheel.grounded, "wheel {} not grounded", wheel.index);
        let travel = config.wheels[wheel.index].suspension_travel;
        assert!(
            wheel.compression > 0.0 && wheel.compression < travel,
            "wheel {} compression {} outside (0, travel)",
            wheel.index,
            wheel.compression
        );
        assert!(
            (wheel.compression - expected_compression).abs() < 0.02,
            "wheel {} compression {} vs expected {expected_compression}",
            wheel.index,
            wheel.compression
        );
        let rest = config.wheels[wheel.index].suspension_rest_length;
        assert!((wheel.suspension_length + wheel.compression - rest).abs() < 1.0e-5);
    }
    let state = vehicle.state(&physics).expect("state");
    let horizontal = Vec3::new(state.linear_velocity.x, 0.0, state.linear_velocity.z);
    assert!(horizontal.length() < 1.0e-3, "{:?}", state.linear_velocity);
    assert!(state.linear_velocity.y.abs() < 0.1, "{:?}", state.linear_velocity);
    assert_eq!(state.grounded_wheels, 4);
    let settled = checkpoint(&physics, &vehicle);

    let start = state.translation;
    let speed_before = state.forward_speed;
    drive(
        &mut physics,
        &mut vehicle,
        VehicleInput {
            throttle: 1.0,
            ..VehicleInput::default()
        },
        120,
    );
    let driven = vehicle.state(&physics).expect("state");
    let moved = driven.translation - start;
    assert!(moved.z < -3.0, "{moved}");
    assert!(
        driven.forward_speed > speed_before + 1.0,
        "{} -> {}",
        speed_before,
        driven.forward_speed
    );
    let after_drive = checkpoint(&physics, &vehicle);

    let turn_from = driven.translation;
    drive(
        &mut physics,
        &mut vehicle,
        VehicleInput {
            throttle: 0.3,
            steer: 1.0,
            ..VehicleInput::default()
        },
        90,
    );
    let turned = vehicle.state(&physics).expect("state");
    let turned_by = turned.translation - turn_from;
    let yaw = heading_yaw(&physics, &vehicle);
    assert!(yaw < -0.2, "yaw {yaw}");
    assert!(turned_by.x > 0.5, "{turned_by}");
    let after_turn = checkpoint(&physics, &vehicle);

    let brake = VehicleInput {
        brake: 1.0,
        ..VehicleInput::default()
    };
    drive(&mut physics, &mut vehicle, brake, 180);
    let held = vehicle.state(&physics).expect("state");
    assert!(
        held.forward_speed.abs() < 0.05,
        "brake holds after 180 steps: {}",
        held.forward_speed
    );
    let after_brake = checkpoint(&physics, &vehicle);
    [settled, after_drive, after_turn, after_brake]
}
#[test]
fn drive_turn_brake_and_suspension_travel_match_the_golden() {
    let info = {
        let mut physics = PhysicsWorld::default();
        ground_box(&mut physics, 1.0, 1.0);
        physics.backend_info()
    };

    {
        assert_eq!(info.name, "phys_v2");
        assert_eq!(info.mode, "Strict");
        assert!(
            !info.unsupported.contains(&"vehicles"),
            "vehicles is routed: {info:?}"
        );
    }

    let first = scripted_run();
    let second = scripted_run();
    assert_eq!(first, second, "two runs diverge: {first:?} vs {second:?}");
    eprintln!(
        "facade vehicle pins: settle={:#018x} drive={:#018x} turn={:#018x} brake={:#018x}",
        first[0], first[1], first[2], first[3]
    );
    if let Some(expected) = expected_pins() {
        assert_eq!(
            first, expected,
            "got settle={:#018x} drive={:#018x} turn={:#018x} brake={:#018x}",
            first[0], first[1], first[2], first[3]
        );
    }
}
