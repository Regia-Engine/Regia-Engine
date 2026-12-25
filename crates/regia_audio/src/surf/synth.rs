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

//! Eight world-fixed sectors of band-limited surf noise, plus bubble grains.
//!
//! Each sector is six bands of noise. Band gains follow breaking, swash, foam
//! and a distant bed. Close water is also separate two-pole grains. Direction
//! is equal-power pan, a distance term of about 0.02 dB per metre, and a short
//! interaural delay. No head-related transfer and no samples.

use super::math::{self, BLOCK, INT_TO_UNIT, db_to_gain, follow_coef, lcg, nearness};
use super::random::{Random, Wander, WanderBank};
use super::rings::{RingPool, RingSpec};
use crate::StealPolicy;

const SECTORS: usize = 8;
const BANDS: usize = 6;
const STATES: usize = 22;
const KINDS: usize = 4;
const HIST: usize = 80;

const POP: usize = 0;
const GURGLE: usize = 1;
const TRICKLE: usize = 2;
const SPRAY: usize = 3;

const CONTRAST: f64 = 1.5;
const CONTRAST_SECONDS: f64 = 14.0;
const SETTLE_SECONDS: f64 = 0.6;
const SWING: f64 = 1.4;
const FOAM_MARGIN: f64 = 1.2;
const EAR_HEIGHT: f64 = 1.5;
const COMMON_DB: f64 = 1.5;
const GRAIN_CEILING: f64 = 0.045;

const BREAKING: [f64; BANDS] = [0.44, 0.56, 0.36, 0.085, 0.0044, 0.0008];
const BREAKING_SLOPE: [f64; BANDS] = [1.22, 1.2, 1.04, 0.86, 0.76, 0.72];
const SWASH: [f64; BANDS] = [0.006, 0.018, 0.04, 0.042, 0.004, 0.001];
const FOAM: [f64; BANDS] = [0.0, 0.0, 0.0007, 0.006, 0.0012, 0.0005];
const SCREENING: [f64; BANDS] = [0.9, 1.0, 1.0, 1.5, 1.8, 1.9];
const BED: [f64; BANDS] = [0.00004, 0.00055, 0.00073, 0.00019, 0.000007, 0.0000015];
const WANDER_DB: [f64; BANDS] = [2.6, 2.5, 2.3, 2.2, 2.2, 2.2];
const ROUGH_DB: [f64; BANDS] = [0.0, 1.0, 1.5, 2.0, 2.4, 2.6];
const CORNERS: [f64; BANDS] = [105.0, 320.0, 900.0, 2400.0, 6000.0, 10000.0];
const WALK_TAU: [f64; 16] = [
    0.6, 0.5, 0.36, 0.25, 0.17, 0.12, 0.05, 0.04, 0.022, 0.013, 0.008, 0.006, 0.9, 3.5, 0.1, 0.6,
];

const WALKS: usize = 16;
const GUST: usize = 12;
const FAR: usize = 13;
const CLUSTER: usize = 14;
const CLUSTER_SLOW: usize = 15;

const FOAM_GRAINS: f64 = 0.00007;
const BREAKING_GRAINS: f64 = 0.0009;
const TRICKLE_GRAINS: f64 = 0.00018;
const SPRAY_GRAINS: f64 = 0.000008;

struct Sector {
    azimuth: f64,
    seaward: f64,
    breaking: f64,
    swash: f64,
    foam: f64,
    distance: f64,
    reach: f64,
    breaking1: f64,
    swash1: f64,
    foam1: f64,
    slow_breaking: f64,
    drained: f64,
    trickle: f64,
    rise: f64,
    surge_envelope: f64,
    surge_target: f64,
    surge_band: f64,
    surge_attack: f64,
    surge_release: f64,
    lean: f64,
    x: f64,
    z: f64,
    target_breaking: f64,
    target_swash: f64,
    target_foam: f64,
    target_distance: f64,
    gains: [f64; BANDS],
    states: [f64; STATES],
    until: [f64; KINDS],
    hist: [f64; HIST],
    hist_i: usize,
}

impl Sector {
    fn new(index: usize) -> Self {
        let azimuth = index as f64 * core::f64::consts::FRAC_PI_4;
        Self {
            azimuth,
            seaward: 0.5 - 0.5 * libm::sin(azimuth),
            breaking: 0.0,
            swash: 0.0,
            foam: 0.0,
            distance: 20.0,
            reach: 20.0,
            breaking1: 0.0,
            swash1: 0.0,
            foam1: 0.0,
            slow_breaking: 0.0,
            drained: 0.0,
            trickle: 0.0,
            rise: 0.0,
            surge_envelope: 0.0,
            surge_target: 0.0,
            surge_band: 2.0,
            surge_attack: 0.02,
            surge_release: 0.01,
            lean: 0.0,
            x: libm::cos(azimuth),
            z: libm::sin(azimuth),
            target_breaking: 0.0,
            target_swash: 0.0,
            target_foam: 0.0,
            target_distance: 20.0,
            gains: [0.0; BANDS],
            states: [0.0; STATES],
            until: [1.0; KINDS],
            hist: [0.0; HIST],
            hist_i: 0,
        }
    }

    fn follow(&mut self, up: f64, down: f64, slow: f64, drain: f64) {
        let b = self.target_breaking;
        let coef = if b > self.breaking1 { up } else { down };
        self.breaking1 += (b - self.breaking1) * coef;
        let coef = if self.breaking1 > self.breaking { up } else { down };
        self.breaking += (self.breaking1 - self.breaking) * coef;
        let s = self.target_swash;
        let coef = if s > self.swash1 { up } else { down };
        self.swash1 += (s - self.swash1) * coef;
        let coef = if self.swash1 > self.swash { up } else { down };
        self.swash += (self.swash1 - self.swash) * coef;
        self.foam1 += (self.target_foam - self.foam1) * down;
        self.foam += (self.foam1 - self.foam) * down;
        self.distance += (self.target_distance - self.distance) * down;
        self.slow_breaking += (self.breaking - self.slow_breaking) * slow;
        self.rise = (self.breaking - self.slow_breaking).max(0.0);
        self.drained = if self.swash > self.drained {
            self.swash
        } else {
            self.drained + (self.swash - self.drained) * drain
        };
        self.trickle = (self.drained - 0.75 * self.swash - 0.6 * self.breaking).clamp(0.0, 1.0);
    }
}

struct GrainTone {
    hz: f64,
    decay: f64,
    glide: f64,
    spread: f64,
    level: f64,
}

/// Surf noise and grains for one listener block.
pub(crate) struct Synth {
    sectors: [Sector; SECTORS],
    bubbles: RingPool,
    swing: Wander,
    walks: WanderBank,
    rng: Random,
    rate: f64,
    block_rate: f64,
    density: f64,
    mono: [f64; BLOCK],
    target: [f64; BANDS],
    corners: [f64; BANDS],
    up: f64,
    down: f64,
    slow: f64,
    drain: f64,
    shore_follow: f64,
    shore: f64,
    shore_distance: f64,
    sea_state: f64,
    bed_gain: f64,
    gain_surf: f64,
    foam_gain: f64,
    common: f64,
    bed: f64,
    inland: f64,
    lift: f64,
    mean: f64,
    known: f64,
    seen_jumps: i32,
    pose_jumps: i32,
}

impl Synth {
    pub(crate) fn new(sample_rate: f64, seed: i32, voice_cap: usize) -> Self {
        let rate = math::sane_rate(sample_rate);
        let block_rate = rate / BLOCK as f64;
        let corners = core::array::from_fn(|i| math::lowpass_coef(CORNERS[i], rate));
        Self {
            sectors: core::array::from_fn(Sector::new),
            bubbles: RingPool::new(rate, voice_cap),
            swing: Wander::new(0.75, block_rate),
            walks: WanderBank::new(&WALK_TAU, SECTORS, block_rate),
            rng: Random::new(seed),
            rate,
            block_rate,
            density: math::noise_gain(rate),
            mono: [0.0; BLOCK],
            target: [0.0; BANDS],
            corners,
            up: follow_coef(0.042, block_rate),
            down: follow_coef(0.12, block_rate),
            slow: follow_coef(0.9, block_rate),
            drain: follow_coef(2.2, block_rate),
            shore_follow: follow_coef(0.4, block_rate),
            shore: 10.0,
            shore_distance: 10.0,
            sea_state: 0.4,
            bed_gain: 1.0,
            gain_surf: 1.0,
            foam_gain: 1.0,
            common: 0.0,
            bed: 0.0,
            inland: 1.0,
            lift: 0.0,
            mean: 0.0,
            known: 0.0,
            seen_jumps: -1,
            pose_jumps: 0,
        }
    }

    pub(crate) fn set_controls(&mut self, shore_m: f64, sea: f64, bed_gain: f64) {
        self.shore_distance = if shore_m.is_finite() { shore_m } else { 10.0 };
        self.sea_state = if sea.is_finite() { sea } else { 0.0 };
        self.bed_gain = if bed_gain.is_finite() {
            bed_gain.clamp(0.0, 4.0)
        } else {
            0.0
        };
    }

    pub(crate) fn clear_targets(&mut self) {
        for sector in &mut self.sectors {
            sector.target_breaking = 0.0;
            sector.target_swash = 0.0;
            sector.target_foam = 0.0;
            sector.target_distance = f64::INFINITY;
        }
    }

    pub(crate) fn raise_sector(&mut self, index: usize, breaking: f64, swash: f64, foam: f64, distance: f64) {
        let sector = &mut self.sectors[index];
        if breaking > sector.target_breaking {
            sector.target_breaking = breaking;
        }
        if swash > sector.target_swash {
            sector.target_swash = swash;
        }
        if foam > sector.target_foam {
            sector.target_foam = foam;
        }
        if distance < sector.target_distance {
            sector.target_distance = distance;
        }
    }

    pub(crate) fn finish_targets(&mut self) {
        for sector in &mut self.sectors {
            if !sector.target_distance.is_finite() {
                sector.target_distance = 20.0;
            }
        }
    }

    pub(crate) fn render(&mut self, policy: StealPolicy, out_l: &mut [f64], out_r: &mut [f64]) {
        debug_assert!(out_l.len() >= BLOCK && out_r.len() >= BLOCK);
        self.advance_shore();
        self.swing.step(&mut self.rng);
        self.walks.step(&mut self.rng);
        self.common = COMMON_DB * self.swing.value();
        self.follow_sectors();
        self.contrast();
        self.mix_sectors(policy, out_l, out_r);
        self.mix_rings(out_l, out_r);
    }

    /// Sum of the followed breaking, swash and foam amplitudes.
    pub(crate) fn amplitude_sums(&self) -> (f64, f64, f64) {
        let mut breaking = 0.0;
        let mut swash = 0.0;
        let mut foam = 0.0;
        for sector in &self.sectors {
            breaking += sector.breaking;
            swash += sector.swash;
            foam += sector.foam;
        }
        (breaking, swash, foam)
    }

    pub(crate) fn voices_active(&self) -> u32 {
        u32::try_from(self.bubbles.active()).unwrap_or(u32::MAX)
    }

    pub(crate) fn voices_stolen(&self) -> u64 {
        self.bubbles.stolen()
    }

    pub(crate) fn voices_refused(&self) -> u64 {
        self.bubbles.refused()
    }

    pub(crate) fn set_voice_cap(&mut self, cap: usize) {
        self.bubbles.set_cap(cap);
    }

    pub(crate) fn clear_voices(&mut self) {
        self.bubbles.clear();
    }

    fn advance_shore(&mut self) {
        self.shore += (self.shore_distance - self.shore) * self.shore_follow;
        // Pose height is 0, so the dune term is 0 and inland stays 1.
        let ashore = (self.shore - 3.0).max(0.0) * math::smoothstep(1.2, 1.9, 0.0);
        self.inland = db_to_gain(-24.0 * (1.0 - libm::exp(-ashore / 30.0)));
        let open = 1.0 / (1.0 + self.shore.max(0.0) / 35.0);
        let sea = self.sea_state.min(1.2);
        let bed = self.bed_gain;
        self.bed = (0.25 + 0.95 * sea) * bed * bed * open * open * libm::sqrt(open);
    }

    fn follow_sectors(&mut self) {
        let up = self.up;
        let down = self.down;
        let slow = self.slow;
        let drain = self.drain;
        for sector in &mut self.sectors {
            sector.follow(up, down, slow, drain);
        }
    }

    fn contrast(&mut self) {
        let mut total = 1e-4;
        for sector in &self.sectors {
            total += sector.breaking * sector.breaking;
        }
        let level = libm::log(total);
        if self.pose_jumps != self.seen_jumps {
            self.seen_jumps = self.pose_jumps;
            self.known = 0.0;
        }
        self.known += 1.0 / self.block_rate;
        let learned = self.known - SETTLE_SECONDS;
        if learned <= 0.0 {
            self.mean = level;
            self.lift = 0.0;
            return;
        }
        let memory = (0.5 + learned).min(CONTRAST_SECONDS);
        self.mean += (level - self.mean) / (memory * self.block_rate);
        let delta = (level - self.mean).clamp(-SWING, SWING);
        self.lift = (CONTRAST - 1.0) * math::smoothstep(0.0, 6.0, learned) * delta;
    }

    fn mix_sectors(&mut self, policy: StealPolicy, out_l: &mut [f64], out_r: &mut [f64]) {
        self.update_leans();
        for index in 0..SECTORS {
            self.shape(index);
            self.grains(index, policy);
            self.noise_even(index);
            self.noise_odd(index);
            self.commit_gains(index);
            self.pan(index, out_l, out_r);
        }
    }

    fn update_leans(&mut self) {
        let breaking: [f64; SECTORS] = core::array::from_fn(|i| self.sectors[i].breaking);
        let down = self.down;
        let shore = self.shore.abs() + FOAM_MARGIN;
        let reach_cap = libm::sqrt(shore * shore);
        for index in 0..SECTORS {
            let before = breaking[(index + SECTORS - 1) % SECTORS];
            let after = breaking[(index + 1) % SECTORS];
            let before2 = before * before;
            let after2 = after * after;
            let sector = &mut self.sectors[index];
            let own = sector.breaking * sector.breaking;
            let lean = (0.32 * (after2 - before2)) / (before2 + after2 + own + 0.01);
            sector.lean += (lean - sector.lean) * down;
            let azimuth = sector.azimuth + sector.lean;
            sector.x = libm::cos(azimuth);
            sector.z = libm::sin(azimuth);
            sector.reach = sector.distance.min(reach_cap);
        }
    }

    fn shape(&mut self, index: usize) {
        let walk = index * WALKS;
        let values = self.walks.values();
        let gust_w = values[walk + GUST];
        let far_w = values[walk + FAR];
        let mut wander = [0.0; BANDS];
        let mut rough = [0.0; BANDS];
        for band in 0..BANDS {
            wander[band] = values[walk + band];
            rough[band] = values[walk + BANDS + band];
        }
        let common = self.common;
        let lift = self.lift;
        let inland = self.inland;
        let bed = self.bed;
        let density = self.density;
        let loud = self.gain_surf * self.gain_surf;
        let foam_gain = self.foam_gain;
        let block_rate = self.block_rate;

        let breaking_amp = self.sectors[index].breaking;
        let swash_amp = self.sectors[index].swash;
        let foam_amp = self.sectors[index].foam;
        let rise_amp = self.sectors[index].rise;
        let seaward = self.sectors[index].seaward;
        let reach = self.sectors[index].reach;
        let mut env = self.sectors[index].surge_envelope;
        let mut surge_target = self.sectors[index].surge_target;
        let mut band_at = self.sectors[index].surge_band;
        let mut attack = self.sectors[index].surge_attack;
        let mut release = self.sectors[index].surge_release;

        if surge_target > 0.0 {
            env += (surge_target - env) * attack;
            if env > 0.85 * surge_target {
                surge_target = 0.0;
            }
        } else {
            env -= env * release;
            if self.rng.next_unit() * block_rate < 0.5 + 4.0 * breaking_amp {
                surge_target = env + 1.5 + 2.2 * self.rng.exponential();
                band_at = self.rng.range(0.3, 4.2);
                attack = follow_coef(self.rng.range(0.02, 0.07), block_rate);
                release = follow_coef(self.rng.range(0.07, 0.3), block_rate);
            }
        }

        let near = nearness(reach);
        let breaking = libm::log((breaking_amp * breaking_amp).max(1e-9)) + lift;
        let swash = swash_amp * swash_amp * loud * libm::exp(0.5 * lift);
        let foam = foam_amp * foam_amp * (1.0 - 0.7 * near) * foam_gain * foam_gain;
        let screen = if inland > 0.0 {
            2.0 * libm::log(inland)
        } else {
            -80.0
        };
        let far = bed * (0.35 + 0.65 * seaward) * libm::exp(0.5 * far_w);
        let gust = common + 1.5 * gust_w;
        let mut target = [0.0; BANDS];
        for band in 0..BANDS {
            let rise = if band == 0 {
                2.2 * rise_amp
            } else if band == 1 {
                1.1 * rise_amp
            } else {
                0.0
            };
            let close = loud * BREAKING[band] * libm::exp(BREAKING_SLOPE[band] * breaking) * (1.0 + rise)
                + swash * SWASH[band]
                + foam * FOAM[band];
            let power = close * libm::exp(SCREENING[band] * screen) + far * BED[band];
            let offset = band as f64 - band_at;
            let db = gust
                + WANDER_DB[band] * wander[band]
                + ROUGH_DB[band] * rough[band]
                + env * libm::exp(-0.5 * offset * offset);
            let power = if power.is_finite() { power.max(0.0) } else { 0.0 };
            target[band] = density * libm::sqrt(power) * db_to_gain(db.min(10.0));
        }
        // No breaking, swash, foam or bed: the log floor would still leak a hiss.
        if breaking_amp == 0.0 && swash_amp == 0.0 && foam_amp == 0.0 && bed == 0.0 {
            target = [0.0; BANDS];
        }
        self.target = target;
        let sector = &mut self.sectors[index];
        sector.surge_envelope = env;
        sector.surge_target = surge_target;
        sector.surge_band = band_at;
        sector.surge_attack = attack;
        sector.surge_release = release;
    }

    fn grains(&mut self, index: usize, policy: StealPolicy) {
        let reach = self.sectors[index].reach;
        let near = nearness(reach);
        if near < 0.04 {
            return;
        }
        let foam = self.sectors[index].foam;
        let breaking = self.sectors[index].breaking;
        let swash = self.sectors[index].swash;
        let trickle = self.sectors[index].trickle;
        let distance = self.sectors[index].distance;
        let foam_e = foam * foam;
        let breaking_e = breaking * breaking;
        let swash_e = swash * swash;
        let walk = index * WALKS;
        let cluster = self.walks.values()[walk + CLUSTER];
        let cluster_slow = self.walks.values()[walk + CLUSTER_SLOW];
        let gusts = libm::exp(0.85 * cluster + 0.5 * cluster_slow - 0.486).min(6.0);
        let gain = self.foam_gain * self.inland;
        let crowd = 1.0 + (reach / 2.5) * (reach / 2.5);
        let mut rates = [0.0; KINDS];
        let mut levels = [0.0; KINDS];
        rates[POP] = (120.0 + 900.0 * foam_e * crowd).min(1500.0) * (foam_e * 40.0).min(1.0);
        rates[GURGLE] = if breaking_e > 1e-3 {
            30.0 + 380.0 * breaking_e
        } else {
            0.0
        };
        rates[TRICKLE] = if trickle > 0.01 {
            10.0 + 110.0 * trickle
        } else {
            0.0
        };
        rates[SPRAY] = if swash_e > 1e-3 { 4.0 + 46.0 * swash_e } else { 0.0 };
        levels[POP] = FOAM_GRAINS * foam_e * near;
        levels[GURGLE] = BREAKING_GRAINS * breaking_e * nearness(distance);
        levels[TRICKLE] = TRICKLE_GRAINS * trickle * near;
        levels[SPRAY] = SPRAY_GRAINS * swash_e * near;
        let mut until = self.sectors[index].until;
        for kind in 0..KINDS {
            let rate = rates[kind];
            if rate < 1e-3 {
                continue;
            }
            let level = gain * libm::sqrt((levels[kind] / rate).max(0.0));
            until[kind] -= (rate * gusts) / self.block_rate;
            let mut spawned = 0;
            while until[kind] <= 0.0 && spawned < 32 {
                until[kind] += self.rng.exponential();
                self.spawn_grain(index, kind, level, policy);
                spawned += 1;
            }
        }
        self.sectors[index].until = until;
    }

    fn spawn_grain(&mut self, index: usize, kind: usize, level: f64, policy: StealPolicy) {
        let sx = self.sectors[index].x;
        let sz = self.sectors[index].z;
        let reach = self.sectors[index].reach;
        let distance = self.sectors[index].distance;
        let tone = grain_tone(&mut self.rng, kind, level);
        let turn = self.rng.range(-0.42, 0.42);
        let base = if kind == GURGLE { distance } else { reach };
        let d = (base * self.rng.range(0.6, 1.5)).max(0.6);
        let x = sx - sz * turn;
        let z = sz + sx * turn;
        let azimuth = libm::atan2(z, x);
        let normal = self.rng.normal();
        let spread = tone.spread;
        let wish = tone.level
            * libm::sqrt((4.0 * tone.decay).max(0.0))
            * libm::exp(spread * normal - spread * spread);
        let hz = tone.hz.max(1.0);
        let excess = (wish * wish * hz * (hz / 4000.0).max(1.0)) / (GRAIN_CEILING * GRAIN_CEILING * 4000.0);
        let amp = (wish / libm::sqrt(1.0 + excess.max(0.0))) * db_to_gain(-0.02 * d);
        let (gain_l, gain_r) = math::equal_power(azimuth);
        let spec = RingSpec {
            start: (self.rng.next_unit() * BLOCK as f64) / self.rate,
            hz: tone.hz,
            decay: tone.decay,
            gain_l: amp * gain_l,
            gain_r: amp * gain_r,
            itd: math::itd_seconds(azimuth),
            glide: tone.glide,
        };
        let _ = self.bubbles.spawn(spec, policy);
    }

    fn noise_even(&mut self, index: usize) {
        let step = 1.0 / BLOCK as f64;
        let (k0, k1, k2, k3, k4) = (
            self.corners[0],
            self.corners[1],
            self.corners[2],
            self.corners[3],
            self.corners[4],
        );
        let mut noise = self.rng.int();
        let target = self.target;
        let mut g0 = self.sectors[index].gains[0];
        let mut g2 = self.sectors[index].gains[2];
        let mut g4 = self.sectors[index].gains[4];
        let d0 = (target[0] - g0) * step;
        let d2 = (target[2] - g2) * step;
        let d4 = (target[4] - g4) * step;
        let st = self.sectors[index].states;
        let (mut a0, mut b0) = (st[0], st[1]);
        let (mut a1, mut b1) = (st[2], st[3]);
        let (mut a2, mut b2) = (st[4], st[5]);
        let (mut a3, mut b3) = (st[6], st[7]);
        let (mut a4, mut b4) = (st[8], st[9]);
        let mut mono = [0.0; BLOCK];
        for sample in &mut mono {
            noise = lcg(noise);
            let u = noise as f64 * INT_TO_UNIT;
            let w = u * u * u;
            a0 += k0 * (u - a0);
            b0 += k0 * (a0 - b0);
            a1 += k1 * (u - a1);
            b1 += k1 * (a1 - b1);
            a2 += k2 * (u - a2);
            b2 += k2 * (a2 - b2);
            a3 += k3 * (w - a3);
            b3 += k3 * (a3 - b3);
            a4 += k4 * (w - a4);
            b4 += k4 * (a4 - b4);
            *sample = g0 * b0 + g2 * (b2 - b1) + g4 * (b4 - b3);
            g0 += d0;
            g2 += d2;
            g4 += d4;
        }
        let states = &mut self.sectors[index].states;
        states[0] = a0;
        states[1] = b0;
        states[2] = a1;
        states[3] = b1;
        states[4] = a2;
        states[5] = b2;
        states[6] = a3;
        states[7] = b3;
        states[8] = a4;
        states[9] = b4;
        self.mono = mono;
    }

    fn noise_odd(&mut self, index: usize) {
        let step = 1.0 / BLOCK as f64;
        let k = self.corners;
        let mut noise = self.rng.int();
        let target = self.target;
        let mut g1 = self.sectors[index].gains[1];
        let mut g3 = self.sectors[index].gains[3];
        let mut g5 = self.sectors[index].gains[5];
        let d1 = (target[1] - g1) * step;
        let d3 = (target[3] - g3) * step;
        let d5 = (target[5] - g5) * step;
        let mut st = self.sectors[index].states;
        let (mut a0, mut b0) = (st[10], st[11]);
        let (mut a1, mut b1) = (st[12], st[13]);
        let (mut a2, mut b2) = (st[14], st[15]);
        let (mut a3, mut b3) = (st[16], st[17]);
        let (mut a4, mut b4) = (st[18], st[19]);
        let (mut a5, mut b5) = (st[20], st[21]);
        let mut mono = self.mono;
        for sample in &mut mono {
            noise = lcg(noise);
            let u = noise as f64 * INT_TO_UNIT;
            let w = u * u * u;
            a0 += k[0] * (u - a0);
            b0 += k[0] * (a0 - b0);
            a1 += k[1] * (u - a1);
            b1 += k[1] * (a1 - b1);
            a2 += k[2] * (w - a2);
            b2 += k[2] * (a2 - b2);
            a3 += k[3] * (w - a3);
            b3 += k[3] * (a3 - b3);
            a4 += k[4] * (w - a4);
            b4 += k[4] * (a4 - b4);
            a5 += k[5] * (w - a5);
            b5 += k[5] * (a5 - b5);
            *sample += g1 * (b1 - b0) + g3 * (b3 - b2) + g5 * (b5 - b4);
            g1 += d1;
            g3 += d3;
            g5 += d5;
        }
        st[10] = a0;
        st[11] = b0;
        st[12] = a1;
        st[13] = b1;
        st[14] = a2;
        st[15] = b2;
        st[16] = a3;
        st[17] = b3;
        st[18] = a4;
        st[19] = b4;
        st[20] = a5;
        st[21] = b5;
        self.sectors[index].states = st;
        self.mono = mono;
    }

    fn commit_gains(&mut self, index: usize) {
        let target = self.target;
        for state in &mut self.sectors[index].states {
            *state = math::flush(*state);
        }
        self.sectors[index].gains = target;
    }

    fn pan(&mut self, index: usize, out_l: &mut [f64], out_r: &mut [f64]) {
        let mono = self.mono;
        let azimuth = self.sectors[index].azimuth + self.sectors[index].lean;
        let distance = self.sectors[index].distance.max(EAR_HEIGHT);
        let gain = db_to_gain(-0.02 * distance);
        let (ear_l, ear_r) = math::equal_power(azimuth);
        let lag = math::js_round(math::itd_seconds(azimuth) * self.rate).clamp(-79, 79);
        let lag_l = if lag > 0 { lag as usize } else { 0 };
        let lag_r = if lag < 0 { (-lag) as usize } else { 0 };
        let mut idx = self.sectors[index].hist_i;
        for n in 0..BLOCK {
            let i = idx;
            self.sectors[index].hist[i] = mono[n];
            let left = self.sectors[index].hist[(i + HIST - lag_l) % HIST];
            let right = self.sectors[index].hist[(i + HIST - lag_r) % HIST];
            idx = (i + 1) % HIST;
            out_l[n] += left * ear_l * gain;
            out_r[n] += right * ear_r * gain;
        }
        self.sectors[index].hist_i = idx;
    }

    fn mix_rings(&mut self, out_l: &mut [f64], out_r: &mut [f64]) {
        if self.bubbles.render() {
            self.bubbles.add_block(out_l, out_r);
        }
    }
}

fn grain_tone(rng: &mut Random, kind: usize, mut level: f64) -> GrainTone {
    match kind {
        POP => {
            let hz = (4700.0 * libm::exp(0.5 * rng.normal())).clamp(1500.0, 14000.0);
            level *= libm::sqrt(4700.0 / hz);
            GrainTone {
                hz,
                decay: super::rings::bubble_decay(hz) * 1.5,
                glide: 0.0,
                spread: 0.8,
                level,
            }
        }
        GURGLE => {
            let hz = (900.0 * libm::exp(0.6 * rng.normal())).clamp(240.0, 5000.0);
            level *= libm::sqrt(900.0 / hz);
            let glide = if rng.next_unit() < 0.3 {
                rng.range(0.3, 1.8)
            } else {
                0.0
            };
            GrainTone {
                hz,
                decay: super::rings::bubble_decay(hz),
                glide,
                spread: 1.0,
                level,
            }
        }
        TRICKLE => {
            let hz = (980.0 * libm::exp(0.52 * rng.normal())).clamp(330.0, 3600.0);
            GrainTone {
                hz,
                decay: super::rings::bubble_decay(hz),
                glide: rng.range(0.6, 5.0),
                spread: 0.9,
                level,
            }
        }
        _ => {
            let hz = rng.range(1800.0, 8500.0);
            GrainTone {
                hz,
                decay: 0.4 * hz,
                glide: 0.0,
                spread: 0.6,
                level,
            }
        }
    }
}
