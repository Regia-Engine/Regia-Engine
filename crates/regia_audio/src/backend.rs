// SPDX-License-Identifier: MPL-2.0
//! Output backends: the default device through kira's cpal backend, or an offline renderer for
//! headless runs and tests (`docs/specs/16-audio.md` § 1).
//!
//! The offline backend implements kira's [`Backend`] trait with a renderer whose output goes to a
//! buffer the caller reads instead of a device, so the whole mixer graph — buses, effects,
//! spatialisation, ducking — is exercised deterministically in CI. On a machine without an output
//! device (or with [`AudioSettings::headless`]) the same backend is used silently.

use std::convert::Infallible;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use kira::backend::cpal::CpalBackendSettings;
use kira::{
    AudioManager, AudioManagerSettings, Frame,
    backend::{Backend, Renderer, cpal::CpalBackend},
    clock::{ClockHandle, ClockSpeed},
    effect::{Effect, EffectBuilder},
    info::Info,
    track::MainTrackBuilder,
};

use crate::bus::{BusLayout, Buses, TrackHost};
use crate::capture_tap::{CaptureAudioBatch, CaptureTapBuilder, CaptureTapShared};
use crate::device_slot::{DeviceSlot, Opened, OutputDeviceOpens};
use crate::echo_tap::{EchoTapBatch, EchoTapBuilder, EchoTapShared};
use crate::error::AudioError;
use crate::limiter::{LimiterBuilder, LimiterShared};
use crate::settings::AudioSettings;

/// A one-shot accepted by the mixer: the metadata recorded per play, used by tests and headless
/// runs to verify what would have been heard.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayedOneShot {
    /// Number of samples in the played clip.
    pub clip_len: usize,
    /// Sample rate of the played clip, in Hz.
    pub sample_rate: u32,
    /// Position the one-shot was played at, or `None` for a non-positional play.
    pub position: Option<regia_core::math::Vec3>,
}

/// The output's sample clock: the frames it has rendered since it opened (spec 56 § 2, ADR-1882).
/// Unlike a wall clock it stops with the stream and advances exactly with what is heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleClock {
    /// Frames rendered. An output rebuilt after a suspend keeps counting from here.
    pub frames: u64,
    /// The output's sample rate in Hz.
    pub sample_rate: u32,
}

impl SampleClock {
    /// The clock in microseconds: `frames * 1_000_000 / sample_rate`, integer, rounded down.
    #[must_use]
    pub fn micros(self) -> u64 {
        let micros = u128::from(self.frames) * 1_000_000 / u128::from(self.sample_rate.max(1));
        u64::try_from(micros).unwrap_or(u64::MAX)
    }
}

/// The counter behind [`SampleClock`], shared with the effect on the audio thread.
#[derive(Debug, Default)]
pub(crate) struct OutputClock {
    frames: AtomicU64,
    sample_rate: AtomicU32,
    /// The rate the mixer was opened at (kira's `Effect::init`, before the first block), or the
    /// rate a device change moved it to; 0 before any open.
    opened_rate: AtomicU32,
}

impl OutputClock {
    fn read(&self) -> Option<SampleClock> {
        let frames = self.frames.load(Ordering::Acquire);
        let sample_rate = self.sample_rate.load(Ordering::Relaxed);
        (frames > 0 && sample_rate > 0).then_some(SampleClock { frames, sample_rate })
    }
}

/// Counts the frames of every block the main track renders. Allocation-free.
struct OutputClockEffect(Arc<OutputClock>);

impl Effect for OutputClockEffect {
    // kira calls `init` while `AudioManager::new` builds the main track, with the rate the
    // backend opened (a cpal device runs at its default config's rate, not the settings' rate).
    fn init(&mut self, sample_rate: u32, _internal_buffer_size: usize) {
        self.0.opened_rate.store(sample_rate, Ordering::Relaxed);
    }

    fn on_change_sample_rate(&mut self, sample_rate: u32) {
        self.0.opened_rate.store(sample_rate, Ordering::Relaxed);
    }

    fn process(&mut self, input: &mut [Frame], dt: f64, _info: &Info) {
        if dt > 0.0 {
            self.0
                .sample_rate
                .store((1.0 / dt).round() as u32, Ordering::Relaxed);
        }
        self.0.frames.fetch_add(input.len() as u64, Ordering::Release);
    }
}

/// Builds the counting effect for a main track.
struct OutputClockBuilder(Arc<OutputClock>);

impl EffectBuilder for OutputClockBuilder {
    type Handle = ();

    fn build(self) -> (Box<dyn Effect>, Self::Handle) {
        (Box::new(OutputClockEffect(self.0)), ())
    }
}

/// The requesting world's flame context and the blocks mixed for it since the last report
/// (ADR-10212 § 2, ADR-13707, ADR-17588).
#[derive(Default)]
struct CallbackFlame {
    context: regia_core::profiling::AtomicFlameContext,
    blocks: AtomicU64,
}

impl CallbackFlame {
    /// Opens one `audio_callback` span under the published context when blocks were mixed since
    /// the last call. Never from a device callback: a subscriber may lock and allocate.
    fn report(&self) {
        if self.blocks.swap(0, Ordering::Relaxed) == 0 {
            return;
        }
        let _flame = self.context.enter();
        let _span = tracing::info_span!(target: "regia_audio", "audio_callback").entered();
    }
}

/// Counts each mixed block for [`CallbackFlame::report`]: one atomic add in the callback.
struct AudioFlameEffect(Arc<CallbackFlame>);

impl Effect for AudioFlameEffect {
    fn process(&mut self, _input: &mut [Frame], _dt: f64, _info: &Info) {
        self.0.blocks.fetch_add(1, Ordering::Relaxed);
    }
}

/// Builds the flame-context attribution effect for a main track.
struct AudioFlameBuilder(Arc<CallbackFlame>);

impl EffectBuilder for AudioFlameBuilder {
    type Handle = ();

    fn build(self) -> (Box<dyn Effect>, Self::Handle) {
        (Box::new(AudioFlameEffect(self.0)), ())
    }
}

/// Settings of the offline backend: just the sample rate the mixer runs at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfflineSettings {
    /// Sample rate in Hz the renderer advances at.
    pub sample_rate: u32,
}

impl Default for OfflineSettings {
    fn default() -> Self {
        Self { sample_rate: 48_000 }
    }
}

/// How long the mixer took to render its blocks, as a fraction of the time those blocks play for
/// (ADR-10217 (5)): 0.25 means a block of 10 ms took 2.5 ms to mix. Above 1.0 the mixer cannot
/// keep up and the output underruns. On a device this is kira's per-callback measurement (the
/// cpal backend times each `Renderer::process`); on the offline backend
/// [`OfflineBackend::render`] times its own `process` call the same way.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixLoad {
    /// The last measured block's render time over its play time.
    pub fraction: f32,
    /// Blocks measured since the output opened (monotonic; tests and tools count it).
    pub blocks: u64,
}

impl MixLoad {
    /// [`Self::fraction`] in percent.
    #[must_use]
    pub fn percent(self) -> f64 {
        f64::from(self.fraction) * 100.0
    }
}

/// The device's last [`MixLoad`], kept across reads (kira hands each measurement out once).
#[derive(Debug, Default)]
#[cfg(not(target_arch = "wasm32"))]
struct DeviceLoad {
    fraction_bits: AtomicU32,
    blocks: AtomicU64,
}

/// A kira backend that renders into a caller-owned buffer instead of an audio device. Time only
/// advances when [`OfflineBackend::render`] is called.
pub struct OfflineBackend {
    renderer: Option<Renderer>,
    sample_rate: u32,
    load: Option<MixLoad>,
}

impl Backend for OfflineBackend {
    type Settings = OfflineSettings;
    type Error = Infallible;

    fn setup(settings: Self::Settings, _internal_buffer_size: usize) -> Result<(Self, u32), Self::Error> {
        Ok((
            Self {
                renderer: None,
                sample_rate: settings.sample_rate,
                load: None,
            },
            settings.sample_rate,
        ))
    }

    fn start(&mut self, renderer: Renderer) -> Result<(), Self::Error> {
        self.renderer = Some(renderer);
        Ok(())
    }
}

impl OfflineBackend {
    /// Renders `frames` stereo frames (interleaved left, right), advancing the mixer by
    /// `frames / sample_rate` seconds. An unstarted backend renders silence.
    pub fn render(&mut self, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames * 2];
        self.render_into(&mut out);
        out
    }

    /// [`Self::render`] into a caller-owned buffer: `out.len() / 2` stereo frames (interleaved
    /// left, right; a trailing odd sample is left as it is). An unstarted backend writes silence.
    pub fn render_into(&mut self, out: &mut [f32]) {
        let frames = out.len() / 2;
        let out = &mut out[..frames * 2];
        let Some(renderer) = self.renderer.as_mut() else {
            out.fill(0.0);
            return;
        };
        renderer.on_start_processing();
        let start = regia_core::clock::Instant::now();
        renderer.process(out, 2);
        // A zero-frame block (command processing only) plays for no time: not a measurement.
        if frames > 0 {
            let allotted = frames as f64 / f64::from(self.sample_rate.max(1));
            let fraction = (start.elapsed().as_secs_f64() / allotted) as f32;
            let blocks = self.load.map_or(0, |l| l.blocks) + 1;
            self.load = Some(MixLoad { fraction, blocks });
        }
    }

    /// The last rendered block's [`MixLoad`]; `None` before the first block with frames.
    #[must_use]
    pub fn mix_load(&self) -> Option<MixLoad> {
        self.load
    }
}

/// Where sound goes (a real output device or the offline renderer), and the master limiter
/// every output's main track runs (ADR-544). The limiter state outlives an output rebuild.
pub(crate) struct OutputBackend {
    output: Output,
    limiter: Arc<LimiterShared>,
    /// Frames the output (not a mixdown) has rendered; outlives an output rebuild.
    clock: Arc<OutputClock>,
    /// Lock-free final-mix echo reference tap on the output's main track (spec 59 § 2.7, ADR-11571).
    echo_tap: Arc<EchoTapShared>,
    /// Lock-free stereo final-mix capture tap on the output's main track (ADR-15934).
    capture_tap: Arc<CaptureTapShared>,
    /// The output a render-out mixdown set aside while its own offline mixer runs
    /// (`Audio::begin_mixdown`); `None` outside a mixdown.
    stashed: Option<Output>,
    /// The mixdown mixer's own limiter state (settings copied in): the set-aside output keeps
    /// ticking on `limiter`, and neither must count into the other's meter or block clock.
    /// `None` outside a mixdown.
    mixdown_limiter: Option<Arc<LimiterShared>>,
    /// The device's last render load (ADR-10217 (5)).
    #[cfg(not(target_arch = "wasm32"))]
    device_load: DeviceLoad,
    /// The requesting world's flame context for audio callback attribution (ADR-10212 § 2, ADR-13707).
    flame: Arc<CallbackFlame>,
    /// The engine mixes the output itself each tick ([`Self::mix_unattended`]): the offline
    /// renderer stands in for a device that did not open, and no device callback would ever
    /// advance it, so its sounds would never finish and their voices never free. False for a
    /// headless output, which its caller drives through `render_offline`.
    self_mixed: bool,
    /// Frames owed to a self-mixed output below one whole frame, carried to the next tick.
    unattended_carry: f64,
    /// Reused sample buffer of [`Self::mix_unattended`] (its samples are discarded).
    unattended_scratch: Vec<f32>,
    /// [`AudioSettings::output_sample_rate`]: the rate asked of a device when the output opens
    /// and when it re-opens after a suspend. `None` keeps the device's default configuration.
    requested_rate: Option<u32>,
}

/// The most mixing one [`OutputBackend::mix_unattended`] call renders, in seconds: after a long
/// stall sounds finish up to the excess late rather than one frame rendering seconds of audio.
const MAX_UNATTENDED_STEP_SECS: f64 = 0.25;

/// Block size of [`OutputBackend::mix_unattended`] in stereo frames, which bounds its scratch
/// buffer.
const UNATTENDED_BLOCK_FRAMES: usize = 1024;

#[cfg(test)]
thread_local! {
    /// Test fixture: a non-headless open on this thread runs an offline mixer at this rate in
    /// place of the default device, modelling a device whose own rate differs from the settings.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    pub(crate) static TEST_DEVICE_RATE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    /// Test fixture: a non-headless open on this thread finds no output device and takes the
    /// offline fallback, as on a machine without sound hardware or an audio server.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    pub(crate) static TEST_NO_DEVICE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Rates the test device stand-in supports: stereo, 8 kHz through 192 kHz.
#[cfg(test)]
const TEST_DEVICE_RANGE: (u16, u32, u32) = (2, 8_000, 192_000);

/// The rate a device output opens at.
///
/// `requested` wins when a supported range whose channel count equals `default_channels`
/// contains it. No request, a rate outside every matching range, or no range for this
/// channel count keeps `default_rate`. An empty `ranges` list is "the device advertised
/// nothing", so the request is asked for and the open may still fail over to `default_rate`.
pub(crate) fn device_rate(
    requested: Option<u32>,
    default_rate: u32,
    default_channels: u16,
    ranges: &[(u16, u32, u32)],
) -> u32 {
    let Some(rate) = requested else {
        return default_rate;
    };
    if ranges.is_empty() {
        return rate;
    }
    // An empty filtered list is "no span for this channel count", not "the device
    // advertised nothing". `accepted_output_rate` treats a truly empty list as ask.
    let spans: Vec<(u32, u32)> = ranges
        .iter()
        .filter(|&&(channels, _, _)| channels == default_channels)
        .map(|&(_, min, max)| (min, max))
        .collect();
    if spans.is_empty() {
        return default_rate;
    }
    crate::settings::accepted_output_rate(rate, &spans).unwrap_or(default_rate)
}

/// The output itself.
enum Output {
    /// The default output device through cpal. The manager sits behind a mutex (boxed to keep the
    /// enum small) because cpal's streams are `Send` but not `Sync` on every platform and
    /// resources require `Sync`; the world's `&mut` access already excludes other users, so the
    /// mutex is never contended. Empty while suspended (the stream is freed, spec § 4). The slot
    /// refuses a device whose open was overtaken by a newer request or a suspend (ADR-16810).
    Device(Box<DeviceSlot<AudioManager<CpalBackend>>>),
    /// The offline renderer, for headless runs and tests (boxed: the renderer is far larger
    /// than the device handle).
    Offline(Box<Mutex<AudioManager<OfflineBackend>>>),
}

impl OutputBackend {
    #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
    pub(crate) fn web_audio_control(&mut self) -> Option<crate::web::WebAudioControl> {
        let Output::Device(manager) = &mut self.output else {
            return None;
        };
        let mut slot = manager.lock();
        let stream = slot.device.as_mut()?.backend_mut().output_stream()?;
        let cpal::platform::StreamInner::WebAudio(stream) = stream.as_inner();
        Some(crate::web::WebAudioControl::new(stream.audio_context().clone()))
    }

    /// Models a device whose stream is closed, without opening hardware (a test fixture).
    #[cfg(test)]
    pub(crate) fn use_suspended_device_for_test(&mut self) {
        self.output = Output::Device(Box::new(DeviceSlot::closed()));
    }

    /// Opens the backend for `settings`: the offline renderer when `headless`, otherwise the
    /// default output device, falling back to the offline renderer when the device cannot be
    /// opened (no device, no audio server). Never panics and never fails.
    pub(crate) fn open(settings: &AudioSettings) -> Self {
        let limiter = Arc::new(LimiterShared::default());
        let clock = Arc::new(OutputClock::default());
        let echo_tap = Arc::new(EchoTapShared::default());
        let capture_tap = Arc::new(CaptureTapShared::default());
        let flame = Arc::<CallbackFlame>::default();
        #[cfg(test)]
        let device_stand_in = (!settings.headless)
            .then(|| TEST_DEVICE_RATE.with(std::cell::Cell::get))
            .flatten();
        #[cfg(not(test))]
        let device_stand_in: Option<u32> = None;
        #[cfg(test)]
        let no_device = TEST_NO_DEVICE.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let no_device = false;
        let mut self_mixed = false;
        let requested_rate = settings.output_sample_rate;
        let output = if settings.headless {
            tracing::debug!(target: "regia_audio", "headless: using the offline audio backend");
            Output::offline(
                settings.sample_rate,
                &limiter,
                &clock,
                &echo_tap,
                &capture_tap,
                &flame,
            )
        } else if let Some(default_rate) = device_stand_in {
            let rate = stand_in_opened_rate(requested_rate, default_rate);
            Output::offline(rate, &limiter, &clock, &echo_tap, &capture_tap, &flame)
        } else {
            let slot = DeviceSlot::closed();
            let opened = slot.open_with(|| {
                if no_device {
                    None
                } else {
                    Output::device(requested_rate, &limiter, &clock, &echo_tap, &capture_tap, &flame)
                }
            });
            if opened == Opened::Installed {
                tracing::info!(target: "regia_audio", "audio output device opened through kira");
                Output::Device(Box::new(slot))
            } else {
                tracing::warn!(
                    target: "regia_audio",
                    "no audio output device available; using the offline backend"
                );
                self_mixed = true;
                Output::offline(
                    settings.sample_rate,
                    &limiter,
                    &clock,
                    &echo_tap,
                    &capture_tap,
                    &flame,
                )
            }
        };
        Self {
            output,
            limiter,
            clock,
            echo_tap,
            capture_tap,
            stashed: None,
            mixdown_limiter: None,
            #[cfg(not(target_arch = "wasm32"))]
            device_load: DeviceLoad::default(),
            flame,
            self_mixed,
            unattended_carry: 0.0,
            unattended_scratch: Vec::new(),
            requested_rate,
        }
    }

    /// True when the engine must mix this output itself: the offline fallback for a device that
    /// did not open, outside a render-out mixdown (the take's own mixer is driven by the take).
    pub(crate) fn self_mixed(&self) -> bool {
        self.self_mixed && self.stashed.is_none()
    }

    /// Mixes `secs` of audio on a self-mixed output and discards the samples, so its sounds
    /// advance, finish and retire as they would on a device. Renders at most
    /// [`MAX_UNATTENDED_STEP_SECS`], in blocks of [`UNATTENDED_BLOCK_FRAMES`]; fractions of a
    /// frame carry over. Returns the frames rendered (0 when the output is not self-mixed).
    pub(crate) fn mix_unattended(&mut self, secs: f64) -> usize {
        if !self.self_mixed() || !secs.is_finite() || secs <= 0.0 {
            return 0;
        }
        let Output::Offline(manager) = &mut self.output else {
            return 0;
        };
        let mut guard = lock(manager);
        let backend = guard.backend_mut();
        let rate = f64::from(backend.sample_rate.max(1));
        self.unattended_carry += secs.min(MAX_UNATTENDED_STEP_SECS) * rate;
        // A negative carry is a credit from frames a caller rendered by hand (`render_offline`).
        if self.unattended_carry < 1.0 {
            return 0;
        }
        let whole = self.unattended_carry.floor();
        self.unattended_carry -= whole;
        // At most a quarter second at the rate plus a carried fraction: far inside usize.
        let frames = whole as usize;
        let mut left = frames;
        while left > 0 {
            let block = left.min(UNATTENDED_BLOCK_FRAMES);
            self.unattended_scratch.resize(block * 2, 0.0);
            backend.render_into(&mut self.unattended_scratch[..block * 2]);
            left -= block;
        }
        frames
    }

    /// Reports the blocks mixed since the last call under the context they were mixed for, then
    /// publishes the requesting world's flame context for the next ones.
    pub(crate) fn set_flame_context(&self, context: Option<regia_core::profiling::TaskFlameContext>) {
        self.flame.report();
        self.flame.context.store(context);
    }

    /// Sets the current output aside and runs a fresh offline mixer at `sample_rate` with room
    /// for `send_tracks` send tracks (a render-out mixdown). The old output keeps its stream but
    /// is fed nothing until [`Self::end_mixdown`]. `false` when a mixdown already runs.
    pub(crate) fn begin_mixdown(&mut self, sample_rate: u32, send_tracks: usize) -> bool {
        if self.stashed.is_some() {
            return false;
        }
        // A mixdown runs faster than real time and at its own rate: it does not count as output,
        // neither on the output clock nor in the output's limiter meter.
        let limiter = Arc::new(LimiterShared::default());
        limiter.set(self.limiter.get());
        limiter.set_linked(self.limiter.linked());
        // The program meter the dock or `audio.program_loudness` turned on stays on for the take
        // and measures what the take writes from its first block (KI-AU-024, ADR-10256).
        limiter.program().set_enabled(self.limiter.program().enabled());
        let mixdown = Output::offline_with(sample_rate, send_tracks, &limiter, None, None, None, &self.flame);
        self.mixdown_limiter = Some(limiter);
        self.stashed = Some(std::mem::replace(&mut self.output, mixdown));
        true
    }

    /// Drops the mixdown's mixer and puts the output set aside by [`Self::begin_mixdown`] back.
    /// `false` when no mixdown runs.
    pub(crate) fn end_mixdown(&mut self) -> bool {
        match self.stashed.take() {
            Some(output) => {
                self.output = output;
                // A meter turned on or off during the take keeps that state on the output.
                if let Some(mixdown) = self.mixdown_limiter.take() {
                    self.limiter.program().set_enabled(mixdown.program().enabled());
                }
                true
            }
            None => false,
        }
    }

    /// True while a render-out mixdown runs on its own offline mixer.
    pub(crate) fn in_mixdown(&self) -> bool {
        self.stashed.is_some()
    }

    /// The master limiter's shared state (settings and meter) of the mixer that renders now: the
    /// mixdown's during a render-out mixdown, else the output's.
    pub(crate) fn limiter(&self) -> &LimiterShared {
        self.mixdown_limiter.as_deref().unwrap_or(&self.limiter)
    }

    /// Applies new master-limiter settings to the output and, during a mixdown, to the mixdown
    /// mixer too, so the setting survives the mixdown's end.
    pub(crate) fn set_limiter(&self, limiter: Option<crate::limiter::MasterLimiter>) {
        self.limiter.set(limiter);
        if let Some(mixdown) = &self.mixdown_limiter {
            mixdown.set(limiter);
        }
    }

    /// Links or unlinks the limiter's channels on the output and, during a mixdown, on the mixdown
    /// mixer too.
    pub(crate) fn set_limiter_linked(&self, linked: bool) {
        self.limiter.set_linked(linked);
        if let Some(mixdown) = &self.mixdown_limiter {
            mixdown.set_linked(linked);
        }
    }

    /// The output device's open requests: the set-aside device's during a render-out mixdown,
    /// all zero on an output that has no device.
    pub(crate) fn device_opens(&self) -> OutputDeviceOpens {
        match self.stashed.as_ref().unwrap_or(&self.output) {
            Output::Device(manager) => manager.opens(),
            Output::Offline(_) => OutputDeviceOpens::default(),
        }
    }

    /// The active output's [`MixLoad`] (the mixdown's mixer during a render-out mixdown). `None`
    /// before the first measured block and while suspended.
    pub(crate) fn mix_load(&self) -> Option<MixLoad> {
        match &self.output {
            // The browser's cpal backend does not measure its callbacks.
            #[cfg(target_arch = "wasm32")]
            Output::Device(_) => None,
            #[cfg(not(target_arch = "wasm32"))]
            Output::Device(manager) => {
                let mut slot = manager.lock();
                let manager = slot.device.as_mut()?;
                let load = &self.device_load;
                while let Some(fraction) = manager.backend_mut().pop_cpu_usage() {
                    load.fraction_bits.store(fraction.to_bits(), Ordering::Relaxed);
                    load.blocks.fetch_add(1, Ordering::Relaxed);
                }
                let blocks = load.blocks.load(Ordering::Relaxed);
                (blocks > 0).then(|| MixLoad {
                    fraction: f32::from_bits(load.fraction_bits.load(Ordering::Relaxed)),
                    blocks,
                })
            }
            Output::Offline(manager) => lock(manager).backend_mut().mix_load(),
        }
    }

    /// The output's sample clock. `None` before its first rendered block, while suspended and
    /// during a render-out mixdown: nothing is being heard on that clock then.
    pub(crate) fn sample_clock(&self) -> Option<SampleClock> {
        if self.in_mixdown() {
            return None;
        }
        if let Output::Device(manager) = &self.output
            && manager.lock().device.is_none()
        {
            return None;
        }
        self.clock.read()
    }

    pub(crate) fn set_echo_reference_tap(&self, enabled: bool) {
        self.echo_tap.set_enabled(enabled);
    }

    pub(crate) fn echo_reference_tap_enabled(&self) -> bool {
        self.echo_tap.enabled()
    }

    pub(crate) fn echo_reference_latency_ms(&self) -> f32 {
        self.echo_tap.latency_ms()
    }

    pub(crate) fn drain_echo_reference(&self, out: &mut Vec<f32>) -> Option<EchoTapBatch> {
        if self.in_mixdown() {
            return None;
        }
        self.echo_tap.drain(out)
    }

    pub(crate) fn set_analysis_tap(&self, enabled: bool) {
        self.echo_tap.set_analysis_enabled(enabled);
    }

    pub(crate) fn analysis_tap_enabled(&self) -> bool {
        self.echo_tap.analysis_enabled()
    }

    pub(crate) fn drain_analysis_tap(&self, out: &mut Vec<f32>) -> Option<EchoTapBatch> {
        if self.in_mixdown() {
            return None;
        }
        self.echo_tap.drain_analysis(out)
    }

    pub(crate) fn set_live_capture_tap(&self, enabled: bool) {
        self.capture_tap.set_enabled(enabled);
    }

    pub(crate) fn live_capture_tap_enabled(&self) -> bool {
        self.capture_tap.enabled()
    }

    pub(crate) fn drain_live_capture_audio(&self, out: &mut Vec<f32>) -> Option<CaptureAudioBatch> {
        if self.in_mixdown() {
            return None;
        }
        self.capture_tap.drain(out)
    }

    pub(crate) fn live_capture_sample_rate(&self) -> Option<u32> {
        let tap_rate = self.capture_tap.sample_rate();
        if tap_rate > 0 {
            Some(tap_rate)
        } else {
            self.opened_sample_rate()
        }
    }

    /// The sample rate the output's mixer was opened at: the device's rate for a device output,
    /// the settings' rate offline. `None` before an output was ever opened.
    pub(crate) fn opened_sample_rate(&self) -> Option<u32> {
        let rate = self.clock.opened_rate.load(Ordering::Relaxed);
        (rate > 0).then_some(rate)
    }

    /// Models the device output moving to another rate on its own (kira's cpal backend reopens
    /// the stream on a default-device change and reports the new rate), a test fixture.
    #[cfg(test)]
    pub(crate) fn set_opened_rate_for_test(&self, rate: u32) {
        self.clock.opened_rate.store(rate, Ordering::Relaxed);
    }

    /// True when this is the offline renderer.
    pub(crate) fn is_offline(&self) -> bool {
        matches!(self.output, Output::Offline(_))
    }

    /// Frees the output stream (Android suspend, spec § 4). The offline backend keeps running so
    /// headless tests can continue; on a device all playing sounds stop with the teardown — kira
    /// does not expose the cpal stream, so the manager is dropped wholesale. During a render-out
    /// mixdown the stashed output is torn down too: the take does not need it, and a `Resumed`
    /// mid-take must not find it still streaming.
    pub(crate) fn suspend(&mut self) {
        if let Output::Device(manager) = &self.output {
            manager.close();
        }
        if let Some(Output::Device(manager)) = &self.stashed {
            manager.close();
        }
    }

    /// Re-opens the output stream after a suspend. The facade rebuilds the bus tree and then
    /// restores persistent sounds (`docs/specs/16-audio.md` § 4). A device that is already open
    /// is kept.
    pub(crate) fn resume(&mut self) -> bool {
        match &mut self.output {
            Output::Device(manager) => {
                let open = manager.lock().device.is_some();
                open || manager.open_with(|| {
                    Output::device(
                        self.requested_rate,
                        &self.limiter,
                        &self.clock,
                        &self.echo_tap,
                        &self.capture_tap,
                        &self.flame,
                    )
                }) == Opened::Installed
            }
            Output::Offline(manager) => {
                // No device callback services this mixer. Retire previously dropped tracks
                // before rebuilding, even when a host cycles output without rendering audio.
                // A zero-frame block processes commands without advancing the sample clock.
                lock(manager).backend_mut().render(0);
                true
            }
        }
    }

    /// Builds the bus tree on the active manager. `Err(UnknownBus)` while suspended.
    pub(crate) fn build_buses(
        &mut self,
        layout: &BusLayout,
        conv: &crate::bus::ConvolutionContext,
    ) -> Result<Buses, AudioError> {
        self.build_buses_tapped(layout, &[], conv)
    }

    /// [`Self::build_buses`] with render-out stem taps (`Buses::build_tapped`, ADR-1520).
    pub(crate) fn build_buses_tapped(
        &mut self,
        layout: &BusLayout,
        taps: &[(String, crate::audio::StemTap)],
        conv: &crate::bus::ConvolutionContext,
    ) -> Result<Buses, AudioError> {
        match &mut self.output {
            Output::Device(manager) => {
                let mut slot = manager.lock();
                match slot.device.as_mut() {
                    Some(manager) => {
                        Buses::build_tapped(layout, manager, taps, conv).map_err(AudioError::PlayFailed)
                    }
                    None => Err(AudioError::UnknownBus("suspended".into())),
                }
            }
            Output::Offline(manager) => {
                let mut guard = lock(manager);
                Buses::build_tapped(layout, &mut *guard, taps, conv).map_err(AudioError::PlayFailed)
            }
        }
    }

    /// Adds a ticking clock to the active manager (music bar timing). `None` while suspended.
    pub(crate) fn add_clock(&mut self, speed: ClockSpeed) -> Option<ClockHandle> {
        match &mut self.output {
            Output::Device(manager) => {
                let mut slot = manager.lock();
                slot.device.as_mut()?.add_clock(speed).ok()
            }
            Output::Offline(manager) => {
                let mut guard = lock(manager);
                guard.add_clock(speed).ok()
            }
        }
    }

    /// Drains the cpal stream errors the device backend has reported (device changes,
    /// disconnections, buffer errors). kira's cpal backend restarts the output stream itself when
    /// the default device changes or dies, keeping the renderer — and with it all playing sounds
    /// — alive (spec § 4); these errors are surfaced for logging and tooling. Empty on the
    /// offline backend.
    pub(crate) fn take_output_errors(&mut self) -> Vec<String> {
        match &mut self.output {
            #[cfg(target_arch = "wasm32")]
            Output::Device(_) => Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            Output::Device(manager) => {
                let mut slot = manager.lock();
                let Some(manager) = slot.device.as_mut() else {
                    return Vec::new();
                };
                let mut errors = Vec::new();
                while let Some(error) = manager.backend_mut().pop_error() {
                    errors.push(error.to_string());
                }
                errors
            }
            Output::Offline(_) => Vec::new(),
        }
    }

    /// Renders `frames` stereo frames from the offline backend. `Err` on the device backend.
    pub(crate) fn render_offline(&mut self, frames: usize) -> Result<Vec<f32>, AudioError> {
        match &mut self.output {
            Output::Offline(manager) => {
                let mut guard = lock(manager);
                let backend = guard.backend_mut();
                if self.self_mixed && self.stashed.is_none() {
                    // A caller that also renders the self-mixed fallback by hand (a host that drains
                    // it every frame) has advanced the mixer already: credit those frames against
                    // the tick's own mix, so the voices advance by the larger of the two and not
                    // by their sum. The credit stops at one step, so a long manual render does not
                    // silence the tick for long after.
                    let floor = -MAX_UNATTENDED_STEP_SECS * f64::from(backend.sample_rate.max(1));
                    self.unattended_carry = (self.unattended_carry - frames as f64).max(floor);
                }
                let samples = backend.render(frames);
                self.flame.report();
                Ok(samples)
            }
            Output::Device(_) => Err(AudioError::NeedsOffline),
        }
    }
}

impl Output {
    fn offline(
        sample_rate: u32,
        limiter: &Arc<LimiterShared>,
        clock: &Arc<OutputClock>,
        echo_tap: &Arc<EchoTapShared>,
        capture_tap: &Arc<CaptureTapShared>,
        flame: &Arc<CallbackFlame>,
    ) -> Self {
        Self::offline_with(
            sample_rate,
            kira::Capacities::default().send_track_capacity,
            limiter,
            Some(clock),
            Some(echo_tap),
            Some(capture_tap),
            flame,
        )
    }

    /// An offline output with room for `send_tracks` send tracks (at least kira's default).
    fn offline_with(
        sample_rate: u32,
        send_tracks: usize,
        limiter: &Arc<LimiterShared>,
        clock: Option<&Arc<OutputClock>>,
        echo_tap: Option<&Arc<EchoTapShared>>,
        capture_tap: Option<&Arc<CaptureTapShared>>,
        flame: &Arc<CallbackFlame>,
    ) -> Self {
        let defaults = kira::Capacities::default();
        let manager = match AudioManager::<OfflineBackend>::new(AudioManagerSettings {
            backend_settings: OfflineSettings { sample_rate },
            main_track_builder: main_track(limiter, clock, echo_tap, capture_tap, flame),
            capacities: kira::Capacities {
                send_track_capacity: send_tracks.max(defaults.send_track_capacity),
                ..defaults
            },
            ..AudioManagerSettings::default()
        }) {
            Ok(manager) => manager,
            Err(err) => match err {},
        };
        Self::Offline(Box::new(Mutex::new(manager)))
    }

    /// The default device's manager, asking for `requested` Hz when set. A stream that will not
    /// open at the requested rate is opened again on the device's default config.
    fn device(
        requested: Option<u32>,
        limiter: &Arc<LimiterShared>,
        clock: &Arc<OutputClock>,
        echo_tap: &Arc<EchoTapShared>,
        capture_tap: &Arc<CaptureTapShared>,
        flame: &Arc<CallbackFlame>,
    ) -> Option<AudioManager<CpalBackend>> {
        let open = |backend_settings| {
            AudioManager::<CpalBackend>::new(AudioManagerSettings {
                backend_settings,
                main_track_builder: main_track(
                    limiter,
                    Some(clock),
                    Some(echo_tap),
                    Some(capture_tap),
                    flame,
                ),
                ..AudioManagerSettings::default()
            })
        };
        if let Some(rate) = requested {
            match open(device_settings(Some(rate))) {
                Ok(manager) => return Some(manager),
                Err(err) => tracing::warn!(
                    target: "regia_audio",
                    "the output stream did not open at the requested {rate} Hz ({err}); using the device's default rate"
                ),
            }
        }
        open(device_settings(None)).ok()
    }
}

/// The stand-in device's opened rate: the request when it sits in [`TEST_DEVICE_RANGE`], the
/// stand-in's own rate otherwise. Non-test builds never take this branch.
fn stand_in_opened_rate(requested: Option<u32>, default_rate: u32) -> u32 {
    #[cfg(test)]
    {
        device_rate(requested, default_rate, 2, &[TEST_DEVICE_RANGE])
    }
    #[cfg(not(test))]
    {
        let _ = requested;
        default_rate
    }
}

/// The device backend settings: cpal's default config everywhere except the browser, with the
/// platform stream-thread init hook where present.
#[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
fn device_settings(requested: Option<u32>) -> CpalBackendSettings {
    let defaults = CpalBackendSettings {
        stream_thread_init: crate::platform::stream_thread_init(),
        ..CpalBackendSettings::default()
    };
    let Some(rate) = requested else {
        return defaults;
    };
    match device_config_at(rate) {
        Some((device, config)) => CpalBackendSettings {
            device: Some(device),
            config: Some(config),
            ..defaults
        },
        None => {
            tracing::warn!(
                target: "regia_audio",
                "the default output device does not list {rate} Hz; using its default rate"
            );
            defaults
        }
    }
}

/// The default output device and its default stream config moved to `rate`, when the device
/// supports `rate` (see [`device_rate`]).
#[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
fn device_config_at(rate: u32) -> Option<(cpal::Device, cpal::StreamConfig)> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let device = cpal::default_host().default_output_device()?;
    let default = device.default_output_config().ok()?;
    let ranges: Vec<(u16, u32, u32)> = device.supported_output_configs().ok()?.map(hz_range).collect();
    let default_rate = default.sample_rate();
    if device_rate(Some(rate), default_rate, default.channels(), &ranges) != rate {
        return None;
    }
    let mut config = default.config();
    config.sample_rate = rate;
    Some((device, config))
}

/// `(channels, min_hz, max_hz)` of one cpal output range.
#[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
fn hz_range(range: cpal::SupportedStreamConfigRange) -> (u16, u32, u32) {
    (range.channels(), range.min_sample_rate(), range.max_sample_rate())
}

/// The browser output at the browser's own sample rate (spec 141 § 6, ADR-11330). cpal's
/// webaudio default config always asks for 48 kHz, which makes the page resample when the
/// browser runs at another rate (44.1 kHz on many machines). A short-lived probe context reports
/// the browser's rate; cpal's default config keeps its channel count and buffer size. Any
/// failure falls back to cpal's default config.
#[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
fn device_settings(requested: Option<u32>) -> CpalBackendSettings {
    use cpal::traits::{DeviceTrait, HostTrait};
    let Some(device) = cpal::default_host().default_output_device() else {
        return CpalBackendSettings::default();
    };
    let Ok(default) = device.default_output_config() else {
        return CpalBackendSettings::default();
    };
    let Some(browser_rate) = browser_sample_rate().or_else(|| {
        // No probe: keep cpal's default config, which is what an unconfigured backend asks for.
        requested.is_none().then(|| default.sample_rate())
    }) else {
        return CpalBackendSettings::default();
    };
    // cpal's webaudio accepts 3 kHz to 768 kHz. A request inside that span replaces the browser rate.
    let channels = default.channels();
    let rate = device_rate(requested, browser_rate, channels, &[(channels, 3_000, 768_000)]);
    let mut config = default.config();
    config.sample_rate = rate;
    CpalBackendSettings {
        device: Some(device),
        config: Some(config),
        ..CpalBackendSettings::default()
    }
}

/// The browser's native output rate from a probe `AudioContext`, closed again right away.
#[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
fn browser_sample_rate() -> Option<u32> {
    let probe = web_sys::AudioContext::new().ok()?;
    let rate = probe.sample_rate();
    let _ = probe.close();
    // cpal's webaudio accepts 3 kHz to 768 kHz; anything else keeps the default config.
    (rate.is_finite() && (3_000.0..=768_000.0).contains(&rate)).then(|| rate.round() as u32)
}

/// kira's main track with the master limiter, sample clock, optional final-mix echo tap, and
/// flame-context attribution: everything the mixer outputs passes through it before kira's final
/// clamp.
fn main_track(
    limiter: &Arc<LimiterShared>,
    clock: Option<&Arc<OutputClock>>,
    echo_tap: Option<&Arc<EchoTapShared>>,
    capture_tap: Option<&Arc<CaptureTapShared>>,
    flame: &Arc<CallbackFlame>,
) -> MainTrackBuilder {
    let builder = MainTrackBuilder::new()
        .with_effect(AudioFlameBuilder(Arc::clone(flame)))
        .with_effect(LimiterBuilder(Arc::clone(limiter)));
    let builder = match clock {
        Some(clock) => builder.with_effect(OutputClockBuilder(Arc::clone(clock))),
        None => builder,
    };
    let builder = match echo_tap {
        Some(tap) => builder.with_effect(EchoTapBuilder(Arc::clone(tap))),
        None => builder,
    };
    match capture_tap {
        Some(tap) => builder.with_effect(CaptureTapBuilder(Arc::clone(tap))),
        None => builder,
    }
}

impl<B: kira::backend::Backend> TrackHost for AudioManager<B> {
    fn add_sub_track(
        &mut self,
        builder: kira::track::TrackBuilder,
    ) -> Result<kira::track::TrackHandle, kira::ResourceLimitReached> {
        AudioManager::add_sub_track(self, builder)
    }

    fn add_send_track(
        &mut self,
        builder: kira::track::SendTrackBuilder,
    ) -> Result<kira::track::SendTrackHandle, kira::ResourceLimitReached> {
        AudioManager::add_send_track(self, builder)
    }
}

/// Number of device output streams that are still alive in this process, including streams whose
/// owner was already dropped and that are still being torn down.
///
/// Every suspend closes the output stream and every resume opens a new one, so after a
/// suspend/resume cycle this returns to the value it had before the cycle. A higher value means
/// closed streams (and their OS audio units and mixer buffers) outlive their owner. Always 0 on
/// the web, where the browser owns the stream.
#[must_use]
pub fn live_output_streams() -> usize {
    #[cfg(not(target_arch = "wasm32"))]
    {
        kira::backend::cpal::live_stream_threads()
    }
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
}

/// Locks an output-manager mutex, recovering from poisoning: a panic on another thread leaves the
/// mixer safe to use (all state is behind atomics or owned by the audio thread).
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_offline_on_a_device_backend_needs_offline() {
        // A suspended device backend (no stream) needs no audio hardware.
        let mut backend = OutputBackend {
            output: Output::Device(Box::new(DeviceSlot::closed())),
            limiter: Arc::new(crate::limiter::LimiterShared::default()),
            clock: Arc::default(),
            echo_tap: Arc::default(),
            capture_tap: Arc::default(),
            stashed: None,
            mixdown_limiter: None,
            #[cfg(not(target_arch = "wasm32"))]
            device_load: DeviceLoad::default(),
            flame: Arc::default(),
            self_mixed: false,
            unattended_carry: 0.0,
            unattended_scratch: Vec::new(),
            requested_rate: None,
        };
        assert_eq!(backend.render_offline(1), Err(AudioError::NeedsOffline));
    }

    #[test]
    fn the_sample_clock_counts_rendered_frames_and_skips_mixdowns() {
        let settings = AudioSettings {
            headless: true,
            sample_rate: 44_100,
            ..AudioSettings::default()
        };
        let mut backend = OutputBackend::open(&settings);
        assert_eq!(backend.sample_clock(), None, "nothing rendered yet");
        assert!(backend.render_offline(441).is_ok());
        let clock = backend.sample_clock().expect("rendered");
        assert_eq!((clock.frames, clock.sample_rate), (441, 44_100));
        assert_eq!(clock.micros(), 10_000);
        assert!(backend.begin_mixdown(48_000, 1));
        assert!(backend.render_offline(4_800).is_ok());
        assert_eq!(
            backend.sample_clock(),
            None,
            "a mixdown is not on the output's clock"
        );
        assert!(backend.end_mixdown());
        assert_eq!(
            backend.sample_clock(),
            Some(clock),
            "mixdown frames were not counted"
        );
    }

    /// A mixer opened through kira's mock backend at 44.1 kHz reports 44.1 kHz, whatever rate
    /// the settings asked for: the rate comes from the backend, not from `AudioSettings`.
    #[test]
    fn the_opened_rate_is_the_backend_rate() {
        use kira::backend::mock::{MockBackend, MockBackendSettings};
        let limiter = Arc::new(LimiterShared::default());
        let clock = Arc::new(OutputClock::default());
        let flame = Arc::<CallbackFlame>::default();
        let mut manager = AudioManager::<MockBackend>::new(AudioManagerSettings {
            backend_settings: MockBackendSettings { sample_rate: 44_100 },
            main_track_builder: main_track(&limiter, Some(&clock), None, None, &flame),
            ..AudioManagerSettings::default()
        })
        .expect("mock backend");
        assert_eq!(clock.opened_rate.load(Ordering::Relaxed), 44_100);
        manager.backend_mut().set_sample_rate(32_000);
        assert_eq!(
            clock.opened_rate.load(Ordering::Relaxed),
            32_000,
            "a device rate change follows"
        );
    }

    #[test]
    fn a_suspended_output_has_no_sample_clock() {
        let backend = OutputBackend {
            output: Output::Device(Box::new(DeviceSlot::closed())),
            limiter: Arc::new(crate::limiter::LimiterShared::default()),
            clock: Arc::new(OutputClock {
                frames: AtomicU64::new(96),
                sample_rate: AtomicU32::new(48_000),
                opened_rate: AtomicU32::new(48_000),
            }),
            echo_tap: Arc::default(),
            capture_tap: Arc::default(),
            stashed: None,
            mixdown_limiter: None,
            #[cfg(not(target_arch = "wasm32"))]
            device_load: DeviceLoad::default(),
            flame: Arc::default(),
            self_mixed: false,
            unattended_carry: 0.0,
            unattended_scratch: Vec::new(),
            requested_rate: None,
        };
        assert_eq!(backend.sample_clock(), None);
    }

    /// ADR-10217 (5): every offline block with frames is one measurement (its render time over
    /// its play time); a zero-frame block is none; a suspended device reports nothing.
    #[test]
    fn the_offline_mixer_measures_each_block_it_renders() {
        let settings = AudioSettings {
            headless: true,
            ..AudioSettings::default()
        };
        let mut backend = OutputBackend::open(&settings);
        assert_eq!(backend.mix_load(), None, "nothing rendered yet");
        backend.render_offline(0).expect("offline");
        assert_eq!(backend.mix_load(), None, "a zero-frame block is not measured");
        for _ in 0..3 {
            backend.render_offline(480).expect("offline");
        }
        let load = backend.mix_load().expect("measured");
        assert_eq!(load.blocks, 3);
        assert!(load.fraction.is_finite() && load.fraction >= 0.0, "{load:?}");
        assert!((load.percent() - f64::from(load.fraction) * 100.0).abs() < 1e-9);
        let suspended = OutputBackend {
            output: Output::Device(Box::new(DeviceSlot::closed())),
            limiter: Arc::new(crate::limiter::LimiterShared::default()),
            clock: Arc::default(),
            echo_tap: Arc::default(),
            capture_tap: Arc::default(),
            stashed: None,
            mixdown_limiter: None,
            #[cfg(not(target_arch = "wasm32"))]
            device_load: DeviceLoad::default(),
            flame: Arc::default(),
            self_mixed: false,
            unattended_carry: 0.0,
            unattended_scratch: Vec::new(),
            requested_rate: None,
        };
        assert_eq!(suspended.mix_load(), None);
    }

    #[test]
    fn sample_clock_micros_round_down_and_do_not_overflow() {
        let clock = |frames, sample_rate| SampleClock { frames, sample_rate };
        assert_eq!(clock(1, 48_000).micros(), 20);
        assert_eq!(clock(u64::MAX, 48_000).micros(), u64::MAX);
        assert_eq!(clock(5, 0).micros(), 5_000_000, "a zero rate cannot divide");
    }

    #[test]
    fn a_mixdown_sets_a_device_output_aside_and_puts_it_back() {
        let mut backend = OutputBackend {
            output: Output::Device(Box::new(DeviceSlot::closed())),
            limiter: Arc::new(crate::limiter::LimiterShared::default()),
            clock: Arc::default(),
            echo_tap: Arc::default(),
            capture_tap: Arc::default(),
            stashed: None,
            mixdown_limiter: None,
            #[cfg(not(target_arch = "wasm32"))]
            device_load: DeviceLoad::default(),
            flame: Arc::default(),
            self_mixed: false,
            unattended_carry: 0.0,
            unattended_scratch: Vec::new(),
            requested_rate: None,
        };
        assert!(!backend.end_mixdown(), "nothing to end");
        assert!(backend.begin_mixdown(44_100, 20));
        assert!(backend.in_mixdown() && backend.is_offline());
        assert!(!backend.begin_mixdown(48_000, 1), "one mixdown at a time");
        assert_eq!(backend.render_offline(3).map(|out| out.len()), Ok(6));
        assert!(backend.end_mixdown());
        assert!(
            !backend.in_mixdown() && !backend.is_offline(),
            "the device is back"
        );
        assert_eq!(backend.render_offline(1), Err(AudioError::NeedsOffline));
    }

    #[test]
    fn device_rate_keeps_a_supported_request_and_falls_back() {
        let stereo = [(2u16, 8_000u32, 192_000u32)];
        assert_eq!(device_rate(None, 48_000, 2, &stereo), 48_000);
        assert_eq!(device_rate(Some(44_100), 48_000, 2, &stereo), 44_100);
        assert_eq!(device_rate(Some(4_000), 48_000, 2, &stereo), 48_000);
        assert_eq!(device_rate(Some(0), 48_000, 2, &stereo), 48_000);
        assert_eq!(device_rate(Some(44_100), 48_000, 2, &[]), 44_100);
        assert_eq!(
            device_rate(Some(44_100), 48_000, 1, &stereo),
            48_000,
            "no span for this channel count"
        );
    }

    /// Counts the spans named `audio_callback` that open while it is the thread's subscriber.
    #[derive(Clone, Default)]
    struct CallbackSpans(Arc<AtomicU64>);

    impl tracing::Subscriber for CallbackSpans {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            if span.metadata().name() == "audio_callback" {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// A subscriber may lock and allocate, so the device's callback opens no span: the blocks it
    /// mixed are reported by the thread that drives the backend, once per publish.
    #[test]
    fn the_device_callback_opens_no_span() {
        use kira::backend::mock::{MockBackend, MockBackendSettings};
        let spans = CallbackSpans::default();
        let count = || spans.0.load(Ordering::Relaxed);
        tracing::subscriber::with_default(spans.clone(), || {
            let limiter = Arc::new(LimiterShared::default());
            let mut backend = OutputBackend::open(&AudioSettings {
                headless: true,
                ..AudioSettings::default()
            });
            let mut manager = AudioManager::<MockBackend>::new(AudioManagerSettings {
                backend_settings: MockBackendSettings { sample_rate: 48_000 },
                main_track_builder: main_track(&limiter, None, None, None, &backend.flame),
                ..AudioManagerSettings::default()
            })
            .expect("mock backend");
            for _ in 0..3 {
                manager.backend_mut().on_start_processing();
                manager.backend_mut().process();
            }
            assert_eq!(count(), 0, "the callback opened a span");
            backend.set_flame_context(None);
            assert_eq!(count(), 1, "the mixed blocks are reported off the callback");
            backend.set_flame_context(None);
            assert_eq!(count(), 1, "nothing was mixed since");
            assert!(backend.render_offline(256).is_ok());
            assert_eq!(count(), 2, "an offline render reports its own blocks");
        });
    }
}
