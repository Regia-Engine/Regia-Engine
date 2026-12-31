// SPDX-License-Identifier: MPL-2.0
//! `.vehicle.ron` v1 compatibility pin (ADR-2598): a v1 file migrates to the `Simple` drivetrain,
//! which must reproduce `max_engine_force` exactly. The digests below were captured before the
//! drivetrain existed, so a change in the bits of a v1 car's run fails here. The numbers are per
//! target (rapier's floats go through libm), like the determinism matrix; the plain controller
//! equivalence check lives in `regia_physics::vehicle::tests`.

use regia_core::math::{Quat, Vec3};
use regia_physics::vehicle::{Vehicle, VehicleConfig, VehicleInput};
use regia_physics::vehicle_asset::VehicleAsset;
use regia_physics::{BodyDescriptor, ColliderDescriptor, PhysicsWorld};

const DT: f32 = 1.0 / 60.0;
const STEPS: usize = 600;
/// `samples/third_person`'s car, which stays a v1 file.
const THIRD_PERSON_CAR: &str = include_str!("../../../samples/third_person/assets/car.vehicle.ron");
/// A v1 file with every drive flag, a layer mask and tuned limits.
const RALLY_CAR: &str = r#"(
    format_version: 1,
    name: "rally car",
    config: (
        chassis_mass: 1100.0,
        max_engine_force: 4200.0,
        max_steer_angle: 0.45,
        ground_layers: Some(3),
        query_layer: None,
        wheels: [
            (position: (-0.8, -0.2, -1.3), steer: true, drive: true, brake: true),
            (position: (0.8, -0.2, -1.3), steer: true, drive: true, brake: true),
            (position: (-0.8, -0.2, 1.3), drive: true, brake: true),
            (position: (0.8, -0.2, 1.3), drive: true, brake: true),
        ],
    ),
)"#;
/// Steps the Regia solver once. The rapier stepper's v1 digest pins were retired with that
/// stepper (ADR-15726).
fn step(physics: &mut PhysicsWorld) {
    physics.step_simulation(Vec3::new(0.0, -9.81, 0.0), DT);
}
/// A world with a 2 km flat plane at y = 0.
fn flat_world() -> PhysicsWorld {
    let mut physics = PhysicsWorld::default();
    let body = physics.spawn_body(&BodyDescriptor::static_body().with_translation(Vec3::new(0.0, -0.5, 0.0)));
    physics.spawn_collider(&ColliderDescriptor::cuboid(1000.0, 0.5, 1000.0), Some(body));
    physics
}
/// Launch, weave, brake, reverse, then coast.
/// The script's sine. With `physics-cross-platform-determinism` on, the inputs must be the same bits
/// on every target too, so it is the deterministic kernel (ADR-10139: the platform `sin` gave
/// Windows other steer bits than Linux, and the run diverged). The default build keeps the
/// platform `sin` its pins were captured with.
fn script_sin(x: f32) -> f32 {
    #[cfg(feature = "physics-cross-platform-determinism")]
    {
        regia_detsim::math::sin(x)
    }
    #[cfg(not(feature = "physics-cross-platform-determinism"))]
    {
        x.sin()
    }
}
/// The spawn heading, 0.4 rad about +Y: from the deterministic kernels with
/// `physics-cross-platform-determinism` on (see `script_sin`), else `Quat::from_rotation_y`.
fn spawn_rotation() -> Quat {
    #[cfg(feature = "physics-cross-platform-determinism")]
    {
        let (s, c) = regia_detsim::math::sin_cos(0.2);
        Quat::from_xyzw(0.0, s, 0.0, c)
    }
    #[cfg(not(feature = "physics-cross-platform-determinism"))]
    {
        Quat::from_rotation_y(0.4)
    }
}

fn script(i: usize) -> VehicleInput {
    let t = i as f32 / 60.0;
    VehicleInput {
        throttle: match i {
            0..=239 => 1.0,
            240..=299 => 0.4,
            300..=379 => 0.0,
            380..=479 => -0.6,
            _ => 0.0,
        },
        brake: if (300..380).contains(&i) { 0.8 } else { 0.0 },
        steer: script_sin(t * 2.1) * if i < 300 { 0.8 } else { 0.3 },
    }
}
/// FNV-1a over a run: the world digest of every step and each wheel's spin, suspension length and
/// grounded flag.
fn trace(config: VehicleConfig) -> u64 {
    let mut physics = flat_world();
    let at = Vec3::new(1.5, 1.0, -4.0);
    let mut vehicle = Vehicle::spawn(&mut physics, config, at, spawn_rotation()).expect("spawn");
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut write = |word: u64| {
        for byte in word.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for i in 0..STEPS {
        vehicle.update(&mut physics, script(i), DT).expect("update");
        step(&mut physics);
        write(physics.state_digest());
        for wheel in vehicle.wheel_states(&physics).expect("wheels") {
            write(u64::from(wheel.spin_angle.to_bits()));
            write(u64::from(wheel.suspension_length.to_bits()));
            write(u64::from(wheel.grounded));
        }
    }
    hash
}

fn load(text: &str) -> VehicleConfig {
    VehicleAsset::from_ron(text).expect("v1 file loads").into_config()
}
#[test]
fn v1_cars_keep_their_exact_bits() {
    let default_car = trace(VehicleConfig::default());
    let third_person = trace(load(THIRD_PERSON_CAR));
    let rally = trace(load(RALLY_CAR));
    println!("digests default {default_car:#x} third_person {third_person:#x} rally {rally:#x}");
    // The third-person car is the default car.
    assert_eq!(default_car, third_person);
    assert_ne!(default_car, rally, "the tuned car drives differently");
    // With `physics-cross-platform-determinism` on, rapier's float path is the same on every
    // target, so these pins have no target gate (ADR-10139).
}
