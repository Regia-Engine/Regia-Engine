// SPDX-License-Identifier: MPL-2.0
//! Deterministic data-driven recoil patterns, aim kick with counter-recoil recovery, and
//! spring-recovered visual view-model kick (ADR-16614).

use std::f32::consts::TAU;
use std::path::Path;

use regia_app::prelude::*;
use regia_core::math::{Quat, Rng, Vec3, det_quat_from_yaw_pitch_roll};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::sway::CriticallyDampedSpring;

/// Current `.recoil.ron` format version.
pub const RECOIL_PATTERN_FORMAT_VERSION: u32 = 1;

/// One shot entry in a [`RecoilPattern`].
#[derive(Reflect, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoilShot {
    /// Deterministic base aim pitch kick (radians; positive kicks upward).
    pub pitch_rad: f32,
    /// Deterministic base aim yaw kick (radians; positive kicks left, negative right).
    pub yaw_rad: f32,
    /// Symmetric random pitch jitter half-range (radians, `>= 0`).
    pub pitch_jitter_rad: f32,
    /// Symmetric random yaw jitter half-range (radians, `>= 0`).
    pub yaw_jitter_rad: f32,
    /// Visual view-model backward kick along `+Z` (meters).
    pub visual_kick_back: f32,
    /// Visual view-model upward kick along `+Y` (meters).
    pub visual_kick_up: f32,
    /// Visual view-model pitch rotation impulse (radians; positive tilts muzzle up).
    pub visual_kick_pitch: f32,
    /// Visual view-model roll rotation impulse (radians).
    pub visual_kick_roll: f32,
}

impl Default for RecoilShot {
    fn default() -> Self {
        Self {
            pitch_rad: 0.025,
            yaw_rad: 0.004,
            pitch_jitter_rad: 0.003,
            yaw_jitter_rad: 0.004,
            visual_kick_back: 0.028,
            visual_kick_up: 0.006,
            visual_kick_pitch: 0.065,
            visual_kick_roll: 0.015,
        }
    }
}

/// Errors returned when loading or validating a [`RecoilPattern`].
#[derive(Debug, Error)]
pub enum RecoilPatternError {
    /// I/O error reading a `.recoil.ron` file.
    #[error("failed to read recoil pattern: {0}")]
    Io(#[from] std::io::Error),
    /// RON parse error.
    #[error("failed to parse recoil pattern RON: {0}")]
    Parse(#[from] ron::error::SpannedError),
    /// RON serialization error.
    #[error("failed to serialize recoil pattern RON: {0}")]
    Serialize(#[from] ron::Error),
    /// Unsupported format version.
    #[error("unsupported recoil pattern version {found} (expected {expected})")]
    Version {
        /// Version found in the file.
        found: u32,
        /// Version supported by this build.
        expected: u32,
    },
    /// Semantic validation failure (empty shots, non-finite values, negative jitter/rate).
    #[error("invalid recoil pattern: {0}")]
    Invalid(String),
}

/// Data-driven recoil pattern asset (`.recoil.ron`, v1; ADR-16614).
#[derive(Reflect, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoilPattern {
    /// Asset format version (must equal [`RECOIL_PATTERN_FORMAT_VERSION`]).
    #[serde(default = "default_pattern_version")]
    pub version: u32,
    /// Human-readable pattern name.
    pub name: String,
    /// Ordered per-shot recoil table.
    pub shots: Vec<RecoilShot>,
    /// When true, shots past `shots.len()` repeat the last entry; otherwise they wrap modulo length.
    #[serde(default = "default_true")]
    pub repeat_tail: bool,
    /// Fixed simulation ticks after a shot before aim recovery begins.
    pub recovery_delay_ticks: u32,
    /// Aim recovery speed in radians per second (divided by fixed `tick_hz` per tick).
    pub recovery_rate_rad_per_sec: f32,
}

fn default_pattern_version() -> u32 {
    RECOIL_PATTERN_FORMAT_VERSION
}

fn default_true() -> bool {
    true
}

impl Default for RecoilPattern {
    fn default() -> Self {
        Self {
            version: RECOIL_PATTERN_FORMAT_VERSION,
            name: "default_carbine".to_string(),
            shots: vec![
                RecoilShot {
                    pitch_rad: 0.022,
                    yaw_rad: 0.002,
                    ..RecoilShot::default()
                },
                RecoilShot {
                    pitch_rad: 0.026,
                    yaw_rad: -0.005,
                    ..RecoilShot::default()
                },
                RecoilShot {
                    pitch_rad: 0.028,
                    yaw_rad: 0.008,
                    ..RecoilShot::default()
                },
                RecoilShot {
                    pitch_rad: 0.024,
                    yaw_rad: -0.010,
                    ..RecoilShot::default()
                },
                RecoilShot {
                    pitch_rad: 0.020,
                    yaw_rad: 0.011,
                    ..RecoilShot::default()
                },
            ],
            repeat_tail: true,
            recovery_delay_ticks: 6,
            recovery_rate_rad_per_sec: 0.35,
        }
    }
}

impl RecoilPattern {
    /// Validate version, non-empty shot list, and finite non-negative bounds.
    pub fn validate(&self) -> Result<(), RecoilPatternError> {
        if self.version != RECOIL_PATTERN_FORMAT_VERSION {
            return Err(RecoilPatternError::Version {
                found: self.version,
                expected: RECOIL_PATTERN_FORMAT_VERSION,
            });
        }
        if self.shots.is_empty() {
            return Err(RecoilPatternError::Invalid(
                "shots must contain at least one entry".to_string(),
            ));
        }
        if !self.recovery_rate_rad_per_sec.is_finite() || self.recovery_rate_rad_per_sec < 0.0 {
            return Err(RecoilPatternError::Invalid(
                "recovery_rate_rad_per_sec must be finite and >= 0".to_string(),
            ));
        }
        for (i, shot) in self.shots.iter().enumerate() {
            let finite = shot.pitch_rad.is_finite()
                && shot.yaw_rad.is_finite()
                && shot.pitch_jitter_rad.is_finite()
                && shot.yaw_jitter_rad.is_finite()
                && shot.visual_kick_back.is_finite()
                && shot.visual_kick_up.is_finite()
                && shot.visual_kick_pitch.is_finite()
                && shot.visual_kick_roll.is_finite();
            if !finite {
                return Err(RecoilPatternError::Invalid(format!(
                    "shot {i} contains a non-finite value"
                )));
            }
            if shot.pitch_jitter_rad < 0.0 || shot.yaw_jitter_rad < 0.0 {
                return Err(RecoilPatternError::Invalid(format!(
                    "shot {i} jitter half-ranges must be >= 0"
                )));
            }
        }
        Ok(())
    }

    /// Parse and validate a pattern from a RON string.
    pub fn from_ron(text: &str) -> Result<Self, RecoilPatternError> {
        let pattern: Self = ron::from_str(text)?;
        pattern.validate()?;
        Ok(pattern)
    }

    /// Serialize this pattern to formatted RON.
    pub fn to_ron(&self) -> Result<String, RecoilPatternError> {
        self.validate()?;
        Ok(ron::ser::to_string_pretty(
            self,
            ron::ser::PrettyConfig::default(),
        )?)
    }

    /// Read, parse, and validate a `.recoil.ron` file from disk.
    pub fn load(path: &Path) -> Result<Self, RecoilPatternError> {
        let text = std::fs::read_to_string(path)?;
        Self::from_ron(&text)
    }

    /// Shot entry for `shot_index`, respecting [`Self::repeat_tail`].
    #[must_use]
    pub fn shot_at(&self, shot_index: u32) -> RecoilShot {
        if self.shots.is_empty() {
            return RecoilShot::default();
        }
        let idx = if self.repeat_tail {
            (shot_index as usize).min(self.shots.len() - 1)
        } else {
            (shot_index as usize) % self.shots.len()
        };
        self.shots[idx]
    }
}

/// Output of a single deterministic fixed-tick recoil step.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RecoilAimStep {
    /// Delta pitch to apply to the camera aim this tick (radians).
    pub delta_pitch: f32,
    /// Delta yaw to apply to the camera aim this tick (radians).
    pub delta_yaw: f32,
    /// Visual kick entry for the shot that fired on this tick, if any.
    pub fired_visual: Option<RecoilShot>,
}

/// Deterministic fixed-tick aim recoil state (ADR-16614).
///
/// Never takes variable frame delta time: given a seed, pattern, `tick_hz`, and sequence of
/// per-tick inputs, every output float is bit-identical across runs and frame rates.
#[derive(Reflect, Clone, Debug, PartialEq)]
pub struct RecoilAimState {
    /// Accumulated pitch offset currently held in the recoil recovery pool (radians).
    pub accumulated_pitch: f32,
    /// Accumulated yaw offset currently held in the recoil recovery pool (radians).
    pub accumulated_yaw: f32,
    /// Next shot index into the recoil pattern.
    pub shot_index: u32,
    /// Total shots fired since creation or reset.
    pub total_shots: u64,
    /// Fixed ticks elapsed since the last fired shot.
    pub ticks_since_shot: u32,
    /// Seed used to initialize the deterministic RNG.
    pub seed: u64,
    /// Internal PCG32 state word (stored for reflection/snapshots).
    pub rng_state: u64,
    /// Internal PCG32 increment word (stored for reflection/snapshots).
    pub rng_inc: u64,
}

impl Default for RecoilAimState {
    fn default() -> Self {
        Self::new(0x5245_434f_494c_0001)
    }
}

fn cancel_opposing_recoil(accumulated: &mut f32, player_delta: f32) {
    if !player_delta.is_finite() || !accumulated.is_finite() {
        return;
    }
    if *accumulated > 0.0 && player_delta < 0.0 {
        *accumulated = (*accumulated + player_delta).max(0.0);
    } else if *accumulated < 0.0 && player_delta > 0.0 {
        *accumulated = (*accumulated + player_delta).min(0.0);
    }
}

impl RecoilAimState {
    /// Create a fresh recoil aim state seeded with `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let rng = Rng::new(seed);
        let (rng_state, rng_inc) = rng.to_parts();
        Self {
            accumulated_pitch: 0.0,
            accumulated_yaw: 0.0,
            shot_index: 0,
            total_shots: 0,
            ticks_since_shot: 0,
            seed,
            rng_state,
            rng_inc,
        }
    }

    /// Reset accumulator, shot index, and reseed the deterministic RNG.
    pub fn reset(&mut self, seed: u64) {
        *self = Self::new(seed);
    }

    /// Apply player aim input against the accumulated recoil pool so manual counter-recoil
    /// cancels future auto-recovery without overshooting below the player's target.
    pub fn apply_player_counter(&mut self, delta_pitch: f32, delta_yaw: f32) {
        cancel_opposing_recoil(&mut self.accumulated_pitch, delta_pitch);
        cancel_opposing_recoil(&mut self.accumulated_yaw, delta_yaw);
    }

    /// Advance one fixed simulation tick (`1 / tick_hz` seconds).
    ///
    /// When `fire` is true, applies one shot from `pattern` scaled by `recoil_scale` (e.g. ADS
    /// scale). Otherwise advances the recovery delay and decays remaining recoil toward zero.
    pub fn step_tick(
        &mut self,
        pattern: &RecoilPattern,
        tick_hz: u32,
        fire: bool,
        recoil_scale: f32,
    ) -> RecoilAimStep {
        let scale = if recoil_scale.is_finite() {
            recoil_scale.clamp(0.0, 4.0)
        } else {
            1.0
        };
        let hz = tick_hz.max(1) as f32;

        if fire {
            let mut rng = Rng::from_parts(self.rng_state, self.rng_inc);
            let shot = pattern.shot_at(self.shot_index);
            let j_pitch = (rng.f32() * 2.0 - 1.0) * shot.pitch_jitter_rad.max(0.0);
            let j_yaw = (rng.f32() * 2.0 - 1.0) * shot.yaw_jitter_rad.max(0.0);
            let (next_state, next_inc) = rng.to_parts();
            self.rng_state = next_state;
            self.rng_inc = next_inc;

            let kick_pitch = (shot.pitch_rad + j_pitch) * scale;
            let kick_yaw = (shot.yaw_rad + j_yaw) * scale;
            let kick_pitch = if kick_pitch.is_finite() { kick_pitch } else { 0.0 };
            let kick_yaw = if kick_yaw.is_finite() { kick_yaw } else { 0.0 };

            self.accumulated_pitch += kick_pitch;
            self.accumulated_yaw += kick_yaw;
            self.shot_index = self.shot_index.saturating_add(1);
            self.total_shots = self.total_shots.saturating_add(1);
            self.ticks_since_shot = 0;

            return RecoilAimStep {
                delta_pitch: kick_pitch,
                delta_yaw: kick_yaw,
                fired_visual: Some(shot),
            };
        }

        if self.accumulated_pitch == 0.0 && self.accumulated_yaw == 0.0 {
            self.shot_index = 0;
            self.ticks_since_shot = self.ticks_since_shot.saturating_add(1);
            return RecoilAimStep::default();
        }

        if self.ticks_since_shot < pattern.recovery_delay_ticks {
            self.ticks_since_shot = self.ticks_since_shot.saturating_add(1);
            return RecoilAimStep::default();
        }

        let rate = if pattern.recovery_rate_rad_per_sec.is_finite() {
            pattern.recovery_rate_rad_per_sec.max(0.0)
        } else {
            0.0
        };
        let max_step = rate / hz;
        if max_step <= 0.0 {
            self.ticks_since_shot = self.ticks_since_shot.saturating_add(1);
            return RecoilAimStep::default();
        }

        let mag = (self.accumulated_pitch * self.accumulated_pitch
            + self.accumulated_yaw * self.accumulated_yaw)
            .sqrt();
        let (new_pitch, new_yaw) = if mag <= max_step || !mag.is_finite() {
            (0.0, 0.0)
        } else {
            let keep = (mag - max_step) / mag;
            (self.accumulated_pitch * keep, self.accumulated_yaw * keep)
        };
        let delta_pitch = new_pitch - self.accumulated_pitch;
        let delta_yaw = new_yaw - self.accumulated_yaw;
        self.accumulated_pitch = new_pitch;
        self.accumulated_yaw = new_yaw;
        if self.accumulated_pitch == 0.0 && self.accumulated_yaw == 0.0 {
            self.shot_index = 0;
        }
        self.ticks_since_shot = self.ticks_since_shot.saturating_add(1);

        RecoilAimStep {
            delta_pitch,
            delta_yaw,
            fired_visual: None,
        }
    }
}

/// Spring tuning for the visual view-model kick on the additive layer.
#[derive(Reflect, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoilVisualParams {
    /// Natural frequency (Hz) of the translation recovery spring.
    pub translation_spring_hz: f32,
    /// Natural frequency (Hz) of the rotation recovery spring.
    pub rotation_spring_hz: f32,
    /// Velocity impulse multiplier applied to visual kicks on fire.
    pub kick_velocity_gain: f32,
    /// Maximum backward translation displacement (meters).
    pub max_back_m: f32,
    /// Maximum vertical translation displacement (meters).
    pub max_up_m: f32,
    /// Maximum pitch rotation displacement (radians).
    pub max_pitch_rad: f32,
    /// Maximum roll rotation displacement (radians).
    pub max_roll_rad: f32,
}

impl Default for RecoilVisualParams {
    fn default() -> Self {
        Self {
            translation_spring_hz: 4.5,
            rotation_spring_hz: 4.0,
            kick_velocity_gain: 18.0,
            max_back_m: 0.12,
            max_up_m: 0.05,
            max_pitch_rad: 0.35,
            max_roll_rad: 0.15,
        }
    }
}

impl RecoilVisualParams {
    /// Return a sanitized copy with finite, in-range values.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let d = Self::default();
        let pick = |v: f32, fallback: f32, lo: f32, hi: f32| {
            if v.is_finite() { v.clamp(lo, hi) } else { fallback }
        };
        Self {
            translation_spring_hz: pick(self.translation_spring_hz, d.translation_spring_hz, 0.2, 60.0),
            rotation_spring_hz: pick(self.rotation_spring_hz, d.rotation_spring_hz, 0.2, 60.0),
            kick_velocity_gain: pick(self.kick_velocity_gain, d.kick_velocity_gain, 0.0, 200.0),
            max_back_m: pick(self.max_back_m, d.max_back_m, 0.0, 0.5),
            max_up_m: pick(self.max_up_m, d.max_up_m, 0.0, 0.5),
            max_pitch_rad: pick(self.max_pitch_rad, d.max_pitch_rad, 0.0, 1.5),
            max_roll_rad: pick(self.max_roll_rad, d.max_roll_rad, 0.0, 1.5),
        }
    }
}

/// Spring-recovered visual view-model kick state (presentation only; separate from aim kick).
#[derive(Reflect, Clone, Copy, Debug, Default, PartialEq)]
pub struct RecoilVisualState {
    /// Backward (`+Z`) spring.
    pub back: CriticallyDampedSpring,
    /// Upward (`+Y`) spring.
    pub up: CriticallyDampedSpring,
    /// Muzzle climb pitch spring.
    pub pitch: CriticallyDampedSpring,
    /// Roll spring.
    pub roll: CriticallyDampedSpring,
    /// Current translation offset in camera/weapon space (meters).
    pub translation: Vec3,
    /// Current Euler rotation offset `(pitch, yaw, roll)` in radians.
    pub rotation_euler: Vec3,
    /// Current rotation quaternion.
    pub rotation: Quat,
}

impl RecoilVisualState {
    /// Reset visual kick springs to rest.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Inject one shot's visual kick impulse, scaled by `scale` (e.g. ADS scale).
    pub fn add_impulse(&mut self, shot: &RecoilShot, params: &RecoilVisualParams, scale: f32) {
        let p = params.sanitized();
        let scale = if scale.is_finite() {
            scale.clamp(0.0, 4.0)
        } else {
            1.0
        };
        let back = shot.visual_kick_back * scale;
        let up = shot.visual_kick_up * scale;
        let pitch = shot.visual_kick_pitch * scale;
        let roll = shot.visual_kick_roll * scale;

        self.back.value = (self.back.value + back * 0.35).clamp(-p.max_back_m, p.max_back_m);
        self.back.velocity += back * p.kick_velocity_gain;
        self.up.value = (self.up.value + up * 0.35).clamp(-p.max_up_m, p.max_up_m);
        self.up.velocity += up * p.kick_velocity_gain;
        self.pitch.value = (self.pitch.value + pitch * 0.35).clamp(-p.max_pitch_rad, p.max_pitch_rad);
        self.pitch.velocity += pitch * p.kick_velocity_gain;
        self.roll.value = (self.roll.value + roll * 0.35).clamp(-p.max_roll_rad, p.max_roll_rad);
        self.roll.velocity += roll * p.kick_velocity_gain;
    }

    /// Step the visual recovery springs toward rest over `dt` seconds.
    pub fn step(&mut self, params: &RecoilVisualParams, dt: f32) {
        let p = params.sanitized();
        let omega_t = TAU * p.translation_spring_hz;
        let omega_r = TAU * p.rotation_spring_hz;

        let back = self
            .back
            .step(0.0, omega_t, dt)
            .clamp(-p.max_back_m, p.max_back_m);
        let up = self.up.step(0.0, omega_t, dt).clamp(-p.max_up_m, p.max_up_m);
        let pitch = self
            .pitch
            .step(0.0, omega_r, dt)
            .clamp(-p.max_pitch_rad, p.max_pitch_rad);
        let roll = self
            .roll
            .step(0.0, omega_r, dt)
            .clamp(-p.max_roll_rad, p.max_roll_rad);

        self.translation = Vec3::new(0.0, up, back);
        self.rotation_euler = Vec3::new(pitch, 0.0, roll);
        self.rotation = det_quat_from_yaw_pitch_roll(0.0, pitch, roll);
    }
}

/// Companion component holding a weapon's recoil pattern, deterministic aim state, and visual kick.
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
pub struct FpsWeaponRecoil {
    /// Active recoil pattern asset.
    pub pattern: RecoilPattern,
    /// Fixed simulation tick rate (Hz) used to convert recovery speed into per-tick steps.
    pub tick_hz: u32,
    /// Deterministic fixed-tick aim recoil state.
    pub aim: RecoilAimState,
    /// Visual kick spring parameters.
    pub visual_params: RecoilVisualParams,
    /// Visual kick spring state.
    pub visual: RecoilVisualState,
}

impl Default for FpsWeaponRecoil {
    fn default() -> Self {
        Self {
            pattern: RecoilPattern::default(),
            tick_hz: 60,
            aim: RecoilAimState::default(),
            visual_params: RecoilVisualParams::default(),
            visual: RecoilVisualState::default(),
        }
    }
}

impl FpsWeaponRecoil {
    /// Build a recoil component with a custom pattern and deterministic RNG seed.
    #[must_use]
    pub fn with_pattern_and_seed(pattern: RecoilPattern, seed: u64) -> Self {
        Self {
            pattern,
            tick_hz: 60,
            aim: RecoilAimState::new(seed),
            visual_params: RecoilVisualParams::default(),
            visual: RecoilVisualState::default(),
        }
    }
}
