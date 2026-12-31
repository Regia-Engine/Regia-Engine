// SPDX-License-Identifier: MPL-2.0
//! `strong` noise suppression for voice chat (`docs/specs/59-voice-chat.md` § 2.7 step 2,
//! ADR-16837), behind the feature `voice-denoise-rnn`.
//!
//! A small recurrent network sets the gain of 22 frequency bands every 10 ms and a pitch comb filter
//! removes noise between the harmonics (J.-M. Valin, "A Hybrid DSP/Deep Learning Approach to
//! Real-Time Full-Band Speech Enhancement", IEEE MMSP 2018, arXiv 1709.08243). The network and its
//! weights come from the `nnnoiseless` crate; this module adapts them to the capture chain.
//!
//! The network runs at 48 kHz on 480-sample blocks. A 48 kHz chain feeds it directly; 16 and 24 kHz
//! chains are converted by a linear-phase polyphase low-pass ([`FIR_TAPS`] taps at 48 kHz, Kaiser
//! window, about 70 dB stop band) on the way in and the same filter on the way out.
//!
//! Microphone audio only: nothing here feeds simulation state.

use super::denoise::NoiseSuppressorStats;
use nnnoiseless::DenoiseState;

/// Rate the network runs at, Hz.
const NETWORK_RATE: u32 = 48_000;
/// Samples per network block (10 ms at [`NETWORK_RATE`]).
const BLOCK: usize = DenoiseState::FRAME_SIZE;
/// Taps of the rate-conversion low-pass at [`NETWORK_RATE`]. Odd, so its delay is whole samples.
const FIR_TAPS: usize = 145;
/// Delay of one pass through the low-pass, samples at [`NETWORK_RATE`]. The two passes together
/// delay by a multiple of both conversion factors (2 and 3), so the total is whole chain samples.
const FIR_DELAY: usize = FIR_TAPS / 2;
/// Kaiser window shape for about 70 dB of stop-band attenuation.
const KAISER_BETA: f64 = 6.755;
/// Center of the low-pass transition as a fraction of the chain rate: the transition ends at the
/// chain's Nyquist frequency.
const CUTOFF: f64 = 0.455;
/// The network takes samples in the 16-bit integer range.
const PCM_SCALE: f32 = 32_768.0;
/// Transforms the network runs per block (signal, pitch-delayed signal, synthesis).
const FFTS_PER_BLOCK: u64 = 3;
/// Leading phase correction for the network's 48 kHz high-pass, 1 minus its second pole coefficient.
const PHASE_GAIN: f32 = 0.004;

/// The `strong` recurrent-network noise suppressor.
#[derive(Clone)]
pub(super) struct StrongNoiseSuppressor {
    network: Box<DenoiseState<'static>>,
    /// 48 kHz samples per chain sample (1, 2 or 3).
    factor: usize,
    /// Chain samples per 10 ms block.
    hop: usize,
    /// Low-pass coefficients, unity gain at DC. Empty when `factor` is 1.
    fir: Vec<f32>,
    /// Newest chain samples, oldest first: the filter history, then the current block.
    up_history: Vec<f32>,
    /// Newest network output, oldest first: the filter history, then the current block.
    down_history: Vec<f32>,
    input: [f32; BLOCK],
    output: [f32; BLOCK],
    /// Low-frequency correction carried across network blocks, in 16-bit sample units.
    phase_tail: f32,
    /// Energy of the last blocks fed to the network, for the reported gain.
    previous_energy: f64,
    stats: NoiseSuppressorStats,
}

impl std::fmt::Debug for StrongNoiseSuppressor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StrongNoiseSuppressor")
            .field("factor", &self.factor)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl StrongNoiseSuppressor {
    /// Whether the network can run in a chain at `sample_rate`: the voice profiles' rates.
    pub(super) fn supports(sample_rate: u32) -> bool {
        matches!(sample_rate, 16_000 | 24_000 | NETWORK_RATE)
    }

    /// A suppressor for `sample_rate`, or `None` for a rate [`Self::supports`] refuses.
    pub(super) fn new(sample_rate: u32) -> Option<Self> {
        if !Self::supports(sample_rate) {
            return None;
        }
        let factor = (NETWORK_RATE / sample_rate) as usize;
        let hop = BLOCK / factor;
        let (fir, up_history, down_history) = if factor == 1 {
            (Vec::new(), Vec::new(), Vec::new())
        } else {
            (
                low_pass(CUTOFF * f64::from(sample_rate) / f64::from(NETWORK_RATE)),
                vec![0.0; (FIR_TAPS - 1) / factor + hop],
                vec![0.0; FIR_TAPS - 1 + BLOCK],
            )
        };
        let mut suppressor = Self {
            network: DenoiseState::new(),
            factor,
            hop,
            fir,
            up_history,
            down_history,
            input: [0.0; BLOCK],
            output: [0.0; BLOCK],
            phase_tail: 0.0,
            previous_energy: 0.0,
            stats: NoiseSuppressorStats::default(),
        };
        // The network's transform plans and scratch are cached per thread on first use: run one
        // block of silence here so the first voice frame does not allocate them.
        suppressor.run_network();
        Some(suppressor)
    }

    /// Chain samples the stage delays its input by: one network block, plus both passes of the
    /// rate conversion below 48 kHz.
    pub(super) fn latency_samples(&self) -> usize {
        let conversion = if self.factor == 1 { 0 } else { 2 * FIR_DELAY };
        (BLOCK + conversion) / self.factor
    }

    /// The counters. The network does not estimate a noise floor, so that field stays at the
    /// silence floor.
    pub(super) fn stats(&self) -> NoiseSuppressorStats {
        NoiseSuppressorStats {
            noise_floor_db: SILENCE_DB,
            ..self.stats
        }
    }

    /// Clears the counters (the network state stays).
    pub(super) fn reset_stats(&mut self) {
        self.stats = NoiseSuppressorStats {
            mean_gain_db: self.stats.mean_gain_db,
            ..NoiseSuppressorStats::default()
        };
    }

    /// Suppresses noise in `samples`, in place, whole 10 ms blocks at a time; a trailing partial
    /// block passes through unchanged (voice frames are always two blocks).
    pub(super) fn process(&mut self, samples: &mut [f32]) {
        for block in samples.chunks_exact_mut(self.hop) {
            self.load(block);
            let energy = block_energy(&self.input);
            self.run_network();
            self.stats.hops += 1;
            self.stats.ffts += FFTS_PER_BLOCK;
            // The output is one block behind the input, so it is compared with the block before.
            let out = block_energy(&self.output);
            self.stats.mean_gain_db = if self.previous_energy > 0.0 && out > 0.0 {
                (10.0 * (out / self.previous_energy).log10()).clamp(f64::from(SILENCE_DB), 0.0) as f32
            } else {
                0.0
            };
            self.previous_energy = energy;
            self.store(block);
        }
    }

    /// Runs the network on `input` into `output`.
    fn run_network(&mut self) {
        // The network's inverse transform is only defined for finite spectra, and it was trained on
        // 16-bit input: keep every sample finite and in that range. `clamp` passes NaN on, so the
        // finite check is separate.
        for s in &mut self.input {
            *s = if s.is_finite() {
                s.clamp(-PCM_SCALE, PCM_SCALE - 1.0)
            } else {
                0.0
            };
        }
        self.network.process_frame(&mut self.output, &self.input);

        // The network high-pass advances the lowest harmonics even after the block delay.
        // With q a unit delay, its inverse is 1 + 0.004 q/(1-q) + 0.00001 q/(1-q)^2.
        // Keep the leading correction and leak its integrator at half the gain. This bounds
        // the DC gain at three and leaves the network's DC rejection intact. Work at 48 kHz
        // before measuring the level or converting back to the capture rate.
        for sample in &mut self.output {
            let x = *sample;
            *sample += self.phase_tail;
            self.phase_tail += PHASE_GAIN * (x - 0.5 * self.phase_tail);
        }
        if self.phase_tail.is_subnormal() {
            self.phase_tail = 0.0;
        }
    }

    /// Converts one chain block to the network's rate and range.
    fn load(&mut self, block: &[f32]) {
        if self.factor == 1 {
            for (d, s) in self.input.iter_mut().zip(block) {
                *d = s * PCM_SCALE;
            }
            return;
        }
        self.up_history.copy_within(self.hop.., 0);
        let keep = self.up_history.len() - self.hop;
        self.up_history[keep..].copy_from_slice(block);
        // Zero-stuffing leaves every `factor`-th input non-zero, so each output phase uses only its
        // own coefficients; the factor restores the level.
        let gain = PCM_SCALE * self.factor as f32;
        for (i, d) in self.input.iter_mut().enumerate() {
            let newest = keep + i / self.factor;
            let phase = i % self.factor;
            let sum: f32 = self.fir[phase..]
                .iter()
                .step_by(self.factor)
                .zip(self.up_history[..=newest].iter().rev())
                .map(|(c, x)| c * x)
                .sum();
            *d = sum * gain;
        }
    }

    /// Converts the network's output back to one chain block.
    fn store(&mut self, block: &mut [f32]) {
        if self.factor == 1 {
            for (d, s) in block.iter_mut().zip(&self.output) {
                *d = s / PCM_SCALE;
            }
            return;
        }
        self.down_history.copy_within(BLOCK.., 0);
        let keep = FIR_TAPS - 1;
        self.down_history[keep..].copy_from_slice(&self.output);
        for (i, d) in block.iter_mut().enumerate() {
            // The filter is symmetric, so its order against the history does not matter.
            let window = &self.down_history[i * self.factor..i * self.factor + FIR_TAPS];
            let sum: f32 = self.fir.iter().zip(window).map(|(c, x)| c * x).sum();
            *d = sum / PCM_SCALE;
        }
    }
}

/// Level reported when there is nothing to measure, dB.
const SILENCE_DB: f32 = -120.0;

fn block_energy(samples: &[f32]) -> f64 {
    samples.iter().map(|s| f64::from(*s) * f64::from(*s)).sum()
}

/// Kaiser-windowed sinc low-pass of [`FIR_TAPS`] taps with unity gain at DC; `cutoff` in cycles per
/// sample (J. F. Kaiser, "Nonrecursive digital filter design using the I0-sinh window function",
/// IEEE ISCAS 1974).
fn low_pass(cutoff: f64) -> Vec<f32> {
    let center = FIR_DELAY as f64;
    let taps: Vec<f64> = (0..FIR_TAPS)
        .map(|i| {
            let x = i as f64 - center;
            let arg = std::f64::consts::TAU * cutoff * x;
            let sinc = if x == 0.0 { 1.0 } else { arg.sin() / arg };
            let edge = x / center;
            sinc * bessel_i0(KAISER_BETA * (1.0 - edge * edge).max(0.0).sqrt())
        })
        .collect();
    let sum: f64 = taps.iter().sum();
    taps.iter().map(|t| (t / sum) as f32).collect()
}

/// Modified Bessel function of the first kind, order zero, by its power series (30 terms are
/// exact to `f64` rounding for arguments up to 10).
fn bessel_i0(x: f64) -> f64 {
    let q = x * x / 4.0;
    let mut term = 1.0;
    let mut sum = 1.0;
    for k in 1..=30u32 {
        term *= q / f64::from(k * k);
        sum += term;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice_chat::denoise::NoiseSuppressor;
    use crate::voice_chat::dsp_fixtures::{energy, voiced_speech, white_noise};

    /// Signal-to-noise ratio of `out` against `clean` delayed by `delay` samples, dB, over
    /// everything after `from`.
    fn snr_db(clean: &[f32], out: &[f32], delay: usize, from: usize) -> f64 {
        let reference = &clean[from - delay..clean.len() - delay];
        let error: Vec<f32> = out[from..].iter().zip(reference).map(|(o, c)| o - c).collect();
        10.0 * (energy(reference) / energy(&error)).log10()
    }

    /// Voiced, formant-filtered syllables in white noise at every profile rate: the network leaves
    /// a cleaner voice than the spectral gain.
    #[test]
    fn strong_beats_light_on_the_noise_fixture() {
        for rate in [16_000u32, 24_000, 48_000] {
            let n = rate as usize * 6;
            let clean = voiced_speech(n, rate, 3, -23.0);
            let noise = white_noise(n, 11, -28.0);
            let noisy: Vec<f32> = clean.iter().zip(&noise).map(|(c, v)| c + v).collect();
            let from = 2 * rate as usize;

            let mut light = NoiseSuppressor::new(rate);
            let mut light_out = noisy.clone();
            light.process(&mut light_out);
            let light_snr = snr_db(&clean, &light_out, light.latency_samples(), from);

            let mut strong = StrongNoiseSuppressor::new(rate).expect("a profile rate");
            let mut strong_out = noisy.clone();
            strong.process(&mut strong_out);
            let strong_snr = snr_db(&clean, &strong_out, strong.latency_samples(), from);

            let input_snr = snr_db(&clean, &noisy, 0, from);
            println!(
                "{rate} Hz: input {input_snr:.1} dB, light {light_snr:.1} dB, strong {strong_snr:.1} dB"
            );
            assert!(
                strong_snr > light_snr + 1.0,
                "{rate} Hz: strong {strong_snr:.1} dB, light {light_snr:.1} dB"
            );
            assert!(strong_snr > input_snr + 3.0, "{rate} Hz: {strong_snr:.1} dB");
        }
    }

    /// Prints the cost of the network and of the spectral gain, per 10 ms, for one and eight
    /// independent voices.
    #[test]
    #[ignore = "cost probe: prints a timing, asserts none"]
    fn suppressor_cost_per_10_ms() {
        const FRAMES: usize = 500;
        for rate in [16_000u32, 24_000, 48_000] {
            let frame = rate as usize / 50;
            let noise = white_noise(frame * FRAMES, 11, -28.0);
            let voice: Vec<f32> = voiced_speech(frame * FRAMES, rate, 3, -23.0)
                .iter()
                .zip(&noise)
                .map(|(c, v)| c + v)
                .collect();
            for voices in [1usize, 8] {
                let mut strong = vec![StrongNoiseSuppressor::new(rate).expect("a profile rate"); voices];
                let mut light: Vec<_> = (0..voices).map(|_| NoiseSuppressor::new(rate)).collect();
                let mut buffer = vec![0.0f32; frame];
                let mut cost = |process: &mut dyn FnMut(usize, &mut [f32])| {
                    let start = regia_core::clock::Instant::now();
                    for block in voice.chunks_exact(frame) {
                        for index in 0..voices {
                            buffer.copy_from_slice(block);
                            process(index, &mut buffer);
                            std::hint::black_box(&buffer);
                        }
                    }
                    start.elapsed().as_secs_f64() * 1e6 / FRAMES as f64 / 2.0
                };
                let strong_us = cost(&mut |i, samples| strong[i].process(samples));
                let light_us = cost(&mut |i, samples| light[i].process(samples));
                println!(
                    "{rate} Hz, {voices} voices: strong {strong_us:.1} us, light {light_us:.1} us per 10 ms"
                );
            }
        }
    }

    /// The reported latency is where the output actually lines up with the input: the
    /// cross-correlation of a clean voice with its processed copy peaks there.
    #[test]
    fn reported_latency_matches_the_output() {
        for (rate, expected) in [(16_000u32, 208usize), (24_000, 312), (48_000, 480)] {
            let n = rate as usize * 3;
            let clean = voiced_speech(n, rate, 5, -20.0);
            let mut out = clean.clone();
            let mut strong = StrongNoiseSuppressor::new(rate).expect("a profile rate");
            strong.process(&mut out);
            assert_eq!(strong.latency_samples(), expected);
            let from = rate as usize;
            let correlation = |delay: usize| -> f64 {
                out[from..]
                    .iter()
                    .zip(&clean[from - delay..])
                    .map(|(o, c)| f64::from(*o) * f64::from(*c))
                    .sum()
            };
            let best = (expected - 40..=expected + 40)
                .max_by(|a, b| correlation(*a).total_cmp(&correlation(*b)))
                .expect("a delay");
            // The network's own high-pass turns the phase of the lowest harmonics a little.
            assert!(
                best.abs_diff(expected) <= rate as usize / 8_000,
                "{rate} Hz: reported {expected}, measured {best}"
            );
        }
    }

    /// Non-finite and far out-of-range samples never reach the network: the output stays finite
    /// and the stage keeps working on the next frames.
    #[test]
    fn bad_samples_never_reach_the_network() {
        for rate in [16_000u32, 48_000] {
            let mut strong = StrongNoiseSuppressor::new(rate).expect("a profile rate");
            let hop = rate as usize / 100;
            let mut frame = vec![0.1f32; 2 * hop];
            frame[3] = f32::NAN;
            frame[7] = f32::INFINITY;
            frame[9] = -f32::MAX;
            strong.process(&mut frame);
            for seed in 0..20 {
                let mut next = white_noise(2 * hop, seed, -30.0);
                strong.process(&mut next);
                if seed > 2 {
                    assert!(next.iter().all(|s| s.is_finite()), "{rate} Hz, frame {seed}");
                }
            }
            assert_eq!(strong.stats().ffts, 21 * 2 * FFTS_PER_BLOCK);
        }
    }

    /// The conversion filter passes the voice band and stops everything above the chain's Nyquist
    /// frequency.
    #[test]
    fn conversion_filter_response() {
        for rate in [16_000u32, 24_000] {
            let fir = low_pass(CUTOFF * f64::from(rate) / f64::from(NETWORK_RATE));
            let gain_db = |hz: f64| -> f64 {
                let w = std::f64::consts::TAU * hz / f64::from(NETWORK_RATE);
                let (re, im) = fir.iter().enumerate().fold((0.0, 0.0), |(re, im), (i, c)| {
                    let (s, k) = (w * i as f64).sin_cos();
                    (re + f64::from(*c) * k, im + f64::from(*c) * s)
                });
                20.0 * (re * re + im * im).sqrt().max(1e-12).log10()
            };
            let nyquist = f64::from(rate) / 2.0;
            for hz in [100.0, 1_000.0, 4_000.0, nyquist * 0.8] {
                assert!(gain_db(hz).abs() < 0.1, "{rate}: {hz} Hz {:.2} dB", gain_db(hz));
            }
            for hz in [nyquist, nyquist * 1.2, 20_000.0] {
                assert!(gain_db(hz) < -60.0, "{rate}: {hz} Hz {:.1} dB", gain_db(hz));
            }
        }
    }

    /// Rates the voice profiles do not use are refused, so the chain runs the light stage instead.
    #[test]
    fn other_rates_are_refused() {
        assert!(StrongNoiseSuppressor::new(8_000).is_none());
        assert!(StrongNoiseSuppressor::new(44_100).is_none());
        assert!(StrongNoiseSuppressor::supports(24_000));
    }

    /// With no added noise, keep the waveform error below about one eighth of the voice RMS.
    /// Feed individual capture frames so filter state has to survive across calls.
    #[test]
    fn strong_preserves_clean_speech_across_capture_frames() {
        for rate in [16_000u32, 24_000, 48_000] {
            let clean = voiced_speech(rate as usize * 6, rate, 3, -23.0);
            let mut out = clean.clone();
            let mut strong = StrongNoiseSuppressor::new(rate).expect("a profile rate");
            for frame in out.chunks_exact_mut(rate as usize / 50) {
                strong.process(frame);
            }
            let snr = snr_db(&clean, &out, strong.latency_samples(), 2 * rate as usize);
            assert!(snr > 18.0, "{rate} Hz: clean speech {snr:.2} dB");
        }
    }
}
