// SPDX-License-Identifier: MPL-2.0
//! Simulation-driven sound emitters and event sound hooks (ADR-15931).
//!
//! This module provides pure, data-driven audio models that turn physical and gameplay
//! simulation quantities into continuous loop parameters and deterministically timed cue plays:
//!
//! - [`fire`]: a fire sound emitter whose roar level, pitch, and crackle density follow fire
//!   size and air speed across the fire.
//! - [`cooling`]: a cooling-metal tick emitter whose tick rate and pitch fall as temperature
//!   decays exponentially with a time constant, stopping when cool.
//! - [`hooks`]: data-driven cue configurations and pure parameter evaluations for air wakes
//!   past fast bodies, creature startle events, shock-shake arrivals, and plant limb-bend
//!   creaks.
//!
//! All random timing uses an exact inhomogeneous Poisson cumulative-hazard sampler
//! ([`PoissonTicker`]) backed by deterministic seeded [`Rng`] draws and
//! [`regia_core::math::det_ln_f64`], so fixed-step simulation replays produce identical event
//! steps, seeds, and parameters across platforms.

pub mod cooling;
pub mod fire;
pub mod hooks;

use regia_core::math::{Rng, Vec3, det_ln_f64};
use serde::{Deserialize, Serialize};

use crate::audio::Audio;
use crate::cue::CueSelector;
use crate::cues::CueAssets;
use crate::error::AudioError;
use crate::sound::{LoopRegion, PlaybackParams};
use crate::sounds::SoundAssets;
use crate::spatial::{AudioEmitter, RolloffCurve};
use crate::voices::SoundInstanceId;

pub use cooling::{
    CoolingStepOutput, CoolingTickEval, CoolingTickEvent, CoolingTickModel, CoolingTickSpec, cool_temperature,
};
pub use fire::{
    FireCrackleEvent, FireSoundEval, FireSoundModel, FireSoundSpec, FireStepInput, FireStepOutput,
};
pub use hooks::{
    AirWakeSoundConfig, LimbCreakConfig, SIM_EVENT_BANK_VERSION, ShockSoundConfig, ShockSoundKind,
    SimCueParams, SimEventAudioBank, StartleSoundConfig,
};

/// Maximum number of recent simulation sound events retained in the diagnostic ring.
pub const SIM_EVENT_LOG_LEN: usize = 128;

/// Validation or load error for simulation-driven sound specifications and banks.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SimSoundError {
    /// The RON document failed to parse.
    #[error("simulation sound bank does not parse: {0}")]
    Parse(String),
    /// The document format version is newer than this engine supports.
    #[error("simulation sound bank version {found}; this build reads {expected}")]
    Version {
        /// Version found in the document.
        found: u32,
        /// Version supported by this build.
        expected: u32,
    },
    /// A numeric parameter is out of its valid range or non-finite.
    #[error("simulation sound field `{0}` is out of range or not finite")]
    Value(&'static str),
    /// A required bus or name string is empty.
    #[error("simulation sound field `{0}` must not be empty")]
    EmptyName(&'static str),
}

impl SimSoundError {
    /// Stable lowercase error code for the agent protocol and structured logs.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Parse(_) => "sim_sound_parse",
            Self::Version { .. } => "sim_sound_version",
            Self::Value(_) => "sim_sound_value",
            Self::EmptyName(_) => "sim_sound_name",
        }
    }
}

/// Exact deterministic inhomogeneous Poisson process ticker using cumulative hazard integration
/// (`Λ(t) = ∫ λ(s) ds`, Ross *Introduction to Probability Models* § 5.4).
///
/// Each fixed step integrates `rate_hz * dt_s` into the accumulated hazard and emits an event
/// whenever the hazard crosses the next unit-exponential waiting threshold `E ~ Exp(1)`.
/// Because every exponential draw uses [`Rng`] and [`det_ln_f64`], fixed-step runs replay
/// bit-identically across platforms and emit zero events whenever `rate_hz <= 0.0`.
#[derive(Clone, Debug)]
pub struct PoissonTicker {
    rng: Rng,
    hazard: f64,
    threshold: f64,
}

impl PoissonTicker {
    /// Creates a new ticker seeded from `(seed, stream)` with an initial `Exp(1)` threshold.
    #[must_use]
    pub fn new(seed: u64, stream: u64) -> Self {
        let mut rng = Rng::with_stream(seed, stream);
        let threshold = draw_exp1(&mut rng);
        Self {
            rng,
            hazard: 0.0,
            threshold,
        }
    }

    /// Resets the ticker to a fresh sequence for `(seed, stream)`.
    pub fn reseed(&mut self, seed: u64, stream: u64) {
        self.rng = Rng::with_stream(seed, stream);
        self.hazard = 0.0;
        self.threshold = draw_exp1(&mut self.rng);
    }

    /// Accumulated hazard waiting toward the next event threshold.
    #[must_use]
    pub fn hazard(&self) -> f64 {
        self.hazard
    }

    /// Next unit-exponential hazard threshold.
    #[must_use]
    pub fn threshold(&self) -> f64 {
        self.threshold
    }

    /// Draws a deterministic uniform value in `[-1.0, 1.0]` from the ticker's RNG for jitter.
    pub fn next_signed(&mut self) -> f32 {
        let u = ((self.rng.next_u64() >> 40) as f32) / ((1u64 << 24) as f32);
        u * 2.0 - 1.0
    }

    /// Draws a deterministic `u64` seed from the ticker's RNG.
    pub fn next_u64(&mut self) -> u64 {
        self.rng.next_u64()
    }

    /// Advances the cumulative hazard by `rate_hz * dt_s` and returns the number of events fired
    /// during this step, capped at `max_events`.
    ///
    /// When `rate_hz <= 0.0`, `dt_s <= 0.0`, or either is non-finite, nothing advances and `0` is
    /// returned.
    pub fn step(&mut self, rate_hz: f64, dt_s: f64, max_events: u32) -> u32 {
        if !rate_hz.is_finite() || rate_hz <= 0.0 || !dt_s.is_finite() || dt_s <= 0.0 || max_events == 0 {
            return 0;
        }
        self.hazard += rate_hz * dt_s;
        let mut fired = 0u32;
        while self.hazard >= self.threshold && fired < max_events {
            self.hazard -= self.threshold;
            self.threshold = draw_exp1(&mut self.rng);
            fired += 1;
        }
        if fired == max_events && self.hazard >= self.threshold {
            // Drop excess backlog from extreme step rates so later quiet steps do not burst.
            self.hazard = self.threshold * 0.999;
        }
        fired
    }
}

/// Draws a deterministic `Exp(1)` variate using 53-bit midpoint uniform sampling and `det_ln_f64`.
fn draw_exp1(rng: &mut Rng) -> f64 {
    let u = ((rng.next_u64() >> 11) as f64 + 0.5) / ((1u64 << 53) as f64);
    (-det_ln_f64(u)).max(1.0e-12)
}

/// Which simulation sound source generated a [`SimEventRecord`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimEventKind {
    /// Discrete crackle burst emitted by a fire emitter.
    FireCrackle,
    /// Discrete thermal-contraction tick emitted by a cooling-metal emitter.
    CoolingTick,
    /// Air wake sound past a fast moving body.
    AirWake,
    /// Ambient creature startled into fleeing.
    Startle,
    /// Shock-wave shake arrival sound.
    ShockShake,
    /// Plant limb-bend creak above the bend threshold.
    LimbCreak,
}

impl SimEventKind {
    /// Stable lowercase name used in logs and agent JSON payloads.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FireCrackle => "fire_crackle",
            Self::CoolingTick => "cooling_tick",
            Self::AirWake => "air_wake",
            Self::Startle => "startle",
            Self::ShockShake => "shock_shake",
            Self::LimbCreak => "limb_creak",
        }
    }
}

/// One simulation-driven sound event recorded for deterministic inspection and testing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimEventRecord {
    /// Event category.
    pub kind: SimEventKind,
    /// Fixed simulation step on which the event fired.
    pub step: u64,
    /// Stable source identifier (entity bits or caller-assigned id).
    pub source_id: u64,
    /// Cue or sound name requested.
    pub cue: String,
    /// World position of the sound (`None` for 2D / non-spatialized cues).
    pub position: Option<[f32; 3]>,
    /// Volume offset or level in dB.
    pub volume_db: f32,
    /// Playback pitch ratio.
    pub pitch: f32,
    /// Deterministic seed derived for this play.
    pub seed: u64,
    /// Whether an audible voice was started on the mixer.
    pub started: bool,
    /// Optional subtype or cause label (for example `"loud"`, `"seismic"`, `"bone:3"`).
    pub detail: String,
}

/// Outcome of dispatching a single data-driven simulation cue or sound to [`Audio`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimPlayOutcome {
    /// True when the mixer started an audible voice.
    pub started: bool,
    /// Started voice id, if any.
    pub voice: Option<SoundInstanceId>,
    /// True when resolved via a [`crate::SoundCue`], false when resolved via [`SoundAssets`] or missing.
    pub used_cue: bool,
}

/// Parameters for dispatching one data-driven simulation cue through [`play_sim_cue`].
#[derive(Clone, Debug)]
pub struct SimCuePlayRequest<'a> {
    /// Registered cue name (checked in [`Audio`] and [`CueAssets`]) or sound name ([`SoundAssets`]).
    pub cue_or_sound: &'a str,
    /// Target audio bus name (for example `"World"`).
    pub bus: &'a str,
    /// World position for spatial playback, or `None` for 2D playback.
    pub position: Option<Vec3>,
    /// Volume offset (for cues) or playback level (for plain sounds), dB.
    pub volume_db: f32,
    /// Pitch multiplier.
    pub pitch: f32,
    /// Full-volume inner spatial radius, metres.
    pub min_distance: f32,
    /// Maximum audible spatial radius, metres.
    pub max_distance: f32,
    /// Spatial attenuation curve.
    pub rolloff: RolloffCurve,
    /// Deterministic seed for cue variation picking.
    pub seed: u64,
}

/// Plays a data-driven simulation cue or sound asset on `audio`.
///
/// Resolution order:
/// 1. Cue registered directly on [`Audio`] (`Audio::has_cue`), played with `seed` and `bus`.
/// 2. Cue stored in [`CueAssets`], picked deterministically with `seed` and played on `bus`.
/// 3. Plain sound asset in [`SoundAssets`], played on `bus`.
/// 4. Missing sound or empty name: returns `Ok(SimPlayOutcome::default())` without error so
///    placeholder authoring and headless tests never fail on unpopulated asset banks.
///
/// # Errors
/// Returns [`AudioError`] only when a found cue or sound fails to start on the mixer (for
/// example, an unknown bus name).
pub fn play_sim_cue(
    audio: &mut Audio,
    cues: Option<&CueAssets>,
    sounds: Option<&SoundAssets>,
    req: &SimCuePlayRequest<'_>,
) -> Result<SimPlayOutcome, AudioError> {
    if req.cue_or_sound.is_empty() {
        return Ok(SimPlayOutcome::default());
    }
    let volume_db = if req.volume_db.is_finite() {
        req.volume_db
    } else {
        0.0
    };
    let pitch = if req.pitch.is_finite() && req.pitch > 0.0 {
        req.pitch
    } else {
        1.0
    };
    let emitter = spatial_emitter(
        req.bus,
        volume_db,
        pitch,
        req.min_distance,
        req.max_distance,
        req.rolloff.clone(),
    );

    if audio.has_cue(req.cue_or_sound) {
        let bus = (!req.bus.is_empty()).then_some(req.bus);
        let voice = match req.position {
            Some(pos) => match bus {
                Some(bus_name) => {
                    audio.play_cue_seeded_at_with_bus(req.cue_or_sound, req.seed, pos, &emitter, bus_name)?
                }
                None => audio.play_cue_seeded_at(req.cue_or_sound, req.seed, pos, &emitter)?,
            },
            None => audio.play_cue_seeded_flat_with_bus(req.cue_or_sound, req.seed, volume_db, pitch, bus)?,
        };
        return Ok(SimPlayOutcome {
            started: voice.is_some(),
            voice,
            used_cue: true,
        });
    }

    if let Some(cue) = cues.and_then(|bank| bank.by_name(req.cue_or_sound))
        && !cue.entries.is_empty()
    {
        let mut selector = CueSelector::new(cue);
        let mut rng = Rng::with_stream(req.seed, 0x51A7_C0DE);
        let idx = selector.pick(&mut rng);
        if let Some(entry) = cue.entries.get(idx) {
            let mut params = PlaybackParams {
                volume_db: cue.volume_db,
                pitch: 1.0,
                bus: cue.bus.clone(),
                ..PlaybackParams::default()
            };
            selector.vary(&mut params, &mut rng);
            params.volume_db += volume_db;
            params.pitch *= pitch;
            if !req.bus.is_empty() {
                params.bus = Some(req.bus.to_owned());
            }
            let voice = match req.position {
                Some(pos) => audio.start_asset_at(&entry.asset, params, pos, &emitter)?,
                None => Some(audio.start_asset(&entry.asset, params)?),
            };
            return Ok(SimPlayOutcome {
                started: voice.is_some(),
                voice,
                used_cue: true,
            });
        }
    }

    if let Some(asset) = sounds.and_then(|bank| bank.by_name(req.cue_or_sound)) {
        let params = PlaybackParams {
            volume_db,
            pitch,
            bus: (!req.bus.is_empty()).then(|| req.bus.to_owned()),
            ..PlaybackParams::default()
        };
        let voice = match req.position {
            Some(pos) => audio.start_asset_at(asset, params, pos, &emitter)?,
            None => Some(audio.start_asset(asset, params)?),
        };
        return Ok(SimPlayOutcome {
            started: voice.is_some(),
            voice,
            used_cue: false,
        });
    }

    Ok(SimPlayOutcome::default())
}

/// Starts a continuous spatial looping voice for a sound or cue name.
///
/// # Errors
/// Returns [`AudioError`] if the mixer rejects the playback request.
pub fn start_sim_loop(
    audio: &mut Audio,
    cues: Option<&CueAssets>,
    sounds: Option<&SoundAssets>,
    req: &SimCuePlayRequest<'_>,
) -> Result<Option<SoundInstanceId>, AudioError> {
    if req.cue_or_sound.is_empty() {
        return Ok(None);
    }
    let asset = if let Some(asset) = sounds.and_then(|bank| bank.by_name(req.cue_or_sound)) {
        Some(asset.clone())
    } else if let Some(cue) = cues.and_then(|bank| bank.by_name(req.cue_or_sound))
        && !cue.entries.is_empty()
    {
        let mut selector = CueSelector::new(cue);
        let mut rng = Rng::with_stream(req.seed, 0x100B_5EED);
        let idx = selector.pick(&mut rng);
        cue.entries.get(idx).map(|entry| entry.asset.clone())
    } else {
        None
    };
    let Some(asset) = asset else {
        return Ok(None);
    };
    let volume_db = if req.volume_db.is_finite() {
        req.volume_db
    } else {
        0.0
    };
    let pitch = if req.pitch.is_finite() && req.pitch > 0.0 {
        req.pitch
    } else {
        1.0
    };
    let params = PlaybackParams {
        volume_db,
        pitch,
        loop_region: Some(LoopRegion {
            start_secs: 0.0,
            end_secs: None,
        }),
        bus: (!req.bus.is_empty()).then(|| req.bus.to_owned()),
        ..PlaybackParams::default()
    };
    let emitter = spatial_emitter(
        req.bus,
        0.0,
        1.0,
        req.min_distance,
        req.max_distance,
        req.rolloff.clone(),
    );
    match req.position {
        Some(pos) => audio.start_asset_at(&asset, params, pos, &emitter),
        None => Ok(Some(audio.start_asset(&asset, params)?)),
    }
}

fn spatial_emitter(
    bus: &str,
    volume_db: f32,
    pitch: f32,
    min_distance: f32,
    max_distance: f32,
    rolloff: RolloffCurve,
) -> AudioEmitter {
    let min_d = if min_distance.is_finite() && min_distance > 0.0 {
        min_distance
    } else {
        1.0
    };
    let max_d = if max_distance.is_finite() && max_distance >= min_d {
        max_distance
    } else {
        (min_d * 10.0).max(50.0)
    };
    AudioEmitter {
        autoplay: false,
        looping: false,
        volume_db,
        pitch,
        min_distance: min_d,
        max_distance: max_d,
        rolloff,
        air_absorption: true,
        bus: (!bus.is_empty()).then(|| bus.to_owned()),
        ..AudioEmitter::default()
    }
}

pub(crate) fn check_finite_range(
    value: f32,
    min: f32,
    max: f32,
    field: &'static str,
) -> Result<(), SimSoundError> {
    if !value.is_finite() || value < min || value > max {
        return Err(SimSoundError::Value(field));
    }
    Ok(())
}

pub(crate) fn check_pitch_range(range: (f32, f32), field: &'static str) -> Result<(), SimSoundError> {
    if !range.0.is_finite() || !range.1.is_finite() || range.0 <= 0.0 || range.1 < range.0 || range.1 > 8.0 {
        return Err(SimSoundError::Value(field));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poisson_ticker_is_deterministic_and_silent_at_zero_rate() {
        let mut a = PoissonTicker::new(42, 7);
        let mut b = PoissonTicker::new(42, 7);
        let mut seq_a = Vec::new();
        let mut seq_b = Vec::new();
        for step in 0..300u64 {
            let rate = if step < 150 { 4.0 } else { 0.0 };
            let ca = a.step(rate, 1.0 / 60.0, 4);
            let cb = b.step(rate, 1.0 / 60.0, 4);
            assert_eq!(ca, cb, "step {step}");
            if step >= 150 {
                assert_eq!(ca, 0, "zero rate emits nothing");
            }
            if ca > 0 {
                seq_a.push((step, ca));
                seq_b.push((step, cb));
            }
        }
        assert_eq!(seq_a, seq_b);
        assert!(!seq_a.is_empty(), "positive rate fires events");
    }

    #[test]
    fn poisson_ticker_empirical_rate_matches_target() {
        let mut ticker = PoissonTicker::new(1234, 99);
        let rate = 5.0;
        let dt = 1.0 / 60.0;
        let steps = 60 * 200; // 200 seconds -> expected 1000 events
        let mut total = 0u32;
        for _ in 0..steps {
            total += ticker.step(rate, dt, 8);
        }
        let expected = rate * dt * steps as f64;
        let rel_err = ((f64::from(total) - expected) / expected).abs();
        assert!(
            rel_err < 0.10,
            "empirical total {total} should match expected {expected} within 10% (err {rel_err:.3})"
        );
    }

    #[test]
    fn poisson_ticker_handles_nan_and_negative_inputs() {
        let mut ticker = PoissonTicker::new(1, 1);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -5.0, 0.0] {
            assert_eq!(ticker.step(bad, 1.0 / 60.0, 4), 0);
            assert_eq!(ticker.step(5.0, bad, 4), 0);
        }
        assert_eq!(ticker.hazard(), 0.0);
    }
}
