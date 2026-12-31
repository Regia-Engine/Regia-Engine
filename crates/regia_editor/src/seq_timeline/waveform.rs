// SPDX-License-Identifier: MPL-2.0
//! Waveforms in the timeline's audio sections (ADR-13620, ADR-16853).
//!
//! A sound is decoded once from its source PCM at its native sample rate (never from resampled
//! playback), mixed down to mono, and reduced to `(min, max, rms)` tuples per block of [`BLOCK`]
//! frames, with coarser pyramid levels that each merge two child blocks. A column of the timeline
//! covers a span of sound time and reads the coarsest level whose block fits in that span, so
//! drawing scales with zoom without decoding again.
//!
//! When a project root or explicit cache directory is present, reduced base-level peaks are stored
//! atomically under `<project>/.regia/derived/waveforms/<hash>.wpeak` using temp-file + rename so
//! a cache file is never left truncated. Any truncated, corrupt or stale cache file is detected on
//! read, discarded and rebuilt from the source.
//!
//! A decode failure (missing file, corrupt audio, worker disconnect or decode timeout) settles
//! into [`WaveState::Failed`] within a bounded time instead of spinning or re-queuing on later
//! frames.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant, UNIX_EPOCH};

use regia_ecs::prelude::*;
use regia_framework::sequencer::{AudioSection, Channel, Track};

use super::TimeView;
use crate::thumb_cache::fnv1a64;

/// Frames per block of the finest level.
pub const BLOCK: usize = 64;
/// The most sounds the in-memory cache keeps; past it the cache starts over.
pub const MAX_SOUNDS: usize = 64;
/// Default wall-clock cap before a stalled waveform decode settles as failed.
pub const DEFAULT_DECODE_TIMEOUT: Duration = Duration::from_secs(10);

const WAVE_CACHE_MAGIC: &[u8; 4] = b"RGWP";
const WAVE_CACHE_VERSION: u32 = 1;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// Header layout: magic(4) + version(4) + fingerprint(8) + sample_rate(4) + frames(8) +
/// base_blocks(4) + checksum(8) = 40 bytes.
const WAVE_CACHE_HEADER_LEN: usize = 40;
/// Payload per base block: min(4) + max(4) + rms(4) = 12 bytes.
const WAVE_CACHE_BLOCK_BYTES: usize = 12;

/// A sound's source-level min/max and RMS pyramid.
#[derive(Clone, Debug, PartialEq)]
pub struct WavePeaks {
    /// Native source sample rate, Hz.
    pub sample_rate: u32,
    /// Frames of the source mono mixdown.
    pub frames: usize,
    /// `levels[k][i]` is the `(min, max)` of frames `i * (BLOCK << k)` up to the next block.
    levels: Vec<Vec<(f32, f32)>>,
    /// `rms_levels[k][i]` is the RMS amplitude of the same block as `levels[k][i]`.
    rms_levels: Vec<Vec<f32>>,
}

impl WavePeaks {
    /// Builds a peak and RMS pyramid from a mono source signal without clamping finite headroom.
    #[must_use]
    pub fn from_mono(samples: &[f32], sample_rate: u32) -> Self {
        let mut base_minmax = Vec::with_capacity(samples.len().div_ceil(BLOCK));
        let mut base_rms = Vec::with_capacity(samples.len().div_ceil(BLOCK));
        for block in samples.chunks(BLOCK) {
            let mut lo = f32::MAX;
            let mut hi = f32::MIN;
            let mut sum_sq = 0.0_f64;
            for &raw in block {
                let s = if raw.is_finite() { raw } else { 0.0 };
                lo = lo.min(s);
                hi = hi.max(s);
                sum_sq += f64::from(s) * f64::from(s);
            }
            base_minmax.push((lo, hi));
            base_rms.push((sum_sq / block.len().max(1) as f64).sqrt() as f32);
        }
        Self::from_base_level(base_minmax, base_rms, samples.len(), sample_rate)
    }

    fn from_base_level(
        base_minmax: Vec<(f32, f32)>,
        base_rms: Vec<f32>,
        frames: usize,
        sample_rate: u32,
    ) -> Self {
        let mut levels = vec![base_minmax];
        let mut rms_levels = vec![base_rms];
        let mut counts: Vec<usize> = if frames == 0 {
            Vec::new()
        } else {
            let full = frames / BLOCK;
            let rem = frames % BLOCK;
            let mut c = vec![BLOCK; full];
            if rem > 0 {
                c.push(rem);
            }
            c
        };
        while let (Some(last_mm), Some(last_rms)) = (levels.last(), rms_levels.last())
            && last_mm.len() > 1
        {
            let mut next_mm = Vec::with_capacity(last_mm.len().div_ceil(2));
            let mut next_rms = Vec::with_capacity(last_rms.len().div_ceil(2));
            let mut next_counts = Vec::with_capacity(counts.len().div_ceil(2));
            let mut i = 0;
            while i < last_mm.len() {
                if i + 1 < last_mm.len() {
                    let (a_lo, a_hi) = last_mm[i];
                    let (b_lo, b_hi) = last_mm[i + 1];
                    next_mm.push((a_lo.min(b_lo), a_hi.max(b_hi)));
                    let na = counts.get(i).copied().unwrap_or(BLOCK) as f64;
                    let nb = counts.get(i + 1).copied().unwrap_or(BLOCK) as f64;
                    let ra = f64::from(last_rms[i]);
                    let rb = f64::from(last_rms[i + 1]);
                    let merged_rms = ((ra * ra * na + rb * rb * nb) / (na + nb).max(1.0)).sqrt() as f32;
                    next_rms.push(merged_rms);
                    next_counts.push((na + nb) as usize);
                } else {
                    next_mm.push(last_mm[i]);
                    next_rms.push(last_rms[i]);
                    next_counts.push(counts.get(i).copied().unwrap_or(BLOCK));
                }
                i += 2;
            }
            levels.push(next_mm);
            rms_levels.push(next_rms);
            counts = next_counts;
        }
        Self {
            sample_rate: sample_rate.max(1),
            frames,
            levels,
            rms_levels,
        }
    }

    /// Builds a pyramid from interleaved source samples with `channels` channels (mixed to mono).
    #[must_use]
    pub fn from_interleaved(samples: &[f32], channels: usize, sample_rate: u32) -> Self {
        let channels = channels.max(1);
        let mono: Vec<f32> = samples
            .chunks_exact(channels)
            .map(|frame| {
                frame
                    .iter()
                    .map(|&s| if s.is_finite() { s } else { 0.0 })
                    .sum::<f32>()
                    / channels as f32
            })
            .collect();
        Self::from_mono(&mono, sample_rate)
    }

    /// Decodes a [`regia_audio::SoundAsset`] to its native source PCM (never resampled playback)
    /// and computes its peak and RMS pyramid.
    ///
    /// # Errors
    /// Returns a human-readable error if the sound cannot be decoded into memory.
    pub fn from_source_asset(asset: &regia_audio::SoundAsset) -> Result<Self, String> {
        let decoded = asset.decode_to_memory().map_err(|e| e.to_string())?;
        let (frames, source_rate) = decoded
            .decoded_stereo_frames()
            .ok_or_else(|| "decoded sound has no PCM frames".to_string())?;
        let mono: Vec<f32> = frames
            .iter()
            .map(|&[left, right]| {
                let l = if left.is_finite() { left } else { 0.0 };
                let r = if right.is_finite() { right } else { 0.0 };
                (l + r) * 0.5
            })
            .collect();
        Ok(Self::from_mono(&mono, source_rate))
    }

    /// Decodes an audio file from disk at its native source rate and computes its peak and RMS
    /// pyramid.
    ///
    /// # Errors
    /// Returns a human-readable error if the file cannot be read or decoded.
    pub fn from_source_file(path: &Path) -> Result<Self, String> {
        let asset = regia_audio::SoundAsset::from_file_static(path).map_err(|e| e.to_string())?;
        Self::from_source_asset(&asset)
    }

    /// Length, seconds.
    #[must_use]
    pub fn duration(&self) -> f64 {
        self.frames as f64 / f64::from(self.sample_rate)
    }

    /// The levels of the pyramid.
    #[must_use]
    pub fn level_count(&self) -> usize {
        self.levels.len()
    }

    /// Selects the pyramid level and block range covering `[from, to)` seconds.
    fn span_blocks(&self, from: f64, to: f64) -> Option<(usize, usize, usize)> {
        let rate = f64::from(self.sample_rate);
        let (from, to) = (from.max(0.0) * rate, to.min(self.duration()) * rate);
        if self.frames == 0 || from.is_nan() || to.is_nan() || to <= from {
            return None;
        }
        let span = (to - from) / BLOCK as f64;
        let level = if span < 2.0 {
            0
        } else {
            (span.log2().floor() as usize).min(self.levels.len() - 1)
        };
        let blocks = &self.levels[level];
        if blocks.is_empty() {
            return None;
        }
        let block = (BLOCK << level) as f64;
        let first = ((from / block).floor() as usize).min(blocks.len() - 1);
        let last = ((to / block).ceil() as usize).clamp(first + 1, blocks.len());
        Some((level, first, last))
    }

    /// The minimum and maximum of the sound between `from` and `to` seconds, `None` outside the
    /// sound. Reads the coarsest level whose block fits in the span.
    #[must_use]
    pub fn range(&self, from: f64, to: f64) -> Option<(f32, f32)> {
        let (level, first, last) = self.span_blocks(from, to)?;
        Some(
            self.levels[level][first..last]
                .iter()
                .fold((f32::MAX, f32::MIN), |(lo, hi), (a, b)| (lo.min(*a), hi.max(*b))),
        )
    }

    /// The RMS amplitude of the sound between `from` and `to` seconds, `None` outside the sound.
    #[must_use]
    pub fn rms_range(&self, from: f64, to: f64) -> Option<f32> {
        let (level, first, last) = self.span_blocks(from, to)?;
        let slice = &self.rms_levels[level][first..last];
        let sum_sq: f64 = slice.iter().map(|&r| f64::from(r) * f64::from(r)).sum();
        Some((sum_sq / slice.len().max(1) as f64).sqrt() as f32)
    }

    /// Serializes the base-level peaks and RMS with header metadata and an FNV-1a checksum so any
    /// truncated or corrupt cache file is detected on read.
    #[must_use]
    pub fn encode_cache(&self, fingerprint: u64) -> Vec<u8> {
        let base_mm = self.levels.first().map(Vec::as_slice).unwrap_or(&[]);
        let base_rms = self.rms_levels.first().map(Vec::as_slice).unwrap_or(&[]);
        let base_blocks = base_mm.len().min(base_rms.len());
        let mut payload = Vec::with_capacity(base_blocks * WAVE_CACHE_BLOCK_BYTES);
        for i in 0..base_blocks {
            let (lo, hi) = base_mm[i];
            let rms = base_rms[i];
            payload.extend_from_slice(&lo.to_le_bytes());
            payload.extend_from_slice(&hi.to_le_bytes());
            payload.extend_from_slice(&rms.to_le_bytes());
        }
        let mut header_prefix = Vec::with_capacity(WAVE_CACHE_HEADER_LEN - 8);
        header_prefix.extend_from_slice(WAVE_CACHE_MAGIC);
        header_prefix.extend_from_slice(&WAVE_CACHE_VERSION.to_le_bytes());
        header_prefix.extend_from_slice(&fingerprint.to_le_bytes());
        header_prefix.extend_from_slice(&self.sample_rate.to_le_bytes());
        header_prefix.extend_from_slice(&(self.frames as u64).to_le_bytes());
        header_prefix.extend_from_slice(&(base_blocks as u32).to_le_bytes());

        let mut checksum_input = Vec::with_capacity(header_prefix.len() + payload.len());
        checksum_input.extend_from_slice(&header_prefix);
        checksum_input.extend_from_slice(&payload);
        let checksum = fnv1a64(&checksum_input, FNV_OFFSET);

        let mut out = Vec::with_capacity(WAVE_CACHE_HEADER_LEN + payload.len());
        out.extend_from_slice(&header_prefix);
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    /// Decodes a serialized cache file, verifying magic, version, fingerprint, exact byte length,
    /// FNV-1a checksum and sample invariants.
    ///
    /// # Errors
    /// Returns a diagnostic string when the cache is truncated, corrupt or stale.
    pub fn decode_cache(bytes: &[u8], expected_fingerprint: u64) -> Result<Self, String> {
        if bytes.len() < WAVE_CACHE_HEADER_LEN {
            return Err("waveform cache truncated before header end".into());
        }
        if &bytes[0..4] != WAVE_CACHE_MAGIC {
            return Err("waveform cache bad magic".into());
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != WAVE_CACHE_VERSION {
            return Err(format!("waveform cache unsupported version {version}"));
        }
        let fingerprint = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        if fingerprint != expected_fingerprint {
            return Err("waveform cache fingerprint mismatch".into());
        }
        let sample_rate = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        if sample_rate == 0 || sample_rate > regia_audio::MAX_SOUND_SAMPLE_RATE {
            return Err(format!("waveform cache invalid sample rate {sample_rate}"));
        }
        let frames_u64 = u64::from_le_bytes([
            bytes[20], bytes[21], bytes[22], bytes[23], bytes[24], bytes[25], bytes[26], bytes[27],
        ]);
        let frames =
            usize::try_from(frames_u64).map_err(|_| "waveform cache frame count overflow".to_string())?;
        let base_blocks = u32::from_le_bytes([bytes[28], bytes[29], bytes[30], bytes[31]]) as usize;
        let expected_blocks = frames.div_ceil(BLOCK);
        if base_blocks != expected_blocks {
            return Err(format!(
                "waveform cache block count {base_blocks} does not match {expected_blocks}"
            ));
        }
        let expected_len = base_blocks
            .checked_mul(WAVE_CACHE_BLOCK_BYTES)
            .and_then(|n| n.checked_add(WAVE_CACHE_HEADER_LEN))
            .ok_or_else(|| "waveform cache size overflow".to_string())?;
        if bytes.len() != expected_len {
            return Err(format!(
                "waveform cache truncated or oversized: got {} bytes, expected {expected_len}",
                bytes.len()
            ));
        }
        let stored_checksum = u64::from_le_bytes([
            bytes[32], bytes[33], bytes[34], bytes[35], bytes[36], bytes[37], bytes[38], bytes[39],
        ]);
        let payload = &bytes[WAVE_CACHE_HEADER_LEN..];
        let mut checksum_input = Vec::with_capacity((WAVE_CACHE_HEADER_LEN - 8) + payload.len());
        checksum_input.extend_from_slice(&bytes[0..32]);
        checksum_input.extend_from_slice(payload);
        if fnv1a64(&checksum_input, FNV_OFFSET) != stored_checksum {
            return Err("waveform cache checksum mismatch".into());
        }

        let mut base_mm = Vec::with_capacity(base_blocks);
        let mut base_rms = Vec::with_capacity(base_blocks);
        let (entries, _) = payload.as_chunks::<WAVE_CACHE_BLOCK_BYTES>();
        for entry in entries {
            let lo = f32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
            let hi = f32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
            let rms = f32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
            if !(lo.is_finite() && hi.is_finite() && rms.is_finite() && lo <= hi && rms >= 0.0) {
                return Err("waveform cache contains invalid peak or RMS entry".into());
            }
            base_mm.push((lo, hi));
            base_rms.push(rms);
        }
        Ok(Self::from_base_level(base_mm, base_rms, frames, sample_rate))
    }
}

/// One drawn column of a section's waveform: its screen x and the sound's minimum and maximum
/// there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Column {
    /// Left edge, screen points.
    pub x: f32,
    /// Minimum sample.
    pub min: f32,
    /// Maximum sample.
    pub max: f32,
}

/// One drawn column of a section's waveform with both peak bounds and RMS amplitude.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColumnLevel {
    /// Left edge, screen points.
    pub x: f32,
    /// Minimum sample.
    pub min: f32,
    /// Maximum sample.
    pub max: f32,
    /// Root-mean-square amplitude over the column's span.
    pub rms: f32,
}

/// The columns of `section`'s waveform between screen x `clip.0` and `clip.1`, one per
/// `step` points, with both peak `(min, max)` and `rms` levels.
#[must_use]
pub fn section_levels(
    peaks: &WavePeaks,
    section: &AudioSection,
    view: &TimeView,
    left: f32,
    clip: (f32, f32),
    step: f32,
) -> Vec<ColumnLevel> {
    let step = step.max(0.25);
    let x0 = view.x(left, section.start).max(clip.0).max(left);
    let x1 = view.x(left, section.end).min(clip.1);
    if x0.is_nan() || x1.is_nan() || x1 <= x0 {
        return Vec::new();
    }
    let scale = if section.time_scale.is_finite() && section.time_scale > 0.0 {
        f64::from(section.time_scale)
    } else {
        1.0
    };
    let sound_time = |x: f32| {
        let t = f64::from(view.time(left, x));
        f64::from(section.offset) + (t - f64::from(section.start)) * scale
    };
    let count = ((x1 - x0) / step).ceil() as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let x = x0 + i as f32 * step;
        let next = (x + step).min(x1);
        let (t0, t1) = (sound_time(x), sound_time(next));
        if let Some((min, max)) = peaks.range(t0, t1) {
            let rms = peaks.rms_range(t0, t1).unwrap_or(0.0);
            out.push(ColumnLevel { x, min, max, rms });
        }
    }
    out
}

/// The columns of `section`'s waveform between screen x `clip.0` and `clip.1`, one per
/// `step` points: sequence time maps to sound time through the section's offset and time
/// scale. Columns past the end of the sound are left out.
#[must_use]
pub fn section_columns(
    peaks: &WavePeaks,
    section: &AudioSection,
    view: &TimeView,
    left: f32,
    clip: (f32, f32),
    step: f32,
) -> Vec<Column> {
    section_levels(peaks, section, view, left, clip, step)
        .into_iter()
        .map(|c| Column {
            x: c.x,
            min: c.min,
            max: c.max,
        })
        .collect()
}

/// Lifecycle state of one sound in [`WaveCache`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaveState {
    /// Queued or actively decoding on a worker thread.
    Pending,
    /// Decoded and cached.
    Ready,
    /// Settled failure with diagnostic message; will not be retried until [`WaveCache::forget`].
    Failed(String),
}

#[derive(Clone, Debug)]
enum WaveEntry {
    Ready(Arc<WavePeaks>),
    Failed(String),
}

struct WorkerOutcome {
    peaks: WavePeaks,
    cache_hit: bool,
    cache_discard: bool,
}

/// A decode running on a worker thread.
#[derive(Debug)]
struct Pending {
    sound: String,
    /// In a mutex only so the cache is `Sync` (a resource); the cache reads it through `&mut`.
    reply: Mutex<mpsc::Receiver<Result<WorkerOutcome, String>>>,
    started: Instant,
    polls: u32,
    /// Held only by test-installed stalled workers so the channel stays open without replying.
    #[cfg(test)]
    _hold_sender: Option<Mutex<mpsc::Sender<Result<WorkerOutcome, String>>>>,
}

impl Pending {
    fn reply(&mut self) -> &mut mpsc::Receiver<Result<WorkerOutcome, String>> {
        self.reply.get_mut().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The decoded waveforms, by sound name (panel state, never saved in sequence files).
#[derive(Debug)]
pub struct WaveCache {
    sounds: BTreeMap<String, WaveEntry>,
    queued: Vec<String>,
    pending: Option<Pending>,
    /// Sounds settled (decoded or failed) so far.
    pub decodes: u64,
    /// Disk cache hits served without re-decoding the audio file.
    cache_hits: u64,
    /// Truncated, corrupt or stale disk cache files discarded and rebuilt.
    cache_discards: u64,
    /// Optional explicit cache directory override (otherwise `<project>/.regia/derived/waveforms`).
    cache_dir: Option<PathBuf>,
    /// Wall-clock timeout before an unresponsive worker settles as failed.
    decode_timeout: Duration,
    /// Optional deterministic poll cap for settling stalled workers (tests).
    max_pending_polls: Option<u32>,
}

impl Default for WaveCache {
    fn default() -> Self {
        Self {
            sounds: BTreeMap::new(),
            queued: Vec::new(),
            pending: None,
            decodes: 0,
            cache_hits: 0,
            cache_discards: 0,
            cache_dir: None,
            decode_timeout: DEFAULT_DECODE_TIMEOUT,
            max_pending_polls: None,
        }
    }
}

impl WaveCache {
    /// Overrides the on-disk waveform cache directory (otherwise `<project>/.regia/derived/waveforms`).
    pub fn set_cache_dir(&mut self, dir: impl Into<PathBuf>) {
        self.cache_dir = Some(dir.into());
    }

    /// Sets the wall-clock timeout before a stalled decode settles into [`WaveState::Failed`].
    pub fn set_decode_timeout(&mut self, timeout: Duration) {
        self.decode_timeout = timeout;
    }

    /// Sets a deterministic maximum number of `decode_next` polls before a stalled pending decode
    /// settles into [`WaveState::Failed`].
    pub fn set_max_pending_polls(&mut self, max_polls: Option<u32>) {
        self.max_pending_polls = max_polls;
    }

    /// Number of waveform loads served from a valid disk cache file.
    #[must_use]
    pub fn cache_hits(&self) -> u64 {
        self.cache_hits
    }

    /// Number of truncated, corrupt or stale disk cache files discarded and rebuilt.
    #[must_use]
    pub fn cache_discards(&self) -> u64 {
        self.cache_discards
    }

    /// Resolves the on-disk `.wpeak` cache file path for `sound`, when a cache directory exists.
    #[must_use]
    pub fn cache_path_for(&self, world: &World, sound: &str) -> Option<PathBuf> {
        let dir = self.resolve_cache_dir(world)?;
        Some(cache_file_path(&dir, sound))
    }

    fn resolve_cache_dir(&self, world: &World) -> Option<PathBuf> {
        if let Some(dir) = &self.cache_dir {
            return Some(dir.clone());
        }
        crate::seq_curve_panel::project_root(world)
            .map(|root| root.join(".regia").join("derived").join("waveforms"))
    }

    /// The waveform of `sound` when it is decoded; queues it for decoding when it is not
    /// known yet. Returns `None` while pending or once settled as failed (never re-queues a
    /// settled failure).
    pub fn get_or_queue(&mut self, sound: &str) -> Option<Arc<WavePeaks>> {
        match self.sounds.get(sound) {
            Some(WaveEntry::Ready(peaks)) => Some(Arc::clone(peaks)),
            Some(WaveEntry::Failed(_)) => None,
            None => {
                let running = self.pending.as_ref().is_some_and(|p| p.sound == sound);
                if !running && !self.queued.iter().any(|q| q == sound) {
                    self.queued.push(sound.to_string());
                }
                None
            }
        }
    }

    /// `true` when `sound` has settled (decoded or failed).
    #[must_use]
    pub fn contains(&self, sound: &str) -> bool {
        self.sounds.contains_key(sound)
    }

    /// Current lifecycle state of `sound`, or `None` if never requested.
    #[must_use]
    pub fn state(&self, sound: &str) -> Option<WaveState> {
        if let Some(entry) = self.sounds.get(sound) {
            return Some(match entry {
                WaveEntry::Ready(_) => WaveState::Ready,
                WaveEntry::Failed(err) => WaveState::Failed(err.clone()),
            });
        }
        let pending =
            self.pending.as_ref().is_some_and(|p| p.sound == sound) || self.queued.iter().any(|q| q == sound);
        pending.then_some(WaveState::Pending)
    }

    /// Settled failure message for `sound`, if its decode failed.
    #[must_use]
    pub fn error(&self, sound: &str) -> Option<&str> {
        match self.sounds.get(sound) {
            Some(WaveEntry::Failed(err)) => Some(err.as_str()),
            _ => None,
        }
    }

    /// Drops `sound` from the in-memory cache and any settled error state so a subsequent draw or
    /// load decodes it again.
    pub fn forget(&mut self, sound: &str) {
        self.sounds.remove(sound);
        self.queued.retain(|q| q != sound);
        if self.pending.as_ref().is_some_and(|p| p.sound == sound) {
            self.pending = None;
        }
    }

    /// Sounds waiting to be decoded, the one on the worker included.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.queued.len() + usize::from(self.pending.is_some())
    }

    /// Advances decoding by one step without blocking: takes the worker's result when ready,
    /// settles a timed-out worker into [`WaveState::Failed`], else starts the oldest queued sound
    /// on a worker thread. Returns `true` while work is in flight or one more frame is needed to
    /// paint a newly settled result.
    pub fn decode_next(&mut self, world: &World) -> bool {
        if let Some(pending) = &mut self.pending {
            let received = pending.reply().try_recv();
            return match received {
                Ok(result) => {
                    self.finish(result);
                    true
                }
                Err(mpsc::TryRecvError::Empty) => {
                    pending.polls = pending.polls.saturating_add(1);
                    let polls_exceeded = self.max_pending_polls.is_some_and(|limit| pending.polls >= limit);
                    let time_exceeded = pending.started.elapsed() >= self.decode_timeout;
                    if polls_exceeded || time_exceeded {
                        self.finish(Err("waveform decode timed out".into()));
                    }
                    true
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.finish(Err("waveform worker disconnected".into()));
                    true
                }
            };
        }
        if self.queued.is_empty() {
            return false;
        }
        let sound = self.queued.remove(0);
        let Some(source) = find(world, &sound) else {
            self.store_entry(&sound, WaveEntry::Failed(format!("sound `{sound}` not found")));
            return !self.queued.is_empty();
        };
        let cache_dir = self.resolve_cache_dir(world);
        let (send, reply) = mpsc::channel();
        let name = sound.clone();
        let spawned = std::thread::Builder::new()
            .name("seq-waveform".into())
            .spawn(move || {
                let _ = send.send(source.resolve_peaks(&name, cache_dir.as_deref()));
            });
        match spawned {
            Ok(_) => {
                self.pending = Some(Pending {
                    sound,
                    reply: Mutex::new(reply),
                    started: Instant::now(),
                    polls: 0,
                    #[cfg(test)]
                    _hold_sender: None,
                });
            }
            Err(error) => {
                tracing::debug!(target: "regia_editor", "sequence waveform: no worker thread: {error}");
                self.store_entry(&sound, WaveEntry::Failed(format!("no worker thread: {error}")));
            }
        }
        true
    }

    /// Blocks until the decode on the worker (if any) is done and stores its result; `true`
    /// when one finished. Hosts and tests use it where the frame loop does not run.
    pub fn wait_pending(&mut self) -> bool {
        let Some(pending) = &mut self.pending else {
            return false;
        };
        let result = match pending.reply().recv() {
            Ok(outcome) => outcome,
            Err(_) => Err("waveform worker disconnected".into()),
        };
        self.finish(result);
        true
    }

    fn finish(&mut self, result: Result<WorkerOutcome, String>) {
        if let Some(pending) = self.pending.take() {
            match result {
                Ok(outcome) => {
                    if outcome.cache_hit {
                        self.cache_hits += 1;
                    }
                    if outcome.cache_discard {
                        self.cache_discards += 1;
                    }
                    self.store_entry(&pending.sound, WaveEntry::Ready(Arc::new(outcome.peaks)));
                }
                Err(error) => {
                    tracing::debug!(target: "regia_editor", "sequence waveform: sound {}: {error}", pending.sound);
                    self.store_entry(&pending.sound, WaveEntry::Failed(error));
                }
            }
        }
    }

    fn store_entry(&mut self, sound: &str, entry: WaveEntry) {
        if self.sounds.len() >= MAX_SOUNDS {
            self.sounds.clear();
        }
        self.decodes += 1;
        self.queued.retain(|q| q != sound);
        self.sounds.insert(sound.to_string(), entry);
    }

    /// Decodes `sound` now, on the calling thread, unless it is cached; returns its waveform or
    /// `None` when settled as failed.
    pub fn load(&mut self, world: &World, sound: &str) -> Option<Arc<WavePeaks>> {
        if let Some(entry) = self.sounds.get(sound) {
            return match entry {
                WaveEntry::Ready(peaks) => Some(Arc::clone(peaks)),
                WaveEntry::Failed(_) => None,
            };
        }
        let _span = tracing::info_span!(target: "regia_editor", "seq_waveform_decode").entered();
        let cache_dir = self.resolve_cache_dir(world);
        let entry = match find(world, sound) {
            None => WaveEntry::Failed(format!("sound `{sound}` not found")),
            Some(source) => match source.resolve_peaks(sound, cache_dir.as_deref()) {
                Ok(outcome) => {
                    if outcome.cache_hit {
                        self.cache_hits += 1;
                    }
                    if outcome.cache_discard {
                        self.cache_discards += 1;
                    }
                    WaveEntry::Ready(Arc::new(outcome.peaks))
                }
                Err(err) => {
                    tracing::debug!(target: "regia_editor", "sequence waveform: sound {sound}: {err}");
                    WaveEntry::Failed(err)
                }
            },
        };
        self.store_entry(sound, entry);
        match self.sounds.get(sound) {
            Some(WaveEntry::Ready(peaks)) => Some(Arc::clone(peaks)),
            _ => None,
        }
    }

    /// Puts decoded peaks in the cache under `sound` (hosts that decode elsewhere, and tests).
    pub fn insert(&mut self, sound: &str, peaks: WavePeaks) {
        if self.sounds.len() >= MAX_SOUNDS {
            self.sounds.clear();
        }
        self.queued.retain(|q| q != sound);
        self.sounds
            .insert(sound.to_string(), WaveEntry::Ready(Arc::new(peaks)));
    }

    /// Installs a worker reply that is already waiting, so a test can run the frame that stores
    /// it without starting a thread. The next [`WaveCache::decode_next`] takes this reply.
    #[cfg(test)]
    pub fn plant_ready_reply(&mut self, sound: &str, peaks: Option<WavePeaks>) {
        let (send, reply) = mpsc::channel();
        let result = peaks
            .map(|peaks| WorkerOutcome {
                peaks,
                cache_hit: false,
                cache_discard: false,
            })
            .ok_or_else(|| "planted decode failure".to_string());
        let _ = send.send(result);
        self.pending = Some(Pending {
            sound: sound.to_string(),
            reply: Mutex::new(reply),
            started: Instant::now(),
            polls: 0,
            _hold_sender: None,
        });
    }

    /// Installs a pending worker whose sender stays open without replying, so a test can verify
    /// bounded timeout settling deterministically without sleeping.
    #[cfg(test)]
    pub fn plant_stalled_pending(&mut self, sound: &str) {
        let (send, reply) = mpsc::channel();
        self.pending = Some(Pending {
            sound: sound.to_string(),
            reply: Mutex::new(reply),
            started: Instant::now(),
            polls: 0,
            _hold_sender: Some(Mutex::new(send)),
        });
    }
}

fn cache_file_path(cache_dir: &Path, sound: &str) -> PathBuf {
    let key = fnv1a64(sound.as_bytes(), FNV_OFFSET);
    cache_dir.join(format!("{key:016x}.wpeak"))
}

/// Where a sound's samples come from: a loaded asset or a project file still to be read.
enum SoundSource {
    Asset(regia_audio::SoundAsset),
    File(PathBuf),
}

/// Finds `name` in the edit world's `SoundAssets`, else as a project file. Cheap: no file read.
fn find(world: &World, name: &str) -> Option<SoundSource> {
    if let Some(asset) = world
        .get_resource::<regia_audio::SoundAssets>()
        .and_then(|s| s.by_name(name))
    {
        return Some(SoundSource::Asset(asset.clone()));
    }
    let file = crate::seq_curve_panel::project_root(world)?.join(name);
    file.is_file().then_some(SoundSource::File(file))
}

impl SoundSource {
    fn fingerprint(&self, name: &str) -> u64 {
        let mut buf = Vec::new();
        buf.extend_from_slice(name.as_bytes());
        buf.push(0);
        match self {
            SoundSource::File(path) => {
                buf.push(1);
                if let Ok(meta) = std::fs::metadata(path) {
                    buf.extend_from_slice(&meta.len().to_le_bytes());
                    if let Ok(mtime) = meta.modified()
                        && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
                    {
                        buf.extend_from_slice(&dur.as_nanos().to_le_bytes());
                    }
                }
            }
            SoundSource::Asset(asset) => {
                buf.push(2);
                buf.extend_from_slice(&asset.sample_rate().to_le_bytes());
                buf.extend_from_slice(&asset.duration_secs().to_bits().to_le_bytes());
                if let Some((frames, rate)) = asset.decoded_stereo_frames() {
                    buf.extend_from_slice(&rate.to_le_bytes());
                    buf.extend_from_slice(&(frames.len() as u64).to_le_bytes());
                    // Sample up to 16 evenly spaced frames so distinct clips at the same length
                    // produce distinct cache fingerprints.
                    let step = (frames.len() / 16).max(1);
                    for &[left, right] in frames.iter().step_by(step).take(16) {
                        buf.extend_from_slice(&left.to_bits().to_le_bytes());
                        buf.extend_from_slice(&right.to_bits().to_le_bytes());
                    }
                }
            }
        }
        fnv1a64(&buf, FNV_OFFSET)
    }

    fn decode_source(&self) -> Result<WavePeaks, String> {
        match self {
            SoundSource::Asset(asset) => WavePeaks::from_source_asset(asset),
            SoundSource::File(path) => WavePeaks::from_source_file(path),
        }
    }

    /// Reads from the atomic disk cache when valid, discards and rebuilds when truncated/corrupt,
    /// and writes the rebuilt cache atomically.
    fn resolve_peaks(self, name: &str, cache_dir: Option<&Path>) -> Result<WorkerOutcome, String> {
        let fingerprint = self.fingerprint(name);
        let mut cache_discard = false;
        let cache_path = cache_dir.map(|dir| cache_file_path(dir, name));

        if let Some(path) = &cache_path
            && path.exists()
        {
            match std::fs::read(path)
                .map_err(|e| e.to_string())
                .and_then(|bytes| WavePeaks::decode_cache(&bytes, fingerprint))
            {
                Ok(peaks) => {
                    return Ok(WorkerOutcome {
                        peaks,
                        cache_hit: true,
                        cache_discard: false,
                    });
                }
                Err(reason) => {
                    tracing::debug!(
                        target: "regia_editor",
                        "sequence waveform: discarding invalid cache {}: {reason}",
                        path.display()
                    );
                    let _ = std::fs::remove_file(path);
                    cache_discard = true;
                }
            }
        }

        let peaks = self.decode_source()?;
        if let Some(path) = &cache_path {
            let encoded = peaks.encode_cache(fingerprint);
            if let Err(err) = crate::atomic_write::write_atomic(path, &encoded) {
                tracing::debug!(
                    target: "regia_editor",
                    "sequence waveform: failed writing cache {}: {err}",
                    path.display()
                );
            }
        }
        Ok(WorkerOutcome {
            peaks,
            cache_hit: false,
            cache_discard,
        })
    }
}

/// The audio sections of `track` (none for other kinds).
#[must_use]
pub fn audio_sections(track: &Track) -> &[AudioSection] {
    match &track.keys {
        Channel::Audio(sections) => sections,
        _ => &[],
    }
}

/// Draws the waveforms of `track`'s audio sections in `rect` (one dope-sheet row): one mesh
/// per section, a column per point (peak envelope plus RMS fill). Sounds not decoded yet are
/// queued in `cache`; settled decode failures draw an error indicator bar.
pub fn draw_track(
    painter: &egui::Painter,
    rect: egui::Rect,
    left: f32,
    view: &TimeView,
    track: &Track,
    cache: &mut WaveCache,
    color: egui::Color32,
) {
    let sections = audio_sections(track);
    if sections.is_empty() {
        return;
    }
    let _span = tracing::info_span!(target: "regia_editor", "seq_waveform_draw").entered();
    let half = rect.height() * 0.42;
    let mid = rect.center().y;
    let rms_color = egui::Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        color.a().saturating_div(2).max(40),
    );
    let error_color = egui::Color32::from_rgba_unmultiplied(210, 72, 72, 180);
    for section in sections {
        if let Some(peaks) = cache.get_or_queue(&section.sound) {
            let columns = section_levels(&peaks, section, view, left, (rect.left(), rect.right()), 1.0);
            if columns.is_empty() {
                continue;
            }
            let mut mesh = egui::Mesh::default();
            for c in &columns {
                let hi = c.max.clamp(-1.0, 1.0);
                let lo = c.min.clamp(-1.0, 1.0);
                let top = mid - hi * half;
                let bottom = (mid - lo * half).max(top + 0.5);
                mesh.add_colored_rect(
                    egui::Rect::from_min_max(egui::pos2(c.x, top), egui::pos2(c.x + 1.0, bottom)),
                    color,
                );
                let rms = c.rms.clamp(0.0, 1.0);
                if rms > 0.0 {
                    let r_top = mid - rms * half;
                    let r_bottom = (mid + rms * half).max(r_top + 0.5);
                    mesh.add_colored_rect(
                        egui::Rect::from_min_max(egui::pos2(c.x, r_top), egui::pos2(c.x + 1.0, r_bottom)),
                        rms_color,
                    );
                }
            }
            painter.add(egui::Shape::mesh(mesh));
        } else if cache.error(&section.sound).is_some() {
            let x0 = view.x(left, section.start).max(rect.left()).max(left);
            let x1 = view.x(left, section.end).min(rect.right());
            if x0.is_finite() && x1.is_finite() && x1 > x0 {
                let bar = egui::Rect::from_min_max(egui::pos2(x0, mid - 2.0), egui::pos2(x1, mid + 2.0));
                painter.rect_filled(bar, 1.0, error_color);
            }
        }
    }
}

/// Columns `editor.seq_waveform` returns at most when `max_columns` is not given.
pub const DEFAULT_AGENT_COLUMNS: usize = 256;
/// The largest `max_columns` accepted.
pub const MAX_AGENT_COLUMNS: usize = 4096;

fn wave_error(code: &'static str, message: impl Into<String>) -> regia_agent::protocol::RpcError {
    super::rpc(regia_framework::sequencer::edit::EditError {
        code,
        message: message.into(),
    })
}

/// `editor.seq_waveform`: the waveform an audio section draws at the timeline's zoom. Decodes
/// the sound into the timeline's cache when it is not there yet (`cached` says whether it was).
pub(super) fn seq_waveform(
    world: &mut World,
    params: &serde_json::Value,
) -> Result<serde_json::Value, regia_agent::protocol::RpcError> {
    use regia_agent::protocol::RpcError;
    use serde_json::{Value, json};
    let max_columns = match params.get("max_columns") {
        None | Some(Value::Null) => DEFAULT_AGENT_COLUMNS,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=MAX_AGENT_COLUMNS).contains(n))
            .ok_or_else(|| {
                RpcError::invalid_params(format!("`max_columns` must be 1 to {MAX_AGENT_COLUMNS}"))
            })?,
    };
    let section_index = match params.get("section") {
        None | Some(Value::Null) => 0,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| RpcError::invalid_params("`section` must be a nonnegative integer"))?,
    };
    let allow_error = match params.get("allow_error") {
        None | Some(Value::Null) => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`allow_error` must be a boolean"))?,
    };
    super::with_timeline(world, params, |world, panel, timeline| {
        let Some(player) = crate::seq_curve_panel::player_of(world, panel) else {
            return Err(wave_error("seq_curve_no_player", "no sequence player exists"));
        };
        let Some(sequence) = world
            .get::<regia_framework::sequencer::SequencePlayer>(player)
            .map(|p| p.sequence())
        else {
            return Err(wave_error("seq_curve_no_player", "no sequence player exists"));
        };
        let index = match params.get("track") {
            Some(Value::String(name)) => sequence.tracks.iter().position(|t| &t.name == name),
            Some(v) if !v.is_null() => v.as_u64().and_then(|n| usize::try_from(n).ok()),
            _ => Some(panel.track),
        };
        let Some(track) = index.and_then(|i| sequence.tracks.get(i)) else {
            return Err(wave_error(
                "seq_waveform_bad_track",
                "no track with that name or index",
            ));
        };
        let sections = audio_sections(track);
        if sections.is_empty() {
            return Err(wave_error(
                "seq_waveform_not_audio",
                format!("track `{}` is not an audio track", track.name),
            ));
        }
        let Some(section) = sections.get(section_index).cloned() else {
            return Err(wave_error(
                "seq_waveform_bad_section",
                format!("track `{}` has {} sections", track.name, sections.len()),
            ));
        };
        let cached = timeline.waveforms.contains(&section.sound);
        let Some(peaks) = timeline.waveforms.load(world, &section.sound) else {
            let reason = timeline
                .waveforms
                .error(&section.sound)
                .unwrap_or("sound could not be found or decoded")
                .to_string();
            if allow_error {
                return Ok(json!({
                    "sound": section.sound,
                    "cached": cached,
                    "status": "failed",
                    "settled": true,
                    "error": reason,
                    "cache_hits": timeline.waveforms.cache_hits(),
                    "cache_discards": timeline.waveforms.cache_discards(),
                }));
            }
            return Err(wave_error(
                "seq_waveform_no_sound",
                format!(
                    "sound `{}` could not be found or decoded: {reason}",
                    section.sound
                ),
            ));
        };
        let pixels_per_second = timeline.view.pixels_per_second;
        let view = TimeView {
            start: section.start,
            pixels_per_second,
        };
        let columns = ((section.end - section.start).max(0.0) * pixels_per_second).ceil() as usize;
        let drawn = section_levels(&peaks, &section, &view, 0.0, (0.0, max_columns as f32), 1.0);
        Ok(json!({
            "sound": section.sound,
            "cached": cached,
            "status": "ready",
            "duration": peaks.duration(),
            "sample_rate": peaks.sample_rate,
            "levels": peaks.level_count(),
            "pixels_per_second": pixels_per_second,
            "columns": columns,
            "truncated": columns > max_columns,
            "cache_hits": timeline.waveforms.cache_hits(),
            "cache_discards": timeline.waveforms.cache_discards(),
            "peaks": drawn.iter().map(|c| [c.min, c.max]).collect::<Vec<_>>(),
            "rms": drawn.iter().map(|c| c.rms).collect::<Vec<_>>(),
        }))
    })
}
