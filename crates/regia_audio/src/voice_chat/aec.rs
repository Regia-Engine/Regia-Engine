// SPDX-License-Identifier: MPL-2.0
//! Acoustic echo cancellation for voice chat (`docs/specs/59-voice-chat.md` § 2.7 step 3,
//! ADR-2608).
//!
//! A partitioned-block frequency-domain adaptive filter (the multidelay block frequency-domain
//! filter of Soo and Pang, 1990) with per-bin NLMS step normalization, run on 10 ms blocks with
//! 50 % overlap-save FFTs. The far-end signal (what the speakers play) is split into blocks; each
//! block's spectrum enters a history of `P` partitions, and the echo estimate is the sum over the
//! partitions of filter spectrum times history spectrum, which covers [`AEC_TAIL_MS`] of room
//! response.
//!
//! Double talk (the local player speaking while the far end plays) would make a plain NLMS filter
//! adapt on the local voice and diverge. Two guards, both from the public literature:
//!
//! - **Two echo-path models** (Ochiai, Araseki and Ogihara, IEEE Trans. Commun. 1977): a
//!   *background* filter adapts every block; a *foreground* filter produces the output and is only
//!   overwritten by the background when the background has removed clearly more echo for several
//!   blocks in a row. When the background diverges (its error far above the foreground's), it is
//!   reset to the foreground. Double talk therefore never reaches the output path.
//! - **An energy double-talk detector**: once the foreground has converged, a block whose
//!   microphone energy is far above the foreground's echo estimate is double talk, and the
//!   background step drops to 1/8 for that block.
//!
//! Adaptation also stops while the far end is silent. Every buffer is sized at construction; a
//! block allocates nothing.

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use std::sync::Arc;

/// Room response length the filter covers, ms.
pub const AEC_TAIL_MS: u32 = 128;
/// Maximum bulk acoustic/buffer delay tracked ahead of the adaptive filter, ms (`spec 59` § 2.7,
/// ADR-11571).
pub const AEC_MAX_DELAY_MS: u32 = 400;
/// Background NLMS step size (normalized; tuned on the synthetic fixtures, ADR-2608).
pub const AEC_STEP: f32 = 0.7;
/// Background step multiplier during detected double talk.
pub const AEC_DOUBLE_TALK_STEP_SCALE: f32 = 0.125;
/// Far-end block energy per sample below which the filter does not adapt (-70 dBFS).
const FAR_ACTIVE_POWER: f32 = 1e-7;
/// Consecutive "background clearly better" blocks before a background-to-foreground copy.
const TRANSFER_BLOCKS: u32 = 3;
/// Background error energy below this fraction of the foreground's counts as "clearly better".
const TRANSFER_RATIO: f32 = 0.8;
/// Background error energy above this multiple of the foreground's is divergence.
const RESET_RATIO: f32 = 4.0;
/// Microphone energy above this multiple of the echo estimate is double talk (6 dB).
const DOUBLE_TALK_RATIO: f32 = 4.0;
/// Smoothed foreground ERLE (dB) above which the double-talk detector is armed.
const DOUBLE_TALK_ARMED_DB: f32 = 6.0;
/// Number of 10 ms lag slots in the bulk delay estimator (`0..=AEC_MAX_DELAY_MS`).
const DELAY_SLOTS: usize = (AEC_MAX_DELAY_MS / 10) as usize + 1;
/// Sub-blocks per 10 ms block (2.5 ms resolution) for mean-removed envelope cross-correlation.
const DELAY_SUBBLOCKS: usize = 4;
/// Blocks placed ahead of the detected direct path so causal room build-up sits inside the filter.
const DELAY_LEAD_BLOCKS: usize = 2;
/// Minimum detected peak lag (80 ms) before shifting bulk delay away from zero.
const DELAY_MIN_SHIFT_BLOCKS: usize = 8;
/// Consecutive active blocks a candidate lag must hold before realigning the filter.
const DELAY_CONFIRM_BLOCKS: u32 = 10;
/// Cooldown blocks (500 ms) after a bulk-delay realignment before accepting a new candidate
/// (prevents filter thrashing while weights reconverge, ADR-11843).
const DELAY_COOLDOWN_BLOCKS: u32 = 50;
/// Minimum normalized cross-correlation required to accept a bulk delay estimate.
const DELAY_MIN_CORR: f32 = 0.50;
/// Earliest lag at or before the global peak reaching this fraction of peak correlation wins
/// (eliminates periodic syllable-envelope aliases and late room reflections).
const DELAY_EARLIEST_RATIO: f32 = 0.72;
/// Minimum smoothed foreground echo-match ratio (`dot(d, y_fg) / syf`) below which a converged
/// filter is considered misaligned and eligible for mid-call bulk-delay realignment (ADR-11908).
const DELAY_FG_MATCH_MIN: f32 = 0.35;
/// Over-subtraction factor for the residual echo Wiener post-filter.
const RESIDUAL_OVER_SUBTRACT: f32 = 2.2;
/// Maximum tracked residual-to-echo leakage ratio (strictly below `1 / RESIDUAL_OVER_SUBTRACT`,
/// ADR-11843).
const RESIDUAL_MAX_LEAK: f32 = 0.44;
/// Smoothed echo-to-mic squared coherence below which excess mic energy (`sd > syf`) releases the
/// residual suppressor during double talk (ADR-11843).
const RESIDUAL_SINGLE_TALK_COH: f32 = 0.65;
/// Gain floor of the residual echo suppressor (~ -26 dB).
const RESIDUAL_GAIN_FLOOR: f32 = 0.05;

/// Counters of an [`EchoCanceller`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AecStats {
    /// Blocks processed.
    pub blocks: u64,
    /// Blocks in which the background filter adapted (far end active).
    pub adapted_blocks: u64,
    /// Blocks flagged as double talk.
    pub double_talk_blocks: u64,
    /// Background-to-foreground copies.
    pub transfers: u64,
    /// Background resets after divergence.
    pub resets: u64,
    /// Smoothed echo return loss enhancement of the output path over far-end-active blocks, dB.
    pub erle_db: f32,
    /// FFTs run (forward and inverse), a deterministic cost counter.
    pub ffts: u64,
    /// Complex multiply-accumulates in filtering and adaptation, a deterministic cost counter.
    pub complex_macs: u64,
    /// Current bulk delay applied ahead of the adaptive filter, ms (ADR-11571).
    pub estimated_delay_ms: u32,
    /// Number of times the bulk delay estimator realigned the filter (ADR-11571).
    pub delay_changes: u64,
    /// Blocks where the residual echo suppressor attenuated leftover echo (ADR-11571).
    pub residual_suppressed_blocks: u64,
}

/// A partitioned-block frequency-domain NLMS echo canceller with bulk delay estimation, a two-path
/// double-talk guard, and a residual echo suppressor.
pub struct EchoCanceller {
    block: usize,
    bins: usize,
    parts: usize,
    fft: Arc<dyn Fft<f32>>,
    ifft: Arc<dyn Fft<f32>>,
    scratch: Vec<Complex<f32>>,
    buf: Vec<Complex<f32>>,
    x_prev: Vec<f32>,
    /// `parts` far-end spectra; `hist[(head + p) % parts]` is `p` blocks old.
    hist: Vec<Complex<f32>>,
    head: usize,
    /// Sum over partitions of |X|^2 per bin (the NLMS normalization).
    power: Vec<f32>,
    w_bg: Vec<Complex<f32>>,
    w_fg: Vec<Complex<f32>>,
    acc: Vec<Complex<f32>>,
    e_spec: Vec<Complex<f32>>,
    y_bg: Vec<f32>,
    y_fg: Vec<f32>,
    time: Vec<f32>,
    constrain_next: usize,
    see_d: f32,
    see_bg: f32,
    see_fg: f32,
    see_yf: f32,
    see_dy: f32,
    good_blocks: u32,
    /// Pre-allocated far-end delay ring (`DELAY_SLOTS` blocks of `block` samples).
    far_ring: Vec<f32>,
    far_ring_head: usize,
    far_delayed: Vec<f32>,
    /// Mean-removed 2.5 ms sub-block envelopes for bulk delay cross-correlation.
    far_env_ring: [[f32; DELAY_SUBBLOCKS]; DELAY_SLOTS],
    far_env_ema: f32,
    mic_env_ema: f32,
    corr_xy: [f32; DELAY_SLOTS],
    corr_xx: [f32; DELAY_SLOTS],
    corr_yy: f32,
    applied_delay: usize,
    cand_delay: usize,
    cand_streak: u32,
    delay_cooldown: u32,
    last_double_talk: bool,
    /// Whether `w_fg` has received a transfer since construction or the last bulk-delay reset.
    fg_valid: bool,
    /// Smoothed foreground echo-match ratio `dot(d, y_fg) / syf` (stays ~1 during double talk,
    /// drops toward 0 on a true mid-call delay jump, ADR-11908).
    fg_match: f32,
    /// Residual echo suppressor state (smoothed leakage ratio and current gain).
    res_leak: f32,
    res_gain: f32,
    stats: AecStats,
}

impl std::fmt::Debug for EchoCanceller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EchoCanceller")
            .field("block", &self.block)
            .field("parts", &self.parts)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl EchoCanceller {
    /// A canceller for `sample_rate` covering [`AEC_TAIL_MS`] with 10 ms blocks.
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        let block = (sample_rate / 100).max(8) as usize;
        let n = 2 * block;
        let bins = block + 1;
        let tail = (sample_rate as usize * AEC_TAIL_MS as usize).div_ceil(1000);
        let parts = tail.div_ceil(block).max(1);
        let mut planner = FftPlanner::new();
        let fft = planner.plan_fft_forward(n);
        let ifft = planner.plan_fft_inverse(n);
        let scratch_len = fft.get_inplace_scratch_len().max(ifft.get_inplace_scratch_len());
        let zero = Complex::new(0.0, 0.0);
        Self {
            block,
            bins,
            parts,
            fft,
            ifft,
            scratch: vec![zero; scratch_len],
            buf: vec![zero; n],
            x_prev: vec![0.0; block],
            hist: vec![zero; parts * bins],
            head: 0,
            power: vec![0.0; bins],
            w_bg: vec![zero; parts * bins],
            w_fg: vec![zero; parts * bins],
            acc: vec![zero; bins],
            e_spec: vec![zero; bins],
            y_bg: vec![0.0; block],
            y_fg: vec![0.0; block],
            time: vec![0.0; n],
            constrain_next: 0,
            see_d: 0.0,
            see_bg: 0.0,
            see_fg: 0.0,
            see_yf: 0.0,
            see_dy: 0.0,
            good_blocks: 0,
            far_ring: vec![0.0; DELAY_SLOTS * block],
            far_ring_head: 0,
            far_delayed: vec![0.0; block],
            far_env_ring: [[0.0; DELAY_SUBBLOCKS]; DELAY_SLOTS],
            far_env_ema: 0.0,
            mic_env_ema: 0.0,
            corr_xy: [0.0; DELAY_SLOTS],
            corr_xx: [0.0; DELAY_SLOTS],
            corr_yy: 0.0,
            applied_delay: 0,
            cand_delay: 0,
            cand_streak: 0,
            delay_cooldown: 0,
            last_double_talk: false,
            fg_valid: false,
            fg_match: 0.0,
            res_leak: 0.0,
            res_gain: 1.0,
            stats: AecStats::default(),
        }
    }

    /// Samples per block (10 ms).
    #[must_use]
    pub fn block_samples(&self) -> usize {
        self.block
    }

    /// Filter partitions (blocks of tail).
    #[must_use]
    pub fn partitions(&self) -> usize {
        self.parts
    }

    /// The counters.
    #[must_use]
    pub fn stats(&self) -> AecStats {
        self.stats
    }

    /// Clears the counters (the filter keeps what it learned).
    pub fn reset_stats(&mut self) {
        let erle = self.stats.erle_db;
        let delay = self.stats.estimated_delay_ms;
        self.stats = AecStats {
            erle_db: erle,
            estimated_delay_ms: delay,
            ..AecStats::default()
        };
    }

    /// Clears the adaptive filter weights and history when the bulk delay realigns.
    fn reset_filter_weights(&mut self) {
        let zero = Complex::new(0.0, 0.0);
        self.hist.fill(zero);
        self.w_bg.fill(zero);
        self.w_fg.fill(zero);
        self.power.fill(0.0);
        self.head = 0;
        self.constrain_next = 0;
        self.see_bg = 0.0;
        self.see_fg = 0.0;
        self.see_yf = 0.0;
        self.see_dy = 0.0;
        self.good_blocks = 0;
        self.fg_valid = false;
        self.fg_match = 0.0;
        self.res_leak = 0.0;
        self.res_gain = 1.0;
        self.stats.erle_db = 0.0;
        // Seed `x_prev` from one block before `applied_delay` so overlap-save begins cleanly.
        let prev_lag = (self.applied_delay + 1).min(DELAY_SLOTS - 1);
        let prev_slot = (self.far_ring_head + DELAY_SLOTS - prev_lag) % DELAY_SLOTS;
        let b = self.block;
        self.x_prev
            .copy_from_slice(&self.far_ring[prev_slot * b..(prev_slot + 1) * b]);
    }

    /// Computes mean-removed 2.5 ms sub-block RMS features for `samples`.
    fn subblock_features(samples: &[f32], ema: &mut f32) -> [f32; DELAY_SUBBLOCKS] {
        let mut out = [0.0f32; DELAY_SUBBLOCKS];
        let sub = (samples.len() / DELAY_SUBBLOCKS).max(1);
        for (k, feat) in out.iter_mut().enumerate() {
            let start = k * sub;
            let end = if k + 1 == DELAY_SUBBLOCKS {
                samples.len()
            } else {
                (start + sub).min(samples.len())
            };
            let slice = &samples[start..end];
            let rms = if slice.is_empty() {
                0.0
            } else {
                let e: f32 = slice.iter().map(|s| s * s).sum();
                (e / slice.len() as f32).sqrt()
            };
            *ema = 0.96 * *ema + 0.04 * rms;
            *feat = rms - *ema;
        }
        out
    }

    /// Updates the candidate hysteresis state for `target` (in 10 ms blocks). Treats a target
    /// within one block of `applied_delay` as already aligned, freezes `cand_delay` at the first
    /// lag in the streak so 1-bin jitter cannot walk, and enforces a post-reset cooldown
    /// (`DELAY_COOLDOWN_BLOCKS`, ADR-11843).
    fn consider_delay_target(&mut self, target: usize) {
        if self.delay_cooldown > 0 || target.abs_diff(self.applied_delay) <= 1 {
            self.cand_streak = 0;
            return;
        }
        if self.cand_streak > 0 && target.abs_diff(self.cand_delay) <= 1 {
            self.cand_streak += 1;
        } else {
            self.cand_delay = target;
            self.cand_streak = 1;
        }
        if self.cand_streak >= DELAY_CONFIRM_BLOCKS {
            self.applied_delay = self.cand_delay;
            self.cand_streak = 0;
            self.delay_cooldown = DELAY_COOLDOWN_BLOCKS;
            self.stats.estimated_delay_ms = (self.applied_delay as u32) * 10;
            self.stats.delay_changes += 1;
            self.reset_filter_weights();
        }
    }

    /// Updates the far-end delay line and cross-correlation bulk delay estimator, writing the
    /// aligned far-end block into `self.far_delayed`.
    fn update_delay_and_fetch_far(&mut self, mic: &[f32], far: &[f32]) {
        let b = self.block;
        let head = self.far_ring_head;
        self.far_ring[head * b..(head + 1) * b].copy_from_slice(far);

        let far_power: f32 = far.iter().map(|s| s * s).sum();
        let mic_power: f32 = mic.iter().map(|s| s * s).sum();
        let thresh = FAR_ACTIVE_POWER * b as f32;

        let far_feat = Self::subblock_features(far, &mut self.far_env_ema);
        self.far_env_ring[head] = far_feat;

        if far_power > thresh || mic_power > thresh {
            let mic_feat = Self::subblock_features(mic, &mut self.mic_env_ema);
            let decay = 0.975f32;
            let gain = 1.0 - decay;
            for (k, &mf) in mic_feat.iter().enumerate() {
                self.corr_yy = decay * self.corr_yy + gain * mf * mf;
                for lag in 0..DELAY_SLOTS {
                    let slot = (head + DELAY_SLOTS - lag) % DELAY_SLOTS;
                    let ff = self.far_env_ring[slot][k];
                    self.corr_xy[lag] = decay * self.corr_xy[lag] + gain * ff * mf;
                    self.corr_xx[lag] = decay * self.corr_xx[lag] + gain * ff * ff;
                }
            }
        }

        if self.delay_cooldown > 0 {
            self.delay_cooldown -= 1;
            self.cand_streak = 0;
        }

        // Only consider realigning when out of post-reset cooldown, the microphone is active, not
        // in double talk, and the foreground filter is either unconverged or no longer matches the
        // echo path (`fg_match < DELAY_FG_MATCH_MIN` distinguishes a true mid-call delay jump from
        // double talk where `E[dot(d, y_fg) / syf] = 1`, ADR-11908).
        let need_align = !self.fg_valid || self.fg_match < DELAY_FG_MATCH_MIN;
        if !need_align {
            self.cand_streak = 0;
        }
        if self.delay_cooldown == 0 && mic_power > thresh && !self.last_double_talk && need_align {
            let mut scores = [0.0f32; DELAY_SLOTS];
            let mut best_lag = 0usize;
            let mut best_score = 0.0f32;
            for (lag, score_slot) in scores.iter_mut().enumerate() {
                let denom = (self.corr_xx[lag] * self.corr_yy + 1e-12).sqrt();
                let s = self.corr_xy[lag] / denom;
                *score_slot = s;
                if s > best_score {
                    best_score = s;
                    best_lag = lag;
                }
            }
            if best_score >= DELAY_MIN_CORR {
                // Pick the earliest lag in 0..=best_lag reaching 72% of the peak score: prevents
                // locking onto late room reflections or periodic syllable-envelope aliases.
                let mut peak_lag = best_lag;
                for (lag, &s) in scores.iter().enumerate().take(best_lag + 1) {
                    if s >= DELAY_EARLIEST_RATIO * best_score {
                        peak_lag = lag;
                        break;
                    }
                }
                let target = if peak_lag < DELAY_MIN_SHIFT_BLOCKS {
                    0
                } else {
                    peak_lag.saturating_sub(DELAY_LEAD_BLOCKS)
                };
                self.consider_delay_target(target);
            }
        }

        let delayed_slot = (head + DELAY_SLOTS - self.applied_delay) % DELAY_SLOTS;
        self.far_delayed
            .copy_from_slice(&self.far_ring[delayed_slot * b..(delayed_slot + 1) * b]);
        self.far_ring_head = (head + 1) % DELAY_SLOTS;
    }

    /// Cancels the echo of `far` in `mic`, in place. Both slices hold the same number of samples;
    /// whole blocks are processed and a trailing partial block passes through unchanged (voice
    /// frames are always two blocks).
    pub fn process(&mut self, mic: &mut [f32], far: &[f32]) {
        let n = mic.len().min(far.len());
        let b = self.block;
        let mut start = 0;
        while start + b <= n {
            self.process_block(&mut mic[start..start + b], &far[start..start + b]);
            start += b;
        }
    }

    fn forward_real(&mut self, out: Spectrum) {
        for (c, t) in self.buf.iter_mut().zip(&self.time) {
            *c = Complex::new(*t, 0.0);
        }
        self.fft.process_with_scratch(&mut self.buf, &mut self.scratch);
        self.stats.ffts += 1;
        let bins = self.bins;
        let dst = match out {
            Spectrum::Error => &mut self.e_spec[..],
            Spectrum::History(i) => &mut self.hist[i * bins..(i + 1) * bins],
            Spectrum::Weights(i) => &mut self.w_bg[i * bins..(i + 1) * bins],
        };
        dst.copy_from_slice(&self.buf[..bins]);
    }

    /// Inverse of a half spectrum held in `acc` into `time` (scaled by 1/N).
    fn inverse_acc(&mut self) {
        let n = self.buf.len();
        let scale = 1.0 / n as f32;
        self.buf[..self.bins].copy_from_slice(&self.acc);
        // Bin n-k (k in 1..block) is the conjugate of bin k.
        for (dst, src) in self.buf[self.bins..]
            .iter_mut()
            .rev()
            .zip(&self.acc[1..self.block])
        {
            *dst = src.conj();
        }
        self.ifft.process_with_scratch(&mut self.buf, &mut self.scratch);
        self.stats.ffts += 1;
        for (t, c) in self.time.iter_mut().zip(&self.buf) {
            *t = c.re * scale;
        }
    }

    /// `acc = sum_p w[p] * hist[p]`.
    fn filter(&mut self, foreground: bool) {
        let bins = self.bins;
        self.acc.fill(Complex::new(0.0, 0.0));
        for p in 0..self.parts {
            let slot = (self.head + p) % self.parts;
            let x = &self.hist[slot * bins..(slot + 1) * bins];
            let w = if foreground {
                &self.w_fg[p * bins..(p + 1) * bins]
            } else {
                &self.w_bg[p * bins..(p + 1) * bins]
            };
            for ((a, wk), xk) in self.acc.iter_mut().zip(w).zip(x) {
                *a += wk * xk;
            }
        }
        self.stats.complex_macs += (self.parts * bins) as u64;
    }

    fn process_block(&mut self, mic: &mut [f32], far: &[f32]) {
        let b = self.block;
        let bins = self.bins;
        self.stats.blocks += 1;
        self.update_delay_and_fetch_far(mic, far);
        // New far-end spectrum from [previous block, this block] (delay-aligned).
        self.head = (self.head + self.parts - 1) % self.parts;
        let oldest = self.head;
        self.time[..b].copy_from_slice(&self.x_prev);
        self.time[b..].copy_from_slice(&self.far_delayed);
        self.x_prev.copy_from_slice(&self.far_delayed);
        self.forward_real(Spectrum::History(oldest));
        // The NLMS normalization, summed afresh every block (a running sum drifts in f32 after
        // loud passages and would stall adaptation on quiet ones).
        self.power.fill(0.0);
        for slot in self.hist.chunks_exact(bins) {
            for (p, x) in self.power.iter_mut().zip(slot) {
                *p += x.norm_sqr();
            }
        }
        // Echo estimates of both paths.
        self.filter(false);
        self.inverse_acc();
        self.y_bg.copy_from_slice(&self.time[b..]);
        self.filter(true);
        self.inverse_acc();
        self.y_fg.copy_from_slice(&self.time[b..]);

        let mut sd = 0.0f32;
        let mut seb = 0.0f32;
        let mut sef = 0.0f32;
        let mut syf = 0.0f32;
        let mut sx = 0.0f32;
        let mut dot = 0.0f32;
        for (((m, yb), yf), x) in mic
            .iter_mut()
            .zip(&mut self.y_bg)
            .zip(&self.y_fg)
            .zip(&self.far_delayed)
        {
            let d = *m;
            let eb = d - *yb;
            let ef = d - yf;
            sd += d * d;
            seb += eb * eb;
            sef += ef * ef;
            syf += yf * yf;
            sx += x * x;
            dot += d * yf;
            // `y_bg` now holds the background error for the update below.
            *yb = eb;
            *m = ef;
        }
        self.see_d = 0.7 * self.see_d + 0.3 * sd;
        self.see_bg = 0.7 * self.see_bg + 0.3 * seb;
        self.see_fg = 0.7 * self.see_fg + 0.3 * sef;
        self.see_yf = 0.7 * self.see_yf + 0.3 * syf;
        self.see_dy = 0.7 * self.see_dy + 0.3 * dot.max(0.0);
        let active_thresh = FAR_ACTIVE_POWER * b as f32;
        if self.fg_valid {
            if syf > active_thresh {
                let inst_match = (dot / (syf + 1e-12)).clamp(-0.5, 2.0);
                self.fg_match = 0.90 * self.fg_match + 0.10 * inst_match;
            } else if sx > active_thresh && sd > active_thresh {
                // Far-end and mic are both active, yet `w_fg` predicts near-zero echo.
                self.fg_match *= 0.90;
            }
        }
        if sx <= active_thresh {
            self.last_double_talk = false;
            // Do not adapt while the far end is silent, but keep suppressing any residual echo
            // tail still ringing through the room while `syf` remains active (ADR-11843).
            self.apply_residual_suppressor(mic, sd, sef, syf, dot, false);
            return;
        }
        self.stats.adapted_blocks += 1;
        if sd > FAR_ACTIVE_POWER * b as f32 {
            let erle = (10.0 * ((sd + 1e-12) / (sef + 1e-12)).log10()).clamp(-10.0, 60.0);
            self.stats.erle_db = 0.95 * self.stats.erle_db + 0.05 * erle;
        }
        let double_talk = self.stats.erle_db > DOUBLE_TALK_ARMED_DB && sd > DOUBLE_TALK_RATIO * (syf + 1e-9);
        self.last_double_talk = double_talk;
        let mut step = AEC_STEP;
        if double_talk {
            step *= AEC_DOUBLE_TALK_STEP_SCALE;
            self.stats.double_talk_blocks += 1;
        }
        // Background error spectrum from [zeros, error].
        self.time[..b].fill(0.0);
        self.time[b..].copy_from_slice(&self.y_bg);
        self.forward_real(Spectrum::Error);
        // NLMS update of every partition: w += step * conj(X) E / (sum |X|^2 + delta).
        let delta = 1e-6 * (2 * b * b) as f32;
        for p in 0..self.parts {
            let slot = (self.head + p) % self.parts;
            let x = &self.hist[slot * bins..(slot + 1) * bins];
            let w = &mut self.w_bg[p * bins..(p + 1) * bins];
            for (((wk, xk), ek), pk) in w.iter_mut().zip(x).zip(&self.e_spec).zip(&self.power) {
                *wk += xk.conj() * ek * (step / (pk + delta));
            }
        }
        self.stats.complex_macs += (self.parts * bins) as u64;
        // Gradient constraint on one partition per block, round robin: back to time, keep the
        // first half (a causal block-length filter), forward again.
        let p = self.constrain_next;
        self.constrain_next = (p + 1) % self.parts;
        self.acc.copy_from_slice(&self.w_bg[p * bins..(p + 1) * bins]);
        self.inverse_acc();
        self.time[b..].fill(0.0);
        self.forward_real(Spectrum::Weights(p));
        // Two-path transfer and divergence reset.
        if self.see_bg < TRANSFER_RATIO * self.see_fg && self.see_bg < sd + 1e-12 {
            self.good_blocks += 1;
            if self.good_blocks >= TRANSFER_BLOCKS {
                self.w_fg.copy_from_slice(&self.w_bg);
                self.stats.transfers += 1;
                if !self.fg_valid {
                    self.fg_valid = true;
                    self.fg_match = 1.0;
                }
            }
        } else {
            self.good_blocks = 0;
        }
        if self.see_bg > RESET_RATIO * self.see_fg && seb > sd {
            self.w_bg.copy_from_slice(&self.w_fg);
            self.see_bg = self.see_fg;
            self.stats.resets += 1;
        }
        // Residual echo suppressor (spec 59 § 2.7, ADR-11571, ADR-11843): attenuates unmodelled
        // nonlinear or tail-truncated echo after foreground convergence while leaving near-end
        // speech (including equal-level double talk) intact.
        self.apply_residual_suppressor(mic, sd, sef, syf, dot, double_talk);
    }

    fn apply_residual_suppressor(
        &mut self,
        mic: &mut [f32],
        sd: f32,
        sef: f32,
        syf: f32,
        dot: f32,
        double_talk: bool,
    ) {
        let b = self.block;
        if syf <= FAR_ACTIVE_POWER * b as f32 {
            self.res_gain = 1.0;
            return;
        }
        let converged = self.stats.transfers > 0 && self.stats.erle_db > 3.0;
        let coh_smooth = (self.see_dy * self.see_dy) / (self.see_d * self.see_yf + 1e-18);
        let pos_dot = dot.max(0.0);
        let coh_inst = (pos_dot * pos_dot) / (sd * syf + 1e-18);

        // Track single-talk residual leakage only when mic energy does not exceed the linear echo
        // estimate (`sd <= 1.05 * syf`) and echo-to-mic coherence is high: double talk raises
        // `sd > syf`, so near-end speech cannot poison `res_leak` (ADR-11843).
        if converged && !double_talk && sd <= 1.05 * (syf + 1e-9) && coh_inst >= RESIDUAL_SINGLE_TALK_COH {
            let inst_leak = (sef / (syf + 1e-12)).clamp(0.0, RESIDUAL_MAX_LEAK);
            self.res_leak = if self.res_leak == 0.0 {
                inst_leak
            } else if inst_leak < self.res_leak {
                0.80 * self.res_leak + 0.20 * inst_leak
            } else {
                0.88 * self.res_leak + 0.12 * inst_leak
            };
        }

        let echo_ref = syf.max(sd);
        let est_res_unscaled = self.res_leak * echo_ref;
        // Release immediately during double talk (including equal-level double talk where
        // `sd ~ 2 * syf` and coherence drops below `RESIDUAL_SINGLE_TALK_COH`, or on a converged
        // linear echo path where `sd > 1.05 * syf` and `sef` far exceeds tracked leakage).
        let near_present = double_talk
            || (sd > syf && coh_smooth < RESIDUAL_SINGLE_TALK_COH)
            || (sd > 1.05 * syf && sef > 4.0 * est_res_unscaled + 1e-9 && self.res_leak < 0.05);

        let target_gain = if !converged || near_present {
            1.0
        } else {
            let est_res = if sd <= 0.75 * syf {
                // Mic energy sits well below the linear echo estimate (over-predicted peak or
                // ringing tail): leftover error is residual echo.
                sef
            } else {
                est_res_unscaled * RESIDUAL_OVER_SUBTRACT
            };
            let floor_sq = RESIDUAL_GAIN_FLOOR * RESIDUAL_GAIN_FLOOR;
            let power_gain = ((sef - est_res) / (sef + 1e-12)).clamp(floor_sq, 1.0);
            power_gain.sqrt()
        };
        let prev = self.res_gain;
        let alpha = if target_gain > prev { 0.92 } else { 0.90 };
        let next = prev + alpha * (target_gain - prev);
        self.res_gain = next;
        if next < 0.99 || prev < 0.99 {
            let inv_n = 1.0 / b.max(1) as f32;
            let step = (next - prev) * inv_n;
            let mut g = prev;
            for sample in mic.iter_mut() {
                g += step;
                *sample *= g;
            }
            if next < 0.95 {
                self.stats.residual_suppressed_blocks += 1;
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Spectrum {
    Error,
    History(usize),
    Weights(usize),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice_chat::dsp_fixtures::{
        convolve, energy, room_impulse_response, speech_like, white_noise,
    };

    /// Runs the canceller over `mic` and `far` in 20 ms frames and returns the output.
    fn run(aec: &mut EchoCanceller, mic: &[f32], far: &[f32], rate: u32) -> Vec<f32> {
        let frame = (rate / 50) as usize;
        let mut out = mic.to_vec();
        for (m, f) in out.chunks_mut(frame).zip(far.chunks(frame)) {
            aec.process(m, f);
        }
        out
    }

    fn erle_db(echo: &[f32], residual: &[f32]) -> f64 {
        10.0 * (energy(echo) / energy(residual).max(1e-30)).log10()
    }

    /// ERLE after convergence (ADR-2608 states >= 25 dB from 3 s on; the prototype measured
    /// about 36 dB at 16 kHz and 35 dB at 48 kHz).
    #[test]
    fn erle_after_convergence_meets_the_adr_figure() {
        for rate in [16_000u32, 24_000, 48_000] {
            let n = rate as usize * 6;
            let far = speech_like(n, rate, 1, -20.0);
            let h = room_impulse_response(rate, 1);
            let echo = convolve(&far, &h);
            let noise = white_noise(n, 3, -70.0);
            let mic: Vec<f32> = echo.iter().zip(&noise).map(|(e, v)| e + v).collect();
            let mut aec = EchoCanceller::new(rate);
            let out = run(&mut aec, &mic, &far, rate);
            let residual: Vec<f32> = out.iter().zip(&noise).map(|(o, v)| o - v).collect();
            let from = 3 * rate as usize;
            let erle = erle_db(&echo[from..], &residual[from..]);
            println!("aec {rate} Hz: ERLE {erle:.1} dB over 3-6 s, {:?}", aec.stats());
            assert!(
                erle >= 25.0,
                "{rate} Hz: ERLE {erle:.1} dB after convergence, stats {:?}",
                aec.stats()
            );
            let s = aec.stats();
            assert!(s.transfers > 0 && s.erle_db > 20.0, "{s:?}");
            assert_eq!(
                s.delay_changes, 0,
                "{rate} Hz short-room fixture must not realign: {s:?}"
            );
        }
    }

    /// With no far end at all the output is the input, sample for sample.
    #[test]
    fn near_end_only_passes_through_unchanged() {
        let rate = 16_000;
        let n = rate as usize * 2;
        let near = speech_like(n, rate, 9, -20.0);
        let far = vec![0.0f32; n];
        let mut aec = EchoCanceller::new(rate);
        let out = run(&mut aec, &near, &far, rate);
        assert_eq!(out, near);
        assert_eq!(aec.stats().adapted_blocks, 0);
    }

    /// After converging on far-end speech, the far end goes silent and the local player talks:
    /// once the far-end history leaves the filter tail, the output equals the input within
    /// -60 dB of error.
    #[test]
    fn near_end_after_convergence_passes_within_tolerance() {
        let rate = 16_000u32;
        let n = rate as usize * 6;
        let mut far = speech_like(n, rate, 2, -20.0);
        let half = 3 * rate as usize;
        far[half..].fill(0.0);
        let h = room_impulse_response(rate, 2);
        let echo = convolve(&far, &h);
        let mut near = speech_like(n, rate, 11, -20.0);
        near[..half].fill(0.0);
        let mic: Vec<f32> = echo.iter().zip(&near).map(|(e, v)| e + v).collect();
        let mut aec = EchoCanceller::new(rate);
        let out = run(&mut aec, &mic, &far, rate);
        // Skip the tail of the far end (room response plus the filter's 128 ms memory).
        let from = half + rate as usize / 4;
        let diff: Vec<f32> = out[from..]
            .iter()
            .zip(&near[from..])
            .map(|(o, v)| o - v)
            .collect();
        let snr = 10.0 * (energy(&near[from..]) / energy(&diff).max(1e-30)).log10();
        assert!(
            snr >= 60.0,
            "near-end passthrough error {snr:.1} dB below the signal"
        );
    }

    /// Double talk: converge on far-end speech, then the local player talks over it. The output
    /// path keeps cancelling (ERLE >= 20 dB on the echo part) and the local voice survives (output
    /// minus near end is >= 15 dB below the near end).
    #[test]
    fn double_talk_does_not_wreck_the_output_path() {
        let rate = 16_000u32;
        let n = rate as usize * 7;
        let far = speech_like(n, rate, 4, -20.0);
        let h = room_impulse_response(rate, 4);
        let echo = convolve(&far, &h);
        let half = 3 * rate as usize;
        let mut near = speech_like(n, rate, 8, -16.0);
        near[..half].fill(0.0);
        let mic: Vec<f32> = echo.iter().zip(&near).map(|(e, v)| e + v).collect();
        let mut aec = EchoCanceller::new(rate);
        let out = run(&mut aec, &mic, &far, rate);
        let from = half;
        let residual: Vec<f32> = out[from..]
            .iter()
            .zip(&near[from..])
            .map(|(o, v)| o - v)
            .collect();
        let erle = erle_db(&echo[from..], &residual);
        let near_snr = 10.0 * (energy(&near[from..]) / energy(&residual).max(1e-30)).log10();
        let s = aec.stats();
        println!("aec double talk: ERLE {erle:.1} dB, near-end SNR {near_snr:.1} dB, {s:?}");
        assert!(erle >= 20.0, "ERLE during double talk {erle:.1} dB, {s:?}");
        assert!(near_snr >= 15.0, "near-end SNR {near_snr:.1} dB, {s:?}");
        assert!(s.double_talk_blocks > 0, "the detector never fired: {s:?}");
        assert_eq!(
            s.delay_changes, 0,
            "short-room double-talk fixture must not realign: {s:?}"
        );
    }

    /// The deterministic cost counters per 20 ms frame: at most 12 FFTs (per 10 ms block: one
    /// far-end, two echo estimates, one error, two for the constraint) and 3 x partitions x bins
    /// complex multiply-accumulates per block.
    #[test]
    fn cost_counters_per_frame() {
        let rate = 48_000u32;
        let frame = 960;
        let far = speech_like(frame * 10, rate, 5, -20.0);
        let mut mic = far.clone();
        let mut aec = EchoCanceller::new(rate);
        for (m, f) in mic.chunks_mut(frame).zip(far.chunks(frame)) {
            aec.process(m, f);
        }
        let s = aec.stats();
        assert_eq!(s.blocks, 20);
        assert!(s.ffts <= 12 * 10, "{s:?}");
        let per_block = (3 * aec.partitions() * (aec.block_samples() + 1)) as u64;
        assert!(s.complex_macs <= per_block * 20, "{s:?}");
        assert_eq!(aec.partitions(), 13);
    }

    /// ADR-11843: a candidate lag is frozen at the first block of its streak so
    /// a walking peak cannot accumulate confirmations, a 1-bin offset from `applied_delay` is
    /// treated as already aligned, and a post-reset cooldown ignores new candidates while weights
    /// reconverge.
    #[test]
    fn delay_candidate_freezes_and_post_reset_cooldown_blocks_thrashing() {
        let mut aec = EchoCanceller::new(16_000);
        // Walking lag sequence (each step within 1 of the previous, drifting across bins):
        // because `cand_delay` stays frozen at the streak start, it resets whenever the lag
        // moves more than 1 bin away and never confirms.
        for lag in 10..25 {
            aec.consider_delay_target(lag);
        }
        assert_eq!(aec.stats().delay_changes, 0, "walking lag must not confirm");

        // Confirm a real shift to lag 20.
        for _ in 0..DELAY_CONFIRM_BLOCKS {
            aec.consider_delay_target(20);
        }
        assert_eq!(aec.stats().delay_changes, 1);
        assert_eq!(aec.stats().estimated_delay_ms, 200);
        assert_eq!(aec.delay_cooldown, DELAY_COOLDOWN_BLOCKS);

        // During cooldown, even a far-away lag must be ignored.
        for _ in 0..DELAY_CONFIRM_BLOCKS {
            aec.consider_delay_target(30);
        }
        assert_eq!(
            aec.stats().delay_changes,
            1,
            "cooldown must block realignment right after a reset"
        );

        // Once cooldown expires, 1-bin jitter around applied_delay (20 <-> 21 <-> 19) is already
        // aligned and must never confirm.
        aec.delay_cooldown = 0;
        for step in 0..(DELAY_CONFIRM_BLOCKS * 3) {
            let jittered = if step.is_multiple_of(2) { 21 } else { 19 };
            aec.consider_delay_target(jittered);
        }
        assert_eq!(
            aec.stats().delay_changes,
            1,
            "1-bin jitter around applied_delay must be treated as aligned"
        );
    }
}
