// SPDX-License-Identifier: MPL-2.0
//! Frame-rate independent first-person weapon sway (ADR-16614):
//! - look sway: critically damped spring lag behind mouse/stick angular velocity, clamped;
//! - move sway: strafe roll/offset plus figure-8 walk sway tied to gait phase;
//! - idle breathing: periodic figure-8 oscillation evaluated from accumulated time.

use std::f32::consts::TAU;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec2, Vec3, det_exp, det_quat_from_yaw_pitch_roll, det_sin_cos};
use serde::{Deserialize, Serialize};

/// Exact closed-form critically damped scalar spring (`zeta = 1`).
///
/// Advances `x'' + 2 w x' + w^2 (x - target) = 0` over an arbitrary step `dt` using the exact
/// exponential propagator (`det_exp`), so sub-stepping at 30, 60, or 144 Hz yields matching
/// trajectories without stiffness instability.
#[derive(Reflect, Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CriticallyDampedSpring {
    /// Current spring value.
    pub value: f32,
    /// Current spring velocity (units per second).
    pub velocity: f32,
}

impl CriticallyDampedSpring {
    /// Advance the spring toward `target` over `dt` seconds with natural frequency `omega_rad_s`.
    pub fn step(&mut self, target: f32, omega_rad_s: f32, dt: f32) -> f32 {
        if !dt.is_finite() || dt <= 0.0 {
            return self.value;
        }
        let target = if target.is_finite() { target } else { 0.0 };
        if !omega_rad_s.is_finite() || omega_rad_s <= 0.0 {
            return self.value;
        }
        if !self.value.is_finite() {
            self.value = 0.0;
        }
        if !self.velocity.is_finite() {
            self.velocity = 0.0;
        }
        let d = self.value - target;
        let e = det_exp(-omega_rad_s * dt);
        let c = self.velocity + omega_rad_s * d;
        let new_d = e * (d + c * dt);
        let new_v = e * (self.velocity - omega_rad_s * c * dt);
        self.value = target + new_d;
        self.velocity = new_v;
        self.value
    }

    /// Reset position and velocity to zero.
    pub fn reset(&mut self) {
        self.value = 0.0;
        self.velocity = 0.0;
    }
}

/// Tuning parameters for first-person weapon sway (ADR-16614).
#[derive(Reflect, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeaponSwayParams {
    /// Natural frequency (Hz) of the critically damped look-sway spring.
    pub look_spring_hz: f32,
    /// Lateral translation lag (meters per rad/s of yaw rate).
    pub look_scale_x: f32,
    /// Vertical translation lag (meters per rad/s of pitch rate).
    pub look_scale_y: f32,
    /// Pitch rotation lag (radians per rad/s of pitch rate).
    pub look_rot_pitch: f32,
    /// Yaw rotation lag (radians per rad/s of yaw rate).
    pub look_rot_yaw: f32,
    /// Maximum absolute look-sway translation per axis (meters).
    pub look_max_translation: f32,
    /// Maximum absolute look-sway rotation per axis (radians).
    pub look_max_rotation: f32,
    /// Natural frequency (Hz) of the critically damped strafe-tilt spring.
    pub strafe_spring_hz: f32,
    /// Weapon roll angle at full strafe (`move_local.x == ±1.0`), radians.
    pub strafe_tilt_rad: f32,
    /// Weapon lateral translation at full strafe, meters.
    pub strafe_offset_x: f32,
    /// Lateral walk-sway amplitude at reference speed, meters.
    pub walk_sway_x: f32,
    /// Vertical walk-sway amplitude at reference speed, meters.
    pub walk_sway_y: f32,
    /// Walk-sway roll amplitude at reference speed, radians.
    pub walk_sway_roll: f32,
    /// Reference ground speed for walk-sway normalization, meters/second.
    pub walk_reference_speed: f32,
    /// Maximum walk-sway amplitude gain at high speed.
    pub walk_max_gain: f32,
    /// Idle breathing vertical amplitude, meters.
    pub breath_amplitude_y: f32,
    /// Idle breathing lateral figure-8 amplitude, meters.
    pub breath_amplitude_x: f32,
    /// Idle breathing pitch amplitude, radians.
    pub breath_amplitude_pitch: f32,
    /// Idle breathing cycle frequency, Hz.
    pub breath_freq_hz: f32,
}

impl Default for WeaponSwayParams {
    fn default() -> Self {
        Self {
            look_spring_hz: 3.5,
            look_scale_x: 0.012,
            look_scale_y: 0.010,
            look_rot_pitch: 0.025,
            look_rot_yaw: 0.030,
            look_max_translation: 0.045,
            look_max_rotation: 0.12,
            strafe_spring_hz: 3.0,
            strafe_tilt_rad: 0.045,
            strafe_offset_x: 0.012,
            walk_sway_x: 0.010,
            walk_sway_y: 0.008,
            walk_sway_roll: 0.015,
            walk_reference_speed: 1.4,
            walk_max_gain: 1.6,
            breath_amplitude_y: 0.0025,
            breath_amplitude_x: 0.0012,
            breath_amplitude_pitch: 0.003,
            breath_freq_hz: 0.35,
        }
    }
}

impl WeaponSwayParams {
    /// Return a copy with non-finite values replaced by defaults and ranges clamped safely.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let d = Self::default();
        let pick = |v: f32, fallback: f32, lo: f32, hi: f32| {
            if v.is_finite() { v.clamp(lo, hi) } else { fallback }
        };
        Self {
            look_spring_hz: pick(self.look_spring_hz, d.look_spring_hz, 0.1, 60.0),
            look_scale_x: pick(self.look_scale_x, d.look_scale_x, -0.5, 0.5),
            look_scale_y: pick(self.look_scale_y, d.look_scale_y, -0.5, 0.5),
            look_rot_pitch: pick(self.look_rot_pitch, d.look_rot_pitch, -1.0, 1.0),
            look_rot_yaw: pick(self.look_rot_yaw, d.look_rot_yaw, -1.0, 1.0),
            look_max_translation: pick(self.look_max_translation, d.look_max_translation, 0.0, 0.5),
            look_max_rotation: pick(self.look_max_rotation, d.look_max_rotation, 0.0, 1.0),
            strafe_spring_hz: pick(self.strafe_spring_hz, d.strafe_spring_hz, 0.1, 60.0),
            strafe_tilt_rad: pick(self.strafe_tilt_rad, d.strafe_tilt_rad, -0.5, 0.5),
            strafe_offset_x: pick(self.strafe_offset_x, d.strafe_offset_x, -0.2, 0.2),
            walk_sway_x: pick(self.walk_sway_x, d.walk_sway_x, 0.0, 0.2),
            walk_sway_y: pick(self.walk_sway_y, d.walk_sway_y, 0.0, 0.2),
            walk_sway_roll: pick(self.walk_sway_roll, d.walk_sway_roll, 0.0, 0.5),
            walk_reference_speed: pick(self.walk_reference_speed, d.walk_reference_speed, 0.1, 20.0),
            walk_max_gain: pick(self.walk_max_gain, d.walk_max_gain, 0.0, 10.0),
            breath_amplitude_y: pick(self.breath_amplitude_y, d.breath_amplitude_y, 0.0, 0.1),
            breath_amplitude_x: pick(self.breath_amplitude_x, d.breath_amplitude_x, 0.0, 0.1),
            breath_amplitude_pitch: pick(self.breath_amplitude_pitch, d.breath_amplitude_pitch, 0.0, 0.2),
            breath_freq_hz: pick(self.breath_freq_hz, d.breath_freq_hz, 0.0, 10.0),
        }
    }
}

/// Output offset of one weapon sway evaluation in camera-local space.
#[derive(Reflect, Clone, Copy, Debug, Default, PartialEq)]
pub struct SwaySample {
    /// Local translation offset (meters; +X right, +Y up, -Z forward).
    pub translation: Vec3,
    /// Local Euler rotation offset `(pitch, yaw, roll)` in radians.
    pub rotation_euler: Vec3,
    /// Local rotation quaternion corresponding to [`Self::rotation_euler`].
    pub rotation: Quat,
}

/// Stateful weapon sway integrator (springs + breathing clock).
#[derive(Reflect, Clone, Copy, Debug, Default, PartialEq)]
pub struct WeaponSwayState {
    /// Look-sway horizontal translation spring.
    pub look_x: CriticallyDampedSpring,
    /// Look-sway vertical translation spring.
    pub look_y: CriticallyDampedSpring,
    /// Look-sway pitch rotation spring.
    pub look_pitch: CriticallyDampedSpring,
    /// Look-sway yaw rotation spring.
    pub look_yaw: CriticallyDampedSpring,
    /// Strafe tilt spring (normalized strafe in `[-1, 1]`).
    pub strafe: CriticallyDampedSpring,
    /// Accumulated breathing clock (seconds).
    pub breath_time: f32,
    /// Last evaluated sway sample.
    pub last: SwaySample,
}

/// Inputs for a single [`WeaponSwayState::step`] evaluation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SwayStepInput {
    /// Angular turn velocity `(yaw_rad_s, pitch_rad_s)` in radians per second.
    pub look_rate: Vec2,
    /// Normalized local movement axes `(strafe_x, forward_y)` in `[-1, 1]`.
    pub move_local: Vec2,
    /// Stride phase in `[0, 1)` (from `WalkBobState::phase` or caller).
    pub gait_phase: f32,
    /// Smoothed ground speed in m/s (from `WalkBobState::speed` or caller).
    pub move_speed: f32,
    /// Overall multiplier (for example, ADS sway scale in `[0, 1]`).
    pub scale: f32,
}

impl WeaponSwayState {
    /// Reset all springs and accumulated breathing time.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Advance the sway model over `dt` seconds and return the camera-space [`SwaySample`].
    pub fn step(&mut self, params: &WeaponSwayParams, input: SwayStepInput, dt: f32) -> SwaySample {
        let p = params.sanitized();
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 0.0 };
        let scale = if input.scale.is_finite() {
            input.scale.clamp(0.0, 4.0)
        } else {
            1.0
        };

        // 1. Look sway: lag behind angular turn velocity through critically damped springs.
        let yaw_rate = if input.look_rate.x.is_finite() {
            input.look_rate.x
        } else {
            0.0
        };
        let pitch_rate = if input.look_rate.y.is_finite() {
            input.look_rate.y
        } else {
            0.0
        };
        let target_tx = (yaw_rate * p.look_scale_x).clamp(-p.look_max_translation, p.look_max_translation);
        let target_ty = (-pitch_rate * p.look_scale_y).clamp(-p.look_max_translation, p.look_max_translation);
        let target_rp = (-pitch_rate * p.look_rot_pitch).clamp(-p.look_max_rotation, p.look_max_rotation);
        let target_ry = (-yaw_rate * p.look_rot_yaw).clamp(-p.look_max_rotation, p.look_max_rotation);

        let omega_look = TAU * p.look_spring_hz;
        let lx = self
            .look_x
            .step(target_tx, omega_look, dt)
            .clamp(-p.look_max_translation, p.look_max_translation);
        let ly = self
            .look_y
            .step(target_ty, omega_look, dt)
            .clamp(-p.look_max_translation, p.look_max_translation);
        let lp = self
            .look_pitch
            .step(target_rp, omega_look, dt)
            .clamp(-p.look_max_rotation, p.look_max_rotation);
        let lyaw = self
            .look_yaw
            .step(target_ry, omega_look, dt)
            .clamp(-p.look_max_rotation, p.look_max_rotation);

        // 2. Strafe tilt and lateral shift.
        let strafe_in = if input.move_local.x.is_finite() {
            input.move_local.x.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let strafe_val = self
            .strafe
            .step(strafe_in, TAU * p.strafe_spring_hz, dt)
            .clamp(-1.0, 1.0);
        let strafe_tx = -strafe_val * p.strafe_offset_x;
        let strafe_roll = -strafe_val * p.strafe_tilt_rad;

        // 3. Walk sway tied to the gait phase used by walk bob.
        let speed = if input.move_speed.is_finite() && input.move_speed > 0.0 {
            input.move_speed
        } else {
            0.0
        };
        let phase = if input.gait_phase.is_finite() {
            input.gait_phase.rem_euclid(1.0)
        } else {
            0.0
        };
        let walk_gain = (speed / p.walk_reference_speed).clamp(0.0, p.walk_max_gain);
        let (walk_s, _) = det_sin_cos(TAU * phase);
        let (_, walk_c2) = det_sin_cos(2.0 * TAU * phase);
        let walk_tx = -p.walk_sway_x * walk_gain * walk_s;
        let walk_ty = -p.walk_sway_y * walk_gain * walk_c2;
        let walk_roll = p.walk_sway_roll * walk_gain * walk_s;

        // 4. Idle breathing: pure function of accumulated time.
        if !self.breath_time.is_finite() {
            self.breath_time = 0.0;
        }
        self.breath_time += dt;
        let (breath_s, _) = det_sin_cos(TAU * p.breath_freq_hz * self.breath_time);
        let (breath_half_s, _) = det_sin_cos(TAU * p.breath_freq_hz * 0.5 * self.breath_time);
        let breath_tx = p.breath_amplitude_x * breath_half_s;
        let breath_ty = p.breath_amplitude_y * breath_s;
        let breath_pitch = p.breath_amplitude_pitch * breath_s;

        let translation = Vec3::new(
            lx + strafe_tx + walk_tx + breath_tx,
            ly + walk_ty + breath_ty,
            0.0,
        ) * scale;
        let pitch = (lp + breath_pitch) * scale;
        let yaw = lyaw * scale;
        let roll = (strafe_roll + walk_roll) * scale;
        let rotation_euler = Vec3::new(pitch, yaw, roll);
        let rotation = det_quat_from_yaw_pitch_roll(yaw, pitch, roll);

        self.last = SwaySample {
            translation,
            rotation_euler,
            rotation,
        };
        self.last
    }
}
