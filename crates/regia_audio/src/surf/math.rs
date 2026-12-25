// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/Zicore/swash, commit 339d120), MIT licence.
// Copyright (c) 2026 Zicore
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Block size, one-pole coefficients and level helpers for the surf synth.
//!
//! Transcendental calls go through `libm` so an offline render hashes the same
//! on every target. Squares and clamps stay in ordinary arithmetic.

/// Samples in one render block. Matches the Web Audio render quantum.
pub const BLOCK: usize = 128;

/// Scales a signed 32-bit integer into about -1..1.
pub(crate) const INT_TO_UNIT: f64 = 1.0 / 2_147_483_648.0;

/// `exp(db * ln(10) / 20)`.
pub(crate) fn db_to_gain(db: f64) -> f64 {
    libm::exp(db * 0.11512925464970229)
}

/// Per-step coefficient of a one-pole follower with time constant `tau` seconds.
pub(crate) fn follow_coef(tau: f64, rate: f64) -> f64 {
    1.0 - libm::exp(-1.0 / (tau * rate))
}

/// Per-sample coefficient of a one-pole lowpass at `hz`.
pub(crate) fn lowpass_coef(hz: f64, rate: f64) -> f64 {
    let tau = core::f64::consts::TAU;
    1.0 - libm::exp((-tau * hz) / rate)
}

/// Zeros a denormal so a feedback path cannot stall on a subnormal.
pub(crate) fn flush(v: f64) -> f64 {
    if v < 1e-20 && v > -1e-20 { 0.0 } else { v }
}

/// White noise spreads across half the sample rate. Levels are tuned at 48 kHz.
pub(crate) fn noise_gain(sample_rate: f64) -> f64 {
    libm::sqrt(sample_rate / 48_000.0)
}

/// Smoothstep from `a` to `b`.
pub(crate) fn smoothstep(a: f64, b: f64, v: f64) -> f64 {
    let t = ((v - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// How much of the water is heard as separate bubbles. 1 at the ear, near 0 past
/// `GRAIN_REACH` metres: `1 / (1 + (metres / 7)^2)^2`.
pub(crate) fn nearness(metres: f64) -> f64 {
    let m = if metres.is_finite() && metres > 0.0 {
        metres
    } else {
        0.0
    };
    let t = m / 7.0;
    let d = 1.0 + t * t;
    1.0 / (d * d)
}

/// Equal-power stereo gains for a world azimuth in radians. Azimuth 0 is center.
pub(crate) fn equal_power(azimuth: f64) -> (f64, f64) {
    let pan = libm::sin(azimuth).clamp(-1.0, 1.0);
    let t = (pan + 1.0) * 0.5;
    let a = t * core::f64::consts::FRAC_PI_2;
    (libm::cos(a), libm::sin(a))
}

/// Interaural delay in seconds for a world azimuth. About 0.27 ms at the side.
pub(crate) fn itd_seconds(azimuth: f64) -> f64 {
    0.00027 * libm::sin(azimuth)
}

/// `floor(x + 0.5)` as an `i32`, the half-up rounding used by the source.
pub(crate) fn js_round(x: f64) -> i32 {
    libm::floor(x + 0.5) as i32
}

/// Euclidean remainder in `0..m` for a finite `x`.
pub(crate) fn rem_euclid(x: f64, m: f64) -> f64 {
    if !(x.is_finite() && m > 0.0) {
        return 0.0;
    }
    let r = x - m * libm::floor(x / m);
    if r < 0.0 { r + m } else { r }
}

/// Nearest of eight sectors of `π/4`, sector 0 at azimuth 0.
pub(crate) fn sector_index(azimuth: f64) -> usize {
    let step = core::f64::consts::FRAC_PI_4;
    let a = rem_euclid(azimuth, core::f64::consts::TAU);
    let i = libm::floor((a + step * 0.5) / step) as usize;
    i % 8
}

/// Linear congruential step, wrapping like a signed 32-bit multiply-add.
pub(crate) fn lcg(seed: i32) -> i32 {
    seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223)
}

/// Sample rate used when the caller passes a non-finite or out-of-range rate.
pub(crate) fn sane_rate(rate: f64) -> f64 {
    if rate.is_finite() && (8_000.0..=192_000.0).contains(&rate) {
        rate
    } else {
        48_000.0
    }
}
