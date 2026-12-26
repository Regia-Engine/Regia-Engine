// SPDX-License-Identifier: MPL-2.0
//! Fire sound emitter (ADR-15931): roar level, roar pitch, and crackle density driven by fire
//! size and the air speed across the fire.
//!
//! Acoustic scaling follows public combustion and aeroacoustics literature (`docs/provenance.md`):
//! - **Roar level** grows logarithmically with fire size (turbulent diffusion-flame acoustic
//!   power scales with heat release rate; Strahle 1978) and rises with crossflow air speed
//!   (convective turbulence and aeroacoustic mixing; Lighthill 1952).
//! - **Roar pitch** falls with fire size as `(reference_size / size)^size_pitch_exponent`
//!   (buoyant flame puffing frequency scales as `D^(-1/2)`; Cetegen & Ahmed 1993) and rises
//!   with crossflow air speed (convective Strouhal frequency shift `f ∝ U / D`).
//! - **Crackle density** (events per second) rises with both fire size and air speed, driving a
//!   deterministic inhomogeneous Poisson process ([`PoissonTicker`]) on the fixed step.

use std::time::Duration;

use regia_core::math::{Vec3, det_ln_f64, det_powf_f64};
use serde::{Deserialize, Serialize};

use crate::audio::Audio;
use crate::bus::MUTE_DB;
use crate::cue::cue_event_seed;
use crate::cues::CueAssets;
use crate::error::AudioError;
use crate::sounds::SoundAssets;
use crate::spatial::RolloffCurve;
use crate::voices::SoundInstanceId;

use super::{
    PoissonTicker, SimCuePlayRequest, SimSoundError, check_finite_range, check_pitch_range, play_sim_cue,
    start_sim_loop,
};

/// Fixed steps between retry attempts if a roar loop voice could not start (missing asset or out
/// of range).
const ROAR_RETRY_STEPS: u64 = 30;
/// Natural logarithm of 2 for deterministic base-2 logarithms via `det_ln_f64`.
const LN_2: f64 = std::f64::consts::LN_2;

/// Data-driven specification for a fire sound emitter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FireSoundSpec {
    /// Looping roar sound or cue name (resolved in `SoundAssets` or `CueAssets`).
    pub roar_sound: String,
    /// Discrete crackle cue or sound name (resolved in `Audio` cues, `CueAssets`, or `SoundAssets`).
    pub crackle_cue: String,
    /// Audio bus name (default `"World"`).
    pub bus: String,
    /// Inner full-volume spatial distance, metres.
    pub min_distance: f32,
    /// Maximum audible spatial distance, metres.
    pub max_distance: f32,
    /// Distance attenuation curve.
    pub rolloff: RolloffCurve,
    /// Fire size below which the fire is considered extinguished (roar muted, zero crackles), metres.
    pub min_size_m: f32,
    /// Reference fire size at which still-air roar plays at `base_roar_db` and pitch `1.0`, metres.
    pub reference_size_m: f32,
    /// Roar level at `reference_size_m` in still air, dB.
    pub base_roar_db: f32,
    /// Roar level change per doubling of fire size, dB (default 6 dB).
    pub size_db_per_doubling: f32,
    /// Reference air speed for crossflow scaling, m/s.
    pub reference_airspeed_m_s: f32,
    /// Roar level boost per doubling of `(1 + airspeed / reference_airspeed)`, dB.
    pub airspeed_db_per_doubling: f32,
    /// Maximum roar boost contributed by air speed, dB.
    pub max_airspeed_boost_db: f32,
    /// Minimum audible roar level clamp, dB.
    pub min_roar_db: f32,
    /// Maximum roar level clamp, dB.
    pub max_roar_db: f32,
    /// Exponent lowering roar pitch as fire size grows (`(ref / size)^exp`, 0..=1).
    pub size_pitch_exponent: f32,
    /// Convective pitch rise factor with `ln(1 + airspeed / reference_airspeed)`.
    pub airspeed_pitch_scale: f32,
    /// Allowed roar pitch ratio `[min, max]`.
    pub pitch_range: (f32, f32),
    /// Base crackle rate at `reference_size_m` in still air, events/s.
    pub base_crackle_hz: f32,
    /// Exponent scaling crackle rate with fire size (`(size / ref)^exp`).
    pub size_crackle_exponent: f32,
    /// Factor increasing crackle density with `ln(1 + airspeed / reference_airspeed)`.
    pub airspeed_crackle_scale: f32,
    /// Upper clamp on crackle rate, events/s.
    pub max_crackle_hz: f32,
    /// Maximum crackle one-shots allowed to fire on a single fixed step.
    pub max_crackles_per_step: u32,
    /// Crackle volume offset relative to the current roar level, dB.
    pub crackle_volume_offset_db: f32,
    /// Random per-crackle pitch jitter fraction (`0.15` = ±15 %).
    pub crackle_pitch_jitter: f32,
    /// Minimum roar level change (dB) before sending a live mixer update.
    pub db_epsilon: f32,
    /// Minimum roar pitch fraction change before sending a live mixer update.
    pub pitch_epsilon: f32,
}

impl Default for FireSoundSpec {
    fn default() -> Self {
        Self {
            roar_sound: "fire_roar".into(),
            crackle_cue: "fire_crackle".into(),
            bus: "World".into(),
            min_distance: 3.0,
            max_distance: 140.0,
            rolloff: RolloffCurve::Log { db_per_doubling: 6.0 },
            min_size_m: 0.05,
            reference_size_m: 1.0,
            base_roar_db: -12.0,
            size_db_per_doubling: 6.0,
            reference_airspeed_m_s: 10.0,
            airspeed_db_per_doubling: 4.5,
            max_airspeed_boost_db: 18.0,
            min_roar_db: -60.0,
            max_roar_db: 6.0,
            size_pitch_exponent: 0.35,
            airspeed_pitch_scale: 0.22,
            pitch_range: (0.45, 2.2),
            base_crackle_hz: 2.5,
            size_crackle_exponent: 0.75,
            airspeed_crackle_scale: 0.35,
            max_crackle_hz: 40.0,
            max_crackles_per_step: 4,
            crackle_volume_offset_db: -4.0,
            crackle_pitch_jitter: 0.15,
            db_epsilon: 0.2,
            pitch_epsilon: 0.005,
        }
    }
}

impl FireSoundSpec {
    /// Checks every numeric range and required field name.
    ///
    /// # Errors
    /// Returns [`SimSoundError`] when a field is out of range, non-finite, or empty.
    pub fn validate(&self) -> Result<(), SimSoundError> {
        if self.bus.trim().is_empty() {
            return Err(SimSoundError::EmptyName("fire.bus"));
        }
        check_finite_range(self.min_distance, 0.01, 10_000.0, "fire.min_distance")?;
        check_finite_range(
            self.max_distance,
            self.min_distance,
            100_000.0,
            "fire.max_distance",
        )?;
        check_finite_range(self.min_size_m, 0.0, 1_000.0, "fire.min_size_m")?;
        check_finite_range(self.reference_size_m, 1.0e-3, 1_000.0, "fire.reference_size_m")?;
        check_finite_range(self.base_roar_db, -100.0, 12.0, "fire.base_roar_db")?;
        check_finite_range(self.size_db_per_doubling, 0.0, 24.0, "fire.size_db_per_doubling")?;
        check_finite_range(
            self.reference_airspeed_m_s,
            0.1,
            1_000.0,
            "fire.reference_airspeed_m_s",
        )?;
        check_finite_range(
            self.airspeed_db_per_doubling,
            0.0,
            24.0,
            "fire.airspeed_db_per_doubling",
        )?;
        check_finite_range(
            self.max_airspeed_boost_db,
            0.0,
            48.0,
            "fire.max_airspeed_boost_db",
        )?;
        check_finite_range(self.min_roar_db, -120.0, 12.0, "fire.min_roar_db")?;
        check_finite_range(self.max_roar_db, self.min_roar_db, 18.0, "fire.max_roar_db")?;
        check_finite_range(self.size_pitch_exponent, 0.0, 1.5, "fire.size_pitch_exponent")?;
        check_finite_range(self.airspeed_pitch_scale, 0.0, 2.0, "fire.airspeed_pitch_scale")?;
        check_pitch_range(self.pitch_range, "fire.pitch_range")?;
        check_finite_range(self.base_crackle_hz, 0.0, 200.0, "fire.base_crackle_hz")?;
        check_finite_range(self.size_crackle_exponent, 0.0, 3.0, "fire.size_crackle_exponent")?;
        check_finite_range(
            self.airspeed_crackle_scale,
            0.0,
            5.0,
            "fire.airspeed_crackle_scale",
        )?;
        check_finite_range(self.max_crackle_hz, 0.0, 400.0, "fire.max_crackle_hz")?;
        if self.max_crackles_per_step > 64 {
            return Err(SimSoundError::Value("fire.max_crackles_per_step"));
        }
        check_finite_range(
            self.crackle_volume_offset_db,
            -60.0,
            24.0,
            "fire.crackle_volume_offset_db",
        )?;
        check_finite_range(self.crackle_pitch_jitter, 0.0, 0.5, "fire.crackle_pitch_jitter")?;
        check_finite_range(self.db_epsilon, 0.0, 12.0, "fire.db_epsilon")?;
        check_finite_range(self.pitch_epsilon, 0.0, 1.0, "fire.pitch_epsilon")?;
        Ok(())
    }

    /// Evaluates roar level, roar pitch, and crackle density for `fire_size_m` and `airspeed_m_s`.
    ///
    /// Pure, NaN-safe, and platform-deterministic (all transcendentals run on `det_ln_f64` and
    /// `det_powf_f64`).
    #[must_use]
    pub fn evaluate(&self, fire_size_m: f32, airspeed_m_s: f32) -> FireSoundEval {
        let min_size = if self.min_size_m.is_finite() {
            self.min_size_m.max(0.0)
        } else {
            0.05
        };
        if !fire_size_m.is_finite() || fire_size_m <= min_size {
            return FireSoundEval::silent();
        }
        let ref_size = if self.reference_size_m.is_finite() && self.reference_size_m > 1.0e-4 {
            f64::from(self.reference_size_m)
        } else {
            1.0
        };
        let ref_air = if self.reference_airspeed_m_s.is_finite() && self.reference_airspeed_m_s > 1.0e-3 {
            f64::from(self.reference_airspeed_m_s)
        } else {
            10.0
        };
        let size = f64::from(fire_size_m);
        let speed = if airspeed_m_s.is_finite() {
            f64::from(airspeed_m_s.max(0.0))
        } else {
            0.0
        };

        let size_ratio = (size / ref_size).max(1.0e-6);
        let air_ratio = 1.0 + speed / ref_air;
        let ln_air = det_ln_f64(air_ratio);

        // Roar level: logarithmic size scaling + convective crossflow boost.
        let size_doublings = det_ln_f64(size_ratio) / LN_2;
        let air_doublings = ln_air / LN_2;
        let size_db = f64::from(self.size_db_per_doubling.max(0.0)) * size_doublings;
        let max_air_boost = f64::from(self.max_airspeed_boost_db.max(0.0));
        let air_db =
            (f64::from(self.airspeed_db_per_doubling.max(0.0)) * air_doublings).clamp(0.0, max_air_boost);
        let min_db = f64::from(self.min_roar_db);
        let max_db = f64::from(self.max_roar_db.max(self.min_roar_db));
        let roar_db = (f64::from(self.base_roar_db) + size_db + air_db).clamp(min_db, max_db) as f32;

        // Roar pitch: buoyant puffing drops with size, convective Strouhal shift rises with airspeed.
        let size_pitch = det_powf_f64(1.0 / size_ratio, f64::from(self.size_pitch_exponent.max(0.0)));
        let air_pitch = 1.0 + f64::from(self.airspeed_pitch_scale.max(0.0)) * ln_air;
        let (p_lo, p_hi) = (
            f64::from(self.pitch_range.0.max(0.05)),
            f64::from(self.pitch_range.1.max(self.pitch_range.0.max(0.05))),
        );
        let roar_pitch = (size_pitch * air_pitch).clamp(p_lo, p_hi) as f32;

        // Crackle density: grows with fire size and crossflow fanning.
        let base_hz = f64::from(self.base_crackle_hz.max(0.0));
        let max_hz = f64::from(self.max_crackle_hz.max(0.0));
        let size_crackle = det_powf_f64(size_ratio, f64::from(self.size_crackle_exponent.max(0.0)));
        let air_crackle = 1.0 + f64::from(self.airspeed_crackle_scale.max(0.0)) * ln_air;
        let crackle_hz = (base_hz * size_crackle * air_crackle).clamp(0.0, max_hz) as f32;

        FireSoundEval {
            active: true,
            fire_size_m,
            airspeed_m_s: speed as f32,
            roar_db,
            roar_pitch,
            crackle_hz,
        }
    }
}

/// Pure evaluated state of a fire sound emitter at one instant.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FireSoundEval {
    /// True when the fire is above `min_size_m` and sounding.
    pub active: bool,
    /// Clamped fire size input, metres.
    pub fire_size_m: f32,
    /// Clamped air speed input, m/s.
    pub airspeed_m_s: f32,
    /// Target roar loop level, dB (`MUTE_DB` when inactive).
    pub roar_db: f32,
    /// Target roar loop pitch ratio.
    pub roar_pitch: f32,
    /// Target crackle arrival rate, events/s.
    pub crackle_hz: f32,
}

impl FireSoundEval {
    /// Extinguished / silent fire evaluation.
    #[must_use]
    pub const fn silent() -> Self {
        Self {
            active: false,
            fire_size_m: 0.0,
            airspeed_m_s: 0.0,
            roar_db: MUTE_DB,
            roar_pitch: 1.0,
            crackle_hz: 0.0,
        }
    }
}

/// One discrete crackle event emitted on a fixed simulation step.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FireCrackleEvent {
    /// Fixed simulation step on which this crackle fired.
    pub step: u64,
    /// Deterministic seed for cue variation picking.
    pub seed: u64,
    /// Volume offset / level in dB.
    pub volume_db: f32,
    /// Pitch ratio for this crackle burst.
    pub pitch: f32,
}

/// Per-step world inputs passed to [`FireSoundModel::step_audio`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FireStepInput {
    /// World position of the fire emitter.
    pub position: Vec3,
    /// Fixed step duration in seconds.
    pub dt_s: f64,
    /// Effective fire diameter in meters.
    pub fire_size_m: f32,
    /// Air speed crossing the fire in m/s.
    pub airspeed_m_s: f32,
}

/// Output of one fixed step of [`FireSoundModel`].
#[derive(Clone, Debug, PartialEq)]
pub struct FireStepOutput {
    /// Evaluated continuous fire acoustics for this step.
    pub eval: FireSoundEval,
    /// Discrete crackles triggered on this step.
    pub crackles: Vec<FireCrackleEvent>,
}

/// Stateful deterministic fixed-step model for one fire emitter.
#[derive(Clone, Debug)]
pub struct FireSoundModel {
    spec: FireSoundSpec,
    seed: u64,
    step: u64,
    ticker: PoissonTicker,
    last_eval: FireSoundEval,
    crackles_fired: u64,
    roar_voice: Option<SoundInstanceId>,
    roar_sound_playing: Option<String>,
    sent_db: f32,
    sent_pitch: f32,
    failed_step: Option<u64>,
}

impl FireSoundModel {
    /// Creates a new fire sound model with `spec` and deterministic `seed`.
    #[must_use]
    pub fn new(spec: FireSoundSpec, seed: u64) -> Self {
        Self {
            spec,
            seed,
            step: 0,
            ticker: PoissonTicker::new(seed, 0xF1AE_0001),
            last_eval: FireSoundEval::silent(),
            crackles_fired: 0,
            roar_voice: None,
            roar_sound_playing: None,
            sent_db: f32::NAN,
            sent_pitch: f32::NAN,
            failed_step: None,
        }
    }

    /// Current specification.
    #[must_use]
    pub fn spec(&self) -> &FireSoundSpec {
        &self.spec
    }

    /// Replaces the specification (voice retuning happens on the next step).
    pub fn set_spec(&mut self, spec: FireSoundSpec) {
        self.spec = spec;
    }

    /// Most recent continuous fire evaluation.
    #[must_use]
    pub fn eval(&self) -> FireSoundEval {
        self.last_eval
    }

    /// Total discrete crackle events emitted so far.
    #[must_use]
    pub fn crackles_fired(&self) -> u64 {
        self.crackles_fired
    }

    /// Live roar loop voice id, if currently playing.
    #[must_use]
    pub fn roar_voice(&self) -> Option<SoundInstanceId> {
        self.roar_voice
    }

    /// Advances the fire model by one fixed step `dt_s` with `fire_size_m` and `airspeed_m_s`,
    /// returning the roar parameters and any deterministic crackle events fired on this step.
    pub fn step_events(&mut self, dt_s: f64, fire_size_m: f32, airspeed_m_s: f32) -> FireStepOutput {
        self.step = self.step.saturating_add(1);
        let eval = self.spec.evaluate(fire_size_m, airspeed_m_s);
        self.last_eval = eval;
        if !eval.active {
            return FireStepOutput {
                eval,
                crackles: Vec::new(),
            };
        }
        let count = self
            .ticker
            .step(f64::from(eval.crackle_hz), dt_s, self.spec.max_crackles_per_step);
        let mut crackles = Vec::with_capacity(count as usize);
        let jitter = self.spec.crackle_pitch_jitter.clamp(0.0, 0.5);
        let (p_lo, p_hi) = self.spec.pitch_range;
        let crackle_db = (eval.roar_db + self.spec.crackle_volume_offset_db)
            .clamp(self.spec.min_roar_db, self.spec.max_roar_db);
        for k in 0..count {
            let delta = self.ticker.next_signed() * jitter;
            let pitch = (eval.roar_pitch * (1.0 + delta)).clamp(p_lo.max(0.05), p_hi.max(p_lo.max(0.05)));
            let event_seed = cue_event_seed(
                self.seed ^ u64::from(k).wrapping_mul(0x9E37_79B9_7F4A_7C15),
                self.step,
            );
            crackles.push(FireCrackleEvent {
                step: self.step,
                seed: event_seed,
                volume_db: crackle_db,
                pitch,
            });
        }
        self.crackles_fired = self.crackles_fired.saturating_add(u64::from(count));
        FireStepOutput { eval, crackles }
    }

    /// Steps the fire model and applies its roar loop and crackle cues to `audio` using `input`.
    ///
    /// Returns the step output plus how many crackles started an audible voice.
    ///
    /// # Errors
    /// Returns [`AudioError`] if the mixer rejects a playback request.
    pub fn step_audio(
        &mut self,
        audio: &mut Audio,
        cues: Option<&CueAssets>,
        sounds: Option<&SoundAssets>,
        input: FireStepInput,
    ) -> Result<(FireStepOutput, u32), AudioError> {
        let output = self.step_events(input.dt_s, input.fire_size_m, input.airspeed_m_s);
        let step = self.step;
        let tween_s = (input.dt_s as f32).clamp(1.0 / 240.0, 0.1);
        let position = input.position;

        if !output.eval.active {
            self.stop_roar(audio);
            return Ok((output, 0));
        }

        // Restart the roar voice if its authored clip name changed.
        if self.roar_sound_playing.as_deref() != Some(self.spec.roar_sound.as_str())
            && self.roar_voice.is_some()
        {
            self.stop_roar(audio);
        }

        // Drop a roar voice handle that ended externally (virtualized or stopped).
        if let Some(voice) = self.roar_voice
            && !audio.voice_alive(voice)
        {
            self.roar_voice = None;
            self.roar_sound_playing = None;
            self.sent_db = f32::NAN;
            self.sent_pitch = f32::NAN;
        }

        match self.roar_voice {
            Some(voice) => {
                if self.sent_db.is_nan() || (self.sent_db - output.eval.roar_db).abs() > self.spec.db_epsilon
                {
                    audio.set_voice_volume_db(voice, output.eval.roar_db, tween_s);
                    self.sent_db = output.eval.roar_db;
                }
                if self.sent_pitch.is_nan()
                    || (self.sent_pitch - output.eval.roar_pitch).abs()
                        > self.spec.pitch_epsilon * output.eval.roar_pitch
                {
                    audio.set_voice_pitch(voice, output.eval.roar_pitch, tween_s);
                    self.sent_pitch = output.eval.roar_pitch;
                }
            }
            None => {
                if self.failed_step.is_none_or(|s| step >= s + ROAR_RETRY_STEPS) {
                    let req = SimCuePlayRequest {
                        cue_or_sound: &self.spec.roar_sound,
                        bus: &self.spec.bus,
                        position: Some(position),
                        volume_db: output.eval.roar_db,
                        pitch: output.eval.roar_pitch,
                        min_distance: self.spec.min_distance,
                        max_distance: self.spec.max_distance,
                        rolloff: self.spec.rolloff.clone(),
                        seed: self.seed,
                    };
                    match start_sim_loop(audio, cues, sounds, &req)? {
                        Some(voice) => {
                            self.roar_voice = Some(voice);
                            self.roar_sound_playing = Some(self.spec.roar_sound.clone());
                            self.sent_db = output.eval.roar_db;
                            self.sent_pitch = output.eval.roar_pitch;
                            self.failed_step = None;
                        }
                        None => {
                            self.failed_step = Some(step);
                        }
                    }
                }
            }
        }

        let mut started_crackles = 0u32;
        for crackle in &output.crackles {
            let req = SimCuePlayRequest {
                cue_or_sound: &self.spec.crackle_cue,
                bus: &self.spec.bus,
                position: Some(position),
                volume_db: crackle.volume_db,
                pitch: crackle.pitch,
                min_distance: self.spec.min_distance,
                max_distance: self.spec.max_distance,
                rolloff: self.spec.rolloff.clone(),
                seed: crackle.seed,
            };
            if play_sim_cue(audio, cues, sounds, &req)?.started {
                started_crackles += 1;
            }
        }
        Ok((output, started_crackles))
    }

    /// Stops any live roar loop voice with a short declick fade.
    pub fn stop_roar(&mut self, audio: &mut Audio) {
        if let Some(voice) = self.roar_voice.take() {
            audio.stop_voice(voice, Duration::from_millis(30));
        }
        self.roar_sound_playing = None;
        self.sent_db = f32::NAN;
        self.sent_pitch = f32::NAN;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioSettings, CueEntry, SoundAsset, SoundClip, SoundCue};

    #[test]
    fn fire_roar_and_crackle_follow_size_and_airspeed() {
        let spec = FireSoundSpec::default();
        spec.validate().expect("default spec valid");

        let small = spec.evaluate(0.5, 0.0);
        let medium = spec.evaluate(1.5, 0.0);
        let large = spec.evaluate(4.0, 0.0);
        assert!(small.active && medium.active && large.active);
        // Larger fire -> louder roar, lower puffing pitch, denser crackles.
        assert!(medium.roar_db > small.roar_db, "{medium:?} vs {small:?}");
        assert!(large.roar_db > medium.roar_db, "{large:?} vs {medium:?}");
        assert!(medium.roar_pitch < small.roar_pitch, "{medium:?} vs {small:?}");
        assert!(large.roar_pitch < medium.roar_pitch, "{large:?} vs {medium:?}");
        assert!(medium.crackle_hz > small.crackle_hz);
        assert!(large.crackle_hz > medium.crackle_hz);

        // Faster air across the fire -> louder roar, higher convective pitch, denser crackles.
        let calm = spec.evaluate(1.5, 0.0);
        let breezy = spec.evaluate(1.5, 20.0);
        let rushing = spec.evaluate(1.5, 135.0);
        assert!(breezy.roar_db > calm.roar_db);
        assert!(rushing.roar_db > breezy.roar_db);
        assert!(breezy.roar_pitch > calm.roar_pitch);
        assert!(rushing.roar_pitch > breezy.roar_pitch);
        assert!(breezy.crackle_hz > calm.crackle_hz);
        assert!(rushing.crackle_hz > breezy.crackle_hz);
    }

    #[test]
    fn extinguished_or_nan_fire_is_silent_and_emits_no_crackles() {
        let spec = FireSoundSpec::default();
        for bad in [0.0, -2.0, 0.01, f32::NAN, f32::NEG_INFINITY] {
            let eval = spec.evaluate(bad, 50.0);
            assert!(!eval.active, "size {bad}");
            assert_eq!(eval.roar_db, MUTE_DB);
            assert_eq!(eval.crackle_hz, 0.0);
        }
        let mut model = FireSoundModel::new(spec, 9);
        for _ in 0..120 {
            let out = model.step_events(1.0 / 60.0, 0.0, 120.0);
            assert!(!out.eval.active);
            assert!(out.crackles.is_empty());
        }
        assert_eq!(model.crackles_fired(), 0);
    }

    #[test]
    fn fire_crackle_timing_is_deterministic_at_fixed_step() {
        let spec = FireSoundSpec::default();
        let mut a = FireSoundModel::new(spec.clone(), 77);
        let mut b = FireSoundModel::new(spec, 77);
        let mut events_a = Vec::new();
        let mut events_b = Vec::new();
        for step in 0..300 {
            let size = 1.0 + (step as f32) * 0.01;
            let air = 5.0 + (step as f32) * 0.3;
            events_a.extend(a.step_events(1.0 / 60.0, size, air).crackles);
            events_b.extend(b.step_events(1.0 / 60.0, size, air).crackles);
        }
        assert_eq!(events_a, events_b);
        assert!(
            events_a.len() >= 10,
            "expected several crackles, got {}",
            events_a.len()
        );
    }

    #[test]
    fn fire_model_drives_roar_voice_and_crackle_cue_on_headless_mixer() {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        let clip = SoundClip::new(vec![0.25; 4800], 48_000).expect("clip");
        let asset = SoundAsset::from_clip(&clip);
        let mut sounds = SoundAssets::default();
        sounds.add("fire_roar", asset.clone());
        audio.register_cue(SoundCue::new(
            "fire_crackle",
            vec![CueEntry {
                asset: asset.clone(),
                weight: 1.0,
            }],
        ));

        let mut model = FireSoundModel::new(FireSoundSpec::default(), 5);
        let mut crackles_started = 0u32;
        for _ in 0..180 {
            let (_, started) = model
                .step_audio(
                    &mut audio,
                    None,
                    Some(&sounds),
                    FireStepInput {
                        position: Vec3::new(0.0, 0.0, -5.0),
                        dt_s: 1.0 / 60.0,
                        fire_size_m: 2.5,
                        airspeed_m_s: 40.0,
                    },
                )
                .expect("step_audio");
            crackles_started += started;
            audio.tick(1.0 / 60.0);
        }
        assert!(model.roar_voice().is_some(), "roar loop started");
        assert!(crackles_started > 0, "crackle cue played audible voices");

        // Extinguishing the fire stops the roar voice.
        let (out, _) = model
            .step_audio(
                &mut audio,
                None,
                Some(&sounds),
                FireStepInput {
                    position: Vec3::new(0.0, 0.0, -5.0),
                    dt_s: 1.0 / 60.0,
                    fire_size_m: 0.0,
                    airspeed_m_s: 0.0,
                },
            )
            .expect("stop");
        assert!(!out.eval.active);
        assert!(model.roar_voice().is_none(), "roar stopped when fire out");
    }
}
