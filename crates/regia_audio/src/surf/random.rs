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

//! xorshift32, a normal-quantile table and mean-reverting walks.
//!
//! The quantile table is filled once, when the first generator or walk bank is
//! built, and every later step only indexes the stored table.

use std::sync::OnceLock;

const QUANTILE_LEN: usize = 4096;
const BANK_CAP: usize = 128;

fn xorshift(mut s: i32) -> i32 {
    s ^= s.wrapping_shl(13);
    s ^= ((s as u32) >> 17) as i32;
    s ^= s.wrapping_shl(5);
    s
}

fn imul(a: i32, b: i32) -> i32 {
    (a as i64).wrapping_mul(b as i64) as i32
}

/// Scramble so neighbouring seeds do not start correlated. A zero state becomes a fixed non-zero value.
fn scramble(seed: i32) -> i32 {
    let mut h = seed.wrapping_add(0x9e37_79b9_u32 as i32);
    h = imul(h ^ ((h as u32) >> 16) as i32, 0x21f0_aaad_u32 as i32);
    h = imul(h ^ ((h as u32) >> 15) as i32, 0x735a_2d97_u32 as i32);
    h ^= ((h as u32) >> 15) as i32;
    if h == 0 { 0x0123_4567 } else { h }
}

fn build_quantiles() -> [f64; QUANTILE_LEN] {
    let mut table = [0.0; QUANTILE_LEN];
    let step = 1e-3;
    let mut x = -5.0;
    let mut area = 0.0;
    for (i, slot) in table.iter_mut().enumerate() {
        let goal = (i as f64 + 0.5) / QUANTILE_LEN as f64;
        while area < goal {
            let density = 0.3989422804014327 * libm::exp(-0.5 * x * x);
            area += step * density;
            x += step;
        }
        *slot = x;
    }
    table
}

fn quantiles() -> &'static [f64; QUANTILE_LEN] {
    static TABLE: OnceLock<[f64; QUANTILE_LEN]> = OnceLock::new();
    TABLE.get_or_init(build_quantiles)
}

/// Deterministic xorshift32. The same seed repeats an offline render.
pub(crate) struct Random {
    s: i32,
    quantiles: &'static [f64; QUANTILE_LEN],
}

impl Random {
    pub(crate) fn new(seed: i32) -> Self {
        Self {
            s: scramble(seed),
            quantiles: quantiles(),
        }
    }

    /// Next signed 32-bit state.
    pub(crate) fn int(&mut self) -> i32 {
        self.s = xorshift(self.s);
        self.s
    }

    /// Uniform in 0..1.
    pub(crate) fn next_unit(&mut self) -> f64 {
        (self.int() as u32) as f64 * 2.3283064365386963e-10
    }

    pub(crate) fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_unit()
    }

    /// Standard normal from the quantile table, out to about 3.7 sigma.
    pub(crate) fn normal(&mut self) -> f64 {
        self.quantiles[((self.int() as u32) >> 20) as usize]
    }

    /// Exponential with mean 1. A tiny draw is lifted so a wait cannot stick at zero.
    pub(crate) fn exponential(&mut self) -> f64 {
        let u = (self.next_unit() * 0.999999).clamp(0.0, 0.999999);
        let e = -libm::log(1.0 - u);
        if e < 1.0e-6 { 1.0e-6 } else { e }
    }
}

/// Mean-reverting walk (Ornstein–Uhlenbeck) with unit variance, one step per block.
pub(crate) struct Wander {
    value: f64,
    keep: f64,
    kick: f64,
}

impl Wander {
    pub(crate) fn new(tau: f64, rate: f64) -> Self {
        let keep = libm::exp(-1.0 / (tau * rate));
        let kick = libm::sqrt((1.0 - keep * keep).max(0.0));
        Self {
            value: 0.0,
            keep,
            kick,
        }
    }

    pub(crate) fn value(&self) -> f64 {
        self.value
    }

    pub(crate) fn step(&mut self, rng: &mut Random) {
        self.value = self.value * self.keep + self.kick * rng.normal();
    }
}

/// Several walks stepped from one generator draw plus a local xorshift.
///
/// The local xorshift is not written back, matching the bank in the source.
/// The arrays are fixed, so a step does not allocate.
pub(crate) struct WanderBank {
    values: [f64; BANK_CAP],
    keep: [f64; BANK_CAP],
    kick: [f64; BANK_CAP],
    len: usize,
    quantiles: &'static [f64; QUANTILE_LEN],
}

impl WanderBank {
    pub(crate) fn new(taus: &[f64], copies: usize, rate: f64) -> Self {
        let n = if taus.is_empty() {
            0
        } else {
            taus.len().saturating_mul(copies).min(BANK_CAP)
        };
        let mut keep = [0.0; BANK_CAP];
        let mut kick = [0.0; BANK_CAP];
        for i in 0..n {
            let tau = taus[i % taus.len()];
            let k = libm::exp(-1.0 / (tau * rate));
            keep[i] = k;
            kick[i] = libm::sqrt((1.0 - k * k).max(0.0));
        }
        Self {
            values: [0.0; BANK_CAP],
            keep,
            kick,
            len: n,
            quantiles: quantiles(),
        }
    }

    pub(crate) fn values(&self) -> &[f64] {
        &self.values[..self.len]
    }

    pub(crate) fn step(&mut self, rng: &mut Random) {
        let mut s = rng.int();
        for i in 0..self.len {
            s = xorshift(s);
            let q = self.quantiles[((s as u32) >> 20) as usize];
            self.values[i] = self.values[i] * self.keep[i] + self.kick[i] * q;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_seed_repeats_and_a_different_seed_does_not() {
        let mut a = Random::new(1);
        let mut b = Random::new(1);
        let mut c = Random::new(2);
        for _ in 0..8 {
            assert_eq!(a.int(), b.int());
        }
        let mut a = Random::new(1);
        let mut same = true;
        for _ in 0..8 {
            if a.int() != c.int() {
                same = false;
            }
        }
        assert!(!same);
    }

    #[test]
    fn the_median_quantile_is_near_zero() {
        let table = quantiles();
        assert!(table[2048].abs() < 0.05);
    }

    #[test]
    fn a_zero_seed_still_moves() {
        let mut rng = Random::new(0);
        let first = rng.int();
        let second = rng.int();
        assert_ne!(first, second);
    }
}
