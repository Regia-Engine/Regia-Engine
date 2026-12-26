// SPDX-License-Identifier: MPL-2.0
//! Cooling-metal tick emitter (ADR-15931): exponential thermal decay with a time constant and
//! deterministic random tick timing whose rate and pitch fall as temperature drops, stopping when
//! cool.
//!
//! Thermal decay follows Newton's law of cooling (lumped-capacitance model; Newton 1701,
//! Incropera et al., *Fundamentals of Heat and Mass Transfer*, § 5.1):
//! `T(t + dt) = T_amb + (T(t) - T_amb) * exp(-dt / tau)`.
//! Tick arrival times follow a nonhomogeneous Poisson process ([`PoissonTicker`]) whose rate
//! `λ(T)` falls monotonically with excess temperature above `stop_temp_c` and drops to `0` at or
//! below `stop_temp_c`.

use regia_core::math::{Vec3, det_exp_f64, det_powf_f64};
use serde::{Deserialize, Serialize};

use crate::audio::Audio;
use crate::bus::MUTE_DB;
use crate::cue::cue_event_seed;
use crate::cues::CueAssets;
use crate::error::AudioError;
use crate::sounds::SoundAssets;
use crate::spatial::RolloffCurve;

use super::{PoissonTicker, SimCuePlayRequest, SimSoundError, check_finite_range, play_sim_cue};

/// Advances temperature over `dt_s` seconds under Newton's law of cooling with time constant
/// `time_constant_s` toward `ambient_temp_c`.
///
/// Uses `det_exp_f64` for bit-exact cross-platform decay. Non-positive `dt_s` or non-finite
/// inputs leave `temperature_c` unchanged (falling back to `ambient_temp_c` if non-finite).
#[must_use]
pub fn cool_temperature(temperature_c: f32, ambient_temp_c: f32, time_constant_s: f32, dt_s: f64) -> f32 {
    let amb = if ambient_temp_c.is_finite() {
        f64::from(ambient_temp_c)
    } else {
        20.0
    };
    if !temperature_c.is_finite() {
        return amb as f32;
    }
    if !dt_s.is_finite() || dt_s <= 0.0 || !time_constant_s.is_finite() || time_constant_s <= 0.0 {
        return temperature_c;
    }
    let excess = f64::from(temperature_c) - amb;
    let decay = det_exp_f64(-dt_s / f64::from(time_constant_s));
    (amb + excess * decay) as f32
}

/// Data-driven specification for a cooling-metal tick emitter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoolingTickSpec {
    /// Cue or sound name played on each tick.
    pub cue: String,
    /// Audio bus name (default `"World"`).
    pub bus: String,
    /// Full-volume inner spatial distance, metres.
    pub min_distance: f32,
    /// Maximum audible spatial distance, metres.
    pub max_distance: f32,
    /// Distance attenuation curve.
    pub rolloff: RolloffCurve,
    /// Surrounding ambient temperature the metal cools toward, °C.
    pub ambient_temp_c: f32,
    /// Temperature at or below which ticks stop completely, °C (must be `>= ambient_temp_c`).
    pub stop_temp_c: f32,
    /// Hot reference temperature corresponding to normalized heat `1.0`, °C (`> stop_temp_c`).
    pub reference_temp_c: f32,
    /// Exponential cooling time constant `τ`, seconds (`T - T_amb` falls by `1/e` every `τ` s).
    pub time_constant_s: f32,
    /// Tick rate just above `stop_temp_c`, ticks/s.
    pub min_rate_hz: f32,
    /// Tick rate at `reference_temp_c`, ticks/s.
    pub max_rate_hz: f32,
    /// Hard upper cap on tick rate when hotter than `reference_temp_c`, ticks/s.
    pub rate_cap_hz: f32,
    /// Power-law exponent shaping how quickly tick rate falls with normalized heat.
    pub rate_exponent: f32,
    /// Pitch ratio just above `stop_temp_c`.
    pub min_pitch: f32,
    /// Pitch ratio at `reference_temp_c` (higher when hot, falls as metal cools).
    pub max_pitch: f32,
    /// Hard upper cap on pitch ratio when hotter than `reference_temp_c`.
    pub pitch_cap: f32,
    /// Power-law exponent shaping pitch falloff with normalized heat.
    pub pitch_exponent: f32,
    /// Random per-tick pitch jitter fraction (`0.04` = ±4 %).
    pub pitch_jitter: f32,
    /// Tick playback level at `reference_temp_c`, dB.
    pub volume_db: f32,
    /// Additional level attenuation as normalized heat drops from `1.0` to `0.0`, dB.
    pub cool_level_drop_db: f32,
    /// Maximum ticks allowed to fire on a single fixed step.
    pub max_ticks_per_step: u32,
}

impl Default for CoolingTickSpec {
    fn default() -> Self {
        Self {
            cue: "metal_cool_tick".into(),
            bus: "World".into(),
            min_distance: 1.5,
            max_distance: 45.0,
            rolloff: RolloffCurve::Log { db_per_doubling: 6.0 },
            ambient_temp_c: 20.0,
            stop_temp_c: 55.0,
            reference_temp_c: 500.0,
            time_constant_s: 45.0,
            min_rate_hz: 0.15,
            max_rate_hz: 7.5,
            rate_cap_hz: 18.0,
            rate_exponent: 1.35,
            min_pitch: 0.72,
            max_pitch: 1.45,
            pitch_cap: 1.85,
            pitch_exponent: 0.85,
            pitch_jitter: 0.04,
            volume_db: -6.0,
            cool_level_drop_db: 10.0,
            max_ticks_per_step: 4,
        }
    }
}

impl CoolingTickSpec {
    /// Checks every numeric range and required field name.
    ///
    /// # Errors
    /// Returns [`SimSoundError`] when a field is out of range, non-finite, or inconsistent.
    pub fn validate(&self) -> Result<(), SimSoundError> {
        if self.bus.trim().is_empty() {
            return Err(SimSoundError::EmptyName("cooling.bus"));
        }
        check_finite_range(self.min_distance, 0.01, 10_000.0, "cooling.min_distance")?;
        check_finite_range(
            self.max_distance,
            self.min_distance,
            100_000.0,
            "cooling.max_distance",
        )?;
        check_finite_range(self.ambient_temp_c, -273.15, 2_000.0, "cooling.ambient_temp_c")?;
        check_finite_range(
            self.stop_temp_c,
            self.ambient_temp_c,
            5_000.0,
            "cooling.stop_temp_c",
        )?;
        if !self.reference_temp_c.is_finite()
            || self.reference_temp_c <= self.stop_temp_c
            || self.reference_temp_c > 10_000.0
        {
            return Err(SimSoundError::Value("cooling.reference_temp_c"));
        }
        check_finite_range(self.time_constant_s, 0.05, 86_400.0, "cooling.time_constant_s")?;
        check_finite_range(self.min_rate_hz, 0.0, 100.0, "cooling.min_rate_hz")?;
        check_finite_range(self.max_rate_hz, self.min_rate_hz, 200.0, "cooling.max_rate_hz")?;
        check_finite_range(self.rate_cap_hz, self.max_rate_hz, 400.0, "cooling.rate_cap_hz")?;
        check_finite_range(self.rate_exponent, 0.05, 4.0, "cooling.rate_exponent")?;
        check_finite_range(self.min_pitch, 0.1, 4.0, "cooling.min_pitch")?;
        check_finite_range(self.max_pitch, self.min_pitch, 6.0, "cooling.max_pitch")?;
        check_finite_range(self.pitch_cap, self.max_pitch, 8.0, "cooling.pitch_cap")?;
        check_finite_range(self.pitch_exponent, 0.05, 4.0, "cooling.pitch_exponent")?;
        check_finite_range(self.pitch_jitter, 0.0, 0.5, "cooling.pitch_jitter")?;
        check_finite_range(self.volume_db, -100.0, 12.0, "cooling.volume_db")?;
        check_finite_range(self.cool_level_drop_db, 0.0, 60.0, "cooling.cool_level_drop_db")?;
        if self.max_ticks_per_step > 64 {
            return Err(SimSoundError::Value("cooling.max_ticks_per_step"));
        }
        Ok(())
    }

    /// Evaluates tick rate, base pitch, and level for `temperature_c`.
    ///
    /// Pure, NaN-safe, and platform-deterministic. Returns `active = false` and `tick_rate_hz = 0`
    /// whenever `temperature_c <= stop_temp_c` or `temperature_c` is non-finite.
    #[must_use]
    pub fn evaluate(&self, temperature_c: f32) -> CoolingTickEval {
        let stop = if self.stop_temp_c.is_finite() {
            self.stop_temp_c
        } else {
            55.0
        };
        if !temperature_c.is_finite() || temperature_c <= stop {
            return CoolingTickEval {
                active: false,
                temperature_c: if temperature_c.is_finite() {
                    temperature_c
                } else {
                    self.ambient_temp_c
                },
                normalized_heat: 0.0,
                tick_rate_hz: 0.0,
                pitch: self.min_pitch,
                volume_db: MUTE_DB,
            };
        }
        let span = (f64::from(self.reference_temp_c) - f64::from(stop)).max(1.0);
        let heat = ((f64::from(temperature_c) - f64::from(stop)) / span).max(0.0);

        let rate_pow = det_powf_f64(heat, f64::from(self.rate_exponent.max(0.05)));
        let raw_rate = f64::from(self.min_rate_hz.max(0.0))
            + f64::from((self.max_rate_hz - self.min_rate_hz).max(0.0)) * rate_pow;
        let tick_rate_hz = raw_rate.clamp(0.0, f64::from(self.rate_cap_hz.max(self.max_rate_hz))) as f32;

        let pitch_pow = det_powf_f64(heat, f64::from(self.pitch_exponent.max(0.05)));
        let raw_pitch = f64::from(self.min_pitch.max(0.05))
            + f64::from((self.max_pitch - self.min_pitch).max(0.0)) * pitch_pow;
        let pitch = raw_pitch.clamp(
            f64::from(self.min_pitch.max(0.05)),
            f64::from(self.pitch_cap.max(self.max_pitch)),
        ) as f32;

        let clamped_heat = heat.clamp(0.0, 1.0) as f32;
        let volume_db = self.volume_db - self.cool_level_drop_db.max(0.0) * (1.0 - clamped_heat);

        CoolingTickEval {
            active: true,
            temperature_c,
            normalized_heat: heat as f32,
            tick_rate_hz,
            pitch,
            volume_db,
        }
    }
}

/// Pure evaluated state of a cooling-metal emitter at one temperature.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoolingTickEval {
    /// True when `temperature_c > stop_temp_c`.
    pub active: bool,
    /// Current temperature, °C.
    pub temperature_c: f32,
    /// Normalized excess heat above `stop_temp_c` (`0.0` at stop, `1.0` at `reference_temp_c`).
    pub normalized_heat: f32,
    /// Current tick arrival rate, ticks/s (`0.0` when cool).
    pub tick_rate_hz: f32,
    /// Base tick pitch ratio (falls with temperature).
    pub pitch: f32,
    /// Tick level, dB (`MUTE_DB` when cool).
    pub volume_db: f32,
}

/// One discrete cooling-metal tick event emitted on a fixed simulation step.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoolingTickEvent {
    /// Fixed simulation step on which this tick fired.
    pub step: u64,
    /// Temperature at the moment of the tick, °C.
    pub temperature_c: f32,
    /// Deterministic seed for cue variation picking.
    pub seed: u64,
    /// Volume offset / level, dB.
    pub volume_db: f32,
    /// Pitch ratio for this tick.
    pub pitch: f32,
}

/// Output of one fixed step of [`CoolingTickModel`].
#[derive(Clone, Debug, PartialEq)]
pub struct CoolingStepOutput {
    /// Evaluated thermal and acoustic state after this step.
    pub eval: CoolingTickEval,
    /// Discrete ticks triggered on this step.
    pub ticks: Vec<CoolingTickEvent>,
}

/// Stateful deterministic fixed-step model for one cooling-metal tick emitter.
#[derive(Clone, Debug)]
pub struct CoolingTickModel {
    spec: CoolingTickSpec,
    temperature_c: f32,
    auto_cool: bool,
    seed: u64,
    step: u64,
    ticker: PoissonTicker,
    last_eval: CoolingTickEval,
    ticks_fired: u64,
}

impl CoolingTickModel {
    /// Creates a cooling-metal tick model starting at `initial_temp_c` with exponential cooling
    /// enabled (`auto_cool = true`).
    #[must_use]
    pub fn new(spec: CoolingTickSpec, initial_temp_c: f32, seed: u64) -> Self {
        let eval = spec.evaluate(initial_temp_c);
        Self {
            spec,
            temperature_c: initial_temp_c,
            auto_cool: true,
            seed,
            step: 0,
            ticker: PoissonTicker::new(seed, 0xC001_71C4),
            last_eval: eval,
            ticks_fired: 0,
        }
    }

    /// Current specification.
    #[must_use]
    pub fn spec(&self) -> &CoolingTickSpec {
        &self.spec
    }

    /// Replaces the specification.
    pub fn set_spec(&mut self, spec: CoolingTickSpec) {
        self.spec = spec;
    }

    /// Current temperature, °C.
    #[must_use]
    pub fn temperature_c(&self) -> f32 {
        self.temperature_c
    }

    /// Sets the current temperature directly (useful when driven by an external thermal model).
    pub fn set_temperature_c(&mut self, temperature_c: f32) {
        if temperature_c.is_finite() {
            self.temperature_c = temperature_c;
        }
    }

    /// Whether each step automatically applies exponential cooling.
    #[must_use]
    pub fn auto_cool(&self) -> bool {
        self.auto_cool
    }

    /// Enables or disables automatic exponential cooling during [`Self::step_events`].
    pub fn set_auto_cool(&mut self, auto_cool: bool) {
        self.auto_cool = auto_cool;
    }

    /// Most recent thermal and acoustic evaluation.
    #[must_use]
    pub fn eval(&self) -> CoolingTickEval {
        self.last_eval
    }

    /// Total ticks emitted since construction.
    #[must_use]
    pub fn ticks_fired(&self) -> u64 {
        self.ticks_fired
    }

    /// Advances the model by one fixed step `dt_s`, cooling exponentially when `auto_cool` is
    /// enabled and emitting any deterministic Poisson ticks for the step.
    pub fn step_events(&mut self, dt_s: f64) -> CoolingStepOutput {
        self.step = self.step.saturating_add(1);
        if self.auto_cool {
            self.temperature_c = cool_temperature(
                self.temperature_c,
                self.spec.ambient_temp_c,
                self.spec.time_constant_s,
                dt_s,
            );
        }
        let eval = self.spec.evaluate(self.temperature_c);
        self.last_eval = eval;
        if !eval.active {
            return CoolingStepOutput {
                eval,
                ticks: Vec::new(),
            };
        }
        let count = self
            .ticker
            .step(f64::from(eval.tick_rate_hz), dt_s, self.spec.max_ticks_per_step);
        let mut ticks = Vec::with_capacity(count as usize);
        let jitter = self.spec.pitch_jitter.clamp(0.0, 0.5);
        let p_lo = (self.spec.min_pitch * (1.0 - jitter)).max(0.05);
        let p_hi = (self.spec.pitch_cap * (1.0 + jitter)).max(p_lo);
        for k in 0..count {
            let delta = self.ticker.next_signed() * jitter;
            let pitch = (eval.pitch * (1.0 + delta)).clamp(p_lo, p_hi);
            let event_seed = cue_event_seed(
                self.seed ^ u64::from(k).wrapping_mul(0xD1B5_4A32_D192_ED03),
                self.step,
            );
            ticks.push(CoolingTickEvent {
                step: self.step,
                temperature_c: eval.temperature_c,
                seed: event_seed,
                volume_db: eval.volume_db,
                pitch,
            });
        }
        self.ticks_fired = self.ticks_fired.saturating_add(u64::from(count));
        CoolingStepOutput { eval, ticks }
    }

    /// Steps the cooling model and plays any fired tick cues on `audio` at `position`.
    ///
    /// Returns the step output plus how many ticks started an audible voice.
    ///
    /// # Errors
    /// Returns [`AudioError`] if the mixer rejects a playback request.
    pub fn step_audio(
        &mut self,
        audio: &mut Audio,
        cues: Option<&CueAssets>,
        sounds: Option<&SoundAssets>,
        position: Vec3,
        dt_s: f64,
    ) -> Result<(CoolingStepOutput, u32), AudioError> {
        let output = self.step_events(dt_s);
        let mut started = 0u32;
        for tick in &output.ticks {
            let req = SimCuePlayRequest {
                cue_or_sound: &self.spec.cue,
                bus: &self.spec.bus,
                position: Some(position),
                volume_db: tick.volume_db,
                pitch: tick.pitch,
                min_distance: self.spec.min_distance,
                max_distance: self.spec.max_distance,
                rolloff: self.spec.rolloff.clone(),
                seed: tick.seed,
            };
            if play_sim_cue(audio, cues, sounds, &req)?.started {
                started += 1;
            }
        }
        Ok((output, started))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_cooling_matches_newton_time_constant() {
        let t0 = 520.0;
        let amb = 20.0;
        let tau = 10.0;
        // One time constant: excess drops by 1/e.
        let after_one_tau = cool_temperature(t0, amb, tau, 10.0);
        let expected = amb + (t0 - amb) * (-1.0_f64).exp() as f32;
        assert!(
            (after_one_tau - expected).abs() < 1e-4,
            "got {after_one_tau}, expected {expected}"
        );
        // Stepping 600 fixed steps of 1/60 s equals one 10 s step.
        let mut stepped = t0;
        for _ in 0..600 {
            stepped = cool_temperature(stepped, amb, tau, 1.0 / 60.0);
        }
        assert!(
            (stepped - expected).abs() < 1e-3,
            "fixed-step cooling {stepped} vs analytic {expected}"
        );
    }

    #[test]
    fn tick_rate_and_pitch_fall_with_temperature_and_stop_when_cool() {
        let spec = CoolingTickSpec {
            ambient_temp_c: 20.0,
            stop_temp_c: 55.0,
            reference_temp_c: 500.0,
            time_constant_s: 8.0,
            ..CoolingTickSpec::default()
        };
        spec.validate().expect("valid spec");

        let hot = spec.evaluate(500.0);
        let warm = spec.evaluate(250.0);
        let mild = spec.evaluate(100.0);
        let cool = spec.evaluate(55.0);
        let cold = spec.evaluate(25.0);

        assert!(hot.active && warm.active && mild.active);
        assert!(hot.tick_rate_hz > warm.tick_rate_hz);
        assert!(warm.tick_rate_hz > mild.tick_rate_hz);
        assert!(hot.pitch > warm.pitch);
        assert!(warm.pitch > mild.pitch);
        assert!(!cool.active && !cold.active);
        assert_eq!(cool.tick_rate_hz, 0.0);
        assert_eq!(cold.tick_rate_hz, 0.0);

        // Simulate full cool-down over 60 s at 60 Hz: early window ticks more & higher pitched than
        // mid window, and zero ticks occur after cooling below stop_temp_c.
        let mut model = CoolingTickModel::new(spec, 500.0, 42);
        let mut early = Vec::new();
        let mut mid = Vec::new();
        let mut after_cool = Vec::new();
        for step in 0..(60 * 60) {
            let out = model.step_events(1.0 / 60.0);
            if step < 60 * 8 {
                early.extend(out.ticks);
            } else if step < 60 * 20 {
                mid.extend(out.ticks);
            } else if !out.eval.active {
                after_cool.extend(out.ticks);
            }
        }
        assert!(!model.eval().active, "cooled below stop_temp_c");
        assert!(
            early.len() > mid.len(),
            "hot early ticks ({}) should outnumber cooler mid ticks ({})",
            early.len(),
            mid.len()
        );
        let mean_early_pitch = early.iter().map(|t| t.pitch).sum::<f32>() / early.len().max(1) as f32;
        let mean_mid_pitch = mid.iter().map(|t| t.pitch).sum::<f32>() / mid.len().max(1) as f32;
        assert!(
            mean_early_pitch > mean_mid_pitch,
            "hot pitch ({mean_early_pitch}) > cooler pitch ({mean_mid_pitch})"
        );
        assert!(after_cool.is_empty(), "zero ticks after cooling stops");
    }

    #[test]
    fn cooling_ticks_are_deterministic_at_fixed_step() {
        let spec = CoolingTickSpec {
            time_constant_s: 12.0,
            ..CoolingTickSpec::default()
        };
        let mut a = CoolingTickModel::new(spec.clone(), 480.0, 2026);
        let mut b = CoolingTickModel::new(spec, 480.0, 2026);
        let mut ticks_a = Vec::new();
        let mut ticks_b = Vec::new();
        for _ in 0..1200 {
            ticks_a.extend(a.step_events(1.0 / 60.0).ticks);
            ticks_b.extend(b.step_events(1.0 / 60.0).ticks);
        }
        assert_eq!(ticks_a, ticks_b);
        assert!(!ticks_a.is_empty());
    }
}
