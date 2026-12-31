// SPDX-License-Identifier: MPL-2.0
//! Lock-free stereo final-mix tap on kira's main track for live video capture (ADR-15934).
//!
//! When enabled, a main-track effect copies every post-bus-tree, post-limiter stereo frame into a
//! fixed-capacity single-producer single-consumer lock-free ring buffer (`65_536` stereo frames,
//! ~1.365 s at 48 kHz) along with the active mixer sample rate and total frame counter. When
//! disabled (the default), the audio-thread callback performs a single relaxed atomic load and
//! returns immediately. Zero allocations and zero locks on the audio thread; 100% safe Rust under
//! `#![deny(unsafe_code)]`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use kira::Frame;
use kira::effect::{Effect, EffectBuilder};
use kira::info::Info;

/// Stereo frames held in the live-capture audio ring (~1.365 s at 48 kHz; power of two).
pub const LIVE_CAPTURE_AUDIO_CAPACITY_FRAMES: usize = 65_536;
const LIVE_CAPTURE_AUDIO_MASK: usize = LIVE_CAPTURE_AUDIO_CAPACITY_FRAMES - 1;

/// Metadata returned when draining stereo frames from the live-capture audio tap
/// ([`crate::Audio::drain_live_capture_audio`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureAudioBatch {
    /// Mixer output sample rate in Hz.
    pub sample_rate: u32,
    /// Interleaved channel count (always 2: stereo left, right).
    pub channels: u8,
    /// Stereo frames appended to the caller's buffer in this drain.
    pub frames: u64,
    /// Cumulative captured stereo frames since the tap was enabled, before this batch.
    pub start_frame: u64,
    /// Stereo frames dropped since the previous drain because the ring buffer overflowed.
    pub dropped_frames: u64,
}

/// Shared lock-free state between the main-track audio-thread stereo capture tap and
/// [`crate::Audio`].
pub(crate) struct CaptureTapShared {
    enabled: AtomicBool,
    /// Interleaved left/right f32 bits (`2 * LIVE_CAPTURE_AUDIO_CAPACITY_FRAMES` entries).
    buf: Box<[AtomicU32]>,
    /// Producer index in stereo frames (wrapping).
    write: AtomicUsize,
    /// Consumer index in stereo frames (wrapping).
    read: AtomicUsize,
    /// Mixer sample rate observed on the audio thread.
    sample_rate: AtomicU32,
    /// Cumulative stereo frames drained since the current enable session started.
    drained_frames: AtomicU64,
    /// Stereo frames dropped because the ring filled before the consumer drained it.
    dropped_frames: AtomicU64,
}

impl Default for CaptureTapShared {
    fn default() -> Self {
        let zero = 0.0f32.to_bits();
        let buf: Vec<AtomicU32> = (0..LIVE_CAPTURE_AUDIO_CAPACITY_FRAMES * 2)
            .map(|_| AtomicU32::new(zero))
            .collect();
        Self {
            enabled: AtomicBool::new(false),
            buf: buf.into_boxed_slice(),
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            sample_rate: AtomicU32::new(0),
            drained_frames: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
        }
    }
}

impl CaptureTapShared {
    /// Enables or disables the stereo capture tap. Both transitions reset the ring read cursor
    /// and drop counters so each capture session begins at frame 0 with no stale audio.
    pub(crate) fn set_enabled(&self, on: bool) {
        if on {
            // Drain any stale indices while disabled so the audio thread starts on an empty ring.
            let w = self.write.load(Ordering::Acquire);
            self.read.store(w, Ordering::Release);
            self.drained_frames.store(0, Ordering::Relaxed);
            self.dropped_frames.store(0, Ordering::Relaxed);
            self.enabled.store(true, Ordering::Release);
        } else {
            self.enabled.store(false, Ordering::Release);
            let w = self.write.load(Ordering::Acquire);
            self.read.store(w, Ordering::Release);
            self.dropped_frames.store(0, Ordering::Relaxed);
        }
    }

    /// True while the stereo capture tap is active.
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Last observed mixer sample rate in Hz (0 before init or first block).
    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    /// Records the sample rate reported by kira's main-track init / rate-change hooks.
    fn note_sample_rate(&self, sample_rate: u32) {
        if sample_rate > 0 {
            self.sample_rate.store(sample_rate, Ordering::Relaxed);
        }
    }

    /// Audio-thread writer: appends interleaved stereo samples from `input` into the lock-free
    /// ring. Allocation-free and lock-free.
    fn push_block(&self, input: &[Frame], dt: f64) {
        if !self.enabled.load(Ordering::Relaxed) || input.is_empty() {
            return;
        }
        if dt > 0.0 {
            self.sample_rate
                .store((1.0 / dt).round() as u32, Ordering::Relaxed);
        }
        let mut w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let mut dropped = 0u64;
        for frame in input {
            if w.wrapping_sub(r) >= LIVE_CAPTURE_AUDIO_CAPACITY_FRAMES {
                dropped += 1;
                continue;
            }
            let left = if frame.left.is_finite() { frame.left } else { 0.0 };
            let right = if frame.right.is_finite() { frame.right } else { 0.0 };
            let base = (w & LIVE_CAPTURE_AUDIO_MASK) * 2;
            self.buf[base].store(left.to_bits(), Ordering::Relaxed);
            self.buf[base + 1].store(right.to_bits(), Ordering::Relaxed);
            w = w.wrapping_add(1);
        }
        self.write.store(w, Ordering::Release);
        if dropped > 0 {
            self.dropped_frames.fetch_add(dropped, Ordering::Relaxed);
        }
    }

    /// Game-thread reader: appends all queued interleaved stereo samples (`L, R, L, R, ...`) into
    /// `out`. Returns `None` when neither samples nor overflow drops are pending.
    pub(crate) fn drain(&self, out: &mut Vec<f32>) -> Option<CaptureAudioBatch> {
        let r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r).min(LIVE_CAPTURE_AUDIO_CAPACITY_FRAMES);
        let dropped_frames = self.dropped_frames.swap(0, Ordering::Relaxed);
        if avail == 0 && dropped_frames == 0 {
            return None;
        }
        out.reserve(avail * 2);
        for i in 0..avail {
            let base = (r.wrapping_add(i) & LIVE_CAPTURE_AUDIO_MASK) * 2;
            let left = f32::from_bits(self.buf[base].load(Ordering::Relaxed));
            let right = f32::from_bits(self.buf[base + 1].load(Ordering::Relaxed));
            out.push(left);
            out.push(right);
        }
        self.read.store(r.wrapping_add(avail), Ordering::Release);
        let frames = avail as u64;
        let start_frame = self.drained_frames.fetch_add(frames, Ordering::Relaxed);
        let sample_rate = self.sample_rate.load(Ordering::Relaxed);
        Some(CaptureAudioBatch {
            sample_rate,
            channels: 2,
            frames,
            start_frame,
            dropped_frames,
        })
    }
}

/// Main-track kira effect that taps the final stereo mix into [`CaptureTapShared`].
struct CaptureTapEffect(Arc<CaptureTapShared>);

impl Effect for CaptureTapEffect {
    fn init(&mut self, sample_rate: u32, _internal_buffer_size: usize) {
        self.0.note_sample_rate(sample_rate);
    }

    fn on_change_sample_rate(&mut self, sample_rate: u32) {
        self.0.note_sample_rate(sample_rate);
    }

    fn process(&mut self, input: &mut [Frame], dt: f64, _info: &Info) {
        self.0.push_block(input, dt);
    }
}

/// Builds the main-track stereo live-capture tap effect.
pub(crate) struct CaptureTapBuilder(pub(crate) Arc<CaptureTapShared>);

impl EffectBuilder for CaptureTapBuilder {
    type Handle = ();

    fn build(self) -> (Box<dyn Effect>, Self::Handle) {
        (Box::new(CaptureTapEffect(self.0)), ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_tap_captures_nothing_and_enabled_preserves_stereo_channels() {
        let tap = CaptureTapShared::default();
        let input = vec![
            Frame {
                left: 0.25,
                right: -0.75,
            },
            Frame {
                left: 0.5,
                right: 0.125,
            },
        ];
        tap.push_block(&input, 1.0 / 48_000.0);
        let mut out = Vec::new();
        assert!(tap.drain(&mut out).is_none());

        tap.set_enabled(true);
        tap.push_block(&input, 1.0 / 48_000.0);
        let batch = tap.drain(&mut out).expect("captured stereo frames");
        assert_eq!(batch.sample_rate, 48_000);
        assert_eq!(batch.channels, 2);
        assert_eq!(batch.frames, 2);
        assert_eq!(batch.start_frame, 0);
        assert_eq!(batch.dropped_frames, 0);
        assert_eq!(out, vec![0.25, -0.75, 0.5, 0.125]);

        // Second batch advances start_frame monotonically.
        out.clear();
        tap.push_block(&input, 1.0 / 48_000.0);
        let second = tap.drain(&mut out).expect("second batch");
        assert_eq!(second.start_frame, 2);
        assert_eq!(second.frames, 2);

        // Non-finite samples are sanitized to silence.
        out.clear();
        tap.push_block(
            &[Frame {
                left: f32::NAN,
                right: f32::INFINITY,
            }],
            1.0 / 48_000.0,
        );
        let third = tap.drain(&mut out).expect("sanitized");
        assert_eq!(third.frames, 1);
        assert_eq!(out, vec![0.0, 0.0]);
    }

    #[test]
    fn ring_overflow_counts_dropped_frames_without_losing_earlier_samples() {
        let tap = CaptureTapShared::default();
        tap.set_enabled(true);
        let block = vec![
            Frame {
                left: 0.1,
                right: -0.1,
            };
            1024
        ];
        // Push 1024 frames past capacity.
        for _ in 0..(LIVE_CAPTURE_AUDIO_CAPACITY_FRAMES / 1024 + 1) {
            tap.push_block(&block, 1.0 / 48_000.0);
        }
        let mut out = Vec::new();
        let batch = tap.drain(&mut out).expect("full ring");
        assert_eq!(batch.frames as usize, LIVE_CAPTURE_AUDIO_CAPACITY_FRAMES);
        assert_eq!(batch.dropped_frames, 1024);
        assert_eq!(out.len(), LIVE_CAPTURE_AUDIO_CAPACITY_FRAMES * 2);

        // Disabling flushes buffered samples and restarts cleanly on next enable.
        tap.push_block(&block, 1.0 / 48_000.0);
        tap.set_enabled(false);
        out.clear();
        assert!(tap.drain(&mut out).is_none());
        tap.set_enabled(true);
        tap.push_block(&block[..4], 1.0 / 48_000.0);
        let fresh = tap.drain(&mut out).expect("fresh session");
        assert_eq!(fresh.start_frame, 0);
        assert_eq!(fresh.frames, 4);
        assert_eq!(fresh.dropped_frames, 0);
    }
}
