// SPDX-License-Identifier: MPL-2.0
//! IEEE-754 32-bit float WAV I/O and unclamped take recording (ADR-16853).
//!
//! Integer 16-bit and 24-bit WAV formats clip any sample outside `[-1.0, 1.0]`. Recording and
//! saving takes as 32-bit IEEE float WAV (`WAVE_FORMAT_IEEE_FLOAT = 3`) preserves headroom above
//! 0 dBFS (such as `+6 dBFS`, linear amplitude `~2.0`) bit-for-bit across record, atomic save
//! and reopen. Non-finite values (`NaN`, `±inf`) are sanitized to `0.0` at capture time and
//! rejected when encoding.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::decode::MAX_SOUND_SAMPLE_RATE;
use crate::error::AudioError;
use crate::sound::SoundAsset;
use crate::voice::AudioCapture;

/// RIFF WAVE `wFormatTag` for 32-bit IEEE floating-point PCM.
pub const WAV_FORMAT_IEEE_FLOAT: u16 = 3;

/// RIFF WAVE `wFormatTag` for `WAVE_FORMAT_EXTENSIBLE`.
const WAV_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` GUID (`00000003-0000-0010-8000-00aa00389b71`).
const SUBTYPE_IEEE_FLOAT_GUID: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// Most channels supported by [`encode_wav_f32`] and [`decode_wav_f32`].
pub const MAX_FLOAT_WAV_CHANNELS: u16 = 32;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Decoded 32-bit IEEE float WAV data, preserving samples above 0 dBFS unchanged.
#[derive(Clone, Debug, PartialEq)]
pub struct FloatWav {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Interleaved channel count.
    pub channels: u16,
    /// Interleaved finite `f32` samples (unclamped).
    pub samples: Vec<f32>,
}

impl FloatWav {
    /// Number of complete frames (`samples.len() / channels`).
    #[must_use]
    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.channels.max(1))
    }

    /// Maximum absolute sample across all channels (preserves values above `1.0`).
    #[must_use]
    pub fn peak(&self) -> f32 {
        self.samples
            .iter()
            .copied()
            .filter(|s| s.is_finite())
            .map(f32::abs)
            .fold(0.0_f32, f32::max)
    }

    /// Peak level in dBFS (`20 * log10(peak)`), or `None` for digital silence.
    #[must_use]
    pub fn peak_dbfs(&self) -> Option<f32> {
        let p = self.peak();
        (p > 0.0).then(|| 20.0 * p.log10())
    }
}

/// Encodes interleaved finite `f32` samples as a standard 32-bit IEEE float WAV
/// (`WAVE_FORMAT_IEEE_FLOAT`, tag `3`, with a `fact` chunk) without clamping headroom above 0 dBFS.
///
/// # Errors
/// [`AudioError::Invalid`] when channels, sample rate, frame alignment, finiteness or RIFF size
/// limits are violated.
pub fn encode_wav_f32(samples: &[f32], channels: u16, sample_rate: u32) -> Result<Vec<u8>, AudioError> {
    if channels == 0 || channels > MAX_FLOAT_WAV_CHANNELS {
        return Err(AudioError::Invalid(format!(
            "wav_f32_channels: channels {channels} must be in 1..={MAX_FLOAT_WAV_CHANNELS}"
        )));
    }
    if sample_rate == 0 || sample_rate > MAX_SOUND_SAMPLE_RATE {
        return Err(AudioError::Invalid(format!(
            "wav_f32_sample_rate: sample rate {sample_rate} must be in 1..={MAX_SOUND_SAMPLE_RATE}"
        )));
    }
    let ch = usize::from(channels);
    if samples.is_empty() || !samples.len().is_multiple_of(ch) {
        return Err(AudioError::Invalid(
            "wav_f32_samples: need non-empty complete interleaved frames".into(),
        ));
    }
    if !samples.iter().all(|s| s.is_finite()) {
        return Err(AudioError::Invalid(
            "wav_f32_samples: all samples must be finite".into(),
        ));
    }
    let frames = samples.len() / ch;
    let frames_u32 = u32::try_from(frames)
        .map_err(|_| AudioError::Invalid("wav_f32_size: frame count exceeds RIFF limit".into()))?;
    let data_bytes = u32::try_from(samples.len())
        .ok()
        .and_then(|n| n.checked_mul(4))
        // RIFF header: "WAVE" (4) + fmt chunk (24) + fact chunk (12) + data header (8) = 48.
        .filter(|n| *n <= u32::MAX - 48)
        .ok_or_else(|| AudioError::Invalid("wav_f32_size: audio exceeds 4 GiB RIFF limit".into()))?;
    let block_align = channels
        .checked_mul(4)
        .ok_or_else(|| AudioError::Invalid("wav_f32_channels: block align overflow".into()))?;
    let byte_rate = sample_rate
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| AudioError::Invalid("wav_f32_sample_rate: byte rate overflow".into()))?;

    let riff_size = 48 + data_bytes;
    let mut out = Vec::with_capacity(riff_size as usize + 8);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    // `fmt ` chunk (16-byte standard IEEE float format).
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&WAV_FORMAT_IEEE_FLOAT.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&32_u16.to_le_bytes());
    // `fact` chunk required by the RIFF WAVE specification for non-PCM formats.
    out.extend_from_slice(b"fact");
    out.extend_from_slice(&4_u32.to_le_bytes());
    out.extend_from_slice(&frames_u32.to_le_bytes());
    // `data` chunk: raw little-endian IEEE-754 f32, unclamped.
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(out)
}

/// Decodes a 32-bit IEEE float WAV (`WAVE_FORMAT_IEEE_FLOAT` or `WAVE_FORMAT_EXTENSIBLE` with
/// IEEE float subtype) without clamping values above 0 dBFS.
///
/// # Errors
/// [`AudioError::LoadFailed`] for non-RIFF/WAVE bytes, non-float formats, truncated chunks or
/// non-finite samples; [`AudioError::SampleRateTooHigh`] past [`MAX_SOUND_SAMPLE_RATE`].
pub fn decode_wav_f32(bytes: &[u8], label: &str) -> Result<FloatWav, AudioError> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(AudioError::load(label, "not a RIFF WAVE file"));
    }
    let riff_declared = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if bytes.len() < 8usize.saturating_add(riff_declared) {
        return Err(AudioError::load(label, "truncated RIFF WAVE file"));
    }

    let mut pos = 12usize;
    let mut fmt_info: Option<(u16, u32)> = None;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size =
            u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]]) as usize;
        pos += 8;
        let Some(end) = pos.checked_add(size) else {
            return Err(AudioError::load(label, "corrupt WAV chunk size"));
        };
        if end > bytes.len() {
            return Err(AudioError::load(label, "truncated WAV chunk"));
        }
        let payload = &bytes[pos..end];
        if id == b"fmt " {
            if payload.len() < 16 {
                return Err(AudioError::load(label, "truncated fmt chunk"));
            }
            let tag = u16::from_le_bytes([payload[0], payload[1]]);
            let channels = u16::from_le_bytes([payload[2], payload[3]]);
            let sample_rate = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let bits = u16::from_le_bytes([payload[14], payload[15]]);
            let is_float = match tag {
                WAV_FORMAT_IEEE_FLOAT => true,
                WAV_FORMAT_EXTENSIBLE => payload.len() >= 40 && payload[24..40] == SUBTYPE_IEEE_FLOAT_GUID,
                _ => false,
            };
            if !is_float || bits != 32 {
                return Err(AudioError::load(
                    label,
                    format!("expected 32-bit IEEE float WAV (tag 3), got tag {tag} / {bits}-bit"),
                ));
            }
            if channels == 0 || channels > MAX_FLOAT_WAV_CHANNELS {
                return Err(AudioError::load(
                    label,
                    format!("unsupported channel count {channels}"),
                ));
            }
            if sample_rate == 0 {
                return Err(AudioError::load(label, "unknown sample rate"));
            }
            if sample_rate > MAX_SOUND_SAMPLE_RATE {
                return Err(AudioError::SampleRateTooHigh {
                    path: label.to_string(),
                    sample_rate,
                    max: MAX_SOUND_SAMPLE_RATE,
                });
            }
            fmt_info = Some((channels, sample_rate));
        } else if id == b"data" {
            data_slice = Some(payload);
        }
        // RIFF chunks are word-aligned (padded by 1 byte when size is odd).
        pos = end.saturating_add(size & 1);
    }

    let (channels, sample_rate) = fmt_info.ok_or_else(|| AudioError::load(label, "missing fmt chunk"))?;
    let data = data_slice.ok_or_else(|| AudioError::load(label, "missing data chunk"))?;
    let frame_bytes = usize::from(channels) * 4;
    if data.is_empty() || !data.len().is_multiple_of(frame_bytes) {
        return Err(AudioError::load(
            label,
            "data chunk is empty or truncated mid-frame",
        ));
    }
    let (chunks, _) = data.as_chunks::<4>();
    let mut samples = Vec::with_capacity(chunks.len());
    for &raw in chunks {
        let value = f32::from_le_bytes(raw);
        if !value.is_finite() {
            return Err(AudioError::load(label, "non-finite sample in float WAV"));
        }
        samples.push(value);
    }
    Ok(FloatWav {
        sample_rate,
        channels,
        samples,
    })
}

fn temp_sibling_path(path: &Path) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("take.wav");
    path.with_file_name(format!(".{name}.tmp.{pid}.{seq}"))
}

/// Atomically writes interleaved `f32` samples to `path` as a 32-bit IEEE float WAV without
/// clamping values above 0 dBFS.
///
/// Writes to a sibling temporary file, syncs to disk, and renames into place so a reader never
/// observes a partial or truncated WAV file.
///
/// # Errors
/// [`AudioError::Invalid`] for invalid audio metadata/samples; [`AudioError::LoadFailed`] on I/O
/// failure.
pub fn save_wav_f32_atomic(
    path: &Path,
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
) -> Result<(), AudioError> {
    let bytes = encode_wav_f32(samples, channels, sample_rate)?;
    let label = path.display().to_string();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| AudioError::load(&label, e))?;
    }
    let tmp = temp_sibling_path(path);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(AudioError::load(&label, err));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(AudioError::load(&label, err));
    }
    Ok(())
}

/// Reads and decodes a 32-bit IEEE float WAV file from `path`, preserving headroom above 0 dBFS.
///
/// # Errors
/// [`AudioError::LoadFailed`] or [`AudioError::SampleRateTooHigh`].
pub fn load_wav_f32(path: &Path) -> Result<FloatWav, AudioError> {
    let label = path.display().to_string();
    let bytes = std::fs::read(path).map_err(|e| AudioError::load(&label, e))?;
    decode_wav_f32(&bytes, &label)
}

/// Records `f32` audio takes without clamping samples above 0 dBFS and saves them atomically as
/// 32-bit IEEE float WAV files.
#[derive(Clone, Debug)]
pub struct FloatTakeRecorder {
    channels: u16,
    sample_rate: u32,
    samples: Vec<f32>,
}

impl FloatTakeRecorder {
    /// Creates an empty take recorder for `channels` (`1..=32`) at `sample_rate`.
    ///
    /// # Errors
    /// [`AudioError::Invalid`] for unsupported channel count or sample rate.
    pub fn new(channels: u16, sample_rate: u32) -> Result<Self, AudioError> {
        if channels == 0 || channels > MAX_FLOAT_WAV_CHANNELS {
            return Err(AudioError::Invalid(format!(
                "wav_f32_channels: channels {channels} must be in 1..={MAX_FLOAT_WAV_CHANNELS}"
            )));
        }
        if sample_rate == 0 || sample_rate > MAX_SOUND_SAMPLE_RATE {
            return Err(AudioError::Invalid(format!(
                "wav_f32_sample_rate: sample rate {sample_rate} must be in 1..={MAX_SOUND_SAMPLE_RATE}"
            )));
        }
        Ok(Self {
            channels,
            sample_rate,
            samples: Vec::new(),
        })
    }

    /// Channel count of this take.
    #[must_use]
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Sample rate of this take in Hz.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Complete frames recorded so far.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.channels)
    }

    /// Recorded interleaved samples (unclamped).
    #[must_use]
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// Appends interleaved `samples` without clamping finite values above 0 dBFS. Non-finite
    /// values (`NaN`, `±inf`) are stored as `0.0`. Returns frames appended.
    ///
    /// # Errors
    /// [`AudioError::Invalid`] when `samples.len()` is not a multiple of `channels`.
    pub fn push_interleaved(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        let ch = usize::from(self.channels);
        if !samples.len().is_multiple_of(ch) {
            return Err(AudioError::Invalid(
                "wav_f32_samples: pushed block is not whole frames".into(),
            ));
        }
        self.samples
            .extend(samples.iter().map(|&s| if s.is_finite() { s } else { 0.0 }));
        Ok(samples.len() / ch)
    }

    /// Drains mono samples from an [`AudioCapture`] and appends them without clamping headroom.
    /// When the recorder is multi-channel, each mono sample is replicated across channels.
    pub fn record_from_capture(&mut self, capture: &mut AudioCapture, dt: f64) -> usize {
        let mono = capture.drain(dt);
        let ch = usize::from(self.channels);
        if ch == 1 {
            self.samples
                .extend(mono.iter().map(|&s| if s.is_finite() { s } else { 0.0 }));
        } else {
            self.samples.reserve(mono.len().saturating_mul(ch));
            for &s in &mono {
                let finite = if s.is_finite() { s } else { 0.0 };
                for _ in 0..ch {
                    self.samples.push(finite);
                }
            }
        }
        mono.len()
    }

    /// Maximum absolute sample recorded so far (preserves headroom above `1.0`).
    #[must_use]
    pub fn peak(&self) -> f32 {
        self.samples.iter().copied().map(f32::abs).fold(0.0_f32, f32::max)
    }

    /// Peak level in dBFS (`20 * log10(peak)`), or `None` for digital silence.
    #[must_use]
    pub fn peak_dbfs(&self) -> Option<f32> {
        let p = self.peak();
        (p > 0.0).then(|| 20.0 * p.log10())
    }

    /// Saves the recorded take atomically as a 32-bit IEEE float WAV file.
    ///
    /// # Errors
    /// [`AudioError::Invalid`] if nothing was recorded; [`AudioError::LoadFailed`] on I/O error.
    pub fn save_wav(&self, path: &Path) -> Result<(), AudioError> {
        save_wav_f32_atomic(path, &self.samples, self.channels, self.sample_rate)
    }
}

impl SoundAsset {
    /// Saves a static [`SoundAsset`] atomically to `path` as a stereo 32-bit IEEE float WAV,
    /// preserving any float32 headroom above 0 dBFS.
    ///
    /// # Errors
    /// [`AudioError::Invalid`] for streaming assets not yet decoded or invalid samples;
    /// [`AudioError::LoadFailed`] on I/O error.
    pub fn save_wav_f32(&self, path: &Path) -> Result<(), AudioError> {
        let (frames, sample_rate) = self.static_frames().ok_or_else(|| {
            AudioError::Invalid("wav_f32_streaming: decode streaming sound to memory before saving".into())
        })?;
        let samples: Vec<f32> = frames.iter().flat_map(|f| [f.left, f.right]).collect();
        save_wav_f32_atomic(path, &samples, 2, sample_rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::VoiceCaptureSettings;

    /// Acceptance: a +6 dBFS float recording survives record (AudioCapture -> FloatTakeRecorder),
    /// atomic save (32-bit IEEE float WAV), and reopen (both `load_wav_f32` and
    /// `SoundAsset::from_file_static`) bit-for-bit unchanged.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn plus_6_dbfs_float_recording_reads_back_unchanged_after_save_and_reopen() {
        let dir = regia_test_utils::unique_temp_dir("float_wav_headroom");
        let path = dir.join("hot_take.wav");

        // +6 dBFS linear amplitude (10^(6/20) ~= 1.9952623).
        let gain_plus_6db = 10.0_f32.powf(6.0 / 20.0);
        let rate = 48_000;
        let source: Vec<f32> = (0..2_048)
            .map(|i| (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin() * gain_plus_6db)
            .collect();

        // 1. Record through AudioCapture (headless callback injection) into FloatTakeRecorder.
        let mut capture = AudioCapture::headless(&VoiceCaptureSettings {
            sample_rate: rate,
            ..VoiceCaptureSettings::default()
        });
        capture.push_callback_block(&source);

        let mut recorder = FloatTakeRecorder::new(1, rate).expect("recorder");
        let captured = recorder.record_from_capture(&mut capture, 0.05);
        assert_eq!(captured, source.len());
        assert!(
            (recorder.peak() - gain_plus_6db).abs() < 1.0e-4,
            "recorder must keep +6 dBFS headroom: peak={}",
            recorder.peak()
        );
        let recorded_db = recorder.peak_dbfs().expect("dbfs");
        assert!(
            (recorded_db - 6.0).abs() < 0.05,
            "recorded peak should be ~+6 dBFS, got {recorded_db}"
        );

        // 2. Save atomically as 32-bit IEEE float WAV.
        recorder.save_wav(&path).expect("save float wav");

        // Confirm raw WAV header declares IEEE float (format tag 3, 32 bits).
        let raw = std::fs::read(&path).expect("read bytes");
        assert_eq!(&raw[0..4], b"RIFF");
        assert_eq!(&raw[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes([raw[20], raw[21]]), WAV_FORMAT_IEEE_FLOAT);
        assert_eq!(u16::from_le_bytes([raw[34], raw[35]]), 32);

        // 3. Reopen via `load_wav_f32`: bit-exact match.
        let reopened = load_wav_f32(&path).expect("reopen float wav");
        assert_eq!(reopened.sample_rate, rate);
        assert_eq!(reopened.channels, 1);
        assert_eq!(reopened.samples, source, "samples must roundtrip unchanged");
        assert!(
            (reopened.peak_dbfs().expect("dbfs") - 6.0).abs() < 0.05,
            "reopened peak should remain ~+6 dBFS"
        );

        // 4. Reopen via `SoundAsset::from_file_static` (the engine's standard audio loader).
        let asset = SoundAsset::from_file_static(&path).expect("SoundAsset reopen");
        let (frames, asset_rate) = asset.static_frames().expect("static frames");
        assert_eq!(asset_rate, rate);
        assert_eq!(frames.len(), source.len());
        for (i, (frame, &want)) in frames.iter().zip(&source).enumerate() {
            assert_eq!(
                frame.left.to_bits(),
                want.to_bits(),
                "SoundAsset sample {i} changed: got {}, want {want}",
                frame.left
            );
            assert_eq!(frame.right.to_bits(), want.to_bits());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn stereo_sound_asset_saves_and_reopens_with_headroom_intact() {
        let dir = regia_test_utils::unique_temp_dir("float_wav_stereo_asset");
        let path = dir.join("stereo_hot.wav");
        let samples = vec![2.0_f32, -2.5, 1.75, -1.25, 0.5, 3.0];
        save_wav_f32_atomic(&path, &samples, 2, 44_100).expect("save stereo");
        let asset = SoundAsset::from_file_static(&path).expect("load");
        let path2 = dir.join("stereo_hot_resaved.wav");
        asset.save_wav_f32(&path2).expect("resave");
        let reopened = load_wav_f32(&path2).expect("reload");
        assert_eq!(reopened.sample_rate, 44_100);
        assert_eq!(reopened.channels, 2);
        assert_eq!(reopened.samples, samples);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decode_rejects_truncated_and_non_float_wav() {
        let valid = encode_wav_f32(&[0.5, 2.0, -2.0, 0.25], 1, 48_000).expect("encode");
        // Truncated data chunk must be refused.
        let truncated = &valid[..valid.len() - 3];
        assert!(decode_wav_f32(truncated, "trunc.wav").is_err());

        // Non-finite samples are refused by the encoder and sanitized by the recorder.
        assert!(encode_wav_f32(&[1.0, f32::NAN], 1, 48_000).is_err());
        let mut rec = FloatTakeRecorder::new(1, 48_000).expect("rec");
        rec.push_interleaved(&[2.0, f32::NAN, f32::INFINITY, -2.0])
            .expect("push");
        assert_eq!(rec.samples(), &[2.0, 0.0, 0.0, -2.0]);
    }
}
