// SPDX-License-Identifier: MPL-2.0
//! Lock-free final-mix echo reference tap on kira's main track (`docs/specs/59-voice-chat.md`
//! § 2.7, ADR-11571).
//!
//! When enabled, a main-track effect taps the post-bus-tree, post-limiter stereo mix on the audio
//! thread, averages it to mono, and writes it into a fixed-capacity lock-free SPSC ring buffer
//! along with the mixer sample rate and audio block latency. With both rings disabled (the
//! default), the effect does one relaxed atomic load per ring and returns immediately. Zero allocations and zero
//! locks on the audio thread; 100% safe Rust under `#![deny(unsafe_code)]`.
//!
//! The same effect feeds a second, independent ring for the editor's audio analyzers
//! (oscilloscope and spectrum, [`crate::Audio::drain_analysis_tap`]). The two rings have separate
//! enable flags and read cursors, so the voice-chat echo canceller, which drains its ring every
//! frame, and a debug view never steal each other's samples.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use kira::Frame;
use kira::effect::{Effect, EffectBuilder};
use kira::info::Info;

/// Number of mono samples held in the main-track echo reference ring (~341 ms at 48 kHz).
pub const ECHO_TAP_CAPACITY: usize = 16_384;
const ECHO_TAP_MASK: usize = ECHO_TAP_CAPACITY - 1;

/// Metadata returned when draining the final-mix echo reference tap ([`crate::Audio::drain_echo_reference`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EchoTapBatch {
    /// Mixer output sample rate in Hz.
    pub sample_rate: u32,
    /// Recorded audio output block latency in milliseconds (`block_frames * 1000 / sample_rate`).
    pub latency_ms: f32,
    /// Samples dropped since the previous drain because the ring buffer filled.
    pub dropped_samples: u64,
}

/// One lock-free SPSC ring of mono final-mix samples.
struct MixRing {
    enabled: AtomicBool,
    buf: Box<[AtomicU32]>,
    write: AtomicUsize,
    read: AtomicUsize,
    sample_rate: AtomicU32,
    latency_frames: AtomicU32,
    dropped: AtomicU64,
}

impl Default for MixRing {
    fn default() -> Self {
        let zero = 0.0f32.to_bits();
        let buf: Vec<AtomicU32> = (0..ECHO_TAP_CAPACITY).map(|_| AtomicU32::new(zero)).collect();
        Self {
            enabled: AtomicBool::new(false),
            buf: buf.into_boxed_slice(),
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            sample_rate: AtomicU32::new(0),
            latency_frames: AtomicU32::new(0),
            dropped: AtomicU64::new(0),
        }
    }
}

impl MixRing {
    /// Enables or disables the audio-thread tap. Turning it off flushes buffered samples so a
    /// subsequent enable starts clean.
    fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
        if !on {
            let w = self.write.load(Ordering::Acquire);
            self.read.store(w, Ordering::Release);
            self.dropped.store(0, Ordering::Relaxed);
        }
    }

    /// True while the ring is recording.
    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Last recorded output block latency in milliseconds (0.0 before the first block).
    fn latency_ms(&self) -> f32 {
        let rate = self.sample_rate.load(Ordering::Relaxed);
        let frames = self.latency_frames.load(Ordering::Relaxed);
        if rate == 0 {
            0.0
        } else {
            frames as f32 * 1000.0 / rate as f32
        }
    }

    /// Audio-thread writer: appends mono samples from `input` into the lock-free ring.
    fn push_block(&self, input: &[Frame], dt: f64) {
        if !self.enabled.load(Ordering::Relaxed) || input.is_empty() {
            return;
        }
        if dt > 0.0 {
            self.sample_rate
                .store((1.0 / dt).round() as u32, Ordering::Relaxed);
        }
        self.latency_frames
            .store(u32::try_from(input.len()).unwrap_or(u32::MAX), Ordering::Relaxed);

        let mut w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let mut dropped = 0u64;
        for frame in input {
            if w.wrapping_sub(r) >= ECHO_TAP_CAPACITY {
                dropped += 1;
                continue;
            }
            let mono = (frame.left + frame.right) * 0.5;
            let clean = if mono.is_finite() { mono } else { 0.0 };
            self.buf[w & ECHO_TAP_MASK].store(clean.to_bits(), Ordering::Relaxed);
            w = w.wrapping_add(1);
        }
        self.write.store(w, Ordering::Release);
        if dropped > 0 {
            self.dropped.fetch_add(dropped, Ordering::Relaxed);
        }
    }

    /// Game-thread reader: appends all available mono samples to `out`. Returns `None` when no
    /// samples are queued.
    fn drain(&self, out: &mut Vec<f32>) -> Option<EchoTapBatch> {
        let r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r).min(ECHO_TAP_CAPACITY);
        if avail == 0 {
            return None;
        }
        out.reserve(avail);
        for i in 0..avail {
            let bits = self.buf[r.wrapping_add(i) & ECHO_TAP_MASK].load(Ordering::Relaxed);
            out.push(f32::from_bits(bits));
        }
        self.read.store(r.wrapping_add(avail), Ordering::Release);
        let sample_rate = self.sample_rate.load(Ordering::Relaxed);
        let frames = self.latency_frames.load(Ordering::Relaxed);
        let latency_ms = if sample_rate == 0 {
            0.0
        } else {
            frames as f32 * 1000.0 / sample_rate as f32
        };
        let dropped_samples = self.dropped.swap(0, Ordering::Relaxed);
        Some(EchoTapBatch {
            sample_rate,
            latency_ms,
            dropped_samples,
        })
    }
}

/// Shared lock-free state between the main-track audio-thread tap and [`crate::Audio`]: the echo
/// reference ring and the analysis ring.
#[derive(Default)]
pub(crate) struct EchoTapShared {
    echo: MixRing,
    analysis: MixRing,
}

impl EchoTapShared {
    /// Enables or disables the echo reference ring. Turning it off flushes buffered samples so a
    /// subsequent enable starts clean.
    pub(crate) fn set_enabled(&self, on: bool) {
        self.echo.set_enabled(on);
    }

    /// True while the echo reference ring is recording.
    pub(crate) fn enabled(&self) -> bool {
        self.echo.enabled()
    }

    /// Last recorded output block latency in milliseconds (0.0 before the first block).
    pub(crate) fn latency_ms(&self) -> f32 {
        self.echo.latency_ms()
    }

    /// Drains the echo reference ring into `out`.
    pub(crate) fn drain(&self, out: &mut Vec<f32>) -> Option<EchoTapBatch> {
        self.echo.drain(out)
    }

    /// Enables or disables the analysis ring (flushes it when turned off).
    pub(crate) fn set_analysis_enabled(&self, on: bool) {
        self.analysis.set_enabled(on);
    }

    /// True while the analysis ring is recording.
    pub(crate) fn analysis_enabled(&self) -> bool {
        self.analysis.enabled()
    }

    /// Drains the analysis ring into `out`.
    pub(crate) fn drain_analysis(&self, out: &mut Vec<f32>) -> Option<EchoTapBatch> {
        self.analysis.drain(out)
    }

    /// Audio-thread writer: each enabled ring receives the block.
    fn push_block(&self, input: &[Frame], dt: f64) {
        self.echo.push_block(input, dt);
        self.analysis.push_block(input, dt);
    }
}

/// Main-track kira effect that taps the final stereo mix into [`EchoTapShared`]. Allocation-free.
struct EchoTapEffect(Arc<EchoTapShared>);

impl Effect for EchoTapEffect {
    fn process(&mut self, input: &mut [Frame], dt: f64, _info: &Info) {
        self.0.push_block(input, dt);
    }
}

/// Builds the main-track echo reference tap effect.
pub(crate) struct EchoTapBuilder(pub(crate) Arc<EchoTapShared>);

impl EffectBuilder for EchoTapBuilder {
    type Handle = ();

    fn build(self) -> (Box<dyn Effect>, Self::Handle) {
        (Box::new(EchoTapEffect(self.0)), ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(v: f32, n: usize) -> Vec<Frame> {
        vec![Frame { left: v, right: v }; n]
    }

    #[test]
    fn analysis_ring_is_independent_of_the_echo_ring() {
        let tap = EchoTapShared::default();
        tap.set_analysis_enabled(true);
        tap.push_block(&block(0.5, 64), 1.0 / 48_000.0);
        let mut out = Vec::new();
        assert!(tap.drain(&mut out).is_none(), "echo ring is off");
        let batch = tap.drain_analysis(&mut out).expect("analysis samples");
        assert_eq!(out.len(), 64);
        assert_eq!(batch.sample_rate, 48_000);
        assert!(out.iter().all(|s| (*s - 0.5).abs() < 1e-6));

        // Both on: draining one leaves the other's samples in place.
        tap.set_enabled(true);
        tap.push_block(&block(0.25, 32), 1.0 / 48_000.0);
        out.clear();
        assert!(tap.drain(&mut out).is_some());
        assert_eq!(out.len(), 32);
        out.clear();
        assert!(tap.drain_analysis(&mut out).is_some());
        assert_eq!(out.len(), 32);

        // Off flushes.
        tap.push_block(&block(0.25, 16), 1.0 / 48_000.0);
        tap.set_analysis_enabled(false);
        assert!(!tap.analysis_enabled());
        out.clear();
        assert!(tap.drain_analysis(&mut out).is_none());
    }
}
