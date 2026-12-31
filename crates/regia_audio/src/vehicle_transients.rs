// SPDX-License-Identifier: MPL-2.0
//! The transient parts of vehicle audio (`docs/specs/16-audio.md` § 3f, `.vehicleaudio.ron` v2):
//! boost, the throttle lift, the crackle after it and the blow-off.
//!
//! This file holds the format structs of the v2 features and the two small state machines the model
//! in `vehicle_audio` drives: the lift detector and the crackle. Both are pure fixed-step code: the
//! crackle draws from an [`Rng`] seeded by the definition's seed and the number of the lift, so equal
//! inputs stepped equally give equal pops.
//!
//! The behavior (a lift arms on throttle and fires on its release, a pop density that dies away after
//! the lift, a vent whose level follows the boost held, boost that lags load and engine speed) is an
//! idea taken from the open-source engine synthesizer named in `docs/provenance.md`; the code and the
//! numbers here are our own.

use regia_core::math::Rng;
use serde::{Deserialize, Serialize};

use crate::rate_trigger::RateTriggerSettings;
use crate::vehicle_audio::{VehicleEmitterSlot, one_pole_coefficient};

/// Most sounds a [`CrackleSoundDef`] picks its pops from.
pub const MAX_CRACKLE_SOUNDS: usize = 8;

/// Most rate-of-change triggers one definition may have.
pub const MAX_RATE_TRIGGERS: usize = 8;

/// The inputs a vehicle's [`RateTriggerDef`] can watch. `speed` is the chassis speed without its
/// sign; `boost` is the smoothed boost.
pub const VEHICLE_RATE_INPUTS: [&str; 5] = ["throttle", "rpm", "engine_torque", "speed", "boost"];

/// How the boost value spools. Boost runs 0..1; the turbo layer, the blow-off and a `boost` rate
/// trigger use it.
///
/// Its target is the game's own value when it has one (`VehicleAudioInputs::boost`), else the engine
/// load times a smooth ramp over the engine speeds `from_rpm..full_rpm`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoostDef {
    /// Time constant while boost builds, seconds.
    #[serde(default = "default_spool_up")]
    pub spool_up_secs: f32,
    /// Time constant while boost falls, seconds.
    #[serde(default = "default_spool_down")]
    pub spool_down_secs: f32,
    /// Below this engine speed there is no derived boost.
    #[serde(default = "default_boost_from")]
    pub from_rpm: f32,
    /// From this engine speed on, full load gives full derived boost (> `from_rpm`).
    #[serde(default = "default_boost_full")]
    pub full_rpm: f32,
}

impl Default for BoostDef {
    fn default() -> Self {
        Self {
            spool_up_secs: default_spool_up(),
            spool_down_secs: default_spool_down(),
            from_rpm: default_boost_from(),
            full_rpm: default_boost_full(),
        }
    }
}

fn default_spool_up() -> f32 {
    0.6
}
fn default_spool_down() -> f32 {
    0.25
}
fn default_boost_from() -> f32 {
    1500.0
}
fn default_boost_full() -> f32 {
    3500.0
}

impl BoostDef {
    /// The boost target 0..1 for an engine load (0..1) and speed, when the game gives none.
    #[must_use]
    pub fn derived_target(&self, load: f32, rpm: f32) -> f32 {
        let t = ((rpm - self.from_rpm) / (self.full_rpm - self.from_rpm).max(1.0e-3)).clamp(0.0, 1.0);
        load.clamp(0.0, 1.0) * t * t * (3.0 - 2.0 * t)
    }
}

/// A turbo layer: one loop whose level and pitch follow boost.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurboSoundDef {
    /// The loop sound.
    pub sound: String,
    /// Level by boost, `(boost, dB)` points.
    pub gain_curve: Vec<(f32, f32)>,
    /// Playback pitch ratio by boost, `(boost, ratio)` points.
    #[serde(default = "default_turbo_pitch")]
    pub pitch_curve: Vec<(f32, f32)>,
    /// Where it plays.
    #[serde(default = "default_engine_side")]
    pub slot: VehicleEmitterSlot,
}

pub(crate) fn default_turbo_pitch() -> Vec<(f32, f32)> {
    vec![(0.0, 0.6), (1.0, 1.4)]
}
pub(crate) fn default_engine_side() -> VehicleEmitterSlot {
    VehicleEmitterSlot::Engine
}

/// What counts as a throttle lift: the throttle was at `from` or more, and falls to `to` or less
/// within `within_secs`. The crackle and the blow-off start at a lift.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThrottleLiftDef {
    /// The throttle that arms a lift, 0..1.
    #[serde(default = "default_lift_from")]
    pub from: f32,
    /// The throttle a lift ends at, 0..1 (< `from`).
    #[serde(default = "default_lift_to")]
    pub to: f32,
    /// Longest time from the last moment at `from` to `to`, seconds; a slower release is no lift.
    #[serde(default = "default_lift_within")]
    pub within_secs: f32,
    /// The throttle cut of a gear change counts too (default off: only the driver lifts).
    #[serde(default)]
    pub on_shift: bool,
}

impl Default for ThrottleLiftDef {
    fn default() -> Self {
        Self {
            from: default_lift_from(),
            to: default_lift_to(),
            within_secs: default_lift_within(),
            on_shift: false,
        }
    }
}

fn default_lift_from() -> f32 {
    0.5
}
fn default_lift_to() -> f32 {
    0.15
}
fn default_lift_within() -> f32 {
    0.3
}

/// Pops and crackles after a throttle lift.
///
/// The pops come at random with a density of `rate_hz × (1 − t / fade_secs)²`, `t` being the time
/// since the lift: densest at the lift, none from `fade_secs` on, about `rate_hz × fade_secs / 3`
/// pops in all. Opening the throttle past `lift.to` ends them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CrackleSoundDef {
    /// The one-shot sounds; each pop picks one (1 to [`MAX_CRACKLE_SOUNDS`]).
    pub sounds: Vec<String>,
    /// Level of the loudest pop, dB.
    #[serde(default)]
    pub gain_db: f32,
    /// Each pop is up to this much quieter, dB (≥ 0).
    #[serde(default = "default_crackle_spread")]
    pub level_spread_db: f32,
    /// Pops per second right at the lift (at most one pop per model step).
    #[serde(default = "default_crackle_rate")]
    pub rate_hz: f32,
    /// Time from the lift to the last possible pop, seconds.
    #[serde(default = "default_crackle_fade")]
    pub fade_secs: f32,
    /// No pops below this engine speed.
    #[serde(default = "default_crackle_rpm")]
    pub min_rpm: f32,
    /// Seed of the random pattern. Each lift of a vehicle gets its own pattern from it.
    #[serde(default)]
    pub seed: u64,
    /// Where it plays.
    #[serde(default)]
    pub slot: VehicleEmitterSlot,
}

pub(crate) fn default_crackle_spread() -> f32 {
    9.0
}
pub(crate) fn default_crackle_rate() -> f32 {
    22.0
}
pub(crate) fn default_crackle_fade() -> f32 {
    1.2
}
pub(crate) fn default_crackle_rpm() -> f32 {
    2000.0
}

impl CrackleSoundDef {
    /// The pop density `age` seconds after the lift, pops per second (0 from `fade_secs` on).
    #[must_use]
    pub fn density(&self, age: f32) -> f32 {
        if !(0.0..self.fade_secs).contains(&age) {
            return 0.0;
        }
        let left = 1.0 - age / self.fade_secs;
        self.rate_hz * left * left
    }
}

/// A one-shot when the throttle lifts while the engine holds boost.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlowOffSoundDef {
    /// The one-shot sound.
    pub sound: String,
    /// Level at `full_boost`, dB.
    #[serde(default)]
    pub gain_db: f32,
    /// It needs more boost than this, 0..1.
    #[serde(default = "default_blow_off_min")]
    pub min_boost: f32,
    /// The boost that gives the full level (> `min_boost`).
    #[serde(default = "default_blow_off_full")]
    pub full_boost: f32,
    /// Shortest time between two of them, seconds.
    #[serde(default = "default_blow_off_cooldown")]
    pub cooldown_secs: f32,
    /// Where it plays.
    #[serde(default = "default_engine_side")]
    pub slot: VehicleEmitterSlot,
}

pub(crate) fn default_blow_off_min() -> f32 {
    0.3
}
pub(crate) fn default_blow_off_full() -> f32 {
    1.0
}
pub(crate) fn default_blow_off_cooldown() -> f32 {
    0.4
}

/// A one-shot when a named input starts to rise faster than a set rate
/// ([`RateTrigger`](crate::rate_trigger::RateTrigger)).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RateTriggerDef {
    /// The input, one of [`VEHICLE_RATE_INPUTS`].
    pub input: String,
    /// The one-shot sound.
    pub sound: String,
    /// Level of the strongest hit, dB.
    #[serde(default)]
    pub gain_db: f32,
    /// It fires when the input starts to rise faster than this, input units per second (> 0).
    pub rate_per_sec: f32,
    /// The rate that gives the full level (> `rate_per_sec`); 0: every hit plays at `gain_db`.
    #[serde(default)]
    pub full_rate_per_sec: f32,
    /// Smoothing of the input before its slope is taken, seconds.
    #[serde(default = "default_rate_window")]
    pub window_secs: f32,
    /// Shortest time between two hits, seconds.
    #[serde(default = "default_rate_cooldown")]
    pub cooldown_secs: f32,
    /// Where it plays.
    #[serde(default = "default_engine_side")]
    pub slot: VehicleEmitterSlot,
}

/// Default [`RateTriggerDef::window_secs`]: long enough to bridge an input sampled at 30 Hz.
pub(crate) fn default_rate_window() -> f32 {
    0.04
}
pub(crate) fn default_rate_cooldown() -> f32 {
    0.5
}

impl RateTriggerDef {
    /// The trigger's settings without its sound.
    #[must_use]
    pub fn settings(&self) -> RateTriggerSettings {
        RateTriggerSettings {
            rate_per_sec: self.rate_per_sec,
            full_rate_per_sec: self.full_rate_per_sec,
            window_secs: self.window_secs,
            cooldown_secs: self.cooldown_secs,
        }
    }
}

/// Level of a hit of `strength` 0..1 as a share of its full level (the weakest hit is a quarter).
pub(crate) fn hit_level(strength: f32) -> f32 {
    0.25 + 0.75 * strength.clamp(0.0, 1.0)
}

/// Finds throttle lifts in the throttle of each step.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct LiftDetector {
    armed: bool,
    since_armed: f32,
}

impl LiftDetector {
    /// Forgets that the throttle was open.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// One step. Returns whether the throttle lifted at this step.
    pub(crate) fn step(&mut self, def: &ThrottleLiftDef, throttle: f32, dt: f32) -> bool {
        if throttle >= def.from {
            self.armed = true;
            self.since_armed = 0.0;
            return false;
        }
        if !self.armed {
            return false;
        }
        self.since_armed += dt;
        if self.since_armed > def.within_secs {
            self.armed = false;
            return false;
        }
        if throttle <= def.to {
            self.armed = false;
            return true;
        }
        false
    }
}

/// One pop the crackle asks for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Pop {
    /// Index into [`CrackleSoundDef::sounds`].
    pub(crate) sound: usize,
    /// Level relative to [`CrackleSoundDef::gain_db`], dB (≤ 0).
    pub(crate) level_db: f32,
}

/// The crackle after one lift.
#[derive(Clone, Debug, Default)]
pub(crate) struct Crackle {
    /// Seconds since the lift and the lift's random stream; `None` while quiet.
    running: Option<(f32, Rng)>,
}

impl Crackle {
    /// Starts the pattern of lift number `lift`, replacing one that still runs.
    pub(crate) fn start(&mut self, def: &CrackleSoundDef, lift: u64) {
        self.running = Some((0.0, Rng::with_stream(def.seed, lift)));
    }

    pub(crate) fn stop(&mut self) {
        self.running = None;
    }

    /// Seconds since the lift while pops are still possible.
    pub(crate) fn age(&self) -> Option<f32> {
        self.running.as_ref().map(|(age, _)| *age)
    }

    /// One step. The three draws are made whether or not a pop comes, so an engine that drops
    /// below `min_rpm` for a while does not change the rest of the pattern.
    pub(crate) fn step(&mut self, def: &CrackleSoundDef, rpm: f32, dt: f32) -> Option<Pop> {
        let (age, rng) = self.running.as_mut()?;
        let density = def.density(*age);
        *age += dt;
        let (chance, pick, level) = (rng.f32(), rng.f32(), rng.f32());
        if *age >= def.fade_secs {
            self.running = None;
        }
        // Pops that arrive independently at `density` per second: at least one within a step has
        // the probability 1 − e^(−density × dt).
        let pops = density > 0.0 && chance < one_pole_coefficient(1.0 / density, dt);
        (pops && rpm >= def.min_rpm).then(|| Pop {
            sound: ((pick * def.sounds.len() as f32) as usize).min(def.sounds.len().saturating_sub(1)),
            level_db: -level * def.level_spread_db,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DT: f32 = 1.0 / 120.0;

    fn crackle() -> CrackleSoundDef {
        CrackleSoundDef {
            sounds: vec!["a".into(), "b".into(), "c".into()],
            gain_db: 0.0,
            level_spread_db: 9.0,
            rate_hz: 30.0,
            fade_secs: 1.5,
            min_rpm: 2000.0,
            seed: 7,
            slot: VehicleEmitterSlot::Exhaust,
        }
    }

    /// The steps at which lift `lift` pops.
    fn pattern(def: &CrackleSoundDef, lift: u64, rpm: f32) -> Vec<(usize, Pop)> {
        let mut crackle = Crackle::default();
        crackle.start(def, lift);
        (0..600)
            .filter_map(|step| crackle.step(def, rpm, DT).map(|pop| (step, pop)))
            .collect()
    }

    #[test]
    fn a_quick_release_is_a_lift_and_a_slow_one_is_not() {
        let def = ThrottleLiftDef::default();
        let release = |secs: f32| {
            let mut detector = LiftDetector::default();
            detector.step(&def, 1.0, DT);
            (0..240)
                .filter(|&i| detector.step(&def, 1.0 - (i as f32 * DT / secs).min(1.0), DT))
                .count()
        };
        assert_eq!(release(0.05), 1, "one lift, not one per closed step");
        assert_eq!(release(0.5), 1, "0.5 to 0.15 in 0.175 s");
        assert_eq!(release(1.5), 0, "0.5 to 0.15 in 0.525 s is a slow release");
    }

    #[test]
    fn a_lift_needs_an_open_throttle_and_a_closed_end() {
        let def = ThrottleLiftDef::default();
        let mut detector = LiftDetector::default();
        for _ in 0..30 {
            assert!(!detector.step(&def, 0.45, DT), "never armed");
        }
        assert!(!detector.step(&def, 0.0, DT));
        detector.step(&def, 0.9, DT);
        assert!(!detector.step(&def, 0.3, DT), "not closed yet");
        assert!(detector.step(&def, 0.1, DT));
        detector.step(&def, 0.9, DT);
        detector.reset();
        assert!(!detector.step(&def, 0.0, DT), "a reset forgets the open throttle");
    }

    #[test]
    fn the_density_curve_falls_from_the_rate_to_exactly_zero() {
        let def = crackle();
        assert_eq!(def.density(0.0), 30.0);
        assert!(
            (def.density(0.75) - 7.5).abs() < 1.0e-4,
            "a quarter at half the fade"
        );
        assert_eq!(def.density(1.5), 0.0);
        assert_eq!(def.density(9.0), 0.0);
        assert_eq!(def.density(-0.1), 0.0);
        let mut last = f32::INFINITY;
        for i in 0..=150 {
            let density = def.density(i as f32 * 0.01);
            assert!(density < last, "strictly falling at {i}");
            last = density;
        }
    }

    #[test]
    fn pops_thin_out_with_time_and_match_the_curve() {
        let def = crackle();
        let lifts = 400_u64;
        let mut thirds = [0_u32; 3];
        for lift in 0..lifts {
            for (step, _) in pattern(&def, lift, 5000.0) {
                let age = step as f32 * DT;
                assert!(age < def.fade_secs, "no pop from the fade time on");
                thirds[((age / def.fade_secs * 3.0) as usize).min(2)] += 1;
            }
        }
        // The integral of the curve over each third: rate × fade × (19, 7, 1) / 81.
        for (third, share) in thirds.iter().zip([19.0, 7.0, 1.0_f32]) {
            let per_lift = *third as f32 / lifts as f32;
            let expected = def.rate_hz * def.fade_secs * share / 81.0;
            // One pop per step at most loses about density × dt / 2 (12 % at the start).
            assert!(
                (per_lift - expected).abs() < expected * 0.15 + 0.08,
                "{per_lift} pops per lift, expected about {expected}"
            );
        }
    }

    #[test]
    fn the_pattern_depends_on_the_seed_and_the_lift_only() {
        let def = crackle();
        let first = pattern(&def, 1, 5000.0);
        assert!(!first.is_empty());
        assert_eq!(first, pattern(&def, 1, 5000.0));
        assert_ne!(first, pattern(&def, 2, 5000.0), "every lift sounds different");
        assert_ne!(
            first,
            pattern(
                &CrackleSoundDef {
                    seed: 8,
                    ..def.clone()
                },
                1,
                5000.0
            )
        );
        for (_, pop) in &first {
            assert!(pop.sound < 3);
            assert!((-9.0..=0.0).contains(&pop.level_db));
        }
    }

    #[test]
    fn a_low_engine_speed_mutes_pops_without_moving_the_later_ones() {
        let def = crackle();
        assert!(pattern(&def, 1, 1999.0).is_empty());
        let mut crackle = Crackle::default();
        crackle.start(&def, 1);
        let late: Vec<_> = (0..600)
            .filter_map(|step| {
                let rpm = if step < 20 { 1000.0 } else { 5000.0 };
                crackle.step(&def, rpm, DT).map(|pop| (step, pop))
            })
            .collect();
        let full: Vec<_> = pattern(&def, 1, 5000.0)
            .into_iter()
            .filter(|(step, _)| *step >= 20)
            .collect();
        assert_eq!(late, full);
    }

    #[test]
    fn derived_boost_needs_load_and_engine_speed() {
        let def = BoostDef::default();
        assert_eq!(def.derived_target(1.0, 1000.0), 0.0);
        assert_eq!(def.derived_target(1.0, 3500.0), 1.0);
        assert_eq!(def.derived_target(0.0, 6000.0), 0.0);
        assert!((def.derived_target(1.0, 2500.0) - 0.5).abs() < 1.0e-5);
        assert!((def.derived_target(0.5, 6000.0) - 0.5).abs() < 1.0e-6);
    }
}
