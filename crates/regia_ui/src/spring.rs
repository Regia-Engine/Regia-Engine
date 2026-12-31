// SPDX-License-Identifier: MIT
// Portions ported from wobble (https://github.com/skevy/wobble, commit
// 142d649f6351cae53c0eaa113bab7bac3e7e83fc), src/index.ts. Copyright 2017 Adam Miskiewicz, MIT licence
// (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
// associated documentation files (the "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the
// following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO
// EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
// IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR
// THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! The closed-form damped spring behind [`crate::spring_tween`] (ADR-16721).
//!
//! `mass * x'' = -stiffness * (x - to) - damping * x'` has an exact solution for every start value and
//! start velocity, so [`Spring::sample`] is a pure function of time: a long frame cannot make it unstable
//! and the frame rate does not change the path. A new target in mid-flight starts a new solution from the
//! current value and velocity, which keeps the motion smooth.

/// Longest time a spring runs, in seconds. A spring that would still move after it (nearly no damping)
/// ends on its target there, so waiting for a spring always ends.
pub const MAX_SETTLE_SECONDS: f32 = 60.0;

/// How close to `1` a damping ratio counts as critical. The two other solutions divide by the distance.
const CRITICAL_BAND: f64 = 1e-6;

/// Halvings of the settle-time search: from 60 s down to under a microsecond.
const SETTLE_STEPS: usize = 30;

/// A spring's constants and the thresholds below which it counts as at rest. Values that make no spring
/// (not finite, a stiffness or mass of zero or less, a negative damping or threshold) count as the default.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring {
    /// Pull towards the target per unit of distance. Higher is faster.
    pub stiffness: f32,
    /// Resistance per unit of velocity. Higher overshoots less.
    pub damping: f32,
    /// Inertia. Higher is slower.
    pub mass: f32,
    /// Largest velocity at rest, in units of the property per second.
    pub rest_velocity: f32,
    /// Largest distance from the target at rest, in units of the property.
    pub rest_displacement: f32,
}

impl Default for Spring {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Where a spring is at one time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringSample {
    /// The value.
    pub value: f32,
    /// The velocity in units per second.
    pub velocity: f32,
}

/// The solution `y(t) = value - to` for one start state, by damping ratio.
#[derive(Debug, Clone, Copy)]
enum Solution {
    /// `e^(-decay t) (y0 cos(freq t) + b sin(freq t))`.
    Under { decay: f64, freq: f64, y0: f64, b: f64 },
    /// `e^(-omega t) (y0 + b t)`.
    Critical { omega: f64, y0: f64, b: f64 },
    /// `slow_part e^(slow t) + fast_part e^(fast t)`, both rates negative.
    Over {
        slow: f64,
        fast: f64,
        slow_part: f64,
        fast_part: f64,
    },
}

impl Solution {
    /// `y` and `y'` at `t`.
    fn at(&self, t: f64) -> (f64, f64) {
        match *self {
            Self::Under { decay, freq, y0, b } => {
                let e = (-decay * t).exp();
                let (sin, cos) = (freq * t).sin_cos();
                (
                    e * (y0 * cos + b * sin),
                    e * ((b * freq - decay * y0) * cos - (decay * b + freq * y0) * sin),
                )
            }
            Self::Critical { omega, y0, b } => {
                let e = (-omega * t).exp();
                (e * (y0 + b * t), e * (b - omega * (y0 + b * t)))
            }
            Self::Over {
                slow,
                fast,
                slow_part,
                fast_part,
            } => {
                let (s, f) = (slow_part * (slow * t).exp(), fast_part * (fast * t).exp());
                (s + f, slow * s + fast * f)
            }
        }
    }

    /// Upper bounds of `|y|` and `|y'|` at `t`. Both only shrink from [`Self::shrinks_from`] on.
    fn envelope(&self, t: f64) -> (f64, f64) {
        match *self {
            Self::Under { decay, freq, y0, b } => {
                let a = y0.hypot(b) * (-decay * t).exp();
                (a, a * decay.hypot(freq))
            }
            Self::Critical { omega, y0, b } => {
                let e = (-omega * t).exp();
                let v0 = b - omega * y0;
                (e * (y0.abs() + b.abs() * t), e * (v0.abs() + omega * b.abs() * t))
            }
            Self::Over {
                slow,
                fast,
                slow_part,
                fast_part,
            } => {
                let s = slow_part.abs() * (slow * t).exp();
                let f = fast_part.abs() * (fast * t).exp();
                (s + f, -slow * s - fast * f)
            }
        }
    }

    /// The time from which the envelope only shrinks: `t e^(-omega t)` grows up to `1 / omega`.
    fn shrinks_from(&self) -> f64 {
        match *self {
            Self::Critical { omega, b, .. } if b != 0.0 => 1.0 / omega,
            _ => 0.0,
        }
    }
}

fn or_default(v: f32, default: f32, ok: impl Fn(f32) -> bool) -> f64 {
    f64::from(if v.is_finite() && ok(v) { v } else { default })
}

impl Spring {
    /// Stiffness 100, damping 10, mass 1: quick, with a visible overshoot (damping ratio 0.5).
    pub const DEFAULT: Self = Self {
        stiffness: 100.0,
        damping: 10.0,
        mass: 1.0,
        rest_velocity: 1.0,
        rest_displacement: 0.001,
    };

    /// A spring with mass 1 and the default rest thresholds.
    pub fn new(stiffness: f32, damping: f32) -> Self {
        Self {
            stiffness,
            damping,
            ..Self::DEFAULT
        }
    }

    /// The fastest spring of this stiffness (mass 1) that does not overshoot when it starts at rest.
    pub fn critically_damped(stiffness: f32) -> Self {
        let k = or_default(stiffness, Self::DEFAULT.stiffness, |v| v > 0.0) as f32;
        Self::new(k, 2.0 * k.sqrt())
    }

    /// Sets the mass.
    #[must_use]
    pub fn mass(mut self, mass: f32) -> Self {
        self.mass = mass;
        self
    }

    /// Sets the rest thresholds: velocity in units per second, displacement in units.
    #[must_use]
    pub fn rest(mut self, velocity: f32, displacement: f32) -> Self {
        self.rest_velocity = velocity;
        self.rest_displacement = displacement;
        self
    }

    /// Undamped angular frequency in rad/s and the damping ratio.
    fn constants(&self) -> (f64, f64) {
        let k = or_default(self.stiffness, Self::DEFAULT.stiffness, |v| v > 0.0);
        let m = or_default(self.mass, Self::DEFAULT.mass, |v| v > 0.0);
        let c = or_default(self.damping, Self::DEFAULT.damping, |v| v >= 0.0);
        ((k / m).sqrt(), c / (2.0 * (k * m).sqrt()))
    }

    /// Below `1` the spring overshoots, at `1` it is critically damped, above `1` it creeps in.
    pub fn damping_ratio(&self) -> f32 {
        self.constants().1 as f32
    }

    fn solve(&self, from: f32, to: f32, velocity: f32) -> Solution {
        let (omega, zeta) = self.constants();
        let y0 = f64::from(from) - f64::from(to);
        let v0 = f64::from(velocity);
        if (zeta - 1.0).abs() < CRITICAL_BAND {
            return Solution::Critical {
                omega,
                y0,
                b: v0 + omega * y0,
            };
        }
        let decay = zeta * omega;
        if zeta < 1.0 {
            let freq = omega * (1.0 - zeta * zeta).sqrt();
            Solution::Under {
                decay,
                freq,
                y0,
                b: (v0 + decay * y0) / freq,
            }
        } else {
            // Two decaying exponentials instead of sinh and cosh, which overflow at a long time. The slow
            // rate comes from the product of the roots (omega squared): their difference loses digits.
            let fast = -(decay + omega * (zeta * zeta - 1.0).sqrt());
            let slow = omega * omega / fast;
            let slow_part = (v0 - fast * y0) / (slow - fast);
            Solution::Over {
                slow,
                fast,
                slow_part,
                fast_part: y0 - slow_part,
            }
        }
    }

    /// Value and velocity `t` seconds after the spring left `from` at `velocity` (units per second)
    /// towards `to`. Pure: same inputs, same output. It does not snap to `to`; see [`Self::settle_time`].
    pub fn sample(&self, from: f32, to: f32, velocity: f32, t: f32) -> SpringSample {
        let t = if t.is_finite() { f64::from(t.max(0.0)) } else { 0.0 };
        let (y, v) = self.solve(from, to, velocity).at(t);
        SpringSample {
            value: (f64::from(to) + y) as f32,
            velocity: v as f32,
        }
    }

    /// Seconds until the spring is within both rest thresholds and stays there (`0` when it starts at
    /// rest, at most [`MAX_SETTLE_SECONDS`]). It bounds the motion's envelope, so a spring that passes its
    /// target is not taken for one that stopped there. Start values that are not finite give `0`.
    pub fn settle_time(&self, from: f32, to: f32, velocity: f32) -> f32 {
        if !(from.is_finite() && to.is_finite() && velocity.is_finite()) {
            return 0.0;
        }
        if from == to && velocity == 0.0 {
            return 0.0;
        }
        let max = f64::from(MAX_SETTLE_SECONDS);
        let near = or_default(self.rest_displacement, Self::DEFAULT.rest_displacement, |v| {
            v > 0.0
        });
        let slow_enough = or_default(self.rest_velocity, Self::DEFAULT.rest_velocity, |v| v > 0.0);
        let solution = self.solve(from, to, velocity);
        let at_rest = |t: f64| {
            let (y, v) = solution.envelope(t);
            y <= near && v <= slow_enough
        };
        let mut lo = solution.shrinks_from().min(max);
        if at_rest(lo) {
            return lo as f32;
        }
        if !at_rest(max) {
            return MAX_SETTLE_SECONDS;
        }
        let mut hi = max;
        for _ in 0..SETTLE_STEPS {
            let mid = (lo + hi) * 0.5;
            if at_rest(mid) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        hi as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Under-damped, critically damped and over-damped.
    fn springs() -> [Spring; 4] {
        [
            Spring::DEFAULT,
            Spring::new(230.0, 22.0),
            Spring::critically_damped(170.0),
            Spring::new(120.0, 60.0).mass(2.0),
        ]
    }

    /// The equation of motion integrated step by step (fourth-order Runge-Kutta), independent of the
    /// closed form.
    fn integrate(s: &Spring, from: f64, to: f64, velocity: f64, t: f64) -> (f64, f64) {
        let (k, c, m) = (f64::from(s.stiffness), f64::from(s.damping), f64::from(s.mass));
        let accel = |x: f64, v: f64| (-k * (x - to) - c * v) / m;
        let steps = 20_000;
        let h = t / f64::from(steps);
        let (mut x, mut v) = (from, velocity);
        for _ in 0..steps {
            let (x1, v1) = (v, accel(x, v));
            let (x2, v2) = (v + v1 * h / 2.0, accel(x + x1 * h / 2.0, v + v1 * h / 2.0));
            let (x3, v3) = (v + v2 * h / 2.0, accel(x + x2 * h / 2.0, v + v2 * h / 2.0));
            let (x4, v4) = (v + v3 * h, accel(x + x3 * h, v + v3 * h));
            x += h / 6.0 * (x1 + 2.0 * x2 + 2.0 * x3 + x4);
            v += h / 6.0 * (v1 + 2.0 * v2 + 2.0 * v3 + v4);
        }
        (x, v)
    }

    #[test]
    fn the_closed_form_matches_the_integrated_equation() {
        for s in springs() {
            for velocity in [0.0f32, 900.0, -400.0] {
                for t in [0.0f32, 0.03, 0.11, 0.4, 1.0] {
                    let got = s.sample(25.0, 131.0, velocity, t);
                    let (x, v) = integrate(&s, 25.0, 131.0, f64::from(velocity), f64::from(t));
                    assert!(
                        (f64::from(got.value) - x).abs() < 1e-3,
                        "{s:?} t={t}: {got:?} vs {x}"
                    );
                    assert!(
                        (f64::from(got.velocity) - v).abs() < 1e-2,
                        "{s:?} t={t}: {got:?} vs {v}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_damping_ratio_near_one_joins_the_critical_solution() {
        let critical = Spring::critically_damped(100.0);
        assert!((critical.damping_ratio() - 1.0).abs() < 1e-6);
        for damping in [19.999, 20.001] {
            let near = Spring::new(100.0, damping);
            for i in 0..50 {
                let t = i as f32 * 0.02;
                let (a, b) = (critical.sample(0.0, 1.0, 3.0, t), near.sample(0.0, 1.0, 3.0, t));
                assert!((a.value - b.value).abs() < 1e-3, "t={t}: {a:?} {b:?}");
            }
        }
    }

    #[test]
    fn after_the_settle_time_the_spring_stays_within_its_rest_thresholds() {
        for s in springs() {
            for (from, to, velocity) in [
                (0.0, 1.0, 0.0),
                (200.0, 11.0, 0.0),
                (10.0, 100.0, 2000.0),
                (5.0, 5.0, 300.0),
            ] {
                let settle = s.settle_time(from, to, velocity);
                assert!(settle > 0.0 && settle < 10.0, "{s:?}: {settle}");
                for i in 0..500 {
                    let at = s.sample(from, to, velocity, settle + i as f32 * 0.002);
                    // f32 results near 100 are 8e-6 apart.
                    assert!(
                        (at.value - to).abs() <= s.rest_displacement + 2e-5,
                        "{s:?} {at:?}"
                    );
                    assert!(at.velocity.abs() <= s.rest_velocity * 1.0001, "{s:?} {at:?}");
                }
            }
        }
    }

    #[test]
    fn restarting_from_a_state_on_the_path_stays_on_the_path() {
        for s in springs() {
            let mid = s.sample(25.0, 131.0, 0.0, 0.09);
            for i in 0..40 {
                let t = i as f32 * 0.02;
                let whole = s.sample(25.0, 131.0, 0.0, 0.09 + t);
                let resumed = s.sample(mid.value, 131.0, mid.velocity, t);
                assert!(
                    (whole.value - resumed.value).abs() < 1e-2,
                    "{whole:?} {resumed:?}"
                );
            }
        }
    }

    #[test]
    fn only_an_under_damped_spring_overshoots_from_rest() {
        let peak = |s: Spring| {
            (0..400)
                .map(|i| s.sample(0.0, 1.0, 0.0, i as f32 * 0.005).value)
                .fold(0.0, f32::max)
        };
        assert!(peak(Spring::DEFAULT) > 1.1);
        assert!(peak(Spring::critically_damped(100.0)) <= 1.0);
        assert!(peak(Spring::new(100.0, 50.0)) <= 1.0);
    }

    #[test]
    fn values_that_make_no_spring_still_come_to_rest() {
        let bad = Spring {
            stiffness: f32::NAN,
            damping: -1.0,
            mass: 0.0,
            rest_velocity: f32::INFINITY,
            rest_displacement: 0.0,
        };
        assert_eq!(
            bad.sample(0.0, 1.0, 0.0, 0.1),
            Spring::DEFAULT.sample(0.0, 1.0, 0.0, 0.1)
        );
        assert_eq!(
            bad.settle_time(0.0, 1.0, 0.0),
            Spring::DEFAULT.settle_time(0.0, 1.0, 0.0)
        );
        let undamped = Spring::new(100.0, 0.0);
        assert_eq!(undamped.settle_time(0.0, 1.0, 0.0), MAX_SETTLE_SECONDS);
        assert_eq!(Spring::DEFAULT.settle_time(f32::NAN, 1.0, 0.0), 0.0);
        assert_eq!(Spring::DEFAULT.settle_time(1.0, 1.0, 0.0), 0.0);
        // A very stiff, heavily damped spring over a long time: no overflow.
        let s = Spring::new(1e6, 1e6).sample(0.0, 1.0, 0.0, 50.0);
        assert!(s.value.is_finite() && s.velocity.is_finite(), "{s:?}");
    }
}
