// SPDX-License-Identifier: MPL-2.0
// Source: textbook multirotor dynamics and control (Mahony, Kumar & Corke 2012, IEEE RAM;
// Lee, Leok & McClamroch 2010, IEEE CDC; Beard 2008; Mellinger & Kumar 2011, IEEE ICRA).
// Original implementation in pure Rust using `regia_detsim::math` for cross-platform determinism.

//! Multirotor drone flight body: quad/hex rotor dynamics, reaction torques, motor spin-up lag,
//! aerodynamic drag, rear boost thruster, stabilized/acro SO(3) flight controller, flip-and-burn
//! maneuver and automatic shock-tumble recovery (ADR-15927).
//!
//! Axes follow the engine (`docs/02-architecture.md` § 3): right `+X`, up `+Y`, forward `-Z`.
//! Positive pitch raises the nose (`+X` rotation), positive roll lowers the right wing (`-Z`
//! rotation), and positive yaw turns the nose right (`-Y` rotation).
//!
//! Physics coupling is kept behind the narrow [`MultirotorBodySeam`] trait (`read_body`,
//! `set_wrench`, `apply_impulse`) so the flight dynamics stay decoupled from backend internals.

pub mod body;
pub mod control;
pub mod seam;

use std::f32::consts::FRAC_1_SQRT_2;

use regia_core::math::{Vec3, Vec4};
use regia_detsim::math as det_math;
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use body::{Multirotor, MultirotorController, drive_multirotors, spawn_multirotor};
pub use control::{
    FlightMode, FlightPhase, MultirotorCommand, MultirotorTelemetry, RotorTelemetry, multirotor_attitude,
};
pub use seam::{MultirotorBodySeam, MultirotorBodyState, MultirotorImpulse, MultirotorWrench};

/// Maximum rotors on a single multirotor airframe (covers quad, hex and octo layouts).
pub const MAX_ROTORS: usize = 8;

/// Minimum rotors required for full 4-DOF (thrust, pitch, roll, yaw) control allocation.
pub const MIN_ROTORS: usize = 4;

/// Local forward axis of the airframe (`-Z`).
pub(crate) const FORWARD: Vec3 = Vec3::NEG_Z;
/// Local up axis of the airframe (`+Y`).
pub(crate) const UP: Vec3 = Vec3::Y;
/// Local right axis of the airframe (`+X`).
pub(crate) const RIGHT: Vec3 = Vec3::X;

/// Why a multirotor could not be configured, spawned, stepped or queried.
/// [`MultirotorError::code`] returns a stable lowercase ASCII identifier.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum MultirotorError {
    /// Fewer than [`MIN_ROTORS`] rotors were configured.
    #[error("multirotor config has {count} rotors; at least {MIN_ROTORS} are required")]
    TooFewRotors {
        /// Number of rotors in the configuration.
        count: usize,
    },
    /// More than [`MAX_ROTORS`] rotors were configured.
    #[error("multirotor config has {count} rotors; the most is {MAX_ROTORS}")]
    TooManyRotors {
        /// Number of rotors in the configuration.
        count: usize,
    },
    /// A numeric field is out of range or not finite.
    #[error("multirotor config: `{field}` is out of range or not finite")]
    InvalidConfig {
        /// Offending field path.
        field: String,
    },
    /// The rotor geometry and spin directions cannot independently control thrust, pitch, yaw and
    /// roll (singular effectiveness Gram matrix).
    #[error("multirotor rotor layout is singular and cannot allocate thrust, pitch, yaw and roll")]
    SingularMixer,
    /// Spawn translation, rotation or initial velocity is invalid.
    #[error("multirotor pose must have a finite translation, unit rotation and finite velocity")]
    InvalidPose,
    /// Step time delta is zero, negative or non-finite.
    #[error("multirotor time step must be finite and positive")]
    InvalidTimeStep,
    /// The rigid body is missing, not dynamic or has non-positive mass.
    #[error("multirotor body is missing, not dynamic or massless")]
    ChassisMissing,
    /// No `PhysicsWorld` resource is present in the ECS world.
    #[error("no PhysicsWorld in this app; add regia_physics::PhysicsPlugin")]
    NoPhysicsWorld,
}

impl MultirotorError {
    /// Stable lowercase identifier for protocol errors and diagnostics.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::TooFewRotors { .. } => "drone_no_rotors",
            Self::TooManyRotors { .. } => "drone_too_many_rotors",
            Self::InvalidConfig { .. } => "drone_invalid_config",
            Self::SingularMixer => "drone_singular_mixer",
            Self::InvalidPose => "drone_invalid_pose",
            Self::InvalidTimeStep => "drone_invalid_time_step",
            Self::ChassisMissing => "drone_chassis_missing",
            Self::NoPhysicsWorld => "drone_no_physics_world",
        }
    }
}

/// Spin direction of a rotor as viewed from above (looking down `-Y`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Reflect, Serialize, Deserialize)]
pub enum SpinDirection {
    /// Clockwise viewed from above; reaction torque pushes the airframe left (`+Y`).
    Cw,
    /// Counter-clockwise viewed from above; reaction torque pushes the airframe right (`-Y`).
    Ccw,
}

impl SpinDirection {
    /// Signed spin convention (`+1.0` for CCW around `+Y`, `-1.0` for CW around `-Y`).
    #[must_use]
    pub fn sign(self) -> f32 {
        match self {
            Self::Ccw => 1.0,
            Self::Cw => -1.0,
        }
    }

    /// Stable lowercase name (`"cw"` or `"ccw"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Cw => "cw",
            Self::Ccw => "ccw",
        }
    }
}

/// Built-in multirotor airframe layout presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Reflect, Serialize, Deserialize)]
pub enum MultirotorLayout {
    /// Symmetric X-configuration quadrotor (4 rotors).
    #[default]
    QuadX,
    /// Symmetric X-configuration hexarotor (6 rotors).
    HexX,
}

impl MultirotorLayout {
    /// Stable lowercase name (`"quad_x"` or `"hex_x"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::QuadX => "quad_x",
            Self::HexX => "hex_x",
        }
    }

    /// Parses a layout name (`"quad"`, `"quad_x"`, `"hex"`, `"hex_x"`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "quad" | "quad_x" => Some(Self::QuadX),
            "hex" | "hex_x" => Some(Self::HexX),
            _ => None,
        }
    }
}

/// Physical parameters of a single lift rotor.
#[derive(Debug, Clone, PartialEq, Reflect, Serialize, Deserialize)]
pub struct RotorConfig {
    /// Rotor hub position in body-local meters.
    pub position: Vec3,
    /// Spin direction viewed from above.
    pub spin: SpinDirection,
    /// Maximum thrust at sea level and [`max_rpm`](Self::max_rpm), newtons (`> 0`).
    pub max_thrust_n: f32,
    /// Reaction torque per newton of thrust (`k_q / k_t`), meters (`> 0`).
    pub torque_ratio_m: f32,
    /// Maximum rotor speed, RPM (`> 0`).
    pub max_rpm: f32,
    /// Armed idle rotor speed, RPM (`0 <= idle_rpm < max_rpm`).
    pub idle_rpm: f32,
    /// First-order motor spin-up time constant, seconds (`>= 0`).
    pub spin_up_tau_s: f32,
    /// First-order motor spin-down time constant, seconds (`>= 0`).
    pub spin_down_tau_s: f32,
}

impl RotorConfig {
    /// Validates every field of this rotor.
    ///
    /// # Errors
    /// Returns [`MultirotorError::InvalidConfig`] naming `rotors[index].<field>`.
    pub fn validate(&self, index: usize) -> Result<(), MultirotorError> {
        let err = |field: &str| MultirotorError::InvalidConfig {
            field: format!("rotors[{index}].{field}"),
        };
        if !self.position.is_finite() {
            return Err(err("position"));
        }
        if !(self.max_thrust_n.is_finite() && self.max_thrust_n > 0.0 && self.max_thrust_n <= 1.0e6) {
            return Err(err("max_thrust_n"));
        }
        if !(self.torque_ratio_m.is_finite() && self.torque_ratio_m > 0.0 && self.torque_ratio_m <= 10.0) {
            return Err(err("torque_ratio_m"));
        }
        if !(self.max_rpm.is_finite() && self.max_rpm > 0.0 && self.max_rpm <= 200_000.0) {
            return Err(err("max_rpm"));
        }
        if !(self.idle_rpm.is_finite() && self.idle_rpm >= 0.0 && self.idle_rpm < self.max_rpm) {
            return Err(err("idle_rpm"));
        }
        if !(self.spin_up_tau_s.is_finite() && (0.0..=10.0).contains(&self.spin_up_tau_s)) {
            return Err(err("spin_up_tau_s"));
        }
        if !(self.spin_down_tau_s.is_finite() && (0.0..=10.0).contains(&self.spin_down_tau_s)) {
            return Err(err("spin_down_tau_s"));
        }
        Ok(())
    }

    /// Idle thrust at sea level, newtons.
    #[must_use]
    pub fn idle_thrust_n(&self) -> f32 {
        let ratio = (self.idle_rpm / self.max_rpm).clamp(0.0, 1.0);
        self.max_thrust_n * ratio * ratio
    }
}

/// Rear high-thrust boost thruster configuration (fighter-style launch and flip-and-burn braking).
#[derive(Debug, Clone, Copy, PartialEq, Reflect, Serialize, Deserialize)]
pub struct BoostConfig {
    /// Maximum boost thrust in newtons (`>= 0`).
    pub max_thrust_n: f32,
    /// Nozzle mount offset in body-local meters.
    pub position: Vec3,
    /// Unit thrust direction in body-local space (default `-Z`, forward).
    pub direction: Vec3,
    /// First-order spool-up time constant, seconds (`>= 0`).
    pub spool_up_tau_s: f32,
    /// First-order spool-down time constant, seconds (`>= 0`).
    pub spool_down_tau_s: f32,
}

impl Default for BoostConfig {
    fn default() -> Self {
        Self {
            max_thrust_n: 360.0,
            position: Vec3::new(0.0, 0.0, 0.25),
            direction: FORWARD,
            spool_up_tau_s: 0.08,
            spool_down_tau_s: 0.06,
        }
    }
}

impl BoostConfig {
    /// Validates every field.
    ///
    /// # Errors
    /// Returns [`MultirotorError::InvalidConfig`].
    pub fn validate(&self) -> Result<(), MultirotorError> {
        let err = |field: &str| MultirotorError::InvalidConfig {
            field: format!("boost.{field}"),
        };
        if !(self.max_thrust_n.is_finite() && (0.0..=1.0e7).contains(&self.max_thrust_n)) {
            return Err(err("max_thrust_n"));
        }
        if !self.position.is_finite() {
            return Err(err("position"));
        }
        if !(self.direction.is_finite() && self.direction.length_squared() > 1.0e-6) {
            return Err(err("direction"));
        }
        if !(self.spool_up_tau_s.is_finite() && (0.0..=10.0).contains(&self.spool_up_tau_s)) {
            return Err(err("spool_up_tau_s"));
        }
        if !(self.spool_down_tau_s.is_finite() && (0.0..=10.0).contains(&self.spool_down_tau_s)) {
            return Err(err("spool_down_tau_s"));
        }
        Ok(())
    }
}

/// Gains and limits for the cascaded SO(3) attitude, rate, altitude and velocity controller.
#[derive(Debug, Clone, Copy, PartialEq, Reflect, Serialize, Deserialize)]
pub struct ControllerConfig {
    /// Maximum pitch/roll tilt angle in Stabilized mode, radians.
    pub max_tilt_rad: f32,
    /// Maximum body angular rates `(pitch, yaw, roll)` in rad/s (Stabilized & Acro).
    pub max_rates_rad_s: Vec3,
    /// Maximum vertical climb/descent speed in Stabilized mode, m/s.
    pub max_climb_speed_m_s: f32,
    /// Outer attitude proportional gains `(pitch, yaw, roll)` in `(rad/s)/rad`.
    pub attitude_kp: Vec3,
    /// Inner body-rate proportional gains `(pitch, yaw, roll)` in `1/s` (multiplied by inertia).
    pub rate_kp: Vec3,
    /// Altitude proportional gain, `1/s²`.
    pub altitude_kp: f32,
    /// Altitude integral gain, `1/s³`.
    pub altitude_ki: f32,
    /// Altitude vertical-velocity damping gain, `1/s`.
    pub altitude_kd: f32,
    /// Clamp on the altitude error integral, m·s.
    pub altitude_integral_limit: f32,
    /// Velocity-tracking proportional gain, `1/s`.
    pub velocity_kp: f32,
}

impl Default for ControllerConfig {
    fn default() -> Self {
        Self {
            max_tilt_rad: 45.0_f32.to_radians(),
            max_rates_rad_s: Vec3::new(6.0, 3.5, 6.0),
            max_climb_speed_m_s: 15.0,
            attitude_kp: Vec3::new(5.5, 3.5, 5.5),
            rate_kp: Vec3::new(11.0, 7.0, 11.0),
            altitude_kp: 4.0,
            altitude_ki: 1.0,
            altitude_kd: 3.5,
            altitude_integral_limit: 4.0,
            velocity_kp: 1.6,
        }
    }
}

impl ControllerConfig {
    /// Validates every gain and limit.
    ///
    /// # Errors
    /// Returns [`MultirotorError::InvalidConfig`].
    pub fn validate(&self) -> Result<(), MultirotorError> {
        let err = |field: &str| MultirotorError::InvalidConfig {
            field: format!("controller.{field}"),
        };
        if !(self.max_tilt_rad.is_finite()
            && self.max_tilt_rad > 0.0
            && self.max_tilt_rad < std::f32::consts::FRAC_PI_2)
        {
            return Err(err("max_tilt_rad"));
        }
        if !(self.max_rates_rad_s.is_finite() && self.max_rates_rad_s.min_element() > 0.0) {
            return Err(err("max_rates_rad_s"));
        }
        if !(self.max_climb_speed_m_s.is_finite() && self.max_climb_speed_m_s > 0.0) {
            return Err(err("max_climb_speed_m_s"));
        }
        if !(self.attitude_kp.is_finite() && self.attitude_kp.min_element() >= 0.0) {
            return Err(err("attitude_kp"));
        }
        if !(self.rate_kp.is_finite() && self.rate_kp.min_element() >= 0.0) {
            return Err(err("rate_kp"));
        }
        if !(self.altitude_kp.is_finite() && self.altitude_kp >= 0.0) {
            return Err(err("altitude_kp"));
        }
        if !(self.altitude_ki.is_finite() && self.altitude_ki >= 0.0) {
            return Err(err("altitude_ki"));
        }
        if !(self.altitude_kd.is_finite() && self.altitude_kd >= 0.0) {
            return Err(err("altitude_kd"));
        }
        if !(self.altitude_integral_limit.is_finite() && self.altitude_integral_limit >= 0.0) {
            return Err(err("altitude_integral_limit"));
        }
        if !(self.velocity_kp.is_finite() && self.velocity_kp >= 0.0) {
            return Err(err("velocity_kp"));
        }
        Ok(())
    }
}

/// Parameters of the 180-degree pitch flip-and-burn braking maneuver.
#[derive(Debug, Clone, Copy, PartialEq, Reflect, Serialize, Deserialize)]
pub struct FlipAndBurnConfig {
    /// Peak pitch rate during the 180-degree flip, rad/s.
    pub flip_rate_rad_s: f32,
    /// Pitch angular acceleration ramp during flip entry and arrest, rad/s².
    pub flip_accel_rad_s2: f32,
    /// Boost throttle applied against travel once flipped (`0..=1`).
    pub burn_throttle: f32,
    /// Forward speed along the original travel direction below which the burn stops, m/s.
    pub stop_speed_m_s: f32,
    /// Minimum burn duration once flipped, seconds.
    pub min_burn_s: f32,
    /// Maximum burn duration before exiting burn, seconds.
    pub max_burn_s: f32,
    /// Roll upright (`180°` about forward) automatically after burning.
    pub auto_roll_out: bool,
}

impl Default for FlipAndBurnConfig {
    fn default() -> Self {
        Self {
            flip_rate_rad_s: 7.5,
            flip_accel_rad_s2: 45.0,
            burn_throttle: 1.0,
            stop_speed_m_s: 5.0,
            min_burn_s: 0.25,
            max_burn_s: 2.5,
            auto_roll_out: true,
        }
    }
}

impl FlipAndBurnConfig {
    /// Validates every parameter.
    ///
    /// # Errors
    /// Returns [`MultirotorError::InvalidConfig`].
    pub fn validate(&self) -> Result<(), MultirotorError> {
        let err = |field: &str| MultirotorError::InvalidConfig {
            field: format!("flip_and_burn.{field}"),
        };
        if !(self.flip_rate_rad_s.is_finite() && self.flip_rate_rad_s > 0.5 && self.flip_rate_rad_s <= 40.0) {
            return Err(err("flip_rate_rad_s"));
        }
        if !(self.flip_accel_rad_s2.is_finite() && self.flip_accel_rad_s2 > 1.0) {
            return Err(err("flip_accel_rad_s2"));
        }
        if !(self.burn_throttle.is_finite() && (0.0..=1.0).contains(&self.burn_throttle)) {
            return Err(err("burn_throttle"));
        }
        if !(self.stop_speed_m_s.is_finite() && self.stop_speed_m_s >= 0.0) {
            return Err(err("stop_speed_m_s"));
        }
        if !(self.min_burn_s.is_finite() && self.min_burn_s >= 0.0) {
            return Err(err("min_burn_s"));
        }
        if !(self.max_burn_s.is_finite() && self.max_burn_s >= self.min_burn_s) {
            return Err(err("max_burn_s"));
        }
        Ok(())
    }
}

/// Parameters of automatic tumble detection and level-flight recovery after a large impulse.
#[derive(Debug, Clone, Copy, PartialEq, Reflect, Serialize, Deserialize)]
pub struct RecoveryConfig {
    /// Body angular speed above which an external shock is classified as a tumble, rad/s.
    pub tumble_rate_rad_s: f32,
    /// Brief aerodynamic/ESC upset window after a shock-tumble trigger before detumble torque
    /// ramps in, seconds.
    pub tumble_stall_s: f32,
    /// Tilt angle from vertical above which stabilized flight triggers automatic righting, rad.
    pub upset_tilt_rad: f32,
    /// Rate-damping gain multiplier during detumble (`>= 1.0`).
    pub detumble_gain_scale: f32,
    /// Maximum body rate while righting upright, rad/s.
    pub righting_max_rate_rad_s: f32,
    /// Tilt tolerance defining level flight, radians.
    pub level_tilt_tol_rad: f32,
    /// Angular speed tolerance defining settled level flight, rad/s.
    pub level_rate_tol_rad_s: f32,
    /// Vertical speed tolerance defining settled level flight, m/s.
    pub level_vertical_speed_tol_m_s: f32,
    /// Time tolerances must hold continuously before returning to normal flight, seconds.
    pub settle_hold_s: f32,
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            tumble_rate_rad_s: 12.0,
            tumble_stall_s: 0.30,
            upset_tilt_rad: 80.0_f32.to_radians(),
            detumble_gain_scale: 1.5,
            righting_max_rate_rad_s: 8.5,
            level_tilt_tol_rad: 5.0_f32.to_radians(),
            level_rate_tol_rad_s: 0.5,
            level_vertical_speed_tol_m_s: 2.0,
            settle_hold_s: 0.15,
        }
    }
}

impl RecoveryConfig {
    /// Validates every parameter.
    ///
    /// # Errors
    /// Returns [`MultirotorError::InvalidConfig`].
    pub fn validate(&self) -> Result<(), MultirotorError> {
        let err = |field: &str| MultirotorError::InvalidConfig {
            field: format!("recovery.{field}"),
        };
        if !(self.tumble_rate_rad_s.is_finite() && self.tumble_rate_rad_s > 0.5) {
            return Err(err("tumble_rate_rad_s"));
        }
        if !(self.tumble_stall_s.is_finite() && (0.0..=2.0).contains(&self.tumble_stall_s)) {
            return Err(err("tumble_stall_s"));
        }
        if !(self.upset_tilt_rad.is_finite()
            && self.upset_tilt_rad > 0.2
            && self.upset_tilt_rad < std::f32::consts::PI)
        {
            return Err(err("upset_tilt_rad"));
        }
        if !(self.detumble_gain_scale.is_finite() && self.detumble_gain_scale >= 1.0) {
            return Err(err("detumble_gain_scale"));
        }
        if !(self.righting_max_rate_rad_s.is_finite() && self.righting_max_rate_rad_s > 0.5) {
            return Err(err("righting_max_rate_rad_s"));
        }
        if !(self.level_tilt_tol_rad.is_finite() && self.level_tilt_tol_rad > 0.0) {
            return Err(err("level_tilt_tol_rad"));
        }
        if !(self.level_rate_tol_rad_s.is_finite() && self.level_rate_tol_rad_s > 0.0) {
            return Err(err("level_rate_tol_rad_s"));
        }
        if !(self.level_vertical_speed_tol_m_s.is_finite() && self.level_vertical_speed_tol_m_s > 0.0) {
            return Err(err("level_vertical_speed_tol_m_s"));
        }
        if !(self.settle_hold_s.is_finite() && self.settle_hold_s >= 0.0) {
            return Err(err("settle_hold_s"));
        }
        Ok(())
    }
}

/// Complete physical and controller configuration of a multirotor flight body.
#[derive(Debug, Clone, PartialEq, Reflect, Serialize, Deserialize)]
pub struct MultirotorConfig {
    /// Preset label for telemetry and procedural geometry.
    pub layout: MultirotorLayout,
    /// Total airframe mass in kilograms (`> 0`).
    pub mass: f32,
    /// Center of mass in body-local meters.
    pub center_of_mass: Vec3,
    /// Diagonal principal moments of inertia in body-local kg·m² (`> 0`).
    pub inertia: Vec3,
    /// Box collider half extents in body-local meters (`> 0`).
    pub chassis_half_extents: Vec3,
    /// Anisotropic quadratic drag area (`Cd * A`) along body `(X, Y, Z)`, m².
    pub drag_area: Vec3,
    /// Linear rotor-disk induced drag coefficient (H-force) in horizontal body axes, N/(m/s).
    pub rotor_linear_drag: f32,
    /// Linear rotational aerodynamic damping in body axes, N·m/(rad/s).
    pub angular_drag_linear: Vec3,
    /// Quadratic rotational aerodynamic damping in body axes, N·m/(rad/s)².
    pub angular_drag_quad: Vec3,
    /// Lift rotors (`4..=8`).
    pub rotors: Vec<RotorConfig>,
    /// Rear jet boost thruster.
    pub boost: BoostConfig,
    /// Attitude/rate/altitude/velocity controller tuning.
    pub controller: ControllerConfig,
    /// Flip-and-burn maneuver tuning.
    pub flip_and_burn: FlipAndBurnConfig,
    /// Tumble detection and automatic recovery tuning.
    pub recovery: RecoveryConfig,
}

impl Default for MultirotorConfig {
    fn default() -> Self {
        Self::quad_x()
    }
}

impl MultirotorConfig {
    /// High-agility 4 kg camera quadrotor (X layout) with 3.67:1 lift TWR and 360 N rear boost.
    #[must_use]
    pub fn quad_x() -> Self {
        let arm = 0.38_f32;
        let d = arm * FRAC_1_SQRT_2;
        let rotor = |pos: Vec3, spin: SpinDirection| RotorConfig {
            position: pos,
            spin,
            max_thrust_n: 36.0,
            torque_ratio_m: 0.032,
            max_rpm: 14_000.0,
            idle_rpm: 1_200.0,
            spin_up_tau_s: 0.030,
            spin_down_tau_s: 0.050,
        };
        Self {
            layout: MultirotorLayout::QuadX,
            mass: 4.0,
            center_of_mass: Vec3::ZERO,
            inertia: Vec3::new(0.08, 0.14, 0.08),
            chassis_half_extents: Vec3::new(0.32, 0.10, 0.32),
            drag_area: Vec3::new(0.055, 0.14, 0.020),
            rotor_linear_drag: 0.08,
            angular_drag_linear: Vec3::splat(0.015),
            angular_drag_quad: Vec3::splat(0.004),
            rotors: vec![
                rotor(Vec3::new(d, 0.04, -d), SpinDirection::Ccw),
                rotor(Vec3::new(-d, 0.04, d), SpinDirection::Ccw),
                rotor(Vec3::new(-d, 0.04, -d), SpinDirection::Cw),
                rotor(Vec3::new(d, 0.04, d), SpinDirection::Cw),
            ],
            boost: BoostConfig::default(),
            controller: ControllerConfig::default(),
            flip_and_burn: FlipAndBurnConfig::default(),
            recovery: RecoveryConfig::default(),
        }
    }

    /// Heavy-lift 5.5 kg camera hexarotor (X layout, 6 rotors) with 3.56:1 lift TWR and 480 N rear
    /// boost.
    #[must_use]
    pub fn hex_x() -> Self {
        let radius = 0.44_f32;
        let angles_deg: [(f32, SpinDirection); 6] = [
            (30.0, SpinDirection::Ccw),
            (90.0, SpinDirection::Cw),
            (150.0, SpinDirection::Ccw),
            (210.0, SpinDirection::Cw),
            (270.0, SpinDirection::Ccw),
            (330.0, SpinDirection::Cw),
        ];
        let rotors = angles_deg
            .iter()
            .map(|&(deg, spin)| {
                let rad = deg.to_radians();
                let (s, c) = det_math::sin_cos(rad);
                // 0 deg is forward (-Z), clockwise around +Y toward +X.
                let pos = Vec3::new(radius * s, 0.04, -radius * c);
                RotorConfig {
                    position: pos,
                    spin,
                    max_thrust_n: 32.0,
                    torque_ratio_m: 0.032,
                    max_rpm: 13_500.0,
                    idle_rpm: 1_200.0,
                    spin_up_tau_s: 0.032,
                    spin_down_tau_s: 0.052,
                }
            })
            .collect();
        Self {
            layout: MultirotorLayout::HexX,
            mass: 5.5,
            center_of_mass: Vec3::ZERO,
            inertia: Vec3::new(0.12, 0.21, 0.12),
            chassis_half_extents: Vec3::new(0.42, 0.11, 0.42),
            drag_area: Vec3::new(0.068, 0.18, 0.026),
            rotor_linear_drag: 0.10,
            angular_drag_linear: Vec3::splat(0.020),
            angular_drag_quad: Vec3::splat(0.005),
            rotors,
            boost: BoostConfig {
                max_thrust_n: 480.0,
                position: Vec3::new(0.0, 0.0, 0.30),
                ..BoostConfig::default()
            },
            controller: ControllerConfig::default(),
            flip_and_burn: FlipAndBurnConfig::default(),
            recovery: RecoveryConfig::default(),
        }
    }

    /// Preset for `layout`.
    #[must_use]
    pub fn for_layout(layout: MultirotorLayout) -> Self {
        match layout {
            MultirotorLayout::QuadX => Self::quad_x(),
            MultirotorLayout::HexX => Self::hex_x(),
        }
    }

    /// Combined maximum vertical thrust of all rotors at sea level, newtons.
    #[must_use]
    pub fn max_total_thrust_n(&self) -> f32 {
        self.rotors.iter().map(|r| r.max_thrust_n).sum()
    }

    /// Collective throttle fraction (`0..=1`) that balances gravity `gravity_m_s2` in level sea-level
    /// hover.
    #[must_use]
    pub fn hover_collective(&self, gravity_m_s2: f32) -> f32 {
        let max_t = self.max_total_thrust_n();
        if max_t > 0.0 && gravity_m_s2.is_finite() {
            (self.mass * gravity_m_s2.abs() / max_t).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Validates all configuration parameters and verifies the control-allocation mixer is full rank.
    ///
    /// # Errors
    /// Returns [`MultirotorError`] describing the first invalid field or singular rotor geometry.
    pub fn validate(&self) -> Result<(), MultirotorError> {
        let err = |field: &str| MultirotorError::InvalidConfig { field: field.into() };
        if !(self.mass.is_finite() && self.mass > 0.0 && self.mass <= 1.0e6) {
            return Err(err("mass"));
        }
        if !self.center_of_mass.is_finite() {
            return Err(err("center_of_mass"));
        }
        if !(self.inertia.is_finite() && self.inertia.min_element() > 0.0) {
            return Err(err("inertia"));
        }
        if !(self.chassis_half_extents.is_finite() && self.chassis_half_extents.min_element() > 0.0) {
            return Err(err("chassis_half_extents"));
        }
        if !(self.drag_area.is_finite() && self.drag_area.min_element() >= 0.0) {
            return Err(err("drag_area"));
        }
        if !(self.rotor_linear_drag.is_finite() && self.rotor_linear_drag >= 0.0) {
            return Err(err("rotor_linear_drag"));
        }
        if !(self.angular_drag_linear.is_finite() && self.angular_drag_linear.min_element() >= 0.0) {
            return Err(err("angular_drag_linear"));
        }
        if !(self.angular_drag_quad.is_finite() && self.angular_drag_quad.min_element() >= 0.0) {
            return Err(err("angular_drag_quad"));
        }
        if self.rotors.len() < MIN_ROTORS {
            return Err(MultirotorError::TooFewRotors {
                count: self.rotors.len(),
            });
        }
        if self.rotors.len() > MAX_ROTORS {
            return Err(MultirotorError::TooManyRotors {
                count: self.rotors.len(),
            });
        }
        for (i, rotor) in self.rotors.iter().enumerate() {
            rotor.validate(i)?;
        }
        self.boost.validate()?;
        self.controller.validate()?;
        self.flip_and_burn.validate()?;
        self.recovery.validate()?;
        let _ = compute_mixer(&self.rotors, self.center_of_mass)?;
        Ok(())
    }
}

/// Precomputed Moore-Penrose pseudoinverse `M^+` (`N x 4`) mapping desired
/// `(collective_thrust, tau_pitch_x, tau_yaw_y, tau_roll_z)` to per-rotor thrusts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RotorMixer {
    /// Active rotor count (`4..=MAX_ROTORS`).
    pub count: usize,
    /// Rows of `M^+`: `rows[i]` holds `(w_thrust, w_pitch_x, w_yaw_y, w_roll_z)` for rotor `i`.
    pub rows: [Vec4; MAX_ROTORS],
}

/// Computes the exact Moore-Penrose pseudoinverse `M^T (M M^T)^-1` of the `4 x N` effectiveness
/// matrix for `rotors` about `center_of_mass`.
pub(crate) fn compute_mixer(
    rotors: &[RotorConfig],
    center_of_mass: Vec3,
) -> Result<RotorMixer, MultirotorError> {
    let n = rotors.len();
    if n < MIN_ROTORS {
        return Err(MultirotorError::TooFewRotors { count: n });
    }
    if n > MAX_ROTORS {
        return Err(MultirotorError::TooManyRotors { count: n });
    }
    // Effectiveness matrix M (4 x N):
    // row 0: +1 (total thrust along +Y)
    // row 1: -(pos.z - com.z) (pitch torque about +X from upward thrust)
    // row 2: -spin.sign() * torque_ratio_m (yaw reaction torque about +Y)
    // row 3: +(pos.x - com.x) (roll torque about +Z from upward thrust)
    let mut m = [[0.0_f64; MAX_ROTORS]; 4];
    for (i, rotor) in rotors.iter().enumerate() {
        let r = rotor.position - center_of_mass;
        m[0][i] = 1.0;
        m[1][i] = -f64::from(r.z);
        m[2][i] = -f64::from(rotor.spin.sign()) * f64::from(rotor.torque_ratio_m);
        m[3][i] = f64::from(r.x);
    }

    // Gram matrix G = M * M^T (4 x 4), augmented with I_4 for Gauss-Jordan inversion.
    let mut aug = [[0.0_f64; 8]; 4];
    for r in 0..4 {
        for c in 0..4 {
            let mut sum = 0.0_f64;
            for (&mr, &mc) in m[r].iter().take(n).zip(m[c].iter().take(n)) {
                sum += mr * mc;
            }
            aug[r][c] = sum;
        }
        aug[r][4 + r] = 1.0;
    }

    for col in 0..4 {
        let mut pivot_row = col;
        let mut best = aug[col][col].abs();
        for (row, rvals) in aug.iter().enumerate().skip(col + 1) {
            let v = rvals[col].abs();
            if v > best {
                best = v;
                pivot_row = row;
            }
        }
        if !best.is_finite() || best < 1.0e-12 {
            return Err(MultirotorError::SingularMixer);
        }
        if pivot_row != col {
            aug.swap(col, pivot_row);
        }
        let inv_pivot = 1.0 / aug[col][col];
        for entry in &mut aug[col] {
            *entry *= inv_pivot;
        }
        let pivot_line = aug[col];
        for (row, line) in aug.iter_mut().enumerate() {
            if row == col {
                continue;
            }
            let factor = line[col];
            if factor != 0.0 {
                for (dst, &src) in line.iter_mut().zip(&pivot_line) {
                    *dst -= factor * src;
                }
            }
        }
    }

    let mut rows = [Vec4::ZERO; MAX_ROTORS];
    for (i, out) in rows.iter_mut().enumerate().take(n) {
        let mut w = [0.0_f32; 4];
        for (c, slot) in w.iter_mut().enumerate() {
            let mut sum = 0.0_f64;
            for (r, line) in aug.iter().enumerate() {
                sum += m[r][i] * line[4 + c];
            }
            if !sum.is_finite() {
                return Err(MultirotorError::SingularMixer);
            }
            *slot = sum as f32;
        }
        *out = Vec4::from_array(w);
    }

    Ok(RotorMixer { count: n, rows })
}
