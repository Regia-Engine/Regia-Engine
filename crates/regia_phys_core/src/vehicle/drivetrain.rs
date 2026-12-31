// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Vehicle/VehicleEngine.{h,cpp}, VehicleTransmission.{h,cpp},
// VehicleDifferential.{h,cpp}, VehicleAntiRollBar.h, VehicleTrack.h,
// Jolt/Core/LinearCurve.h, and Jolt/Math/GaussianElimination.h, MIT licence.
//! Substepped vehicle drivetrain components ported from Jolt Physics: engine, transmission,
//! differentials, anti-roll bar soft constraint row, and tracked-vehicle tracks.

use crate::body::NULL;
use crate::constants::{FLT_MAX, PI};
use crate::float::{det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::island::AWAKE_SET;
use crate::linalg::{Mat3, Vec3, sqrt};
use crate::solver::{BodyState, Softness, StepContext, make_soft};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::world::{BodyId, World};

/// Conversion factor from angular velocity (rad/s) to revolutions per minute (`60 / (2 * pi)`).
pub const ANGULAR_VELOCITY_TO_RPM: f32 = 60.0 / (2.0 * PI);

/// Piecewise-linear curve mapping `x -> y` (Jolt's `LinearCurve`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinearCurve {
    /// Control points `(x, y)` sorted by ascending `x`.
    pub points: Vec<[f32; 2]>,
}

impl LinearCurve {
    /// Create a curve from `(x, y)` points sorted by ascending `x`.
    #[must_use]
    pub fn new(points: Vec<[f32; 2]>) -> Self {
        Self { points }
    }

    /// Evaluate the curve at `x`, clamping to the endpoints outside the point range.
    #[must_use]
    pub fn get_value(&self, x: f32) -> f32 {
        if self.points.is_empty() {
            return 0.0;
        }
        if x <= self.points[0][0] {
            return self.points[0][1];
        }
        let last = self.points.len() - 1;
        if x >= self.points[last][0] {
            return self.points[last][1];
        }
        for i in 0..last {
            let p0 = self.points[i];
            let p1 = self.points[i + 1];
            if x <= p1[0] {
                let dx = p1[0] - p0[0];
                if dx <= 0.0 {
                    return p0[1];
                }
                let t = (x - p0[0]) / dx;
                return p0[1] + t * (p1[1] - p0[1]);
            }
        }
        self.points[last][1]
    }
}

impl DetState for LinearCurve {
    const STATE_TAG: [u8; 8] = *b"LINCURVE";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.points.len() as u32);
        for p in &self.points {
            w.f32(p[0]);
            w.f32(p[1]);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let len = r.u32()? as usize;
        let mut points = Vec::with_capacity(len.min(256));
        for _ in 0..len {
            points.push([r.f32()?, r.f32()?]);
        }
        Ok(Self { points })
    }
}

impl StateHash for LinearCurve {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(self.points.len() as u64);
        for p in &self.points {
            m.f32(p[0]);
            m.f32(p[1]);
        }
    }
}

// -------------------------------------------------------------------------------------------------
// VehicleEngine (Jolt VehicleEngine.{h,cpp})
// -------------------------------------------------------------------------------------------------

/// Configuration of a vehicle internal combustion or electric engine (`VehicleEngineSettings`).
#[derive(Clone, Debug, PartialEq)]
pub struct VehicleEngineSettings {
    /// Peak torque produced by the engine (N*m).
    pub max_torque: f32,
    /// Idle / minimum engine speed (RPM).
    pub min_rpm: f32,
    /// Redline / maximum engine speed (RPM).
    pub max_rpm: f32,
    /// Normalized torque curve mapping normalized RPM `[0, 1]` to torque factor `[0, 1]`.
    pub normalized_torque: LinearCurve,
    /// Moment of inertia of the engine flywheel (kg*m^2).
    pub inertia: f32,
    /// Angular damping factor `c` in `dw/dt = -c * w` (1/s).
    pub angular_damping: f32,
}

impl Default for VehicleEngineSettings {
    fn default() -> Self {
        Self {
            max_torque: 500.0,
            min_rpm: 1000.0,
            max_rpm: 6000.0,
            normalized_torque: LinearCurve::new(vec![[0.0, 0.8], [0.66, 1.0], [1.0, 0.8]]),
            inertia: 0.5,
            angular_damping: 0.2,
        }
    }
}

impl DetState for VehicleEngineSettings {
    const STATE_TAG: [u8; 8] = *b"VEHENGST";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.max_torque);
        w.f32(self.min_rpm);
        w.f32(self.max_rpm);
        self.normalized_torque.save(w);
        w.f32(self.inertia);
        w.f32(self.angular_damping);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            max_torque: r.f32()?,
            min_rpm: r.f32()?,
            max_rpm: r.f32()?,
            normalized_torque: LinearCurve::load(r)?,
            inertia: r.f32()?,
            angular_damping: r.f32()?,
        })
    }
}

impl StateHash for VehicleEngineSettings {
    fn hash_into(&self, m: &mut Mix) {
        m.f32(self.max_torque);
        m.f32(self.min_rpm);
        m.f32(self.max_rpm);
        self.normalized_torque.hash_into(m);
        m.f32(self.inertia);
        m.f32(self.angular_damping);
    }
}

/// Runtime state of a vehicle engine (`VehicleEngine`).
#[derive(Clone, Debug, PartialEq)]
pub struct VehicleEngine {
    /// Engine parameters.
    pub settings: VehicleEngineSettings,
    /// Current engine speed (RPM).
    pub current_rpm: f32,
}

impl VehicleEngine {
    /// Construct an engine idling at `settings.min_rpm`.
    #[must_use]
    pub fn new(settings: VehicleEngineSettings) -> Self {
        let current_rpm = settings.min_rpm;
        Self {
            settings,
            current_rpm,
        }
    }

    /// Clamp current RPM to `[min_rpm, max_rpm]`.
    pub fn clamp_rpm(&mut self) {
        self.current_rpm = det_clamp(self.current_rpm, self.settings.min_rpm, self.settings.max_rpm);
    }

    /// Set the current RPM and clamp it to `[min_rpm, max_rpm]`.
    pub fn set_current_rpm(&mut self, rpm: f32) {
        self.current_rpm = rpm;
        self.clamp_rpm();
    }

    /// Current angular velocity in rad/s.
    #[must_use]
    pub fn angular_velocity(&self) -> f32 {
        self.current_rpm / ANGULAR_VELOCITY_TO_RPM
    }

    /// Torque produced by the engine for throttle `acceleration` in `[0, 1]` (N*m).
    #[must_use]
    pub fn get_torque(&self, acceleration: f32) -> f32 {
        let denom = det_max(self.settings.max_rpm, 1.0);
        acceleration
            * self.settings.max_torque
            * self
                .settings
                .normalized_torque
                .get_value(self.current_rpm / denom)
    }

    /// Accelerate the engine flywheel with `torque` over `dt`.
    pub fn apply_torque(&mut self, torque: f32, dt: f32) {
        self.current_rpm += ANGULAR_VELOCITY_TO_RPM * torque * dt / det_max(self.settings.inertia, 1.0e-4);
        self.clamp_rpm();
    }

    /// Apply engine angular damping over `dt`.
    pub fn apply_damping(&mut self, dt: f32) {
        self.current_rpm *= det_max(0.0, 1.0 - self.settings.angular_damping * dt);
        self.clamp_rpm();
    }

    /// Whether the engine is at idle and allows the vehicle to sleep.
    #[must_use]
    pub fn allow_sleep(&self) -> bool {
        self.current_rpm <= self.settings.min_rpm + 1.0e-3
    }
}

impl DetState for VehicleEngine {
    const STATE_TAG: [u8; 8] = *b"VEHENGIN";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.settings.save(w);
        w.f32(self.current_rpm);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            settings: VehicleEngineSettings::load(r)?,
            current_rpm: r.f32()?,
        })
    }
}

impl StateHash for VehicleEngine {
    fn hash_into(&self, m: &mut Mix) {
        self.settings.hash_into(m);
        m.f32(self.current_rpm);
    }
}

// -------------------------------------------------------------------------------------------------
// VehicleTransmission (Jolt VehicleTransmission.{h,cpp})
// -------------------------------------------------------------------------------------------------

/// Transmission shifting mode (`ETransmissionMode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum TransmissionMode {
    /// Automatic gear shifting based on engine RPM.
    #[default]
    Auto = 0,
    /// Manual gear selection via [`VehicleTransmission::set`].
    Manual = 1,
}

/// Configuration of a vehicle gearbox and clutch (`VehicleTransmissionSettings`).
#[derive(Clone, Debug, PartialEq)]
pub struct VehicleTransmissionSettings {
    /// Automatic or manual shifting mode.
    pub mode: TransmissionMode,
    /// Forward gear ratios (all `> 0`, ordered from 1st gear upward).
    pub gear_ratios: Vec<f32>,
    /// Reverse gear ratios (all `< 0`).
    pub reverse_gear_ratios: Vec<f32>,
    /// Time spent disengaging and switching gears (s).
    pub switch_time: f32,
    /// Time spent re-engaging the clutch after a gear switch (s).
    pub clutch_release_time: f32,
    /// Minimum time after a shift before another automatic shift may occur (s).
    pub switch_latency: f32,
    /// Engine RPM threshold above which automatic transmission shifts up.
    pub shift_up_rpm: f32,
    /// Engine RPM threshold below which automatic transmission shifts down.
    pub shift_down_rpm: f32,
    /// Clutch coupling strength `S` (`clutch_torque = S * clutch_friction * delta_omega`).
    pub clutch_strength: f32,
}

impl Default for VehicleTransmissionSettings {
    fn default() -> Self {
        Self {
            mode: TransmissionMode::Auto,
            gear_ratios: vec![2.66, 1.78, 1.3, 1.0, 0.74],
            reverse_gear_ratios: vec![-2.90],
            switch_time: 0.5,
            clutch_release_time: 0.3,
            switch_latency: 0.5,
            shift_up_rpm: 4000.0,
            shift_down_rpm: 2000.0,
            clutch_strength: 10.0,
        }
    }
}

impl DetState for VehicleTransmissionSettings {
    const STATE_TAG: [u8; 8] = *b"VEHTRNST";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(self.mode as u8);
        w.u32(self.gear_ratios.len() as u32);
        for &g in &self.gear_ratios {
            w.f32(g);
        }
        w.u32(self.reverse_gear_ratios.len() as u32);
        for &g in &self.reverse_gear_ratios {
            w.f32(g);
        }
        w.f32(self.switch_time);
        w.f32(self.clutch_release_time);
        w.f32(self.switch_latency);
        w.f32(self.shift_up_rpm);
        w.f32(self.shift_down_rpm);
        w.f32(self.clutch_strength);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let mode = match r.u8()? {
            0 => TransmissionMode::Auto,
            1 => TransmissionMode::Manual,
            v => {
                return Err(DetStateError::BadValue {
                    detail: format!("invalid TransmissionMode {v}"),
                });
            }
        };
        let glen = r.u32()? as usize;
        let mut gear_ratios = Vec::with_capacity(glen.min(32));
        for _ in 0..glen {
            gear_ratios.push(r.f32()?);
        }
        let rlen = r.u32()? as usize;
        let mut reverse_gear_ratios = Vec::with_capacity(rlen.min(32));
        for _ in 0..rlen {
            reverse_gear_ratios.push(r.f32()?);
        }
        Ok(Self {
            mode,
            gear_ratios,
            reverse_gear_ratios,
            switch_time: r.f32()?,
            clutch_release_time: r.f32()?,
            switch_latency: r.f32()?,
            shift_up_rpm: r.f32()?,
            shift_down_rpm: r.f32()?,
            clutch_strength: r.f32()?,
        })
    }
}

impl StateHash for VehicleTransmissionSettings {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(self.mode as u64);
        m.u64(self.gear_ratios.len() as u64);
        for &g in &self.gear_ratios {
            m.f32(g);
        }
        m.u64(self.reverse_gear_ratios.len() as u64);
        for &g in &self.reverse_gear_ratios {
            m.f32(g);
        }
        m.f32(self.switch_time);
        m.f32(self.clutch_release_time);
        m.f32(self.switch_latency);
        m.f32(self.shift_up_rpm);
        m.f32(self.shift_down_rpm);
        m.f32(self.clutch_strength);
    }
}

/// Runtime state of a vehicle transmission and clutch (`VehicleTransmission`).
#[derive(Clone, Debug, PartialEq)]
pub struct VehicleTransmission {
    /// Gearbox settings.
    pub settings: VehicleTransmissionSettings,
    /// Current gear (`< 0` reverse, `0` neutral, `> 0` forward).
    pub current_gear: i32,
    /// Normalized clutch engagement in `[0, 1]`.
    pub clutch_friction: f32,
    /// Remaining gear-switch disengagement timer (s).
    pub gear_switch_time_left: f32,
    /// Remaining clutch re-engagement timer (s).
    pub clutch_release_time_left: f32,
    /// Remaining shift-latency cooldown timer (s).
    pub gear_switch_latency_time_left: f32,
}

impl VehicleTransmission {
    /// Construct a transmission in neutral with full clutch friction.
    #[must_use]
    pub fn new(settings: VehicleTransmissionSettings) -> Self {
        Self {
            settings,
            current_gear: 0,
            clutch_friction: 1.0,
            gear_switch_time_left: 0.0,
            clutch_release_time_left: 0.0,
            gear_switch_latency_time_left: 0.0,
        }
    }

    /// Manually select gear and clutch engagement (for [`TransmissionMode::Manual`]).
    pub fn set(&mut self, current_gear: i32, clutch_friction: f32) {
        let min_gear = -(self.settings.reverse_gear_ratios.len() as i32);
        let max_gear = self.settings.gear_ratios.len() as i32;
        self.current_gear = current_gear.clamp(min_gear, max_gear);
        self.clutch_friction = det_clamp(clutch_friction, 0.0, 1.0);
    }

    /// Advance automatic gear selection and clutch timers by `dt`.
    pub fn update(&mut self, dt: f32, current_rpm: f32, forward_input: f32, can_shift_up: bool) {
        if self.settings.mode != TransmissionMode::Auto {
            return;
        }
        let old_gear = self.current_gear;
        if self.current_gear == 0 || forward_input * (self.current_gear as f32) < 0.0 {
            self.current_gear = if forward_input > 0.0 {
                if self.settings.gear_ratios.is_empty() {
                    0
                } else {
                    1
                }
            } else if forward_input < 0.0 {
                if self.settings.reverse_gear_ratios.is_empty() {
                    0
                } else {
                    -1
                }
            } else {
                0
            };
        } else if self.gear_switch_latency_time_left == 0.0 {
            if can_shift_up && current_rpm > self.settings.shift_up_rpm {
                if self.current_gear < 0 {
                    if self.current_gear > -(self.settings.reverse_gear_ratios.len() as i32) {
                        self.current_gear -= 1;
                    }
                } else if self.current_gear < self.settings.gear_ratios.len() as i32 {
                    self.current_gear += 1;
                }
            } else if current_rpm < self.settings.shift_down_rpm {
                if self.current_gear < 0 {
                    let max_gear = if forward_input != 0.0 { -1 } else { 0 };
                    if self.current_gear < max_gear {
                        self.current_gear += 1;
                    }
                } else {
                    let min_gear = if forward_input != 0.0 { 1 } else { 0 };
                    if self.current_gear > min_gear {
                        self.current_gear -= 1;
                    }
                }
            }
        }

        if old_gear != self.current_gear {
            self.gear_switch_time_left = if old_gear != 0 {
                self.settings.switch_time
            } else {
                0.0
            };
            self.clutch_release_time_left = self.settings.clutch_release_time;
            self.gear_switch_latency_time_left = self.settings.switch_latency;
            self.clutch_friction = 0.0;
        } else if self.gear_switch_time_left > 0.0 {
            self.gear_switch_time_left = det_max(0.0, self.gear_switch_time_left - dt);
            self.clutch_friction = 0.0;
        } else if self.clutch_release_time_left > 0.0 {
            self.clutch_release_time_left = det_max(0.0, self.clutch_release_time_left - dt);
            if self.settings.clutch_release_time > 0.0 {
                self.clutch_friction =
                    1.0 - self.clutch_release_time_left / self.settings.clutch_release_time;
            } else {
                self.clutch_friction = 1.0;
            }
        } else {
            self.clutch_friction = 1.0;
            self.gear_switch_latency_time_left = det_max(0.0, self.gear_switch_latency_time_left - dt);
        }
    }

    /// Current active gear ratio (`0.0` in neutral).
    #[must_use]
    pub fn current_ratio(&self) -> f32 {
        if self.current_gear < 0 {
            let idx = (-self.current_gear - 1) as usize;
            self.settings.reverse_gear_ratios.get(idx).copied().unwrap_or(0.0)
        } else if self.current_gear == 0 {
            0.0
        } else {
            let idx = (self.current_gear - 1) as usize;
            self.settings.gear_ratios.get(idx).copied().unwrap_or(0.0)
        }
    }

    /// Whether a gear change is currently in progress.
    #[must_use]
    pub fn is_switching_gear(&self) -> bool {
        self.gear_switch_time_left > 0.0
    }

    /// Whether the transmission timers are idle and allow the vehicle to sleep.
    #[must_use]
    pub fn allow_sleep(&self) -> bool {
        self.gear_switch_time_left == 0.0
            && self.clutch_release_time_left == 0.0
            && self.gear_switch_latency_time_left == 0.0
    }
}

impl DetState for VehicleTransmission {
    const STATE_TAG: [u8; 8] = *b"VEHTRANS";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.settings.save(w);
        w.i32(self.current_gear);
        w.f32(self.clutch_friction);
        w.f32(self.gear_switch_time_left);
        w.f32(self.clutch_release_time_left);
        w.f32(self.gear_switch_latency_time_left);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            settings: VehicleTransmissionSettings::load(r)?,
            current_gear: r.i32()?,
            clutch_friction: r.f32()?,
            gear_switch_time_left: r.f32()?,
            clutch_release_time_left: r.f32()?,
            gear_switch_latency_time_left: r.f32()?,
        })
    }
}

impl StateHash for VehicleTransmission {
    fn hash_into(&self, m: &mut Mix) {
        self.settings.hash_into(m);
        m.u64(i64::from(self.current_gear) as u64);
        m.f32(self.clutch_friction);
        m.f32(self.gear_switch_time_left);
        m.f32(self.clutch_release_time_left);
        m.f32(self.gear_switch_latency_time_left);
    }
}

// -------------------------------------------------------------------------------------------------
// VehicleDifferential (Jolt VehicleDifferential.{h,cpp})
// -------------------------------------------------------------------------------------------------

/// Differential linking a pair of driven wheels (`VehicleDifferentialSettings`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VehicleDifferentialSettings {
    /// Index of the left wheel (`None` if disconnected).
    pub left_wheel: Option<usize>,
    /// Index of the right wheel (`None` if disconnected).
    pub right_wheel: Option<usize>,
    /// Ratio between rotation speed of gear box and wheels (final drive ratio).
    pub differential_ratio: f32,
    /// Baseline torque fraction sent to the right wheel (`0.5` = even 50/50 split).
    pub left_right_split: f32,
    /// Speed ratio threshold at which limited-slip action transfers all torque to the slower wheel
    /// (`f32::MAX` for an open differential).
    pub limited_slip_ratio: f32,
    /// Fraction of engine torque sent to this differential (all differentials should sum to `1.0`).
    pub engine_torque_ratio: f32,
}

impl Default for VehicleDifferentialSettings {
    fn default() -> Self {
        Self {
            left_wheel: None,
            right_wheel: None,
            differential_ratio: 3.42,
            left_right_split: 0.5,
            limited_slip_ratio: 1.4,
            engine_torque_ratio: 1.0,
        }
    }
}

impl VehicleDifferentialSettings {
    /// Compute `(left_torque_fraction, right_torque_fraction)` summing to `1.0` from left and
    /// right wheel angular velocities (Jolt's `VehicleDifferentialSettings::CalculateTorqueRatio`).
    #[must_use]
    pub fn calculate_torque_ratio(&self, left_omega: f32, right_omega: f32) -> (f32, f32) {
        let mut left_frac = 1.0 - self.left_right_split;
        let mut right_frac = self.left_right_split;

        if self.limited_slip_ratio < FLT_MAX && self.limited_slip_ratio > 1.0 {
            let omega_l = det_max(1.0e-3, left_omega.abs());
            let omega_r = det_max(1.0e-3, right_omega.abs());
            let omega_min = det_min(omega_l, omega_r);
            let omega_max = det_max(omega_l, omega_r);

            let alpha = det_min(
                (omega_max / omega_min - 1.0) / (self.limited_slip_ratio - 1.0),
                1.0,
            );
            let one_min_alpha = 1.0 - alpha;

            if omega_l < omega_r {
                left_frac = left_frac * one_min_alpha + alpha;
                right_frac *= one_min_alpha;
            } else {
                left_frac *= one_min_alpha;
                right_frac = right_frac * one_min_alpha + alpha;
            }
        }
        (left_frac, right_frac)
    }
}

impl DetState for VehicleDifferentialSettings {
    const STATE_TAG: [u8; 8] = *b"VEHDIFFE";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.i32(self.left_wheel.map_or(-1, |i| i as i32));
        w.i32(self.right_wheel.map_or(-1, |i| i as i32));
        w.f32(self.differential_ratio);
        w.f32(self.left_right_split);
        w.f32(self.limited_slip_ratio);
        w.f32(self.engine_torque_ratio);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let lw = r.i32()?;
        let rw = r.i32()?;
        Ok(Self {
            left_wheel: if lw < 0 { None } else { Some(lw as usize) },
            right_wheel: if rw < 0 { None } else { Some(rw as usize) },
            differential_ratio: r.f32()?,
            left_right_split: r.f32()?,
            limited_slip_ratio: r.f32()?,
            engine_torque_ratio: r.f32()?,
        })
    }
}

impl StateHash for VehicleDifferentialSettings {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(i64::from(self.left_wheel.map_or(-1, |i| i as i32)) as u64);
        m.u64(i64::from(self.right_wheel.map_or(-1, |i| i as i32)) as u64);
        m.f32(self.differential_ratio);
        m.f32(self.left_right_split);
        m.f32(self.limited_slip_ratio);
        m.f32(self.engine_torque_ratio);
    }
}

// -------------------------------------------------------------------------------------------------
// VehicleAntiRollBar (Jolt VehicleAntiRollBar.h, solved as an S5a soft constraint row)
// -------------------------------------------------------------------------------------------------

/// Anti-roll bar coupling left and right suspension lengths on an axle (`VehicleAntiRollBar`).
///
/// Solved inside the Soft Step substeps as a soft angular velocity constraint row in S5a's form
/// (no position pass): `C = s_left - s_right`, Jacobian `J_w = (r_left - r_right) x up_chassis`,
/// spring stiffness `stiffness` (N/m) converted to natural frequency `hertz` via effective roll
/// mass. Inactive whenever either wheel is airborne.
/// Supporting bodies receive `-up` at the left mount and `+up` at the right mount. Each support's
/// angular Jacobian is `(mount - support_center) x linear_jacobian`; shared-body Jacobians are
/// added before evaluating `J M^-1 J^T`, so one platform receives the opposing force couple.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VehicleAntiRollBar {
    /// Left wheel index.
    pub left_wheel: usize,
    /// Right wheel index.
    pub right_wheel: usize,
    /// Spring stiffness in N/m (`0.0` disables the bar).
    pub stiffness: f32,
    /// Damping ratio of the soft anti-roll constraint row (default `0.35`).
    pub damping_ratio: f32,
    /// Maximum corrective torque magnitude (N*m, `f32::MAX` for unlimited).
    pub max_torque: f32,
    /// Warm-started scalar constraint impulse from the previous substep.
    pub impulse: f32,
}

impl VehicleAntiRollBar {
    /// Create an anti-roll bar linking `left_wheel` and `right_wheel` with stiffness `stiffness` (N/m).
    #[must_use]
    pub fn new(left_wheel: usize, right_wheel: usize, stiffness: f32) -> Self {
        Self {
            left_wheel,
            right_wheel,
            stiffness,
            damping_ratio: 0.35,
            max_torque: FLT_MAX,
            impulse: 0.0,
        }
    }
}

impl DetState for VehicleAntiRollBar {
    const STATE_TAG: [u8; 8] = *b"VEHANTIR";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.left_wheel as u32);
        w.u32(self.right_wheel as u32);
        w.f32(self.stiffness);
        w.f32(self.damping_ratio);
        w.f32(self.max_torque);
        w.f32(self.impulse);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            left_wheel: r.u32()? as usize,
            right_wheel: r.u32()? as usize,
            stiffness: r.f32()?,
            damping_ratio: r.f32()?,
            max_torque: r.f32()?,
            impulse: r.f32()?,
        })
    }
}

impl StateHash for VehicleAntiRollBar {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(self.left_wheel as u64);
        m.u64(self.right_wheel as u64);
        m.f32(self.stiffness);
        m.f32(self.damping_ratio);
        m.f32(self.max_torque);
        m.f32(self.impulse);
    }
}

/// Prepared per-step soft-row solver data for a [`VehicleAntiRollBar`] (S5a soft-row form, no
/// position pass).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PreparedAntiRollRow {
    pub active: bool,
    pub body_index: i32,
    pub inv_i: Mat3,
    pub jacobian_w: Vec3,
    pub effective_mass: f32,
    pub position_error: f32,
    pub softness: Softness,
    pub max_impulse: f32,
    pub supports: [AntiRollSupportRow; 2],
    pub support_count: usize,
}

/// One supporting body's combined Jacobians for an anti-roll constraint.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AntiRollSupportRow {
    pub body_index: i32,
    pub inv_mass: f32,
    pub inv_i: Mat3,
    pub linear: Vec3,
    pub angular: Vec3,
}

/// Geometry input for preparing one [`VehicleAntiRollBar`] soft constraint row.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AntiRollBarGeometry {
    pub chassis_id: BodyId,
    pub mount_left_world: Vec3,
    pub mount_right_world: Vec3,
    pub susp_left: f32,
    pub susp_right: f32,
    pub both_grounded: bool,
    pub left_ground: Option<BodyId>,
    pub right_ground: Option<BodyId>,
}

impl PreparedAntiRollRow {
    /// Prepare the soft anti-roll constraint row for the step.
    pub(crate) fn prepare(
        bar: &mut VehicleAntiRollBar,
        world: &World,
        geom: AntiRollBarGeometry,
        ctx: &StepContext,
    ) -> Self {
        let AntiRollBarGeometry {
            chassis_id,
            mount_left_world,
            mount_right_world,
            susp_left,
            susp_right,
            both_grounded,
            left_ground,
            right_ground,
        } = geom;
        if !both_grounded || bar.stiffness <= 0.0 {
            bar.impulse = 0.0;
            return Self::default();
        }
        let body = &world.bodies[chassis_id.index()];
        if !body.is_dynamic() || body.set_index != AWAKE_SET || body.local_index == NULL {
            bar.impulse = 0.0;
            return Self::default();
        }
        let body_index = body.local_index;
        let inv_i = body.inv_inertia_world;
        let up = world.rotation(chassis_id).rotate(Vec3::Y);
        let j_w = (mount_left_world - mount_right_world).cross(up);
        let mut supports = [AntiRollSupportRow::default(); 2];
        let mut support_count = 0;
        for (ground, point, linear) in [
            (left_ground, mount_left_world, -up),
            (right_ground, mount_right_world, up),
        ] {
            let Some(id) = ground else { continue };
            let ground = &world.bodies[id.index()];
            if id == chassis_id || ground.set_index != AWAKE_SET || ground.local_index == NULL {
                continue;
            }
            let angular = (point - ground.center).cross(linear);
            if let Some(row) = supports[..support_count]
                .iter_mut()
                .find(|row| row.body_index == ground.local_index)
            {
                row.linear += linear;
                row.angular += angular;
            } else {
                supports[support_count] = AntiRollSupportRow {
                    body_index: ground.local_index,
                    inv_mass: ground.inv_mass,
                    inv_i: ground.inv_inertia_world,
                    linear,
                    angular,
                };
                support_count += 1;
            }
        }
        let mut k_inv = j_w.dot(inv_i.mul_v(j_w));
        for row in &supports[..support_count] {
            k_inv +=
                row.inv_mass * row.linear.dot(row.linear) + row.angular.dot(row.inv_i.mul_v(row.angular));
        }
        if k_inv <= 1.0e-10 {
            bar.impulse = 0.0;
            return Self::default();
        }
        let effective_mass = 1.0 / k_inv;
        // Convert spring stiffness k (N/m) on C = s_L - s_R to natural frequency omega = sqrt(k / m_eff).
        let omega = sqrt(bar.stiffness * k_inv);
        let hertz = det_min(omega / (2.0 * PI), 0.25 * ctx.inv_h);
        let softness = make_soft(hertz, bar.damping_ratio, ctx.h);
        let track_width = det_max((mount_left_world - mount_right_world).length(), 1.0e-3);
        let max_impulse = if bar.max_torque < FLT_MAX {
            ctx.h * (bar.max_torque / track_width)
        } else {
            FLT_MAX
        };
        if !ctx.enable_warm_starting {
            bar.impulse = 0.0;
        }
        Self {
            active: true,
            body_index,
            inv_i,
            jacobian_w: j_w,
            effective_mass,
            position_error: susp_left - susp_right,
            softness,
            max_impulse,
            supports,
            support_count,
        }
    }

    /// Warm-start the chassis angular velocity from the stored impulse.
    pub(crate) fn warm_start(&self, bar: &VehicleAntiRollBar, states: &mut [BodyState]) {
        if !self.active || bar.impulse == 0.0 {
            return;
        }
        let s = &mut states[self.body_index as usize];
        s.w += self.inv_i.mul_v(self.jacobian_w.scale(bar.impulse));
        self.apply_support_impulse(states, bar.impulse);
    }

    /// Solve the soft anti-roll row in S5a's form (`use_bias = true` in biased pass, `false` in relax).
    pub(crate) fn solve(&self, bar: &mut VehicleAntiRollBar, states: &mut [BodyState], use_bias: bool) {
        if !self.active {
            return;
        }
        let mut cdot = self.jacobian_w.dot(states[self.body_index as usize].w);
        for row in &self.supports[..self.support_count] {
            let s = &states[row.body_index as usize];
            cdot += row.linear.dot(s.v) + row.angular.dot(s.w);
        }
        let bias = if use_bias {
            self.softness.bias_rate * self.position_error
        } else {
            0.0
        };
        let lambda = -self.softness.mass_scale * self.effective_mass * (cdot + bias)
            - self.softness.impulse_scale * bar.impulse;
        let old = bar.impulse;
        bar.impulse = det_clamp(old + lambda, -self.max_impulse, self.max_impulse);
        let delta = bar.impulse - old;
        let s = &mut states[self.body_index as usize];
        s.w += self.inv_i.mul_v(self.jacobian_w.scale(delta));
        self.apply_support_impulse(states, delta);
    }

    /// Apply reactions at the same mount points so their force couple balances chassis torque.
    fn apply_support_impulse(&self, states: &mut [BodyState], impulse: f32) {
        for row in &self.supports[..self.support_count] {
            let s = &mut states[row.body_index as usize];
            s.v += row.linear.scale(row.inv_mass * impulse);
            s.w += row.inv_i.mul_v(row.angular.scale(impulse));
        }
    }
}

// -------------------------------------------------------------------------------------------------
// VehicleTrack (Jolt VehicleTrack.h)
// -------------------------------------------------------------------------------------------------

/// Left or right side of a tracked vehicle (`ETrackSide`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TrackSide {
    /// Left track (`-Z` in chassis frame).
    Left = 0,
    /// Right track (`+Z` in chassis frame).
    Right = 1,
}

/// Configuration of one continuous track (`VehicleTrackSettings`).
#[derive(Clone, Debug, PartialEq)]
pub struct VehicleTrackSettings {
    /// Index of the sprocket wheel driven by the engine for this track.
    pub driven_wheel: usize,
    /// Indices of all road wheels belonging to this track (ascending order).
    pub wheels: Vec<usize>,
    /// Moment of inertia of the track and its wheels as seen by the driven sprocket (kg*m^2).
    pub inertia: f32,
    /// Angular damping factor `c` in `dw/dt = -c * w` (1/s).
    pub angular_damping: f32,
    /// Maximum brake torque applied to this track (N*m).
    pub max_brake_torque: f32,
    /// Final drive ratio between transmission output and the driven sprocket.
    pub differential_ratio: f32,
}

impl Default for VehicleTrackSettings {
    fn default() -> Self {
        Self {
            driven_wheel: 0,
            wheels: Vec::new(),
            inertia: 10.0,
            angular_damping: 0.5,
            max_brake_torque: 15000.0,
            differential_ratio: 6.0,
        }
    }
}

impl DetState for VehicleTrackSettings {
    const STATE_TAG: [u8; 8] = *b"VEHTRKST";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.driven_wheel as u32);
        w.u32(self.wheels.len() as u32);
        for &idx in &self.wheels {
            w.u32(idx as u32);
        }
        w.f32(self.inertia);
        w.f32(self.angular_damping);
        w.f32(self.max_brake_torque);
        w.f32(self.differential_ratio);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let driven_wheel = r.u32()? as usize;
        let len = r.u32()? as usize;
        let mut wheels = Vec::with_capacity(len.min(64));
        for _ in 0..len {
            wheels.push(r.u32()? as usize);
        }
        Ok(Self {
            driven_wheel,
            wheels,
            inertia: r.f32()?,
            angular_damping: r.f32()?,
            max_brake_torque: r.f32()?,
            differential_ratio: r.f32()?,
        })
    }
}

impl StateHash for VehicleTrackSettings {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(self.driven_wheel as u64);
        m.u64(self.wheels.len() as u64);
        for &idx in &self.wheels {
            m.u64(idx as u64);
        }
        m.f32(self.inertia);
        m.f32(self.angular_damping);
        m.f32(self.max_brake_torque);
        m.f32(self.differential_ratio);
    }
}

/// Runtime state of one continuous track (`VehicleTrack`).
#[derive(Clone, Debug, PartialEq)]
pub struct VehicleTrack {
    /// Static track settings.
    pub settings: VehicleTrackSettings,
    /// Current angular velocity of the driven sprocket (rad/s).
    pub angular_velocity: f32,
}

impl VehicleTrack {
    /// Construct a stationary track from settings.
    #[must_use]
    pub fn new(settings: VehicleTrackSettings) -> Self {
        Self {
            settings,
            angular_velocity: 0.0,
        }
    }
}

impl DetState for VehicleTrack {
    const STATE_TAG: [u8; 8] = *b"VEHTRACK";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.settings.save(w);
        w.f32(self.angular_velocity);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            settings: VehicleTrackSettings::load(r)?,
            angular_velocity: r.f32()?,
        })
    }
}

impl StateHash for VehicleTrack {
    fn hash_into(&self, m: &mut Mix) {
        self.settings.hash_into(m);
        m.f32(self.angular_velocity);
    }
}

// -------------------------------------------------------------------------------------------------
// Deterministic small-matrix Gaussian elimination (Jolt Math/GaussianElimination.h)
// -------------------------------------------------------------------------------------------------

/// Solve `A * x = b` in place for small `n x n` row-major matrix `a` and right-hand side `b`
/// using partial pivoting (Jolt's `GaussianElimination`).
///
/// Returns `true` on success (solution written into `b`), `false` for invalid dimensions
/// or a singular matrix.
pub fn gaussian_elimination(n: usize, a: &mut [f32], b: &mut [f32]) -> bool {
    if n == 0 || b.len() < n || n.checked_mul(n).is_none_or(|entries| a.len() < entries) {
        return false;
    }
    for i in 0..n {
        // Find largest pivot in column `i` at or below row `i`.
        let mut pivot_row = i;
        let mut pivot_abs = a[i * n + i].abs();
        for r in (i + 1)..n {
            let v = a[r * n + i].abs();
            if v > pivot_abs {
                pivot_abs = v;
                pivot_row = r;
            }
        }
        if pivot_abs.is_nan() || pivot_abs <= 1.0e-12 {
            return false;
        }
        if pivot_row != i {
            for c in i..n {
                a.swap(i * n + c, pivot_row * n + c);
            }
            b.swap(i, pivot_row);
        }
        let inv_pivot = 1.0 / a[i * n + i];
        for r in (i + 1)..n {
            let factor = a[r * n + i] * inv_pivot;
            if factor == 0.0 {
                continue;
            }
            a[r * n + i] = 0.0;
            for c in (i + 1)..n {
                a[r * n + c] -= factor * a[i * n + c];
            }
            b[r] -= factor * b[i];
        }
    }
    // Back substitution.
    for i in (0..n).rev() {
        let mut sum = b[i];
        for c in (i + 1)..n {
            sum -= a[i * n + c] * b[c];
        }
        b[i] = sum / a[i * n + i];
    }
    true
}
