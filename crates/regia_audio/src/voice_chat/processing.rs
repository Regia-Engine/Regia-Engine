// SPDX-License-Identifier: MPL-2.0
//! The capture processing chain (`docs/specs/59-voice-chat.md` § 2.7, ADR-2608): high-pass, echo
//! cancellation, noise suppression and automatic gain, in that order, between format conversion
//! and the encoder.
//!
//! Order: the high-pass first (rumble and DC would waste the adaptive filter's effort); echo
//! cancellation before noise suppression, because the echo path is linear and the suppressor is
//! not (a gain that changes per frame would look like a moving echo path); gain last, so it
//! levels the cleaned voice and not echo or noise.
//!
//! Every stage is off by default except the high-pass, is allocation-free after construction,
//! and is bypassed (its input passes on, never silence) when it produces a non-finite sample. Each
//! stage keeps a deterministic cost counter (FFTs, multiply-accumulates) and the measured time
//! per frame for `voice_chat.processing`; tests assert the counters, never the time.

use super::aec::{AEC_MAX_DELAY_MS, AecStats, EchoCanceller};
use super::agc::{AgcStats, AutoGain};
use super::capture::HighPass;
use super::denoise::{ActiveSuppressor, NoiseSuppressorStats, strong_available};
use super::settings::{NoiseSuppression, ProcessingSettings};
use regia_core::clock::Instant;
use std::collections::VecDeque;

/// Cut-off of the always-on high-pass, Hz.
pub const HIGH_PASS_HZ: f32 = 90.0;
/// Most far-end reference kept for echo cancellation, in 20 ms frames. Older samples are dropped
/// (and counted), so the reference can never fall behind the capture: a tick without a capture
/// frame, or a host pushing in uneven chunks, costs at most one frame of alignment, which the
/// 128 ms filter tail absorbs.
pub const REFERENCE_MAX_FRAMES: usize = 2;
/// Capacity of the `BusTap` staging queue in 20 ms frames: covers `AEC_MAX_DELAY_MS` (400 ms = 20
/// frames) plus 6 frames (120 ms) of scheduling headroom so 30 fps / 60 fps push-consume jitter
/// never drops or underruns in steady state (ADR-11843).
const BUS_TAP_MAX_FRAMES: usize = (AEC_MAX_DELAY_MS as usize / 20) + 6;

/// Stage names, as `voice_chat.status` `effective_processing` and `voice_chat.processing` report
/// them, in chain order. The noise suppression stage is [`STRONG_STAGE_NAME`] while the recurrent
/// network runs ([`ProcessingChain::stage_names`] has the names in effect).
pub const STAGE_NAMES: [&str; 4] = ["high_pass", "echo_cancel", "noise_suppression_light", "agc"];

/// Name of the noise suppression stage while the recurrent network runs.
pub const STRONG_STAGE_NAME: &str = "noise_suppression_strong";

/// Where the echo canceller's far-end reference comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EchoReference {
    /// The session's own voice chat playout (what remote speakers say), fed every frame while an
    /// audio output is attached. The default.
    #[default]
    Playout,
    /// The final mixed game output tapped after the bus tree on the audio thread
    /// (`Audio::drain_echo_reference`, spec 59 § 2.7, ADR-11571).
    BusTap,
    /// The host pushes the final game mix through `VoiceChatSession::push_echo_reference`, one
    /// 20 ms frame per tick at the capture rate.
    External,
}

/// Cost and outcome counters of one stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageStats {
    /// Frames the stage ran on.
    pub frames: u64,
    /// Frames the stage was bypassed after a non-finite result.
    pub bypassed: u64,
    /// Total measured time, nanoseconds (diagnostic only; never asserted).
    pub total_ns: u64,
    /// Longest measured frame, nanoseconds (diagnostic only).
    pub max_ns: u64,
}

impl StageStats {
    /// Mean measured microseconds per frame (0 before the first frame).
    #[must_use]
    pub fn mean_us(&self) -> f64 {
        if self.frames == 0 {
            0.0
        } else {
            self.total_ns as f64 / self.frames as f64 / 1000.0
        }
    }

    fn record(&mut self, start: Instant) {
        let ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.frames += 1;
        self.total_ns = self.total_ns.saturating_add(ns);
        self.max_ns = self.max_ns.max(ns);
    }
}

/// Everything `voice_chat.processing` reports.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProcessingStats {
    /// Per stage in chain order (see [`STAGE_NAMES`]).
    pub stages: [StageStats; 4],
    /// Echo canceller counters (zero when it never ran).
    pub aec: AecStats,
    /// Noise suppressor counters.
    pub noise: NoiseSuppressorStats,
    /// Automatic gain counters.
    pub agc: AgcStats,
    /// Far-end reference frames received.
    pub reference_frames: u64,
    /// Capture frames that found too little reference (padded with silence).
    pub reference_underruns: u64,
    /// Reference samples dropped because the ring was full.
    pub reference_dropped: u64,
    /// Recorded audio output block latency for the reference tap, ms (0.0 when unavailable;
    /// ADR-11571).
    pub reference_latency_ms: f32,
    /// Non-finite input samples replaced by silence before the chain (they would poison the
    /// filters' state for good).
    pub nonfinite_samples: u64,
    /// Frames of the wrong length (not 20 ms at the chain's rate) passed through unprocessed.
    pub frame_mismatches: u64,
}

/// The capture processing chain of one session.
#[derive(Debug)]
pub struct ProcessingChain {
    settings: ProcessingSettings,
    rate: u32,
    frame_samples: usize,
    high_pass: HighPass,
    aec: Option<Box<EchoCanceller>>,
    noise: Option<ActiveSuppressor>,
    agc: Option<AutoGain>,
    reference_source: EchoReference,
    reference: VecDeque<f32>,
    reference_cap: usize,
    reference_attached: bool,
    far: Vec<f32>,
    backup: Vec<f32>,
    stats: ProcessingStats,
    warned_no_reference: bool,
    warned_mismatch: bool,
}

impl ProcessingChain {
    /// A chain for `sample_rate` with 20 ms frames.
    #[must_use]
    pub fn new(settings: ProcessingSettings, sample_rate: u32) -> Self {
        let frame_samples = (sample_rate / 50) as usize;
        let reference_cap = REFERENCE_MAX_FRAMES * frame_samples;
        let mut chain = Self {
            settings: ProcessingSettings::default(),
            rate: sample_rate,
            frame_samples,
            high_pass: HighPass::new(HIGH_PASS_HZ, sample_rate),
            aec: None,
            noise: None,
            agc: None,
            reference_source: EchoReference::Playout,
            reference: VecDeque::with_capacity(reference_cap),
            reference_cap,
            reference_attached: false,
            far: vec![0.0; frame_samples],
            backup: vec![0.0; frame_samples],
            stats: ProcessingStats::default(),
            warned_no_reference: false,
            warned_mismatch: false,
        };
        chain.configure(settings);
        chain
    }

    /// Applies new settings: a stage turned on starts fresh, a stage turned off is dropped, a stage
    /// that stays on keeps what it learned.
    pub fn configure(&mut self, settings: ProcessingSettings) {
        if settings.echo_cancel != self.aec.is_some() {
            self.aec = settings
                .echo_cancel
                .then(|| Box::new(EchoCanceller::new(self.rate)));
            self.reference.clear();
            self.warned_no_reference = false;
        }
        let level = ActiveSuppressor::resolve(settings.noise_suppression, self.rate);
        if level != self.active_noise_suppression() {
            self.noise = ActiveSuppressor::new(level, self.rate);
        }
        if settings.agc != self.agc.is_some() {
            self.agc = settings.agc.then(AutoGain::new);
        }
        self.settings = settings;
    }

    /// The requested settings.
    #[must_use]
    pub fn settings(&self) -> ProcessingSettings {
        self.settings
    }

    /// The noise suppression level that runs. Differs from the requested level when `Strong` is
    /// requested and [`Self::strong_available`] is false: `Light` runs then.
    #[must_use]
    pub fn active_noise_suppression(&self) -> NoiseSuppression {
        self.noise
            .as_ref()
            .map_or(NoiseSuppression::Off, ActiveSuppressor::level)
    }

    /// Delay the active noise suppression adds to the capture, in samples at the chain's rate (0
    /// when it is off).
    #[must_use]
    pub fn noise_suppression_latency_samples(&self) -> usize {
        self.noise.as_ref().map_or(0, ActiveSuppressor::latency_samples)
    }

    /// Delay the active noise suppression adds to the capture, in milliseconds.
    #[must_use]
    pub fn noise_suppression_latency_ms(&self) -> f32 {
        self.noise_suppression_latency_samples() as f32 * 1000.0 / self.rate.max(1) as f32
    }

    /// Whether [`NoiseSuppression::Strong`] runs its recurrent network here: the feature
    /// `voice-denoise-rnn` is built and the chain is at a voice profile rate (16, 24 or 48 kHz).
    #[must_use]
    pub fn strong_available(&self) -> bool {
        strong_available(self.rate)
    }

    /// The stage names in chain order, with the active noise suppressor's own name.
    #[must_use]
    pub fn stage_names(&self) -> [&'static str; 4] {
        let mut names = STAGE_NAMES;
        if self.active_noise_suppression() == NoiseSuppression::Strong {
            names[2] = STRONG_STAGE_NAME;
        }
        names
    }

    /// The sample rate the chain runs at.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.rate
    }

    /// Chooses the echo reference source; switching clears the reference ring.
    pub fn set_reference_source(&mut self, source: EchoReference) {
        if source != self.reference_source {
            self.reference_source = source;
            self.reference.clear();
        }
    }

    /// The echo reference source.
    #[must_use]
    pub fn reference_source(&self) -> EchoReference {
        self.reference_source
    }

    /// Whether a reference is attached: the session sets this when an audio output turns its
    /// output tap on (source `Playout`); an `External` source counts once it has pushed a frame.
    pub fn set_reference_attached(&mut self, attached: bool) {
        self.reference_attached = attached;
        if !attached {
            self.reference.clear();
        }
    }

    /// Whether a far-end reference is attached (an output tap, or a pushed external frame).
    #[must_use]
    pub fn reference_attached(&self) -> bool {
        self.reference_attached
    }

    /// Whether echo cancellation can run: it is on and has a reference (spec § 2.7: a missing
    /// reference turns it off with a warning).
    #[must_use]
    pub fn echo_cancel_effective(&self) -> bool {
        self.aec.is_some() && self.reference_attached
    }

    /// Appends far-end reference samples at the chain's rate. Older samples beyond
    /// [`REFERENCE_MAX_FRAMES`] are dropped and counted.
    pub fn push_reference(&mut self, samples: &[f32]) {
        if self.aec.is_none() {
            return;
        }
        if matches!(
            self.reference_source,
            EchoReference::External | EchoReference::BusTap
        ) {
            self.reference_attached = true;
        }
        self.stats.reference_frames += 1;
        for s in samples {
            if self.reference.len() == self.reference_cap {
                self.reference.pop_front();
                self.stats.reference_dropped += 1;
            }
            self.reference.push_back(if s.is_finite() { *s } else { 0.0 });
        }
    }

    /// Records the audio output tap's block latency in milliseconds (`spec 59` § 2.7, ADR-11571).
    pub fn set_reference_latency_ms(&mut self, latency_ms: f32) {
        self.stats.reference_latency_ms = if latency_ms.is_finite() && latency_ms >= 0.0 {
            latency_ms
        } else {
            0.0
        };
    }

    /// Records completed 20 ms reference frames and dropped samples produced by the `BusTap`
    /// staging queue (ADR-11843).
    pub(super) fn record_bus_tap_stats(&mut self, frames: u64, dropped: u64) {
        self.stats.reference_frames += frames;
        self.stats.reference_dropped += dropped;
    }

    /// Loads one capture-aligned 20 ms far-end frame pulled from the `BusTap` staging queue for
    /// the current voice tick without double-counting `reference_frames` (ADR-11843).
    pub(super) fn push_aligned_reference_frame(&mut self, samples: &[f32]) {
        if self.aec.is_none() {
            return;
        }
        for s in samples {
            if self.reference.len() == self.reference_cap {
                self.reference.pop_front();
                self.stats.reference_dropped += 1;
            }
            self.reference.push_back(if s.is_finite() { *s } else { 0.0 });
        }
    }

    /// The stages that run on the next frame, in chain order. `deterministic` bypasses the
    /// high-pass (spec § 7: the chain is bypassed unless a test names a stage; the other stages
    /// only run when named).
    #[must_use]
    pub fn effective(&self, deterministic: bool) -> Vec<&'static str> {
        let names = self.stage_names();
        let mut out = Vec::new();
        if !deterministic {
            out.push(names[0]);
        }
        if self.echo_cancel_effective() {
            out.push(names[1]);
        }
        if self.noise.is_some() {
            out.push(names[2]);
        }
        if self.agc.is_some() {
            out.push(names[3]);
        }
        out
    }

    /// The counters, with each stage's own counters folded in.
    #[must_use]
    pub fn stats(&self) -> ProcessingStats {
        let mut s = self.stats.clone();
        if let Some(a) = &self.aec {
            s.aec = a.stats();
        }
        if let Some(n) = &self.noise {
            s.noise = n.stats();
        }
        if let Some(g) = &self.agc {
            s.agc = g.stats();
        }
        s
    }

    /// Clears every counter (what the stages learned stays).
    pub fn reset_stats(&mut self) {
        let latency_ms = self.stats.reference_latency_ms;
        self.stats = ProcessingStats {
            reference_latency_ms: latency_ms,
            ..ProcessingStats::default()
        };
        if let Some(a) = &mut self.aec {
            a.reset_stats();
        }
        if let Some(n) = &mut self.noise {
            n.reset_stats();
        }
        if let Some(g) = &mut self.agc {
            g.reset_stats();
        }
    }

    /// Replaces non-finite samples with silence and counts them.
    fn sanitize(&mut self, frame: &mut [f32]) {
        for s in frame.iter_mut().filter(|s| !s.is_finite()) {
            *s = 0.0;
            self.stats.nonfinite_samples += 1;
        }
    }

    /// The high-pass alone, before the user's input gain (as the baseline did). Non-finite input
    /// samples become silence first, so one bad sample cannot poison the filter state.
    pub fn high_pass(&mut self, frame: &mut [f32], deterministic: bool) {
        self.sanitize(frame);
        if deterministic {
            return;
        }
        let start = Instant::now();
        self.high_pass.process(frame);
        self.stats.stages[0].record(start);
    }

    /// Echo cancellation, noise suppression and automatic gain, in that order, on one frame.
    pub fn process(&mut self, frame: &mut [f32]) {
        let _span = tracing::trace_span!("voice_chat_capture").entered();
        if frame.len() != self.frame_samples {
            // Keep the reference moving with the capture even when this frame cannot be used.
            let drop = self.reference.len().min(self.frame_samples);
            self.reference.drain(..drop);
            self.stats.frame_mismatches += 1;
            if !self.warned_mismatch {
                self.warned_mismatch = true;
                tracing::warn!(
                    target: "regia_audio",
                    "voice chat processing got a {}-sample frame at {} Hz (expected {}); passed through",
                    frame.len(),
                    self.rate,
                    self.frame_samples
                );
            }
            return;
        }
        self.sanitize(frame);
        // Far-end single talk: the far end plays and no double talk was seen in this frame. The
        // gain stage holds (never boosts) then, so it cannot amplify residual echo.
        let mut far_single_talk = false;
        if let Some(aec) = self.aec.as_deref_mut() {
            if self.reference_attached {
                let _span = tracing::trace_span!("voice_chat_aec").entered();
                let have = self.reference.len().min(self.frame_samples);
                if have < self.frame_samples {
                    self.stats.reference_underruns += 1;
                }
                for (dst, src) in self.far.iter_mut().zip(self.reference.drain(..have)) {
                    *dst = src;
                }
                self.far[have..].fill(0.0);
                self.backup.copy_from_slice(frame);
                let before = aec.stats();
                let start = Instant::now();
                aec.process(frame, &self.far);
                self.stats.stages[1].record(start);
                let after = aec.stats();
                far_single_talk = after.adapted_blocks > before.adapted_blocks
                    && after.double_talk_blocks == before.double_talk_blocks;
                if frame.iter().any(|s| !s.is_finite()) {
                    frame.copy_from_slice(&self.backup);
                    self.stats.stages[1].bypassed += 1;
                    // A non-finite filter never recovers: start again.
                    *aec = EchoCanceller::new(self.rate);
                }
            } else if !self.warned_no_reference {
                self.warned_no_reference = true;
                tracing::warn!(
                    target: "regia_audio",
                    "voice chat echo cancellation is on but no playback reference is attached; it stays off until one is"
                );
            }
        }
        if let Some(ns) = self.noise.as_mut() {
            let _span = tracing::trace_span!("voice_chat_denoise").entered();
            self.backup.copy_from_slice(frame);
            let start = Instant::now();
            ns.process(frame);
            self.stats.stages[2].record(start);
            if frame.iter().any(|s| !s.is_finite()) {
                frame.copy_from_slice(&self.backup);
                self.stats.stages[2].bypassed += 1;
                if let Some(fresh) = ActiveSuppressor::new(ns.level(), self.rate) {
                    *ns = fresh;
                }
            }
        }
        if let Some(agc) = self.agc.as_mut() {
            self.backup.copy_from_slice(frame);
            let start = Instant::now();
            agc.process_held(frame, far_single_talk);
            self.stats.stages[3].record(start);
            if frame.iter().any(|s| !s.is_finite()) {
                frame.copy_from_slice(&self.backup);
                self.stats.stages[3].bypassed += 1;
                *agc = AutoGain::new();
            }
        }
    }
}

/// Adds `src` (at `src_rate`) into `dst` (one frame at `dst_rate`). Rates that differ are
/// converted: downsampling averages the source samples each output sample covers (a box filter, so
/// the band the capture cannot hold does not fold into the reference as uncorrelated input),
/// upsampling interpolates linearly. Used to fold remote speakers' playout into the echo
/// reference.
pub fn mix_into(dst: &mut [f32], src: &[f32], src_rate: u32, dst_rate: u32) {
    if src.is_empty() || dst.is_empty() {
        return;
    }
    if src_rate == dst_rate {
        for (d, s) in dst.iter_mut().zip(src) {
            *d += s;
        }
        return;
    }
    let ratio = f64::from(src_rate) / f64::from(dst_rate);
    if ratio > 1.0 {
        for (i, d) in dst.iter_mut().enumerate() {
            let from = ((i as f64 * ratio) as usize).min(src.len() - 1);
            let to = (((i + 1) as f64 * ratio) as usize).clamp(from + 1, src.len());
            let window = &src[from..to];
            *d += window.iter().sum::<f32>() / window.len() as f32;
        }
        return;
    }
    let last = src.len() - 1;
    for (i, d) in dst.iter_mut().enumerate() {
        let pos = i as f64 * ratio;
        let j = (pos.floor() as usize).min(last);
        let frac = (pos - j as f64) as f32;
        let a = src[j];
        let b = src[(j + 1).min(last)];
        *d += a + (b - a) * frac;
    }
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

/// Stateful streaming staging queue and exact-rational resampler for [`EchoReference::BusTap`]
/// (ADR-11843).
///
/// Audio drains arrive on the render/update cadence (e.g. 30 fps or 60 fps in 64-frame kira
/// blocks) while voice capture consumes exact 20 ms frames on the 50 Hz voice clock. Carrying the
/// rational resampler phase and input remainder across drains eliminates sample-rate drift, and
/// staging at least `AEC_MAX_DELAY_MS` plus scheduling headroom (520 ms) while pulling one whole
/// capture frame per voice tick prevents drops and steady-state underruns.
#[derive(Debug)]
pub(super) struct BusTapQueue {
    dst_rate: u32,
    frame_samples: usize,
    cap: usize,
    queue: VecDeque<f32>,
    src_rate: u32,
    step_num: u64,
    step_den: u64,
    /// Weighted sum of input samples accumulated toward the current downsampled output sample.
    down_acc: f64,
    /// Remaining `1 / step_den` input units required to finish the current downsampled output.
    down_rem: u64,
    /// Previous input sample for upsampling linear interpolation.
    up_prev: f32,
    up_has_prev: bool,
    /// Fractional position in `1..=step_num` (units of `1 / step_den`) for upsampling.
    up_phase: u64,
    /// Sub-frame output sample remainder for counting whole received capture frames.
    received_rem: usize,
}

impl BusTapQueue {
    /// Creates an empty staging queue for capture rate `dst_rate` Hz. Storage is reserved on
    /// [`prepare`](Self::prepare) or the first [`push`](Self::push) so sessions not using `BusTap`
    /// allocate nothing.
    pub(super) fn new(dst_rate: u32) -> Self {
        let frame_samples = (dst_rate / 50).max(1) as usize;
        let cap = BUS_TAP_MAX_FRAMES * frame_samples;
        Self {
            dst_rate: dst_rate.max(1),
            frame_samples,
            cap,
            queue: VecDeque::new(),
            src_rate: 0,
            step_num: 1,
            step_den: 1,
            down_acc: 0.0,
            down_rem: 1,
            up_prev: 0.0,
            up_has_prev: false,
            up_phase: 0,
            received_rem: 0,
        }
    }

    /// Pre-allocates the full staging ring so steady-state drains and voice ticks allocate nothing.
    pub(super) fn prepare(&mut self) {
        if self.queue.capacity() < self.cap {
            let need = self.cap.saturating_sub(self.queue.len());
            self.queue.reserve(need);
        }
    }

    /// Discards queued samples and resets resampler phase while retaining the ring allocation.
    pub(super) fn clear(&mut self) {
        self.queue.clear();
        self.src_rate = 0;
        self.step_num = 1;
        self.step_den = 1;
        self.down_acc = 0.0;
        self.down_rem = 1;
        self.up_prev = 0.0;
        self.up_has_prev = false;
        self.up_phase = 0;
        self.received_rem = 0;
    }

    fn push_sample(&mut self, sample: f32, emitted: &mut usize, dropped: &mut u64) {
        let clean = if sample.is_finite() { sample } else { 0.0 };
        if self.queue.len() == self.cap {
            self.queue.pop_front();
            *dropped += 1;
        }
        self.queue.push_back(clean);
        *emitted += 1;
    }

    /// Resamples `samples` (at `src_rate` Hz) into the staging queue at `dst_rate` Hz, carrying
    /// exact rational phase and remainder across calls. Returns `(whole_frames_completed, dropped)`.
    pub(super) fn push(&mut self, samples: &[f32], src_rate: u32) -> (u64, u64) {
        if samples.is_empty() || src_rate == 0 {
            return (0, 0);
        }
        self.prepare();
        if src_rate != self.src_rate {
            let g = gcd_u64(u64::from(src_rate), u64::from(self.dst_rate));
            self.src_rate = src_rate;
            self.step_num = u64::from(src_rate) / g;
            self.step_den = u64::from(self.dst_rate) / g;
            self.down_acc = 0.0;
            self.down_rem = self.step_num;
            self.up_prev = 0.0;
            self.up_has_prev = false;
            self.up_phase = 0;
        }

        let mut emitted = 0usize;
        let mut dropped = 0u64;
        if self.src_rate == self.dst_rate {
            for &s in samples {
                self.push_sample(s, &mut emitted, &mut dropped);
            }
        } else if self.src_rate > self.dst_rate {
            let step_num = self.step_num;
            let step_den = self.step_den;
            let inv_num = 1.0 / step_num as f64;
            for &raw in samples {
                let x = if raw.is_finite() { f64::from(raw) } else { 0.0 };
                let mut avail = step_den;
                while avail > 0 {
                    if avail >= self.down_rem {
                        self.down_acc += x * self.down_rem as f64;
                        let out = (self.down_acc * inv_num) as f32;
                        self.push_sample(out, &mut emitted, &mut dropped);
                        avail -= self.down_rem;
                        self.down_acc = 0.0;
                        self.down_rem = step_num;
                    } else {
                        self.down_acc += x * avail as f64;
                        self.down_rem -= avail;
                        avail = 0;
                    }
                }
            }
        } else {
            let step_num = self.step_num;
            let step_den = self.step_den;
            let inv_den = 1.0 / step_den as f32;
            for &raw in samples {
                let x = if raw.is_finite() { raw } else { 0.0 };
                if !self.up_has_prev {
                    self.up_has_prev = true;
                    self.up_prev = x;
                    self.up_phase = step_num;
                    self.push_sample(x, &mut emitted, &mut dropped);
                    continue;
                }
                while self.up_phase <= step_den {
                    let frac = self.up_phase as f32 * inv_den;
                    let out = self.up_prev + (x - self.up_prev) * frac;
                    self.push_sample(out, &mut emitted, &mut dropped);
                    self.up_phase += step_num;
                }
                self.up_phase -= step_den;
                self.up_prev = x;
            }
        }

        let total = self.received_rem + emitted;
        let frames = (total / self.frame_samples) as u64;
        self.received_rem = total % self.frame_samples;
        (frames, dropped)
    }

    /// Pops one exact capture frame into `dst`. When fewer than `dst.len()` samples are queued,
    /// returns `false` and leaves the partial samples intact so silence is never spliced between
    /// real samples.
    pub(super) fn pop_frame(&mut self, dst: &mut [f32]) -> bool {
        if self.queue.len() < dst.len() {
            return false;
        }
        for slot in dst.iter_mut() {
            if let Some(s) = self.queue.pop_front() {
                *slot = s;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice_chat::dsp_fixtures::{
        convolve, energy, room_impulse_response, speech_like, white_noise,
    };

    fn all_on() -> ProcessingSettings {
        ProcessingSettings {
            noise_suppression: NoiseSuppression::Light,
            echo_cancel: true,
            agc: true,
        }
    }

    /// Defaults: every optional stage off, only the high-pass reported, and `process` leaves the
    /// frame bit-identical.
    #[test]
    fn defaults_run_only_the_high_pass() {
        let mut chain = ProcessingChain::new(ProcessingSettings::default(), 16_000);
        assert_eq!(chain.effective(false), vec!["high_pass"]);
        assert!(chain.effective(true).is_empty());
        let input = white_noise(320, 1, -30.0);
        let mut frame = input.clone();
        chain.process(&mut frame);
        assert_eq!(frame, input);
        let s = chain.stats();
        assert!(s.stages[1..].iter().all(|st| st.frames == 0));
    }

    /// Echo cancellation without a reference stays off (and says so); with one attached it runs.
    #[test]
    fn echo_cancel_needs_a_reference() {
        let mut chain = ProcessingChain::new(
            ProcessingSettings {
                echo_cancel: true,
                ..ProcessingSettings::default()
            },
            16_000,
        );
        assert_eq!(chain.effective(false), vec!["high_pass"]);
        let mut frame = white_noise(320, 2, -30.0);
        chain.process(&mut frame);
        assert_eq!(chain.stats().stages[1].frames, 0);
        chain.set_reference_attached(true);
        assert_eq!(chain.effective(false), vec!["high_pass", "echo_cancel"]);
        chain.process(&mut frame);
        let s = chain.stats();
        assert_eq!(s.stages[1].frames, 1);
        assert_eq!(s.reference_underruns, 1);
    }

    fn chain_with(noise_suppression: NoiseSuppression, rate: u32) -> ProcessingChain {
        ProcessingChain::new(
            ProcessingSettings {
                noise_suppression,
                ..ProcessingSettings::default()
            },
            rate,
        )
    }

    /// Without the network built, `strong` runs the light suppressor and reports it as light.
    #[cfg(not(feature = "voice-denoise-rnn"))]
    #[test]
    fn strong_reports_as_light() {
        let chain = chain_with(NoiseSuppression::Strong, 24_000);
        assert_eq!(
            chain.effective(false),
            vec!["high_pass", "noise_suppression_light"]
        );
        assert_eq!(chain.active_noise_suppression(), NoiseSuppression::Light);
        assert_eq!(chain.settings().noise_suppression, NoiseSuppression::Strong);
        assert!(!chain.strong_available());
    }

    /// With the network built, `strong` runs it at every profile rate and says so; the counters
    /// come from the network.
    #[cfg(feature = "voice-denoise-rnn")]
    #[test]
    fn strong_reports_strong_when_built() {
        for rate in [16_000u32, 24_000, 48_000] {
            let mut chain = chain_with(NoiseSuppression::Strong, rate);
            assert_eq!(
                chain.effective(false),
                vec!["high_pass", "noise_suppression_strong"]
            );
            assert_eq!(chain.active_noise_suppression(), NoiseSuppression::Strong);
            assert!(chain.strong_available());
            let mut frame = white_noise((rate / 50) as usize, 1, -30.0);
            chain.process(&mut frame);
            let s = chain.stats();
            assert_eq!((s.stages[2].frames, s.stages[2].bypassed), (1, 0));
            assert_eq!((s.noise.hops, s.noise.ffts), (2, 6));
        }
        // A rate no profile uses falls back to light and reports it.
        let chain = chain_with(NoiseSuppression::Strong, 32_000);
        assert_eq!(chain.active_noise_suppression(), NoiseSuppression::Light);
        assert!(!chain.strong_available());
    }

    /// The chain reports the delay of the suppressor that runs: 10 ms for light and for strong at
    /// 48 kHz, 13 ms for strong with rate conversion, nothing when off.
    #[cfg(feature = "voice-denoise-rnn")]
    #[test]
    fn strong_latency_is_reported() {
        for (rate, samples, ms) in [
            (16_000u32, 208usize, 13.0f32),
            (24_000, 312, 13.0),
            (48_000, 480, 10.0),
        ] {
            let chain = chain_with(NoiseSuppression::Strong, rate);
            assert_eq!(chain.noise_suppression_latency_samples(), samples, "{rate}");
            assert!((chain.noise_suppression_latency_ms() - ms).abs() < 1e-3, "{rate}");
            let light = chain_with(NoiseSuppression::Light, rate);
            assert_eq!(light.noise_suppression_latency_samples(), rate as usize / 100);
        }
        let off = chain_with(NoiseSuppression::Off, 16_000);
        assert_eq!(off.noise_suppression_latency_samples(), 0);
    }

    /// Changing between light and strong starts the new suppressor; setting the same level again
    /// keeps what it learned.
    #[cfg(feature = "voice-denoise-rnn")]
    #[test]
    fn switching_levels_rebuilds_the_suppressor() {
        let mut chain = chain_with(NoiseSuppression::Light, 16_000);
        let mut frame = white_noise(320, 1, -30.0);
        chain.process(&mut frame);
        let strong = ProcessingSettings {
            noise_suppression: NoiseSuppression::Strong,
            ..ProcessingSettings::default()
        };
        chain.configure(strong);
        assert_eq!(chain.active_noise_suppression(), NoiseSuppression::Strong);
        assert_eq!(chain.stats().noise.hops, 0);
        chain.process(&mut frame);
        chain.configure(ProcessingSettings { agc: true, ..strong });
        assert_eq!(chain.stats().noise.hops, 2);
    }

    /// The whole chain in order on a far-end echo plus near-end noise: the echo is removed
    /// before the suppressor and the gain stage sees the cleaned signal; every stage counted
    /// every frame; nothing non-finite.
    #[test]
    fn full_chain_runs_in_order() {
        let rate = 16_000u32;
        let frame = 320;
        let n = rate as usize * 4;
        let far = speech_like(n, rate, 1, -20.0);
        let echo = convolve(&far, &room_impulse_response(rate, 1));
        let noise = white_noise(n, 2, -50.0);
        let mic: Vec<f32> = echo.iter().zip(&noise).map(|(e, v)| e + v).collect();
        let mut chain = ProcessingChain::new(all_on(), rate);
        chain.set_reference_attached(true);
        assert_eq!(
            chain.effective(false),
            vec!["high_pass", "echo_cancel", "noise_suppression_light", "agc"]
        );
        let mut out = Vec::with_capacity(n);
        for (m, f) in mic.chunks(frame).zip(far.chunks(frame)) {
            chain.push_reference(f);
            let mut buf = m.to_vec();
            chain.process(&mut buf);
            out.extend_from_slice(&buf);
        }
        let s = chain.stats();
        let frames = (n / frame) as u64;
        for st in &s.stages[1..] {
            assert_eq!(st.frames, frames);
            assert_eq!(st.bypassed, 0);
        }
        assert_eq!(s.reference_underruns, 0);
        assert!(out.iter().all(|v| v.is_finite()));
        // Far-end-only input: the output in the last second is far below the echo even after
        // the gain stage (which never boosts the gated residual).
        let from = 3 * rate as usize;
        let drop = 10.0 * (energy(&out[from..]) / energy(&echo[from..])).log10();
        assert!(
            drop <= -20.0,
            "echo only {drop:.1} dB down after the chain, {s:?}"
        );
    }

    /// A stage turned off and on again starts fresh; one that stays on keeps its state.
    #[test]
    fn configure_keeps_or_rebuilds_stages() {
        let mut chain = ProcessingChain::new(all_on(), 16_000);
        chain.set_reference_attached(true);
        let mut f = white_noise(320, 3, -30.0);
        chain.push_reference(&f);
        chain.process(&mut f);
        assert_eq!(chain.stats().aec.blocks, 2);
        chain.configure(ProcessingSettings {
            agc: false,
            ..all_on()
        });
        assert_eq!(chain.stats().aec.blocks, 2);
        chain.configure(ProcessingSettings {
            echo_cancel: false,
            ..all_on()
        });
        chain.configure(all_on());
        assert_eq!(chain.stats().aec.blocks, 0);
    }

    /// Resampled reference folding keeps a constant constant and sums.
    #[test]
    fn mix_into_resamples_linearly() {
        let mut dst = vec![0.0f32; 320];
        mix_into(&mut dst, &[0.5; 960], 48_000, 16_000);
        mix_into(&mut dst, &[0.25; 320], 16_000, 16_000);
        assert!(dst.iter().all(|v| (v - 0.75).abs() < 1e-6));
    }

    /// Per-stage cost of one 20 ms frame at every profile rate, from the deterministic counters
    /// (asserted) and the measured time (printed only; run with `--nocapture` for the ADR table).
    #[test]
    fn per_stage_cost_per_frame() {
        for rate in [16_000u32, 24_000, 48_000] {
            let frame = (rate / 50) as usize;
            let frames = 100;
            let far = speech_like(frame * frames, rate, 4, -20.0);
            let mut chain = ProcessingChain::new(all_on(), rate);
            chain.set_reference_attached(true);
            for f in far.chunks(frame) {
                chain.push_reference(f);
                let mut buf = f.to_vec();
                chain.high_pass(&mut buf, false);
                chain.process(&mut buf);
            }
            let s = chain.stats();
            // Six FFTs per adapting 10 ms block, three while the far end pauses.
            assert!(
                s.aec.ffts <= 12 * frames as u64 && s.aec.ffts >= 6 * frames as u64,
                "{rate}: {:?}",
                s.aec
            );
            assert_eq!(s.noise.ffts, 4 * frames as u64);
            println!(
                "voice_chat processing {rate} Hz per 20 ms frame: high_pass {:.1} us, echo_cancel {:.1} us \
                 ({} FFTs of {}, {} complex MACs), noise_suppression_light {:.1} us ({} FFTs of {}), agc {:.1} us",
                s.stages[0].mean_us(),
                s.stages[1].mean_us(),
                s.aec.ffts / frames as u64,
                frame,
                s.aec.complex_macs / frames as u64,
                s.stages[2].mean_us(),
                s.noise.ffts / frames as u64,
                frame,
                s.stages[3].mean_us(),
            );
        }
    }

    /// In a session, the voice playout of a remote speaker becomes the echo reference once an
    /// audio output attaches (one frame per tick, silence included), echo cancellation then runs
    /// on every captured frame and adapts while the speaker talks.
    #[test]
    fn session_playout_feeds_the_echo_reference() {
        use crate::voice_chat::{
            TestSource, VoiceChatSession, VoiceChatSettings, VoiceChatUserSettings, VoiceQuality,
        };
        let settings = VoiceChatSettings {
            deterministic: true,
            quality: VoiceQuality::Narrow,
            ..VoiceChatSettings::default()
        };
        let mut s = VoiceChatSession::new(settings, VoiceChatUserSettings::default()).expect("session");
        s.set_channel(1, Some(true), Some(true), None).expect("channel");
        s.set_fake_speaker(7, Some(TestSource::sine(440.0, -12.0)));
        s.set_test_source(Some(TestSource::noise(5, -50.0)));
        s.set_processing(ProcessingSettings {
            echo_cancel: true,
            ..ProcessingSettings::default()
        });
        for _ in 0..10 {
            s.tick(false);
        }
        // No output yet: no reference, the stage is not in effect and did not run.
        assert!(s.status().effective_processing.is_empty());
        assert_eq!(s.processing_stats().stages[1].frames, 0);
        s.set_output_tap(true);
        assert_eq!(s.status().effective_processing, vec!["echo_cancel"]);
        for _ in 0..50 {
            s.tick(false);
        }
        let st = s.processing_stats();
        assert_eq!(st.reference_frames, 50);
        assert_eq!(st.stages[1].frames, 50);
        assert!(st.reference_underruns <= 1, "{st:?}");
        assert!(
            st.aec.adapted_blocks > 0,
            "the speaker's playout never reached the reference: {st:?}"
        );
        // The project settings follow the change.
        assert!(s.settings().processing.echo_cancel);
    }

    /// The reference never falls behind: ticks with no capture frame, a burst of pushes, or a
    /// frame of the wrong length leave at most two frames queued, and the newest are kept.
    #[test]
    fn reference_stays_aligned() {
        let mut chain = ProcessingChain::new(
            ProcessingSettings {
                echo_cancel: true,
                ..ProcessingSettings::default()
            },
            16_000,
        );
        chain.set_reference_attached(true);
        for i in 0..25 {
            chain.push_reference(&[i as f32; 320]);
        }
        let s = chain.stats();
        assert_eq!(s.reference_dropped, 23 * 320);
        // The next capture frame is matched with the older of the two newest frames.
        let mut frame = vec![0.0f32; 320];
        chain.process(&mut frame);
        assert_eq!(chain.reference.len(), 320);
        assert!(chain.reference.iter().all(|v| *v == 24.0));
        // A wrong-length frame still consumes a frame of reference.
        let mut odd = vec![0.0f32; 100];
        chain.process(&mut odd);
        assert!(chain.reference.is_empty());
        assert_eq!(chain.stats().frame_mismatches, 1);
    }

    /// A NaN or infinite input sample becomes silence before the high-pass, so the chain keeps
    /// working on the next frames instead of rebuilding itself forever.
    #[test]
    fn nonfinite_input_is_silenced_once() {
        let mut chain = ProcessingChain::new(all_on(), 16_000);
        chain.set_reference_attached(true);
        let mut frame = white_noise(320, 1, -30.0);
        frame[10] = f32::NAN;
        frame[20] = f32::INFINITY;
        chain.high_pass(&mut frame, false);
        chain.process(&mut frame);
        assert!(frame.iter().all(|v| v.is_finite()));
        for _ in 0..10 {
            let mut next = white_noise(320, 2, -30.0);
            chain.push_reference(&[0.0; 320]);
            chain.high_pass(&mut next, false);
            chain.process(&mut next);
            assert!(next.iter().all(|v| v.is_finite()));
        }
        let s = chain.stats();
        assert_eq!(s.nonfinite_samples, 2);
        assert!(s.stages.iter().all(|st| st.bypassed == 0), "{s:?}");
    }

    /// Downsampling averages: a tone at the source's Nyquist folds to near silence instead of
    /// a full-scale alias.
    #[test]
    fn mix_into_filters_when_downsampling() {
        let src: Vec<f32> = (0..960).map(|i| if i % 2 == 0 { 1.0 } else { -1.0 }).collect();
        let mut dst = vec![0.0f32; 320];
        mix_into(&mut dst, &src, 48_000, 16_000);
        assert!(dst.iter().all(|v| v.abs() <= 1.0 / 3.0 + 1e-6), "{:?}", &dst[..4]);
    }

    /// ADR-11843: `BusTapQueue` carries exact rational resampler phase and
    /// remainder across uneven drains (768/832 samples at 48 kHz -> 16 kHz, 44.1 kHz -> 16 kHz,
    /// 16 kHz -> 48 kHz) with zero drift and buffers at least `AEC_MAX_DELAY_MS` plus headroom.
    #[test]
    fn bus_tap_queue_preserves_phase_and_capacity_across_drains() {
        // 48 kHz -> 16 kHz across 30 s of alternating 768/832-sample drains (60 fps): zero drift.
        let mut q = BusTapQueue::new(16_000);
        assert!(q.cap >= (AEC_MAX_DELAY_MS as usize / 20 + 4) * 320);
        let mut frame = vec![0.0f32; 320];
        let mut popped = 0usize;
        let mut acc = 0u32;
        let mut steady_underruns = 0u32;
        let mut total_dropped = 0u64;
        let chunk_a = [0.5f32; 768];
        let chunk_b = [0.5f32; 832];
        for u in 0u32..(60 * 30) {
            acc += 50;
            while acc >= 60 {
                acc -= 60;
                if q.pop_frame(&mut frame) {
                    popped += frame.len();
                    assert!(frame.iter().all(|&v| (v - 0.5).abs() < 1e-5));
                } else if u >= 4 {
                    steady_underruns += 1;
                }
            }
            let chunk: &[f32] = if u.is_multiple_of(2) { &chunk_a } else { &chunk_b };
            let (_, dropped) = q.push(chunk, 48_000);
            total_dropped += dropped;
        }
        assert_eq!(total_dropped, 0);
        assert_eq!(steady_underruns, 0);
        assert_eq!(popped + q.queue.len(), 30 * 16_000);

        // 44.1 kHz -> 16 kHz (non-integer ratio 441:160) over 1 s in 735-sample chunks: exact.
        let mut q44 = BusTapQueue::new(16_000);
        let mut out44 = 0usize;
        for _ in 0..60 {
            let (_, dropped) = q44.push(&[0.25f32; 735], 44_100);
            assert_eq!(dropped, 0);
            while q44.pop_frame(&mut frame) {
                out44 += frame.len();
                assert!(frame.iter().all(|&v| (v - 0.25).abs() < 1e-5));
            }
        }
        assert_eq!(out44 + q44.queue.len(), 16_000);

        // 16 kHz -> 48 kHz upsampling: constant stays constant and no samples drop.
        let mut qup = BusTapQueue::new(48_000);
        let mut frame48 = vec![0.0f32; 960];
        let mut out48 = 0usize;
        for _ in 0..50 {
            let (_, dropped) = qup.push(&[0.75f32; 320], 16_000);
            assert_eq!(dropped, 0);
            while qup.pop_frame(&mut frame48) {
                out48 += frame48.len();
                assert!(frame48.iter().all(|&v| (v - 0.75).abs() < 1e-5));
            }
        }
        assert_eq!(out48 + qup.queue.len(), 48_000 - 2);
    }
}
