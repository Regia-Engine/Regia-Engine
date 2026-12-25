// SPDX-License-Identifier: MPL-2.0
//! Per-connection client-server input delay policy and controller (spec 120 addendum A1,
//! ADR-16447).
//!
//! Client-server prediction stamps captured inputs for tick `T = server_estimate + lead` and
//! streams them unchanged on the wire. When an [`InputDelayPolicy`] is active, the client holds
//! its predicted present at `P = T - d` (`d` ticks behind `T`), so inputs for `(P, T]` wait in
//! the local input history while already in flight to the server. Every reconciliation re-runs
//! `(S, P]` instead of `(S, T]`, cutting `d` simulation steps per rollback at the cost of `d`
//! ticks of local input latency.
//!
//! This module is pure and ECS-free so both the ECS `ClientPrediction` pipeline and the ECS-free
//! [`crate::predict_driver::PredictionDriver`] (and game-owned [`crate::RollbackLog`] loops)
//! share the exact same policy rule and hysteresis state machine.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Upper bound on [`InputDelayPolicy::max_ticks`]: 15 ticks (250 ms at 60 Hz; spec 120 A1).
pub const MAX_INPUT_DELAY_TICKS: u8 = 15;

/// Continuous calm window required before the active input delay steps down by one tick,
/// milliseconds (spec 120 § 9.2 and addendum A1).
pub const INPUT_DELAY_CALM_MS: u64 = 5_000;

/// Why an [`InputDelayPolicy`] is out of range (agent error code `input_delay_out_of_range`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InputDelayError {
    /// `max_ticks` exceeds [`MAX_INPUT_DELAY_TICKS`] (15).
    #[error("input_delay_out_of_range: max_ticks ({found}) exceeds {MAX_INPUT_DELAY_TICKS}")]
    MaxTicksTooLarge {
        /// The rejected `max_ticks` value.
        found: u8,
    },
    /// `min_ticks` is greater than `max_ticks`.
    #[error("input_delay_out_of_range: min_ticks ({min_ticks}) exceeds max_ticks ({max_ticks})")]
    MinExceedsMax {
        /// The rejected `min_ticks` value.
        min_ticks: u8,
        /// The rejected `max_ticks` value.
        max_ticks: u8,
    },
    /// `max_predicted_ticks` was `Some(0)` (must be at least 1 when set).
    #[error("input_delay_out_of_range: max_predicted_ticks must be at least 1 when set")]
    ZeroMaxPredictedTicks,
}

impl InputDelayError {
    /// The stable lowercase agent error code (`input_delay_out_of_range`).
    #[must_use]
    pub const fn code(self) -> &'static str {
        "input_delay_out_of_range"
    }
}

/// Per-connection client-server input delay policy (spec 120 addendum A1, ADR-16447).
///
/// Off by default (`min_ticks = 0`, `max_ticks = 0`, `max_predicted_ticks = None`).
///
/// Given `need_ticks` (ticks from the newest server state to the input stamp tick, approximately
/// `ceil(rtt_ticks) + margin`) and `lead_ticks` (ticks from the server estimate to the stamp
/// tick):
/// - When `max_predicted_ticks` is `Some(cap)`, the uncapped target delay is
///   `clamp(need_ticks.saturating_sub(cap), min_ticks, max_ticks)`.
/// - When `max_predicted_ticks` is `None`, the uncapped target delay is `min_ticks`.
/// - The result is always capped at `lead_ticks.saturating_sub(1)` and at
///   [`MAX_INPUT_DELAY_TICKS`], so the predicted present stays ahead of the server estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InputDelayPolicy {
    /// Lower bound on the input delay in ticks (default 0).
    pub min_ticks: u8,
    /// Upper bound on the input delay in ticks (default 0; at most [`MAX_INPUT_DELAY_TICKS`]).
    pub max_ticks: u8,
    /// Target cap on predicted ticks ahead of the newest server state (`None` uses `min_ticks`).
    /// Must be `Some(n)` with `n >= 1` when set.
    pub max_predicted_ticks: Option<u16>,
}

impl InputDelayPolicy {
    /// Policy with input delay disabled (`min_ticks = 0`, `max_ticks = 0`,
    /// `max_predicted_ticks = None`).
    #[must_use]
    pub const fn off() -> Self {
        Self {
            min_ticks: 0,
            max_ticks: 0,
            max_predicted_ticks: None,
        }
    }

    /// Fixed input delay of `ticks` ticks (still capped by `lead - 1` at runtime).
    #[must_use]
    pub const fn fixed(ticks: u8) -> Self {
        Self {
            min_ticks: ticks,
            max_ticks: ticks,
            max_predicted_ticks: None,
        }
    }

    /// Adaptive policy that caps predicted ticks at `max_predicted_ticks` using up to `max_ticks`
    /// of input delay (with `min_ticks = 0`).
    #[must_use]
    pub const fn adaptive(max_ticks: u8, max_predicted_ticks: u16) -> Self {
        Self {
            min_ticks: 0,
            max_ticks,
            max_predicted_ticks: Some(max_predicted_ticks),
        }
    }

    /// Whether this policy can ever request a non-zero delay.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.max_ticks > 0
    }

    /// Validates range invariants (`max_ticks <= 15`, `min_ticks <= max_ticks`,
    /// `max_predicted_ticks != Some(0)`).
    pub const fn validate(&self) -> Result<(), InputDelayError> {
        if self.max_ticks > MAX_INPUT_DELAY_TICKS {
            return Err(InputDelayError::MaxTicksTooLarge {
                found: self.max_ticks,
            });
        }
        if self.min_ticks > self.max_ticks {
            return Err(InputDelayError::MinExceedsMax {
                min_ticks: self.min_ticks,
                max_ticks: self.max_ticks,
            });
        }
        if matches!(self.max_predicted_ticks, Some(0)) {
            return Err(InputDelayError::ZeroMaxPredictedTicks);
        }
        Ok(())
    }

    /// Pure target delay in ticks for a connection with `need_ticks` (stamp tick minus newest
    /// server tick) and `lead_ticks` (stamp tick minus server tick estimate).
    ///
    /// Safe for any field values (clamps defensively instead of panicking on unvalidated structs).
    #[must_use]
    pub fn target_delay(&self, need_ticks: u16, lead_ticks: u16) -> u8 {
        let max_d = self.max_ticks.min(MAX_INPUT_DELAY_TICKS);
        let min_d = self.min_ticks.min(max_d);
        let raw = match self.max_predicted_ticks {
            Some(cap) => {
                let cap = cap.max(1);
                let excess = need_ticks.saturating_sub(cap);
                let excess_u8 = u8::try_from(excess).unwrap_or(u8::MAX);
                excess_u8.clamp(min_d, max_d)
            }
            None => min_d,
        };
        let lead_cap = u8::try_from(lead_ticks.saturating_sub(1)).unwrap_or(u8::MAX);
        raw.min(lead_cap).min(MAX_INPUT_DELAY_TICKS)
    }
}

/// Per-connection input delay hysteresis state machine (spec 120 addendum A1).
///
/// Moves the active delay `d` by at most one tick at a time:
/// - Raising `d` acts immediately when `target > current` and the present has settled to the
///   previous target.
/// - Lowering `d` waits for a continuous [`INPUT_DELAY_CALM_MS`] (5 s) calm window while
///   `target < current` (unless `current` exceeds `lead - 1`, in which case it steps down
///   immediately so the predicted present stays ahead of the server estimate).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct InputDelayController {
    current: u8,
    calm_ms: f64,
}

impl InputDelayController {
    /// Creates a controller starting at 0 ticks of delay.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            current: 0,
            calm_ms: 0.0,
        }
    }

    /// Creates a controller initialized to `initial` ticks of delay (clamped to
    /// [`MAX_INPUT_DELAY_TICKS`]).
    #[must_use]
    pub const fn with_initial(initial: u8) -> Self {
        let d = if initial > MAX_INPUT_DELAY_TICKS {
            MAX_INPUT_DELAY_TICKS
        } else {
            initial
        };
        Self {
            current: d,
            calm_ms: 0.0,
        }
    }

    /// The active input delay in ticks.
    #[must_use]
    pub const fn current(&self) -> u8 {
        self.current
    }

    /// Accumulated calm time toward the next 1-tick reduction, milliseconds.
    #[must_use]
    pub const fn calm_ms(&self) -> f64 {
        self.calm_ms
    }

    /// Resets the controller to 0 ticks of delay (new session).
    pub fn reset(&mut self) {
        self.current = 0;
        self.calm_ms = 0.0;
    }

    /// Sets the initial delay at prediction startup (before the first frame runs) and clears the
    /// calm timer.
    pub fn set_initial(&mut self, initial: u8) {
        self.current = initial.min(MAX_INPUT_DELAY_TICKS);
        self.calm_ms = 0.0;
    }

    /// Advances the controller by one fixed step of `step_ms` milliseconds and returns the active
    /// input delay `d` in ticks.
    ///
    /// `present_settled` is true when the predicted present has finished dilating to the current
    /// integer delay (`T - d`). Passing `true` on every step steps `d` at most once per step on a
    /// raise and at most once per calm window on a lower.
    pub fn step(
        &mut self,
        policy: &InputDelayPolicy,
        need_ticks: u16,
        lead_ticks: u16,
        step_ms: f64,
        present_settled: bool,
    ) -> u8 {
        let target = policy.target_delay(need_ticks, lead_ticks);
        let lead_cap = u8::try_from(lead_ticks.saturating_sub(1))
            .unwrap_or(u8::MAX)
            .min(MAX_INPUT_DELAY_TICKS);
        if target > self.current {
            self.calm_ms = 0.0;
            if present_settled {
                self.current = self.current.saturating_add(1).min(MAX_INPUT_DELAY_TICKS);
            }
        } else if self.current > lead_cap {
            // Keep the predicted present strictly ahead of the server estimate.
            self.calm_ms = 0.0;
            if present_settled {
                self.current = self.current.saturating_sub(1);
            }
        } else if target < self.current {
            if step_ms.is_finite() && step_ms > 0.0 {
                self.calm_ms += step_ms;
            }
            if present_settled && self.calm_ms >= INPUT_DELAY_CALM_MS as f64 {
                self.current = self.current.saturating_sub(1);
                self.calm_ms = 0.0;
            }
        } else {
            self.calm_ms = 0.0;
        }
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_off_and_valid() {
        let p = InputDelayPolicy::default();
        assert_eq!(p, InputDelayPolicy::off());
        assert!(!p.is_enabled());
        assert_eq!(p.validate(), Ok(()));
        assert_eq!(p.target_delay(12, 8), 0);
        assert_eq!(p.target_delay(30, 16), 0);
    }

    #[test]
    fn policy_validation_rejects_out_of_range() {
        assert_eq!(
            InputDelayPolicy {
                min_ticks: 0,
                max_ticks: 16,
                max_predicted_ticks: None,
            }
            .validate(),
            Err(InputDelayError::MaxTicksTooLarge { found: 16 })
        );
        assert_eq!(
            InputDelayPolicy {
                min_ticks: 5,
                max_ticks: 4,
                max_predicted_ticks: None,
            }
            .validate(),
            Err(InputDelayError::MinExceedsMax {
                min_ticks: 5,
                max_ticks: 4,
            })
        );
        assert_eq!(
            InputDelayPolicy {
                min_ticks: 0,
                max_ticks: 4,
                max_predicted_ticks: Some(0),
            }
            .validate(),
            Err(InputDelayError::ZeroMaxPredictedTicks)
        );
        assert_eq!(
            InputDelayPolicy {
                min_ticks: 0,
                max_ticks: 15,
                max_predicted_ticks: Some(1),
            }
            .validate(),
            Ok(())
        );
        assert_eq!(
            InputDelayError::ZeroMaxPredictedTicks.code(),
            "input_delay_out_of_range"
        );
    }

    #[test]
    fn target_delay_formula_and_lead_cap() {
        // Fixed policy (max_predicted_ticks = None): uses min_ticks, capped at lead - 1.
        let fixed = InputDelayPolicy::fixed(3);
        assert_eq!(fixed.target_delay(11, 7), 3);
        assert_eq!(fixed.target_delay(11, 4), 3);
        assert_eq!(fixed.target_delay(11, 3), 2);
        assert_eq!(fixed.target_delay(11, 1), 0);
        assert_eq!(fixed.target_delay(11, 0), 0);

        // Adaptive policy: clamp(need - max_predicted_ticks, min_ticks, max_ticks), <= lead - 1.
        let adaptive = InputDelayPolicy {
            min_ticks: 1,
            max_ticks: 4,
            max_predicted_ticks: Some(6),
        };
        assert_eq!(adaptive.target_delay(4, 5), 1);
        assert_eq!(adaptive.target_delay(8, 6), 2);
        assert_eq!(adaptive.target_delay(11, 7), 4);
        assert_eq!(adaptive.target_delay(29, 16), 4);
        // Lead cap wins when lead - 1 < target.
        assert_eq!(adaptive.target_delay(11, 3), 2);

        // Adaptive with min = 0 stays 0 on low RTT (good-wifi).
        let zero_min = InputDelayPolicy::adaptive(4, 6);
        assert_eq!(zero_min.target_delay(3, 3), 0);
        assert_eq!(zero_min.target_delay(6, 5), 0);
        assert_eq!(zero_min.target_delay(7, 5), 1);
        assert_eq!(zero_min.target_delay(29, 16), 4);
    }

    #[test]
    fn controller_raises_immediately_by_one_and_lowers_after_five_seconds_calm() {
        let mut ctrl = InputDelayController::new();
        let step_ms = 1000.0 / 60.0;
        let policy = InputDelayPolicy::adaptive(4, 6);

        // Raise at 150 ms RTT (need = 11, lead = 7 -> target = 4): moves 0 -> 1 -> 2 -> 3 -> 4
        // immediately, one tick per settled step.
        assert_eq!(ctrl.step(&policy, 11, 7, step_ms, false), 0);
        assert_eq!(ctrl.step(&policy, 11, 7, step_ms, true), 1);
        assert_eq!(ctrl.step(&policy, 11, 7, step_ms, true), 2);
        assert_eq!(ctrl.step(&policy, 11, 7, step_ms, true), 3);
        assert_eq!(ctrl.step(&policy, 11, 7, step_ms, true), 4);
        assert_eq!(ctrl.step(&policy, 11, 7, step_ms, true), 4);

        // Drop RTT so target = 1 (need = 7, lead = 5): must stay at 4 for < 5 s (299 steps).
        for _ in 0..299 {
            assert_eq!(ctrl.step(&policy, 7, 5, step_ms, true), 4);
        }
        // Step 300 reaches 5,000 ms -> lowers by 1 to 3.
        assert_eq!(ctrl.step(&policy, 7, 5, step_ms, true), 3);

        // A brief spike resets the calm window.
        for _ in 0..200 {
            assert_eq!(ctrl.step(&policy, 7, 5, step_ms, true), 3);
        }
        assert_eq!(ctrl.step(&policy, 9, 6, step_ms, true), 3); // target == 3 resets calm
        for _ in 0..299 {
            assert_eq!(ctrl.step(&policy, 7, 5, step_ms, true), 3);
        }
        assert_eq!(ctrl.step(&policy, 7, 5, step_ms, true), 2);

        // Lead cap forces immediate step-down (one tick at a time) so present stays ahead of estimate.
        assert_eq!(ctrl.step(&policy, 7, 2, step_ms, true), 1);
    }
}
