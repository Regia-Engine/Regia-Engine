// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021-2023 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Constraints/SpringSettings.h, MotorSettings.h and ConstraintPart/SpringPart.h, MIT licence.
//! Spring and motor settings for Jolt-derived joints (`SwingTwist`, `SixDof`), mapped onto the
//! Soft Step solver's [`make_soft`] formulation.
//!
//! # Exact spring mapping
//!
//! A 1-DOF linear or angular spring-damper obeys:
//!
//! ```text
//! F = -k * C - c * C_dot
//! ```
//!
//! where `C` is the signed constraint error, `C_dot = J v` is the constraint velocity, `k >= 0` is
//! the stiffness, and `c >= 0` is the damping coefficient. Given the row's effective mass
//! `m_eff = (J M^-1 J^T)^-1 > 0` and substep duration `h > 0`, Soft Step integrates this implicitly
//! via [`make_soft`]`(hertz, damping_ratio, h)` (Erin Catto, GDC 2011, "Soft Constraints:
//! Reinventing The Spring"):
//!
//! ```text
//! omega        = 2 * pi * hertz
//! a1           = 2 * damping_ratio + h * omega
//! a2           = h * omega * a1
//! a3           = 1 / (1 + a2)
//! bias_rate    = omega / a1
//! mass_scale   = a2 * a3
//! impulse_scale = a3
//! delta_lambda = -mass_scale * m_eff * (C_dot - v_target + bias_rate * C) - impulse_scale * lambda_old
//! ```
//!
//! Substituting `k = m_eff * omega^2` and `c = 2 * m_eff * damping_ratio * omega` yields the exact
//! algebraic equivalence with Jolt's `SpringPart` softness `gamma = 1 / (h * (c + h * k))`:
//!
//! - **Stiffness and damping** (`SpringMode::StiffnessAndDamping`, `k > 0`, `m_eff > 0`):
//!   - `omega = sqrt(k / m_eff)`
//!   - `hertz = omega / (2 * pi)`
//!   - `damping_ratio = c / (2 * sqrt(k * m_eff))`
//! - **Mass-normalized stiffness and damping** (`SpringMode::MassNormalizedStiffnessAndDamping`,
//!   `k_n = k / m_eff > 0`, `c_n = c / m_eff >= 0`):
//!   - `omega = sqrt(k_n)`
//!   - `hertz = omega / (2 * pi)`
//!   - `damping_ratio = c_n / (2 * omega)`
//! - **Pure damper limit** (`k = 0`, `c > 0`, used by [`MotorState::PositionAndVelocity`]): taking
//!   `k -> 0+` in the equations above gives `bias_rate = 0`, `a2 = h * c / m_eff` (or `h * c_n` in
//!   mass-normalized mode), `a3 = 1 / (1 + a2)`, `mass_scale = a2 * a3`, `impulse_scale = a3`.
//!
//! # Facade form
//!
//! The `regia_phys_core::joint` facade exposes [`SpringSettings`] with all three [`SpringMode`]
//! representations; [`SpringMode::FrequencyAndDamping`] is the primary Soft Step form (mass
//! independent), while [`SpringMode::StiffnessAndDamping`] and
//! [`SpringMode::MassNormalizedStiffnessAndDamping`] map to `(hertz, damping_ratio)` through the
//! row effective mass on every step via [`SpringSettings::to_softness`].

use super::Field;
use crate::constants::PI;
use crate::hash::Mix;
use crate::linalg::{TINY_SQ, sqrt};
use crate::solver::{Softness, make_soft};
use crate::state::{DetReader, DetStateError, DetWriter};

/// Selects how a [`SpringSettings`] parameterizes spring stiffness and damping (Jolt's `ESpringMode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SpringMode {
    /// Oscillation frequency in hertz and non-dimensional damping ratio (`0` = undamped, `1` = critical).
    #[default]
    FrequencyAndDamping,
    /// Stiffness `k` (`N/m` or `N*m/rad`) and damping `c` (`N*s/m` or `N*s*m/rad`) in `F = -k x - c v`.
    StiffnessAndDamping,
    /// Acceleration-mode stiffness `k_n` (`1/s^2`) and damping `c_n` (`1/s`) in `F = m_eff (-k_n x - c_n v)`.
    MassNormalizedStiffnessAndDamping,
}

impl Field for SpringMode {
    fn put(&self, w: &mut DetWriter) {
        let tag = match self {
            Self::FrequencyAndDamping => 0u8,
            Self::StiffnessAndDamping => 1u8,
            Self::MassNormalizedStiffnessAndDamping => 2u8,
        };
        w.u8(tag);
    }

    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::FrequencyAndDamping),
            1 => Ok(Self::StiffnessAndDamping),
            2 => Ok(Self::MassNormalizedStiffnessAndDamping),
            t => Err(DetStateError::bad_value(format_args!("spring mode tag {t}"))),
        }
    }

    fn mix(&self, m: &mut Mix) {
        let tag = match self {
            Self::FrequencyAndDamping => 0u64,
            Self::StiffnessAndDamping => 1u64,
            Self::MassNormalizedStiffnessAndDamping => 2u64,
        };
        m.u64(tag);
    }
}

/// Settings for a linear or angular spring (Jolt's `SpringSettings`).
///
/// See the module documentation for the exact conversion from stiffness and damping to Soft Step's
/// `(hertz, damping_ratio)` and [`make_soft`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringSettings {
    /// Parameterization mode.
    pub mode: SpringMode,
    /// Frequency in hertz ([`SpringMode::FrequencyAndDamping`]), stiffness `k`
    /// ([`SpringMode::StiffnessAndDamping`]), or mass-normalized stiffness `k_n`
    /// ([`SpringMode::MassNormalizedStiffnessAndDamping`]).
    pub frequency_or_stiffness: f32,
    /// Damping ratio ([`SpringMode::FrequencyAndDamping`]), damping `c`
    /// ([`SpringMode::StiffnessAndDamping`]), or mass-normalized damping `c_n`
    /// ([`SpringMode::MassNormalizedStiffnessAndDamping`]).
    pub damping: f32,
}

impl Default for SpringSettings {
    fn default() -> Self {
        Self {
            mode: SpringMode::FrequencyAndDamping,
            frequency_or_stiffness: 0.0,
            damping: 0.0,
        }
    }
}

impl SpringSettings {
    /// Spring specified by oscillation frequency in hertz and non-dimensional damping ratio.
    #[must_use]
    pub const fn frequency_and_damping(frequency: f32, damping_ratio: f32) -> Self {
        Self {
            mode: SpringMode::FrequencyAndDamping,
            frequency_or_stiffness: frequency,
            damping: damping_ratio,
        }
    }

    /// Spring specified by stiffness `k` and damping `c` in `F = -k x - c v`.
    #[must_use]
    pub const fn stiffness_and_damping(stiffness: f32, damping: f32) -> Self {
        Self {
            mode: SpringMode::StiffnessAndDamping,
            frequency_or_stiffness: stiffness,
            damping,
        }
    }

    /// Spring specified by mass-normalized stiffness `k_n` and damping `c_n` in
    /// `F = m_eff (-k_n x - c_n v)`.
    #[must_use]
    pub const fn mass_normalized(stiffness: f32, damping: f32) -> Self {
        Self {
            mode: SpringMode::MassNormalizedStiffnessAndDamping,
            frequency_or_stiffness: stiffness,
            damping,
        }
    }

    /// Whether the spring has positive frequency or stiffness (soft rather than hard).
    #[must_use]
    pub fn has_stiffness(&self) -> bool {
        self.frequency_or_stiffness > 0.0
    }

    /// Whether the spring has positive stiffness or (in stiffness/damping modes) positive damping.
    #[must_use]
    pub fn has_stiffness_or_damping(&self) -> bool {
        self.frequency_or_stiffness > 0.0
            || (self.mode != SpringMode::FrequencyAndDamping && self.damping > 0.0)
    }

    /// Whether both scalar parameters are finite and non-negative.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.frequency_or_stiffness.is_finite()
            && self.damping.is_finite()
            && self.frequency_or_stiffness >= 0.0
            && self.damping >= 0.0
    }

    /// Map this spring to `(hertz, damping_ratio)` for a constraint row with effective mass
    /// `effective_mass`. Returns `None` when stiffness/frequency is zero or `effective_mass` is
    /// degenerate.
    #[must_use]
    pub fn to_hertz_damping(&self, effective_mass: f32) -> Option<(f32, f32)> {
        let k = self.frequency_or_stiffness;
        if k <= 0.0 || effective_mass <= TINY_SQ {
            return None;
        }
        match self.mode {
            SpringMode::FrequencyAndDamping => Some((k, self.damping)),
            SpringMode::StiffnessAndDamping => {
                let omega = sqrt(k / effective_mass);
                let hertz = omega / (2.0 * PI);
                let denom = 2.0 * sqrt(k * effective_mass);
                let zeta = if denom > TINY_SQ {
                    self.damping / denom
                } else {
                    0.0
                };
                Some((hertz, zeta))
            }
            SpringMode::MassNormalizedStiffnessAndDamping => {
                let omega = sqrt(k);
                let hertz = omega / (2.0 * PI);
                let zeta = if omega > TINY_SQ {
                    self.damping / (2.0 * omega)
                } else {
                    0.0
                };
                Some((hertz, zeta))
            }
        }
    }

    /// Compute Soft Step [`Softness`] coefficients for a row with effective mass `effective_mass`
    /// over substep duration `h`.
    ///
    /// When stiffness is positive this calls [`make_soft`] with [`Self::to_hertz_damping`]. When
    /// stiffness is zero and damping is positive in a stiffness/damping mode, it evaluates the
    /// exact `k -> 0+` pure-damper limit (`bias_rate = 0`).
    #[must_use]
    pub fn to_softness(&self, effective_mass: f32, h: f32) -> Softness {
        if effective_mass <= TINY_SQ || h <= 0.0 {
            return Softness::default();
        }
        if let Some((hertz, zeta)) = self.to_hertz_damping(effective_mass) {
            return make_soft(hertz, zeta, h);
        }
        if self.damping > 0.0 {
            let a2 = match self.mode {
                SpringMode::FrequencyAndDamping => return Softness::default(),
                SpringMode::StiffnessAndDamping => h * self.damping / effective_mass,
                SpringMode::MassNormalizedStiffnessAndDamping => h * self.damping,
            };
            let a3 = 1.0 / (1.0 + a2);
            return Softness {
                bias_rate: 0.0,
                mass_scale: a2 * a3,
                impulse_scale: a3,
            };
        }
        Softness::default()
    }
}

impl Field for SpringSettings {
    fn put(&self, w: &mut DetWriter) {
        self.mode.put(w);
        w.f32(self.frequency_or_stiffness);
        w.f32(self.damping);
    }

    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            mode: SpringMode::get(r)?,
            frequency_or_stiffness: r.f32()?,
            damping: r.f32()?,
        })
    }

    fn mix(&self, m: &mut Mix) {
        self.mode.mix(m);
        m.f32(self.frequency_or_stiffness);
        m.f32(self.damping);
    }
}

/// Operating mode of a joint axis motor (Jolt's `EMotorState`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MotorState {
    /// Motor is off (passive friction may still apply).
    #[default]
    Off,
    /// Drives toward the target velocity up to the motor's force or torque limits.
    Velocity,
    /// Drives toward the target position using the motor's spring (`F = k (x_t - x) - c v`).
    Position,
    /// Drives toward both target position and target velocity (`F = k (x_t - x) + c (v_t - v)`).
    PositionAndVelocity,
}

impl MotorState {
    /// `true` for [`MotorState::Velocity`] and [`MotorState::PositionAndVelocity`].
    #[must_use]
    pub const fn is_velocity(self) -> bool {
        matches!(self, Self::Velocity | Self::PositionAndVelocity)
    }

    /// `true` for [`MotorState::Position`] and [`MotorState::PositionAndVelocity`].
    #[must_use]
    pub const fn is_position(self) -> bool {
        matches!(self, Self::Position | Self::PositionAndVelocity)
    }
}

impl Field for MotorState {
    fn put(&self, w: &mut DetWriter) {
        let tag = match self {
            Self::Off => 0u8,
            Self::Velocity => 1u8,
            Self::Position => 2u8,
            Self::PositionAndVelocity => 3u8,
        };
        w.u8(tag);
    }

    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::Off),
            1 => Ok(Self::Velocity),
            2 => Ok(Self::Position),
            3 => Ok(Self::PositionAndVelocity),
            t => Err(DetStateError::bad_value(format_args!("motor state tag {t}"))),
        }
    }

    fn mix(&self, m: &mut Mix) {
        let tag = match self {
            Self::Off => 0u64,
            Self::Velocity => 1u64,
            Self::Position => 2u64,
            Self::PositionAndVelocity => 3u64,
        };
        m.u64(tag);
    }
}

/// Spring parameters and force/torque limits for a constraint motor (Jolt's `MotorSettings`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MotorSettings {
    /// Spring used when the motor is in [`MotorState::Position`] or
    /// [`MotorState::PositionAndVelocity`]. Defaults to 2 Hz with critical damping (`1.0`).
    pub spring: SpringSettings,
    /// Minimum linear force in newtons (default `-f32::MAX`).
    pub min_force_limit: f32,
    /// Maximum linear force in newtons (default `f32::MAX`).
    pub max_force_limit: f32,
    /// Minimum angular torque in newton-meters (default `-f32::MAX`).
    pub min_torque_limit: f32,
    /// Maximum angular torque in newton-meters (default `f32::MAX`).
    pub max_torque_limit: f32,
}

impl Default for MotorSettings {
    fn default() -> Self {
        Self {
            spring: SpringSettings::frequency_and_damping(2.0, 1.0),
            min_force_limit: -f32::MAX,
            max_force_limit: f32::MAX,
            min_torque_limit: -f32::MAX,
            max_torque_limit: f32::MAX,
        }
    }
}

impl MotorSettings {
    /// Motor with frequency/damping spring and unconstrained force/torque limits.
    #[must_use]
    pub const fn new(frequency: f32, damping_ratio: f32) -> Self {
        Self {
            spring: SpringSettings::frequency_and_damping(frequency, damping_ratio),
            min_force_limit: -f32::MAX,
            max_force_limit: f32::MAX,
            min_torque_limit: -f32::MAX,
            max_torque_limit: f32::MAX,
        }
    }

    /// Motor with an explicit [`SpringSettings`] and symmetric force and torque limits.
    #[must_use]
    pub const fn with_limits(spring: SpringSettings, force_limit: f32, torque_limit: f32) -> Self {
        Self {
            spring,
            min_force_limit: -force_limit,
            max_force_limit: force_limit,
            min_torque_limit: -torque_limit,
            max_torque_limit: torque_limit,
        }
    }

    /// Set symmetric linear force limits `[-limit, limit]` in newtons.
    pub fn set_force_limit(&mut self, limit: f32) {
        self.min_force_limit = -limit;
        self.max_force_limit = limit;
    }

    /// Set asymmetric linear force limits `[min, max]` in newtons.
    pub fn set_force_limits(&mut self, min: f32, max: f32) {
        self.min_force_limit = min;
        self.max_force_limit = max;
    }

    /// Set symmetric angular torque limits `[-limit, limit]` in newton-meters.
    pub fn set_torque_limit(&mut self, limit: f32) {
        self.min_torque_limit = -limit;
        self.max_torque_limit = limit;
    }

    /// Set asymmetric angular torque limits `[min, max]` in newton-meters.
    pub fn set_torque_limits(&mut self, min: f32, max: f32) {
        self.min_torque_limit = min;
        self.max_torque_limit = max;
    }

    /// Whether the spring parameters are valid and min limits do not exceed max limits.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.spring.is_valid()
            && self.min_force_limit.is_finite()
            && self.max_force_limit.is_finite()
            && self.min_torque_limit.is_finite()
            && self.max_torque_limit.is_finite()
            && self.min_force_limit <= self.max_force_limit
            && self.min_torque_limit <= self.max_torque_limit
    }
}

impl Field for MotorSettings {
    fn put(&self, w: &mut DetWriter) {
        self.spring.put(w);
        w.f32(self.min_force_limit);
        w.f32(self.max_force_limit);
        w.f32(self.min_torque_limit);
        w.f32(self.max_torque_limit);
    }

    fn get(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            spring: SpringSettings::get(r)?,
            min_force_limit: r.f32()?,
            max_force_limit: r.f32()?,
            min_torque_limit: r.f32()?,
            max_torque_limit: r.f32()?,
        })
    }

    fn mix(&self, m: &mut Mix) {
        self.spring.mix(m);
        m.f32(self.min_force_limit);
        m.f32(self.max_force_limit);
        m.f32(self.min_torque_limit);
        m.f32(self.max_torque_limit);
    }
}
