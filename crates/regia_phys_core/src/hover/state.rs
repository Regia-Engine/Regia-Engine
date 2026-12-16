// SPDX-License-Identifier: MPL-2.0
//! Saved controller motion and its raw little-endian encoding.

use super::HoverClass;
use super::primitives::clamp_keep_bits;
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::portable::vec::finite_or_zero;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::types::{Basis3, BasisPose};

/// Persistent last pilot input, with axes in `[-1, 1]`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HoverPilot {
    /// Forward input, positive toward the front axis.
    pub throttle: f32,
    /// Sideways input, positive toward the right axis.
    pub strafe: f32,
    /// Yaw input, positive toward the right.
    pub turn: f32,
    /// Held jump request.
    pub jump: bool,
    /// Held turbo request.
    pub turbo: bool,
    /// Whether turbo is controlled by input rather than the body's flag.
    pub manual: bool,
    /// Vertical aim, positive upward.
    pub aim: f32,
}

/// Commands for one controller tick. Optional commands are not persistent controller state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HoverInput {
    /// Forward input; non-finite reads as zero, finite clamps to `[-1, 1]`.
    pub throttle: f32,
    /// Sideways input; non-finite reads as zero, finite clamps to `[-1, 1]`.
    pub strafe: f32,
    /// Yaw input; non-finite reads as zero, finite clamps to `[-1, 1]`.
    pub turn: f32,
    /// Held jump request.
    pub jump: bool,
    /// Held turbo request; with manual control it overrides reverse throttle.
    pub turbo: bool,
    /// Whether the input is manual rather than automatic.
    pub manual: bool,
    /// Vertical aim; non-finite reads as zero, finite clamps to `[-1, 1]`.
    pub aim: f32,
    /// Ignore input and hold horizontal position, while the vertical spring keeps running.
    pub frozen: bool,
    /// Exact yaw-rate command, bypassing keyboard ramp factors; non-finite is ignored.
    pub yaw_command: Option<f32>,
    /// Override the manual/automatic response selection; `None` reads `manual`.
    pub player: Option<bool>,
}

impl HoverInput {
    pub(super) fn pilot(self) -> HoverPilot {
        let axis = |v| clamp_keep_bits(finite_or_zero(v), -1.0, 1.0);
        HoverPilot {
            throttle: axis(self.throttle),
            strafe: axis(self.strafe),
            turn: axis(self.turn),
            jump: self.jump,
            turbo: self.turbo,
            manual: self.manual,
            aim: axis(self.aim),
        }
    }
}

/// Complete saved state of an axis-spring controller, including its world pose.
///
/// The motion block is class settings, velocity/yaw/tilts, pilot axes and flags, turbo/key flags,
/// burn and jump, tilt rates, thrown flag, aim, and crouch flag. [`Self::save_motion`] excludes
/// the pose so an enclosing entity format can keep its original pose and motion marks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoverState {
    /// World position and body basis.
    pub pose: BasisPose,
    /// Per-body movement settings copied at spawn.
    pub params: HoverClass,
    /// Turbo flag used by automatic control.
    pub turbo: bool,
    /// World-space velocity, metres per second.
    pub velocity: Vec3,
    /// Yaw rate, radians per second.
    pub yaw_rate: f32,
    /// Nose-up slope before normalizing the front axis.
    pub pitch: f32,
    /// Right-side-up slope before normalizing the right axis.
    pub roll: f32,
    /// Pitch-slope rate, per second.
    pub pitch_rate: f32,
    /// Roll-slope rate, per second.
    pub roll_rate: f32,
    /// Last sanitized input axes and held keys.
    pub pilot: HoverPilot,
    /// Whether the jet is burning.
    pub airborne: bool,
    /// Whether a release has armed the next jump press.
    pub jump_armed: bool,
    /// Remaining minimum burn duration in ticks.
    pub burn_ticks: u8,
    /// Jump arc active until returning downward to rest clearance.
    pub jumping: bool,
    /// Floor-thrown arc active until returning downward to rest clearance.
    pub thrown: bool,
    /// Reserved crouch state, preserved by the motion codec and unused by this law.
    pub crouching: bool,
}

impl HoverState {
    /// An unrotated controller at the origin with zero motion and an armed jump latch.
    pub fn new(params: HoverClass) -> Self {
        Self {
            pose: BasisPose::IDENTITY,
            params,
            turbo: false,
            velocity: Vec3::ZERO,
            yaw_rate: 0.0,
            pitch: 0.0,
            roll: 0.0,
            pitch_rate: 0.0,
            roll_rate: 0.0,
            pilot: HoverPilot::default(),
            airborne: false,
            jump_armed: true,
            burn_ticks: 0,
            jumping: false,
            thrown: false,
            crouching: false,
        }
    }

    /// Raw motion block: 18 class floats; six velocity/yaw/tilt floats; three pilot axes;
    /// jump/airborne/armed/turbo bytes; packed turbo/manual key byte; burn/jumping bytes;
    /// two tilt-rate floats; thrown byte; aim float; crouch byte. Booleans are 0/1.
    /// Float words preserve signed zero and NaN payloads.
    pub fn save_motion(&self, w: &mut DetWriter) {
        self.params.save(w);
        for v in [
            self.velocity.x,
            self.velocity.y,
            self.velocity.z,
            self.yaw_rate,
            self.pitch,
            self.roll,
            self.pilot.throttle,
            self.pilot.strafe,
            self.pilot.turn,
        ] {
            w.f32(v);
        }
        w.bool(self.pilot.jump);
        w.bool(self.airborne);
        w.bool(self.jump_armed);
        w.bool(self.turbo);
        w.u8(u8::from(self.pilot.turbo) | (u8::from(self.pilot.manual) << 1));
        w.u8(self.burn_ticks);
        w.bool(self.jumping);
        w.f32(self.pitch_rate);
        w.f32(self.roll_rate);
        w.bool(self.thrown);
        w.f32(self.pilot.aim);
        w.bool(self.crouching);
    }

    /// Read the motion block paired with [`Self::save_motion`], using the enclosing entity's pose.
    /// Invalid flags, key bits and out-of-range aim are rejected with `bad_value`.
    pub fn load_motion(pose: BasisPose, r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let params = HoverClass::load(r)?;
        let velocity = Vec3::new(r.f32()?, r.f32()?, r.f32()?);
        let (yaw_rate, pitch, roll) = (r.f32()?, r.f32()?, r.f32()?);
        let (throttle, strafe, turn) = (r.f32()?, r.f32()?, r.f32()?);
        let (jump, airborne, jump_armed, turbo) = (r.bool()?, r.bool()?, r.bool()?, r.bool()?);
        let keys = r.u8()?;
        if keys > 3 {
            return Err(DetStateError::bad_value("hover keys"));
        }
        let (burn_ticks, jumping) = (r.u8()?, r.bool()?);
        let (pitch_rate, roll_rate) = (r.f32()?, r.f32()?);
        let thrown = r.bool()?;
        let aim = r.f32()?;
        if !(-1.0..=1.0).contains(&aim) {
            return Err(DetStateError::bad_value("hover aim"));
        }
        let crouching = r.bool()?;
        Ok(Self {
            pose,
            params,
            turbo,
            velocity,
            yaw_rate,
            pitch,
            roll,
            pitch_rate,
            roll_rate,
            pilot: HoverPilot {
                throttle,
                strafe,
                turn,
                jump,
                turbo: keys & 1 != 0,
                manual: keys & 2 != 0,
                aim,
            },
            airborne,
            jump_armed,
            burn_ticks,
            jumping,
            thrown,
            crouching,
        })
    }
}
impl Default for HoverState {
    fn default() -> Self {
        Self::new(HoverClass::default())
    }
}

impl StateHash for HoverState {
    fn hash_into(&self, m: &mut Mix) {
        for v in [
            self.pose.position,
            self.pose.rotation.right,
            self.pose.rotation.up,
            self.pose.rotation.front,
        ] {
            v.to_array().hash_into(m);
        }
        self.params.hash_into(m);
        self.turbo.hash_into(m);
        self.velocity.to_array().hash_into(m);
        for v in [
            self.yaw_rate,
            self.pitch,
            self.roll,
            self.pitch_rate,
            self.roll_rate,
            self.pilot.throttle,
            self.pilot.strafe,
            self.pilot.turn,
        ] {
            v.hash_into(m);
        }
        self.pilot.jump.hash_into(m);
        self.pilot.turbo.hash_into(m);
        self.pilot.manual.hash_into(m);
        self.pilot.aim.hash_into(m);
        self.airborne.hash_into(m);
        self.jump_armed.hash_into(m);
        self.burn_ticks.hash_into(m);
        self.jumping.hash_into(m);
        self.thrown.hash_into(m);
        self.crouching.hash_into(m);
    }
}
impl DetState for HoverState {
    const STATE_TAG: [u8; 8] = *b"hoversta";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        for v in [
            self.pose.rotation.right,
            self.pose.rotation.up,
            self.pose.rotation.front,
            self.pose.position,
        ] {
            for x in v.to_array() {
                w.f32(x);
            }
        }
        self.save_motion(w);
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let mut v = || Ok::<_, DetStateError>(Vec3::new(r.f32()?, r.f32()?, r.f32()?));
        let pose = BasisPose {
            rotation: Basis3 {
                right: v()?,
                up: v()?,
                front: v()?,
            },
            position: v()?,
        };
        Self::load_motion(pose, r)
    }
}

impl StateHash for HoverPilot {
    fn hash_into(&self, m: &mut Mix) {
        self.throttle.hash_into(m);
        self.strafe.hash_into(m);
        self.turn.hash_into(m);
        self.jump.hash_into(m);
        self.turbo.hash_into(m);
        self.manual.hash_into(m);
        self.aim.hash_into(m);
    }
}
impl DetState for HoverPilot {
    const STATE_TAG: [u8; 8] = *b"hvpilot\0";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        w.f32(self.throttle);
        w.f32(self.strafe);
        w.f32(self.turn);
        w.bool(self.jump);
        w.bool(self.turbo);
        w.bool(self.manual);
        w.f32(self.aim);
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            throttle: r.f32()?,
            strafe: r.f32()?,
            turn: r.f32()?,
            jump: r.bool()?,
            turbo: r.bool()?,
            manual: r.bool()?,
            aim: r.f32()?,
        })
    }
}
