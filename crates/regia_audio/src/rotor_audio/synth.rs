// SPDX-License-Identifier: MPL-2.0
//! Real-time multirotor DSP synthesizer and kira voice adapter (ADR-15930).
//!
//! Synthesis blocks:
//! - Per-rotor phase-coherent additive blade-pass and electric motor whine stacks using
//!   angle-addition harmonic recurrence (two `sin_cos` calls per active rotor per sample) with
//!   per-harmonic Nyquist anti-aliasing taper.
//! - Topology-preserving transform (TPT / Cytomic) linear trapezoidal state variable filters
//!   (Zavalishin 2012; Simper 2011) for per-rotor brightness low-pass, jet-boost two-band
//!   mixing noise (Tam 1998), and cascaded two-stage air-wake broadband noise (Blake 2017).
//! - Per-sample one-pole smoothing on every frequency, amplitude, brightness, and spatial control
//!   so rapid control-rate updates never produce zipper noise.
//! - Lock-free atomic parameter publishing and per-voice CPU cost telemetry between the game
//!   thread and the audio thread (no mutexes, no heap allocations on the audio thread).

use std::f32::consts::{FRAC_1_SQRT_2, PI, SQRT_2, TAU};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use kira::{
    Frame,
    info::Info,
    sound::{PlaybackState, Sound, SoundData},
};
use regia_core::clock::Instant;

use super::{
    MAX_BPF_HARMONICS, MAX_MOTOR_HARMONIC_ORDER, MAX_ROTORS, PerRotorSynthParams, RotorAudioConfig,
    RotorSynthParams, RotorVoiceCpuStats,
};
use crate::spatial::db_to_gain;

/// Sub-block length for refreshing `tan(pi * fc / fs)` filter targets; `g` and `k` still ramp
/// linearly per sample inside each sub-block so filter sweeps stay click-free.
const SVF_SUBBLOCK: usize = 16;

/// Bandpass noise makeup gain for jet-boost rumble and hiss.
const JET_NOISE_MAKEUP: f32 = 2.2;

/// Bandpass noise makeup gain for cascaded two-stage air-wake filtering.
const WAKE_NOISE_MAKEUP: f32 = 2.8;

/// Soft headroom knee start (linear below this; smooth C1 tanh saturation above toward 0.97).
const SOFT_KNEE: f32 = 0.75;
const SOFT_HEADROOM: f32 = 0.22;

const STATE_PLAYING: u8 = 0;
const STATE_PAUSING: u8 = 1;
const STATE_PAUSED: u8 = 2;
const STATE_STOPPING: u8 = 3;
const STATE_STOPPED: u8 = 4;

const CMD_PLAY: u8 = 0;
const CMD_PAUSE: u8 = 1;
const CMD_STOP: u8 = 2;

/// Fast, deterministic xorshift64* generator for uncorrelated broadband noise layers.
#[derive(Clone, Copy, Debug)]
struct Xorshift64Star {
    state: u64,
}

impl Xorshift64Star {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed },
        }
    }

    #[inline]
    fn next_bipolar(&mut self) -> f32 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        let bits = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as u32;
        // Map 24-bit integer uniformly to [-1.0, 1.0].
        (bits as f32) * (2.0 / 16_777_216.0) - 1.0
    }
}

/// Topology-preserving transform (Cytomic) linear trapezoidal State Variable Filter.
///
/// Unconditionally stable under fast per-sample frequency modulation.
#[derive(Clone, Copy, Debug)]
struct TptSvf {
    ic1_eq: f32,
    ic2_eq: f32,
    g: f32,
    k: f32,
    dg: f32,
    dk: f32,
}

impl Default for TptSvf {
    fn default() -> Self {
        Self {
            ic1_eq: 0.0,
            ic2_eq: 0.0,
            g: 0.05,
            k: SQRT_2,
            dg: 0.0,
            dk: 0.0,
        }
    }
}

impl TptSvf {
    #[inline]
    fn target_gk(cutoff_hz: f32, q: f32, sample_rate: f32) -> (f32, f32) {
        let nyq_cap = (sample_rate * 0.45).max(20.0);
        let fc = if cutoff_hz.is_finite() {
            cutoff_hz.clamp(15.0, nyq_cap)
        } else {
            1_000.0f32.min(nyq_cap)
        };
        let q = if q.is_finite() {
            q.clamp(0.25, 16.0)
        } else {
            FRAC_1_SQRT_2
        };
        let g = (PI * fc / sample_rate.max(1.0)).tan();
        (g, 1.0 / q)
    }

    fn snap(&mut self, cutoff_hz: f32, q: f32, sample_rate: f32) {
        let (g, k) = Self::target_gk(cutoff_hz, q, sample_rate);
        self.g = g;
        self.k = k;
        self.dg = 0.0;
        self.dk = 0.0;
    }

    #[inline]
    fn set_ramp(&mut self, cutoff_hz: f32, q: f32, sample_rate: f32, steps: usize) {
        let (g_t, k_t) = Self::target_gk(cutoff_hz, q, sample_rate);
        let inv = 1.0 / steps.max(1) as f32;
        self.dg = (g_t - self.g) * inv;
        self.dk = (k_t - self.k) * inv;
    }

    #[inline]
    fn tick(&mut self, input: f32) -> (f32, f32) {
        self.g += self.dg;
        self.k += self.dk;
        let v0 = if input.is_finite() { input } else { 0.0 };
        let a1 = 1.0 / (1.0 + self.g * (self.g + self.k));
        let a2 = self.g * a1;
        let a3 = self.g * a2;
        let v3 = v0 - self.ic2_eq;
        let v1 = a1 * self.ic1_eq + a2 * v3;
        let v2 = self.ic2_eq + a2 * self.ic1_eq + a3 * v3;
        self.ic1_eq = 2.0 * v1 - self.ic1_eq;
        self.ic2_eq = 2.0 * v2 - self.ic2_eq;
        // Return (low-pass with DC gain 1, band-pass normalized to peak gain 1 at fc).
        (v2, self.k * v1)
    }

    #[inline]
    fn process_lp(&mut self, input: f32) -> f32 {
        self.tick(input).0
    }

    #[inline]
    fn process_bp(&mut self, input: f32) -> f32 {
        self.tick(input).1
    }
}

/// Smooth Nyquist anti-aliasing taper: 1 below `0.42 * fs`, linear ramp to 0 at `0.48 * fs`.
#[inline]
fn nyquist_taper(freq_hz: f32, sample_rate: f32) -> f32 {
    let start = sample_rate * 0.42;
    let end = sample_rate * 0.48;
    if freq_hz <= start {
        1.0
    } else if freq_hz >= end {
        0.0
    } else {
        (end - freq_hz) / (end - start)
    }
}

/// Linear below `SOFT_KNEE`, smooth C1 saturation above toward `0.97` (< 0 dBFS).
#[inline]
fn soft_ceiling(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    let ax = x.abs();
    if ax <= SOFT_KNEE {
        x
    } else {
        let excess = (ax - SOFT_KNEE) / SOFT_HEADROOM;
        x.signum() * (SOFT_KNEE + SOFT_HEADROOM * excess.tanh())
    }
}

/// Equal-power stereo pan law matching kira's `Frame::panned` (centered pan 0 -> `[1, 1]`).
#[inline]
fn pan_gains(pan: f32) -> (f32, f32) {
    let x = (pan.clamp(-1.0, 1.0) + 1.0) * 0.5;
    ((1.0 - x).sqrt() * SQRT_2, x.sqrt() * SQRT_2)
}

#[derive(Clone, Copy, Debug)]
struct RotorOscState {
    bpf_phase: f64,
    elec_phase: f64,
    bpf_hz: f32,
    elec_hz: f32,
    bpf_amp: f32,
    elec_amp: f32,
    blade_bright: f32,
    motor_bright: f32,
    cutoff_hz: f32,
    lp_svf: TptSvf,
}

impl Default for RotorOscState {
    fn default() -> Self {
        Self {
            bpf_phase: 0.0,
            elec_phase: 0.0,
            bpf_hz: 0.0,
            elec_hz: 0.0,
            bpf_amp: 0.0,
            elec_amp: 0.0,
            blade_bright: 0.0,
            motor_bright: 0.0,
            cutoff_hz: 2_000.0,
            lp_svf: TptSvf::default(),
        }
    }
}

/// Pure DSP synthesizer core for a multirotor voice (no locks, no heap allocations in `render_*`).
#[derive(Clone, Debug)]
pub struct RotorSynthCore {
    sample_rate: u32,
    sample_rate_f: f32,
    inv_sample_rate: f64,
    rotor_slots: usize,
    master_gain: f32,
    slew_secs: f32,
    alpha_sample: f32,
    /// Precomputed blade harmonic weights at idle and full load (indices `0..bpf_harmonics`).
    bpf_harmonics: usize,
    bpf_idle_w: [f32; MAX_BPF_HARMONICS],
    bpf_loaded_w: [f32; MAX_BPF_HARMONICS],
    /// Precomputed motor whine weights indexed directly by harmonic order `1..=motor_max_order`.
    motor_max_order: usize,
    motor_idle_w: [f32; MAX_MOTOR_HARMONIC_ORDER as usize + 1],
    motor_loaded_w: [f32; MAX_MOTOR_HARMONIC_ORDER as usize + 1],
    /// Fixed config parameters for jet-boost filtering.
    rumble_q: f32,
    hiss_q: f32,
    hiss_share: f32,
    /// Per-rotor oscillator and brightness filter state.
    rotors: [RotorOscState; MAX_ROTORS],
    /// Jet-boost state.
    jet_amp: f32,
    jet_rumble_hz: f32,
    jet_hiss_hz: f32,
    jet_turbine_hz: f32,
    jet_turbine_amp: f32,
    jet_turbine_phase: f64,
    rumble_svf: TptSvf,
    hiss_svf: TptSvf,
    /// Air-wake state (two cascaded TPT bandpass stages for clean band selectivity).
    wake_amp: f32,
    wake_hz: f32,
    wake_q: f32,
    wake_svf_a: TptSvf,
    wake_svf_b: TptSvf,
    /// Independent deterministic noise sources.
    rng_rumble: Xorshift64Star,
    rng_hiss: Xorshift64Star,
    rng_wake: Xorshift64Star,
    /// Smoothed Doppler pitch multiplier.
    doppler: f32,
    /// True once smoothed state has been initialized.
    initialized: bool,
}

impl RotorSynthCore {
    /// Builds a synthesizer core for `config` at `sample_rate` Hz.
    #[must_use]
    pub fn new(config: &RotorAudioConfig, sample_rate: u32) -> Self {
        let rate = sample_rate.max(8_000);
        let rate_f = rate as f32;
        let slew_secs = config.smoothing.synth_slew_secs.clamp(0.001, 0.5);
        let alpha_sample = 1.0 - (-1.0 / (slew_secs * rate_f)).exp();

        let bpf_harmonics = usize::from(config.blade.harmonics).clamp(1, MAX_BPF_HARMONICS);
        let mut bpf_idle_w = [0.0f32; MAX_BPF_HARMONICS];
        let mut bpf_loaded_w = [0.0f32; MAX_BPF_HARMONICS];
        let mut loaded_sum = 0.0f32;
        for h in 0..bpf_harmonics {
            let order = (h + 1) as f32;
            bpf_idle_w[h] = order.powf(-config.blade.rolloff_idle);
            bpf_loaded_w[h] = order.powf(-config.blade.rolloff_loaded);
            loaded_sum += bpf_loaded_w[h];
        }
        let inv_bpf_norm = 1.0 / loaded_sum.max(1.0);
        for h in 0..bpf_harmonics {
            bpf_idle_w[h] *= inv_bpf_norm;
            bpf_loaded_w[h] *= inv_bpf_norm;
        }

        let mut motor_idle_w = [0.0f32; MAX_MOTOR_HARMONIC_ORDER as usize + 1];
        let mut motor_loaded_w = [0.0f32; MAX_MOTOR_HARMONIC_ORDER as usize + 1];
        let mut motor_max_order = 1usize;
        let mut motor_sum = 0.0f32;
        for &order_u8 in &config.motor.harmonic_orders {
            let order = usize::from(order_u8);
            if order == 0 || order > MAX_MOTOR_HARMONIC_ORDER as usize {
                continue;
            }
            motor_max_order = motor_max_order.max(order);
            let of = order as f32;
            let iw = of.powf(-config.motor.rolloff_idle);
            let lw = of.powf(-config.motor.rolloff_loaded);
            motor_idle_w[order] += iw;
            motor_loaded_w[order] += lw;
            motor_sum += lw;
        }
        let inv_motor_norm = 1.0 / motor_sum.max(1.0);
        for order in 1..=motor_max_order {
            motor_idle_w[order] *= inv_motor_norm;
            motor_loaded_w[order] *= inv_motor_norm;
        }

        let mut rotors = [RotorOscState::default(); MAX_ROTORS];
        for (i, r) in rotors.iter_mut().enumerate() {
            // Mild deterministic phase stagger within < 0.25 cycles: unison stays coherent while
            // detuned rotors beat naturally with full depth.
            r.bpf_phase = (i as f64) * 0.035;
            r.elec_phase = (i as f64) * 0.055;
            r.cutoff_hz = config.blade.cutoff_idle_hz;
            r.lp_svf.snap(r.cutoff_hz, FRAC_1_SQRT_2, rate_f);
        }

        let mut rumble_svf = TptSvf::default();
        rumble_svf.snap(config.jet_boost.rumble_min_hz, config.jet_boost.rumble_q, rate_f);
        let mut hiss_svf = TptSvf::default();
        hiss_svf.snap(config.jet_boost.hiss_min_hz, config.jet_boost.hiss_q, rate_f);
        let mut wake_svf_a = TptSvf::default();
        wake_svf_a.snap(config.air_wake.band_min_hz, config.air_wake.band_q, rate_f);
        let mut wake_svf_b = TptSvf::default();
        wake_svf_b.snap(config.air_wake.band_min_hz, config.air_wake.band_q, rate_f);

        let seed = config.seed;
        Self {
            sample_rate: rate,
            sample_rate_f: rate_f,
            inv_sample_rate: 1.0 / f64::from(rate),
            rotor_slots: config.rotor_count.clamp(1, MAX_ROTORS),
            master_gain: db_to_gain(config.master_gain_db),
            slew_secs,
            alpha_sample,
            bpf_harmonics,
            bpf_idle_w,
            bpf_loaded_w,
            motor_max_order,
            motor_idle_w,
            motor_loaded_w,
            rumble_q: config.jet_boost.rumble_q,
            hiss_q: config.jet_boost.hiss_q,
            hiss_share: config.jet_boost.hiss_share,
            rotors,
            jet_amp: 0.0,
            jet_rumble_hz: config.jet_boost.rumble_min_hz,
            jet_hiss_hz: config.jet_boost.hiss_min_hz,
            jet_turbine_hz: config.jet_boost.turbine_min_hz,
            jet_turbine_amp: 0.0,
            jet_turbine_phase: 0.0,
            rumble_svf,
            hiss_svf,
            wake_amp: 0.0,
            wake_hz: config.air_wake.band_min_hz,
            wake_q: config.air_wake.band_q,
            wake_svf_a,
            wake_svf_b,
            rng_rumble: Xorshift64Star::new(seed ^ 0xA5A5_1234_5678_9ABC),
            rng_hiss: Xorshift64Star::new(seed ^ 0x5A5A_FEDC_BA98_7654),
            rng_wake: Xorshift64Star::new(seed ^ 0x3C3C_0F0F_1E1E_2D2D),
            doppler: 1.0,
            initialized: false,
        }
    }

    /// Updates sample rate if the mixer opened at a rate different from the initial hint.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let rate = sample_rate.max(8_000);
        if rate == self.sample_rate {
            return;
        }
        self.sample_rate = rate;
        self.sample_rate_f = rate as f32;
        self.inv_sample_rate = 1.0 / f64::from(rate);
        self.alpha_sample = 1.0 - (-1.0 / (self.slew_secs * self.sample_rate_f)).exp();
    }

    /// Snaps per-sample smoothers directly to `params` (useful for steady-state tests and probes).
    pub fn snap_to(&mut self, params: &RotorSynthParams) {
        let rate_f = self.sample_rate_f;
        for i in 0..self.rotor_slots {
            let p = &params.rotors[i];
            let r = &mut self.rotors[i];
            r.bpf_hz = p.blade_pass_hz.max(0.0);
            r.elec_hz = p.electrical_hz.max(0.0);
            r.bpf_amp = p.blade_amplitude.max(0.0);
            r.elec_amp = p.motor_amplitude.max(0.0);
            r.blade_bright = p.blade_brightness.clamp(0.0, 1.0);
            r.motor_bright = p.motor_brightness.clamp(0.0, 1.0);
            r.cutoff_hz = p.blade_cutoff_hz.max(100.0);
            r.lp_svf.snap(r.cutoff_hz * self.doppler, FRAC_1_SQRT_2, rate_f);
        }
        self.jet_amp = params.jet_boost.amplitude.max(0.0);
        self.jet_rumble_hz = params.jet_boost.rumble_hz.max(20.0);
        self.jet_hiss_hz = params.jet_boost.hiss_hz.max(20.0);
        self.jet_turbine_hz = params.jet_boost.turbine_hz.max(20.0);
        self.jet_turbine_amp = params.jet_boost.turbine_amplitude.max(0.0);
        self.rumble_svf
            .snap(self.jet_rumble_hz * self.doppler, self.rumble_q, rate_f);
        self.hiss_svf
            .snap(self.jet_hiss_hz * self.doppler, self.hiss_q, rate_f);

        self.wake_amp = params.air_wake.amplitude.max(0.0);
        self.wake_hz = params.air_wake.band_center_hz.max(20.0);
        self.wake_q = params.air_wake.band_q.clamp(0.25, 12.0);
        self.wake_svf_a
            .snap(self.wake_hz * self.doppler, self.wake_q, rate_f);
        self.wake_svf_b
            .snap(self.wake_hz * self.doppler, self.wake_q, rate_f);
        self.initialized = true;
    }

    /// Renders mono samples into `out` at the given Doppler pitch multiplier. Allocation-free.
    pub fn render_mono(&mut self, params: &RotorSynthParams, doppler_pitch: f32, out: &mut [f32]) {
        if out.is_empty() {
            return;
        }
        let target_doppler = if doppler_pitch.is_finite() {
            doppler_pitch.clamp(0.1, 4.0)
        } else {
            1.0
        };
        if !self.initialized {
            self.doppler = target_doppler;
            self.snap_to(params);
        }

        let rate_f = self.sample_rate_f;
        let inv_fs = self.inv_sample_rate;
        let alpha = self.alpha_sample;
        let slot_count = self.rotor_slots;
        let active_norm = 1.0 / params.active_rotors.clamp(1, slot_count) as f32;
        let rumble_weight = 1.0 - self.hiss_share;
        let hiss_weight = self.hiss_share;

        let mut offset = 0usize;
        while offset < out.len() {
            let chunk_len = (out.len() - offset).min(SVF_SUBBLOCK);
            let sub = &mut out[offset..offset + chunk_len];

            // Refresh filter coefficient ramps once per 16-sample sub-block (still stepped smoothly
            // per sample inside `TptSvf::tick`).
            for i in 0..slot_count {
                let r = &mut self.rotors[i];
                if r.bpf_amp > 1e-6 || params.rotors[i].blade_amplitude > 1e-6 {
                    r.lp_svf
                        .set_ramp(r.cutoff_hz * self.doppler, FRAC_1_SQRT_2, rate_f, chunk_len);
                }
            }
            let jet_active = self.jet_amp > 1e-6
                || params.jet_boost.amplitude > 1e-6
                || self.jet_turbine_amp > 1e-6
                || params.jet_boost.turbine_amplitude > 1e-6;
            if jet_active {
                self.rumble_svf.set_ramp(
                    self.jet_rumble_hz * self.doppler,
                    self.rumble_q,
                    rate_f,
                    chunk_len,
                );
                self.hiss_svf
                    .set_ramp(self.jet_hiss_hz * self.doppler, self.hiss_q, rate_f, chunk_len);
            }
            let wake_active = self.wake_amp > 1e-6 || params.air_wake.amplitude > 1e-6;
            if wake_active {
                let target_fc = self.wake_hz * self.doppler;
                self.wake_svf_a
                    .set_ramp(target_fc, self.wake_q, rate_f, chunk_len);
                self.wake_svf_b
                    .set_ramp(target_fc, self.wake_q, rate_f, chunk_len);
            }

            for slot in sub.iter_mut() {
                self.doppler += alpha * (target_doppler - self.doppler);
                let doppler = self.doppler;
                let mut rotor_sum = 0.0f32;

                for i in 0..slot_count {
                    let tp = &params.rotors[i];
                    let r = &mut self.rotors[i];
                    r.bpf_hz += alpha * (tp.blade_pass_hz - r.bpf_hz);
                    r.elec_hz += alpha * (tp.electrical_hz - r.elec_hz);
                    r.bpf_amp += alpha * (tp.blade_amplitude - r.bpf_amp);
                    r.elec_amp += alpha * (tp.motor_amplitude - r.elec_amp);
                    r.blade_bright += alpha * (tp.blade_brightness - r.blade_bright);
                    r.motor_bright += alpha * (tp.motor_brightness - r.motor_bright);
                    r.cutoff_hz += alpha * (tp.blade_cutoff_hz - r.cutoff_hz);

                    // Blade-pass harmonic stack via angle-addition recurrence.
                    if r.bpf_amp > 1e-6 && r.bpf_hz > 0.1 {
                        let eff_bpf = r.bpf_hz * doppler;
                        r.bpf_phase = (r.bpf_phase + f64::from(eff_bpf) * inv_fs).fract();
                        let (s1, c1) = (TAU * r.bpf_phase as f32).sin_cos();
                        let (mut s, mut c) = (s1, c1);
                        let bright = r.blade_bright;
                        let mut stack = 0.0f32;
                        for h in 0..self.bpf_harmonics {
                            let freq = eff_bpf * (h + 1) as f32;
                            let aa = nyquist_taper(freq, rate_f);
                            let w = self.bpf_idle_w[h] + bright * (self.bpf_loaded_w[h] - self.bpf_idle_w[h]);
                            stack += s * w * aa;
                            let next_s = s * c1 + c * s1;
                            let next_c = c * c1 - s * s1;
                            s = next_s;
                            c = next_c;
                        }
                        let filtered = r.lp_svf.process_lp(stack);
                        rotor_sum += filtered * r.bpf_amp;
                    }

                    // Brushless electric motor whine harmonic stack.
                    if r.elec_amp > 1e-6 && r.elec_hz > 0.1 {
                        let eff_elec = r.elec_hz * doppler;
                        r.elec_phase = (r.elec_phase + f64::from(eff_elec) * inv_fs).fract();
                        let (s1, c1) = (TAU * r.elec_phase as f32).sin_cos();
                        let (mut s, mut c) = (s1, c1);
                        let mb = r.motor_bright;
                        let mut whine = 0.0f32;
                        for h in 1..=self.motor_max_order {
                            let w =
                                self.motor_idle_w[h] + mb * (self.motor_loaded_w[h] - self.motor_idle_w[h]);
                            if w > 0.0 {
                                let freq = eff_elec * h as f32;
                                let aa = nyquist_taper(freq, rate_f);
                                whine += s * w * aa;
                            }
                            let next_s = s * c1 + c * s1;
                            let next_c = c * c1 - s * s1;
                            s = next_s;
                            c = next_c;
                        }
                        rotor_sum += whine * r.elec_amp;
                    }
                }

                let mut sample = rotor_sum * active_norm;

                // Jet-boost layer (two-band mixing noise + optional turbine spool tone).
                self.jet_amp += alpha * (params.jet_boost.amplitude - self.jet_amp);
                self.jet_rumble_hz += alpha * (params.jet_boost.rumble_hz - self.jet_rumble_hz);
                self.jet_hiss_hz += alpha * (params.jet_boost.hiss_hz - self.jet_hiss_hz);
                self.jet_turbine_hz += alpha * (params.jet_boost.turbine_hz - self.jet_turbine_hz);
                self.jet_turbine_amp += alpha * (params.jet_boost.turbine_amplitude - self.jet_turbine_amp);
                if jet_active {
                    let n_rumble = self.rng_rumble.next_bipolar();
                    let n_hiss = self.rng_hiss.next_bipolar();
                    let rumble = self.rumble_svf.process_bp(n_rumble);
                    let hiss = self.hiss_svf.process_bp(n_hiss);
                    sample += (rumble * rumble_weight + hiss * hiss_weight) * JET_NOISE_MAKEUP * self.jet_amp;
                    if self.jet_turbine_amp > 1e-6 {
                        let eff_t = self.jet_turbine_hz * doppler;
                        self.jet_turbine_phase = (self.jet_turbine_phase + f64::from(eff_t) * inv_fs).fract();
                        let aa = nyquist_taper(eff_t, rate_f);
                        sample += (TAU * self.jet_turbine_phase as f32).sin() * aa * self.jet_turbine_amp;
                    }
                }

                // Air-wake broadband noise layer (two-stage cascaded bandpass following airspeed).
                self.wake_amp += alpha * (params.air_wake.amplitude - self.wake_amp);
                self.wake_hz += alpha * (params.air_wake.band_center_hz - self.wake_hz);
                self.wake_q += alpha * (params.air_wake.band_q - self.wake_q);
                if wake_active {
                    let n = self.rng_wake.next_bipolar();
                    let bp1 = self.wake_svf_a.process_bp(n);
                    let bp2 = self.wake_svf_b.process_bp(bp1);
                    sample += bp2 * WAKE_NOISE_MAKEUP * self.wake_amp;
                }

                *slot = soft_ceiling(sample * self.master_gain);
            }
            offset += chunk_len;
        }
    }

    /// Renders stereo frames into `out` with output gain, stereo pan, and Doppler pitch.
    /// Allocation-free.
    pub fn render_frames(
        &mut self,
        params: &RotorSynthParams,
        gain: f32,
        pan: f32,
        doppler_pitch: f32,
        out: &mut [Frame],
    ) {
        let mut mono = [0.0f32; 64];
        let (gl, gr) = pan_gains(pan);
        let gain = if gain.is_finite() { gain.max(0.0) } else { 0.0 };
        let l_scale = gain * gl;
        let r_scale = gain * gr;
        let mut offset = 0usize;
        while offset < out.len() {
            let n = (out.len() - offset).min(mono.len());
            self.render_mono(params, doppler_pitch, &mut mono[..n]);
            for i in 0..n {
                let s = mono[i];
                out[offset + i] = Frame {
                    left: s * l_scale,
                    right: s * r_scale,
                };
            }
            offset += n;
        }
    }

    /// Sample rate of this core, Hz.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

/// Lock-free atomic slot for one rotor's target synthesis parameters.
#[derive(Debug)]
struct AtomicRotorSlot {
    bpf_hz: AtomicU32,
    elec_hz: AtomicU32,
    bpf_amp: AtomicU32,
    elec_amp: AtomicU32,
    blade_bright: AtomicU32,
    motor_bright: AtomicU32,
    cutoff_hz: AtomicU32,
}

impl AtomicRotorSlot {
    fn new(p: &PerRotorSynthParams) -> Self {
        Self {
            bpf_hz: AtomicU32::new(p.blade_pass_hz.to_bits()),
            elec_hz: AtomicU32::new(p.electrical_hz.to_bits()),
            bpf_amp: AtomicU32::new(p.blade_amplitude.to_bits()),
            elec_amp: AtomicU32::new(p.motor_amplitude.to_bits()),
            blade_bright: AtomicU32::new(p.blade_brightness.to_bits()),
            motor_bright: AtomicU32::new(p.motor_brightness.to_bits()),
            cutoff_hz: AtomicU32::new(p.blade_cutoff_hz.max(100.0).to_bits()),
        }
    }

    fn store(&self, p: &PerRotorSynthParams) {
        self.bpf_hz.store(p.blade_pass_hz.to_bits(), Ordering::Relaxed);
        self.elec_hz.store(p.electrical_hz.to_bits(), Ordering::Relaxed);
        self.bpf_amp.store(p.blade_amplitude.to_bits(), Ordering::Relaxed);
        self.elec_amp
            .store(p.motor_amplitude.to_bits(), Ordering::Relaxed);
        self.blade_bright
            .store(p.blade_brightness.to_bits(), Ordering::Relaxed);
        self.motor_bright
            .store(p.motor_brightness.to_bits(), Ordering::Relaxed);
        self.cutoff_hz
            .store(p.blade_cutoff_hz.max(100.0).to_bits(), Ordering::Relaxed);
    }

    fn load(&self) -> PerRotorSynthParams {
        let f = |a: &AtomicU32| f32::from_bits(a.load(Ordering::Relaxed));
        PerRotorSynthParams {
            blade_pass_hz: f(&self.bpf_hz),
            electrical_hz: f(&self.elec_hz),
            blade_amplitude: f(&self.bpf_amp),
            motor_amplitude: f(&self.elec_amp),
            blade_brightness: f(&self.blade_bright),
            motor_brightness: f(&self.motor_bright),
            blade_cutoff_hz: f(&self.cutoff_hz),
            ..PerRotorSynthParams::default()
        }
    }
}

/// Lock-free shared parameter and CPU telemetry block between the game thread and audio thread.
#[derive(Debug)]
pub struct RotorSynthShared {
    config: RotorAudioConfig,
    active_rotors: AtomicU32,
    rotors: [AtomicRotorSlot; MAX_ROTORS],
    jet_amp: AtomicU32,
    jet_rumble_hz: AtomicU32,
    jet_hiss_hz: AtomicU32,
    jet_turbine_hz: AtomicU32,
    jet_turbine_amp: AtomicU32,
    wake_amp: AtomicU32,
    wake_hz: AtomicU32,
    wake_q: AtomicU32,
    param_generation: AtomicU64,
    // Spatial / SoundInstance controls (written by game thread, smoothed per sample on audio thread).
    target_gain: AtomicU32,
    gain_fade_secs: AtomicU32,
    target_pan: AtomicU32,
    pan_fade_secs: AtomicU32,
    target_pitch: AtomicU32,
    pitch_fade_secs: AtomicU32,
    cmd: AtomicU8,
    cmd_fade_secs: AtomicU32,
    state: AtomicU8,
    // Live CPU cost telemetry (written by audio thread, read by game thread / agent methods).
    sample_rate: AtomicU32,
    blocks_rendered: AtomicU64,
    frames_rendered: AtomicU64,
    total_render_ns: AtomicU64,
    last_block_ns: AtomicU64,
    last_block_frames: AtomicU32,
    peak_us_per_frame_bits: AtomicU32,
}

impl RotorSynthShared {
    /// Creates a shared control block initialized with `config` and `initial` parameters.
    #[must_use]
    pub fn new(config: &RotorAudioConfig, initial: &RotorSynthParams, sample_rate: u32) -> Arc<Self> {
        let rotors = std::array::from_fn(|i| AtomicRotorSlot::new(&initial.rotors[i]));
        Arc::new(Self {
            config: config.clone(),
            active_rotors: AtomicU32::new(initial.active_rotors.min(MAX_ROTORS) as u32),
            rotors,
            jet_amp: AtomicU32::new(initial.jet_boost.amplitude.to_bits()),
            jet_rumble_hz: AtomicU32::new(initial.jet_boost.rumble_hz.max(20.0).to_bits()),
            jet_hiss_hz: AtomicU32::new(initial.jet_boost.hiss_hz.max(20.0).to_bits()),
            jet_turbine_hz: AtomicU32::new(initial.jet_boost.turbine_hz.max(20.0).to_bits()),
            jet_turbine_amp: AtomicU32::new(initial.jet_boost.turbine_amplitude.to_bits()),
            wake_amp: AtomicU32::new(initial.air_wake.amplitude.to_bits()),
            wake_hz: AtomicU32::new(initial.air_wake.band_center_hz.max(20.0).to_bits()),
            wake_q: AtomicU32::new(initial.air_wake.band_q.clamp(0.25, 12.0).to_bits()),
            param_generation: AtomicU64::new(1),
            target_gain: AtomicU32::new(1.0f32.to_bits()),
            gain_fade_secs: AtomicU32::new(0.0f32.to_bits()),
            target_pan: AtomicU32::new(0.0f32.to_bits()),
            pan_fade_secs: AtomicU32::new(0.0f32.to_bits()),
            target_pitch: AtomicU32::new(1.0f32.to_bits()),
            pitch_fade_secs: AtomicU32::new(0.0f32.to_bits()),
            cmd: AtomicU8::new(CMD_PLAY),
            cmd_fade_secs: AtomicU32::new(0.0f32.to_bits()),
            state: AtomicU8::new(STATE_PLAYING),
            sample_rate: AtomicU32::new(sample_rate.max(8_000)),
            blocks_rendered: AtomicU64::new(0),
            frames_rendered: AtomicU64::new(0),
            total_render_ns: AtomicU64::new(0),
            last_block_ns: AtomicU64::new(0),
            last_block_frames: AtomicU32::new(0),
            peak_us_per_frame_bits: AtomicU32::new(0.0f32.to_bits()),
        })
    }

    /// Publishes new synthesized parameters from the game thread. Lock-free and allocation-free.
    pub fn publish(&self, params: &RotorSynthParams) {
        self.active_rotors
            .store(params.active_rotors.min(MAX_ROTORS) as u32, Ordering::Relaxed);
        for (slot, p) in self.rotors.iter().zip(&params.rotors) {
            slot.store(p);
        }
        self.jet_amp
            .store(params.jet_boost.amplitude.to_bits(), Ordering::Relaxed);
        self.jet_rumble_hz
            .store(params.jet_boost.rumble_hz.max(20.0).to_bits(), Ordering::Relaxed);
        self.jet_hiss_hz
            .store(params.jet_boost.hiss_hz.max(20.0).to_bits(), Ordering::Relaxed);
        self.jet_turbine_hz
            .store(params.jet_boost.turbine_hz.max(20.0).to_bits(), Ordering::Relaxed);
        self.jet_turbine_amp
            .store(params.jet_boost.turbine_amplitude.to_bits(), Ordering::Relaxed);
        self.wake_amp
            .store(params.air_wake.amplitude.to_bits(), Ordering::Relaxed);
        self.wake_hz.store(
            params.air_wake.band_center_hz.max(20.0).to_bits(),
            Ordering::Relaxed,
        );
        self.wake_q.store(
            params.air_wake.band_q.clamp(0.25, 12.0).to_bits(),
            Ordering::Relaxed,
        );
        self.param_generation.fetch_add(1, Ordering::Release);
    }

    fn load_params(&self) -> RotorSynthParams {
        let _ = self.param_generation.load(Ordering::Acquire);
        let f = |a: &AtomicU32| f32::from_bits(a.load(Ordering::Relaxed));
        let mut out = RotorSynthParams {
            active_rotors: (self.active_rotors.load(Ordering::Relaxed) as usize).min(MAX_ROTORS),
            ..RotorSynthParams::default()
        };
        for (dst, src) in out.rotors.iter_mut().zip(&self.rotors) {
            *dst = src.load();
        }
        out.jet_boost.amplitude = f(&self.jet_amp);
        out.jet_boost.rumble_hz = f(&self.jet_rumble_hz);
        out.jet_boost.hiss_hz = f(&self.jet_hiss_hz);
        out.jet_boost.turbine_hz = f(&self.jet_turbine_hz);
        out.jet_boost.turbine_amplitude = f(&self.jet_turbine_amp);
        out.air_wake.amplitude = f(&self.wake_amp);
        out.air_wake.band_center_hz = f(&self.wake_hz);
        out.air_wake.band_q = f(&self.wake_q);
        out
    }

    fn record_block_timing(&self, frames: usize, elapsed_ns: u64, sample_rate: u32) {
        self.sample_rate.store(sample_rate, Ordering::Relaxed);
        self.blocks_rendered.fetch_add(1, Ordering::Relaxed);
        self.frames_rendered.fetch_add(frames as u64, Ordering::Relaxed);
        self.total_render_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
        self.last_block_ns.store(elapsed_ns, Ordering::Relaxed);
        self.last_block_frames.store(frames as u32, Ordering::Relaxed);

        let us_per_16ms =
            ((elapsed_ns as f64 / frames.max(1) as f64) * (f64::from(sample_rate) / 60.0) / 1_000.0) as f32;
        if us_per_16ms.is_finite() {
            let mut cur = self.peak_us_per_frame_bits.load(Ordering::Relaxed);
            while us_per_16ms > f32::from_bits(cur) {
                match self.peak_us_per_frame_bits.compare_exchange_weak(
                    cur,
                    us_per_16ms.to_bits(),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
        }
    }

    /// Reads the live per-voice CPU cost telemetry. Lock-free and allocation-free.
    #[must_use]
    pub fn cpu_stats(&self) -> RotorVoiceCpuStats {
        let blocks_rendered = self.blocks_rendered.load(Ordering::Relaxed);
        let frames_rendered = self.frames_rendered.load(Ordering::Relaxed);
        let sample_rate = self.sample_rate.load(Ordering::Relaxed).max(1);
        let total_ns = self.total_render_ns.load(Ordering::Relaxed);
        let last_ns = self.last_block_ns.load(Ordering::Relaxed);
        let last_frames = self.last_block_frames.load(Ordering::Relaxed);
        let peak_us = f32::from_bits(self.peak_us_per_frame_bits.load(Ordering::Relaxed));

        let avg_ns_per_sample = if frames_rendered > 0 {
            (total_ns as f64 / frames_rendered as f64) as f32
        } else {
            0.0
        };
        let frames_per_16ms = f64::from(sample_rate) / 60.0;
        let avg_us_per_frame_16ms = (f64::from(avg_ns_per_sample) * frames_per_16ms / 1_000.0) as f32;
        let last_us_per_frame_16ms = if last_frames > 0 {
            ((last_ns as f64 / f64::from(last_frames)) * frames_per_16ms / 1_000.0) as f32
        } else {
            0.0
        };
        let cpu_load_percent =
            (f64::from(avg_ns_per_sample) * f64::from(sample_rate) / 1_000_000_000.0 * 100.0) as f32;

        RotorVoiceCpuStats {
            blocks_rendered,
            frames_rendered,
            sample_rate,
            avg_ns_per_sample,
            avg_us_per_frame_16ms,
            last_us_per_frame_16ms,
            peak_us_per_frame_16ms: if peak_us.is_finite() { peak_us } else { 0.0 },
            cpu_load_percent,
        }
    }

    /// Configuration of the voice.
    #[must_use]
    pub fn config(&self) -> &RotorAudioConfig {
        &self.config
    }
}

/// Kira [`SoundData`] wrapping a [`RotorSynthShared`] control block.
pub struct RotorSynthData {
    shared: Arc<RotorSynthShared>,
    sample_rate: u32,
    fade_in: Duration,
}

impl RotorSynthData {
    /// Creates sound data for a multirotor emitter voice.
    #[must_use]
    pub fn new(shared: Arc<RotorSynthShared>, sample_rate: u32, fade_in: Duration) -> Self {
        Self {
            shared,
            sample_rate: sample_rate.max(8_000),
            fade_in,
        }
    }
}

impl SoundData for RotorSynthData {
    type Error = std::convert::Infallible;
    type Handle = RotorSynthHandle;

    fn into_sound(self) -> Result<(Box<dyn Sound>, Self::Handle), Self::Error> {
        // Fresh instance on this track: clear any prior stop command if reviving/rebuilding.
        self.shared.cmd.store(CMD_PLAY, Ordering::Relaxed);
        self.shared.state.store(STATE_PLAYING, Ordering::Relaxed);
        let initial_params = self.shared.load_params();
        let mut core = RotorSynthCore::new(&self.shared.config, self.sample_rate);
        core.snap_to(&initial_params);
        let initial_gain = f32::from_bits(self.shared.target_gain.load(Ordering::Relaxed));
        let initial_pan = f32::from_bits(self.shared.target_pan.load(Ordering::Relaxed));
        let fade_in_frames = (self.fade_in.as_secs_f64() * f64::from(self.sample_rate)).ceil() as usize;
        let handle = RotorSynthHandle {
            shared: Arc::clone(&self.shared),
        };
        let sound = RotorSynthSound {
            core,
            shared: self.shared,
            cur_gain: initial_gain,
            cur_pan: initial_pan,
            play_fade: if fade_in_frames > 0 { 0.0 } else { 1.0 },
            fade_in_step: if fade_in_frames > 0 {
                1.0 / fade_in_frames as f32
            } else {
                0.0
            },
            mono_scratch: [0.0; 128],
            done: false,
        };
        Ok((Box::new(sound), handle))
    }
}

/// Playback handle for a running multirotor synthesizer voice.
#[derive(Clone, Debug)]
pub struct RotorSynthHandle {
    shared: Arc<RotorSynthShared>,
}

impl RotorSynthHandle {
    /// Stops the voice with a smooth fade.
    pub fn stop(&mut self, fade: Duration) {
        self.shared
            .cmd_fade_secs
            .store(fade.as_secs_f32().to_bits(), Ordering::Relaxed);
        self.shared.cmd.store(CMD_STOP, Ordering::Release);
        let next = if fade.is_zero() {
            STATE_STOPPED
        } else {
            STATE_STOPPING
        };
        self.shared.state.store(next, Ordering::Relaxed);
    }

    /// Pauses the voice with a smooth fade.
    pub fn pause(&mut self, fade: Duration) {
        self.shared
            .cmd_fade_secs
            .store(fade.as_secs_f32().to_bits(), Ordering::Relaxed);
        self.shared.cmd.store(CMD_PAUSE, Ordering::Release);
        let next = if fade.is_zero() {
            STATE_PAUSED
        } else {
            STATE_PAUSING
        };
        self.shared.state.store(next, Ordering::Relaxed);
    }

    /// Resumes the voice with a smooth fade.
    pub fn resume(&mut self, fade: Duration) {
        self.shared
            .cmd_fade_secs
            .store(fade.as_secs_f32().to_bits(), Ordering::Relaxed);
        self.shared.cmd.store(CMD_PLAY, Ordering::Release);
        self.shared.state.store(STATE_PLAYING, Ordering::Relaxed);
    }

    /// Sets volume in dB over `fade`.
    pub fn set_volume_db(&mut self, db: f32, fade: Duration) {
        let gain = if db.is_finite() { db_to_gain(db) } else { 0.0 };
        self.shared.target_gain.store(gain.to_bits(), Ordering::Relaxed);
        self.shared
            .gain_fade_secs
            .store(fade.as_secs_f32().to_bits(), Ordering::Relaxed);
    }

    /// Sets Doppler / playback pitch ratio over `fade`.
    pub fn set_pitch(&mut self, ratio: f32, fade: Duration) {
        let ratio = if ratio.is_finite() {
            ratio.clamp(0.1, 4.0)
        } else {
            1.0
        };
        self.shared.target_pitch.store(ratio.to_bits(), Ordering::Relaxed);
        self.shared
            .pitch_fade_secs
            .store(fade.as_secs_f32().to_bits(), Ordering::Relaxed);
    }

    /// Sets stereo pan (`-1..=1`) over `fade`.
    pub fn set_pan(&mut self, pan: f32, fade: Duration) {
        let pan = if pan.is_finite() {
            pan.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        self.shared.target_pan.store(pan.to_bits(), Ordering::Relaxed);
        self.shared
            .pan_fade_secs
            .store(fade.as_secs_f32().to_bits(), Ordering::Relaxed);
    }

    /// Current playback state.
    #[must_use]
    pub fn state(&self) -> PlaybackState {
        match self.shared.state.load(Ordering::Relaxed) {
            STATE_PAUSING => PlaybackState::Pausing,
            STATE_PAUSED => PlaybackState::Paused,
            STATE_STOPPING => PlaybackState::Stopping,
            STATE_STOPPED => PlaybackState::Stopped,
            _ => PlaybackState::Playing,
        }
    }

    /// Rendered playback position in seconds.
    #[must_use]
    pub fn position(&self) -> f64 {
        let frames = self.shared.frames_rendered.load(Ordering::Relaxed);
        let rate = self.shared.sample_rate.load(Ordering::Relaxed).max(1);
        frames as f64 / f64::from(rate)
    }
}

struct RotorSynthSound {
    core: RotorSynthCore,
    shared: Arc<RotorSynthShared>,
    cur_gain: f32,
    cur_pan: f32,
    play_fade: f32,
    fade_in_step: f32,
    mono_scratch: [f32; 128],
    done: bool,
}

#[inline]
fn slew_step(cur: f32, target: f32, fade_secs: f32, rate_f: f32) -> f32 {
    let tau = fade_secs.max(0.005);
    let alpha = 1.0 - (-1.0 / (tau * rate_f)).exp();
    cur + alpha * (target - cur)
}

impl Sound for RotorSynthSound {
    fn process(&mut self, out: &mut [Frame], dt: f64, _info: &Info) {
        if self.done || out.is_empty() {
            out.fill(Frame::ZERO);
            return;
        }
        if dt.is_finite() && dt > 0.0 {
            let rate = (1.0 / dt).round() as u32;
            if rate >= 8_000 {
                self.core.set_sample_rate(rate);
            }
        }
        let rate = self.core.sample_rate();
        let rate_f = rate as f32;

        let cmd = self.shared.cmd.load(Ordering::Acquire);
        let cmd_fade = f32::from_bits(self.shared.cmd_fade_secs.load(Ordering::Relaxed)).max(0.0);
        if cmd == CMD_STOP && cmd_fade <= 1e-6 {
            self.play_fade = 0.0;
            self.done = true;
            self.shared.state.store(STATE_STOPPED, Ordering::Relaxed);
            out.fill(Frame::ZERO);
            return;
        }
        if cmd == CMD_PAUSE && self.play_fade <= 1e-6 {
            self.shared.state.store(STATE_PAUSED, Ordering::Relaxed);
            out.fill(Frame::ZERO);
            return;
        }

        let start = Instant::now();
        let params = self.shared.load_params();
        let target_gain = f32::from_bits(self.shared.target_gain.load(Ordering::Relaxed));
        let gain_fade = f32::from_bits(self.shared.gain_fade_secs.load(Ordering::Relaxed));
        let target_pan = f32::from_bits(self.shared.target_pan.load(Ordering::Relaxed));
        let pan_fade = f32::from_bits(self.shared.pan_fade_secs.load(Ordering::Relaxed));
        let target_pitch = f32::from_bits(self.shared.target_pitch.load(Ordering::Relaxed));
        let _pitch_fade = f32::from_bits(self.shared.pitch_fade_secs.load(Ordering::Relaxed));

        let fade_rate = if cmd_fade > 1e-6 {
            1.0 / (cmd_fade * rate_f)
        } else {
            1.0
        };

        let mut offset = 0usize;
        while offset < out.len() {
            let n = (out.len() - offset).min(self.mono_scratch.len());
            self.core
                .render_mono(&params, target_pitch, &mut self.mono_scratch[..n]);
            for i in 0..n {
                self.cur_gain = slew_step(self.cur_gain, target_gain, gain_fade, rate_f);
                self.cur_pan = slew_step(self.cur_pan, target_pan, pan_fade, rate_f);

                match cmd {
                    CMD_STOP => {
                        self.play_fade = (self.play_fade - fade_rate).max(0.0);
                    }
                    CMD_PAUSE => {
                        self.play_fade = (self.play_fade - fade_rate).max(0.0);
                    }
                    _ => {
                        let step = if self.fade_in_step > 0.0 {
                            self.fade_in_step
                        } else {
                            fade_rate.max(1.0 / (0.01 * rate_f))
                        };
                        self.play_fade = (self.play_fade + step).min(1.0);
                        if self.play_fade >= 1.0 {
                            self.fade_in_step = 0.0;
                        }
                    }
                }

                let (gl, gr) = pan_gains(self.cur_pan);
                let amp = self.mono_scratch[i] * self.cur_gain * self.play_fade;
                out[offset + i] = Frame {
                    left: amp * gl,
                    right: amp * gr,
                };
            }
            offset += n;
        }

        if cmd == CMD_STOP && self.play_fade <= 1e-6 {
            self.done = true;
            self.shared.state.store(STATE_STOPPED, Ordering::Relaxed);
        } else if cmd == CMD_PAUSE && self.play_fade <= 1e-6 {
            self.shared.state.store(STATE_PAUSED, Ordering::Relaxed);
        } else if cmd == CMD_PLAY {
            self.shared.state.store(STATE_PLAYING, Ordering::Relaxed);
        }

        let elapsed_ns = start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        self.shared.record_block_timing(out.len(), elapsed_ns, rate);
    }

    fn finished(&self) -> bool {
        self.done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tpt_svf_bandpass_has_unity_peak_at_center_and_attenuates_outside() {
        let rate = 48_000.0f32;
        let fc = 1_000.0f32;
        let measure_sine = |hz: f32| {
            let mut svf = TptSvf::default();
            svf.snap(fc, 2.0, rate);
            let n = 4_800usize;
            let mut energy = 0.0f64;
            for i in 0..n {
                let x = (TAU * hz * i as f32 / rate).sin();
                let y = svf.process_bp(x);
                if i >= 1_200 {
                    energy += f64::from(y) * f64::from(y);
                }
            }
            ((energy / (n - 1_200) as f64).sqrt() * std::f64::consts::SQRT_2) as f32
        };
        let at_fc = measure_sine(1_000.0);
        let low = measure_sine(200.0);
        let high = measure_sine(5_000.0);
        assert!((at_fc - 1.0).abs() < 0.05, "unity gain at fc: {at_fc}");
        assert!(low < 0.25, "attenuates below fc: {low}");
        assert!(high < 0.25, "attenuates above fc: {high}");
    }

    #[test]
    fn tpt_svf_stays_finite_under_extreme_per_sample_sweep() {
        let mut svf = TptSvf::default();
        svf.snap(100.0, 4.0, 48_000.0);
        let mut rng = Xorshift64Star::new(42);
        for block in 0..200_u32 {
            let fc = if block.is_multiple_of(2) { 16_000.0 } else { 80.0 };
            svf.set_ramp(fc, 4.0, 48_000.0, 16);
            for _ in 0..16 {
                let (lp, bp) = svf.tick(rng.next_bipolar());
                assert!(lp.is_finite() && bp.is_finite());
                assert!(lp.abs() < 10.0 && bp.abs() < 10.0);
            }
        }
    }

    #[test]
    fn soft_ceiling_is_linear_below_knee_and_bounded_above() {
        assert_eq!(soft_ceiling(0.5), 0.5);
        assert_eq!(soft_ceiling(-0.74), -0.74);
        assert!(soft_ceiling(10.0) < 0.98 && soft_ceiling(10.0) > 0.95);
        assert!(soft_ceiling(-10.0) > -0.98 && soft_ceiling(-10.0) < -0.95);
        assert_eq!(soft_ceiling(f32::NAN), 0.0);
    }
}
