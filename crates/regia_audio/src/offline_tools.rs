// SPDX-License-Identifier: MPL-2.0
//! Offline PCM checks and seeded one-shot synthesis (ADR-12145).
//!
//! These tools operate on decoded interleaved PCM, next to the LUFS meter. Peaks are sample
//! peaks, not oversampled true peaks. Synthesis has a finite attack/release envelope and never
//! crossfades its tail into its head. No audio device or new asset format is required.

use regia_core::math::{Rng, detmath::det_sin};
use serde::{Deserialize, Serialize};

use crate::SoundClip;

/// Invalid offline audio input, with a stable protocol error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("audio_tool_params: {0}")]
pub struct OfflineAudioError(pub &'static str);

/// Peak, clipping and silence measurements over complete interleaved frames.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PcmLevels {
    /// Complete frames analyzed.
    pub frames: usize,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Maximum absolute sample, preserving values above full scale.
    pub peak: f32,
    /// Maximum absolute sample in each channel.
    pub channel_peaks: Vec<f32>,
    /// Root mean square over all channels and frames.
    pub rms: f64,
    /// Samples whose magnitude is at least 1.0.
    pub clipped_samples: usize,
    /// Frames in which every channel is at or below the silence threshold.
    pub silent_frames: usize,
    /// Silent frames before the first audible frame.
    pub leading_silent_frames: usize,
    /// Silent frames after the last audible frame.
    pub trailing_silent_frames: usize,
    /// Longest consecutive run of silent frames, including edges.
    pub longest_silent_frames: usize,
}

/// Analyze decoded PCM without normalizing or clamping it.
///
/// # Errors
/// `audio_tool_params` for empty, non-finite or partial PCM, invalid channel/rate metadata,
/// or a non-finite silence threshold outside `[0, 1)`.
pub fn pcm_levels(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    silence_threshold: f32,
) -> Result<PcmLevels, OfflineAudioError> {
    let channels = usize::from(channels);
    if channels == 0
        || channels > 32
        || sample_rate == 0
        || samples.is_empty()
        || !samples.len().is_multiple_of(channels)
        || !samples.iter().all(|v| v.is_finite())
        || !silence_threshold.is_finite()
        || !(0.0..1.0).contains(&silence_threshold)
    {
        return Err(OfflineAudioError(
            "need finite complete PCM frames, 1..=32 channels, a positive rate and silence threshold in [0,1)",
        ));
    }
    let _span = tracing::info_span!("audio.pcm_levels", samples = samples.len()).entered();
    let mut out = PcmLevels {
        frames: samples.len() / channels,
        sample_rate,
        peak: 0.0,
        channel_peaks: vec![0.0; channels],
        rms: 0.0,
        clipped_samples: 0,
        silent_frames: 0,
        leading_silent_frames: 0,
        trailing_silent_frames: 0,
        longest_silent_frames: 0,
    };
    let mut run = 0;
    let mut sum = 0.0;
    for frame in samples.chunks_exact(channels) {
        let mut silent = true;
        for (channel, &s) in frame.iter().enumerate() {
            let magnitude = s.abs();
            out.channel_peaks[channel] = out.channel_peaks[channel].max(magnitude);
            out.peak = out.peak.max(magnitude);
            out.clipped_samples += usize::from(magnitude >= 1.0);
            silent &= magnitude <= silence_threshold;
            sum += f64::from(s) * f64::from(s);
        }
        if silent {
            run += 1;
            out.silent_frames += 1;
            out.longest_silent_frames = out.longest_silent_frames.max(run);
        } else {
            run = 0;
        }
    }
    // A silent frame after any audible frame is not part of the leading run.
    out.leading_silent_frames = samples
        .chunks_exact(channels)
        .take_while(|f| f.iter().all(|s| s.abs() <= silence_threshold))
        .count();
    out.trailing_silent_frames = run;
    out.rms = (sum / samples.len() as f64).sqrt();
    Ok(out)
}

/// Parameters of a finite mono sound: a linear frequency sweep mixed with seeded white noise.
///
/// This is an API value, not a versioned source asset. All fields may be omitted in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OneShot {
    /// Output sample rate, 8000..=192000 Hz.
    pub sample_rate: u32,
    /// Total output frames, 2..=10 seconds at the output rate.
    pub frames: u32,
    /// Integer random stream seed.
    pub seed: u64,
    /// Starting oscillator frequency, positive and below Nyquist.
    pub start_hz: f32,
    /// Final oscillator frequency, positive and below Nyquist.
    pub end_hz: f32,
    /// Noise fraction, 0..=1 (zero is a pure swept tone).
    pub noise_mix: f32,
    /// Peak linear gain, 0..=1.
    pub gain: f32,
    /// Linear attack length in frames, at least one.
    pub attack_frames: u32,
    /// Linear release length in frames, at least one.
    pub release_frames: u32,
}

impl Default for OneShot {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            frames: 12_000,
            seed: 0,
            start_hz: 220.0,
            end_hz: 55.0,
            noise_mix: 0.5,
            gain: 0.8,
            attack_frames: 240,
            release_frames: 11_760,
        }
    }
}

impl OneShot {
    /// Render deterministic samples with silent first and last samples.
    ///
    /// # Errors
    /// `audio_tool_params` for invalid parameters, aliasing frequencies or over ten seconds.
    pub fn render(&self) -> Result<SoundClip, OfflineAudioError> {
        let valid = (8_000..=192_000).contains(&self.sample_rate)
            && self.frames >= 2
            && self.frames <= self.sample_rate.saturating_mul(10)
            && self.attack_frames > 0
            && self.release_frames > 0
            && self.attack_frames <= self.frames
            && self.release_frames <= self.frames
            && [self.start_hz, self.end_hz]
                .iter()
                .all(|f| f.is_finite() && *f > 0.0 && *f < self.sample_rate as f32 * 0.5)
            && [self.gain, self.noise_mix]
                .iter()
                .all(|v| v.is_finite() && (0.0..=1.0).contains(v));
        if !valid {
            return Err(OfflineAudioError(
                "invalid one-shot rate, length, envelope, frequency or mix",
            ));
        }
        let _span = tracing::info_span!("audio.one_shot", frames = self.frames).entered();
        let mut rng = Rng::new(self.seed);
        let mut phase = 0.0_f64;
        let mut samples = Vec::with_capacity(self.frames as usize);
        for i in 0..self.frames {
            let t = f64::from(i) / f64::from(self.frames - 1);
            let hz = f64::from(self.start_hz) + t * f64::from(self.end_hz - self.start_hz);
            let tone = det_sin((phase * std::f64::consts::TAU) as f32);
            phase += hz / f64::from(self.sample_rate);
            phase -= phase.floor();
            let noise = rng.f32() * 2.0 - 1.0;
            let envelope = (i as f32 / self.attack_frames as f32)
                .min((self.frames - 1 - i) as f32 / self.release_frames as f32)
                .min(1.0);
            samples.push((tone * (1.0 - self.noise_mix) + noise * self.noise_mix) * self.gain * envelope);
        }
        SoundClip::new(samples, self.sample_rate).map_err(|_| OfflineAudioError("invalid rendered clip"))
    }
}

impl crate::SoundAsset {
    /// Measure a decoded sound's stereo playback frames (mono sources are duplicated).
    ///
    /// # Errors
    /// `audio_tool_params` for streaming sounds or invalid samples/thresholds.
    pub fn offline_levels(&self, silence_threshold: f32) -> Result<PcmLevels, OfflineAudioError> {
        let (frames, rate) = self.static_frames().ok_or(OfflineAudioError(
            "decode streaming sounds to memory before analysis",
        ))?;
        let samples: Vec<f32> = frames.iter().flat_map(|f| [f.left, f.right]).collect();
        pcm_levels(&samples, 2, rate, silence_threshold)
    }
}

/// Encode a mono clip as little-endian 16-bit PCM WAV, clipping only at this output boundary.
///
/// # Errors
/// `audio_tool_params` when PCM is non-finite or exceeds the RIFF 32-bit size limit.
pub fn one_shot_wav(clip: &SoundClip) -> Result<Vec<u8>, OfflineAudioError> {
    let data_len = u32::try_from(clip.len())
        .ok()
        .and_then(|n| n.checked_mul(2))
        .filter(|n| *n <= u32::MAX - 36)
        .ok_or(OfflineAudioError("clip exceeds WAV size limit"))?;
    if !clip.samples().iter().all(|s| s.is_finite()) {
        return Err(OfflineAudioError("WAV needs finite samples"));
    }
    let byte_rate = clip
        .sample_rate()
        .checked_mul(2)
        .ok_or(OfflineAudioError("WAV sample rate overflow"))?;
    let mut bytes = Vec::with_capacity(data_len as usize + 44);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(data_len + 36).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&clip.sample_rate().to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for &s in clip.samples() {
        let pcm = (f64::from(s).clamp(-1.0, 1.0) * 32768.0)
            .round()
            .clamp(-32768.0, 32767.0) as i16;
        bytes.extend_from_slice(&pcm.to_le_bytes());
    }
    Ok(bytes)
}
