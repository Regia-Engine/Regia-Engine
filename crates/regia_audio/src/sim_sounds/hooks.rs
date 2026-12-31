// SPDX-License-Identifier: MPL-2.0
//! Data-driven cue configurations and pure acoustic mappings for simulation event sound hooks
//! (ADR-15931): air wakes past fast bodies, creature startle responses, shock-shake arrivals,
//! and plant limb-bend creaks.

use std::collections::BTreeMap;

use regia_core::math::{det_ln_f64, det_powf_f64};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use super::{SimSoundError, check_finite_range, check_pitch_range};

/// Current format version of [`SimEventAudioBank`] RON documents.
pub const SIM_EVENT_BANK_VERSION: u32 = 1;

const LN_2: f64 = std::f64::consts::LN_2;

/// Evaluated playback parameters for one simulation event cue.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimCueParams {
    /// Volume offset (cues) or level (plain sounds), dB.
    pub volume_db: f32,
    /// Pitch ratio.
    pub pitch: f32,
}

/// Which wave of a shock-shake arrival sounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShockSoundKind {
    /// Standard camera blast shock (`PendingShock`).
    Blast,
    /// Ground-borne seismic wave (`WaveKind::Seismic`).
    Seismic,
    /// Airborne blast pressure wave (`WaveKind::Airblast`).
    Airblast,
}

impl ShockSoundKind {
    /// Lowercase wire name (`blast`, `seismic`, `airblast`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blast => "blast",
            Self::Seismic => "seismic",
            Self::Airblast => "airblast",
        }
    }
}

/// Data-driven cue config for air wakes past fast moving bodies.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AirWakeSoundConfig {
    /// Enables the air-wake sound hook.
    pub enabled: bool,
    /// Cue or sound name played when a fast wake passes.
    pub cue: String,
    /// Audio bus name.
    pub bus: String,
    /// Minimum body speed to sound, m/s.
    pub min_speed_m_s: f32,
    /// Minimum wake gust at the listener/probe to sound, m/s.
    pub min_gust_m_s: f32,
    /// Gust speed corresponding to 0 dB reference level, m/s.
    pub reference_gust_m_s: f32,
    /// Body speed corresponding to nominal pitch `1.0`, m/s.
    pub reference_speed_m_s: f32,
    /// Level scaling per doubling of gust speed, dB.
    pub db_per_doubling: f32,
    /// Minimum played level, dB.
    pub min_db: f32,
    /// Maximum played level, dB.
    pub max_db: f32,
    /// Pitch range `[min, max]` scaled by body speed.
    pub pitch_range: (f32, f32),
    /// Window after wake-front arrival during which a pass triggers, seconds.
    pub front_window_s: f32,
    /// Minimum fixed steps between wake cues for the same moving body.
    pub cooldown_steps: u64,
    /// Maximum wake cues played on one fixed step.
    pub max_per_step: u32,
    /// Full-volume inner spatial distance, metres.
    pub min_distance_m: f32,
    /// Maximum audible spatial distance, metres.
    pub max_distance_m: f32,
}

impl Default for AirWakeSoundConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cue: "air_wake_whoosh".into(),
            bus: "World".into(),
            min_speed_m_s: 12.0,
            min_gust_m_s: 1.5,
            reference_gust_m_s: 15.0,
            reference_speed_m_s: 50.0,
            db_per_doubling: 6.0,
            min_db: -30.0,
            max_db: 0.0,
            pitch_range: (0.7, 1.8),
            front_window_s: 0.25,
            cooldown_steps: 30,
            max_per_step: 4,
            min_distance_m: 3.0,
            max_distance_m: 250.0,
        }
    }
}

impl AirWakeSoundConfig {
    /// Validates every field range.
    ///
    /// # Errors
    /// Returns [`SimSoundError`] for invalid or non-finite values.
    pub fn validate(&self) -> Result<(), SimSoundError> {
        if self.bus.trim().is_empty() {
            return Err(SimSoundError::EmptyName("air_wake.bus"));
        }
        check_finite_range(self.min_speed_m_s, 0.0, 5_000.0, "air_wake.min_speed_m_s")?;
        check_finite_range(self.min_gust_m_s, 0.0, 500.0, "air_wake.min_gust_m_s")?;
        check_finite_range(self.reference_gust_m_s, 0.1, 500.0, "air_wake.reference_gust_m_s")?;
        check_finite_range(
            self.reference_speed_m_s,
            0.5,
            5_000.0,
            "air_wake.reference_speed_m_s",
        )?;
        check_finite_range(self.db_per_doubling, 0.0, 24.0, "air_wake.db_per_doubling")?;
        check_finite_range(self.min_db, -100.0, 12.0, "air_wake.min_db")?;
        check_finite_range(self.max_db, self.min_db, 18.0, "air_wake.max_db")?;
        check_pitch_range(self.pitch_range, "air_wake.pitch_range")?;
        check_finite_range(self.front_window_s, 1.0e-3, 10.0, "air_wake.front_window_s")?;
        check_finite_range(self.min_distance_m, 0.01, 10_000.0, "air_wake.min_distance_m")?;
        check_finite_range(
            self.max_distance_m,
            self.min_distance_m,
            100_000.0,
            "air_wake.max_distance_m",
        )?;
        Ok(())
    }

    /// Evaluates level and pitch for a passing body with `speed_m_s` and local `gust_m_s`.
    /// Returns `None` when disabled or below threshold.
    #[must_use]
    pub fn evaluate(&self, speed_m_s: f32, gust_m_s: f32) -> Option<SimCueParams> {
        if !self.enabled || !speed_m_s.is_finite() || !gust_m_s.is_finite() {
            return None;
        }
        if speed_m_s < self.min_speed_m_s || gust_m_s < self.min_gust_m_s {
            return None;
        }
        let ref_gust = f64::from(self.reference_gust_m_s.max(0.1));
        let doublings = det_ln_f64((f64::from(gust_m_s) / ref_gust).max(1.0e-6)) / LN_2;
        let volume_db = (f64::from(self.db_per_doubling) * doublings)
            .clamp(f64::from(self.min_db), f64::from(self.max_db)) as f32;

        let ref_speed = f64::from(self.reference_speed_m_s.max(0.5));
        let pitch_raw = det_powf_f64((f64::from(speed_m_s) / ref_speed).max(1.0e-6), 0.35);
        let pitch = pitch_raw.clamp(f64::from(self.pitch_range.0), f64::from(self.pitch_range.1)) as f32;

        Some(SimCueParams { volume_db, pitch })
    }
}

/// Data-driven cue config for startled ambient creatures.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StartleSoundConfig {
    /// Enables startle cue playback.
    pub enabled: bool,
    /// Fallback cue name when neither the creature nor `per_kind_cues` specifies one.
    pub default_cue: String,
    /// Per-creature-kind cue map (for example `"bird" -> "bird_startle"`).
    pub per_kind_cues: BTreeMap<String, String>,
    /// Audio bus name.
    pub bus: String,
    /// Base level offset, dB.
    pub volume_db: f32,
    /// Deterministic pitch variation range `[min, max]`.
    pub pitch_range: (f32, f32),
    /// Full-volume inner spatial distance, metres.
    pub min_distance_m: f32,
    /// Maximum audible spatial distance, metres.
    pub max_distance_m: f32,
    /// Default fixed-step cooldown after a creature startles.
    pub cooldown_steps: u64,
}

impl Default for StartleSoundConfig {
    fn default() -> Self {
        let mut per_kind_cues = BTreeMap::new();
        per_kind_cues.insert("bird".into(), "bird_startle".into());
        Self {
            enabled: true,
            default_cue: "creature_startle".into(),
            per_kind_cues,
            bus: "World".into(),
            volume_db: 0.0,
            pitch_range: (0.92, 1.08),
            min_distance_m: 3.0,
            max_distance_m: 160.0,
            cooldown_steps: 60,
        }
    }
}

impl StartleSoundConfig {
    /// Validates every field range.
    ///
    /// # Errors
    /// Returns [`SimSoundError`] for invalid or non-finite values.
    pub fn validate(&self) -> Result<(), SimSoundError> {
        if self.bus.trim().is_empty() {
            return Err(SimSoundError::EmptyName("startle.bus"));
        }
        check_finite_range(self.volume_db, -100.0, 12.0, "startle.volume_db")?;
        check_pitch_range(self.pitch_range, "startle.pitch_range")?;
        check_finite_range(self.min_distance_m, 0.01, 10_000.0, "startle.min_distance_m")?;
        check_finite_range(
            self.max_distance_m,
            self.min_distance_m,
            100_000.0,
            "startle.max_distance_m",
        )?;
        Ok(())
    }

    /// Resolves the cue name for a creature: creature-specific override, then `per_kind_cues`,
    /// then `default_cue`.
    #[must_use]
    pub fn cue_for<'a>(&'a self, kind: &str, override_cue: &'a str) -> &'a str {
        if !override_cue.is_empty() {
            return override_cue;
        }
        if let Some(cue) = self.per_kind_cues.get(kind)
            && !cue.is_empty()
        {
            return cue.as_str();
        }
        self.default_cue.as_str()
    }

    /// Deterministically picks a pitch inside `pitch_range` from `seed`.
    #[must_use]
    pub fn pitch_for_seed(&self, seed: u64) -> f32 {
        let lo = self.pitch_range.0.max(0.05);
        let hi = self.pitch_range.1.max(lo);
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let h = z ^ (z >> 31);
        let u = ((h >> 40) as f32) / ((1u64 << 24) as f32);
        lo + (hi - lo) * u
    }
}

/// Data-driven cue config for shock-shake arrivals.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShockSoundConfig {
    /// Enables shock-arrival cue playback.
    pub enabled: bool,
    /// Cue name for blast camera shocks (`ShockSoundKind::Blast`).
    pub blast_cue: String,
    /// Cue name for ground seismic arrivals (`ShockSoundKind::Seismic`).
    pub seismic_cue: String,
    /// Cue name for airborne blast waves (`ShockSoundKind::Airblast`).
    pub airblast_cue: String,
    /// Audio bus name.
    pub bus: String,
    /// Shake amplitude (metres) corresponding to 0 dB reference level.
    pub reference_amplitude: f32,
    /// Level scaling per doubling of shock amplitude, dB.
    pub db_per_doubling: f32,
    /// Minimum played level, dB.
    pub min_db: f32,
    /// Maximum played level, dB.
    pub max_db: f32,
    /// Pitch range `[min, max]` (farther/heavier arrivals shift lower).
    pub pitch_range: (f32, f32),
    /// Reference distance for pitch darkening, metres.
    pub reference_distance_m: f32,
    /// When true and a blast position is present, plays spatially; otherwise plays 2D camera rumble.
    pub spatialize: bool,
    /// Inner spatial radius when `spatialize` is true, metres.
    pub min_distance_m: f32,
    /// Outer spatial radius when `spatialize` is true, metres.
    pub max_distance_m: f32,
}

impl Default for ShockSoundConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            blast_cue: "shock_blast".into(),
            seismic_cue: "shock_seismic".into(),
            airblast_cue: "shock_airblast".into(),
            bus: "World".into(),
            reference_amplitude: 0.2,
            db_per_doubling: 6.0,
            min_db: -30.0,
            max_db: 0.0,
            pitch_range: (0.72, 1.15),
            reference_distance_m: 1_000.0,
            spatialize: false,
            min_distance_m: 20.0,
            max_distance_m: 8_000.0,
        }
    }
}

impl ShockSoundConfig {
    /// Validates every field range.
    ///
    /// # Errors
    /// Returns [`SimSoundError`] for invalid or non-finite values.
    pub fn validate(&self) -> Result<(), SimSoundError> {
        if self.bus.trim().is_empty() {
            return Err(SimSoundError::EmptyName("shock_shake.bus"));
        }
        check_finite_range(
            self.reference_amplitude,
            1.0e-5,
            100.0,
            "shock_shake.reference_amplitude",
        )?;
        check_finite_range(self.db_per_doubling, 0.0, 24.0, "shock_shake.db_per_doubling")?;
        check_finite_range(self.min_db, -100.0, 12.0, "shock_shake.min_db")?;
        check_finite_range(self.max_db, self.min_db, 18.0, "shock_shake.max_db")?;
        check_pitch_range(self.pitch_range, "shock_shake.pitch_range")?;
        check_finite_range(
            self.reference_distance_m,
            1.0,
            100_000.0,
            "shock_shake.reference_distance_m",
        )?;
        check_finite_range(self.min_distance_m, 0.01, 10_000.0, "shock_shake.min_distance_m")?;
        check_finite_range(
            self.max_distance_m,
            self.min_distance_m,
            100_000.0,
            "shock_shake.max_distance_m",
        )?;
        Ok(())
    }

    /// Cue name for a shock wave kind (falls back to `blast_cue` when a specific cue is empty).
    #[must_use]
    pub fn cue_for(&self, kind: ShockSoundKind) -> &str {
        let primary = match kind {
            ShockSoundKind::Blast => self.blast_cue.as_str(),
            ShockSoundKind::Seismic => self.seismic_cue.as_str(),
            ShockSoundKind::Airblast => self.airblast_cue.as_str(),
        };
        if primary.is_empty() {
            self.blast_cue.as_str()
        } else {
            primary
        }
    }

    /// Evaluates level and pitch for a shock arrival of `amplitude` at `distance_m`.
    #[must_use]
    pub fn evaluate(&self, amplitude: f32, distance_m: f32) -> SimCueParams {
        let amp = if amplitude.is_finite() {
            amplitude.max(1.0e-5)
        } else {
            1.0e-5
        };
        let ref_amp = f64::from(self.reference_amplitude.max(1.0e-5));
        let doublings = det_ln_f64((f64::from(amp) / ref_amp).max(1.0e-6)) / LN_2;
        let volume_db = (f64::from(self.db_per_doubling) * doublings)
            .clamp(f64::from(self.min_db), f64::from(self.max_db)) as f32;

        // Farther arrivals sound lower-pitched (high-frequency atmospheric dispersion/absorption).
        let dist = if distance_m.is_finite() {
            f64::from(distance_m.max(1.0))
        } else {
            f64::from(self.reference_distance_m)
        };
        let ref_dist = f64::from(self.reference_distance_m.max(1.0));
        let pitch_raw = det_powf_f64(ref_dist / dist, 0.12);
        let pitch = pitch_raw.clamp(f64::from(self.pitch_range.0), f64::from(self.pitch_range.1)) as f32;
        SimCueParams { volume_db, pitch }
    }
}

/// Data-driven cue config for plant limb-bend creaks from foliage dynamics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LimbCreakConfig {
    /// Enables limb-bend creak detection and cue playback.
    pub enabled: bool,
    /// Cue or sound name played when a limb creaks.
    pub cue: String,
    /// Audio bus name.
    pub bus: String,
    /// Minimum limb bend angle magnitude required to trigger a creak, radians.
    pub bend_threshold_rad: f32,
    /// Minimum bend angular rate required so a static lean does not repeatedly creak, rad/s.
    pub min_bend_rate_rad_s: f32,
    /// Bend angle corresponding to 0 dB reference level, radians.
    pub reference_bend_rad: f32,
    /// Additional linear weighting from stress ratio (`σ / MOR`) into effective intensity.
    pub stress_weight: f32,
    /// Level scaling per doubling of effective bend intensity, dB.
    pub db_per_doubling: f32,
    /// Minimum played level, dB.
    pub min_db: f32,
    /// Maximum played level, dB.
    pub max_db: f32,
    /// Reference limb radius corresponding to pitch `1.0`, metres (thicker limbs pitch lower).
    pub reference_radius_m: f32,
    /// Allowed pitch ratio `[min, max]`.
    pub pitch_range: (f32, f32),
    /// Per-`(plant, bone)` fixed-step cooldown between creaks.
    pub cooldown_steps: u64,
    /// Maximum creak cues allowed to fire on one fixed step.
    pub max_creaks_per_step: u32,
    /// Full-volume inner spatial distance, metres.
    pub min_distance_m: f32,
    /// Maximum audible spatial distance, metres.
    pub max_distance_m: f32,
}

impl Default for LimbCreakConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cue: "limb_creak".into(),
            bus: "World".into(),
            bend_threshold_rad: 0.15,
            min_bend_rate_rad_s: 0.02,
            reference_bend_rad: 0.45,
            stress_weight: 0.5,
            db_per_doubling: 6.0,
            min_db: -30.0,
            max_db: 0.0,
            reference_radius_m: 0.08,
            pitch_range: (0.6, 1.6),
            cooldown_steps: 30,
            max_creaks_per_step: 4,
            min_distance_m: 2.0,
            max_distance_m: 80.0,
        }
    }
}

impl LimbCreakConfig {
    /// Validates every field range.
    ///
    /// # Errors
    /// Returns [`SimSoundError`] for invalid or non-finite values.
    pub fn validate(&self) -> Result<(), SimSoundError> {
        if self.bus.trim().is_empty() {
            return Err(SimSoundError::EmptyName("limb_creak.bus"));
        }
        check_finite_range(self.bend_threshold_rad, 0.0, 3.2, "limb_creak.bend_threshold_rad")?;
        check_finite_range(
            self.min_bend_rate_rad_s,
            0.0,
            100.0,
            "limb_creak.min_bend_rate_rad_s",
        )?;
        check_finite_range(
            self.reference_bend_rad,
            0.01,
            3.2,
            "limb_creak.reference_bend_rad",
        )?;
        check_finite_range(self.stress_weight, 0.0, 4.0, "limb_creak.stress_weight")?;
        check_finite_range(self.db_per_doubling, 0.0, 24.0, "limb_creak.db_per_doubling")?;
        check_finite_range(self.min_db, -100.0, 12.0, "limb_creak.min_db")?;
        check_finite_range(self.max_db, self.min_db, 18.0, "limb_creak.max_db")?;
        check_finite_range(
            self.reference_radius_m,
            0.002,
            2.0,
            "limb_creak.reference_radius_m",
        )?;
        check_pitch_range(self.pitch_range, "limb_creak.pitch_range")?;
        check_finite_range(self.min_distance_m, 0.01, 10_000.0, "limb_creak.min_distance_m")?;
        check_finite_range(
            self.max_distance_m,
            self.min_distance_m,
            100_000.0,
            "limb_creak.max_distance_m",
        )?;
        Ok(())
    }

    /// Evaluates level and pitch for one bending limb.
    /// Returns `None` when disabled or below `bend_threshold_rad` / `min_bend_rate_rad_s`.
    #[must_use]
    pub fn evaluate(
        &self,
        bend_rad: f32,
        bend_rate_rad_s: f32,
        stress_ratio: f32,
        radius_m: f32,
    ) -> Option<SimCueParams> {
        if !self.enabled || !bend_rad.is_finite() || !bend_rate_rad_s.is_finite() {
            return None;
        }
        let bend = bend_rad.abs();
        let rate = bend_rate_rad_s.abs();
        if bend < self.bend_threshold_rad || rate < self.min_bend_rate_rad_s {
            return None;
        }
        let stress = if stress_ratio.is_finite() {
            stress_ratio.max(0.0)
        } else {
            0.0
        };
        let ref_bend = f64::from(self.reference_bend_rad.max(0.01));
        let intensity =
            (f64::from(bend) / ref_bend) * (1.0 + f64::from(self.stress_weight.max(0.0)) * f64::from(stress));
        let doublings = det_ln_f64(intensity.max(1.0e-6)) / LN_2;
        let volume_db = (f64::from(self.db_per_doubling) * doublings)
            .clamp(f64::from(self.min_db), f64::from(self.max_db)) as f32;

        // Thicker limbs resonate lower in pitch (Euler-Bernoulli beam scaling).
        let r = if radius_m.is_finite() && radius_m > 1.0e-4 {
            f64::from(radius_m)
        } else {
            f64::from(self.reference_radius_m)
        };
        let pitch_raw = det_powf_f64(f64::from(self.reference_radius_m.max(0.002)) / r, 0.35);
        let pitch = pitch_raw.clamp(f64::from(self.pitch_range.0), f64::from(self.pitch_range.1)) as f32;
        Some(SimCueParams { volume_db, pitch })
    }
}

/// Resource holding the data-driven cue mappings and thresholds for all simulation event sound
/// hooks. Serializable as RON or JSON.
#[derive(Resource, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SimEventAudioBank {
    /// Document format version ([`SIM_EVENT_BANK_VERSION`]).
    pub format_version: u32,
    /// Master enable switch for all event sound hooks.
    pub enabled: bool,
    /// Air wake past fast bodies.
    pub air_wake: AirWakeSoundConfig,
    /// Ambient creature startle cues.
    pub startle: StartleSoundConfig,
    /// Shock-shake arrival cues.
    pub shock_shake: ShockSoundConfig,
    /// Plant limb-bend creak cues.
    pub limb_creak: LimbCreakConfig,
}

impl Default for SimEventAudioBank {
    fn default() -> Self {
        Self {
            format_version: SIM_EVENT_BANK_VERSION,
            enabled: true,
            air_wake: AirWakeSoundConfig::default(),
            startle: StartleSoundConfig::default(),
            shock_shake: ShockSoundConfig::default(),
            limb_creak: LimbCreakConfig::default(),
        }
    }
}

impl SimEventAudioBank {
    /// Parses and validates a RON bank document.
    ///
    /// # Errors
    /// Returns [`SimSoundError`] for syntax errors, unsupported versions, or invalid ranges.
    pub fn from_ron(text: &str) -> Result<Self, SimSoundError> {
        #[derive(Deserialize)]
        struct Peek {
            #[serde(default = "default_version")]
            format_version: u32,
        }
        fn default_version() -> u32 {
            SIM_EVENT_BANK_VERSION
        }
        let peek: Peek = ron::from_str(text).map_err(|e| SimSoundError::Parse(e.to_string()))?;
        if peek.format_version > SIM_EVENT_BANK_VERSION {
            return Err(SimSoundError::Version {
                found: peek.format_version,
                expected: SIM_EVENT_BANK_VERSION,
            });
        }
        let bank: Self = ron::from_str(text).map_err(|e| SimSoundError::Parse(e.to_string()))?;
        bank.validate()?;
        Ok(bank)
    }

    /// Serializes the bank to pretty RON text.
    ///
    /// # Errors
    /// Returns [`SimSoundError::Parse`] if serialization fails.
    pub fn to_ron(&self) -> Result<String, SimSoundError> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| SimSoundError::Parse(e.to_string()))
    }

    /// Validates all sub-configs and version fields.
    ///
    /// # Errors
    /// Returns [`SimSoundError`] on the first invalid field.
    pub fn validate(&self) -> Result<(), SimSoundError> {
        if self.format_version == 0 || self.format_version > SIM_EVENT_BANK_VERSION {
            return Err(SimSoundError::Version {
                found: self.format_version,
                expected: SIM_EVENT_BANK_VERSION,
            });
        }
        self.air_wake.validate()?;
        self.startle.validate()?;
        self.shock_shake.validate()?;
        self.limb_creak.validate()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bank_validates_and_round_trips_ron() {
        let bank = SimEventAudioBank::default();
        bank.validate().expect("default valid");
        let text = bank.to_ron().expect("serialize");
        let parsed = SimEventAudioBank::from_ron(&text).expect("parse");
        assert_eq!(parsed, bank);
    }

    #[test]
    fn future_version_and_bad_ranges_fail_with_stable_codes() {
        let err = SimEventAudioBank::from_ron("(format_version: 99)").expect_err("version");
        assert_eq!(err.code(), "sim_sound_version");
        let err = SimEventAudioBank::from_ron("not valid ron {{").expect_err("parse");
        assert_eq!(err.code(), "sim_sound_parse");
        let mut bad = SimEventAudioBank::default();
        bad.limb_creak.bend_threshold_rad = -1.0;
        assert_eq!(bad.validate().expect_err("range").code(), "sim_sound_value");
    }

    #[test]
    fn air_wake_scales_with_gust_and_speed() {
        let cfg = AirWakeSoundConfig::default();
        assert!(cfg.evaluate(5.0, 10.0).is_none(), "below min_speed");
        assert!(cfg.evaluate(40.0, 0.5).is_none(), "below min_gust");
        let slow = cfg.evaluate(25.0, 3.0).expect("slow wake");
        let fast = cfg.evaluate(140.0, 14.0).expect("fast wake");
        assert!(fast.volume_db > slow.volume_db);
        assert!(fast.pitch > slow.pitch);
    }

    #[test]
    fn limb_creak_fires_only_above_threshold_and_pitches_by_thickness() {
        let cfg = LimbCreakConfig::default();
        assert!(
            cfg.evaluate(0.10, 0.2, 0.2, 0.08).is_none(),
            "below bend threshold"
        );
        assert!(cfg.evaluate(0.30, 0.005, 0.2, 0.08).is_none(), "below bend rate");
        let thin = cfg.evaluate(0.25, 0.1, 0.3, 0.03).expect("thin limb");
        let thick = cfg.evaluate(0.25, 0.1, 0.3, 0.20).expect("thick limb");
        assert!(thin.pitch > thick.pitch, "thinner limb creaks higher");
        let hard = cfg.evaluate(0.50, 0.1, 0.8, 0.08).expect("hard bend");
        let mild = cfg.evaluate(0.18, 0.1, 0.1, 0.08).expect("mild bend");
        assert!(hard.volume_db > mild.volume_db, "stronger bend creaks louder");
    }

    #[test]
    fn startle_cue_resolution_prefers_override_then_kind_then_default() {
        let cfg = StartleSoundConfig::default();
        assert_eq!(cfg.cue_for("bird", "custom_squawk"), "custom_squawk");
        assert_eq!(cfg.cue_for("bird", ""), "bird_startle");
        assert_eq!(cfg.cue_for("deer", ""), "creature_startle");
    }

    #[test]
    fn shock_sound_resolves_wave_kinds_and_scales_with_amplitude() {
        let cfg = ShockSoundConfig::default();
        assert_eq!(cfg.cue_for(ShockSoundKind::Blast), "shock_blast");
        assert_eq!(cfg.cue_for(ShockSoundKind::Seismic), "shock_seismic");
        assert_eq!(cfg.cue_for(ShockSoundKind::Airblast), "shock_airblast");
        let weak = cfg.evaluate(0.05, 3500.0);
        let strong = cfg.evaluate(0.40, 500.0);
        assert!(strong.volume_db > weak.volume_db);
        assert!(strong.pitch > weak.pitch);
    }
}
