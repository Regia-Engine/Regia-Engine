// SPDX-License-Identifier: MPL-2.0
//! A one-shot trigger on how fast a value rises (ADR-3271's follow-up, `docs/specs/16-audio.md` § 3f).
//!
//! [`RateTrigger`] watches one named input (a throttle, an engine speed, a boost value, a hover
//! drive's thrust) and says when it starts to rise faster than a set rate. It knows nothing about
//! vehicles, so any sound code can use it.
//!
//! The rate is the slope of the input after a one-pole smoother of [`RateTriggerSettings::window_secs`].
//! A steady ramp reads as its own rate and never as more, whatever the step length; a jump of `s`
//! reads as about `s / window_secs`, so an input that is sampled less often than the trigger steps
//! (a 60 Hz stick under a 120 Hz model) does not read as twice its rate. With a window of 0 the rate
//! is the plain difference between two steps.

use crate::vehicle_audio::one_pole_coefficient;

/// Longest [`RateTriggerSettings::window_secs`] a definition may set.
pub const MAX_RATE_WINDOW_SECS: f32 = 1.0;

/// Longest [`RateTriggerSettings::cooldown_secs`] a definition may set.
pub const MAX_RATE_COOLDOWN_SECS: f32 = 60.0;

/// What a [`RateTrigger`] reacts to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateTriggerSettings {
    /// It fires when the input starts to rise faster than this, input units per second (> 0).
    pub rate_per_sec: f32,
    /// The rate that gives full strength; 0 gives every hit full strength. Otherwise above
    /// `rate_per_sec`.
    pub full_rate_per_sec: f32,
    /// Smoothing of the input before its slope is taken, seconds (0 = none).
    pub window_secs: f32,
    /// Shortest time between two hits, seconds.
    pub cooldown_secs: f32,
}

impl RateTriggerSettings {
    /// The first setting that is out of range, as its field name and the reason.
    pub fn check(&self) -> Result<(), (&'static str, String)> {
        if !(self.rate_per_sec.is_finite() && self.rate_per_sec > 0.0) {
            return Err(("rate_per_sec", format!("{} must be above 0", self.rate_per_sec)));
        }
        let full = self.full_rate_per_sec;
        if !(full.is_finite() && (full == 0.0 || full > self.rate_per_sec)) {
            return Err((
                "full_rate_per_sec",
                format!("{full} must be 0 or above rate_per_sec"),
            ));
        }
        if !(0.0..=MAX_RATE_WINDOW_SECS).contains(&self.window_secs) {
            return Err((
                "window_secs",
                format!("{} is outside 0..={MAX_RATE_WINDOW_SECS}", self.window_secs),
            ));
        }
        if !(0.0..=MAX_RATE_COOLDOWN_SECS).contains(&self.cooldown_secs) {
            return Err((
                "cooldown_secs",
                format!("{} is outside 0..={MAX_RATE_COOLDOWN_SECS}", self.cooldown_secs),
            ));
        }
        Ok(())
    }
}

/// The running state of one rate-of-change trigger. Allocates nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateTrigger {
    settings: RateTriggerSettings,
    /// The smoothed input; `None` until the first finite value.
    smoothed: Option<f32>,
    /// The last measured rate.
    rate: f32,
    /// The input was already rising faster than the threshold on the previous step.
    above: bool,
    cooldown_left: f32,
    fired: u64,
    cached_dt: f32,
    coefficient: f32,
}

impl RateTrigger {
    /// A trigger at rest. The first value it sees is its starting point and never fires.
    #[must_use]
    pub fn new(settings: RateTriggerSettings) -> Self {
        Self {
            settings,
            smoothed: None,
            rate: 0.0,
            above: false,
            cooldown_left: 0.0,
            fired: 0,
            cached_dt: 0.0,
            coefficient: 1.0,
        }
    }

    /// The settings it was built with.
    #[must_use]
    pub fn settings(&self) -> RateTriggerSettings {
        self.settings
    }

    /// The input's rate of change at the last step, units per second (negative while it falls).
    #[must_use]
    pub fn rate(&self) -> f32 {
        self.rate
    }

    /// How often it has fired.
    #[must_use]
    pub fn fired(&self) -> u64 {
        self.fired
    }

    /// Seconds until it can fire again (0 when it is ready).
    #[must_use]
    pub fn cooldown_left(&self) -> f32 {
        self.cooldown_left
    }

    /// Takes `value` as the new starting point without firing. The cooldown keeps its state.
    pub fn restart_at(&mut self, value: f32) {
        self.smoothed = value.is_finite().then_some(value);
        self.rate = 0.0;
        self.above = false;
    }

    /// Lets `dt` seconds pass without looking at the input (it is known to be misleading, such as an
    /// applied throttle during a gear change). Only the cooldown runs.
    pub fn hold(&mut self, dt: f32) {
        if dt.is_finite() && dt > 0.0 {
            self.cooldown_left = (self.cooldown_left - dt).max(0.0);
        }
    }

    /// One fixed step. Returns the hit's strength, 0..1, when the input starts to rise faster than
    /// the threshold and the cooldown is over.
    ///
    /// One fast rise fires once, however long it lasts. A rise that starts during the cooldown is
    /// ignored for good. A value that is not finite, or a `dt` that is not positive, is a
    /// [`hold`](Self::hold).
    pub fn step(&mut self, value: f32, dt: f32) -> Option<f32> {
        self.hold(dt);
        if !value.is_finite() || !dt.is_finite() || dt <= 0.0 {
            return None;
        }
        let Some(last) = self.smoothed else {
            self.restart_at(value);
            return None;
        };
        if self.cached_dt.to_bits() != dt.to_bits() {
            self.cached_dt = dt;
            self.coefficient = one_pole_coefficient(self.settings.window_secs, dt);
        }
        let change = (value - last) * self.coefficient;
        self.smoothed = Some(last + change);
        self.rate = change / dt;
        let above = self.rate > self.settings.rate_per_sec;
        let starts = above && !self.above;
        self.above = above;
        if !starts || self.cooldown_left > 0.0 {
            return None;
        }
        self.cooldown_left = self.settings.cooldown_secs;
        self.fired += 1;
        let RateTriggerSettings {
            rate_per_sec,
            full_rate_per_sec,
            ..
        } = self.settings;
        if full_rate_per_sec > rate_per_sec {
            Some(((self.rate - rate_per_sec) / (full_rate_per_sec - rate_per_sec)).clamp(0.0, 1.0))
        } else {
            Some(1.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DT: f32 = 1.0 / 120.0;

    fn settings() -> RateTriggerSettings {
        RateTriggerSettings {
            rate_per_sec: 4.0,
            full_rate_per_sec: 0.0,
            window_secs: 0.04,
            cooldown_secs: 0.5,
        }
    }

    /// Ramps from 0 at `rate` per second up to 1, then holds; returns the steps that fired.
    fn ramp(trigger: &mut RateTrigger, rate: f32, steps: usize) -> Vec<(usize, f32)> {
        let mut hits = Vec::new();
        for step in 0..steps {
            if let Some(strength) = trigger.step((rate * step as f32 * DT).min(1.0), DT) {
                hits.push((step, strength));
            }
        }
        hits
    }

    #[test]
    fn a_fast_rise_fires_once_and_a_slow_one_never() {
        let mut trigger = RateTrigger::new(settings());
        assert_eq!(ramp(&mut trigger, 12.0, 240).len(), 1);
        assert_eq!(trigger.fired(), 1);
        for rate in [0.5, 2.0, 3.9] {
            let mut trigger = RateTrigger::new(settings());
            assert!(
                ramp(&mut trigger, rate, 600).is_empty(),
                "a ramp of {rate}/s is below 4/s"
            );
        }
    }

    #[test]
    fn a_ramp_reads_as_its_own_rate_at_any_step_length() {
        for dt in [1.0 / 30.0, 1.0 / 60.0, 1.0 / 120.0, 1.0 / 240.0_f32] {
            let mut trigger = RateTrigger::new(settings());
            let mut most = 0.0_f32;
            for step in 0..(1.0 / dt) as usize {
                trigger.step(3.0 * step as f32 * dt, dt);
                most = most.max(trigger.rate());
            }
            assert!((most - 3.0).abs() < 0.01, "dt {dt}: a 3/s ramp read as {most}/s");
        }
    }

    #[test]
    fn an_input_sampled_every_other_step_does_not_read_as_twice_its_rate() {
        // 3/s, new value every second step: the plain difference would alternate 0/s and 6/s.
        let mut trigger = RateTrigger::new(settings());
        for step in 0..240_usize {
            assert_eq!(
                trigger.step(3.0 * (step / 2) as f32 * 2.0 * DT, DT),
                None,
                "step {step}"
            );
        }
        let mut plain = RateTrigger::new(RateTriggerSettings {
            window_secs: 0.0,
            ..settings()
        });
        assert!((0..240_usize).any(|step| plain.step(3.0 * (step / 2) as f32 * 2.0 * DT, DT).is_some()));
    }

    #[test]
    fn falling_and_the_first_value_never_fire() {
        let mut trigger = RateTrigger::new(settings());
        assert_eq!(
            trigger.step(1.0, DT),
            None,
            "the first value is the starting point"
        );
        for _ in 0..60 {
            assert_eq!(trigger.step(0.0, DT), None);
        }
        assert!(trigger.rate() <= 0.0);
        trigger.restart_at(1.0);
        assert_eq!(trigger.step(1.0, DT), None, "a restart is not a rise");
    }

    #[test]
    fn the_cooldown_swallows_a_second_punch_and_then_ends() {
        let mut trigger = RateTrigger::new(settings());
        let mut hits = Vec::new();
        // A square wave: the throttle is punched every 0.2 s, against a cooldown of 0.5 s.
        for step in 0..240_usize {
            let value = if (step / 12) % 2 == 1 { 1.0 } else { 0.0 };
            if trigger.step(value, DT).is_some() {
                hits.push(step);
            }
        }
        // Punches start at 12, 36, 60, 84, ...; 0.5 s is 60 steps, so 36 and 60 are swallowed.
        assert_eq!(hits, [12, 84, 156, 228]);
        assert_eq!(trigger.fired(), 4);
    }

    #[test]
    fn strength_follows_the_rate_between_the_two_thresholds() {
        let graded = RateTriggerSettings {
            full_rate_per_sec: 24.0,
            window_secs: 0.0,
            ..settings()
        };
        let hit = |jump: f32| {
            let mut trigger = RateTrigger::new(graded);
            trigger.step(0.0, DT);
            trigger.step(jump, DT)
        };
        assert_eq!(hit(4.0 * DT * 0.99), None);
        let half = hit(14.0 * DT).expect("above the threshold");
        assert!((half - 0.5).abs() < 1.0e-3, "{half}");
        assert_eq!(hit(1.0), Some(1.0), "clamped at full strength");
    }

    #[test]
    fn a_held_input_and_bad_numbers_do_not_fire() {
        let mut trigger = RateTrigger::new(settings());
        trigger.step(0.2, DT);
        trigger.hold(DT);
        assert_eq!(trigger.step(f32::NAN, DT), None);
        assert_eq!(trigger.step(1.0, 0.0), None);
        assert_eq!(trigger.step(1.0, f32::NAN), None);
        assert_eq!(
            trigger.step(0.2, DT),
            None,
            "the value before the bad ones still counts"
        );
        assert!(trigger.step(1.0, DT).is_some());
    }

    #[test]
    fn settings_out_of_range_are_named() {
        assert_eq!(settings().check(), Ok(()));
        let field = |s: RateTriggerSettings| s.check().expect_err("out of range").0;
        assert_eq!(
            field(RateTriggerSettings {
                rate_per_sec: 0.0,
                ..settings()
            }),
            "rate_per_sec"
        );
        assert_eq!(
            field(RateTriggerSettings {
                rate_per_sec: f32::NAN,
                ..settings()
            }),
            "rate_per_sec"
        );
        assert_eq!(
            field(RateTriggerSettings {
                full_rate_per_sec: 3.0,
                ..settings()
            }),
            "full_rate_per_sec"
        );
        assert_eq!(
            field(RateTriggerSettings {
                window_secs: 2.0,
                ..settings()
            }),
            "window_secs"
        );
        assert_eq!(
            field(RateTriggerSettings {
                cooldown_secs: -1.0,
                ..settings()
            }),
            "cooldown_secs"
        );
    }
}
