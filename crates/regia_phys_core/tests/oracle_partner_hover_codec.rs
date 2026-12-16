// SPDX-License-Identifier: MPL-2.0
//! Raw motion-block ordering and defensive decoding.

use regia_phys_core::hover::{HoverClass, HoverState};
use regia_phys_core::state::{DetReadLimits, DetReader, DetWriter};
use regia_phys_core::types::BasisPose;

#[path = "support/rng.rs"]
mod rng;

fn reference(s: &HoverState) -> Vec<u8> {
    let mut bytes = Vec::new();
    let p = s.params;
    for v in [
        p.altitude,
        p.veloc_forward,
        p.veloc_reverse,
        p.veloc_strafe,
        p.accel_thrust,
        p.accel_brake,
        p.accel_drag_full,
        p.accel_drag_stop,
        p.accel_jump,
        p.omega_turn,
        p.omega_spin,
        p.alpha_steer,
        p.alpha_damp,
        p.alpha_track,
        p.pitch_thrust,
        p.roll_strafe,
        p.roll_steer,
        p.pitch_pitch,
        s.velocity.x,
        s.velocity.y,
        s.velocity.z,
        s.yaw_rate,
        s.pitch,
        s.roll,
        s.pilot.throttle,
        s.pilot.strafe,
        s.pilot.turn,
    ] {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes.extend_from_slice(&[
        u8::from(s.pilot.jump),
        u8::from(s.airborne),
        u8::from(s.jump_armed),
        u8::from(s.turbo),
    ]);
    bytes.push(u8::from(s.pilot.turbo) | (u8::from(s.pilot.manual) << 1));
    bytes.extend_from_slice(&[s.burn_ticks, u8::from(s.jumping)]);
    bytes.extend_from_slice(&s.pitch_rate.to_le_bytes());
    bytes.extend_from_slice(&s.roll_rate.to_le_bytes());
    bytes.push(u8::from(s.thrown));
    bytes.extend_from_slice(&s.pilot.aim.to_le_bytes());
    bytes.push(u8::from(s.crouching));
    bytes
}

#[test]
fn hover_motion_block_is_byte_identical_for_12000_states() {
    let mut rng = rng::Rng::new(0x484f_5643);
    for i in 0..12_000u32 {
        let mut class = [0.0; 18];
        for x in &mut class {
            *x = f32::from_bits(rng.next_u32());
        }
        let mut s = HoverState::new(HoverClass::from_array(class));
        s.velocity.x = f32::from_bits(rng.next_u32());
        s.velocity.y = -0.0;
        s.velocity.z = f32::from_bits(0x7fc0_4321);
        s.yaw_rate = rng.f32();
        s.pitch = rng.f32();
        s.roll = rng.f32();
        s.pitch_rate = -rng.f32();
        s.roll_rate = -rng.f32();
        s.pilot.throttle = rng.f32();
        s.pilot.strafe = -rng.f32();
        s.pilot.turn = rng.f32();
        s.pilot.aim = (rng.f32() - 0.5) * 2.0;
        s.pilot.jump = i & 1 != 0;
        s.pilot.turbo = i & 2 != 0;
        s.pilot.manual = i & 4 != 0;
        s.airborne = i & 8 != 0;
        s.jump_armed = i & 16 != 0;
        s.turbo = i & 32 != 0;
        s.burn_ticks = i as u8;
        s.jumping = i & 64 != 0;
        s.thrown = i & 128 != 0;
        s.crouching = i & 256 != 0;
        let expected = reference(&s);
        let mut w = DetWriter::new();
        s.save_motion(&mut w);
        assert_eq!(w.into_bytes().expect("encoded motion"), expected);
        assert_eq!(expected.len(), 129);
        let mut r = DetReader::new(&expected, DetReadLimits::default()).expect("valid reader");
        let decoded = HoverState::load_motion(s.pose, &mut r).expect("valid motion");
        assert_eq!(reference(&decoded), expected);
    }
}

#[test]
fn hover_motion_reader_rejects_truncation_flags_keys_and_aim() {
    let bytes = reference(&HoverState::default());
    for len in 0..bytes.len() {
        let mut r = DetReader::new(&bytes[..len], DetReadLimits::default()).expect("valid reader");
        assert!(HoverState::load_motion(BasisPose::IDENTITY, &mut r).is_err());
    }
    for (offset, value) in [
        (108, 2),
        (109, 2),
        (110, 2),
        (111, 2),
        (112, 4),
        (114, 2),
        (123, 2),
        (128, 2),
    ] {
        let mut bad = bytes.clone();
        bad[offset] = value;
        let mut r = DetReader::new(&bad, DetReadLimits::default()).expect("valid reader");
        assert!(HoverState::load_motion(BasisPose::IDENTITY, &mut r).is_err());
    }
    let mut bad = bytes;
    bad[124..128].copy_from_slice(&2.0f32.to_le_bytes());
    let mut r = DetReader::new(&bad, DetReadLimits::default()).expect("valid reader");
    assert!(HoverState::load_motion(BasisPose::IDENTITY, &mut r).is_err());
}
