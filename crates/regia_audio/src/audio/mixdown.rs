// SPDX-License-Identifier: MPL-2.0
//! Render-out mixdown (ADR-1520): the mixer rendered offline, block by block, on a caller's clock.
//!
//! [`Audio::begin_mixdown`] sets the current output aside (a device stream or the headless
//! renderer) and runs a fresh offline kira mixer at the requested sample rate, with the bus tree
//! rebuilt on it and the host's bus state (volumes, mutes, snapshot filters) re-applied, as an
//! output resume does. From then on the mixer only advances when [`Audio::render_mixdown`] is
//! called, by exactly the frames asked for, so a caller that derives those counts from a fixed
//! game clock gets the same samples on every run.
//!
//! Stems are taps on named buses. A regular bus is tapped after its fader: it gets a 0 dB send
//! into a send track of its own whose last effect copies the block and whose volume is silence,
//! so nothing of the tap reaches the mix (the mix is the same with and without stems, bit for
//! bit). kira applies a track's volume after its effects and feeds its sends after its volume, and
//! processes every sub-track before any send track in each block, so the tap is sample-aligned
//! with the mix. A send bus (no fader) is tapped at the end of its own effect chain.
//!
//! The cue picker restarts from its seed when a mixdown begins, so the random cue picks of a job do
//! not depend on how many cues the game played before it.
//!
//! [`Audio::end_mixdown`] drops the mixdown mixer, puts the old output back and rebuilds the bus
//! tree on it. Sounds playing when a mixdown begins or ends are not carried over (the same rule
//! as an output resume, `docs/specs/16-audio.md` § 4): autoplaying emitters restart on the next
//! sync, one-shots and music do not.
//!
//! Ambience is restarted on the job's clock instead (ADR-14742, [`MixdownAmbience`]): from
//! [`Audio::begin_mixdown`] the ambience bed and the `.ambience.ron` files start no voice and do
//! not advance, so the pre-roll blocks hold none of them; [`Audio::release_mixdown_ambience`]
//! (the caller's "frame 0 is next") restarts the files from their seeds at clock 0 and lets every
//! bed layer start from its first sample at its settled level, in the first block rendered after
//! it. A snapshot of the live voices cannot be carried across the mixer swap, and their phase and
//! level would depend on how long the game ran before the job, so the take would not repeat.

use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};

use kira::{
    Frame,
    effect::{Effect, EffectBuilder},
    info::Info,
};

use super::Audio;
use crate::error::AudioError;
use crate::rt_handoff::{self, fade_frames};

/// Sample rates a mixdown may run at, Hz.
pub const MIXDOWN_SAMPLE_RATES: RangeInclusive<u32> = 8_000..=192_000;

/// Most stems one mixdown may tap.
pub const MAX_MIXDOWN_STEMS: usize = 32;

/// What a render-out mixdown records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MixdownSettings {
    /// Sample rate the mixdown mixer runs at, Hz ([`MIXDOWN_SAMPLE_RATES`]).
    pub sample_rate: u32,
    /// Buses (regular or send) to record separately, in the order the blocks return them.
    pub stems: Vec<String>,
}

impl Default for MixdownSettings {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            stems: Vec::new(),
        }
    }
}

/// One rendered block of a mixdown: interleaved stereo `f32` (left, right), `frames * 2` samples
/// each.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MixdownBlock {
    /// The master output: every bus and send bus after the master limiter.
    pub mix: Vec<f32>,
    /// One block per [`MixdownSettings::stems`] entry, in that order.
    pub stems: Vec<Vec<f32>>,
}

/// Samples a stem tap shares with its effect.
struct StemShared {
    /// Frames copied from the mix. The callback only `try_lock`s this.
    samples: Mutex<Vec<Frame>>,
    /// A fade written when `samples` is busy, so the take is not a hard cut.
    fade: Mutex<Vec<Frame>>,
    last_left: AtomicU32,
    last_right: AtomicU32,
}

/// A stem tap: an effect that copies every block it sees into a shared buffer.
///
/// The copy try-locks. A busy buffer leaves the mix untouched and records a fade from the last
/// good frame instead of waiting.
#[derive(Clone)]
pub(crate) struct StemTap(Arc<StemShared>);

impl Default for StemTap {
    fn default() -> Self {
        Self(Arc::new(StemShared::new()))
    }
}

impl StemShared {
    fn new() -> Self {
        let samples = Mutex::new(Vec::new());
        let fade = Mutex::new(Vec::new());
        drop(lock_mutex(&samples));
        drop(lock_mutex(&fade));
        Self {
            samples,
            fade,
            last_left: AtomicU32::new(0),
            last_right: AtomicU32::new(0),
        }
    }

    fn last(&self) -> Frame {
        Frame {
            left: f32::from_bits(self.last_left.load(Ordering::Relaxed)),
            right: f32::from_bits(self.last_right.load(Ordering::Relaxed)),
        }
    }

    fn store_last(&self, frame: Frame) {
        self.last_left.store(frame.left.to_bits(), Ordering::Relaxed);
        self.last_right.store(frame.right.to_bits(), Ordering::Relaxed);
    }

    /// Clears both buffers and reserves `frames` on the caller, then drops the guards.
    fn prepare(&self, frames: usize) {
        {
            let mut samples = lock_mutex(&self.samples);
            samples.clear();
            samples.reserve(frames);
        }
        {
            let mut fade = lock_mutex(&self.fade);
            fade.clear();
            fade.reserve(frames);
        }
    }

    fn store_input(&self, buf: &mut Vec<Frame>, input: &[Frame]) {
        let room = buf.capacity().saturating_sub(buf.len());
        let n = input.len().min(room);
        if n > 0 {
            buf.extend_from_slice(&input[..n]);
            self.store_last(input[n - 1]);
        }
        if n < input.len() {
            rt_handoff::note_miss();
            rt_handoff::note_fade();
            self.write_fade(input.len() - n);
        }
    }

    fn write_fade(&self, frames: usize) {
        let from = self.last();
        let end = match self.fade.try_lock() {
            Ok(mut buf) => paint_fade(&mut buf, from, frames),
            Err(TryLockError::Poisoned(poisoned)) => paint_fade(&mut poisoned.into_inner(), from, frames),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(end) = end {
            self.store_last(end);
        }
    }

    fn on_block(&self, input: &[Frame]) {
        match self.samples.try_lock() {
            Ok(mut buf) => self.store_input(&mut buf, input),
            Err(TryLockError::Poisoned(poisoned)) => self.store_input(&mut poisoned.into_inner(), input),
            Err(TryLockError::WouldBlock) => {
                rt_handoff::note_miss();
                rt_handoff::note_fade();
                self.write_fade(input.len());
            }
        }
    }
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn take_vec(mutex: &Mutex<Vec<Frame>>) -> Vec<Frame> {
    let mut guard = lock_mutex(mutex);
    let mut empty = Vec::with_capacity(guard.capacity());
    std::mem::swap(&mut *guard, &mut empty);
    empty
}

/// Appends a fade of `frames` when the buffer has room. Does not allocate.
fn paint_fade(buf: &mut Vec<Frame>, from: Frame, frames: usize) -> Option<Frame> {
    if frames == 0 {
        return Some(from);
    }
    let start = buf.len();
    let end = start.saturating_add(frames);
    if end > buf.capacity() {
        return None;
    }
    buf.resize(end, Frame::ZERO);
    Some(fade_frames(from, &mut buf[start..end]))
}

impl StemTap {
    /// Reserves the tap for the next `frames` and drops the locks before the mixer runs.
    fn prepare(&self, frames: usize) {
        self.0.prepare(frames);
    }

    /// Takes what the tap heard since the last take, as exactly `frames` interleaved stereo
    /// frames (silence pads a short take; a long one is cut). A fade recorded on a miss follows
    /// the copied frames.
    fn take_interleaved(&self, frames: usize) -> Vec<f32> {
        let heard = take_vec(&self.0.samples);
        let faded = take_vec(&self.0.fade);
        let mut out = Vec::with_capacity(frames * 2);
        for frame in heard.iter().chain(faded.iter()).take(frames) {
            out.push(frame.left);
            out.push(frame.right);
        }
        out.resize(frames * 2, 0.0);
        out
    }

    /// Holds the sample buffer. The effect's callback returns while this guard lives.
    #[cfg(test)]
    fn lock_samples(&self) -> std::sync::MutexGuard<'_, Vec<Frame>> {
        lock_mutex(&self.0.samples)
    }

    /// A copy of the fade recorded for a missed block.
    #[cfg(test)]
    fn copy_fade(&self) -> Vec<Frame> {
        lock_mutex(&self.0.fade).clone()
    }
}

impl EffectBuilder for StemTap {
    type Handle = ();

    fn build(self) -> (Box<dyn Effect>, Self::Handle) {
        (Box::new(StemTapEffect(self.0)), ())
    }
}

/// The kira side of a [`StemTap`]. The callback try-locks the shared buffer. A miss records a
/// fade and does not change the mix.
struct StemTapEffect(Arc<StemShared>);

impl Effect for StemTapEffect {
    fn process(&mut self, input: &mut [Frame], _dt: f64, _info: &Info) {
        self.0.on_block(input);
    }
}

/// Where a mixdown's ambience stands (ADR-14742), read with [`Audio::mixdown_ambience`].
///
/// The ambience bed ([`crate::AmbienceBed`]) and the `.ambience.ron` files are not carried into a
/// mixdown from the live run: their phase and level would depend on how long the game ran before
/// it, so the take would not repeat. [`Audio::begin_mixdown`] moves to [`Self::Held`], in which
/// they start no voice and their clocks stand still, so the pre-roll blocks hold none of them.
/// [`Audio::release_mixdown_ambience`] (the caller's "frame 0 is next") restarts every file from
/// its seed at clock 0 and moves to [`Self::Restart`], in which every missing bed voice starts from
/// its first sample at its settled level. The next [`Audio::render_mixdown`] block (frame 0) and
/// [`Audio::end_mixdown`] move back to [`Self::Live`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MixdownAmbience {
    /// No mixdown holds the ambience: the bed and the ambience files play as usual.
    #[default]
    Live,
    /// A mixdown began and its frame 0 is not next yet: no ambience voice starts and the bed
    /// levels and the files' clocks stand still.
    Held,
    /// Frame 0 is next: missing ambience voices start from their first sample at their settled
    /// level, until the next [`Audio::render_mixdown`] renders frame 0's block.
    Restart,
}

/// A running mixdown.
pub(super) struct MixdownState {
    settings: MixdownSettings,
    taps: Vec<StemTap>,
}

impl Audio {
    /// Starts a render-out mixdown (see the module docs): validates `settings`, sets the current
    /// output aside and rebuilds the buses on a fresh offline mixer with the stem taps. Every
    /// voice playing now ends. `Err` (and nothing changes) when a mixdown already runs, the rate
    /// is outside [`MIXDOWN_SAMPLE_RATES`], a stem names no bus, or a stem is listed twice. A
    /// suspended output does not refuse it; it stays suspended through the take. The ambience is
    /// held ([`MixdownAmbience::Held`]) until [`Audio::release_mixdown_ambience`].
    pub fn begin_mixdown(&mut self, settings: &MixdownSettings) -> Result<(), AudioError> {
        self.check_mixdown(settings)?;
        let taps: Vec<(String, StemTap)> = settings
            .stems
            .iter()
            .map(|bus| (bus.clone(), StemTap::default()))
            .collect();
        self.release_voices();
        // + 1: the hidden zone-IR send bus (ADR-2721).
        let send_tracks = self.bus_layout.send_buses.len() + taps.len() + 1;
        if !self.backend.begin_mixdown(settings.sample_rate, send_tracks) {
            return Err(AudioError::Invalid("a mixdown is already running".into()));
        }
        let conv = self.convolution_context(settings.sample_rate);
        match self.backend.build_buses_tapped(&self.bus_layout, &taps, &conv) {
            Ok(buses) => {
                self.buses = buses;
                self.mixdown_generation = self.mixdown_generation.wrapping_add(1);
            }
            Err(error) => {
                self.backend.end_mixdown();
                self.rebuild_after_output_swap();
                return Err(error);
            }
        }
        self.reapply_bus_state();
        self.reset_emitters_after_rebuild();
        self.streams.set_sample_rate(settings.sample_rate);
        // Cue variation in the job does not depend on how many cues played before it.
        self.rng = regia_core::math::Rng::new(super::CUE_SEED);
        // This frame's `Time::delta` was measured on the wall clock before the job took the clock,
        // so it must not enter the cue and music clocks the job's mix reads.
        self.skip_next_tick = true;
        self.mixdown = Some(MixdownState {
            settings: settings.clone(),
            taps: taps.into_iter().map(|(_, tap)| tap).collect(),
        });
        self.mixdown_ambience = MixdownAmbience::Held;
        tracing::debug!(
            target: "regia_audio",
            sample_rate = settings.sample_rate,
            stems = settings.stems.len(),
            "render-out mixdown started"
        );
        Ok(())
    }

    /// Checks `settings` as [`Audio::begin_mixdown`] would, without changing anything.
    pub fn check_mixdown(&self, settings: &MixdownSettings) -> Result<(), AudioError> {
        if self.mixdown.is_some() || self.backend.in_mixdown() {
            return Err(AudioError::Invalid("a mixdown is already running".into()));
        }
        // A suspended output does not refuse a take: the mixdown renders on its own offline
        // mixer, a resume that arrives mid-take is deferred to `end_mixdown`, and `end_mixdown`
        // keeps a still-suspended output torn down (the app suspends whenever every window is
        // hidden and on a slow software adapter, where render-out jobs still run).
        validate_mixdown(settings, &self.bus_layout)
    }

    /// Renders the next `frames` stereo frames of the running mixdown: the master output and every
    /// stem. `Err` when no mixdown runs.
    pub fn render_mixdown(&mut self, frames: usize) -> Result<MixdownBlock, AudioError> {
        let Some(state) = self.mixdown.as_ref() else {
            return Err(AudioError::Invalid("no mixdown is running".into()));
        };
        let taps = state.taps.clone();
        // Reserve on this thread and drop the guards before the mixer runs, so the tap's
        // try-lock can take the buffer. Anything rendered since the last block is cleared here.
        for tap in &taps {
            tap.prepare(frames);
        }
        let mix = self.render_offline(frames)?;
        let stems = taps.iter().map(|tap| tap.take_interleaved(frames)).collect();
        // The restarted ambience voices started at this block's first sample.
        if self.mixdown_ambience == MixdownAmbience::Restart {
            self.mixdown_ambience = MixdownAmbience::Live;
        }
        Ok(MixdownBlock { mix, stems })
    }

    /// Ends the running mixdown's ambience hold: frame 0's block is the next one
    /// [`Audio::render_mixdown`] renders (ADR-14742). Every playing `.ambience.ron` restarts from
    /// its seed at clock 0 with its bed at its settled level, and until that block is rendered the
    /// ambience systems start each missing bed voice from its first sample at its settled level.
    /// Returns `false` (and changes nothing) when no mixdown runs or its ambience was already
    /// released.
    pub fn release_mixdown_ambience(&mut self) -> bool {
        if self.mixdown.is_none() || self.mixdown_ambience != MixdownAmbience::Held {
            return false;
        }
        self.restart_ambience_files();
        self.mixdown_ambience = MixdownAmbience::Restart;
        true
    }

    /// Where the running mixdown's ambience stands ([`MixdownAmbience::Live`] without a mixdown).
    pub fn mixdown_ambience(&self) -> MixdownAmbience {
        self.mixdown_ambience
    }

    /// Ends the running mixdown: drops its mixer, puts the output it set aside back and rebuilds
    /// the buses there. Every voice playing now ends. Returns `false` when no mixdown ran.
    ///
    /// Suspended mid-take, the restored output stays torn down (`output_suspended()` keeps
    /// telling the truth) and a resume that arrived during the take applies here; the next
    /// [`Audio::resume_output`] otherwise rebuilds the buses.
    pub fn end_mixdown(&mut self) -> bool {
        self.skip_next_tick = false;
        self.mixdown_ambience = MixdownAmbience::Live;
        if self.mixdown.take().is_none() {
            return false;
        }
        self.release_voices();
        self.backend.end_mixdown();
        if self.suspended {
            // The take stashed a (now torn-down) suspended output: restoring it live would
            // leave `output_suspended()` true against a running stream, and the next resume
            // would rebuild what was never closed. Keep it torn down.
            self.backend.suspend();
        }
        let deferred = std::mem::take(&mut self.resume_after_mixdown) && self.suspended;
        if deferred {
            if !self.resume_output() {
                tracing::warn!(
                    target: "regia_audio",
                    "the resume deferred by a mixdown could not re-open the output; the next resume retries"
                );
            }
        } else if !self.suspended {
            self.rebuild_after_output_swap();
        }
        self.streams.set_sample_rate(self.output_sample_rate);
        tracing::debug!(target: "regia_audio", "render-out mixdown ended");
        true
    }

    /// The running mixdown's settings, or `None`.
    pub fn mixdown(&self) -> Option<&MixdownSettings> {
        self.mixdown.as_ref().map(|state| &state.settings)
    }

    /// True while a render-out mixdown runs.
    pub fn mixdown_active(&self) -> bool {
        self.mixdown.is_some()
    }

    /// Rebuilds the bus tree on the output now in place and re-applies the host's bus state.
    fn rebuild_after_output_swap(&mut self) {
        let conv = self.convolution_context(self.output_sample_rate);
        match self.backend.build_buses(&self.bus_layout, &conv) {
            Ok(buses) => {
                self.buses = buses;
                self.mixdown_generation = self.mixdown_generation.wrapping_add(1);
            }
            Err(error) => tracing::error!(target: "regia_audio", "bus rebuild failed: {error}"),
        }
        self.reapply_bus_state();
        self.reset_emitters_after_rebuild();
    }
}

/// Checks `settings` against the bus `layout`.
fn validate_mixdown(settings: &MixdownSettings, layout: &crate::bus::BusLayout) -> Result<(), AudioError> {
    if !MIXDOWN_SAMPLE_RATES.contains(&settings.sample_rate) {
        return Err(AudioError::Invalid(format!(
            "mixdown sample rate {} Hz is outside {}..={} Hz",
            settings.sample_rate,
            MIXDOWN_SAMPLE_RATES.start(),
            MIXDOWN_SAMPLE_RATES.end()
        )));
    }
    if settings.stems.len() > MAX_MIXDOWN_STEMS {
        return Err(AudioError::Invalid(format!(
            "{} stems; a mixdown taps at most {MAX_MIXDOWN_STEMS}",
            settings.stems.len()
        )));
    }
    for (i, stem) in settings.stems.iter().enumerate() {
        let known =
            layout.buses.iter().any(|b| b.name == *stem) || layout.send_buses.iter().any(|s| s.name == *stem);
        if !known {
            return Err(AudioError::UnknownBus(stem.clone()));
        }
        if settings.stems[..i].contains(stem) {
            return Err(AudioError::Invalid(format!("stem `{stem}` is listed twice")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clip::SoundClip;
    use crate::settings::AudioSettings;
    use crate::sound::PlaybackParams;

    fn headless() -> Audio {
        Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        })
    }

    /// A 0.1 s, 440 Hz tone at amplitude 0.5, mono 48 kHz.
    fn tone() -> crate::sound::SoundAsset {
        let samples: Vec<f32> = (0..4_800)
            .map(|i| ((i as f32 / 48_000.0) * 440.0 * std::f32::consts::TAU).sin() * 0.5)
            .collect();
        crate::sound::SoundAsset::from_clip(&SoundClip::new(samples, 48_000).expect("tone"))
    }

    fn on_bus(bus: &str) -> PlaybackParams {
        PlaybackParams {
            bus: Some(bus.into()),
            ..PlaybackParams::default()
        }
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0_f32, |acc, s| acc.max(s.abs()))
    }

    /// Plays the tone on `bus` in a fresh mixdown and renders `blocks` blocks of 800 frames.
    fn render_tone(stems: &[&str], bus: &str, blocks: usize) -> Vec<MixdownBlock> {
        let mut audio = headless();
        audio
            .begin_mixdown(&MixdownSettings {
                sample_rate: 48_000,
                stems: stems.iter().map(|s| s.to_string()).collect(),
            })
            .expect("mixdown");
        audio.play_asset(&tone(), on_bus(bus)).expect("play");
        audio.drain();
        (0..blocks)
            .map(|_| {
                audio.tick(1.0 / 60.0);
                audio.render_mixdown(800).expect("block")
            })
            .collect()
    }

    #[test]
    fn blocks_have_the_asked_length_for_the_mix_and_every_stem() {
        let blocks = render_tone(&["Music", "Sfx", "Reverb"], "Sfx", 3);
        for block in &blocks {
            assert_eq!(block.mix.len(), 1_600);
            assert_eq!(block.stems.len(), 3);
            assert!(block.stems.iter().all(|stem| stem.len() == 1_600));
        }
    }

    #[test]
    fn a_stem_hears_its_bus_and_not_the_others() {
        let blocks = render_tone(&["Music", "Sfx"], "Sfx", 4);
        let music: Vec<f32> = blocks.iter().flat_map(|b| b.stems[0].clone()).collect();
        let sfx: Vec<f32> = blocks.iter().flat_map(|b| b.stems[1].clone()).collect();
        let mix: Vec<f32> = blocks.iter().flat_map(|b| b.mix.clone()).collect();
        assert!(
            peak(&sfx) > 0.1,
            "the Sfx stem hears the tone, peak {}",
            peak(&sfx)
        );
        assert_eq!(peak(&music), 0.0, "the Music stem hears nothing");
        assert!(peak(&mix) > 0.1, "the mix has the tone");
    }

    #[test]
    fn stems_do_not_change_the_mix() {
        let plain = render_tone(&[], "Sfx", 4);
        let tapped = render_tone(&["Master", "Sfx", "World", "Reverb"], "Sfx", 4);
        for (a, b) in plain.iter().zip(&tapped) {
            let a: Vec<u32> = a.mix.iter().map(|s| s.to_bits()).collect();
            let b: Vec<u32> = b.mix.iter().map(|s| s.to_bits()).collect();
            assert_eq!(a, b, "the taps are silent in the mix");
        }
    }

    /// The Sfx stem of the tone played on Sfx after the bus was set to `db` and the fade settled.
    fn sfx_stem_at(db: f32) -> Vec<f32> {
        let mut audio = headless();
        audio
            .begin_mixdown(&MixdownSettings {
                sample_rate: 48_000,
                stems: vec!["Sfx".into()],
            })
            .expect("mixdown");
        audio
            .set_bus_volume("Sfx", db, std::time::Duration::ZERO)
            .expect("bus");
        // Let the bus reach its level before the tone starts.
        for _ in 0..6 {
            audio.tick(1.0 / 60.0);
            audio.render_mixdown(800).expect("settle");
        }
        audio.play_asset(&tone(), on_bus("Sfx")).expect("play");
        audio.drain();
        let mut stem = Vec::new();
        for _ in 0..4 {
            audio.tick(1.0 / 60.0);
            stem.extend(audio.render_mixdown(800).expect("block").stems.remove(0));
        }
        stem
    }

    #[test]
    fn a_stem_is_after_the_bus_fader() {
        let loud = peak(&sfx_stem_at(0.0));
        let quiet = peak(&sfx_stem_at(-6.0206));
        assert!(loud > 0.1, "the tone is heard, peak {loud}");
        let ratio = quiet / loud;
        assert!(
            (ratio - 0.5).abs() < 0.02,
            "post-fader stem: -6 dB halves it, ratio {ratio}"
        );
    }

    #[test]
    fn the_same_mixdown_twice_gives_the_same_samples() {
        let a = render_tone(&["Sfx"], "Sfx", 5);
        let b = render_tone(&["Sfx"], "Sfx", 5);
        let bits = |blocks: &[MixdownBlock]| -> Vec<u32> {
            blocks
                .iter()
                .flat_map(|b| b.mix.iter().chain(&b.stems[0]).map(|s| s.to_bits()))
                .collect()
        };
        assert_eq!(bits(&a), bits(&b));
    }

    #[test]
    fn begin_validates_and_changes_nothing_on_error() {
        let mut audio = headless();
        let bad_rate = MixdownSettings {
            sample_rate: 1_000,
            stems: vec![],
        };
        assert!(matches!(
            audio.begin_mixdown(&bad_rate),
            Err(AudioError::Invalid(_))
        ));
        let unknown = MixdownSettings {
            stems: vec!["Nope".into()],
            ..MixdownSettings::default()
        };
        assert_eq!(
            audio.begin_mixdown(&unknown),
            Err(AudioError::UnknownBus("Nope".into()))
        );
        let twice = MixdownSettings {
            stems: vec!["Sfx".into(), "Sfx".into()],
            ..MixdownSettings::default()
        };
        assert!(matches!(audio.begin_mixdown(&twice), Err(AudioError::Invalid(_))));
        assert!(!audio.mixdown_active());
        assert!(audio.render_mixdown(10).is_err(), "no mixdown runs");
        assert!(!audio.end_mixdown());
    }

    /// The output lifecycle and a mixdown do not corrupt each
    /// other. A resume that arrives mid-mixdown defers to the mixdown's end (rebuilding the
    /// buses on the mixdown mixer would drop the stem taps), and ending a mixdown that was
    /// suspended leaves the output torn down. (A mixdown that STARTS on a suspended output is
    /// `a_mixdown_runs_while_the_output_is_suspended`.)
    #[test]
    fn mixdown_and_suspend_resume_stay_consistent() {
        let mut audio = headless();
        audio
            .begin_mixdown(&MixdownSettings::default())
            .expect("mixdown begins on a live output");
        // The device goes away mid-take (Android Suspended): the stream the mixdown stashed
        // is torn down too, and a resume that arrives before the take ends is deferred, not
        // applied to the mixdown mixer.
        audio.suspend_output();
        assert!(audio.output_suspended());
        assert!(
            !audio.resume_output(),
            "a resume mid-mixdown defers to the mixdown's end"
        );
        assert!(
            audio.output_suspended(),
            "deferring keeps the output suspended (the old code counted a resume that resumed nothing)"
        );
        assert!(audio.end_mixdown(), "the take ends");
        assert!(
            !audio.output_suspended(),
            "the deferred resume ran when the output came back"
        );
        // 1, not 2: the refused-take half this test opened with (and its resume) is gone; the
        // only resume is the deferred one.
        assert_eq!(
            audio.resume_count(),
            1,
            "the deferred resume is counted once, on the restored output"
        );
        assert!(!audio.mixdown_active());
        // The buses are live on the restored output: a play renders.
        audio.start_asset(&tone(), on_bus("World")).expect("plays");
        assert!(peak(&audio.render_offline(800).expect("render")) > 0.1);
    }

    /// A render-out take runs on its own offline mixer, so a
    /// suspended device output must not refuse it. The app suspends the output whenever every
    /// window is hidden and on a slow software adapter (lavapipe), and `AudioOut::start` turned
    /// the refusal into a failed `render.out` job. The device output stays suspended through
    /// the take and after it, until a resume (deferred when it arrives mid-take).
    #[test]
    fn a_mixdown_runs_while_the_output_is_suspended() {
        let mut audio = headless();
        audio.suspend_output();
        audio
            .begin_mixdown(&MixdownSettings::default())
            .expect("a take starts on a suspended output");
        assert!(audio.output_suspended(), "the device output stays suspended");
        audio
            .start_asset(&tone(), on_bus("World"))
            .expect("plays in the take");
        let block = audio.render_mixdown(800).expect("block");
        assert!(peak(&block.mix) > 0.1, "the take is not silent");
        assert!(audio.end_mixdown(), "the take ends");
        assert!(audio.output_suspended(), "no resume arrived: still torn down");
        assert_eq!(audio.resume_count(), 0);
        assert!(audio.resume_output(), "the next resume re-opens the output");
        audio.start_asset(&tone(), on_bus("World")).expect("plays");
        assert!(peak(&audio.render_offline(800).expect("render")) > 0.1);

        // Suspended before the take, resumed during it: the resume applies at the take's end.
        audio.suspend_output();
        audio
            .begin_mixdown(&MixdownSettings::default())
            .expect("a take starts on a suspended output");
        assert!(!audio.resume_output(), "a resume mid-take defers");
        assert!(audio.end_mixdown());
        assert!(!audio.output_suspended(), "the deferred resume ran");
        assert_eq!(audio.resume_count(), 2);
        audio.start_asset(&tone(), on_bus("World")).expect("plays");
        assert!(peak(&audio.render_offline(800).expect("render")) > 0.1);
    }

    /// The frame a job starts on has already measured a wall-clock delta, and
    /// `audio_sync` hands it to `tick`. A 16 ms frame, a hitch and a paused clock must all start
    /// the job's mix from the same clocks.
    #[test]
    fn the_arming_frames_wall_clock_delta_never_reaches_the_mix_clock() {
        for arming_delta in [0.016, 0.25, 0.0] {
            let mut audio = headless();
            audio.tick(0.5);
            let before = audio.now_secs;
            audio.begin_mixdown(&MixdownSettings::default()).expect("begin");
            audio.tick(arming_delta);
            assert_eq!(audio.now_secs, before, "arming delta {arming_delta}");
            audio.tick(0.1);
            assert_eq!(audio.now_secs, before + 0.1, "the job's own steps count");
        }
    }

    /// The mixdown's offline mixer meters on its own: what it rendered does not land in the
    /// output's meter (and the output's blocks never land in the mixdown's), so the output meter
    /// after a mixdown describes the output only.
    #[test]
    fn a_mixdown_does_not_count_into_the_output_meter() {
        let mut audio = headless();
        audio.reset_output_meter();
        audio
            .begin_mixdown(&MixdownSettings {
                sample_rate: 48_000,
                stems: Vec::new(),
            })
            .expect("mixdown");
        for _ in 0..3 {
            audio.tick(1.0 / 60.0);
            audio.render_mixdown(800).expect("block");
        }
        assert_eq!(
            audio.output_meter().frames,
            2_400,
            "while it runs the meter shows the mixdown"
        );
        assert!(audio.end_mixdown());
        assert_eq!(
            audio.output_meter().frames,
            0,
            "the mixdown's frames were counted as output"
        );
    }

    #[test]
    fn one_mixdown_at_a_time_and_end_restores_the_output() {
        let mut audio = headless();
        let settings = MixdownSettings {
            sample_rate: 44_100,
            stems: vec!["Music".into()],
        };
        audio.begin_mixdown(&settings).expect("first");
        assert_eq!(audio.mixdown(), Some(&settings));
        assert!(audio.begin_mixdown(&settings).is_err(), "a second one is refused");
        assert!(audio.end_mixdown());
        assert!(!audio.mixdown_active());
        assert!(audio.render_mixdown(1).is_err());
        // The headless output is back and still renders, with its buses rebuilt.
        audio
            .play_asset(&tone(), on_bus("Sfx"))
            .expect("play after the mixdown");
        audio.drain();
        assert!(peak(&audio.render_offline(2_400).expect("render")) > 0.1);
    }

    fn assert_fade(from_left: f32, from_right: f32, frames: &[Frame]) {
        assert!(frames.len() >= 2);
        let mut prev_left = from_left;
        let mut prev_right = from_right;
        let limit = from_left.abs().max(from_right.abs()) / frames.len() as f32 + 1.0e-4;
        for (i, frame) in frames.iter().enumerate() {
            let step = (frame.left - prev_left)
                .abs()
                .max((frame.right - prev_right).abs());
            assert!(step <= limit, "step {step} at {i} exceeds {limit}");
            prev_left = frame.left;
            prev_right = frame.right;
        }
        assert!(frames[0].left.abs() > from_left.abs() * 0.5);
        let end = frames[frames.len() - 1];
        assert!(end.left.abs() < 0.05 && end.right.abs() < 0.05);
    }

    /// The tap returns while its buffer is held, leaves the mix unchanged, and records a fade.
    #[test]
    fn stem_tap_fades_when_the_buffer_is_held() {
        let tap = StemTap::default();
        tap.prepare(32);
        let (mut effect, _) = <StemTap as EffectBuilder>::build(tap.clone());
        let info = kira::info::MockInfoBuilder::new().build();
        let mut loud = vec![
            Frame {
                left: 0.8,
                right: -0.4
            };
            32
        ];
        effect.process(&mut loud, 1.0 / 48_000.0, &info);
        assert_eq!(loud[0].left, 0.8, "the mix is not rewritten");
        let guard = tap.lock_samples();
        let before = rt_handoff::rt_stats();
        let mut next = vec![
            Frame {
                left: 0.8,
                right: -0.4
            };
            32
        ];
        let mix = next.clone();
        effect.process(&mut next, 1.0 / 48_000.0, &info);
        assert_eq!(next, mix, "a miss does not change the mix");
        let fade = tap.copy_fade();
        assert_fade(0.8, -0.4, &fade);
        let after = rt_handoff::rt_stats();
        assert!(after.misses > before.misses);
        assert!(after.fades > before.fades);
        drop(guard);
    }

    #[test]
    fn stem_tap_fades_when_another_thread_holds_the_buffer() {
        let tap = StemTap::default();
        tap.prepare(32);
        let (mut effect, _) = <StemTap as EffectBuilder>::build(tap.clone());
        let info = kira::info::MockInfoBuilder::new().build();
        let mut loud = vec![
            Frame {
                left: 0.8,
                right: -0.4
            };
            32
        ];
        effect.process(&mut loud, 1.0 / 48_000.0, &info);
        let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tap_holder = tap.clone();
        let entered_holder = std::sync::Arc::clone(&entered);
        let release_holder = std::sync::Arc::clone(&release);
        let holder = std::thread::spawn(move || {
            let guard = tap_holder.lock_samples();
            entered_holder.store(true, std::sync::atomic::Ordering::Release);
            while !release_holder.load(std::sync::atomic::Ordering::Acquire) {
                std::hint::spin_loop();
            }
            drop(guard);
        });
        while !entered.load(std::sync::atomic::Ordering::Acquire) {
            std::hint::spin_loop();
        }
        let mut next = vec![
            Frame {
                left: 0.8,
                right: -0.4
            };
            32
        ];
        effect.process(&mut next, 1.0 / 48_000.0, &info);
        assert_fade(0.8, -0.4, &tap.copy_fade());
        release.store(true, std::sync::atomic::Ordering::Release);
        holder.join().expect("holder thread");
    }
}
