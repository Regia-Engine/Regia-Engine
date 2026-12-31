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

//! Trade-wind bed: filtered noise plus a slow gust, added under the surf.
//!
//! There is no head-relative term. The gust time constant is 6 s so the bed
//! moves slowly. Pressure still scales with the square of the wind speed.

use super::math::{self, BLOCK, INT_TO_UNIT};
use super::random::{Random, Wander};

/// Level at 1 m/s. Pressure grows with the square of the speed.
const SCALE: f64 = 0.00052;

/// Gust time constant in seconds.
const GUST_TAU: f64 = 6.0;

/// Steady trade wind under the surf.
pub(crate) struct TradeWind {
    gain: f64,
    speed: f64,
    mean: f64,
    swell: Wander,
    gust: Wander,
    buffet_l: Wander,
    buffet_r: Wander,
    rng: Random,
    rate: f64,
    density: f64,
    follow: f64,
    k1: f64,
    k2: f64,
    l1: f64,
    l2: f64,
    r1: f64,
    r2: f64,
    bl1: f64,
    bl2: f64,
    br1: f64,
    br2: f64,
    low_l: f64,
    low_r: f64,
    high_l: f64,
    high_r: f64,
    last_level: f64,
}

impl TradeWind {
    pub(crate) fn new(sample_rate: f64, seed: i32, speed_m_s: f64) -> Self {
        let rate = math::sane_rate(sample_rate);
        let block_rate = rate / BLOCK as f64;
        let speed = finite_speed(speed_m_s);
        Self {
            gain: 0.35,
            speed,
            mean: speed,
            swell: Wander::new(3.2, block_rate),
            gust: Wander::new(GUST_TAU, block_rate),
            buffet_l: Wander::new(0.07, block_rate),
            buffet_r: Wander::new(0.07, block_rate),
            rng: Random::new(seed),
            rate,
            density: math::noise_gain(rate),
            follow: math::follow_coef(0.8, block_rate),
            k1: math::lowpass_coef(55.0, rate),
            k2: math::lowpass_coef(170.0, rate),
            l1: 0.0,
            l2: 0.0,
            r1: 0.0,
            r2: 0.0,
            bl1: 0.0,
            bl2: 0.0,
            br1: 0.0,
            br2: 0.0,
            low_l: 0.0,
            low_r: 0.0,
            high_l: 0.0,
            high_r: 0.0,
            last_level: 0.0,
        }
    }

    pub(crate) fn set_gain(&mut self, gain: f64) {
        self.gain = if gain.is_finite() {
            gain.clamp(0.0, 4.0)
        } else {
            0.0
        };
    }

    pub(crate) fn set_speed(&mut self, speed_m_s: f64) {
        self.speed = finite_speed(speed_m_s);
    }

    /// Mean absolute sample added by the last [`Self::render`].
    pub(crate) fn level(&self) -> f64 {
        self.last_level
    }

    /// Add one block. `out_l` and `out_r` are caller-owned and must already be zeroed
    /// if this wind is the first writer. Each slice is at least [`BLOCK`] long.
    pub(crate) fn render(&mut self, out_l: &mut [f64], out_r: &mut [f64]) {
        debug_assert!(out_l.len() >= BLOCK && out_r.len() >= BLOCK);
        self.swell.step(&mut self.rng);
        self.gust.step(&mut self.rng);
        self.buffet_l.step(&mut self.rng);
        self.buffet_r.step(&mut self.rng);
        self.mean += (self.speed - self.mean) * self.follow;
        let base = self.mean * (1.0 + 0.26 * self.swell.value() + 0.17 * self.gust.value());
        let left = (base * (1.0 + 0.12 * self.buffet_l.value())).max(0.0);
        let right = (base * (1.0 + 0.12 * self.buffet_r.value())).max(0.0);
        let level = SCALE * self.density * self.gain;
        // No heading: the wind is a bed, not a buffet around a turning head.
        let low_l = level * left * left * 0.78;
        let low_r = level * right * right * 0.78;
        let high_l = level * left * left * 0.55;
        let high_r = level * right * right * 0.55;

        let step = 1.0 / BLOCK as f64;
        let mut a_l = self.low_l;
        let mut a_r = self.low_r;
        let mut h_l = self.high_l;
        let mut h_r = self.high_r;
        let d_al = (low_l - a_l) * step;
        let d_ar = (low_r - a_r) * step;
        let d_hl = (high_l - h_l) * step;
        let d_hr = (high_r - h_r) * step;
        let k_l = math::lowpass_coef((130.0 * left).clamp(240.0, 1500.0), self.rate);
        let k_r = math::lowpass_coef((130.0 * right).clamp(240.0, 1500.0), self.rate);
        let k1 = self.k1;
        let k2 = self.k2;
        let mut seed_l = self.rng.int();
        let mut seed_r = self.rng.int();
        let mut seed_c = self.rng.int();
        let mut l1 = self.l1;
        let mut l2 = self.l2;
        let mut r1 = self.r1;
        let mut r2 = self.r2;
        let mut bl1 = self.bl1;
        let mut bl2 = self.bl2;
        let mut br1 = self.br1;
        let mut br2 = self.br2;
        let mut acc = 0.0;
        for n in 0..BLOCK {
            seed_l = math::lcg(seed_l);
            seed_r = math::lcg(seed_r);
            seed_c = math::lcg(seed_c);
            let c = 0.6 * INT_TO_UNIT * seed_c as f64;
            let nl = INT_TO_UNIT * seed_l as f64;
            let nr = INT_TO_UNIT * seed_r as f64;
            l1 += k1 * (nl + c - l1);
            l2 += k2 * (l1 - l2);
            r1 += k1 * (nr + c - r1);
            r2 += k2 * (r1 - r2);
            bl1 += k_l * (nl - bl1);
            bl2 += k2 * (bl1 - bl2);
            br1 += k_r * (nr - br1);
            br2 += k2 * (br1 - br2);
            let add_l = 5.0 * a_l * l2 + h_l * (bl1 - bl2);
            let add_r = 5.0 * a_r * r2 + h_r * (br1 - br2);
            out_l[n] += add_l;
            out_r[n] += add_r;
            acc += add_l.abs() + add_r.abs();
            a_l += d_al;
            a_r += d_ar;
            h_l += d_hl;
            h_r += d_hr;
        }
        self.low_l = low_l;
        self.low_r = low_r;
        self.high_l = high_l;
        self.high_r = high_r;
        self.l1 = math::flush(l1);
        self.l2 = math::flush(l2);
        self.r1 = math::flush(r1);
        self.r2 = math::flush(r2);
        self.bl1 = math::flush(bl1);
        self.bl2 = math::flush(bl2);
        self.br1 = math::flush(br1);
        self.br2 = math::flush(br2);
        self.last_level = acc / (2.0 * BLOCK as f64);
    }
}

fn finite_speed(speed_m_s: f64) -> f64 {
    if speed_m_s.is_finite() {
        speed_m_s.clamp(0.0, 80.0)
    } else {
        0.0
    }
}
