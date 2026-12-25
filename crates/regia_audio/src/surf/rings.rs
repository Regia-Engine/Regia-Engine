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

//! Damped-sinusoid voices. Each voice is one two-pole recursion written to both
//! ears with its own gain and a short delay.
//!
//! The storage is one fixed array of [`RING_CAP`] voices. `voice_cap` only
//! decides how many of those slots a [`RingPool::spawn`] may fill. A full pool
//! steals by [`crate::StealPolicy`]: [`crate::StealPolicy::Oldest`] replaces the
//! oldest voice (lowest index on a tie), [`crate::StealPolicy::Quietest`]
//! replaces the lowest energy, and [`crate::StealPolicy::None`] refuses.
//! Oldest and Quietest always replace; they do not compare the new voice with
//! the one they stop. A spec that cannot be heard (silent, unstable, or
//! non-finite) is dropped and is not counted as a refusal.

use super::math::{self, BLOCK};
use crate::StealPolicy;

/// Hard ceiling on live voices. The array is this long for the life of the pool.
pub const RING_CAP: usize = 320;

/// Samples of interaural delay kept past the end of a block.
pub const TAIL: usize = 80;

const FS: usize = 8;
const IS: usize = 6;
const BUF: usize = BLOCK + TAIL;

const F_Y1: usize = 0;
const F_Y2: usize = 1;
const F_C1: usize = 2;
const F_C2: usize = 3;
const F_GL: usize = 4;
const F_GR: usize = 5;
const F_OMEGA: usize = 6;
const F_GLIDE: usize = 7;

const I_START: usize = 0;
const I_LIFE: usize = 1;
const I_LAG_L: usize = 2;
const I_LAG_R: usize = 3;
const I_AGE: usize = 4;
const I_ID: usize = 5;

/// What a new voice is made of. Times are seconds, `hz` is hertz, `decay` is 1/s.
#[derive(Clone, Copy, Debug)]
pub struct RingSpec {
    /// Seconds from the start of the next rendered block.
    pub start: f64,
    /// Starting frequency in hertz.
    pub hz: f64,
    /// Amplitude decay in 1/s. `T60 = 6.9 / decay`.
    pub decay: f64,
    /// Peak amplitude, left ear.
    pub gain_l: f64,
    /// Peak amplitude, right ear.
    pub gain_r: f64,
    /// Seconds by which the left ear lags the right. Negative lags the right ear.
    pub itd: f64,
    /// Relative frequency change per second. `0` holds the pitch. `1` roughly doubles in 0.7 s.
    pub glide: f64,
}

impl Default for RingSpec {
    fn default() -> Self {
        Self {
            start: 0.0,
            hz: 440.0,
            decay: 20.0,
            gain_l: 0.1,
            gain_r: 0.1,
            itd: 0.0,
            glide: 0.0,
        }
    }
}

/// Minnaert resonance of an air bubble in water, `3.26 / radius_m`.
///
/// A non-positive or non-finite radius returns 0.
pub fn bubble_hz(radius_m: f64) -> f64 {
    if radius_m.is_finite() && radius_m > 0.0 {
        3.26 / radius_m
    } else {
        0.0
    }
}

/// Amplitude decay of a bubble in 1/s.
///
/// Thermal, viscous and radiation losses (van den Doel, 2005) plus a floor,
/// because a large bubble near the surface breaks up early:
/// `16 + 0.0399 * hz + 0.001223 * hz * sqrt(hz)`.
/// A non-positive or non-finite frequency returns 0.
pub fn bubble_decay(hz: f64) -> f64 {
    if !hz.is_finite() || hz <= 0.0 {
        return 0.0;
    }
    16.0 + 0.0399 * hz + 0.001223 * hz * libm::sqrt(hz)
}

/// Fixed pool of two-pole voices.
pub struct RingPool {
    f: [f64; RING_CAP * FS],
    i: [i32; RING_CAP * IS],
    left: [f64; BUF],
    right: [f64; BUF],
    count: usize,
    voice_cap: usize,
    rate: f64,
    ringing: bool,
    stolen: u64,
    refused: u64,
    next_id: u32,
}

impl RingPool {
    /// Empty pool. `voice_cap` is clamped to `1..=RING_CAP`. The full array is allocated here.
    pub fn new(sample_rate: f64, voice_cap: usize) -> Self {
        let rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        Self {
            f: [0.0; RING_CAP * FS],
            i: [0; RING_CAP * IS],
            left: [0.0; BUF],
            right: [0.0; BUF],
            count: 0,
            voice_cap: voice_cap.clamp(1, RING_CAP),
            rate,
            ringing: false,
            stolen: 0,
            refused: 0,
            next_id: 1,
        }
    }

    /// Live voices.
    pub fn active(&self) -> usize {
        self.count
    }

    /// Voices replaced because the pool was full.
    pub fn stolen(&self) -> u64 {
        self.stolen
    }

    /// Voices refused because the pool was full and the policy was [`StealPolicy::None`].
    pub fn refused(&self) -> u64 {
        self.refused
    }

    /// Admission limit, never above [`RING_CAP`].
    pub fn cap(&self) -> usize {
        self.voice_cap
    }

    /// Change the admission limit. When it shrinks, the newest slots are dropped.
    pub fn set_cap(&mut self, voice_cap: usize) {
        self.voice_cap = voice_cap.clamp(1, RING_CAP);
        if self.count > self.voice_cap {
            self.count = self.voice_cap;
        }
    }

    /// Drop every voice and zero the stolen and refused counters.
    pub fn clear(&mut self) {
        self.count = 0;
        self.ringing = false;
        self.stolen = 0;
        self.refused = 0;
        self.left = [0.0; BUF];
        self.right = [0.0; BUF];
    }

    /// Frequency of live voice `index`, or 0 when `index` is past the live count.
    pub fn voice_hz(&self, index: usize) -> f64 {
        if index >= self.count {
            return 0.0;
        }
        self.f[index * FS + F_OMEGA] * self.rate / core::f64::consts::TAU
    }

    /// Loudest ear gain of live voice `index`, or 0 when `index` is past the live count.
    pub fn voice_gain(&self, index: usize) -> f64 {
        if index >= self.count {
            return 0.0;
        }
        let a = index * FS;
        self.f[a + F_GL].abs().max(self.f[a + F_GR].abs())
    }

    /// Left-ear samples for the block just rendered. Empty of meaning when [`Self::render`] returned false.
    #[cfg(test)]
    pub(crate) fn block_left(&self) -> &[f64] {
        &self.left[..BLOCK]
    }

    /// Right-ear samples for the block just rendered.
    #[cfg(test)]
    pub(crate) fn block_right(&self) -> &[f64] {
        &self.right[..BLOCK]
    }

    /// Add the rendered block onto `out_l` and `out_r`.
    pub(crate) fn add_block(&self, out_l: &mut [f64], out_r: &mut [f64]) {
        for n in 0..BLOCK {
            out_l[n] += self.left[n];
            out_r[n] += self.right[n];
        }
    }

    /// Start `spec` under `policy`.
    ///
    /// Returns false when the spec cannot be heard, or when the pool is full and
    /// `policy` is [`StealPolicy::None`]. Only the full-pool refusal increments
    /// [`Self::refused`]. A successful steal increments [`Self::stolen`].
    pub fn spawn(&mut self, spec: RingSpec, policy: StealPolicy) -> bool {
        if !self.audible(&spec) {
            return false;
        }
        let slot = if self.count < self.voice_cap {
            let slot = self.count;
            self.count += 1;
            slot
        } else {
            match policy {
                StealPolicy::None => {
                    self.refused = self.refused.saturating_add(1);
                    return false;
                }
                StealPolicy::Oldest => {
                    self.stolen = self.stolen.saturating_add(1);
                    self.oldest()
                }
                StealPolicy::Quietest => {
                    self.stolen = self.stolen.saturating_add(1);
                    self.quietest()
                }
                StealPolicy::Random => {
                    self.stolen = self.stolen.saturating_add(1);
                    let h = self.stolen.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    (h as usize) % self.count
                }
            }
        };
        self.write(slot, &spec);
        true
    }

    /// Mix every live voice into the ear buffers.
    ///
    /// Returns false, and leaves the buffers untouched, when nothing is sounding
    /// and no delay tail remains. The caller must not add the buffers in that case.
    pub fn render(&mut self) -> bool {
        if self.count == 0 && !self.ringing {
            return false;
        }
        self.left.copy_within(BLOCK..BUF, 0);
        self.right.copy_within(BLOCK..BUF, 0);
        self.left[TAIL..].fill(0.0);
        self.right[TAIL..].fill(0.0);
        self.ringing = self.count > 0;

        let mut r = 0;
        while r < self.count {
            let b = r * IS;
            let start = self.i[b + I_START];
            if start >= BLOCK as i32 {
                self.i[b + I_START] = start - BLOCK as i32;
                self.bump_age(b);
                r += 1;
                continue;
            }
            let life = self.i[b + I_LIFE];
            let end = (start + life).min(BLOCK as i32);
            let a = r * FS;
            let c1 = self.f[a + F_C1];
            let c2 = self.f[a + F_C2];
            let gl = self.f[a + F_GL];
            let gr = self.f[a + F_GR];
            let dl = self.i[b + I_LAG_L].clamp(0, TAIL as i32) as usize;
            let dr = self.i[b + I_LAG_R].clamp(0, TAIL as i32) as usize;
            let mut y1 = self.f[a + F_Y1];
            let mut y2 = self.f[a + F_Y2];
            let mut n = start;
            while n < end {
                let y = c1 * y1 - c2 * y2;
                y2 = y1;
                y1 = y;
                let ni = n as usize;
                self.left[ni + dl] += gl * y;
                self.right[ni + dr] += gr * y;
                n += 1;
            }
            let played = end - start;
            if life <= played {
                self.remove(r);
                continue;
            }
            self.f[a + F_Y1] = math::flush(y1);
            self.f[a + F_Y2] = math::flush(y2);
            self.i[b + I_START] = 0;
            self.i[b + I_LIFE] = life - played;
            self.bump_age(b);
            let glide = self.f[a + F_GLIDE];
            if glide != 1.0 {
                let omega = (self.f[a + F_OMEGA] * glide).min(2.9);
                self.f[a + F_OMEGA] = omega;
                self.f[a + F_C1] = 2.0 * libm::sqrt(c2.max(0.0)) * libm::cos(omega);
            }
            r += 1;
        }
        true
    }

    fn bump_age(&mut self, b: usize) {
        self.i[b + I_AGE] = self.i[b + I_AGE].saturating_add(1);
    }

    fn audible(&self, spec: &RingSpec) -> bool {
        let hz = spec.hz;
        let decay = spec.decay;
        if !hz.is_finite() || !decay.is_finite() || hz <= 0.0 || decay <= 0.0 {
            return false;
        }
        let omega = core::f64::consts::TAU * hz / self.rate;
        if !omega.is_finite() || omega > 2.9 {
            return false;
        }
        if !spec.gain_l.is_finite() || !spec.gain_r.is_finite() {
            return false;
        }
        let loudest = spec.gain_l.abs().max(spec.gain_r.abs());
        if loudest <= 2.0e-6 {
            return false;
        }
        libm::exp(-decay / self.rate) > 1.0e-12
    }

    fn write(&mut self, r: usize, spec: &RingSpec) {
        let omega = core::f64::consts::TAU * spec.hz / self.rate;
        let radius = libm::exp(-spec.decay / self.rate);
        let a = r * FS;
        self.f[a + F_Y1] = -libm::sin(omega) / radius;
        self.f[a + F_Y2] = -libm::sin(2.0 * omega) / (radius * radius);
        self.f[a + F_C1] = 2.0 * radius * libm::cos(omega);
        self.f[a + F_C2] = radius * radius;
        self.f[a + F_GL] = spec.gain_l;
        self.f[a + F_GR] = spec.gain_r;
        self.f[a + F_OMEGA] = omega;
        let glide = if spec.glide.is_finite() { spec.glide } else { 0.0 };
        self.f[a + F_GLIDE] = if glide == 0.0 {
            1.0
        } else {
            libm::exp((glide * BLOCK as f64) / self.rate)
        };
        let lag = math::js_round(spec.itd * self.rate).clamp(-(TAIL as i32), TAIL as i32);
        let start = math::js_round(spec.start * self.rate).max(0);
        let loudest = spec.gain_l.abs().max(spec.gain_r.abs());
        let arg = (loudest / 1.6e-5).max(1000.0);
        let life = libm::ceil((libm::log(arg) / spec.decay) * self.rate);
        let life_i = if life.is_finite() && life > 0.0 {
            if life > 1.0e9 { 1_000_000_000 } else { life as i32 }
        } else {
            1
        };
        let b = r * IS;
        self.i[b + I_START] = start;
        self.i[b + I_LIFE] = life_i;
        self.i[b + I_LAG_L] = if lag > 0 { lag } else { 0 };
        self.i[b + I_LAG_R] = if lag < 0 { -lag } else { 0 };
        self.i[b + I_AGE] = 0;
        self.i[b + I_ID] = self.alloc_id();
    }

    fn alloc_id(&mut self) -> i32 {
        let id = self.next_id;
        let mut next = id.wrapping_add(1);
        if next == 0 {
            next = 1;
        }
        self.next_id = next;
        id as i32
    }

    fn oldest(&self) -> usize {
        let mut best = 0;
        let mut age = self.i[I_AGE];
        for r in 1..self.count {
            let a = self.i[r * IS + I_AGE];
            if a > age {
                age = a;
                best = r;
            }
        }
        best
    }

    fn quietest(&self) -> usize {
        let mut any_started = false;
        for r in 0..self.count {
            if self.i[r * IS + I_START] <= 0 {
                any_started = true;
                break;
            }
        }
        let mut best = 0;
        let mut lowest = f64::INFINITY;
        for r in 0..self.count {
            let started = self.i[r * IS + I_START] <= 0;
            if any_started && !started {
                continue;
            }
            let e = self.energy(r);
            if e < lowest {
                lowest = e;
                best = r;
            }
        }
        best
    }

    fn energy(&self, r: usize) -> f64 {
        let a = r * FS;
        let y = self.f[a + F_Y1].abs() + self.f[a + F_Y2].abs();
        let g = self.f[a + F_GL].abs().max(self.f[a + F_GR].abs());
        y * g
    }

    fn remove(&mut self, r: usize) {
        self.count -= 1;
        let last = self.count;
        if r == last {
            return;
        }
        let from_f = last * FS;
        let to_f = r * FS;
        for k in 0..FS {
            self.f[to_f + k] = self.f[from_f + k];
        }
        let from_i = last * IS;
        let to_i = r * IS;
        for k in 0..IS {
            self.i[to_i + k] = self.i[from_i + k];
        }
    }
}

/// Three inharmonic partials at `hz`, `2.32 * hz` and `3.73 * hz`, each damped like a bubble.
///
/// Returns how many partials were admitted. A non-positive `hz` admits none.
pub fn modal_knock(pool: &mut RingPool, hz: f64, gain: f64, policy: StealPolicy) -> u32 {
    const PARTIALS: [f64; 3] = [1.0, 2.32, 3.73];
    let mut admitted = 0u32;
    for (i, partial) in PARTIALS.iter().enumerate() {
        let freq = hz * partial;
        let scale = 1.0 + i as f64;
        let spec = RingSpec {
            start: 0.0,
            hz: freq,
            decay: bubble_decay(freq),
            gain_l: gain / scale,
            gain_r: gain / scale,
            itd: 0.0,
            glide: 0.0,
        };
        if pool.spawn(spec, policy) {
            admitted += 1;
        }
    }
    admitted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f64, gain: f64) -> RingSpec {
        RingSpec {
            start: 0.0,
            hz,
            decay: 20.0,
            gain_l: gain,
            gain_r: gain,
            itd: 0.0,
            glide: 0.0,
        }
    }

    #[test]
    fn oldest_replaces_the_lowest_index_when_ages_tie() {
        let mut pool = RingPool::new(48_000.0, 2);
        assert!(pool.spawn(tone(400.0, 0.05), StealPolicy::Oldest));
        assert!(pool.spawn(tone(400.0, 0.8), StealPolicy::Oldest));
        assert!(pool.spawn(tone(900.0, 0.2), StealPolicy::Oldest));
        assert_eq!(pool.active(), 2);
        assert_eq!(pool.stolen(), 1);
        assert_eq!(pool.refused(), 0);
        assert!((pool.voice_hz(0) - 900.0).abs() < 1.0);
        assert!((pool.voice_gain(1) - 0.8).abs() < 1e-9);
    }

    #[test]
    fn quietest_keeps_the_loud_voice() {
        let mut pool = RingPool::new(48_000.0, 2);
        assert!(pool.spawn(tone(400.0, 0.05), StealPolicy::Quietest));
        assert!(pool.spawn(tone(400.0, 0.8), StealPolicy::Quietest));
        assert!(pool.spawn(tone(900.0, 0.2), StealPolicy::Quietest));
        assert_eq!(pool.stolen(), 1);
        assert!((pool.voice_gain(1) - 0.8).abs() < 1e-9);
        assert!((pool.voice_hz(0) - 900.0).abs() < 1.0);
    }

    #[test]
    fn none_refuses_when_full() {
        let mut pool = RingPool::new(48_000.0, 2);
        assert!(pool.spawn(tone(400.0, 0.05), StealPolicy::None));
        assert!(pool.spawn(tone(400.0, 0.8), StealPolicy::None));
        assert!(!pool.spawn(tone(900.0, 0.2), StealPolicy::None));
        assert_eq!(pool.refused(), 1);
        assert_eq!(pool.stolen(), 0);
        assert_eq!(pool.active(), 2);
        assert!((pool.voice_gain(0) - 0.05).abs() < 1e-9);
        assert!((pool.voice_gain(1) - 0.8).abs() < 1e-9);
    }

    #[test]
    fn a_silent_spec_is_not_a_refusal() {
        let mut pool = RingPool::new(48_000.0, 1);
        assert!(pool.spawn(tone(400.0, 0.2), StealPolicy::None));
        assert!(!pool.spawn(tone(500.0, 0.0), StealPolicy::None));
        assert_eq!(pool.refused(), 0);
        assert_eq!(pool.stolen(), 0);
        assert_eq!(pool.active(), 1);
        assert!((pool.voice_hz(0) - 400.0).abs() < 1.0);
    }

    #[test]
    fn bubble_helpers_match_the_closed_form() {
        assert_eq!(bubble_hz(0.01), 3.26 / 0.01);
        assert_eq!(bubble_hz(0.0), 0.0);
        let hz = 1000.0;
        let expect = 16.0 + 0.0399 * hz + 0.001223 * hz * libm::sqrt(hz);
        assert!((bubble_decay(hz) - expect).abs() < 1e-9);
        assert_eq!(bubble_decay(-1.0), 0.0);
    }

    #[test]
    fn modal_knock_admits_three_partials() {
        let mut pool = RingPool::new(48_000.0, 8);
        let n = modal_knock(&mut pool, 200.0, 0.1, StealPolicy::None);
        assert_eq!(n, 3);
        assert_eq!(pool.active(), 3);
    }

    #[test]
    fn a_spawned_voice_renders_a_nonzero_block() {
        let mut pool = RingPool::new(48_000.0, 4);
        assert!(!pool.render());
        assert!(pool.spawn(tone(440.0, 0.2), StealPolicy::Oldest));
        assert!(pool.render());
        let sum: f64 = pool
            .block_left()
            .iter()
            .chain(pool.block_right())
            .map(|sample| sample.abs())
            .sum();
        assert!(sum > 0.0);
    }
}
