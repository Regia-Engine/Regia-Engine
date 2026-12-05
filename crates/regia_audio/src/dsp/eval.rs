// SPDX-License-Identifier: MPL-2.0
//! The pure parts of the modulation runtime (spec 130 § 2.3): waveforms, the seeded stepped
//! random sequence, the bus-meter follower, curves and the combination law. Nothing here touches
//! the mixer; the runtime ([`super::DspRuntime`]) feeds these with game time and mixer reads.
//!
//! Original code. The waveforms are textbook signal generators, the follower is a one-pole
//! smoother (J. O. Smith, *Introduction to Digital Filters*, "One-Pole"), the combination law is
//! spec 130 § 2.3 (the shape of the W3C Web Audio `AudioParam` computed value: inputs summed, then
//! clamped) and the random sequence is SplitMix64 indexed by step (`docs/provenance.md`).

use crate::dsp_graph::LfoShape;

/// The LFO waveform at `phase` (cycles; any value, only the fraction counts), in −1..=1.
///
/// - `Sine`: `sin(2π·p)`, 0 at phase 0, rising.
/// - `Triangle`: 0 at phase 0, 1 at ¼, 0 at ½, −1 at ¾ (the sine's zero crossings and peaks).
/// - `Saw`: `2p − 1`, −1 at phase 0 rising to 1 at the end of the cycle.
/// - `Square`: 1 for the first half cycle, −1 for the second (the sine's sign).
#[must_use]
pub fn lfo_value(shape: LfoShape, phase: f64) -> f32 {
    let p = phase.rem_euclid(1.0);
    let v = match shape {
        LfoShape::Sine => (std::f64::consts::TAU * p).sin(),
        LfoShape::Triangle => {
            if p < 0.25 {
                4.0 * p
            } else if p < 0.75 {
                2.0 - 4.0 * p
            } else {
                4.0 * p - 4.0
            }
        }
        LfoShape::Saw => 2.0 * p - 1.0,
        LfoShape::Square => {
            if p < 0.5 {
                1.0
            } else {
                -1.0
            }
        }
    };
    v as f32
}

/// SplitMix64's increment (the golden-ratio odd constant of the public SplitMix64 generator).
const SPLITMIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// The stepped-random value of step `step` for `seed`, uniform in −1..=1.
///
/// The sequence is SplitMix64 started at `seed`: step `n` is the generator's `n + 1`-th output
/// (state `seed + (n + 1)·γ`, then the SplitMix64 finalizer), its top 53 bits mapped onto
/// `−1 + 2·u` with `u` in `0..1`. Indexing the state directly makes any step O(1), so a long
/// game-time step (a resume after minutes) costs the same as a short one.
#[must_use]
pub fn random_step_value(seed: u64, step: u64) -> f32 {
    let mut z = seed.wrapping_add(step.wrapping_add(1).wrapping_mul(SPLITMIX_GAMMA));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let unit = (z >> 11) as f64 / (1u64 << 53) as f64;
    (2.0 * unit - 1.0) as f32
}

/// One step of the bus-meter follower: a one-pole smoother toward `input` over `step_secs`, with
/// the `attack_secs` time constant while the input is above the current value and `release_secs`
/// while it is below. A time constant of 0 jumps to the input. A non-finite input holds the
/// current value; a non-finite current value restarts at the input.
#[must_use]
pub fn follow(current: f32, input: f32, step_secs: f64, attack_secs: f32, release_secs: f32) -> f32 {
    if !input.is_finite() {
        return current;
    }
    if !current.is_finite() {
        return input;
    }
    let tau = if input > current {
        attack_secs
    } else {
        release_secs
    };
    if tau <= 0.0 || !tau.is_finite() || !step_secs.is_finite() {
        return input;
    }
    let step = step_secs.max(0.0);
    let k = 1.0 - (-step / f64::from(tau)).exp();
    (f64::from(current) + k * (f64::from(input) - f64::from(current))) as f32
}

/// The curve of a modulation at `x`: identity without points; otherwise the polyline through
/// `points` (x strictly increasing, the reader's rule), holding the first point's y below it and
/// the last point's y above it.
#[must_use]
pub fn apply_curve(points: Option<&[(f32, f32)]>, x: f32) -> f32 {
    let Some(points) = points else {
        return x;
    };
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return x;
    };
    if x <= first.0 {
        return first.1;
    }
    if x >= last.0 {
        return last.1;
    }
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if x <= b.0 {
            let span = b.0 - a.0;
            if span <= 0.0 {
                return b.1;
            }
            return a.1 + (b.1 - a.1) * (x - a.0) / span;
        }
    }
    last.1
}

/// The result of the combination law for one target in one tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Combined {
    /// The value written: between `base` and `base + sum` (inclusive), or `base` when rejected.
    pub value: f32,
    /// The sum was non-finite or crossed the range and was replaced or cut at the boundary
    /// (counted in `dsp_rejected_values`).
    pub rejected: bool,
}

/// The pinned combination law (spec 130 § 2.3) for a target with a closed range `min..=max`:
/// `base + sum`, clamped to the range, never moving the base. The clamp window is widened to
/// include `base`, so a base outside the range (which the mixer never produces for a bus or send)
/// stays where it is when `sum` is 0. A non-finite `sum` or result is replaced by `base` (ADR-872
/// boundary replacement); a finite result past the range is cut at the bound. Both count as
/// rejected.
#[must_use]
pub fn combine(base: f32, sum: f32, min: f32, max: f32) -> Combined {
    let raw = base + sum;
    if !sum.is_finite() || !raw.is_finite() {
        return Combined {
            value: base,
            rejected: true,
        };
    }
    let lo = min.min(base);
    let hi = max.max(base);
    let value = raw.clamp(lo, hi);
    Combined {
        value,
        rejected: value != raw,
    }
}

/// The combination law for a `bus_filter_cutoff` target: the window is every finite cutoff
/// `Buses::set_filter_cutoffs` forwards, so a finite result passes unclamped (a 10 Hz neutral
/// high-pass with a zero sum stays 10 Hz) and only a non-finite one is rejected (replaced by the
/// base).
#[must_use]
pub fn combine_filter(base: f32, sum: f32) -> Combined {
    let raw = base + sum;
    if !sum.is_finite() || !raw.is_finite() {
        Combined {
            value: base,
            rejected: true,
        }
    } else {
        Combined {
            value: raw,
            rejected: false,
        }
    }
}
