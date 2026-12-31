// SPDX-License-Identifier: MPL-2.0
//! Flight modes, commands, telemetry and cascaded SO(3) flight controller for multirotors
//! (ADR-15927).
//!
//! Control architecture (Lee, Leok & McClamroch 2010; Mellinger & Kumar 2011):
//! - Outer SO(3) geometric attitude loop maps quaternion error `R^T R_d` onto body angular rate
//!   setpoints without Euler gimbal lock.
//! - Inner rate loop computes body-frame torque `I * (K_w * e_w) + w x (I * w)` (inertia-scaled
//!   proportional control with Euler gyroscopic decoupling).
//! - Priority control allocation maps `(collective, tau_x, tau_y, tau_z)` through the precomputed
//!   Moore-Penrose pseudoinverse `M^+` onto per-rotor thrust commands while preserving pitch/roll
//!   authority under saturation.
//! - Autonomous state machines implement the 180-degree pitch flip-and-burn maneuver and
//!   detumble-right-arrest recovery after large external impulses.

use std::f32::consts::{PI, TAU};

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_detsim::math as det_math;
use serde::{Deserialize, Serialize};

use super::seam::MultirotorBodyState;
use super::{FORWARD, MAX_ROTORS, MultirotorConfig, RIGHT, RotorMixer, SpinDirection, UP};

/// Active pilot control mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Reflect, Serialize, Deserialize)]
pub enum FlightMode {
    /// Attitude-stabilized flight with optional altitude hold: pitch and roll sticks command tilt
    /// angles, yaw commands yaw rate, and releasing the sticks levels the airframe.
    #[default]
    Stabilized,
    /// Direct body-rate acrobatic mode: pitch, roll and yaw sticks command angular velocities, and
    /// collective directly commands rotor thrust fraction.
    Acro,
}

impl FlightMode {
    /// Stable lowercase name (`"stabilized"` or `"acro"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Stabilized => "stabilized",
            Self::Acro => "acro",
        }
    }

    /// Parses `"stabilized"` or `"acro"`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "stabilized" => Some(Self::Stabilized),
            "acro" => Some(Self::Acro),
            _ => None,
        }
    }
}

/// High-level autonomous maneuver / recovery phase of the multirotor flight controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Reflect, Serialize, Deserialize)]
pub enum FlightPhase {
    /// Standard pilot or setpoint flight (`Stabilized` or `Acro`).
    #[default]
    Normal,
    /// Executing the 180-degree pitch rotation of a flip-and-burn maneuver.
    FlipPitching,
    /// Burning the rear boost thruster against prior travel velocity after flipping 180 degrees.
    FlipBurning,
    /// Rolling upright after a flip-and-burn deceleration completes.
    FlipLevelOut,
    /// Free tumbling immediately following a large external shock impulse.
    Tumbling,
    /// Automatic recovery controller actively detumbling, righting and arresting the airframe.
    Recovering,
}

impl FlightPhase {
    /// Stable lowercase name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::FlipPitching => "flip_pitching",
            Self::FlipBurning => "flip_burning",
            Self::FlipLevelOut => "flip_level_out",
            Self::Tumbling => "tumbling",
            Self::Recovering => "recovering",
        }
    }
}

/// Command setpoints fed to a multirotor each fixed step.
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[reflect(Component, Default)]
pub struct MultirotorCommand {
    /// Pilot control mode (`Stabilized` or `Acro`).
    pub mode: FlightMode,
    /// Pitch input in `-1..=1` (`+1` nose up; in Stabilized scales tilt, in Acro scales rate).
    pub pitch: f32,
    /// Roll input in `-1..=1` (`+1` right wing down; in Stabilized scales bank, in Acro scales rate).
    pub roll: f32,
    /// Yaw input in `-1..=1` (`+1` nose right yaw rate).
    pub yaw: f32,
    /// Vertical climb command in `-1..=1` (used in `Stabilized` mode).
    pub climb: f32,
    /// Direct collective thrust fraction in `0..=1` (used in `Acro` mode, or when `altitude_hold`
    /// is disabled).
    pub collective: f32,
    /// Rear jet boost thruster throttle in `0..=1`.
    pub boost: f32,
    /// Whether `Stabilized` mode automatically holds altitude when `climb` is neutral.
    pub altitude_hold: bool,
    /// Explicit world altitude target (meters above sea level) when `Some`.
    pub target_altitude: Option<f32>,
    /// Explicit heading target in radians (`0` = `-Z`, `+` clockwise toward `+X`) when `Some`.
    pub target_heading_rad: Option<f32>,
    /// Optional world-space velocity target in m/s (for automated chase/match maneuvers).
    pub target_velocity: Option<Vec3>,
    /// Edge-triggered flag: when `true`, initiates a flip-and-burn maneuver on the next step.
    pub trigger_flip_and_burn: bool,
    /// Edge-triggered flag: when `true`, cancels an active flip-and-burn maneuver.
    pub cancel_flip_and_burn: bool,
    /// Enables automatic tumble detection and level-flight recovery after large impulses.
    pub auto_recovery: bool,
}

impl Default for MultirotorCommand {
    fn default() -> Self {
        Self {
            mode: FlightMode::Stabilized,
            pitch: 0.0,
            roll: 0.0,
            yaw: 0.0,
            climb: 0.0,
            collective: 0.0,
            boost: 0.0,
            altitude_hold: true,
            target_altitude: None,
            target_heading_rad: None,
            target_velocity: None,
            trigger_flip_and_burn: false,
            cancel_flip_and_burn: false,
            auto_recovery: true,
        }
    }
}

impl MultirotorCommand {
    /// Clamps every numeric field into its valid domain and replaces non-finite inputs with safe
    /// defaults.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let clamp = |v: f32, lo: f32, hi: f32| if v.is_finite() { v.clamp(lo, hi) } else { 0.0 };
        Self {
            mode: self.mode,
            pitch: clamp(self.pitch, -1.0, 1.0),
            roll: clamp(self.roll, -1.0, 1.0),
            yaw: clamp(self.yaw, -1.0, 1.0),
            climb: clamp(self.climb, -1.0, 1.0),
            collective: clamp(self.collective, 0.0, 1.0),
            boost: clamp(self.boost, 0.0, 1.0),
            altitude_hold: self.altitude_hold,
            target_altitude: self.target_altitude.filter(|v| v.is_finite()),
            target_heading_rad: self.target_heading_rad.filter(|v| v.is_finite()),
            target_velocity: self.target_velocity.filter(|v| v.is_finite()),
            trigger_flip_and_burn: self.trigger_flip_and_burn,
            cancel_flip_and_burn: self.cancel_flip_and_burn,
            auto_recovery: self.auto_recovery,
        }
    }
}

/// Exposed per-rotor state for telemetry, rotor visual animation and audio synthesis.
#[derive(Debug, Clone, Copy, PartialEq, Reflect, Serialize, Deserialize)]
pub struct RotorTelemetry {
    /// Body-local rotor hub position, meters.
    pub position: Vec3,
    /// Spin direction viewed from above.
    pub spin: SpinDirection,
    /// Instantaneous rotor speed, RPM.
    pub rpm: f32,
    /// Normalized rotor speed (`rpm / max_rpm`) in `0..=1`.
    pub normalized_rpm: f32,
    /// Instantaneous upward thrust produced by this rotor, newtons.
    pub thrust_n: f32,
    /// Normalized motor torque/power load in `0..=1` (combines steady aerodynamic drag torque and
    /// spin-up acceleration effort for motor sound synthesis).
    pub load: f32,
    /// Signed reaction yaw torque applied by this rotor to the airframe along body `+Y`, N·m.
    pub reaction_torque_nm: f32,
}

impl Default for RotorTelemetry {
    fn default() -> Self {
        Self {
            position: Vec3::ZERO,
            spin: SpinDirection::Ccw,
            rpm: 0.0,
            normalized_rpm: 0.0,
            thrust_n: 0.0,
            load: 0.0,
            reaction_torque_nm: 0.0,
        }
    }
}

/// Exposed multirotor flight telemetry updated every fixed step (for audio, camera, UI and agent
/// inspection).
#[derive(Component, Reflect, Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[reflect(Component, Default)]
pub struct MultirotorTelemetry {
    /// World position of the body origin, meters.
    pub position: Vec3,
    /// Body orientation in world space.
    pub rotation: Quat,
    /// World linear velocity, m/s.
    pub linear_velocity: Vec3,
    /// Body-local linear velocity (`-z` forward, `+x` right, `+y` up), m/s.
    pub body_velocity: Vec3,
    /// World angular velocity, rad/s.
    pub angular_velocity: Vec3,
    /// Body-local angular velocity (`+x` pitch up, `+y` yaw left, `+z` roll left), rad/s.
    pub body_rates: Vec3,
    /// World speed (`linear_velocity.length()`), m/s.
    pub speed: f32,
    /// Altitude above `AeroEnvironment::sea_level_y`, meters.
    pub altitude: f32,
    /// Heading angle in radians (`0` facing `-Z`, `+` clockwise toward `+X`).
    pub heading_rad: f32,
    /// Pitch angle in radians (`+` nose up).
    pub pitch_rad: f32,
    /// Roll angle in radians (`+` right wing down).
    pub roll_rad: f32,
    /// Actual spooled rear boost throttle (`0..=1`).
    pub boost_throttle: f32,
    /// Actual rear boost thrust, newtons.
    pub boost_thrust_n: f32,
    /// Active pilot mode.
    pub mode: FlightMode,
    /// Active autonomous maneuver / recovery phase.
    pub phase: FlightPhase,
    /// Cumulative full body rotations (`angle / 2π`) experienced during the current or most recent
    /// tumble event.
    pub tumble_rotations: f32,
    /// Duration of the most recently completed 180-degree flip-and-burn pitch flip, seconds.
    pub last_flip_duration_s: Option<f32>,
    /// Duration of the most recently completed tumble recovery (from upset trigger to level
    /// flight), seconds.
    pub last_recovery_duration_s: Option<f32>,
    /// Per-rotor RPM, thrust, load and reaction torque in configuration order.
    pub rotors: Vec<RotorTelemetry>,
    /// Fixed steps executed so far.
    pub steps: u64,
}

/// Extracts `(heading, pitch, roll)` in radians from a body rotation using deterministic pinned
/// `libm` math.
///
/// - `heading`: `0` facing `-Z`, positive clockwise toward `+X`.
/// - `pitch`: positive nose up.
/// - `roll`: positive right wing down.
#[must_use]
pub fn multirotor_attitude(rotation: Quat) -> (f32, f32, f32) {
    let forward = rotation * FORWARD;
    let right = rotation * RIGHT;
    let heading = det_math::atan2(forward.x, -forward.z);
    let pitch = det_math::asin(forward.y.clamp(-1.0, 1.0));
    let level_right = Vec3::new(-forward.z, 0.0, forward.x).normalize_or(RIGHT);
    let up_across = level_right.cross(forward).normalize_or(UP);
    let roll = det_math::atan2(-right.dot(up_across), right.dot(level_right));
    (heading, pitch, roll)
}

/// Constructs a unit quaternion from axis and angle using `regia_detsim::math::sin_cos` so no
/// platform `libm` enters the flight path.
#[must_use]
pub(crate) fn det_quat_from_axis_angle(axis: Vec3, angle: f32) -> Quat {
    let unit = axis.normalize_or(UP);
    let (s, c) = det_math::sin_cos(0.5 * angle);
    Quat::from_xyzw(unit.x * s, unit.y * s, unit.z * s, c)
}

/// Builds a world orientation from `(heading, pitch, roll)` in radians using deterministic math.
#[must_use]
pub(crate) fn attitude_quat(heading: f32, pitch: f32, roll: f32) -> Quat {
    let q_yaw = det_quat_from_axis_angle(UP, -heading);
    let q_pitch = det_quat_from_axis_angle(RIGHT, pitch);
    let q_roll = det_quat_from_axis_angle(FORWARD, roll);
    (q_yaw * q_pitch * q_roll).normalize()
}

/// Shortest-arc axis-angle rotation error in body axes from `current` to `target`.
///
/// Accurate across the full `[0, π]` range without sine-foldback shrinkage near 180 degrees.
#[must_use]
pub(crate) fn rotation_error_body(current: Quat, target: Quat) -> Vec3 {
    let mut q_err = (current.inverse() * target).normalize();
    if q_err.w < 0.0 {
        q_err = -q_err;
    }
    let v = Vec3::new(q_err.x, q_err.y, q_err.z);
    let v_len = v.length();
    if v_len < 1.0e-6 {
        2.0 * v
    } else {
        let angle = 2.0 * det_math::atan2(v_len, q_err.w);
        v * (angle / v_len)
    }
}

/// Wraps an angle in radians into `(-π, π]`; an angle that is not finite gives 0. The remainder is
/// exact, so any finite angle takes one step, however many turns it holds.
#[must_use]
pub(crate) fn wrap_angle(angle: f32) -> f32 {
    if !angle.is_finite() {
        return 0.0;
    }
    let a = angle % TAU;
    if a > PI {
        a - TAU
    } else if a <= -PI {
        a + TAU
    } else {
        a
    }
}

/// Horizontal heading of a body, falling back cleanly when nose is nearly vertical.
#[must_use]
fn level_heading_of(rotation: Quat) -> f32 {
    let fwd = rotation * FORWARD;
    let horiz_fwd = Vec3::new(fwd.x, 0.0, fwd.z);
    if horiz_fwd.length_squared() > 1.0e-4 {
        return det_math::atan2(horiz_fwd.x, -horiz_fwd.z);
    }
    // Nose nearly vertical: derive heading from the horizontal projection of body up/down.
    let up = rotation * UP;
    let fallback = if fwd.y > 0.0 { -up } else { up };
    let horiz = Vec3::new(fallback.x, 0.0, fallback.z);
    if horiz.length_squared() > 1.0e-4 {
        det_math::atan2(horiz.x, -horiz.z)
    } else {
        0.0
    }
}

/// Environment parameters passed into one flight-controller step.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ControlStepEnv {
    pub gravity: Vec3,
    pub sea_level_y: f32,
    pub density_ratio: f32,
    pub dt: f32,
}

/// Shared read-only context derived once per control step.
struct StepContext<'a> {
    config: &'a MultirotorConfig,
    mixer: &'a RotorMixer,
    body: &'a MultirotorBodyState,
    body_rates: Vec3,
    g_mag: f32,
    sea_level_y: f32,
    density_ratio: f32,
    max_total_thrust: f32,
    dt: f32,
}

/// Output of one control-law tick before motor lag integration.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ControlOutput {
    /// Commanded sea-level-equivalent thrust for each rotor, newtons (`0..rotor_count`).
    pub rotor_thrust_cmds: [f32; MAX_ROTORS],
    /// Commanded rear boost throttle (`0..=1`).
    pub boost_cmd: f32,
}

/// Internal persistent controller state (integrators, latched setpoints and maneuver machines).
#[derive(Debug, Clone)]
pub(crate) struct FlightControllerState {
    pub phase: FlightPhase,
    pub target_heading: f32,
    pub latched_altitude: Option<f32>,
    pub alt_integral: f32,
    // Flip-and-burn state.
    pub flip_entry_quat: Quat,
    pub flip_entry_forward: Vec3,
    pub flip_entry_heading: f32,
    pub flip_angle_ref: f32,
    pub flip_rate_ref: f32,
    pub flip_elapsed_s: f32,
    pub burn_elapsed_s: f32,
    pub rollout_angle_ref: f32,
    pub rollout_rate_ref: f32,
    pub last_flip_duration_s: Option<f32>,
    // Tumble and recovery state.
    pub tumble_angle_rad: f32,
    pub tumble_stall_remaining: f32,
    pub recovery_elapsed_s: f32,
    pub settle_timer_s: f32,
    pub last_recovery_duration_s: Option<f32>,
}

impl FlightControllerState {
    pub fn new(initial_position: Vec3, initial_rotation: Quat) -> Self {
        let (heading, _, _) = multirotor_attitude(initial_rotation);
        Self {
            phase: FlightPhase::Normal,
            target_heading: heading,
            latched_altitude: Some(initial_position.y),
            alt_integral: 0.0,
            flip_entry_quat: initial_rotation,
            flip_entry_forward: FORWARD,
            flip_entry_heading: heading,
            flip_angle_ref: 0.0,
            flip_rate_ref: 0.0,
            flip_elapsed_s: 0.0,
            burn_elapsed_s: 0.0,
            rollout_angle_ref: 0.0,
            rollout_rate_ref: 0.0,
            last_flip_duration_s: None,
            tumble_angle_rad: 0.0,
            tumble_stall_remaining: 0.0,
            recovery_elapsed_s: 0.0,
            settle_timer_s: 0.0,
            last_recovery_duration_s: None,
        }
    }

    /// Evaluates one control step and allocates per-rotor thrust + rear boost throttle.
    pub fn step(
        &mut self,
        config: &MultirotorConfig,
        mixer: &RotorMixer,
        body: &MultirotorBodyState,
        cmd: &MultirotorCommand,
        env: ControlStepEnv,
    ) -> ControlOutput {
        let body_rates = body.rotation.inverse() * body.angular_velocity;
        let g_mag = env.gravity.length().max(0.0);
        let max_total_thrust = config.max_total_thrust_n() * env.density_ratio.max(0.1);
        let up_world = body.rotation * UP;
        let tilt_angle = det_math::acos(up_world.y.clamp(-1.0, 1.0));
        let ang_speed = body_rates.length();
        let ctx = StepContext {
            config,
            mixer,
            body,
            body_rates,
            g_mag,
            sea_level_y: env.sea_level_y,
            density_ratio: env.density_ratio,
            max_total_thrust,
            dt: env.dt,
        };

        // Cancel flip-and-burn if requested.
        if cmd.cancel_flip_and_burn
            && matches!(
                self.phase,
                FlightPhase::FlipPitching | FlightPhase::FlipBurning | FlightPhase::FlipLevelOut
            )
        {
            self.phase = FlightPhase::Normal;
            self.target_heading = level_heading_of(body.rotation);
            self.latched_altitude = Some(body.translation.y - ctx.sea_level_y);
            self.alt_integral = 0.0;
        }

        // Check tumble/upset transition while in normal flight (never during an intentional flip).
        if cmd.auto_recovery && self.phase == FlightPhase::Normal {
            if ang_speed >= config.recovery.tumble_rate_rad_s {
                self.phase = FlightPhase::Tumbling;
                self.tumble_angle_rad = 0.0;
                self.tumble_stall_remaining = config.recovery.tumble_stall_s;
                self.recovery_elapsed_s = 0.0;
                self.settle_timer_s = 0.0;
            } else if cmd.mode == FlightMode::Stabilized && tilt_angle >= config.recovery.upset_tilt_rad {
                self.phase = FlightPhase::Recovering;
                self.tumble_angle_rad = 0.0;
                self.tumble_stall_remaining = 0.0;
                self.recovery_elapsed_s = 0.0;
                self.settle_timer_s = 0.0;
            }
        }

        // Trigger flip-and-burn from normal flight.
        if cmd.trigger_flip_and_burn && self.phase == FlightPhase::Normal {
            let vel_horiz = Vec3::new(body.linear_velocity.x, 0.0, body.linear_velocity.z);
            let fwd_world = body.rotation * FORWARD;
            let fwd_horiz = Vec3::new(fwd_world.x, 0.0, fwd_world.z);
            let entry_forward = if vel_horiz.length_squared() > 1.0 {
                vel_horiz.normalize()
            } else if fwd_horiz.length_squared() > 1.0e-4 {
                fwd_horiz.normalize()
            } else {
                FORWARD
            };
            let entry_heading = det_math::atan2(entry_forward.x, -entry_forward.z);
            self.flip_entry_forward = entry_forward;
            self.flip_entry_heading = entry_heading;
            self.flip_entry_quat = det_quat_from_axis_angle(UP, -entry_heading);
            self.flip_angle_ref = 0.0;
            self.flip_rate_ref = 0.0;
            self.flip_elapsed_s = 0.0;
            self.burn_elapsed_s = 0.0;
            self.rollout_angle_ref = 0.0;
            self.rollout_rate_ref = 0.0;
            self.phase = FlightPhase::FlipPitching;
        }

        match self.phase {
            FlightPhase::Tumbling => {
                self.recovery_elapsed_s += ctx.dt;
                self.tumble_angle_rad += ang_speed * ctx.dt;
                self.tumble_stall_remaining -= ctx.dt;
                if self.tumble_stall_remaining <= 0.0 {
                    self.phase = FlightPhase::Recovering;
                }
                let mut cmds = [0.0_f32; MAX_ROTORS];
                for (i, rotor) in config.rotors.iter().enumerate() {
                    cmds[i] = rotor.idle_thrust_n();
                }
                ControlOutput {
                    rotor_thrust_cmds: cmds,
                    boost_cmd: 0.0,
                }
            }
            FlightPhase::Recovering => self.step_recovery(&ctx),
            FlightPhase::FlipPitching => self.step_flip_pitching(&ctx),
            FlightPhase::FlipBurning => self.step_flip_burning(&ctx),
            FlightPhase::FlipLevelOut => self.step_flip_level_out(&ctx),
            FlightPhase::Normal => self.step_normal(&ctx, cmd),
        }
    }

    fn step_normal(&mut self, ctx: &StepContext<'_>, cmd: &MultirotorCommand) -> ControlOutput {
        let StepContext {
            config,
            mixer,
            body,
            body_rates,
            g_mag,
            sea_level_y,
            density_ratio,
            max_total_thrust,
            dt,
        } = *ctx;
        let ctrl = &config.controller;
        let up_world = body.rotation * UP;
        let altitude = body.translation.y - sea_level_y;

        if cmd.mode == FlightMode::Acro {
            // Direct body-rate tracking + direct collective thrust.
            let omega_des = Vec3::new(
                cmd.pitch * ctrl.max_rates_rad_s.x,
                -cmd.yaw * ctrl.max_rates_rad_s.y,
                -cmd.roll * ctrl.max_rates_rad_s.z,
            );
            let tau = rate_torque(body.principal_inertia, body_rates, omega_des, ctrl.rate_kp);
            let total_thrust = cmd.collective * max_total_thrust;
            let rotor_thrust_cmds = allocate_rotors(
                config,
                mixer,
                total_thrust / density_ratio.max(0.1),
                tau / density_ratio.max(0.1),
            );
            self.target_heading = level_heading_of(body.rotation);
            self.latched_altitude = Some(altitude);
            self.alt_integral = 0.0;
            return ControlOutput {
                rotor_thrust_cmds,
                boost_cmd: cmd.boost,
            };
        }

        // Stabilized mode (with optional velocity setpoint and altitude hold).
        let (target_pitch, target_roll, mut boost_cmd, mut omega_ff) = if let Some(target_vel) =
            cmd.target_velocity
        {
            let vel_err = target_vel - body.linear_velocity;
            let fwd_world = body.rotation * FORWARD;
            let fwd_horiz = Vec3::new(fwd_world.x, 0.0, fwd_world.z).normalize_or(FORWARD);
            let right_horiz = Vec3::new(-fwd_horiz.z, 0.0, fwd_horiz.x).normalize_or(RIGHT);

            // Steer heading toward horizontal target velocity when moving fast enough.
            let target_horiz = Vec3::new(target_vel.x, 0.0, target_vel.z);
            if target_horiz.length_squared() > 4.0 && cmd.target_heading_rad.is_none() {
                self.target_heading = det_math::atan2(target_horiz.x, -target_horiz.z);
            } else if let Some(h) = cmd.target_heading_rad {
                self.target_heading = wrap_angle(h);
            }

            let a_des = vel_err * ctrl.velocity_kp;
            let a_fwd = a_des.dot(fwd_horiz);
            let a_right = a_des.dot(right_horiz);

            // Engage rear boost when commanding strong forward acceleration or high chase speed.
            let forward_speed = body.linear_velocity.dot(fwd_horiz);
            let drag_est =
                0.5 * 1.225 * density_ratio * config.drag_area.z * forward_speed * forward_speed.abs()
                    + config.rotor_linear_drag * forward_speed;
            let force_fwd = body.mass * a_fwd + drag_est;
            let boost_needed = if config.boost.max_thrust_n > 1.0
                && (target_horiz.length() > 25.0 || force_fwd > body.mass * g_mag * 0.6)
            {
                (force_fwd / config.boost.max_thrust_n).clamp(0.0, 1.0)
            } else {
                0.0
            };
            // Tilt rotor thrust only for the portion of forward force not already supplied by
            // rear boost (remains level when boost matches desired forward force + drag).
            let rem_fwd_acc =
                ((force_fwd - boost_needed * config.boost.max_thrust_n) / body.mass).clamp(-g_mag, g_mag);
            let pitch =
                (-det_math::atan2(rem_fwd_acc, g_mag.max(1.0))).clamp(-ctrl.max_tilt_rad, ctrl.max_tilt_rad);
            let roll = det_math::atan2(a_right, g_mag.max(1.0)).clamp(-ctrl.max_tilt_rad, ctrl.max_tilt_rad);
            (pitch, roll, boost_needed.max(cmd.boost), Vec3::ZERO)
        } else {
            let yaw_rate_cmd = cmd.yaw * ctrl.max_rates_rad_s.y;
            if let Some(h) = cmd.target_heading_rad {
                self.target_heading = wrap_angle(h);
            } else if cmd.yaw.abs() > 1.0e-4 {
                self.target_heading = wrap_angle(self.target_heading + yaw_rate_cmd * dt);
            }
            let ff = if cmd.target_heading_rad.is_none() {
                Vec3::new(0.0, -yaw_rate_cmd, 0.0)
            } else {
                Vec3::ZERO
            };
            (
                cmd.pitch * ctrl.max_tilt_rad,
                cmd.roll * ctrl.max_tilt_rad,
                cmd.boost,
                ff,
            )
        };

        if let Some(h) = cmd.target_heading_rad {
            self.target_heading = wrap_angle(h);
            omega_ff.y = 0.0;
        }
        boost_cmd = boost_cmd.clamp(0.0, 1.0);

        let q_target = attitude_quat(self.target_heading, target_pitch, target_roll);
        let e_r = rotation_error_body(body.rotation, q_target);
        let omega_des = Vec3::new(
            (e_r.x * ctrl.attitude_kp.x + omega_ff.x).clamp(-ctrl.max_rates_rad_s.x, ctrl.max_rates_rad_s.x),
            (e_r.y * ctrl.attitude_kp.y + omega_ff.y).clamp(-ctrl.max_rates_rad_s.y, ctrl.max_rates_rad_s.y),
            (e_r.z * ctrl.attitude_kp.z + omega_ff.z).clamp(-ctrl.max_rates_rad_s.z, ctrl.max_rates_rad_s.z),
        );
        let tau = rate_torque(body.principal_inertia, body_rates, omega_des, ctrl.rate_kp);

        // Collective thrust: altitude hold, climb rate, velocity vertical target, or direct collective.
        let total_thrust = if let Some(target_vel) = cmd.target_velocity {
            let a_y = (target_vel.y - body.linear_velocity.y) * ctrl.altitude_kd;
            let boost_up = (body.rotation * config.boost.direction.normalize_or(FORWARD)).y
                * boost_cmd
                * config.boost.max_thrust_n;
            let cos_tilt = up_world.y.clamp(0.35, 1.0);
            ((body.mass * (g_mag + a_y) - boost_up).max(0.0) / cos_tilt).clamp(0.0, max_total_thrust)
        } else if cmd.altitude_hold {
            let target_alt = if let Some(explicit) = cmd.target_altitude {
                self.latched_altitude = Some(explicit);
                explicit
            } else if cmd.climb.abs() > 1.0e-3 {
                let desired_vy = cmd.climb * ctrl.max_climb_speed_m_s;
                let next_alt = altitude + desired_vy * dt;
                self.latched_altitude = Some(next_alt);
                self.alt_integral *= 0.9;
                // Track climb velocity directly while stick is displaced.
                let a_y = (desired_vy - body.linear_velocity.y) * ctrl.altitude_kd;
                let cos_tilt = up_world.y.clamp(0.35, 1.0);
                let thrust = (body.mass * (g_mag + a_y).max(0.0) / cos_tilt).clamp(0.0, max_total_thrust);
                let rotor_thrust_cmds = allocate_rotors(
                    config,
                    mixer,
                    thrust / density_ratio.max(0.1),
                    tau / density_ratio.max(0.1),
                );
                return ControlOutput {
                    rotor_thrust_cmds,
                    boost_cmd,
                };
            } else {
                *self.latched_altitude.get_or_insert(altitude)
            };

            let err_y = target_alt - altitude;
            self.alt_integral = (self.alt_integral + err_y * dt)
                .clamp(-ctrl.altitude_integral_limit, ctrl.altitude_integral_limit);
            let a_y = ctrl.altitude_kp * err_y + ctrl.altitude_ki * self.alt_integral
                - ctrl.altitude_kd * body.linear_velocity.y;
            let boost_up = (body.rotation * config.boost.direction.normalize_or(FORWARD)).y
                * boost_cmd
                * config.boost.max_thrust_n;
            let cos_tilt = up_world.y.clamp(0.35, 1.0);
            ((body.mass * (g_mag + a_y) - boost_up).max(0.0) / cos_tilt).clamp(0.0, max_total_thrust)
        } else {
            self.latched_altitude = Some(altitude);
            self.alt_integral = 0.0;
            cmd.collective * max_total_thrust
        };

        let rotor_thrust_cmds = allocate_rotors(
            config,
            mixer,
            total_thrust / density_ratio.max(0.1),
            tau / density_ratio.max(0.1),
        );
        ControlOutput {
            rotor_thrust_cmds,
            boost_cmd,
        }
    }

    fn step_flip_pitching(&mut self, ctx: &StepContext<'_>) -> ControlOutput {
        let StepContext {
            config,
            mixer,
            body,
            body_rates,
            g_mag,
            density_ratio,
            max_total_thrust,
            dt,
            ..
        } = *ctx;
        let fb = &config.flip_and_burn;
        let ctrl = &config.controller;
        self.flip_elapsed_s += dt;

        // Smooth trapezoidal reference profile from 0 to pi rad about local +X (nose up).
        let rem = (PI - self.flip_angle_ref).max(0.0);
        let brake_rate = det_math::sqrt(2.0 * fb.flip_accel_rad_s2 * rem);
        let desired_rate = fb.flip_rate_rad_s.min(brake_rate);
        let max_dv = fb.flip_accel_rad_s2 * dt;
        self.flip_rate_ref += (desired_rate - self.flip_rate_ref).clamp(-max_dv, max_dv);
        self.flip_angle_ref = (self.flip_angle_ref + self.flip_rate_ref * dt).min(PI);

        let q_target =
            (self.flip_entry_quat * det_quat_from_axis_angle(RIGHT, self.flip_angle_ref)).normalize();
        let e_r = rotation_error_body(body.rotation, q_target);
        let max_r = fb.flip_rate_rad_s * 1.6;
        let omega_des = Vec3::new(
            (e_r.x * ctrl.attitude_kp.x * 1.4 + self.flip_rate_ref).clamp(-max_r, max_r),
            (e_r.y * ctrl.attitude_kp.y * 1.4).clamp(-max_r, max_r),
            (e_r.z * ctrl.attitude_kp.z * 1.4).clamp(-max_r, max_r),
        );
        let tau = rate_torque(body.principal_inertia, body_rates, omega_des, ctrl.rate_kp * 1.3);

        // Keep symmetric thrust headroom so pitch torque stays crisp through 90° and 180°.
        let up_y = (body.rotation * UP).y;
        let base_thrust = if up_y > 0.25 {
            (body.mass * g_mag * up_y).max(0.24 * max_total_thrust)
        } else {
            0.24 * max_total_thrust
        };
        let rotor_thrust_cmds = allocate_rotors(
            config,
            mixer,
            base_thrust / density_ratio.max(0.1),
            tau / density_ratio.max(0.1),
        );

        let fwd_dot = (body.rotation * FORWARD).dot(self.flip_entry_forward);
        if (self.flip_angle_ref >= PI - 0.08 && fwd_dot <= -0.96) || self.flip_elapsed_s >= 1.45 {
            self.last_flip_duration_s = Some(self.flip_elapsed_s);
            self.burn_elapsed_s = 0.0;
            self.phase = FlightPhase::FlipBurning;
        }

        ControlOutput {
            rotor_thrust_cmds,
            boost_cmd: 0.0,
        }
    }

    fn step_flip_burning(&mut self, ctx: &StepContext<'_>) -> ControlOutput {
        let StepContext {
            config,
            mixer,
            body,
            body_rates,
            g_mag,
            sea_level_y,
            density_ratio,
            max_total_thrust,
            dt,
        } = *ctx;
        let fb = &config.flip_and_burn;
        let ctrl = &config.controller;
        self.burn_elapsed_s += dt;

        // Tilt nose slightly upward from exact 180° inverted so the rear boost thruster both
        // decelerates against prior travel and counters gravity while inverted.
        let burn_force = (fb.burn_throttle * config.boost.max_thrust_n).max(1.0);
        let vert_cmd = (body.mass * (g_mag - 1.5 * body.linear_velocity.y)).clamp(0.0, burn_force * 0.35);
        let grav_tilt = det_math::asin((vert_cmd / burn_force).clamp(0.0, 0.35));

        let q_target = (self.flip_entry_quat * det_quat_from_axis_angle(RIGHT, PI - grav_tilt)).normalize();
        let e_r = rotation_error_body(body.rotation, q_target);
        let omega_des = (e_r * (ctrl.attitude_kp * 1.2)).clamp_length_max(8.0);
        let tau = rate_torque(body.principal_inertia, body_rates, omega_des, ctrl.rate_kp * 1.2);

        // Low collective floor provides crisp attitude control without pushing down while inverted.
        let rotor_thrust_cmds = allocate_rotors(
            config,
            mixer,
            (0.12 * max_total_thrust) / density_ratio.max(0.1),
            tau / density_ratio.max(0.1),
        );

        let speed_along_entry = body.linear_velocity.dot(self.flip_entry_forward);
        if self.burn_elapsed_s >= fb.min_burn_s
            && (speed_along_entry <= fb.stop_speed_m_s || self.burn_elapsed_s >= fb.max_burn_s)
        {
            if fb.auto_roll_out {
                self.rollout_angle_ref = 0.0;
                self.rollout_rate_ref = 0.0;
                self.phase = FlightPhase::FlipLevelOut;
            } else {
                self.target_heading = wrap_angle(self.flip_entry_heading + PI);
                self.latched_altitude = Some(body.translation.y - sea_level_y);
                self.alt_integral = 0.0;
                self.phase = FlightPhase::Normal;
            }
        }

        ControlOutput {
            rotor_thrust_cmds,
            boost_cmd: fb.burn_throttle,
        }
    }

    fn step_flip_level_out(&mut self, ctx: &StepContext<'_>) -> ControlOutput {
        let StepContext {
            config,
            mixer,
            body,
            body_rates,
            g_mag,
            sea_level_y,
            density_ratio,
            max_total_thrust,
            dt,
        } = *ctx;
        let fb = &config.flip_and_burn;
        let ctrl = &config.controller;

        let rem = (PI - self.rollout_angle_ref).max(0.0);
        let brake_rate = det_math::sqrt(2.0 * fb.flip_accel_rad_s2 * rem);
        let desired_rate = fb.flip_rate_rad_s.min(brake_rate);
        let max_dv = fb.flip_accel_rad_s2 * dt;
        self.rollout_rate_ref += (desired_rate - self.rollout_rate_ref).clamp(-max_dv, max_dv);
        self.rollout_angle_ref = (self.rollout_angle_ref + self.rollout_rate_ref * dt).min(PI);

        // Roll 180 deg around body forward (-Z) from inverted to upright facing opposite travel.
        let inverted = self.flip_entry_quat * det_quat_from_axis_angle(RIGHT, PI);
        let q_target = (inverted * det_quat_from_axis_angle(FORWARD, self.rollout_angle_ref)).normalize();
        let e_r = rotation_error_body(body.rotation, q_target);
        let omega_ff = Vec3::new(0.0, 0.0, -self.rollout_rate_ref);
        let max_r = fb.flip_rate_rad_s * 1.5;
        let omega_des = (e_r * (ctrl.attitude_kp * 1.3) + omega_ff).clamp_length_max(max_r);
        let tau = rate_torque(body.principal_inertia, body_rates, omega_des, ctrl.rate_kp * 1.2);

        let up_y = (body.rotation * UP).y;
        let total_thrust = if up_y > 0.3 {
            let a_y = -2.0 * body.linear_velocity.y;
            (body.mass * (g_mag + a_y).max(0.0) / up_y.max(0.35))
                .clamp(0.2 * max_total_thrust, max_total_thrust)
        } else {
            0.22 * max_total_thrust
        };
        let rotor_thrust_cmds = allocate_rotors(
            config,
            mixer,
            total_thrust / density_ratio.max(0.1),
            tau / density_ratio.max(0.1),
        );

        if self.rollout_angle_ref >= PI - 0.08 && up_y > 0.96 {
            self.target_heading = wrap_angle(self.flip_entry_heading + PI);
            self.latched_altitude = Some(body.translation.y - sea_level_y);
            self.alt_integral = 0.0;
            self.phase = FlightPhase::Normal;
        }

        ControlOutput {
            rotor_thrust_cmds,
            boost_cmd: 0.0,
        }
    }

    fn step_recovery(&mut self, ctx: &StepContext<'_>) -> ControlOutput {
        let StepContext {
            config,
            mixer,
            body,
            body_rates,
            g_mag,
            sea_level_y,
            density_ratio,
            max_total_thrust,
            dt,
        } = *ctx;
        let rec = &config.recovery;
        let ctrl = &config.controller;
        let ang_speed = body_rates.length();
        self.recovery_elapsed_s += dt;
        if ang_speed > 1.5 {
            self.tumble_angle_rad += ang_speed * dt;
        }

        let up_world = body.rotation * UP;
        let tilt = det_math::acos(up_world.y.clamp(-1.0, 1.0));

        let (tau, total_thrust) = if ang_speed > 3.5 {
            // Stage 1: pure 3-axis rate detumble with symmetric collective headroom.
            self.settle_timer_s = 0.0;
            let tau = rate_torque(
                body.principal_inertia,
                body_rates,
                Vec3::ZERO,
                ctrl.rate_kp * rec.detumble_gain_scale,
            );
            (tau, 0.30 * max_total_thrust)
        } else {
            // Stage 2 & 3: right upright along shortest SO(3) arc and arrest vertical velocity.
            let heading = level_heading_of(body.rotation);
            let q_level = det_quat_from_axis_angle(UP, -heading);
            let e_r = rotation_error_body(body.rotation, q_level);
            let omega_des = (e_r * (ctrl.attitude_kp * 1.4)).clamp_length_max(rec.righting_max_rate_rad_s);
            let tau = rate_torque(
                body.principal_inertia,
                body_rates,
                omega_des,
                ctrl.rate_kp * rec.detumble_gain_scale,
            );
            let thrust = if up_world.y < 0.25 {
                0.24 * max_total_thrust
            } else {
                let a_y = (-2.6 * body.linear_velocity.y).clamp(-g_mag, 2.5 * g_mag);
                (body.mass * (g_mag + a_y).max(0.0) / up_world.y.max(0.35)).clamp(0.0, max_total_thrust)
            };

            if tilt <= rec.level_tilt_tol_rad
                && ang_speed <= rec.level_rate_tol_rad_s
                && body.linear_velocity.y.abs() <= rec.level_vertical_speed_tol_m_s
            {
                self.settle_timer_s += dt;
                if self.settle_timer_s >= rec.settle_hold_s {
                    self.last_recovery_duration_s = Some(self.recovery_elapsed_s);
                    self.target_heading = heading;
                    self.latched_altitude = Some(body.translation.y - sea_level_y);
                    self.alt_integral = 0.0;
                    self.phase = FlightPhase::Normal;
                }
            } else {
                self.settle_timer_s = 0.0;
            }
            (tau, thrust)
        };

        let rotor_thrust_cmds = allocate_rotors(
            config,
            mixer,
            total_thrust / density_ratio.max(0.1),
            tau / density_ratio.max(0.1),
        );
        ControlOutput {
            rotor_thrust_cmds,
            boost_cmd: 0.0,
        }
    }
}

/// Body-frame rate controller with Euler gyroscopic decoupling `w x (I * w)`.
#[must_use]
fn rate_torque(inertia: Vec3, omega_body: Vec3, omega_des: Vec3, rate_kp: Vec3) -> Vec3 {
    let e_w = omega_des - omega_body;
    let i_omega = inertia * omega_body;
    inertia * (rate_kp * e_w) + omega_body.cross(i_omega)
}

/// Priority control allocation mapping `(collective_thrust, tau_body)` through `mixer` onto
/// per-rotor thrust commands in `[idle_thrust, max_thrust]`.
///
/// Prioritizes pitch and roll authority over collective shift and yaw so attitude control remains
/// active even when collective is near idle or maximum thrust.
#[must_use]
pub(crate) fn allocate_rotors(
    config: &MultirotorConfig,
    mixer: &RotorMixer,
    collective_thrust: f32,
    tau_body: Vec3,
) -> [f32; MAX_ROTORS] {
    let n = mixer.count;
    let mut pr = [0.0_f32; MAX_ROTORS];
    let mut yaw = [0.0_f32; MAX_ROTORS];
    let mut col = [0.0_f32; MAX_ROTORS];
    let mut lo = [0.0_f32; MAX_ROTORS];
    let mut hi = [0.0_f32; MAX_ROTORS];

    let mut min_span = f32::INFINITY;
    for i in 0..n {
        let row = mixer.rows[i];
        col[i] = row.x * collective_thrust;
        pr[i] = row.y * tau_body.x + row.w * tau_body.z;
        yaw[i] = row.z * tau_body.y;
        lo[i] = config.rotors[i].idle_thrust_n();
        hi[i] = config.rotors[i].max_thrust_n;
        min_span = min_span.min((hi[i] - lo[i]).max(0.0));
    }

    // 1. Scale pitch/roll delta only if its peak-to-peak span exceeds the available rotor span.
    let mut pr_min = f32::INFINITY;
    let mut pr_max = f32::NEG_INFINITY;
    for &v in pr.iter().take(n) {
        pr_min = pr_min.min(v);
        pr_max = pr_max.max(v);
    }
    let pr_span = pr_max - pr_min;
    if pr_span > min_span && pr_span > 1.0e-6 {
        let scale = min_span / pr_span;
        for v in pr.iter_mut().take(n) {
            *v *= scale;
        }
    }

    // 2. Shift collective minimally so `col + pr` stays inside `[lo, hi]` without clipping pitch/roll.
    let mut shift_min = f32::NEG_INFINITY;
    let mut shift_max = f32::INFINITY;
    for i in 0..n {
        let base = col[i] + pr[i];
        shift_min = shift_min.max(lo[i] - base);
        shift_max = shift_max.min(hi[i] - base);
    }
    let shift = if shift_min <= shift_max {
        0.0_f32.clamp(shift_min, shift_max)
    } else {
        0.5 * (shift_min + shift_max)
    };
    let mut out = [0.0_f32; MAX_ROTORS];
    for i in 0..n {
        out[i] = (col[i] + pr[i] + shift).clamp(lo[i], hi[i]);
    }

    // 3. Preserve bounded yaw authority even at full or idle collective (AirMode-style yaw
    //    desaturation) without ever clipping pitch/roll. Cap yaw delta at 25% of rotor span so
    //    heavy yaw commands cannot collapse collective lift.
    let mut yaw_abs_max = 0.0_f32;
    for &y in yaw.iter().take(n) {
        yaw_abs_max = yaw_abs_max.max(y.abs());
    }
    let yaw_cap = 0.25 * min_span;
    if yaw_abs_max > yaw_cap && yaw_abs_max > 1.0e-6 {
        let cap_scale = yaw_cap / yaw_abs_max;
        for y in yaw.iter_mut().take(n) {
            *y *= cap_scale;
        }
    }

    // Any collective shift `s` in `[-headroom_lo, +headroom_hi]` preserves pitch/roll unclipped.
    let mut headroom_lo = f32::INFINITY;
    let mut headroom_hi = f32::INFINITY;
    for i in 0..n {
        headroom_lo = headroom_lo.min((out[i] - lo[i]).max(0.0));
        headroom_hi = headroom_hi.min((hi[i] - out[i]).max(0.0));
    }
    let mut s_lo = -headroom_lo;
    let mut s_hi = headroom_hi;
    for i in 0..n {
        let with_yaw = out[i] + yaw[i];
        s_lo = s_lo.max(lo[i] - with_yaw);
        s_hi = s_hi.min(hi[i] - with_yaw);
    }
    let yaw_shift = if s_lo <= s_hi {
        0.0_f32.clamp(s_lo, s_hi)
    } else {
        0.5 * (headroom_hi - headroom_lo)
    };
    for i in 0..n {
        out[i] = (out[i] + yaw_shift).clamp(lo[i], hi[i]);
    }

    // Scale yaw to fit whatever headroom remains after pitch/roll and bounded collective shift.
    let mut yaw_scale = 1.0_f32;
    for i in 0..n {
        if yaw[i] > 1.0e-6 {
            yaw_scale = yaw_scale.min(((hi[i] - out[i]) / yaw[i]).clamp(0.0, 1.0));
        } else if yaw[i] < -1.0e-6 {
            yaw_scale = yaw_scale.min(((lo[i] - out[i]) / yaw[i]).clamp(0.0, 1.0));
        }
    }
    for i in 0..n {
        out[i] = (out[i] + yaw[i] * yaw_scale).clamp(lo[i], hi[i]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Subtracting a turn from an angle whose float spacing is wider than a turn changes
    /// nothing, so a repeated subtraction never ends. The wrap runs on a worker thread so that
    /// a hang is a failure and not a stuck test run.
    #[test]
    fn wrapping_a_huge_or_non_finite_angle_ends() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let wrapped: Vec<f32> = [1.0e12, -1.0e12, f32::INFINITY, f32::NEG_INFINITY, f32::NAN]
                .map(wrap_angle)
                .to_vec();
            let _ = tx.send(wrapped);
        });
        let wrapped = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the wrap ends");
        for a in wrapped {
            assert!((-PI..=PI).contains(&a), "{a}");
        }
        // Angles within one turn of the range keep their exact bits.
        for a in [0.25, -3.0, 4.0, -4.0, PI, -PI, 9.0] {
            let expected = if a > PI {
                a - TAU
            } else if a <= -PI {
                a + TAU
            } else {
                a
            };
            assert_eq!(wrap_angle(a).to_bits(), expected.to_bits(), "{a}");
        }
    }
}
