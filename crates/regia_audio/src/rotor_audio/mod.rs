// SPDX-License-Identifier: MPL-2.0
//! Multirotor motor and aerodynamic sound synthesis (ADR-15930, `docs/specs/16-audio.md` § 3h).
//!
//! Generic real-time procedural audio for multirotor aircraft and boosted drones:
//!
//! - **Per-rotor synthesis**: blade-pass tones (`f_BPF = (rpm / 60) * blades` and harmonics) and
//!   brushless electric motor whine (`f_elec = (rpm / 60) * (pole_count / 2)` and harmonics),
//!   whose amplitude and spectral brightness follow normalized rotor load. Summing multiple
//!   rotors with independent continuous phase accumulators produces natural acoustic beating.
//! - **Jet-boost layer**: two-band turbulent mixing noise (low-mid rumble + high-frequency
//!   exhaust hiss) plus an optional turbine spool tone whose level and filter bands sweep with
//!   normalized boost.
//! - **Air-wake layer**: broadband aerodynamic noise whose level and bandpass center frequency
//!   follow airspeed.
//! - **Spatialization**: plays through the existing [`AudioEmitter`](crate::AudioEmitter) pipeline
//!   (distance rolloff, panning, binaural HRTF, occlusion, air absorption, and Doppler).
//!
//! Inputs are carried by the plain [`RotorAudioInputs`] struct (also an ECS component) so any
//! flight controller or gameplay loop can feed per-rotor RPM, load, jet boost, and airspeed
//! without coupling to audio internals.

mod plugin;
mod synth;

pub use plugin::{
    RotorAudio, RotorAudioBudget, RotorAudioPlugin, RotorAudioRuntime, RotorAudioState,
    default_rotor_emitter, rotor_audio_apply, rotor_audio_step,
};
pub use synth::{RotorSynthCore, RotorSynthData, RotorSynthHandle, RotorSynthShared};

use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use crate::bus::MUTE_DB;
use crate::spatial::{db_to_gain, gain_to_db};
use crate::vehicle_audio::one_pole_coefficient;

/// Most rotors one multirotor audio model synthesizes simultaneously.
pub const MAX_ROTORS: usize = 8;

/// Most blade-pass harmonics per rotor.
pub const MAX_BPF_HARMONICS: usize = 8;

/// Most motor electrical whine harmonic orders per rotor.
pub const MAX_MOTOR_HARMONICS: usize = 6;

/// Highest legal harmonic order for electric motor whine.
pub const MAX_MOTOR_HARMONIC_ORDER: u8 = 16;

/// Default synthesis sample rate, Hz.
pub const DEFAULT_ROTOR_SAMPLE_RATE: u32 = 48_000;

/// Per-rotor kinematic and loading drive fed into the multirotor audio model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Reflect, Serialize, Deserialize)]
#[reflect(Default, Debug)]
pub struct RotorDriveInput {
    /// Rotor shaft angular speed, revolutions per minute (`>= 0`).
    pub rpm: f32,
    /// Normalized aerodynamic and electrical load in `0.0..=1.0`.
    pub load: f32,
}

/// Plain per-frame drive inputs for a multirotor body.
///
/// Designed as a plain struct and ECS component so any flight controller or test harness can
/// populate per-rotor RPM, per-rotor load, jet boost, and airspeed without coupling to synthesis
/// internals.
#[derive(Component, Clone, Copy, Debug, PartialEq, Reflect, Serialize, Deserialize)]
#[reflect(Component, Default, Debug)]
pub struct RotorAudioInputs {
    /// Active entries in [`Self::rotors`] (`0..=MAX_ROTORS`).
    pub rotor_count: usize,
    /// Per-rotor shaft speed (RPM) and normalized load (`0..=1`).
    pub rotors: [RotorDriveInput; MAX_ROTORS],
    /// Normalized jet-boost / thruster intensity (`0.0..=1.0`, 0 = off).
    pub jet_boost: f32,
    /// Airspeed through the surrounding air, meters per second (`>= 0`).
    pub airspeed_mps: f32,
}

impl Default for RotorAudioInputs {
    fn default() -> Self {
        Self {
            rotor_count: 0,
            rotors: [RotorDriveInput::default(); MAX_ROTORS],
            jet_boost: 0.0,
            airspeed_mps: 0.0,
        }
    }
}

impl RotorAudioInputs {
    /// Builds four-rotor inputs from per-rotor RPM and load arrays.
    #[must_use]
    pub fn quad(rpms: [f32; 4], loads: [f32; 4], jet_boost: f32, airspeed_mps: f32) -> Self {
        let mut rotors = [RotorDriveInput::default(); MAX_ROTORS];
        for i in 0..4 {
            rotors[i] = RotorDriveInput {
                rpm: rpms[i],
                load: loads[i],
            };
        }
        Self {
            rotor_count: 4,
            rotors,
            jet_boost,
            airspeed_mps,
        }
    }

    /// Builds inputs from a slice of per-rotor drives (clamped to [`MAX_ROTORS`]).
    #[must_use]
    pub fn from_slice(drives: &[RotorDriveInput], jet_boost: f32, airspeed_mps: f32) -> Self {
        let count = drives.len().min(MAX_ROTORS);
        let mut rotors = [RotorDriveInput::default(); MAX_ROTORS];
        rotors[..count].copy_from_slice(&drives[..count]);
        Self {
            rotor_count: count,
            rotors,
            jet_boost,
            airspeed_mps,
        }
    }

    /// Builds inputs with `rotor_count` rotors all driven at the same `rpm` and `load`.
    #[must_use]
    pub fn uniform(rotor_count: usize, rpm: f32, load: f32, jet_boost: f32, airspeed_mps: f32) -> Self {
        let count = rotor_count.min(MAX_ROTORS);
        let mut rotors = [RotorDriveInput::default(); MAX_ROTORS];
        for slot in &mut rotors[..count] {
            *slot = RotorDriveInput { rpm, load };
        }
        Self {
            rotor_count: count,
            rotors,
            jet_boost,
            airspeed_mps,
        }
    }

    /// Active per-rotor drives (`0..=MAX_ROTORS`).
    #[must_use]
    pub fn active_rotors(&self) -> &[RotorDriveInput] {
        let n = self.rotor_count.min(MAX_ROTORS);
        &self.rotors[..n]
    }
}

/// Blade-pass tone configuration per rotor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RotorBladeConfig {
    /// Number of propeller blades per rotor (`1..=12`; `f_BPF = (rpm / 60) * blades`).
    pub blades: u8,
    /// Reference RPM where the unscaled blade-pass level reaches `gain_db` (`> 0`).
    pub ref_rpm: f32,
    /// Base level of the blade-pass layer at `ref_rpm` and full load, dB.
    pub gain_db: f32,
    /// Number of blade-pass harmonics synthesized (`1..=MAX_BPF_HARMONICS`).
    pub harmonics: u8,
    /// Amplitude scaling exponent with normalized RPM (`0.2..=4.0`).
    pub rpm_exponent: f32,
    /// Fraction of full-load amplitude present at zero load (thickness noise share, `0..=1`).
    pub idle_load_share: f32,
    /// Curve exponent mapping load to amplitude and brightness (`0.2..=4.0`).
    pub load_exponent: f32,
    /// Harmonic roll-off exponent `sigma` (`h^-sigma`) at zero load (`>= rolloff_loaded`).
    pub rolloff_idle: f32,
    /// Harmonic roll-off exponent `sigma` (`h^-sigma`) at full load (`<= rolloff_idle`).
    pub rolloff_loaded: f32,
    /// Low-pass brightness filter cutoff at zero load, Hz (`<= cutoff_loaded_hz`).
    pub cutoff_idle_hz: f32,
    /// Low-pass brightness filter cutoff at full load, Hz (`>= cutoff_idle_hz`).
    pub cutoff_loaded_hz: f32,
}

impl Default for RotorBladeConfig {
    fn default() -> Self {
        Self {
            blades: 2,
            ref_rpm: 6_000.0,
            gain_db: -6.0,
            harmonics: 6,
            rpm_exponent: 1.25,
            idle_load_share: 0.25,
            load_exponent: 1.0,
            rolloff_idle: 2.3,
            rolloff_loaded: 0.75,
            cutoff_idle_hz: 1_100.0,
            cutoff_loaded_hz: 9_000.0,
        }
    }
}

/// Brushless electric motor whine configuration per rotor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MotorWhineConfig {
    /// Magnetic pole count (even integer `2..=64`; `f_elec = (rpm / 60) * (pole_count / 2)`).
    pub pole_count: u8,
    /// Reference RPM where the whine level reaches `gain_db` at full load (`> 0`).
    pub ref_rpm: f32,
    /// Base level of the motor whine at `ref_rpm` and full load, dB.
    pub gain_db: f32,
    /// Harmonic orders of `f_elec` (`0` = unused slot, non-zero entries in `1..=16`).
    pub harmonic_orders: [u8; MAX_MOTOR_HARMONICS],
    /// Fraction of full-load motor whine present at zero load (`0..=1`).
    pub idle_load_share: f32,
    /// Harmonic roll-off exponent at zero load (`>= rolloff_loaded`).
    pub rolloff_idle: f32,
    /// Harmonic roll-off exponent at full load (`<= rolloff_idle`).
    pub rolloff_loaded: f32,
}

impl Default for MotorWhineConfig {
    fn default() -> Self {
        Self {
            pole_count: 14,
            ref_rpm: 6_000.0,
            gain_db: -13.0,
            harmonic_orders: [1, 2, 3, 4, 6, 0],
            idle_load_share: 0.2,
            rolloff_idle: 2.0,
            rolloff_loaded: 0.8,
        }
    }
}

/// Jet-boost / thruster layer configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JetBoostConfig {
    /// Level of the broadband jet mix at full boost (`jet_boost = 1.0`), dB.
    pub gain_db: f32,
    /// Power curve mapping `jet_boost` to amplitude (`0.2..=4.0`).
    pub gain_exponent: f32,
    /// Low-mid turbulent rumble bandpass center at minimum boost, Hz.
    pub rumble_min_hz: f32,
    /// Low-mid turbulent rumble bandpass center at full boost, Hz.
    pub rumble_max_hz: f32,
    /// Quality factor `Q` of the rumble bandpass filter.
    pub rumble_q: f32,
    /// High-frequency exhaust hiss bandpass center at minimum boost, Hz.
    pub hiss_min_hz: f32,
    /// High-frequency exhaust hiss bandpass center at full boost, Hz.
    pub hiss_max_hz: f32,
    /// Quality factor `Q` of the hiss bandpass filter.
    pub hiss_q: f32,
    /// Mix share of high-frequency hiss vs low-mid rumble (`0..=1`).
    pub hiss_share: f32,
    /// Optional tonal turbine spool level at full boost, dB (`<= -90` disables).
    pub turbine_gain_db: f32,
    /// Turbine spool tone frequency at minimum boost, Hz.
    pub turbine_min_hz: f32,
    /// Turbine spool tone frequency at full boost, Hz.
    pub turbine_max_hz: f32,
}

impl Default for JetBoostConfig {
    fn default() -> Self {
        Self {
            gain_db: -5.0,
            gain_exponent: 1.35,
            rumble_min_hz: 120.0,
            rumble_max_hz: 340.0,
            rumble_q: 0.9,
            hiss_min_hz: 900.0,
            hiss_max_hz: 3_800.0,
            hiss_q: 0.65,
            hiss_share: 0.55,
            turbine_gain_db: -16.0,
            turbine_min_hz: 1_400.0,
            turbine_max_hz: 4_600.0,
        }
    }
}

/// Broadband air-wake layer configuration (level and band follow airspeed).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AirWakeConfig {
    /// Level at `ref_speed_mps`, dB.
    pub gain_db: f32,
    /// Airspeed below which the air-wake layer is silent, m/s (`>= 0`).
    pub min_speed_mps: f32,
    /// Reference airspeed where normalized speed equals 1, m/s (`> min_speed_mps`).
    pub ref_speed_mps: f32,
    /// Speed cap for level and band scaling, m/s (`>= ref_speed_mps`).
    pub max_speed_mps: f32,
    /// Power exponent mapping normalized speed to amplitude (`0.2..=4.0`).
    pub speed_exponent: f32,
    /// Bandpass center frequency near `min_speed_mps`, Hz.
    pub band_min_hz: f32,
    /// Bandpass center frequency at `max_speed_mps`, Hz (`>= band_min_hz`).
    pub band_max_hz: f32,
    /// Quality factor `Q` of the broadband wake bandpass filter.
    pub band_q: f32,
}

impl Default for AirWakeConfig {
    fn default() -> Self {
        Self {
            gain_db: -8.0,
            min_speed_mps: 1.0,
            ref_speed_mps: 120.0,
            max_speed_mps: 200.0,
            speed_exponent: 1.5,
            band_min_hz: 220.0,
            band_max_hz: 3_200.0,
            band_q: 0.85,
        }
    }
}

/// Time constants of the control-rate and per-sample smoothers, seconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RotorSmoothingConfig {
    /// Control-rate RPM smoother time constant, seconds (`0..=5`).
    pub rpm_secs: f32,
    /// Control-rate load smoother time constant, seconds (`0..=5`).
    pub load_secs: f32,
    /// Control-rate jet-boost smoother time constant, seconds (`0..=5`).
    pub boost_secs: f32,
    /// Control-rate airspeed smoother time constant, seconds (`0..=5`).
    pub airspeed_secs: f32,
    /// Audio-thread per-sample parameter slew time constant, seconds (`0.001..=0.5`).
    pub synth_slew_secs: f32,
}

impl Default for RotorSmoothingConfig {
    fn default() -> Self {
        Self {
            rpm_secs: 0.025,
            load_secs: 0.04,
            boost_secs: 0.05,
            airspeed_secs: 0.06,
            synth_slew_secs: 0.015,
        }
    }
}

/// Complete configuration of a multirotor sound synthesizer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RotorAudioConfig {
    /// Human- and agent-readable name.
    pub name: String,
    /// Nominal rotor count (`1..=MAX_ROTORS`).
    pub rotor_count: usize,
    /// Bus name (`None` routes to `World`).
    pub bus: Option<String>,
    /// Master output level trim, dB.
    pub master_gain_db: f32,
    /// Deterministic PRNG seed for noise layers and rotor initial phase stagger.
    pub seed: u64,
    /// Blade-pass harmonic model.
    pub blade: RotorBladeConfig,
    /// Electric motor whine harmonic model.
    pub motor: MotorWhineConfig,
    /// Jet-boost layer.
    pub jet_boost: JetBoostConfig,
    /// Air-wake broadband noise layer.
    pub air_wake: AirWakeConfig,
    /// Control-rate and sample-rate smoothing time constants.
    pub smoothing: RotorSmoothingConfig,
}

impl Default for RotorAudioConfig {
    fn default() -> Self {
        Self::quadcopter()
    }
}

impl RotorAudioConfig {
    /// Standard four-rotor, two-blade, 14-pole electric quadcopter preset.
    #[must_use]
    pub fn quadcopter() -> Self {
        Self {
            name: "quadcopter".to_string(),
            rotor_count: 4,
            bus: None,
            master_gain_db: 0.0,
            seed: 0x524F_544F_5230_3031,
            blade: RotorBladeConfig::default(),
            motor: MotorWhineConfig::default(),
            jet_boost: JetBoostConfig::default(),
            air_wake: AirWakeConfig::default(),
            smoothing: RotorSmoothingConfig::default(),
        }
    }

    /// Heavier six-rotor, three-blade, 14-pole hexacopter preset.
    #[must_use]
    pub fn hexacopter() -> Self {
        let mut cfg = Self::quadcopter();
        cfg.name = "hexacopter".to_string();
        cfg.rotor_count = 6;
        cfg.blade.blades = 3;
        cfg.blade.ref_rpm = 4_800.0;
        cfg.motor.ref_rpm = 4_800.0;
        cfg
    }

    /// High-speed boosted four-rotor, three-blade preset with stronger jet-boost and air-wake.
    #[must_use]
    pub fn boosted_drone() -> Self {
        let mut cfg = Self::quadcopter();
        cfg.name = "boosted_drone".to_string();
        cfg.rotor_count = 4;
        cfg.blade.blades = 3;
        cfg.blade.ref_rpm = 8_000.0;
        cfg.motor.ref_rpm = 8_000.0;
        cfg.jet_boost.gain_db = -3.0;
        cfg.air_wake.gain_db = -6.0;
        cfg.air_wake.ref_speed_mps = 140.0;
        cfg.air_wake.max_speed_mps = 220.0;
        cfg
    }

    /// Looks up a built-in preset by name (`quadcopter`, `hexacopter`, `boosted_drone`).
    #[must_use]
    pub fn by_preset(name: &str) -> Option<Self> {
        match name {
            "quadcopter" => Some(Self::quadcopter()),
            "hexacopter" => Some(Self::hexacopter()),
            "boosted_drone" => Some(Self::boosted_drone()),
            _ => None,
        }
    }

    /// Validates every field and range.
    ///
    /// # Errors
    /// [`RotorAudioError`] naming the first invalid field.
    pub fn validate(&self) -> Result<(), RotorAudioError> {
        let within = |field: &str, v: f32, lo: f32, hi: f32| {
            if v.is_finite() && (lo..=hi).contains(&v) {
                Ok(())
            } else {
                Err(RotorAudioError::bad(field, format!("{v} is outside {lo}..={hi}")))
            }
        };
        if self.name.trim().is_empty() {
            return Err(RotorAudioError::bad("name", "is empty"));
        }
        if self.rotor_count == 0 || self.rotor_count > MAX_ROTORS {
            return Err(RotorAudioError::bad(
                "rotor_count",
                format!("must be in 1..={MAX_ROTORS}"),
            ));
        }
        within("master_gain_db", self.master_gain_db, -100.0, 12.0)?;

        // Blade config.
        let b = &self.blade;
        if b.blades == 0 || b.blades > 12 {
            return Err(RotorAudioError::bad("blade.blades", "must be in 1..=12"));
        }
        within("blade.ref_rpm", b.ref_rpm, 100.0, 100_000.0)?;
        within("blade.gain_db", b.gain_db, -100.0, 12.0)?;
        if b.harmonics == 0 || usize::from(b.harmonics) > MAX_BPF_HARMONICS {
            return Err(RotorAudioError::bad(
                "blade.harmonics",
                format!("must be in 1..={MAX_BPF_HARMONICS}"),
            ));
        }
        within("blade.rpm_exponent", b.rpm_exponent, 0.2, 4.0)?;
        within("blade.idle_load_share", b.idle_load_share, 0.0, 1.0)?;
        within("blade.load_exponent", b.load_exponent, 0.2, 4.0)?;
        within("blade.rolloff_idle", b.rolloff_idle, 0.2, 6.0)?;
        within("blade.rolloff_loaded", b.rolloff_loaded, 0.1, 6.0)?;
        if b.rolloff_loaded > b.rolloff_idle {
            return Err(RotorAudioError::bad(
                "blade.rolloff_loaded",
                "must be <= blade.rolloff_idle (load raises brightness)",
            ));
        }
        within("blade.cutoff_idle_hz", b.cutoff_idle_hz, 100.0, 20_000.0)?;
        within("blade.cutoff_loaded_hz", b.cutoff_loaded_hz, 100.0, 20_000.0)?;
        if b.cutoff_loaded_hz < b.cutoff_idle_hz {
            return Err(RotorAudioError::bad(
                "blade.cutoff_loaded_hz",
                "must be >= blade.cutoff_idle_hz",
            ));
        }

        // Motor whine config.
        let m = &self.motor;
        if m.pole_count < 2 || m.pole_count > 64 || !m.pole_count.is_multiple_of(2) {
            return Err(RotorAudioError::bad(
                "motor.pole_count",
                "must be an even integer in 2..=64",
            ));
        }
        within("motor.ref_rpm", m.ref_rpm, 100.0, 100_000.0)?;
        within("motor.gain_db", m.gain_db, -100.0, 12.0)?;
        let mut has_order = false;
        for (i, &order) in m.harmonic_orders.iter().enumerate() {
            if order > MAX_MOTOR_HARMONIC_ORDER {
                return Err(RotorAudioError::bad(
                    format!("motor.harmonic_orders[{i}]"),
                    format!("must be 0 or in 1..={MAX_MOTOR_HARMONIC_ORDER}"),
                ));
            }
            if order > 0 {
                has_order = true;
            }
        }
        if !has_order {
            return Err(RotorAudioError::bad(
                "motor.harmonic_orders",
                "needs at least one non-zero harmonic order",
            ));
        }
        within("motor.idle_load_share", m.idle_load_share, 0.0, 1.0)?;
        within("motor.rolloff_idle", m.rolloff_idle, 0.2, 6.0)?;
        within("motor.rolloff_loaded", m.rolloff_loaded, 0.1, 6.0)?;
        if m.rolloff_loaded > m.rolloff_idle {
            return Err(RotorAudioError::bad(
                "motor.rolloff_loaded",
                "must be <= motor.rolloff_idle",
            ));
        }

        // Jet-boost config.
        let j = &self.jet_boost;
        within("jet_boost.gain_db", j.gain_db, -100.0, 12.0)?;
        within("jet_boost.gain_exponent", j.gain_exponent, 0.2, 4.0)?;
        within("jet_boost.rumble_min_hz", j.rumble_min_hz, 20.0, 16_000.0)?;
        within(
            "jet_boost.rumble_max_hz",
            j.rumble_max_hz,
            j.rumble_min_hz,
            18_000.0,
        )?;
        within("jet_boost.rumble_q", j.rumble_q, 0.25, 12.0)?;
        within("jet_boost.hiss_min_hz", j.hiss_min_hz, 20.0, 16_000.0)?;
        within("jet_boost.hiss_max_hz", j.hiss_max_hz, j.hiss_min_hz, 18_000.0)?;
        within("jet_boost.hiss_q", j.hiss_q, 0.25, 12.0)?;
        within("jet_boost.hiss_share", j.hiss_share, 0.0, 1.0)?;
        within("jet_boost.turbine_gain_db", j.turbine_gain_db, -100.0, 12.0)?;
        within("jet_boost.turbine_min_hz", j.turbine_min_hz, 20.0, 18_000.0)?;
        within(
            "jet_boost.turbine_max_hz",
            j.turbine_max_hz,
            j.turbine_min_hz,
            18_000.0,
        )?;

        // Air-wake config.
        let w = &self.air_wake;
        within("air_wake.gain_db", w.gain_db, -100.0, 12.0)?;
        within("air_wake.min_speed_mps", w.min_speed_mps, 0.0, 500.0)?;
        if !(w.ref_speed_mps.is_finite() && w.ref_speed_mps > w.min_speed_mps && w.ref_speed_mps <= 1_000.0) {
            return Err(RotorAudioError::bad(
                "air_wake.ref_speed_mps",
                "must be finite, > min_speed_mps, and <= 1000",
            ));
        }
        within(
            "air_wake.max_speed_mps",
            w.max_speed_mps,
            w.ref_speed_mps,
            2_000.0,
        )?;
        within("air_wake.speed_exponent", w.speed_exponent, 0.2, 4.0)?;
        within("air_wake.band_min_hz", w.band_min_hz, 20.0, 16_000.0)?;
        within("air_wake.band_max_hz", w.band_max_hz, w.band_min_hz, 18_000.0)?;
        within("air_wake.band_q", w.band_q, 0.25, 12.0)?;

        // Smoothing config.
        let s = &self.smoothing;
        within("smoothing.rpm_secs", s.rpm_secs, 0.0, 5.0)?;
        within("smoothing.load_secs", s.load_secs, 0.0, 5.0)?;
        within("smoothing.boost_secs", s.boost_secs, 0.0, 5.0)?;
        within("smoothing.airspeed_secs", s.airspeed_secs, 0.0, 5.0)?;
        within("smoothing.synth_slew_secs", s.synth_slew_secs, 0.001, 0.5)?;
        Ok(())
    }
}

/// Error returned when a [`RotorAudioConfig`] is invalid.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[error("rotor audio field `{field}`: {message}")]
pub struct RotorAudioError {
    /// Key path of the invalid field.
    pub field: String,
    /// Why it was rejected.
    pub message: String,
}

impl RotorAudioError {
    pub(crate) fn bad(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }

    /// Stable machine-readable error code for the agent protocol.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        "rotor_audio_bad_config"
    }
}

/// Synthesized parameters for one rotor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PerRotorSynthParams {
    /// Smoothed shaft speed, RPM.
    pub rpm: f32,
    /// Smoothed normalized load (`0..=1`).
    pub load: f32,
    /// Shaft rotation frequency (`rpm / 60`), Hz.
    pub shaft_hz: f32,
    /// Blade-pass fundamental frequency (`(rpm / 60) * blades`), Hz.
    pub blade_pass_hz: f32,
    /// Electrical commutation fundamental frequency (`(rpm / 60) * (pole_count / 2)`), Hz.
    pub electrical_hz: f32,
    /// Linear amplitude of the blade-pass harmonic stack.
    pub blade_amplitude: f32,
    /// Normalized blade brightness (`0..=1`), rising with load.
    pub blade_brightness: f32,
    /// Spectral roll-off exponent `sigma` (`h^-sigma`), decreasing as load rises.
    pub blade_rolloff_exponent: f32,
    /// Brightness low-pass cutoff, Hz.
    pub blade_cutoff_hz: f32,
    /// Linear amplitude of the electric motor whine.
    pub motor_amplitude: f32,
    /// Normalized motor whine brightness (`0..=1`), rising with load.
    pub motor_brightness: f32,
}

/// Synthesized parameters for the jet-boost layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JetBoostSynthParams {
    /// Smoothed normalized jet boost (`0..=1`).
    pub boost: f32,
    /// Broadband jet noise linear amplitude.
    pub amplitude: f32,
    /// Low-mid rumble bandpass center, Hz.
    pub rumble_hz: f32,
    /// High-frequency exhaust hiss bandpass center, Hz.
    pub hiss_hz: f32,
    /// Turbine spool tone frequency, Hz.
    pub turbine_hz: f32,
    /// Turbine spool tone linear amplitude.
    pub turbine_amplitude: f32,
}

/// Synthesized parameters for the air-wake broadband noise layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AirWakeSynthParams {
    /// Smoothed airspeed, m/s.
    pub airspeed_mps: f32,
    /// Broadband wake linear amplitude.
    pub amplitude: f32,
    /// Bandpass center frequency, Hz.
    pub band_center_hz: f32,
    /// Bandpass filter `Q`.
    pub band_q: f32,
}

/// Full synthesized parameter readout of a multirotor audio model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RotorSynthParams {
    /// Active rotor count (`0..=MAX_ROTORS`).
    pub active_rotors: usize,
    /// Per-rotor synthesized parameters.
    pub rotors: [PerRotorSynthParams; MAX_ROTORS],
    /// Jet-boost synthesized parameters.
    pub jet_boost: JetBoostSynthParams,
    /// Air-wake synthesized parameters.
    pub air_wake: AirWakeSynthParams,
    /// Difference between highest and lowest active rotor RPM.
    pub rpm_spread: f32,
    /// Smallest non-zero pairwise blade-pass beat frequency among active rotors, Hz.
    pub beat_hz_min: f32,
    /// Largest pairwise blade-pass beat frequency among active rotors, Hz.
    pub beat_hz_max: f32,
    /// Estimated total RMS level before spatialization, dB.
    pub total_level_db: f32,
}

/// Per-voice CPU cost telemetry recorded by the real-time synthesizer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RotorVoiceCpuStats {
    /// Number of audio blocks rendered by this voice.
    pub blocks_rendered: u64,
    /// Total audio frames (samples per channel) rendered by this voice.
    pub frames_rendered: u64,
    /// Sample rate at which the voice renders, Hz.
    pub sample_rate: u32,
    /// Average CPU nanoseconds spent per rendered audio sample.
    pub avg_ns_per_sample: f32,
    /// Average CPU microseconds per 16.67 ms (60 Hz) frame of audio.
    pub avg_us_per_frame_16ms: f32,
    /// Most recent block's CPU microseconds normalized to a 16.67 ms (60 Hz) frame.
    pub last_us_per_frame_16ms: f32,
    /// Peak observed block CPU microseconds normalized to a 16.67 ms (60 Hz) frame.
    pub peak_us_per_frame_16ms: f32,
    /// Average CPU load as a percentage of one core (`100 * render_time / audio_time`).
    pub cpu_load_percent: f32,
}

/// Pure, allocation-free, fixed-step multirotor sound parameter model.
#[derive(Clone, Debug)]
pub struct RotorAudioModel {
    config: RotorAudioConfig,
    /// Smoothed per-rotor RPM.
    rpm: [f32; MAX_ROTORS],
    /// Smoothed per-rotor normalized load.
    load: [f32; MAX_ROTORS],
    /// Smoothed jet boost (0..1).
    jet_boost: f32,
    /// Smoothed airspeed (m/s).
    airspeed_mps: f32,
    /// Cached smoother coefficients for `last_dt`.
    last_dt: f32,
    c_rpm: f32,
    c_load: f32,
    c_boost: f32,
    c_airspeed: f32,
    /// Latest synthesized parameter snapshot.
    params: RotorSynthParams,
    /// Number of fixed steps executed.
    steps: u64,
}

fn finite_clamp(v: f32, lo: f32, hi: f32) -> f32 {
    if v.is_finite() { v.clamp(lo, hi) } else { lo }
}

impl RotorAudioModel {
    /// Validates `config` and constructs a silent model ready to step.
    ///
    /// # Errors
    /// [`RotorAudioError`] when `config` fails validation.
    pub fn new(config: RotorAudioConfig) -> Result<Self, RotorAudioError> {
        config.validate()?;
        Ok(Self {
            config,
            rpm: [0.0; MAX_ROTORS],
            load: [0.0; MAX_ROTORS],
            jet_boost: 0.0,
            airspeed_mps: 0.0,
            last_dt: -1.0,
            c_rpm: 1.0,
            c_load: 1.0,
            c_boost: 1.0,
            c_airspeed: 1.0,
            params: RotorSynthParams::default(),
            steps: 0,
        })
    }

    fn update_coefficients(&mut self, dt: f32) {
        if (dt - self.last_dt).abs() <= 1e-9 {
            return;
        }
        self.last_dt = dt;
        let s = &self.config.smoothing;
        self.c_rpm = one_pole_coefficient(dt, s.rpm_secs);
        self.c_load = one_pole_coefficient(dt, s.load_secs);
        self.c_boost = one_pole_coefficient(dt, s.boost_secs);
        self.c_airspeed = one_pole_coefficient(dt, s.airspeed_secs);
    }

    /// Advances the model by `dt` seconds toward `inputs`. Allocation-free.
    ///
    /// On the very first step (`steps() == 0`), smoothers snap directly to `inputs` so initial
    /// spawn state has no sluggish ramp from zero unless RPM genuinely starts at zero.
    pub fn step(&mut self, inputs: &RotorAudioInputs, dt: f32) {
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 0.0 };
        let snap = self.steps == 0;
        self.advance(inputs, dt, snap);
    }

    /// Snaps all smoothers directly to `inputs` (for offline probes and steady-state tests).
    pub fn settle(&mut self, inputs: &RotorAudioInputs) {
        self.advance(inputs, 0.0, true);
    }

    fn advance(&mut self, inputs: &RotorAudioInputs, dt: f32, snap: bool) {
        if !snap {
            self.update_coefficients(dt);
        }
        let active = inputs.rotor_count.min(self.config.rotor_count).min(MAX_ROTORS);
        let c_rpm = if snap { 1.0 } else { self.c_rpm };
        let c_load = if snap { 1.0 } else { self.c_load };
        let c_boost = if snap { 1.0 } else { self.c_boost };
        let c_air = if snap { 1.0 } else { self.c_airspeed };

        for i in 0..MAX_ROTORS {
            let (target_rpm, target_load) = if i < active {
                (
                    finite_clamp(inputs.rotors[i].rpm, 0.0, 100_000.0),
                    finite_clamp(inputs.rotors[i].load, 0.0, 1.0),
                )
            } else {
                (0.0, 0.0)
            };
            self.rpm[i] += c_rpm * (target_rpm - self.rpm[i]);
            self.load[i] += c_load * (target_load - self.load[i]);
        }

        let target_boost = finite_clamp(inputs.jet_boost, 0.0, 1.0);
        let target_air = finite_clamp(inputs.airspeed_mps, 0.0, 2_000.0);
        self.jet_boost += c_boost * (target_boost - self.jet_boost);
        self.airspeed_mps += c_air * (target_air - self.airspeed_mps);

        self.steps += 1;
        self.evaluate(active);
    }

    fn evaluate(&mut self, active: usize) {
        let cfg = &self.config;
        let blade = &cfg.blade;
        let motor = &cfg.motor;
        let blade_base_gain = db_to_gain(blade.gain_db);
        let motor_base_gain = db_to_gain(motor.gain_db);
        let blades_f = f32::from(blade.blades);
        let pole_pairs = f32::from(motor.pole_count) * 0.5;
        let cutoff_ratio = blade.cutoff_loaded_hz / blade.cutoff_idle_hz;

        let mut out = RotorSynthParams {
            active_rotors: active,
            ..RotorSynthParams::default()
        };

        let mut min_rpm = f32::INFINITY;
        let mut max_rpm = 0.0f32;
        let mut rotor_power = 0.0f32;

        // Evaluate all configured rotor slots (inactive ones fade smoothly toward 0).
        let eval_count = cfg.rotor_count.min(MAX_ROTORS);
        for i in 0..eval_count {
            let rpm = self.rpm[i].max(0.0);
            let load = self.load[i].clamp(0.0, 1.0);
            let shaft_hz = rpm / 60.0;
            let blade_pass_hz = shaft_hz * blades_f;
            let electrical_hz = shaft_hz * pole_pairs;

            let blade_brightness = load.powf(blade.load_exponent);
            let blade_rolloff_exponent =
                blade.rolloff_idle + (blade.rolloff_loaded - blade.rolloff_idle) * blade_brightness;
            let blade_cutoff_hz = blade.cutoff_idle_hz * cutoff_ratio.powf(blade_brightness);

            let (blade_amplitude, motor_amplitude) = if rpm <= 1.0 {
                (0.0, 0.0)
            } else {
                // Smooth linear onset across 1..60 RPM so idle spin-up has no click.
                let onset = ((rpm - 1.0) / 59.0).clamp(0.0, 1.0);
                let rpm_norm = (rpm / blade.ref_rpm).clamp(0.0, 3.0);
                let blade_load_gain =
                    blade.idle_load_share + (1.0 - blade.idle_load_share) * blade_brightness;
                let b_amp =
                    (blade_base_gain * onset * rpm_norm.powf(blade.rpm_exponent) * blade_load_gain).min(2.0);

                let m_rpm_norm = (rpm / motor.ref_rpm).clamp(0.0, 3.0);
                let motor_load_gain = motor.idle_load_share + (1.0 - motor.idle_load_share) * load;
                let m_amp = (motor_base_gain * onset * m_rpm_norm * motor_load_gain).min(1.5);
                (b_amp, m_amp)
            };

            out.rotors[i] = PerRotorSynthParams {
                rpm,
                load,
                shaft_hz,
                blade_pass_hz,
                electrical_hz,
                blade_amplitude,
                blade_brightness,
                blade_rolloff_exponent,
                blade_cutoff_hz,
                motor_amplitude,
                motor_brightness: load,
            };

            if i < active {
                min_rpm = min_rpm.min(rpm);
                max_rpm = max_rpm.max(rpm);
                let norm = 1.0 / active.max(1) as f32;
                let r_amp = (blade_amplitude + motor_amplitude) * norm;
                rotor_power += r_amp * r_amp;
            }
        }

        if active > 0 && min_rpm.is_finite() {
            out.rpm_spread = (max_rpm - min_rpm).max(0.0);
        }

        // Pairwise blade-pass beat frequency range across active rotors.
        let mut beat_min = f32::INFINITY;
        let mut beat_max = 0.0f32;
        for i in 0..active {
            let fi = out.rotors[i].blade_pass_hz;
            for j in (i + 1)..active {
                let diff = (fi - out.rotors[j].blade_pass_hz).abs();
                if diff > 1e-4 {
                    beat_min = beat_min.min(diff);
                    beat_max = beat_max.max(diff);
                }
            }
        }
        if beat_min.is_finite() {
            out.beat_hz_min = beat_min;
            out.beat_hz_max = beat_max;
        }

        // Jet-boost layer.
        let j = &cfg.jet_boost;
        let boost = self.jet_boost.clamp(0.0, 1.0);
        let rumble_hz = j.rumble_min_hz * (j.rumble_max_hz / j.rumble_min_hz).powf(boost);
        let hiss_hz = j.hiss_min_hz * (j.hiss_max_hz / j.hiss_min_hz).powf(boost);
        let turbine_hz = j.turbine_min_hz + (j.turbine_max_hz - j.turbine_min_hz) * boost;
        let (jet_amp, turbine_amp) = if boost <= 1e-5 {
            (0.0, 0.0)
        } else {
            let shaped = boost.powf(j.gain_exponent);
            let broadband = db_to_gain(j.gain_db) * shaped;
            let turbine = if j.turbine_gain_db <= -90.0 {
                0.0
            } else {
                db_to_gain(j.turbine_gain_db) * shaped
            };
            (broadband, turbine)
        };
        out.jet_boost = JetBoostSynthParams {
            boost,
            amplitude: jet_amp,
            rumble_hz,
            hiss_hz,
            turbine_hz,
            turbine_amplitude: turbine_amp,
        };

        // Air-wake broadband noise layer.
        let w = &cfg.air_wake;
        let speed = self.airspeed_mps.max(0.0);
        let (wake_amp, band_center_hz) = if speed <= w.min_speed_mps {
            (0.0, w.band_min_hz)
        } else {
            let capped = speed.min(w.max_speed_mps);
            let u_level = ((capped - w.min_speed_mps) / (w.ref_speed_mps - w.min_speed_mps)).max(0.0);
            let amp = db_to_gain(w.gain_db) * u_level.powf(w.speed_exponent);
            let u_band = ((capped - w.min_speed_mps) / (w.max_speed_mps - w.min_speed_mps)).clamp(0.0, 1.0);
            let hz = w.band_min_hz + (w.band_max_hz - w.band_min_hz) * u_band;
            (amp, hz)
        };
        out.air_wake = AirWakeSynthParams {
            airspeed_mps: speed,
            amplitude: wake_amp,
            band_center_hz,
            band_q: w.band_q,
        };

        let master = db_to_gain(cfg.master_gain_db);
        let total_rms = master
            * (rotor_power + jet_amp * jet_amp + turbine_amp * turbine_amp + wake_amp * wake_amp).sqrt();
        out.total_level_db = if total_rms <= 1e-6 {
            MUTE_DB
        } else {
            gain_to_db(total_rms)
        };

        self.params = out;
    }

    /// Configuration of this model.
    #[must_use]
    pub fn config(&self) -> &RotorAudioConfig {
        &self.config
    }

    /// Current synthesized parameters.
    #[must_use]
    pub fn params(&self) -> &RotorSynthParams {
        &self.params
    }

    /// Number of steps executed since creation.
    #[must_use]
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Deterministic FNV-1a digest of the current synthesized parameters.
    #[must_use]
    pub fn parameter_digest(&self) -> u64 {
        let mut h = 0xCBF2_9CE4_8422_2325_u64;
        for byte in (self.params.active_rotors as u64).to_le_bytes() {
            h = (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3);
        }
        let mut feed_f32 = |v: f32| {
            // Canonicalize -0.0 to +0.0 before hashing.
            let bits = if v == 0.0 { 0.0f32.to_bits() } else { v.to_bits() };
            for byte in bits.to_le_bytes() {
                h = (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3);
            }
        };
        for r in &self.params.rotors[..self.params.active_rotors.min(MAX_ROTORS)] {
            feed_f32(r.rpm);
            feed_f32(r.load);
            feed_f32(r.blade_pass_hz);
            feed_f32(r.electrical_hz);
            feed_f32(r.blade_amplitude);
            feed_f32(r.blade_brightness);
            feed_f32(r.blade_cutoff_hz);
            feed_f32(r.motor_amplitude);
        }
        feed_f32(self.params.jet_boost.boost);
        feed_f32(self.params.jet_boost.amplitude);
        feed_f32(self.params.jet_boost.rumble_hz);
        feed_f32(self.params.jet_boost.hiss_hz);
        feed_f32(self.params.air_wake.airspeed_mps);
        feed_f32(self.params.air_wake.amplitude);
        feed_f32(self.params.air_wake.band_center_hz);
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation_rejects_bad_blade_pole_and_range_values() {
        assert!(RotorAudioConfig::quadcopter().validate().is_ok());
        assert!(RotorAudioConfig::hexacopter().validate().is_ok());
        assert!(RotorAudioConfig::boosted_drone().validate().is_ok());

        let mut bad = RotorAudioConfig::quadcopter();
        bad.rotor_count = 0;
        assert_eq!(bad.validate().expect_err("0 rotors").field, "rotor_count");

        let mut bad = RotorAudioConfig::quadcopter();
        bad.blade.blades = 0;
        assert_eq!(bad.validate().expect_err("0 blades").field, "blade.blades");

        let mut bad = RotorAudioConfig::quadcopter();
        bad.motor.pole_count = 13;
        assert_eq!(bad.validate().expect_err("odd poles").field, "motor.pole_count");

        let mut bad = RotorAudioConfig::quadcopter();
        bad.blade.rolloff_loaded = 3.0;
        assert_eq!(
            bad.validate().expect_err("inverted rolloff").field,
            "blade.rolloff_loaded"
        );

        let mut bad = RotorAudioConfig::quadcopter();
        bad.air_wake.ref_speed_mps = bad.air_wake.min_speed_mps;
        assert_eq!(
            bad.validate().expect_err("bad ref speed").field,
            "air_wake.ref_speed_mps"
        );
    }

    #[test]
    fn parameter_digest_is_deterministic_and_sensitive_to_inputs() {
        let cfg = RotorAudioConfig::quadcopter();
        let a_in = RotorAudioInputs::quad([6_000.0, 6_060.0, 5_970.0, 6_030.0], [0.6; 4], 0.2, 25.0);
        let b_in = RotorAudioInputs::quad([6_000.0, 6_090.0, 5_970.0, 6_030.0], [0.6; 4], 0.2, 25.0);
        let mut m1 = RotorAudioModel::new(cfg.clone()).expect("valid");
        let mut m2 = RotorAudioModel::new(cfg.clone()).expect("valid");
        let mut m3 = RotorAudioModel::new(cfg).expect("valid");
        m1.settle(&a_in);
        m2.settle(&a_in);
        m3.settle(&b_in);
        assert_eq!(m1.parameter_digest(), m2.parameter_digest());
        assert_ne!(m1.parameter_digest(), m3.parameter_digest());
    }

    #[test]
    fn non_finite_inputs_are_sanitized_to_finite_parameters() {
        let mut model = RotorAudioModel::new(RotorAudioConfig::quadcopter()).expect("valid");
        let nasty = RotorAudioInputs::quad(
            [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -100.0],
            [f32::NAN, 5.0, -2.0, f32::INFINITY],
            f32::NAN,
            f32::INFINITY,
        );
        model.settle(&nasty);
        let p = model.params();
        assert!(p.total_level_db.is_finite());
        assert!(p.jet_boost.amplitude.is_finite());
        assert!(p.air_wake.amplitude.is_finite());
        for r in &p.rotors[..4] {
            assert!(r.blade_pass_hz.is_finite() && r.blade_amplitude.is_finite());
            assert!(r.electrical_hz.is_finite() && r.motor_amplitude.is_finite());
        }
    }
}
