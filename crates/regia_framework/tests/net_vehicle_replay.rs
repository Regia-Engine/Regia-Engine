// SPDX-License-Identifier: MPL-2.0
//! A short networked-vehicle replay: two identical server runs of a scripted `VehicleNetInput`
//! produce the same physics digest and the same encoded `NetVehicleState` bytes (ADR-15624).
//!
//! The car is server-owned input applied by `net_vehicle_server_apply`, then `drive_vehicles`
//! and `step_physics`. Wheel spin travels in `NetVehicleState::from_core`, not in a backend
//! snapshot. No sockets, no wall clock.

use regia_app::FixedTime;
use regia_core::math::{Quat, Vec3, Vec3A};
use regia_ecs::ecs::system::RunSystemOnce;
use regia_ecs::prelude::*;
use regia_framework::net_vehicle::{
    NetVehicleState, NetVehicleTunings, VehicleNetInput, VehicleShift, net_vehicle_server_apply,
    spawn_net_vehicle,
};
use regia_net::codec::{CodecContext, decode_from_slice, encode_to_vec};
use regia_net::predict::InputCommand;
use regia_net::{NetMode, NetPlayer, NetPlayerId, NetTick, PeerId};
use regia_physics::vehicle::{VehicleController, drive_vehicles};
use regia_physics::vehicle_snapshot::add_static_box;
use regia_physics::{PhysicsSettings, PhysicsWorld, step_physics};
use regia_scene::Transform;

/// Fixed steps in one replay.
const TICKS: u32 = 96;

/// Rapier fold of the digest sequence and of the encoded states. Linux x86_64, not enhanced.
const RAPIER_FOLD: [u64; 2] = [0x8aea_34fc_1910_4c48, 0x7821_be27_78cc_ff64];

/// phys_v2 Strict fold. Identical on every architecture with
/// `regia_physics/physics-cross-platform-determinism` (`glam/scalar-math`), and on x86_64 SSE2
/// (ADR-15624, ADR-15671).
const PHYS_V2_FOLD: [u64; 2] = [0x4524_7c95_07a3_837a, 0xea68_16c3_a948_c234];

/// phys_v2 Strict fold on aarch64 when `glam` NEON SIMD is active (`glam/scalar-math` off):
/// quantized wire bytes stay bit-identical to `PHYS_V2_FOLD` while the raw `f32` digest differs
/// in the last bits from NEON `vfmsq_f32` inside rapier's controller (ADR-15671).
const PHYS_V2_AARCH64_SIMD_FOLD: [u64; 2] = [0x9401_4896_a93e_2ed0, 0xea68_16c3_a948_c234];

/// Throttle, then a steer window, then a light brake. Quantized by the vehicle command.
fn script(tick: u32) -> VehicleNetInput {
    VehicleNetInput {
        throttle: if tick < 60 { 1.0 } else { 0.2 },
        brake: if tick >= 70 { 0.4 } else { 0.0 },
        steer: if (30..70).contains(&tick) { 0.5 } else { 0.0 },
        shift: VehicleShift::None,
    }
}

/// A dedicated server with a flat plane and the default car tuning.
fn server() -> World {
    let mut world = World::new();
    world.insert_resource(NetMode::DedicatedServer);
    world.insert_resource(FixedTime::default());
    world.insert_resource(PhysicsSettings::default());
    world.init_resource::<regia_physics::Gravity>();
    world.init_resource::<regia_physics::BodyBudget>();
    let mut physics = PhysicsWorld::default();
    add_static_box(
        &mut physics,
        Vec3::new(0.0, -1.0, 0.0),
        Vec3::new(500.0, 1.0, 500.0),
    );
    world.insert_resource(physics);
    let mut tunings = NetVehicleTunings::default();
    tunings.insert("car", regia_physics::vehicle::VehicleConfig::default());
    world.insert_resource(tunings);
    world
}

/// FNV-1a over a sequence of `u64` words.
fn fold_words(words: &[u64]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for word in words {
        for byte in word.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

/// FNV-1a over raw bytes.
fn fold_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The pins for this backend. Rapier pins are linux x86_64 only. The phys_v2 pins are the Strict
/// path. `cfg` cannot see `regia_physics`'s features from this crate, so the name comes from
/// `backend_info`.
fn expected_fold(backend: &str) -> Option<[u64; 2]> {
    match backend {
        "phys_v2" if Vec3A::USES_NEON => Some(PHYS_V2_AARCH64_SIMD_FOLD),
        "phys_v2" => Some(PHYS_V2_FOLD),
        "rapier" if cfg!(all(target_os = "linux", target_arch = "x86_64")) => Some(RAPIER_FOLD),
        _ => None,
    }
}

/// One scripted run: backend name, digest per tick, encoded state bytes per tick, final chassis z.
fn replay() -> (&'static str, Vec<u64>, Vec<Vec<u8>>, f32) {
    let mut world = server();
    let player = world
        .spawn((
            NetPlayer {
                id: NetPlayerId {
                    peer: PeerId(1),
                    local: 0,
                },
            },
            InputCommand {
                tick: NetTick(0),
                value: VehicleNetInput::default(),
            },
        ))
        .id();
    let car = spawn_net_vehicle(
        &mut world,
        "car",
        (Vec3::new(0.0, 1.0, 0.0), Quat::IDENTITY),
        Some(PeerId(1)),
    )
    .expect("spawn");

    let backend = world.resource::<PhysicsWorld>().backend_info().name;
    let mut digests = Vec::with_capacity(TICKS as usize);
    let mut frames = Vec::with_capacity(TICKS as usize);
    for tick in 0..TICKS {
        {
            let mut command = world
                .get_mut::<InputCommand<VehicleNetInput>>(player)
                .expect("command");
            command.tick = NetTick(tick);
            command.value = script(tick);
        }
        net_vehicle_server_apply::<VehicleNetInput>(&mut world);
        world.run_system_once(drive_vehicles).expect("drive");
        world.run_system_once(step_physics).expect("step");
        let (digest, bytes) = {
            let physics = world.resource::<PhysicsWorld>();
            let controller = world.get::<VehicleController>(car).expect("vehicle");
            let core = controller.vehicle.core(physics).expect("core");
            let steer = controller.vehicle.input().steer;
            let state = NetVehicleState::from_core(&core, steer);
            let cx = CodecContext::detached();
            let bytes = encode_to_vec(&state, &cx);
            (physics.state_digest(), bytes)
        };
        digests.push(digest);
        frames.push(bytes);
    }
    let z = world.get::<Transform>(car).expect("transform").translation.z;
    (backend, digests, frames, z)
}

#[test]
fn two_scripted_server_runs_replay_the_same_vehicle_state() {
    let (backend_a, digests_a, frames_a, z_a) = replay();
    let (backend_b, digests_b, frames_b, z_b) = replay();
    assert_eq!(backend_a, backend_b);
    assert_eq!(digests_a, digests_b, "digest sequences diverge");
    assert_eq!(frames_a, frames_b, "encoded states diverge");
    assert_eq!(z_a.to_bits(), z_b.to_bits());
    assert!(z_a < -0.5, "the car drove forward (−Z): z={z_a}");

    let cx = CodecContext::detached();
    let last = frames_a.last().expect("a frame");
    let decoded: NetVehicleState = decode_from_slice(last, &cx).expect("decode");
    assert_eq!(
        encode_to_vec(&decoded, &cx),
        *last,
        "the wire value is a fixed point"
    );
    assert!(!decoded.wheels.is_empty());

    let mut wire = Vec::new();
    for frame in &frames_a {
        wire.extend_from_slice(frame);
    }
    let fold = [fold_words(&digests_a), fold_bytes(&wire)];
    eprintln!(
        "net vehicle replay fold digest={:#018x} wire={:#018x} final_z={z_a}",
        fold[0], fold[1]
    );
    if let Some(expected) = expected_fold(backend_a) {
        assert_eq!(
            fold, expected,
            "got digest={:#018x} wire={:#018x}",
            fold[0], fold[1]
        );
    }
}
