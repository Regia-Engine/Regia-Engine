// SPDX-License-Identifier: MPL-2.0
//! Playing decoded speakers on the `Voice` bus: the chat emitter of a proximity channel and the
//! flat path of every other channel (`docs/specs/59-voice-chat.md` §§ 2.12, 2.14).
//!
//! Placement uses the engine's spatial computation ([`crate::spatial::spatialize`]) and its
//! occlusion answers. Rendering happens on the game thread, one 20 ms frame at a time, into a stereo
//! PCM feed on the `Voice` bus ([`crate::media_feed`]): the gains ramp across each frame, so a moving
//! speaker has no zipper noise and the output of a fixed set of frames is reproducible
//! (spec § 7). ADR-1911 explains why this is not a kira voice on an emitter track.
//!
//! For a listener with HRTF on, a placed speaker is convolved here with the engine's HRIR sphere
//! ([`crate::hrtf`]), at the voice's own rate (ADR-16837). Flat speakers never are.

use super::processing::EchoReference;
use super::session::{VoiceChatResource, VoiceChatSession};
use super::speaker::SpeakerState;
use crate::audio::Audio;
use crate::hrtf::{BinauralBlocks, SphereSpectra};
use crate::media_feed::{MediaStreamHandle, PcmFeed, PcmProducer};
use crate::occlusion::{AudioOcclusion, OcclusionRay};
use crate::spatial::{
    AudioEmitter, EmitterFrame, ListenerFrame, RolloffCurve, db_to_gain, nearest_listener, spatialize,
};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_scene::GlobalTransform;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Level of a speaker on a spatial channel whose entity is not resolved yet (spec § 2.12).
pub const FLAT_UNRESOLVED_DB: f32 = -6.0;
/// Frames of the crossfade when a speaker changes between flat and spatial (100 ms).
pub const SPATIAL_CROSSFADE_FRAMES: u32 = 5;
/// Frames of output kept ahead of the mixer. Starts here so one late game frame does not underrun.
const PREBUFFER_FRAMES: usize = 2;
/// Frames of output queued before the oldest frame of a burst is dropped (absorbs clock drift
/// between the game and the output device).
const MAX_QUEUED_FRAMES: usize = 6;
/// Frames without audio before a speaker's output stream is released (1 s).
const STREAM_IDLE_FRAMES: u32 = 50;
/// Occlusion smoothing step per second is the same as a sound emitter's; this is the voice frame.
const FRAME_SECONDS: f32 = 0.02;

/// Places a remote speaker in the world. Put it on the character (or a mouth child) of the player
/// that holds session slot `sender`; the speaker's voice then comes from there on spatial channels.
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
pub struct VoiceChatEmitter {
    /// The speaker's session slot.
    pub sender: u16,
    /// Full volume inside this distance, metres (spec default 2 m).
    pub min_distance: f32,
    /// Silence past this distance, metres; `None` uses the channel's radius.
    pub max_distance: Option<f32>,
    /// Decibels per doubling of distance past `min_distance` (logarithmic rolloff).
    pub db_per_doubling: f32,
    /// Geometry between the speaker and the listener muffles the voice (needs an occlusion
    /// provider; see [`AudioOcclusion`]).
    pub occlusion: bool,
    /// Air absorption: farther voices lose their highs.
    pub air_absorption: bool,
}

impl Default for VoiceChatEmitter {
    fn default() -> Self {
        Self {
            sender: 0,
            min_distance: 2.0,
            max_distance: None,
            db_per_doubling: 6.0,
            occlusion: true,
            air_absorption: false,
        }
    }
}

/// On a [`VoiceChatEmitter`] entity while its speaker is talking (spec § 2.14), so a HUD or a mouth
/// animation never depends on hearing the audio.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct VoiceChatSpeaking {
    /// Level 0..1 (linear RMS of the last frame).
    pub level: f32,
}

/// The [`AudioEmitter`] parameters of a chat emitter on a channel of `radius` metres: the attenuation
/// of spec § 2.12, no cone, no Doppler.
#[must_use]
pub fn voice_emitter_params(emitter: &VoiceChatEmitter, radius: f32) -> AudioEmitter {
    AudioEmitter {
        autoplay: false,
        looping: false,
        min_distance: emitter.min_distance,
        max_distance: emitter.max_distance.unwrap_or(radius),
        rolloff: RolloffCurve::Log {
            db_per_doubling: emitter.db_per_doubling,
        },
        doppler_factor: 0.0,
        occlusion: emitter.occlusion,
        air_absorption: emitter.air_absorption,
        bus: Some("Voice".to_string()),
        ..AudioEmitter::default()
    }
}

/// Where one speaker's frame goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VoicePlacement {
    /// A channel that is not spatial: flat and centered.
    Center,
    /// A spatial channel with no entity yet: flat at [`FLAT_UNRESOLVED_DB`].
    Unresolved,
    /// In the world.
    Spatial {
        /// Distance, cone and occlusion gain, 0..1.
        gain: f32,
        /// Pan −1..1.
        pan: f32,
        /// Low-pass cutoff in Hz (air absorption and occlusion), if any.
        cutoff_hz: Option<f64>,
    },
}

/// A spatial placement of one speaker against one listener. `occlusion_gain` and `occlusion_cutoff`
/// are the smoothed occlusion answers (1 and `None` when clear).
#[must_use]
pub fn voice_placement(
    listener: &ListenerFrame,
    frame: &EmitterFrame,
    params: &AudioEmitter,
    occlusion_gain: f32,
    occlusion_cutoff: Option<f64>,
) -> VoicePlacement {
    let spatial = spatialize(listener, frame, params);
    let cutoff_hz = match (spatial.cutoff_hz, occlusion_cutoff) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    VoicePlacement::Spatial {
        gain: spatial.gain * occlusion_gain,
        pan: spatial.pan,
        cutoff_hz,
    }
}

/// `(left, right)` gains of a pan in −1..1: the sqrt law times √2 (center is 1, 1), as kira's
/// `Frame::panned`. Shared by the voice-chat speaker mixer and the loopback stream's
/// `placement_target`, so the two stay one law.
pub(crate) fn pan_gains(gain: f32, pan: f32) -> [f32; 2] {
    let x = (pan.clamp(-1.0, 1.0) + 1.0) * 0.5;
    let root_two = std::f32::consts::SQRT_2;
    [gain * (1.0 - x).sqrt() * root_two, gain * x.sqrt() * root_two]
}

/// [`SpeakerMixer`]'s placement kind of a convolved speaker (the others are in
/// [`SpeakerMixer::target`]).
const KIND_BINAURAL: u8 = 4;

/// Renders one speaker's mono frames to stereo. Pure: no device and no clock, so tests read the
/// exact samples.
#[derive(Clone, Debug)]
pub struct SpeakerMixer {
    rate: f32,
    /// Gains of the unconvolved voice.
    gains: [f32; 2],
    /// Gain of the binaural rendering. A speaker has one of the two; both are heard only during a
    /// crossfade.
    wet: f32,
    binaural: Option<BinauralBlocks>,
    /// The low-passed input of the frame being rendered, and its convolved `(left, right)` pairs.
    filtered: Vec<f32>,
    convolved: Vec<(f32, f32)>,
    kind: u8,
    fade_left: u32,
    low_pass: f32,
    started: bool,
}

impl SpeakerMixer {
    /// A mixer for a stream at `rate` Hz.
    #[must_use]
    pub fn new(rate: u32) -> Self {
        Self {
            rate: rate.max(1) as f32,
            gains: [0.0; 2],
            wet: 0.0,
            binaural: None,
            filtered: Vec::new(),
            convolved: Vec::new(),
            kind: 0,
            fade_left: 0,
            low_pass: 0.0,
            started: false,
        }
    }

    fn target(placement: VoicePlacement) -> ([f32; 2], u8, Option<f64>) {
        match placement {
            VoicePlacement::Center => ([1.0, 1.0], 1, None),
            VoicePlacement::Unresolved => ([db_to_gain(FLAT_UNRESOLVED_DB); 2], 2, None),
            VoicePlacement::Spatial { gain, pan, cutoff_hz } => (pan_gains(gain, pan), 3, cutoff_hz),
        }
    }

    /// Appends the stereo rendering of `mono` to `out`. The gains ramp over the frame; a change
    /// between flat and spatial takes [`SPATIAL_CROSSFADE_FRAMES`] frames.
    pub fn render(&mut self, mono: &[f32], placement: VoicePlacement, out: &mut Vec<f32>) {
        self.render_placed(mono, placement, None, out);
    }

    /// [`Self::render`], binaural when `head` gives the HRIR spectra at this mixer's rate and the
    /// speaker's direction in the listener's head frame. Only a [`VoicePlacement::Spatial`] speaker
    /// is convolved: a flat one ignores `head`. A change to or from binaural crossfades like any
    /// other placement change.
    pub(crate) fn render_placed(
        &mut self,
        mono: &[f32],
        placement: VoicePlacement,
        head: Option<(&Arc<SphereSpectra>, Vec3)>,
        out: &mut Vec<f32>,
    ) {
        let (mut target, mut kind, cutoff_hz) = Self::target(placement);
        let mut wet_target = 0.0;
        let head = head.filter(|_| matches!(placement, VoicePlacement::Spatial { .. }));
        if let (Some((spectra, direction)), VoicePlacement::Spatial { gain, .. }) = (head, placement) {
            (target, wet_target, kind) = ([0.0; 2], gain, KIND_BINAURAL);
            let empty = match &mut self.binaural {
                Some(blocks) if Arc::ptr_eq(blocks.spectra(), spectra) => {
                    if self.wet == 0.0 {
                        blocks.reset(direction);
                    }
                    self.wet == 0.0
                }
                slot => {
                    *slot = Some(BinauralBlocks::new(Arc::clone(spectra), direction));
                    true
                }
            };
            // The convolver answers one chunk late, so from an empty history the voice would jump in
            // after the fade began. `filtered` still holds the previous frame: run it through first.
            if empty
                && wet_target != 0.0
                && let Some(blocks) = &mut self.binaural
            {
                blocks.render(
                    self.filtered.iter().copied(),
                    self.filtered.len(),
                    direction,
                    |_| {},
                );
            }
        }
        if !self.started {
            self.started = true;
            self.gains = target;
            self.wet = wet_target;
        } else if kind != self.kind {
            self.fade_left = SPATIAL_CROSSFADE_FRAMES;
        }
        self.kind = kind;
        let frames = self.fade_left.max(1) as f32;
        self.fade_left = self.fade_left.saturating_sub(1);
        let n = mono.len().max(1) as f32;
        let step = [
            (target[0] - self.gains[0]) / (frames * n),
            (target[1] - self.gains[1]) / (frames * n),
        ];
        let wet_step = (wet_target - self.wet) / (frames * n);
        // One-pole low-pass: a = 1 - e^(-2 pi fc / rate).
        let alpha = cutoff_hz
            .filter(|fc| *fc > 0.0 && *fc < f64::from(self.rate) * 0.5)
            .map(|fc| 1.0 - (-std::f32::consts::TAU * fc as f32 / self.rate).exp());
        self.filtered.clear();
        self.filtered.extend(mono.iter().map(|s| {
            let dry = if s.is_finite() { *s } else { 0.0 };
            match alpha {
                Some(a) => {
                    self.low_pass += a * (dry - self.low_pass);
                    self.low_pass
                }
                None => {
                    self.low_pass = dry;
                    dry
                }
            }
        }));
        // The convolution is the cost of a binaural speaker: an inaudible one skips it.
        self.convolved.clear();
        if let Some(blocks) = self
            .binaural
            .as_mut()
            .filter(|_| self.wet != 0.0 || wet_target != 0.0)
        {
            let to = head.map_or(blocks.direction(), |(_, direction)| direction);
            let convolved = &mut self.convolved;
            blocks.render(self.filtered.iter().copied(), mono.len(), to, |pair| {
                convolved.push(pair);
            });
        }
        out.reserve(mono.len() * 2);
        for (i, voice) in self.filtered.iter().enumerate() {
            self.gains[0] += step[0];
            self.gains[1] += step[1];
            self.wet += wet_step;
            let (left, right) = self.convolved.get(i).copied().unwrap_or_default();
            out.push((voice * self.gains[0] + left * self.wet).clamp(-1.0, 1.0));
            out.push((voice * self.gains[1] + right * self.wet).clamp(-1.0, 1.0));
        }
        if self.fade_left == 0 {
            // Exact, so that rounding in the ramp does not keep a finished convolution running.
            self.wet = wet_target;
        }
    }

    /// The current `(left, right)` gains. A binaural speaker's are equal, its distance gain: the
    /// convolution makes the difference between the ears.
    #[must_use]
    pub fn gains(&self) -> [f32; 2] {
        self.gains.map(|gain| gain + self.wet)
    }

    /// Whether the last frame was placed through the listener's HRTF.
    #[must_use]
    pub fn is_binaural(&self) -> bool {
        self.kind == KIND_BINAURAL
    }
}

/// Counters of the output stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VoiceChatOutputStats {
    /// Frames sent to the mixer.
    pub frames: u64,
    /// Frames dropped because the output fell behind (clock drift).
    pub dropped_frames: u64,
    /// Output streams opened.
    pub streams_opened: u64,
    /// Frames that could not be played (no `Voice` bus, no mixer).
    pub failed_frames: u64,
}

struct LiveStream {
    producer: PcmProducer,
    handle: MediaStreamHandle,
    mixer: SpeakerMixer,
    rate: u32,
    idle_frames: u32,
    occlusion: f32,
    entity_seen: bool,
}

/// A stream that leaves the output (a suspend, a sample-rate change, a replaced entry) stops its
/// feed: an unstopped `Voice`-bus handle keeps counting as voice activity in `Audio`, which holds
/// the `"Voice"` duck on Music for good, and its sound keeps playing silence on the mixer.
impl Drop for LiveStream {
    fn drop(&mut self) {
        self.handle.stop();
    }
}

/// The speakers' output streams. `VoiceChatPlugin` inserts it.
#[derive(Resource, Default)]
pub struct VoiceChatOutput {
    streams: BTreeMap<u16, LiveStream>,
    stats: VoiceChatOutputStats,
    /// `Audio::output_generation` the streams were opened at.
    suspend_count: u64,
    /// Scratch for one rendered frame.
    stereo: Vec<f32>,
    /// Senders that produced a frame this tick. Reused so a silent frame does not allocate a set.
    heard: Vec<u16>,
    /// The engine's HRIR sphere at each voice rate in use.
    hrir: Vec<(u32, Arc<SphereSpectra>)>,
    /// Whether a listener had HRTF on in the last update.
    hrtf: bool,
    /// Scratch for draining the main-track echo reference tap (spec 59 § 2.7, ADR-11571).
    tap_scratch: Vec<f32>,
}

impl VoiceChatOutput {
    /// Counters.
    #[must_use]
    pub fn stats(&self) -> VoiceChatOutputStats {
        self.stats
    }

    /// The live speaker output streams, ascending by sender.
    #[must_use]
    pub fn senders(&self) -> Vec<u16> {
        self.streams.keys().copied().collect()
    }

    /// The `(left, right)` gains a speaker is at now.
    #[must_use]
    pub fn gains(&self, sender: u16) -> Option<[f32; 2]> {
        self.streams.get(&sender).map(|s| s.mixer.gains())
    }

    /// Whether a speaker has been placed on an entity.
    #[must_use]
    pub fn is_placed(&self, sender: u16) -> bool {
        self.streams.get(&sender).is_some_and(|s| s.entity_seen)
    }

    /// Whether a listener has HRTF on, so speakers placed in the world are rendered binaurally.
    #[must_use]
    pub fn hrtf(&self) -> bool {
        self.hrtf
    }

    /// Whether a speaker is rendered through the listener's HRTF now. Always false for a speaker of
    /// a channel that is not spatial, and for one whose entity is not known.
    #[must_use]
    pub fn is_binaural(&self, sender: u16) -> bool {
        self.streams.get(&sender).is_some_and(|s| s.mixer.is_binaural())
    }

    /// `base`'s sphere at the voice `rate`. A newly loaded sphere replaces the tables of the old one.
    fn hrir_at(
        tables: &mut Vec<(u32, Arc<SphereSpectra>)>,
        base: &SphereSpectra,
        rate: u32,
    ) -> Arc<SphereSpectra> {
        tables.retain(|(_, table)| table.same_sphere(base));
        if let Some((_, table)) = tables.iter().find(|(r, _)| *r == rate) {
            return Arc::clone(table);
        }
        let table = base.single_rate(rate);
        tables.push((rate, Arc::clone(&table)));
        table
    }

    fn open(audio: &mut Audio, rate: u32, stats: &mut VoiceChatOutputStats) -> Option<LiveStream> {
        let (mut producer, consumer) = PcmFeed::channel(2, (rate as usize / 50) * (MAX_QUEUED_FRAMES + 4))?;
        let (handle, _bus) = match audio.play_media_feed("Voice", consumer, rate, 1.0) {
            Ok(played) => played,
            Err(error) => {
                tracing::warn!(target: "regia_audio", "voice chat output failed: {error}");
                return None;
            }
        };
        stats.streams_opened += 1;
        let silence = vec![0.0f32; (rate as usize / 50) * 2 * PREBUFFER_FRAMES];
        producer.push(&silence);
        Some(LiveStream {
            producer,
            handle,
            mixer: SpeakerMixer::new(rate),
            rate,
            idle_frames: 0,
            occlusion: 0.0,
            entity_seen: false,
        })
    }
}

/// 20 ms voice frames waiting in `producer` (a stereo feed at `rate` Hz): `queued()` counts
/// interleaved samples, so one voice frame is `rate / 50` frames times the channel count.
fn frames_queued(producer: &PcmProducer, rate: u32) -> usize {
    producer.queued() / ((rate as usize / 50) * usize::from(producer.channels())).max(1)
}

/// `PostUpdate`/`AudioSync`: moves the played frames to the `Voice` bus, placed on their entities,
/// and keeps [`VoiceChatSpeaking`] up to date.
pub(super) fn voice_chat_output(
    mut commands: Commands,
    session: Res<VoiceChatResource>,
    mut audio: Option<ResMut<Audio>>,
    mut output: ResMut<VoiceChatOutput>,
    mut occlusion: Option<ResMut<AudioOcclusion>>,
    emitters: Query<(
        Entity,
        &VoiceChatEmitter,
        &GlobalTransform,
        Option<&VoiceChatSpeaking>,
    )>,
) {
    let _span = tracing::trace_span!("voice_chat_output").entered();
    let mut session = session.lock_session();
    let output = &mut *output;
    update_speaking(&mut commands, &session, &emitters);
    let Some(audio) = audio.as_deref_mut() else {
        session.set_output_tap(false);
        return;
    };
    session.set_output_tap(true);
    let want_bus_tap = session.processing().settings().echo_cancel
        && session.processing().reference_source() == EchoReference::BusTap;
    audio.set_echo_reference_tap(want_bus_tap);
    if want_bus_tap {
        output.tap_scratch.clear();
        if let Some(batch) = audio.drain_echo_reference(&mut output.tap_scratch) {
            session.push_bus_tap_reference(&output.tap_scratch, batch.sample_rate, batch.latency_ms);
        }
    }
    // An output suspend or a live bus rebuild ends every sound on the old tracks: reopen on the
    // next frame (ADR-10275: a bus rebuild moves `output_generation` too).
    if audio.output_generation() != output.suspend_count {
        output.suspend_count = audio.output_generation();
        output.streams.clear();
    }
    // A stream opened on a suspended device mixer would be dead after the resume (KI-AU-021):
    // open nothing until the output is back. A render-out take mixes on its own mixer.
    if audio.output_suspended() && !audio.mixdown_active() {
        output.heard.clear();
        session.acknowledge_output();
        return;
    }
    output.hrtf = audio.listeners().iter().any(|(_, l)| l.hrtf);
    // `None` with HRTF on: the sphere is unusable, and speakers are panned instead.
    let sphere = if output.hrtf { audio.hrir_spectra() } else { None };
    let places = placements(
        &session,
        audio,
        output,
        sphere.is_some(),
        occlusion.as_deref_mut(),
        &emitters,
    );
    output.heard.clear();
    for frame in session.played() {
        let sender = frame.0;
        let rate = frame.1;
        output.heard.push(sender);
        let live = output.streams.get_mut(&sender).filter(|s| s.rate == rate);
        if live.is_none() {
            output.streams.remove(&sender);
            match VoiceChatOutput::open(audio, rate, &mut output.stats) {
                Some(stream) => {
                    output.streams.insert(sender, stream);
                }
                None => {
                    output.stats.failed_frames += 1;
                    continue;
                }
            }
        }
        let Some(stream) = output.streams.get_mut(&sender) else {
            continue;
        };
        let (placement, direction) = places
            .get(&sender)
            .copied()
            .unwrap_or((VoicePlacement::Center, None));
        let table = sphere
            .as_deref()
            .zip(direction)
            .map(|(base, direction)| (VoiceChatOutput::hrir_at(&mut output.hrir, base, rate), direction));
        stream.idle_frames = 0;
        stream.entity_seen |= matches!(placement, VoicePlacement::Spatial { .. });
        output.stereo.clear();
        let head = table.as_ref().map(|(table, direction)| (table, *direction));
        stream
            .mixer
            .render_placed(&frame.2, placement, head, &mut output.stereo);
        if frames_queued(&stream.producer, stream.rate) >= MAX_QUEUED_FRAMES {
            output.stats.dropped_frames += 1;
            continue;
        }
        stream.producer.push(&output.stereo);
        output.stats.frames += 1;
    }
    session.acknowledge_output();
    let VoiceChatOutput { streams, heard, .. } = output;
    streams.retain(|sender, stream| {
        if !heard.contains(sender) {
            stream.idle_frames += 1;
        }
        let keep = stream.idle_frames < STREAM_IDLE_FRAMES;
        if !keep {
            stream.handle.stop();
        }
        keep
    });
}

fn update_speaking(
    commands: &mut Commands,
    session: &VoiceChatSession,
    emitters: &Query<(
        Entity,
        &VoiceChatEmitter,
        &GlobalTransform,
        Option<&VoiceChatSpeaking>,
    )>,
) {
    for (entity, emitter, _, marker) in emitters {
        let talking = session
            .speaker(emitter.sender)
            .filter(|s| !s.muted && matches!(s.state(), SpeakerState::Speaking | SpeakerState::Draining));
        match (talking, marker) {
            (Some(speaker), _) => {
                let level = 10f32.powf(speaker.level_db() / 20.0).clamp(0.0, 1.0);
                if marker.is_none_or(|m| (m.level - level).abs() > 0.01) {
                    commands.entity(entity).insert(VoiceChatSpeaking { level });
                }
            }
            (None, Some(_)) => {
                commands.entity(entity).remove::<VoiceChatSpeaking>();
            }
            (None, None) => {}
        }
    }
}

/// Where each active speaker goes this frame, with its direction in the listener's head frame when
/// it is to be rendered binaurally (`hrtf_ready`, and its listener has HRTF on). Speakers ascend by
/// sender (spec § 7).
fn placements(
    session: &VoiceChatSession,
    audio: &Audio,
    output: &mut VoiceChatOutput,
    hrtf_ready: bool,
    occlusion: Option<&mut AudioOcclusion>,
    emitters: &Query<(
        Entity,
        &VoiceChatEmitter,
        &GlobalTransform,
        Option<&VoiceChatSpeaking>,
    )>,
) -> BTreeMap<u16, (VoicePlacement, Option<Vec3>)> {
    let mut places = BTreeMap::new();
    let mut rays = Vec::new();
    let listeners: Vec<ListenerFrame> = audio.listeners().iter().map(|(_, f)| *f).collect();
    let tuning = occlusion.as_ref().map(|o| o.tuning).unwrap_or_default();
    for (sender, _) in session.iter_speakers() {
        let channel = session
            .speaker_channel(sender)
            .and_then(|id| session.settings().channels.iter().find(|c| c.id == id));
        let Some(channel) = channel.filter(|c| c.spatial) else {
            places.insert(sender, (VoicePlacement::Center, None));
            continue;
        };
        let found = emitters
            .iter()
            .filter(|(_, e, ..)| e.sender == sender)
            .min_by_key(|(entity, ..)| *entity);
        let Some((entity, emitter, global, _)) = found else {
            places.insert(sender, (VoicePlacement::Unresolved, None));
            continue;
        };
        let params = voice_emitter_params(emitter, channel.radius);
        let frame = EmitterFrame {
            position: global.translation(),
            velocity: Vec3::ZERO,
            forward: Vec3::ZERO,
        };
        let index = nearest_listener(&listeners, frame.position);
        let mut listener = index.and_then(|i| listeners.get(i)).copied().unwrap_or_default();
        // Without a usable sphere the direction must come from the pan, which `spatialize` leaves
        // centered for an HRTF listener.
        listener.hrtf &= hrtf_ready;
        let head = listener.hrtf.then(|| {
            // A speaker exactly at the listener has no direction: straight ahead.
            Some(listener.head_direction(frame.position))
                .filter(|d| d.is_finite() && *d != Vec3::ZERO)
                .unwrap_or(Vec3::NEG_Z)
        });
        let reported = occlusion
            .as_ref()
            .filter(|_| emitter.occlusion)
            .map_or(0.0, |o| o.reported(entity));
        let smoothed = match output.streams.get_mut(&sender) {
            Some(stream) => {
                stream.occlusion = tuning.smooth(stream.occlusion, reported, FRAME_SECONDS);
                stream.occlusion
            }
            None => reported,
        };
        let cutoff = (smoothed > 0.0).then(|| tuning.cutoff_hz(smoothed));
        let placed = voice_placement(&listener, &frame, &params, tuning.gain(smoothed), cutoff);
        places.insert(sender, (placed, head));
        if emitter.occlusion && (frame.position - listener.position).length() < params.max_distance {
            rays.push(OcclusionRay {
                emitter: entity,
                listener: index.and_then(|i| audio.listeners().get(i)).and_then(|(e, _)| *e),
                from: listener.position,
                to: frame.position,
            });
        }
    }
    if let Some(occlusion) = occlusion {
        occlusion.set_extra_rays(rays);
    }
    places
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The output feed is stereo: one 20 ms voice frame is `rate / 50` *frames*, twice as many
    /// samples. Counting samples would halve the drop threshold.
    #[test]
    fn queued_voice_frames_count_stereo_frames() {
        let rate = 48_000u32;
        let (mut producer, _consumer) = PcmFeed::channel(2, (rate as usize / 50) * (MAX_QUEUED_FRAMES + 4))
            .expect("stereo is a valid channel count");
        producer.push(&vec![0.0f32; (rate as usize / 50) * 2 * PREBUFFER_FRAMES]);
        assert_eq!(frames_queued(&producer, rate), PREBUFFER_FRAMES);
    }

    /// A stream dropped from the output (the suspend path clears the map, a sample-rate change
    /// removes the entry) releases the `"Voice"` duck on Music: before, the dropped handle was
    /// never stopped and Music stayed at −6 dB for the rest of the session.
    #[test]
    fn a_dropped_output_stream_releases_the_voice_duck() {
        let mut audio = Audio::new(&crate::settings::AudioSettings {
            headless: true,
            ..crate::settings::AudioSettings::default()
        });
        let music_offset = |audio: &Audio| {
            audio
                .bus_status()
                .into_iter()
                .find(|bus| bus.name == "Music")
                .and_then(|bus| bus.applied_offset_db())
                .expect("Music has an applied level")
        };
        let mut stats = VoiceChatOutputStats::default();
        let stream = VoiceChatOutput::open(&mut audio, 16_000, &mut stats).expect("opens on the Voice bus");
        for _ in 0..12 {
            audio.tick(0.02);
        }
        let ducked = music_offset(&audio);
        assert!(
            (ducked + 6.0).abs() < 1e-3,
            "a live voice stream ducks Music: {ducked}"
        );
        drop(stream);
        for _ in 0..60 {
            audio.tick(0.02);
        }
        let released = music_offset(&audio);
        assert!(
            released.abs() < 1e-3,
            "the dropped stream releases the duck, got {released}"
        );
    }

    fn voice_app(spatial_channel: bool, hrtf: bool) -> regia_app::App {
        use crate::voice_chat::{TestSource, VoiceChatPlugin, VoiceChatSettings, VoiceQuality};
        let mut app = regia_app::App::new();
        app.insert_resource(crate::settings::AudioSettings {
            headless: true,
            ..crate::settings::AudioSettings::default()
        });
        app.insert_resource(VoiceChatSettings {
            quality: VoiceQuality::Narrow,
            deterministic: true,
            ..VoiceChatSettings::default()
        });
        app.add_plugins((
            crate::plugin::AudioPlugin,
            VoiceChatPlugin { ticks_per_second: 50 },
        ));
        {
            let mut session = app.world().resource::<VoiceChatResource>().lock_session();
            let channel = if spatial_channel { 2 } else { 1 };
            session
                .set_channel(channel, Some(true), Some(true), None)
                .expect("a default channel");
            session.set_fake_speaker(7, Some(TestSource::sine(440.0, -12.0)));
        }
        app.world_mut()
            .spawn((crate::spatial::AudioListener { hrtf }, GlobalTransform::IDENTITY));
        app
    }

    fn speaker_at(app: &mut regia_app::App, position: Vec3) -> Entity {
        app.world_mut()
            .spawn((
                VoiceChatEmitter {
                    sender: 7,
                    ..VoiceChatEmitter::default()
                },
                GlobalTransform(regia_core::math::Affine3A::from_translation(position)),
            ))
            .id()
    }

    /// The stereo output of `frames` updates after `settle` ones, as `(left, right)`.
    fn hear(app: &mut regia_app::App, settle: usize, frames: usize) -> (Vec<f32>, Vec<f32>) {
        for _ in 0..settle {
            app.update();
        }
        let (mut left, mut right) = (Vec::new(), Vec::new());
        for _ in 0..frames {
            app.update();
            let output = app.world().resource::<VoiceChatOutput>();
            for pair in output.stereo.as_chunks::<2>().0 {
                left.push(pair[0]);
                right.push(pair[1]);
            }
        }
        (left, right)
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt()
    }

    /// Samples (at most `max`) by which `late` lags `early`, by cross-correlation.
    fn lag(early: &[f32], late: &[f32], max: usize) -> usize {
        let score = |by: usize| -> f32 { early.iter().zip(&late[by..]).map(|(a, b)| a * b).sum() };
        (0..=max)
            .max_by(|a, b| score(*a).total_cmp(&score(*b)))
            .unwrap_or(0)
    }

    /// A speaker at the left ear of an HRTF listener reaches the right ear later and quieter, but
    /// reaches it. A pan has no delay and nothing in the far ear, and the centered path has equal
    /// ears.
    #[test]
    fn positional_voice_uses_hrtf() {
        for (x, near_is_left) in [(-2.0, true), (2.0, false)] {
            let mut app = voice_app(true, true);
            speaker_at(&mut app, Vec3::new(x, 0.0, 0.0));
            let (left, right) = hear(&mut app, 15, 10);
            let output = app.world().resource::<VoiceChatOutput>();
            assert!(output.hrtf());
            assert!(output.is_placed(7));
            assert!(output.is_binaural(7));
            let (near, far) = if near_is_left {
                (left, right)
            } else {
                (right, left)
            };
            let (near_level, far_level) = (rms(&near), rms(&far));
            assert!(near_level > 0.05, "the speaker is heard: {near_level}");
            assert!(far_level < near_level * 0.95, "{far_level} vs {near_level}");
            assert!(far_level > near_level * 0.2, "{far_level} vs {near_level}");
            // Head radius over the speed of sound times (1 + pi/2) is about 0.65 ms, 10 samples.
            let delay = lag(&near, &far, 17);
            assert!((7..=14).contains(&delay), "interaural delay of {delay} samples");
        }
    }

    /// Turning the listener's HRTF off (loudspeakers) brings the pan back.
    #[test]
    fn a_listener_without_hrtf_hears_the_pan() {
        let mut app = voice_app(true, true);
        speaker_at(&mut app, Vec3::new(-2.0, 0.0, 0.0));
        hear(&mut app, 15, 1);
        let mut listeners = app.world_mut().query::<&mut crate::spatial::AudioListener>();
        for mut listener in listeners.iter_mut(app.world_mut()) {
            listener.hrtf = false;
        }
        let (left, right) = hear(&mut app, 10, 5);
        let output = app.world().resource::<VoiceChatOutput>();
        assert!(!output.hrtf() && !output.is_binaural(7));
        assert!(rms(&right) < rms(&left) * 0.01, "panned hard left");
    }

    /// A channel that is not spatial (party, radio) and a spatial speaker without an entity play the
    /// same samples in both ears, HRTF or not.
    #[test]
    fn radio_voice_stays_flat() {
        for hrtf in [false, true] {
            let mut app = voice_app(false, hrtf);
            speaker_at(&mut app, Vec3::new(-2.0, 0.0, 0.0));
            let (left, right) = hear(&mut app, 15, 10);
            assert!(rms(&left) > 0.05);
            assert_eq!(left, right, "hrtf {hrtf}");
            let output = app.world().resource::<VoiceChatOutput>();
            assert_eq!(output.hrtf(), hrtf);
            assert!(!output.is_binaural(7));
            assert_eq!(output.gains(7), Some([1.0, 1.0]));
        }
        let mut app = voice_app(true, true);
        let (left, right) = hear(&mut app, 15, 5);
        assert_eq!(left, right, "no entity: flat");
        assert!(!app.world().resource::<VoiceChatOutput>().is_binaural(7));
    }

    /// Between flat and binaural the output crossfades, and an inaudible speaker is not convolved.
    #[test]
    fn a_change_to_binaural_crossfades() {
        let spectra = crate::hrtf::HrirSphere::synthesized()
            .spectra()
            .single_rate(16_000);
        let near = VoicePlacement::Spatial {
            gain: 1.0,
            pan: 0.0,
            cutoff_hz: None,
        };
        let mut mixer = SpeakerMixer::new(16_000);
        let voice = vec![0.25f32; 320];
        let mut out = Vec::new();
        mixer.render(&voice, VoicePlacement::Center, &mut out);
        for _ in 0..SPATIAL_CROSSFADE_FRAMES + 2 {
            mixer.render_placed(&voice, near, Some((&spectra, Vec3::NEG_X)), &mut out);
        }
        assert!(mixer.is_binaural());
        assert_eq!((mixer.gains[0], mixer.wet), (mixer.gains[1], 1.0));
        assert!(mixer.gains[0].abs() < 1e-4);
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        let step = left.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        assert!(step < 0.02, "a step of {step} in a constant signal");
        for _ in 0..SPATIAL_CROSSFADE_FRAMES + 1 {
            mixer.render(&voice, VoicePlacement::Center, &mut out);
        }
        assert_eq!(mixer.wet, 0.0, "the convolution stops after the crossfade");
        assert!(!mixer.is_binaural());
    }

    /// Prints the cost of placing one and eight speakers, per 10 ms of voice: stereo and binaural.
    #[test]
    #[ignore = "cost probe: prints a timing, asserts none"]
    fn placement_cost_per_10_ms() {
        const FRAMES: u32 = 4_000;
        let base = crate::hrtf::HrirSphere::synthesized().spectra();
        for rate in [16_000u32, 48_000] {
            let spectra = base.single_rate(rate);
            let voice: Vec<f32> = (0..rate / 50).map(|i| (i as f32 * 0.17).sin() * 0.25).collect();
            for speakers in [1usize, 8] {
                for binaural in [false, true] {
                    let mut mixers = vec![SpeakerMixer::new(rate); speakers];
                    let mut out = Vec::new();
                    let start = regia_core::clock::Instant::now();
                    for frame in 0..FRAMES {
                        // The speakers circle the listener, so the head responses keep changing.
                        let angle = frame as f32 * 0.02;
                        let direction = Vec3::new(angle.sin(), 0.0, -angle.cos());
                        let placement = VoicePlacement::Spatial {
                            gain: 0.5,
                            pan: direction.x,
                            cutoff_hz: None,
                        };
                        for mixer in &mut mixers {
                            out.clear();
                            let head = binaural.then_some((&spectra, direction));
                            mixer.render_placed(&voice, placement, head, &mut out);
                            std::hint::black_box(&out);
                        }
                    }
                    let us = start.elapsed().as_secs_f64() * 1e6 / f64::from(FRAMES) / 2.0;
                    println!("{rate} Hz, {speakers} speakers, binaural {binaural}: {us:.2} us per 10 ms");
                }
            }
        }
    }

    /// One table per voice rate, shared by the speakers, and replaced when another sphere is loaded.
    #[test]
    fn hrir_tables_follow_the_loaded_sphere() {
        let base = crate::hrtf::HrirSphere::synthesized().spectra();
        let mut tables = Vec::new();
        let first = VoiceChatOutput::hrir_at(&mut tables, &base, 16_000);
        let again = VoiceChatOutput::hrir_at(&mut tables, &base, 16_000);
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(first.rates(), vec![16_000]);
        VoiceChatOutput::hrir_at(&mut tables, &base, 48_000);
        assert_eq!(tables.len(), 2);
        let other = crate::hrtf::HrirSphere::synthesized().spectra();
        let replaced = VoiceChatOutput::hrir_at(&mut tables, &other, 16_000);
        assert!(!Arc::ptr_eq(&first, &replaced));
        assert_eq!(tables.len(), 1);
    }
}
