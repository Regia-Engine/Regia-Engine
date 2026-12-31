// SPDX-License-Identifier: MPL-2.0
//! The [`Audio`] resource: the game-facing facade over the mixer (`docs/specs/16-audio.md`).
//!
//! One resource owns the output backend, the buses, snapshots, ducking, the voice manager
//! (virtualisation), cues, music, patches, the announcer and voice capture/playback. Gameplay
//! queues one-shots through [`Audio::play`]/[`Audio::play_at`]/[`Audio::play_cue`]; the drain
//! system hands them to the backend, and the `AudioSync` tick advances everything else.

use regia_core::clock::Instant;
use std::collections::{HashMap, HashSet};

use crate::id_hash::{IdMap, IdSet};
use std::sync::Arc;
use std::time::Duration;

use kira::{
    effect::filter::{FilterBuilder, FilterHandle, FilterMode},
    track::{TrackBuilder, TrackHandle},
};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;

use crate::announcer::{AnnounceOutcome, Announcer, AnnouncerBank};
use crate::backend::{OutputBackend, PlayedOneShot};
use crate::bus::{BusLayout, Buses, tween};
use crate::clip::SoundClip;
use crate::cue::{CueSelector, SoundCue, StealPolicy};
use crate::ducking::DuckEngine;
use crate::error::AudioError;
use crate::instance::SoundInstance;
use crate::music::MusicSystem;
use crate::patch::{
    AudioPatch, LayerOutputs, PatchLayerKind, PatchLoop, SmoothedParam, crossfade_weights_into, layer_outputs,
};
use crate::settings::{AudioSettings, default_voice_limit};
use crate::snapshot::SnapshotStack;
use crate::sound::{LoopRegion, PlayData, PlaybackParams, SoundAsset};
use crate::spatial::{AudioEmitter, ListenerFrame, db_to_gain, gain_to_db};
use crate::voices::{SoundInstanceId, VoiceEntry, VoiceKind, VoiceManager, voice_priority};

mod debug;
mod emitters;
mod layout;
mod mix;
mod persistent;

pub use debug::{
    VOICE_EVENT_LOG_CAP, VoiceEventBatch, VoiceInfo, VoiceLifecycleEvent, VoiceLifecycleKind, voice_kind_name,
};
pub(crate) use emitters::EmitterUpdateRef;
pub use emitters::{EmitterStatus, EmitterUpdate};
pub use mix::BusStatus;

/// One bus's blending state (snapshot fades) and last applied volume.
#[derive(Clone, Copy, Debug)]
struct BusBlend {
    current_db: f32,
    target_db: f32,
    rate_db_per_sec: f32,
    last_applied_db: f32,
    /// Mixer volume writes, including same-valued writes that replace DSP modulation.
    volume_revision: u64,
    muted: bool,
}

/// A queued one-shot (drained once per frame).
struct PlayRequest {
    asset: SoundAsset,
    params: PlaybackParams,
    position: Option<Vec3>,
    kind: VoiceKind,
    cue: Option<Arc<str>>,
    emitter: Option<AudioEmitter>,
    /// Propagation settings (ground coupling, path class); `None` = a plain world sound.
    propagation: Option<crate::coupling::AudioPropagation>,
    /// A cue's authored low-pass, Hz: each path voice of a positional play plays on a one-off
    /// filtered child track of its bus (spec 16 § 3, ADR-5926). `None` = unfiltered.
    filter_cutoff_hz: Option<f32>,
}

/// Runtime state of one registered cue.
struct CueRuntime {
    selector: CueSelector,
    cooldown_until_secs: f64,
    /// Plays started in tick `starts_tick` (the per-cue start limit).
    starts: u32,
    /// The `Audio::cue_tick` `starts` counts for; an older stamp means no starts yet this tick.
    starts_tick: u64,
}

/// Default per-tick start limit of one cue's positional plays (`Audio::play_cue_at`,
/// `Audio::play_cue_on` and their seeded forms): a burst past it in one tick is refused, first
/// come first served. Eight overlapping starts of one sound in one frame already read as one
/// louder event; more only cost voices. Flat plays have no default limit.
pub const DEFAULT_CUE_STARTS_PER_TICK: u32 = 8;

/// A cue pick ready to play: the selected asset and composed params, plus what committing the
/// play needs (cooldown, caption) and what rolling it back needs (the selector before the
/// pick). Produced by `Audio::prepare_cue`.
struct CuePick {
    key: Arc<str>,
    asset: SoundAsset,
    params: PlaybackParams,
    filter_cutoff_hz: Option<f32>,
    caption: Option<crate::cue::CueCaptionDef>,
    cooldown: Duration,
    /// The cue's selector before this pick (no-repeat window, shuffle bag, sequential cursor):
    /// restored when the play fails or is inaudible, so the pick is not consumed.
    selector_before: CueSelector,
    /// The voice the steal policy chose when the cue is at `max_concurrent`. Stopped only once
    /// the new play has started (a refused, failed or inaudible play steals nothing).
    steal_victim: Option<SoundInstanceId>,
    /// Fade used when `steal_victim` is stopped. `Random` cuts at once; the other policies keep
    /// a short fade so the cut is not a click.
    steal_fade: Duration,
}

/// Where a cue play sounds: flat (2D), at a world position, or attached to an entity's emitter
/// (spec 16 § 3: `play_at(cue, …)` / `play_on(entity, cue)`).
enum CuePlace {
    /// 2D, centred, on the cue's bus (`play_cue`).
    Flat,
    /// 2D, centred, with caller volume and pitch offsets (`play_cue_seeded_flat_with_bus`).
    FlatOffset { volume_db: f32, pitch: f32 },
    /// A one-shot at a world position with emitter spatial parameters (`play_cue_at`).
    At { position: Vec3, emitter: AudioEmitter },
    /// Attached to an entity's emitter, following it every frame (`play_cue_on`).
    On { entity: Entity, emitter: AudioEmitter },
}

/// One spawned parametric patch.
struct PatchPlayer {
    id: u64,
    patch: AudioPatch,
    params: HashMap<String, SmoothedParam>,
    rates: Vec<crate::patch_rate::Rate>,
    space: Option<patch_space::AttachedPatch>,
    layers: Vec<PatchLayerRuntime>,
    /// The bus the layers play on.
    bus: String,
    /// Seconds of ticks since the spawn (one-shot cooldowns).
    clock_secs: f64,
}

/// One layer of a spawned patch.
struct PatchLayerRuntime {
    kind: PatchLayerKind,
    spatial: Option<patch_space::SpatialLayer>,
    loops: Vec<PatchLoop>,
    /// The layer's filtered child track under the patch bus: its loops, grains and one-shots
    /// play on it (dropping it removes the track once they have faded). `None` without
    /// `filter_curves`.
    track: Option<TrackHandle>,
    filter: Option<FilterHandle>,
    applied: LayerOutputs,
    /// A one-shot layer's trigger state (format v2).
    shot: Option<patch_layers::OneShotRuntime>,
    /// A granular layer's voice (format v2).
    granular: Option<crate::granular::GranularHandle>,
}

/// The audio resource.
#[derive(Resource)]
pub struct Audio {
    backend: OutputBackend,
    pub(crate) buses: Buses,
    bus_layout: BusLayout,
    bus_mix: HashMap<String, BusBlend>,
    user_base_db: HashMap<String, f32>,
    snapshots: SnapshotStack,
    duck: DuckEngine,
    duck_rules: Vec<crate::ducking::DuckRule>,
    /// Additive master-bus attenuation applied while the primary window is unfocused under
    /// [`crate::AudioFocusPolicy::Duck`], in dB (`<= 0.0`).
    focus_duck_db: f32,
    pub(crate) voices: VoiceManager,
    /// Host-owned loops that survive an output suspend, keyed by their stable voice id.
    persistent_loops: IdSet<SoundInstanceId>,
    /// Plain voices a stall recovery keeps through its suspend (ADR-10275); empty otherwise.
    recovery_keep: HashSet<SoundInstanceId>,
    /// Voices a tool silenced for listening tests (`set_voice_debug_mute`); empty otherwise.
    debug_muted: HashSet<SoundInstanceId>,
    queue: Vec<PlayRequest>,
    played_log: Vec<PlayedOneShot>,
    /// Emitter play requests since the last drain, oldest first. A start that never gets a
    /// voice is still listed, so a silent-audio detector can see it (spec 41 § 14.1, ADR-16403).
    emitter_play_requests: Vec<Entity>,
    /// Entries the `played_log` cap has dropped so far: a mark (`played_log_mark`) counts
    /// these too, so a truncate back to it stays right across a half-drain.
    played_log_dropped: usize,
    played_count: u64,
    /// One-shots the backend refused since the start; monotonic.
    rejected_count: u64,
    /// The last drain refused a one-shot: a refusal streak is warned about once, at its start.
    rejecting: bool,
    /// Ticks so far ([`Audio::tick`] calls, early returns included): per-cue start counts
    /// reset when it moves on.
    cue_tick: u64,
    /// Start limit per tick for a cue's positional plays when the cue has no override.
    cue_starts_default: Option<u32>,
    /// Per-cue start limit overrides (any place); `None` in the map means unlimited.
    cue_starts_limits: HashMap<Arc<str>, Option<u32>>,
    /// Positional plays refused before any voice was made ([`crate::VoiceStats`]).
    culled_inaudible: u64,
    /// Cue plays refused by the per-cue start limit ([`crate::VoiceStats`]).
    rate_limited: u64,
    cues: HashMap<Arc<str>, SoundCue>,
    cue_runtime: HashMap<Arc<str>, CueRuntime>,
    cue_captions: Vec<crate::cue::CueCaptionPlay>,
    emitters: IdMap<Entity, emitters::EmitterState>,
    listeners: Vec<(Option<Entity>, ListenerFrame)>,
    pub(crate) exterior_listener: bool,
    hrir: emitters::HrirState,
    reverb: emitters::ReverbState,
    zone_field: crate::audio_zone::ZoneField,
    /// The installed rock field, when it routes sound itself (cooked portals, W-25).
    sound_paths: Option<std::sync::Arc<dyn crate::audio_zone::RockField>>,
    /// Extended-source placements by emitter, set by the acoustics system (ADR-11235).
    extended_overrides: IdMap<Entity, crate::acoustics::ExtendedOverride>,
    /// The geometry-derived room reverb, blended under the authored zones (ADR-11235).
    room_reverb: Option<crate::reverb_zone::ReverbMix>,
    /// The room impulse response plays when no authored zone names an IR (ADR-11235).
    room_ir: bool,
    music: MusicSystem,
    patches: Vec<PatchPlayer>,
    next_patch_id: u64,
    announcer: Announcer,
    announcer_banks: HashMap<String, AnnouncerBank>,
    announcer_voice: Option<SoundInstanceId>,
    capture: Option<crate::voice::AudioCapture>,
    voice_playback: Option<crate::voice::VoiceStreamHandle>,
    /// Media feeds playing on the bus named `Voice` (`play_media_feed`). Counted as the `"Voice"`
    /// duck key while the handle is not stopped, including while paused (specs/16 § 1).
    voice_bus_feeds: Vec<crate::media_feed::MediaStreamHandle>,
    now_secs: f64,
    /// [`Self::begin_mixdown`]: the next [`Self::tick`] carries a wall-clock delta and is dropped.
    skip_next_tick: bool,
    /// The gameplay pause (ADR-10105).
    game_pause: game_pause::GamePauseState,
    suspend_count: u64,
    resume_count: u64,
    /// Live bus-tree rebuilds by `set_bus_layout` (ADR-10275).
    bus_rebuild_count: u64,
    /// Track replacements at mixdown boundaries.
    mixdown_generation: u64,
    throttle_suspend_count: u64,
    /// Test fault: the next this-many `resume_output` calls fail as if no device opened.
    #[cfg(test)]
    failing_resumes: u32,
    /// True between a [`Audio::suspend_output`] and the [`Audio::resume_output`] that re-opened
    /// the output: the mixer the voices played on is gone (device) or about to be rebuilt.
    suspended: bool,
    rng: regia_core::math::Rng,
    /// [`StealPolicy::Random`] only. Seeded from [`AudioSettings::world_seed`] on `STEAL_STREAM`,
    /// so a draw never consumes `rng` or a play's variation generator.
    steal_rng: regia_core::math::Rng,
    /// The medium, the listener's contact and the path voices (`audio_propagation.rs`).
    propagation: propagation_impl::PropagationState,
    /// Streaming underrun watch (`audio/streams.rs`, ADR-872).
    streams: streams::StreamWatch,
    /// The render-out mixdown running on its own offline mixer (`audio/mixdown.rs`, ADR-1520).
    mixdown: Option<mixdown::MixdownState>,
    /// The running mixdown's ambience hold (ADR-14742).
    mixdown_ambience: mixdown::MixdownAmbience,
    /// A resume that arrived while a mixdown held the bus tree on its own mixer: applied by
    /// `end_mixdown` on the restored output. Resuming mid-take would rebuild the buses on the
    /// mixdown's mixer and drop the render-out stem taps.
    resume_after_mixdown: bool,
    /// The output gate (`audio_output_gate`) holds the output paused as of its last run (every
    /// surface hidden or the slow-frame throttle): an audio-session interruption that ends must
    /// leave the output to the gate (spec 140 § 6.4, ADR-10925).
    gate_held: bool,
    /// The sample rate the output mixer runs at: the device's own rate for a device output, the
    /// settings' rate offline (the stream watch's rate outside a mixdown).
    output_sample_rate: u32,
    /// Entities in the current [`Audio::sync_emitter_frames`] call. Cleared and refilled so the
    /// set is not allocated every frame.
    sync_live: IdSet<Entity>,
    /// Crossfade weights of the patch layer being ticked.
    patch_weights: Vec<(usize, f32)>,
    /// Key-index order for [`crossfade_weights_into`](crate::patch::crossfade_weights_into).
    patch_order: Vec<usize>,
    /// Previous ground-interface name while a propagation solve folds the material chain.
    ground_name_scratch: String,
    /// Occlusion rays for the current [`Audio::sync_emitter_frames`] call. Cleared and refilled
    /// so a steady in-range emitter does not allocate a new vector every frame.
    occlusion_rays: Vec<crate::occlusion::OcclusionRay>,
    /// Impulse responses, the tier and the zone IR (`audio/convolution.rs`, ADR-2721).
    convolution: convolution::ConvolutionState,
    /// Time-stretched voices (`audio/stretch.rs`, ADR-2721).
    stretch: stretch::StretchState,
    /// Playing `.ambience.ron` files (`audio/ambience_files.rs`, ADR-2721).
    ambience_files: ambience_files::AmbienceFiles,
    /// The filters of low-pass voices (`audio/lowpass_voice.rs`, ADR-3197).
    lowpass: lowpass_voice::LowpassVoices,
    /// The DSP graph modulation runtime (`crate::dsp`, spec 130 § 6, ADR-10768); idle without a
    /// loaded `config/audio_graph.ron`.
    dsp: crate::dsp::DspRuntime,
    /// Browser activation hold (spec 141 § 6, ADR-11330): while `activation_locked`, drained
    /// one-shots wait here, bounded, instead of reaching a suspended output as a later burst.
    activation_hold: crate::web_unlock::OneShotHold<PlayRequest>,
    activation_locked: bool,
    /// Drain calls so far: the hold's age unit (one per frame in an app).
    drain_frames: u64,
    /// Shared control blocks for live procedural multirotor voices (ADR-15930).
    rotor_voices: HashMap<SoundInstanceId, Arc<crate::rotor_audio::RotorSynthShared>>,
    /// Supersonic Doppler, retarded-time propagation and sonic booms (`supersonic/`, ADR-15929).
    pub(crate) supersonic: crate::supersonic::SupersonicState,
}

/// The cue picker's seed: at creation, and again when a render-out mixdown starts (ADR-1520).
pub(crate) const CUE_SEED: u64 = 0x5EED_0A11;

/// Stream id for [`StealPolicy::Random`]. Independent of [`CUE_SEED`] and of per-play seeds.
pub(crate) const STEAL_STREAM: u64 = 0xA11D_571A_4E00_0001;

impl Audio {
    /// The most recent one-shot plays `played()` keeps: a diagnostics tail for tests and
    /// tools, not a session-long history. Past the cap the oldest half is dropped at once, so
    /// the amortized cost per play stays constant.
    const PLAYED_LOG_CAP: usize = 4096;
    /// Creates the audio resource for `settings`: opens the backend, builds the buses. Never
    /// panics and never fails — without a device the offline backend is used, and a rejected
    /// layout falls back to no buses (plays fail with [`AudioError::UnknownBus`]).
    ///
    /// Games normally get this from [`AudioPlugin`](crate::AudioPlugin); constructing it
    /// directly is for tools and tests that drive the mixer without an app.
    pub fn new(settings: &AudioSettings) -> Self {
        // An absurdly low offline rate would build zero-length reverb and delay lines in kira.
        let floored;
        let settings = if settings.sample_rate < crate::settings::MIN_OFFLINE_SAMPLE_RATE {
            tracing::warn!(
                target: "regia_audio",
                "offline sample rate {} Hz is too low; using {} Hz",
                settings.sample_rate,
                crate::settings::MIN_OFFLINE_SAMPLE_RATE
            );
            floored = AudioSettings {
                sample_rate: crate::settings::MIN_OFFLINE_SAMPLE_RATE,
                ..settings.clone()
            };
            &floored
        } else {
            settings
        };
        let mut backend = OutputBackend::open(settings);
        // A device runs at its own default rate, which need not be `settings.sample_rate`.
        let output_rate = backend.opened_sample_rate().unwrap_or(settings.sample_rate);
        let conv = crate::bus::ConvolutionContext {
            sample_rate: output_rate,
            ..crate::bus::ConvolutionContext::default()
        };
        let buses = backend
            .build_buses(&settings.buses, &conv)
            .unwrap_or_else(|error| {
                tracing::error!(target: "regia_audio", "bus layout rejected: {error}");
                Buses::build(&BusLayout::default(), &mut crate::bus::NoHost)
                    .unwrap_or_else(|_| unreachable!("an empty layout never touches the host"))
            });
        let mut bus_mix = HashMap::new();
        let mut user_base_db = HashMap::new();
        for name in buses.names() {
            let base = buses.base_volume_db(name).unwrap_or(0.0);
            user_base_db.insert(name.to_string(), base);
            // A bus the layout starts muted stays muted until the host unmutes it.
            let muted = settings.buses.buses.iter().any(|b| b.name == name && b.mute);
            bus_mix.insert(
                name.to_string(),
                BusBlend {
                    current_db: base,
                    target_db: base,
                    rate_db_per_sec: f32::INFINITY,
                    last_applied_db: f32::NAN,
                    volume_revision: 0,
                    muted,
                },
            );
        }
        let threshold_gain = db_to_gain(settings.virtual_threshold_db);
        Self {
            voices: VoiceManager::new(
                settings.voice_limit.unwrap_or_else(default_voice_limit),
                threshold_gain,
            ),
            persistent_loops: IdSet::default(),
            recovery_keep: HashSet::new(),
            debug_muted: HashSet::new(),
            duck: DuckEngine::new(&settings.duck_rules),
            duck_rules: settings.duck_rules.clone(),
            focus_duck_db: 0.0,
            bus_layout: settings.buses.clone(),
            backend,
            buses,
            bus_mix,
            user_base_db,
            snapshots: {
                let mut stack = SnapshotStack::default();
                for snapshot in &settings.buses.snapshots {
                    stack.register(snapshot.clone());
                }
                stack
            },
            queue: Vec::new(),
            played_log: Vec::new(),
            emitter_play_requests: Vec::new(),
            played_log_dropped: 0,
            played_count: 0,
            rejected_count: 0,
            rejecting: false,
            cue_tick: 0,
            cue_starts_default: Some(DEFAULT_CUE_STARTS_PER_TICK),
            cue_starts_limits: HashMap::new(),
            culled_inaudible: 0,
            rate_limited: 0,
            cues: HashMap::new(),
            cue_runtime: HashMap::new(),
            cue_captions: Vec::new(),
            emitters: IdMap::default(),
            listeners: vec![(None, ListenerFrame::default())],
            exterior_listener: false,
            hrir: emitters::HrirState::default(),
            reverb: emitters::ReverbState::default(),
            zone_field: crate::audio_zone::ZoneField::default(),
            sound_paths: None,
            extended_overrides: IdMap::default(),
            room_reverb: None,
            room_ir: false,
            music: MusicSystem::new(),
            patches: Vec::new(),
            next_patch_id: 1,
            announcer: Announcer::new(),
            announcer_banks: HashMap::new(),
            announcer_voice: None,
            capture: None,
            voice_playback: None,
            voice_bus_feeds: Vec::new(),
            now_secs: 0.0,
            skip_next_tick: false,
            game_pause: game_pause::GamePauseState::default(),
            suspend_count: 0,
            resume_count: 0,
            bus_rebuild_count: 0,
            mixdown_generation: 0,
            throttle_suspend_count: 0,
            #[cfg(test)]
            failing_resumes: 0,
            suspended: false,
            rng: regia_core::math::Rng::new(CUE_SEED),
            steal_rng: regia_core::math::Rng::with_stream(settings.world_seed, STEAL_STREAM),
            propagation: propagation_impl::PropagationState::default(),
            streams: streams::StreamWatch::new(output_rate),
            mixdown: None,
            resume_after_mixdown: false,
            gate_held: false,
            output_sample_rate: output_rate,
            sync_live: IdSet::default(),
            patch_weights: Vec::new(),
            patch_order: Vec::new(),
            ground_name_scratch: String::new(),
            occlusion_rays: Vec::new(),
            convolution: convolution::ConvolutionState::default(),
            stretch: stretch::StretchState::default(),
            ambience_files: ambience_files::AmbienceFiles::default(),
            mixdown_ambience: mixdown::MixdownAmbience::Live,
            lowpass: lowpass_voice::LowpassVoices::default(),
            dsp: crate::dsp::DspRuntime::default(),
            activation_hold: crate::web_unlock::OneShotHold::default(),
            activation_locked: false,
            drain_frames: 0,
            rotor_voices: HashMap::new(),
            supersonic: crate::supersonic::SupersonicState::default(),
        }
    }

    // ------------------------------------------------- browser activation hold (ADR-11330)

    /// Locks or unlocks one-shot playback for browser activation (spec 141 § 6). While locked,
    /// [`Audio::drain`] moves queued one-shots into a bounded hold instead of starting them on a
    /// suspended output; the first drain after unlocking starts only the fresh, newest ones
    /// ([`OneShotHoldBounds`](crate::OneShotHoldBounds)) and discards the rest, so a startup
    /// burst never plays. The browser glue drives this from
    /// [`AudioUnlock::audio_locked`](crate::AudioUnlock::audio_locked); native outputs never lock.
    pub fn set_activation_locked(&mut self, locked: bool) {
        self.activation_locked = locked;
    }

    /// True while one-shots are held for browser activation.
    pub fn activation_locked(&self) -> bool {
        self.activation_locked
    }

    /// One-shots waiting in the activation hold.
    pub fn held_one_shots(&self) -> usize {
        self.activation_hold.len()
    }

    /// One-shots the activation hold dropped (capacity, age or release bound) so far.
    pub fn discarded_held_one_shots(&self) -> u64 {
        self.activation_hold.discarded()
    }

    /// The activation hold's bounds.
    pub fn one_shot_hold_bounds(&self) -> crate::OneShotHoldBounds {
        self.activation_hold.bounds()
    }

    /// Replaces the activation hold's bounds (a smaller capacity drops the oldest now).
    pub fn set_one_shot_hold_bounds(&mut self, bounds: crate::OneShotHoldBounds) {
        self.activation_hold.set_bounds(bounds);
    }

    /// The sample rate the output mixer runs at, in Hz: the opened device's own rate (its default
    /// configuration, which need not match [`AudioSettings::sample_rate`]), or the settings' rate
    /// for the offline renderer. A resume onto another device updates it, and so does the next
    /// [`Self::tick`] after the output moved to a device with another rate on its own.
    #[must_use]
    pub fn output_sample_rate(&self) -> u32 {
        self.output_sample_rate
    }

    /// Reseeds [`StealPolicy::Random`] from `seed` on its own stream (`STEAL_STREAM`).
    ///
    /// Cue variation does not read this generator. The same seed and the same sequence of plays
    /// steal the same voices.
    pub fn set_world_seed(&mut self, seed: u64) {
        self.steal_rng = regia_core::math::Rng::with_stream(seed, STEAL_STREAM);
    }

    /// Voice counts from the latest reconcile.
    ///
    /// [`VoiceFrameCounts::frame_ready`](crate::VoiceFrameCounts::frame_ready) is false
    /// until a reconcile runs, and false again on a tick that skips reconcile because the mixer
    /// is down.
    #[must_use]
    pub fn voice_frame_counts(&self) -> crate::voices::VoiceFrameCounts {
        self.voices.frame_counts()
    }

    /// Picks up a rate change the output made without a suspend: the cpal backend reopens its
    /// stream on the new default device and reports that device's rate to the mixer, which the
    /// backend records. One relaxed load per tick. A running mixdown keeps the stream watch on
    /// its own rate; `end_mixdown` restores the output's.
    fn follow_output_rate(&mut self) {
        let Some(rate) = self.backend.opened_sample_rate() else {
            return;
        };
        if rate == self.output_sample_rate {
            return;
        }
        self.output_sample_rate = rate;
        if self.mixdown.is_none() {
            self.streams.set_sample_rate(rate);
        }
    }

    // --------------------------------------------------------------- one-shots (M3 slice API)

    /// Queues `clip` as a non-positional one-shot on `Master`.
    pub fn play(&mut self, clip: &SoundClip) -> Result<(), AudioError> {
        self.play_with(clip, None)
    }

    /// Queues `clip` as a one-shot at `position` (world space, metres); distance gain and
    /// panning are applied when it starts.
    pub fn play_at(&mut self, clip: &SoundClip, position: Vec3) -> Result<(), AudioError> {
        self.play_with(clip, Some(position))
    }

    fn play_with(&mut self, clip: &SoundClip, position: Option<Vec3>) -> Result<(), AudioError> {
        if clip.is_empty() {
            return Err(AudioError::EmptyClip);
        }
        self.queue.push(PlayRequest {
            asset: SoundAsset::from_clip(clip),
            params: PlaybackParams::default(),
            position,
            kind: VoiceKind::OneShot,
            cue: None,
            emitter: None,
            propagation: None,
            filter_cutoff_hz: None,
        });
        Ok(())
    }

    /// Queues `asset` with full playback parameters (2D: gain 1, centred).
    pub fn play_asset(&mut self, asset: &SoundAsset, params: PlaybackParams) -> Result<(), AudioError> {
        self.queue.push(PlayRequest {
            asset: asset.clone(),
            params,
            position: None,
            kind: VoiceKind::OneShot,
            cue: None,
            emitter: None,
            propagation: None,
            filter_cutoff_hz: None,
        });
        Ok(())
    }

    /// Starts `asset` now (2D, no queue) and returns its voice id, for hosts that stop, pause or
    /// retune the sounds they start ([`Audio::stop_voice`], [`Audio::pause_voice`], ...).
    /// [`Audio::play_asset`] queues the same play for the next drain and returns no id.
    pub fn start_asset(
        &mut self,
        asset: &SoundAsset,
        params: PlaybackParams,
    ) -> Result<SoundInstanceId, AudioError> {
        self.start_flat_asset(asset, params, VoiceKind::OneShot)
    }

    /// Starts host-scheduled speech that cannot be virtualized by the voice budget.
    /// Use the returned id with `stop_voice` to cancel or replace a line. Routing is taken
    /// from `params` as usual (use `PlaybackParams::on_bus("Voice")` for speech ducking).
    ///
    /// # Errors
    /// Returns `PlayFailed` before starting when protected reservations fill the hard voice
    /// cap or output is suspended. Other playback errors are the same as `start_asset`.
    #[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
    pub fn start_asset_protected(
        &mut self,
        asset: &SoundAsset,
        params: PlaybackParams,
    ) -> Result<SoundInstanceId, AudioError> {
        if self.mixer_down()
            || self
                .voices
                .entries
                .iter()
                .filter(|entry| {
                    entry.kind == VoiceKind::ProtectedSpeech
                        && !entry.stopping
                        && entry.instance.as_ref().is_none_or(|i| !i.is_stopped())
                })
                .count()
                >= self.voices.limit()
        {
            return Err(AudioError::PlayFailed(
                "protected speech has no available voice slot or output".into(),
            ));
        }
        self.start_flat_asset(asset, params, VoiceKind::ProtectedSpeech)
    }

    #[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
    fn start_flat_asset(
        &mut self,
        asset: &SoundAsset,
        mut params: PlaybackParams,
        kind: VoiceKind,
    ) -> Result<SoundInstanceId, AudioError> {
        let bus = resolved_params_bus(&mut params, Some(asset));
        let instance = self.play_on_bus(&bus, asset, &params)?;
        let id = self.register_voice(asset.clone(), params, kind, None, 1.0, instance, None);
        self.played_count += 1;
        Ok(id)
    }

    /// [`Audio::play_asset_at`] started now, for hosts that follow or stop the voice. `Ok(None)`
    /// when no path reaches the listener (out of range, airless), so nothing plays.
    pub fn start_asset_at(
        &mut self,
        asset: &SoundAsset,
        params: PlaybackParams,
        position: Vec3,
        emitter: &AudioEmitter,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        let id = self.start_request(PlayRequest {
            asset: asset.clone(),
            params,
            position: Some(position),
            kind: VoiceKind::OneShot,
            cue: None,
            emitter: Some(emitter.clone()),
            propagation: None,
            filter_cutoff_hz: None,
        })?;
        self.played_count += 1;
        Ok(id)
    }

    /// Queues `asset` at a world position with emitter parameters (distance gain, panning, cone).
    pub fn play_asset_at(
        &mut self,
        asset: &SoundAsset,
        params: PlaybackParams,
        position: Vec3,
        emitter: &AudioEmitter,
    ) -> Result<(), AudioError> {
        self.queue.push(PlayRequest {
            asset: asset.clone(),
            params,
            position: Some(position),
            kind: VoiceKind::OneShot,
            cue: None,
            emitter: Some(emitter.clone()),
            propagation: None,
            filter_cutoff_hz: None,
        });
        Ok(())
    }

    /// Drains the queued one-shots into the backend. Called by the drain system once per frame;
    /// tools and tests driving [`Audio`] without an app call it directly.
    pub fn drain(&mut self) {
        let _span = tracing::info_span!("audio_drain", queued = self.queue.len()).entered();
        let _mem = regia_core::memory::enter(regia_core::memory::Subsystem::Audio);
        self.backend
            .set_flame_context(regia_core::profiling::TaskFlameContext::capture_current());
        let mut accepted = 0;
        self.drain_frames += 1;
        if self.activation_locked {
            // Browser output still locked: hold, bounded, rather than burst on unlock.
            for request in std::mem::take(&mut self.queue) {
                self.activation_hold.push(self.drain_frames, request);
            }
            return;
        }
        let mut queue: Vec<PlayRequest> = if self.activation_hold.is_empty() {
            Vec::new()
        } else {
            self.activation_hold.release(self.drain_frames)
        };
        queue.append(&mut self.queue);
        let mut rejected = 0u64;
        for request in queue {
            let label = request.asset.label().to_string();
            match self.start_request(request) {
                Ok(_) => accepted += 1,
                // A full mixer refuses every play of the frame, frame after frame: one WARN
                // opens the streak, the rest go to debug and the count.
                Err(error) if self.rejecting || rejected > 0 => {
                    tracing::debug!(target: "regia_audio", sound = %label, "one-shot not started: {error}");
                    rejected += 1;
                }
                Err(error) => {
                    tracing::warn!(
                        target: "regia_audio",
                        sound = %label,
                        "one-shot not started: {error} (further refusals until a drain starts every \
                         play are logged at debug; see `rejected_count`)"
                    );
                    rejected += 1;
                }
            }
        }
        self.rejecting = rejected > 0;
        self.rejected_count += rejected;
        self.played_count += accepted;
        if accepted > 0 {
            tracing::debug!(target: "regia_audio", accepted, "one-shots started");
        }
    }

    /// Starts one drained request (spatialisation for positional plays happens here).
    fn start_request(&mut self, request: PlayRequest) -> Result<Option<SoundInstanceId>, AudioError> {
        let _span = tracing::info_span!("audio_start_voice").entered();
        // Positional sounds travel through the level's medium (airborne and ground paths).
        if request.position.is_some() {
            return self.start_propagated(request);
        }
        let mut params = request.params;
        let bus = resolved_params_bus(&mut params, Some(&request.asset));
        let instance = self.play_on_bus(&bus, &request.asset, &params)?;
        Ok(Some(self.register_voice(
            request.asset,
            params,
            request.kind,
            request.cue,
            1.0,
            instance,
            None,
        )))
    }

    /// A position in the played log that survives the cap's half-drain: every entry ever
    /// logged up to now, dropped ones included. [`Self::truncate_played_log`] goes back to it.
    pub(crate) fn played_log_mark(&self) -> usize {
        self.played_log_dropped + self.played_log.len()
    }

    /// Drops every played entry logged after `mark` (from [`Self::played_log_mark`]), even when
    /// the cap drained the log in between: a request's own entries are always the newest, and
    /// the half-drain never reaches them (it keeps at least half the cap).
    pub(crate) fn truncate_played_log(&mut self, mark: usize) {
        self.played_log
            .truncate(mark.saturating_sub(self.played_log_dropped));
    }

    /// Registers a started voice in the manager.
    #[allow(clippy::too_many_arguments)]
    fn register_voice(
        &mut self,
        asset: SoundAsset,
        params: PlaybackParams,
        kind: VoiceKind,
        cue: Option<Arc<str>>,
        gain: f32,
        mut instance: SoundInstance,
        record_position: Option<Vec3>,
    ) -> SoundInstanceId {
        let _span = tracing::trace_span!("audio_register_voice").entered();
        // Completion releases a slot for every kind of new play, even between engine ticks.
        let prune_span = tracing::trace_span!("audio_register_prune").entered();
        self.voices.prune_finished();
        drop(prune_span);
        // A voice the mixer has not rendered yet can stop without a declick fade (ADR-544).
        instance.watch_render_clock(self.backend.limiter().render_clock());
        let priority = params
            .priority
            .filter(|p| p.is_finite())
            .unwrap_or(priority_for(kind))
            .clamp(-1_000_000.0, 1_000_000.0);
        let base_volume_db = params.volume_db;
        let start_offset_secs = params.start_offset_secs;
        let sample_rate = asset.sample_rate();
        if kind == VoiceKind::OneShot {
            self.played_log.push(PlayedOneShot {
                clip_len: (asset.duration_secs() * f64::from(sample_rate)) as usize,
                sample_rate,
                position: record_position,
            });
            if self.played_log.len() > Self::PLAYED_LOG_CAP {
                // A diagnostics tail for tests and tools, not a session-long history: drop
                // the oldest half at once so the amortized cost per play stays constant. The
                // drop count keeps marks taken before it valid (`truncate_played_log`).
                self.played_log.drain(..Self::PLAYED_LOG_CAP / 2);
                self.played_log_dropped += Self::PLAYED_LOG_CAP / 2;
            }
        }
        let id = self.voices.push(VoiceEntry {
            id: SoundInstanceId(0),
            kind,
            bus: Arc::from(params.bus.as_deref().unwrap_or("Master")),
            cue,
            asset,
            params,
            base_volume_db,
            emitter_pitch: 1.0,
            host_volume: false,
            host_pitch: false,
            host_pan: false,
            gain,
            priority,
            instance: Some(instance),
            filter_track: None,
            virtual_cursor_secs: start_offset_secs,
            age_secs: 0.0,
            stopping: false,
            paused: false,
            held: false,
        });
        // A voice that starts on a frozen bus during a gameplay pause is held at once (ADR-10105).
        self.hold_new_voice(id);
        // The voice budget is enforced the moment a voice starts, not on the next tick: a burst
        // of one-shots within one frame must not exceed the limit even transiently (spec § 3).
        let _budget_span = tracing::trace_span!("audio_register_budget").entered();
        self.voices.enforce_budget();
        id
    }

    /// Plays `asset` on its bus, returning the live handle.
    fn play_on_bus(
        &mut self,
        bus: &str,
        asset: &SoundAsset,
        params: &PlaybackParams,
    ) -> Result<SoundInstance, AudioError> {
        self.backend
            .set_flame_context(regia_core::profiling::TaskFlameContext::capture_current());
        play_data_on(&mut self.buses, bus, asset.play_data(params)?)
    }

    /// Plays `asset` on a one-off low-pass child track under `bus` (the patch-layer pattern).
    /// The returned track handle must be kept (on the voice) until the sound finishes: kira removes a
    /// persisting track dropped while its arena is still empty. Falls back to the plain bus when
    /// the bus cannot host a child track.
    fn play_filtered(
        &mut self,
        bus: &str,
        asset: &SoundAsset,
        params: &PlaybackParams,
        cutoff_hz: f32,
    ) -> Result<(SoundInstance, Option<TrackHandle>), AudioError> {
        match self.buses.add_child_track(bus, low_pass_track(cutoff_hz)) {
            Some(mut track) => {
                let instance = play_data_on_track(&mut track, asset.play_data(params)?)?;
                Ok((instance, Some(track)))
            }
            None => {
                if !self.buses.contains(bus) {
                    return Err(AudioError::UnknownBus(bus.into()));
                }
                tracing::warn!(target: "regia_audio", "cue filter track unavailable on `{bus}`, playing unfiltered");
                Ok((self.play_on_bus(bus, asset, params)?, None))
            }
        }
    }

    // --------------------------------------------------------------- buses / snapshots / ducking

    /// Sets a bus volume directly (user sliders); snapshot-independent base.
    /// A zero fade submits the composed level to the mixer immediately, before the next tick.
    ///
    /// # Errors
    ///
    /// [`AudioError::UnknownBus`] for a bus the layout does not define; [`AudioError::Invalid`]
    /// for a non-finite `db` (NaN or an infinity would poison the bus blend and every voice
    /// on the bus; mute the bus for silence). Either way the bus keeps its volume.
    pub fn set_bus_volume(&mut self, bus: &str, db: f32, fade: Duration) -> Result<(), AudioError> {
        let Some(blend) = self.bus_mix.get_mut(bus) else {
            return Err(AudioError::UnknownBus(bus.into()));
        };
        if !db.is_finite() {
            return Err(AudioError::Invalid(format!(
                "bus `{bus}` volume must be a finite dB value, got {db}"
            )));
        }
        self.user_base_db.insert(bus.to_string(), db);
        blend.target_db = self.snapshots.target_volume_db(bus, db);
        blend.rate_db_per_sec = rate_for(blend.current_db, blend.target_db, fade.as_secs_f32());
        if fade.is_zero() {
            let focus_offset = self.focus_duck_offset(bus);
            let muted = self.snapshots.target_mute(bus).unwrap_or(self.bus_mix[bus].muted);
            let duck_offset = self.duck.offsets().get(bus).copied().unwrap_or(0.0);
            let blend = self.bus_mix.get_mut(bus).expect("bus checked above");
            blend.current_db = blend.target_db;
            let db = if muted {
                -100.0
            } else {
                blend.current_db + duck_offset + focus_offset
            };
            self.buses.set_volume(bus, db, Duration::ZERO);
            blend.last_applied_db = db;
            blend.volume_revision = blend.volume_revision.wrapping_add(1);
        }
        Ok(())
    }

    /// The bus's current volume target (dB).
    pub fn bus_volume(&self, bus: &str) -> Result<f32, AudioError> {
        self.bus_mix
            .get(bus)
            .map(|b| b.target_db)
            .ok_or_else(|| AudioError::UnknownBus(bus.into()))
    }

    /// Mutes or unmutes a bus.
    pub fn set_bus_mute(&mut self, bus: &str, mute: bool) -> Result<(), AudioError> {
        let Some(blend) = self.bus_mix.get_mut(bus) else {
            return Err(AudioError::UnknownBus(bus.into()));
        };
        blend.muted = mute;
        Ok(())
    }

    /// Whether a bus is muted (`None` when the layout does not define it).
    pub fn bus_muted(&self, bus: &str) -> Option<bool> {
        self.bus_mix.get(bus).map(|b| b.muted)
    }

    /// Applies the user's settings-screen volumes and mutes (spec § 1: chosen buses as
    /// sliders), blended in over `fade`. Buses the layout does not define are skipped; this
    /// composes with snapshots (it is the snapshot-independent base).
    pub fn apply_user_settings(&mut self, settings: &crate::settings::AudioUserSettings, fade: Duration) {
        for (bus, db) in &settings.bus_volumes {
            if let Err(error) = self.set_bus_volume(bus, *db, fade) {
                tracing::warn!(target: "regia_audio", "user settings for bus `{bus}` skipped: {error}");
            }
        }
        // Mute state follows the list exactly: buses not in `muted` are unmuted.
        let names: Vec<String> = self.bus_mix.keys().cloned().collect();
        for bus in names {
            let _ = self.set_bus_mute(&bus, settings.muted.contains(&bus));
        }
    }

    /// Registers a snapshot.
    pub fn register_snapshot(&mut self, snapshot: crate::snapshot::AudioSnapshot) {
        self.snapshots.register(snapshot);
    }

    /// Pushes a snapshot, blending bus volumes over `fade`
    /// (`audio.push_snapshot("Underwater", 0.5)`).
    pub fn push_snapshot(&mut self, name: &str, fade: Duration) -> Result<(), AudioError> {
        self.snapshots.push(name)?;
        self.retarget_blends(fade);
        self.retarget_filters(fade);
        self.retarget_sends(fade);
        Ok(())
    }

    /// Pops the top snapshot, blending back over `fade`.
    pub fn pop_snapshot(&mut self, fade: Duration) -> Result<(), AudioError> {
        self.snapshots.pop()?;
        self.retarget_blends(fade);
        self.retarget_filters(fade);
        self.retarget_sends(fade);
        Ok(())
    }

    /// Points every bus filter at the active snapshot's cutoff, or at the layout's authored
    /// cutoff when the snapshot does not name the bus.
    fn retarget_filters(&mut self, fade: Duration) {
        let names: Vec<String> = self.bus_mix.keys().cloned().collect();
        for bus in names {
            match self.snapshots.target_filter_cutoff(&bus) {
                Some(cutoff) => {
                    self.buses.set_filter_cutoffs(&bus, cutoff, fade);
                }
                None => {
                    self.buses.restore_filter_cutoffs(&bus, fade);
                }
            }
        }
    }

    /// The active snapshot's name.
    pub fn active_snapshot(&self) -> Option<&str> {
        self.snapshots.active()
    }

    /// Whether a snapshot named `name` is registered.
    pub fn has_snapshot(&self, name: &str) -> bool {
        self.snapshots.get(name).is_some()
    }

    /// Whether the snapshot `name` is on the stack (active or under another snapshot).
    pub fn snapshot_pushed(&self, name: &str) -> bool {
        self.snapshots.is_pushed(name)
    }

    /// Takes the snapshot `name` off the stack wherever it sits (unlike [`Self::pop_snapshot`],
    /// which takes the top), blending to the new top over `fade`. Returns whether it was on the
    /// stack; the snapshot stays registered.
    pub fn remove_snapshot(&mut self, name: &str, fade: Duration) -> bool {
        if !self.snapshots.remove(name) {
            return false;
        }
        self.retarget_blends(fade);
        self.retarget_filters(fade);
        self.retarget_sends(fade);
        true
    }

    /// The low-pass cutoff the active snapshot sets on `bus`, Hz (`None`: the layout's own).
    pub fn snapshot_filter_cutoff(&self, bus: &str) -> Option<f64> {
        self.snapshots.target_filter_cutoff(bus)
    }

    /// The send level the active snapshot sets from `bus` into `send`, dB (`None`: the
    /// layout's own).
    pub fn snapshot_send_db(&self, bus: &str, send: &str) -> Option<f32> {
        self.snapshots.target_send(bus, send)
    }

    fn retarget_blends(&mut self, fade: Duration) {
        let fade_secs = fade.as_secs_f32();
        let names: Vec<String> = self.bus_mix.keys().cloned().collect();
        for bus in names {
            let base = self.user_base_db.get(&bus).copied().unwrap_or(0.0);
            let Some(blend) = self.bus_mix.get_mut(&bus) else {
                continue;
            };
            blend.target_db = self.snapshots.target_volume_db(&bus, base);
            blend.rate_db_per_sec = rate_for(blend.current_db, blend.target_db, fade_secs);
        }
    }

    // --------------------------------------------------------------- cues

    /// Registers a cue for [`Audio::play_cue`].
    pub fn register_cue(&mut self, cue: SoundCue) {
        self.cue_runtime.insert(
            Arc::from(cue.name.as_str()),
            CueRuntime {
                selector: CueSelector::new(&cue),
                cooldown_until_secs: 0.0,
                starts: 0,
                starts_tick: 0,
            },
        );
        self.cues.insert(Arc::from(cue.name.as_str()), cue);
    }

    /// True when a cue named `name` is registered on this mixer.
    #[must_use]
    pub fn has_cue(&self, name: &str) -> bool {
        self.cues.contains_key(name)
    }

    /// Plays a seeded 2D cue with caller volume (dB) and pitch offsets, optionally overriding the
    /// cue's bus for this play only.
    ///
    /// # Errors
    /// Returns the same errors as [`Audio::play_cue_seeded`], including an unknown cue or bus.
    pub fn play_cue_seeded_flat_with_bus(
        &mut self,
        name: &str,
        seed: u64,
        volume_offset_db: f32,
        pitch_multiplier: f32,
        bus: Option<&str>,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_placed_with_bus(
            name,
            Some(seed),
            CuePlace::FlatOffset {
                volume_db: if volume_offset_db.is_finite() {
                    volume_offset_db
                } else {
                    0.0
                },
                pitch: if pitch_multiplier.is_finite() && pitch_multiplier > 0.0 {
                    pitch_multiplier
                } else {
                    1.0
                },
            },
            bus,
        )
    }

    /// Plays a registered cue: cooldown, variation limits and steal policy apply. Returns the
    /// started voice, or `None` when the cue refused to play (cooldown, limit with
    /// [`StealPolicy::None`], unknown name is an error).
    pub fn play_cue(&mut self, name: &str) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_inner(name, None)
    }

    /// Like [`Audio::play_cue`], but the pick and the pitch/volume variation are drawn from a
    /// generator seeded with `seed` (and the cue name) instead of the shared audio generator, so
    /// the same seed with the same cue history replays the same variation. Derive the seed from
    /// the gameplay event with [`crate::cue_event_seed`]; never from a clock.
    pub fn play_cue_seeded(&mut self, name: &str, seed: u64) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_inner(name, Some(seed))
    }

    /// [`Audio::play_cue_seeded`] with the seed derived from an event id and sim tick.
    pub fn play_cue_event(
        &mut self,
        name: &str,
        event_id: u64,
        tick: u64,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_inner(name, Some(crate::cue::cue_event_seed(event_id, tick)))
    }

    fn play_cue_inner(
        &mut self,
        name: &str,
        seed: Option<u64>,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_placed(name, seed, CuePlace::Flat)
    }

    /// Plays a registered cue as a one-shot at a world position with emitter spatial parameters
    /// (distance gain, panning, cone) through the level's propagation medium — spec 16 § 3,
    /// `play_at(cue, …)`. Cooldown, variation limits and steal policy apply as in
    /// [`Audio::play_cue`] (a steal happens only once this play started), and so does the cue's
    /// authored low-pass. A play that takes the airborne and the ground path counts once toward
    /// the cue's limit. Returns the started voice, or `None` when the cue refused (cooldown,
    /// limit with [`StealPolicy::None`]) or nothing audible reaches the listener (out of range,
    /// airless); a refused, failed or inaudible play does not consume the cue's pick.
    /// The emitter's `volume_db` adds to the picked cue level; its `pitch` multiplies the rate.
    pub fn play_cue_at(
        &mut self,
        name: &str,
        position: Vec3,
        emitter: &AudioEmitter,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_placed(
            name,
            None,
            CuePlace::At {
                position,
                emitter: emitter.clone(),
            },
        )
    }

    /// [`Audio::play_cue_at`] with a deterministic seed (see [`Audio::play_cue_seeded`]).
    pub fn play_cue_seeded_at(
        &mut self,
        name: &str,
        seed: u64,
        position: Vec3,
        emitter: &AudioEmitter,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_placed(
            name,
            Some(seed),
            CuePlace::At {
                position,
                emitter: emitter.clone(),
            },
        )
    }

    /// Plays a seeded positional cue on `bus` for this play only. The registered cue's
    /// authored bus is unchanged; variation, filters, cooldown, concurrency limits and
    /// rollback rules still apply.
    /// Used by data-driven notify rows that supply a bus override.
    ///
    /// # Errors
    /// The same errors as [`Audio::play_cue_seeded_at`], including an unknown cue or bus.
    #[tracing::instrument(skip_all, name = "audio_cue_bus_override")]
    pub fn play_cue_seeded_at_with_bus(
        &mut self,
        name: &str,
        seed: u64,
        position: Vec3,
        emitter: &AudioEmitter,
        bus: &str,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_placed_with_bus(
            name,
            Some(seed),
            CuePlace::At {
                position,
                emitter: emitter.clone(),
            },
            Some(bus),
        )
    }

    /// [`Audio::play_cue_seeded_at`] with the seed derived from an event id and sim tick.
    pub fn play_cue_event_at(
        &mut self,
        name: &str,
        event_id: u64,
        tick: u64,
        position: Vec3,
        emitter: &AudioEmitter,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_placed(
            name,
            Some(crate::cue::cue_event_seed(event_id, tick)),
            CuePlace::At {
                position,
                emitter: emitter.clone(),
            },
        )
    }

    /// Plays a registered cue attached to an entity's emitter: the pick follows the entity every
    /// frame — spec 16 § 3, `play_on(entity, cue)` — spatialised by `emitter`. The cue's
    /// variation (pitch/volume), bus, limits and authored low-pass apply; the low-pass track
    /// sits under the emitter's own track, so the emitter's occlusion filter still applies on
    /// top (ADR-5977). Returns the started voice, or `None` when the cue refused.
    pub fn play_cue_on(
        &mut self,
        name: &str,
        entity: Entity,
        emitter: &AudioEmitter,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_placed(
            name,
            None,
            CuePlace::On {
                entity,
                emitter: emitter.clone(),
            },
        )
    }

    /// [`Audio::play_cue_on`] with a deterministic seed (see [`Audio::play_cue_seeded`]).
    pub fn play_cue_seeded_on(
        &mut self,
        name: &str,
        seed: u64,
        entity: Entity,
        emitter: &AudioEmitter,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_placed(
            name,
            Some(seed),
            CuePlace::On {
                entity,
                emitter: emitter.clone(),
            },
        )
    }

    /// [`Audio::play_cue_seeded_on`] with the seed derived from an event id and sim tick.
    pub fn play_cue_event_on(
        &mut self,
        name: &str,
        event_id: u64,
        tick: u64,
        entity: Entity,
        emitter: &AudioEmitter,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_placed(
            name,
            Some(crate::cue::cue_event_seed(event_id, tick)),
            CuePlace::On {
                entity,
                emitter: emitter.clone(),
            },
        )
    }

    /// Shared cue-play path: pick a variation (cooldown, limit and steal policy apply), play it
    /// where `place` directs, then commit the cooldown/caption. Returns the started voice, or
    /// `None` when the cue refused or (for a positional play) nothing is audible.
    fn play_cue_placed(
        &mut self,
        name: &str,
        seed: Option<u64>,
        place: CuePlace,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        self.play_cue_placed_with_bus(name, seed, place, None)
    }

    fn play_cue_placed_with_bus(
        &mut self,
        name: &str,
        seed: Option<u64>,
        place: CuePlace,
        bus_override: Option<&str>,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        let _span = tracing::trace_span!("audio_cue_play").entered();
        if self.cues.contains_key(name) {
            let gate_span = tracing::trace_span!("audio_cue_gate").entered();
            // A positional play nothing can hear never makes a voice: no pick, no allocation
            // (the outcome is the same `None` the solver would give after the pick).
            if let CuePlace::At { position, emitter } = &place
                && self.surely_inaudible(*position, emitter, None)
            {
                self.culled_inaudible += 1;
                return Ok(None);
            }
            if self.cue_start_limited(name, &place) {
                self.rate_limited += 1;
                return Ok(None);
            }
            drop(gate_span);
        }
        let pick_span = tracing::trace_span!("audio_cue_pick").entered();
        let Some(mut pick) = self.prepare_cue(name, seed)? else {
            return Ok(None);
        };
        drop(pick_span);
        if let Some(bus) = bus_override {
            pick.params.bus = Some(bus.into());
        }
        let duration_secs = pick.asset.duration_secs();
        let played = self.play_cue_pick(&pick, place);
        match played {
            Ok(Some(id)) => {
                // Steal only now: the new play started and is audible. A refused, failed or
                // out-of-range play leaves the voice it would have replaced alone.
                if let Some(victim) = pick.steal_victim {
                    self.stop_cue_play(victim, pick.steal_fade);
                }
                self.commit_cue_play(&pick, id, name, duration_secs);
                Ok(Some(id))
            }
            // The pick did not lead to a voice (the play failed, or a positional play reached
            // nothing audible): restore the selector so the entry is not consumed (sequential
            // cues would otherwise skip it forever; the same rollback on every place).
            Ok(None) | Err(_) => {
                if let Some(runtime) = self.cue_runtime.get_mut(&pick.key) {
                    runtime.selector = pick.selector_before.clone();
                }
                played
            }
        }
    }

    /// Plays a prepared pick where `place` directs (no bookkeeping: see `play_cue_placed`).
    fn play_cue_pick(
        &mut self,
        pick: &CuePick,
        place: CuePlace,
    ) -> Result<Option<SoundInstanceId>, AudioError> {
        Ok(match place {
            CuePlace::Flat | CuePlace::FlatOffset { .. } => {
                let mut params = pick.params.clone();
                if let CuePlace::FlatOffset { volume_db, pitch } = place {
                    params.volume_db += volume_db;
                    params.pitch *= pitch;
                }
                let bus = resolved_params_bus(&mut params, Some(&pick.asset));
                let (instance, filter_track) = match pick.filter_cutoff_hz {
                    None => (self.play_on_bus(&bus, &pick.asset, &params)?, None),
                    Some(cutoff) => self.play_filtered(&bus, &pick.asset, &params, cutoff)?,
                };
                let id = self.register_voice(
                    pick.asset.clone(),
                    params,
                    VoiceKind::OneShot,
                    Some(pick.key.clone()),
                    1.0,
                    instance,
                    None,
                );
                if let Some(entry) = self.voices.get_mut(id) {
                    entry.filter_track = filter_track;
                }
                Some(id)
            }
            CuePlace::At { position, emitter } => {
                let mut params = pick.params.clone();
                params.volume_db += emitter.volume_db;
                params.pitch *= emitter.pitch;
                let request = PlayRequest {
                    asset: pick.asset.clone(),
                    params,
                    position: Some(position),
                    kind: VoiceKind::OneShot,
                    cue: Some(pick.key.clone()),
                    emitter: Some(emitter),
                    propagation: None,
                    // The cue's authored low-pass applies to a positional play too (ADR-5926).
                    filter_cutoff_hz: pick.filter_cutoff_hz,
                };
                // Positional plays travel through the medium (airborne and ground paths).
                self.start_request(request)?
            }
            CuePlace::On { entity, emitter } => {
                // The cue's authored low-pass applies to an attached play too, on a sub-track of
                // the emitter's track so occlusion still stacks on it (ADR-5977).
                let id = self.start_emitter_voice(
                    entity,
                    pick.asset.clone(),
                    &emitter,
                    pick.params.clone(),
                    pick.filter_cutoff_hz,
                )?;
                if let Some(entry) = self.voices.get_mut(id) {
                    entry.cue = Some(pick.key.clone());
                }
                Some(id)
            }
        })
    }

    /// Live plays of cue `name`, in voice-list order. A positional play's second path voice is
    /// omitted while its play's first voice is live, matching [`Self::cue_plays_active`].
    fn cue_play_ids(&self, name: &str) -> Vec<SoundInstanceId> {
        self.voices
            .iter()
            .filter(|entry| entry.instance.is_some() && entry.cue.as_deref() == Some(name))
            .filter(|entry| {
                !self
                    .path_primary(entry.id)
                    .and_then(|primary| self.voices.get(primary))
                    .is_some_and(|primary| primary.instance.is_some())
            })
            .map(|entry| entry.id)
            .collect()
    }

    /// Live plays of cue `name`: its voices with a live handle, where a positional play's second
    /// path voice counts only while its play's first voice is not live (one play, one count,
    /// whether it took the airborne path, the ground path or both).
    fn cue_plays_active(&self, name: &str) -> usize {
        self.voices
            .iter()
            .filter(|entry| entry.instance.is_some() && entry.cue.as_deref() == Some(name))
            .filter(|entry| {
                !self
                    .path_primary(entry.id)
                    .and_then(|primary| self.voices.get(primary))
                    .is_some_and(|primary| primary.instance.is_some())
            })
            .count()
    }

    /// Stops the cue play `victim` belongs to: the voice and the other path voice of the same
    /// positional play, if any.
    fn stop_cue_play(&mut self, victim: SoundInstanceId, fade: Duration) {
        let primary = self.path_primary(victim).unwrap_or(victim);
        let companion = self
            .voices
            .iter()
            .find(|entry| entry.id != primary && self.path_primary(entry.id) == Some(primary))
            .map(|entry| entry.id);
        self.stop_voice(primary, fade);
        if let Some(companion) = companion {
            self.stop_voice(companion, fade);
        }
    }

    /// Everything up to the pick: unknown name, empty cue, cooldown, max-concurrent (the steal
    /// victim is chosen here and stopped by the caller once the play started). Returns `None`
    /// when the play is refused, the pick otherwise.
    fn prepare_cue(&mut self, name: &str, seed: Option<u64>) -> Result<Option<CuePick>, AudioError> {
        // The registered key is shared, not allocated again per play.
        let Some(key) = self.cues.get_key_value(name).map(|(key, _)| key.clone()) else {
            return Err(AudioError::UnknownEntry(name.into()));
        };
        // A cue built in Rust may have no entries; there is nothing to pick.
        if self.cues[&key].entries.is_empty() {
            return Ok(None);
        }
        if self.now_secs < self.cue_runtime.get(&key).map_or(0.0, |r| r.cooldown_until_secs) {
            return Ok(None);
        }
        let (max_concurrent, steal, cooldown) = {
            let cue = &self.cues[&key];
            (cue.max_concurrent, cue.steal, cue.cooldown)
        };
        let mut steal_victim = None;
        let steal_fade = if steal == StealPolicy::Random {
            Duration::ZERO
        } else {
            Duration::from_millis(10)
        };
        if let Some(max) = max_concurrent
            && self.cue_plays_active(name) >= max
        {
            steal_victim = match steal {
                StealPolicy::None => return Ok(None),
                StealPolicy::Oldest => self.voices.oldest_of_cue(name),
                StealPolicy::Quietest => self.voices.quietest_of_cue(name),
                StealPolicy::Random => {
                    let live = self.cue_play_ids(name);
                    self.steal_rng.choose(&live).copied()
                }
            };
        }

        let mut seeded = seed.map(|seed| {
            // One stream per cue name so two cues fired by the same event vary independently.
            let stream = name.bytes().fold(0xCBF2_9CE4_8422_2325_u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01B3)
            });
            regia_core::math::Rng::with_stream(seed, stream)
        });
        let (asset, params, selector_before) = {
            let runtime = &mut self.cue_runtime.get_mut(&key).expect("checked above");
            // The pick commits the selector (no-repeat window, shuffle bag, sequential cursor);
            // a play that fails afterwards must not consume it, so it can be rolled back.
            let selector_before = runtime.selector.clone();
            let cue = &self.cues[&key];
            let rng = seeded.as_mut().unwrap_or(&mut self.rng);
            let pick = runtime.selector.pick(rng);
            let mut params = PlaybackParams {
                bus: cue.bus.clone(),
                volume_db: cue.volume_db,
                ..PlaybackParams::default()
            };
            runtime.selector.vary(&mut params, rng);
            let asset = cue.entries[pick].asset.clone();
            (asset, params, selector_before)
        };
        let filter_cutoff_hz = self.cues[&key].effective_filter_cutoff_hz();
        let caption = self.cues[&key].caption.clone();
        Ok(Some(CuePick {
            key,
            asset,
            params,
            filter_cutoff_hz,
            caption,
            cooldown,
            selector_before,
            steal_victim,
            steal_fade,
        }))
    }

    /// Finishes a started cue play: commits the cooldown only now (a rejected or inaudible play
    /// must not silence the cue for the window), counts the play and queues its caption once
    /// (ADR-1697).
    fn commit_cue_play(&mut self, pick: &CuePick, id: SoundInstanceId, name: &str, duration_secs: f64) {
        let tick = self.cue_tick;
        if let Some(runtime) = self.cue_runtime.get_mut(&pick.key) {
            if !pick.cooldown.is_zero() {
                runtime.cooldown_until_secs = self.now_secs + pick.cooldown.as_secs_f64();
            }
            if runtime.starts_tick != tick {
                runtime.starts_tick = tick;
                runtime.starts = 0;
            }
            runtime.starts = runtime.starts.saturating_add(1);
        }
        self.played_count += 1;
        if let Some(caption) = pick.caption.clone() {
            self.cue_captions.push(crate::cue::CueCaptionPlay {
                cue: name.to_string(),
                caption,
                instance: id,
                duration_secs,
            });
        }
    }

    /// True when cue `name` has used its start limit for this tick at `place`.
    fn cue_start_limited(&self, name: &str, place: &CuePlace) -> bool {
        let limit = match self.cue_starts_limits.get(name) {
            Some(limit) => *limit,
            None if matches!(place, CuePlace::Flat) => None,
            None => self.cue_starts_default,
        };
        let Some(limit) = limit else {
            return false;
        };
        self.cue_runtime
            .get(name)
            .is_some_and(|runtime| runtime.starts_tick == self.cue_tick && runtime.starts >= limit)
    }

    /// Sets cue `name`'s start limit per tick, for every place it plays (flat, positional,
    /// attached): `Some(n)` refuses the play past `n` starts in one tick, `None` lifts the limit.
    /// Overrides [`Self::set_default_cue_starts_per_tick`]. The setting survives a re-registration
    /// of the cue. Only started plays count; refused and inaudible ones do not.
    pub fn set_cue_starts_per_tick(&mut self, name: &str, limit: Option<u32>) {
        self.cue_starts_limits.insert(Arc::from(name), limit);
    }

    /// Removes cue `name`'s start limit override, so the default applies again.
    pub fn clear_cue_starts_per_tick(&mut self, name: &str) {
        self.cue_starts_limits.remove(name);
    }

    /// The default start limit per tick of a cue's positional plays (cues without an override);
    /// `None` is unlimited. Starts at [`DEFAULT_CUE_STARTS_PER_TICK`].
    pub fn set_default_cue_starts_per_tick(&mut self, limit: Option<u32>) {
        self.cue_starts_default = limit;
    }

    /// The default start limit per tick of a cue's positional plays; `None` is unlimited.
    #[must_use]
    pub fn default_cue_starts_per_tick(&self) -> Option<u32> {
        self.cue_starts_default
    }

    /// The start limit per tick that applies to cue `name`'s positional plays.
    #[must_use]
    pub fn cue_starts_per_tick(&self, name: &str) -> Option<u32> {
        match self.cue_starts_limits.get(name) {
            Some(limit) => *limit,
            None => self.cue_starts_default,
        }
    }

    /// Takes the cue plays that carry a caption since the last call, oldest first. A game (or
    /// `regia_framework::conversation`) turns each into a caption message.
    pub fn take_cue_captions(&mut self) -> Vec<crate::cue::CueCaptionPlay> {
        std::mem::take(&mut self.cue_captions)
    }

    /// Stops a voice (fade) and marks it for removal.
    pub fn stop_voice(&mut self, id: SoundInstanceId, fade: Duration) {
        self.voices.note_finished_events();
        if let Some(entry) = self.voices.get_mut(id) {
            entry.stopping = true;
            if let Some(mut instance) = entry.instance.take() {
                instance.stop(fade);
            }
            self.voices.note_stopping(id);
        }
    }

    /// Pauses a voice, fading to silence over `fade` (spec § 2: the `SoundInstance` handle
    /// API, addressed by the id returned from the play/cue calls). The pause survives the
    /// internal replays that rebuild an emitter's track and a virtualise/revive round trip:
    /// they re-apply it, so the voice is never heard again until [`Audio::resume_voice`].
    pub fn pause_voice(&mut self, id: SoundInstanceId, fade: Duration) {
        if let Some(entry) = self.voices.get_mut(id) {
            entry.paused = true;
            if let Some(instance) = entry.instance.as_mut() {
                instance.pause(fade);
            }
        }
    }

    /// Resumes a paused voice, fading in over `fade`.
    pub fn resume_voice(&mut self, id: SoundInstanceId, fade: Duration) {
        if let Some(entry) = self.voices.get_mut(id) {
            entry.paused = false;
            if let Some(instance) = entry.instance.as_mut() {
                instance.resume(fade);
            }
        }
    }

    /// Retimes a voice's volume in dB (e.g. a live tween on a cue pick).
    /// For positional one-shots (on both paths) and emitter voices this is the source level
    /// before attenuation; an emitter voice keeps it over `AudioEmitter::volume_db` on later
    /// syncs (ADR-11865).
    pub fn set_voice_volume_db(&mut self, id: SoundInstanceId, db: f32, tween_secs: f32) {
        let Some(kind) = self.voices.get(id).map(|entry| entry.kind) else {
            return;
        };
        let db = crate::sound::safe_volume_db(db);
        let paths = (kind == VoiceKind::OneShot)
            .then(|| self.positional_play_voices(id))
            .flatten();
        // An emitter voice's ground-path copy plays the same source at the same level.
        let ground = self.emitter_ground_copies(kind, id);
        let fade = crate::sound::tween_from_secs(tween_secs);
        let voices = paths
            .unwrap_or([Some(id), None])
            .into_iter()
            .flatten()
            .chain(ground);
        for voice in voices {
            let Some(entry) = self.voices.get_mut(voice) else {
                continue;
            };
            persistent::retain_voice_volume(entry, db);
            // Path-driven voices carry their distance gain on the handle: keep it.
            let path_driven = matches!(entry.kind, VoiceKind::Emitter(_))
                || (paths.is_some() && entry.kind == VoiceKind::OneShot);
            let handle_db = if path_driven {
                entry.effective_volume_db()
            } else {
                db
            };
            if let Some(instance) = entry.instance.as_mut() {
                instance.set_volume_db(handle_db, fade);
            }
            self.note_sent_controls(voice, Some(handle_db), None, None);
            self.note_host_tween(voice, fade.as_secs_f64(), true);
        }
    }

    /// The ground-path copies of `id` when it is the emitter voice they were made from.
    fn emitter_ground_copies(&self, kind: VoiceKind, id: SoundInstanceId) -> Vec<SoundInstanceId> {
        let VoiceKind::Emitter(entity) = kind else {
            return Vec::new();
        };
        if self.emitter_ground_source(entity) != Some(id) {
            return Vec::new();
        }
        self.propagation_ground_voices(entity)
    }

    /// Retimes a voice's playback rate (1 = original). The rate is absolute: it replaces the
    /// asset default and, on an emitter voice, `AudioEmitter::pitch`, on later syncs and
    /// revives too; Doppler still multiplies it per frame (ADR-11865).
    pub fn set_voice_pitch(&mut self, id: SoundInstanceId, ratio: f32, tween_secs: f32) {
        let Some(kind) = self.voices.get(id).map(|entry| entry.kind) else {
            return;
        };
        let fade = crate::sound::tween_from_secs(tween_secs);
        let ground = self.emitter_ground_copies(kind, id);
        for voice in std::iter::once(id).chain(ground) {
            let Some(entry) = self.voices.get_mut(voice) else {
                continue;
            };
            let ratio = persistent::retain_voice_pitch(entry, ratio);
            if let Some(instance) = entry.instance.as_mut() {
                instance.set_pitch(ratio, fade);
            }
            self.note_sent_controls(voice, None, None, Some(ratio));
            self.note_host_tween(voice, fade.as_secs_f64(), false);
        }
    }

    /// Retimes a voice's stereo pan (−1 hard left .. 1 hard right). On a spatial voice the host
    /// pan holds over the solved pan on later syncs and revives (ADR-11865).
    pub fn set_voice_pan(&mut self, id: SoundInstanceId, pan: f32, tween_secs: f32) {
        let Some(entry) = self.voices.get_mut(id) else {
            return;
        };
        let pan = persistent::retain_voice_pan(entry, pan);
        if let Some(instance) = entry.instance.as_mut() {
            instance.set_pan(pan, crate::sound::tween_from_secs(tween_secs));
        }
        self.note_sent_controls(id, None, Some(pan), None);
    }

    /// Jumps a voice to `secs` into the sound.
    pub fn seek_voice(&mut self, id: SoundInstanceId, secs: f64) {
        let Some(entry) = self.voices.get_mut(id) else {
            return;
        };
        let secs = persistent::retain_voice_seek(entry, secs);
        if let Some(instance) = entry.instance.as_mut() {
            instance.seek(secs);
        }
    }

    /// Changes a live or virtual voice's budget priority without restarting it.
    /// Finite values clamp to +/-1,000,000; presets are in `voice_priority`.
    /// Changes take effect on the next tick; protection is independent of priority.
    /// Attached emitters follow their component on the next emitter sync; set
    /// `AudioEmitter::priority` for a persistent emitter change.
    /// Positional plays update both paths. Returns `Invalid` for a non-finite value and
    /// `UnknownEntry` for a dead id, leaving all state unchanged.
    pub fn set_voice_priority(&mut self, id: SoundInstanceId, priority: f32) -> Result<(), AudioError> {
        if !priority.is_finite() {
            return Err(AudioError::Invalid("voice priority must be finite".into()));
        }
        if self.voices.get(id).is_none_or(|entry| {
            entry.stopping
                || entry
                    .instance
                    .as_ref()
                    .is_some_and(|instance| instance.is_stopped())
        }) {
            return Err(AudioError::UnknownEntry(format!("voice {}", id.0)));
        }
        let ids = self.positional_play_voices(id).unwrap_or([Some(id), None]);
        for id in ids.into_iter().flatten() {
            if let Some(entry) = self.voices.get_mut(id) {
                entry.priority = priority.clamp(-1_000_000.0, 1_000_000.0);
                entry.params.priority = Some(entry.priority);
            }
        }
        Ok(())
    }

    /// Budget state for every retained voice: id, numeric priority, protected, real.
    /// Useful for host schedulers and agent diagnostics; does not include finished entries.
    pub fn voice_budget(&self) -> Vec<(SoundInstanceId, f32, bool, bool)> {
        self.voices
            .entries
            .iter()
            .filter(|entry| !entry.stopping && entry.instance.as_ref().is_none_or(|i| !i.is_stopped()))
            .map(|entry| {
                (
                    entry.id,
                    entry.priority,
                    entry.kind == VoiceKind::ProtectedSpeech,
                    entry.instance.is_some(),
                )
            })
            .collect()
    }

    /// The voice's playback state (`None` when the id is dead or the voice is virtualised).
    pub fn voice_state(&self, id: SoundInstanceId) -> Option<kira::sound::PlaybackState> {
        self.voices
            .get(id)
            .and_then(|e| e.instance.as_ref())
            .map(crate::instance::SoundInstance::state)
    }

    /// Whether the voice should keep a caption up.
    ///
    /// True while a playback state is present and is not stopped, so a paused voice still counts.
    /// A missing id and a virtualised voice (no playback state) do not.
    #[must_use]
    pub fn voice_playing(&self, id: SoundInstanceId) -> bool {
        self.voice_state(id)
            .is_some_and(|state| state != kira::sound::PlaybackState::Stopped)
    }

    /// `true` while the voice is live, real or virtual (a virtualised voice has no
    /// [`Audio::voice_state`] but is still tracked and comes back when it is heard again).
    pub fn voice_alive(&self, id: SoundInstanceId) -> bool {
        self.voices.get(id).is_some()
    }

    /// The voice's playback position in seconds (`None` when dead or virtualised).
    pub fn voice_position(&self, id: SoundInstanceId) -> Option<f64> {
        self.voices
            .get(id)
            .and_then(|e| e.instance.as_ref())
            .map(crate::instance::SoundInstance::position)
    }

    // --------------------------------------------------------------- patches

    /// Spawns a parametric patch; returns its id. Output recovery restarts its layers with
    /// the same id and parameter state. While the mixer is down (suspended, and no render-out
    /// take is running), playback waits for resume. A render-out take still builds layers,
    /// including when the device output is suspended.
    ///
    /// # Errors
    /// Returns [`AudioError::UnknownBus`] when the patch bus is not in the layout, including
    /// while the mixer is down. Other layer errors match a live spawn.
    pub fn spawn_patch(&mut self, patch: AudioPatch) -> Result<u64, AudioError> {
        self.spawn_patch_inner(patch, None)
    }

    fn spawn_patch_inner(
        &mut self,
        patch: AudioPatch,
        space: Option<patch_space::AttachedPatch>,
    ) -> Result<u64, AudioError> {
        let rates = crate::patch_rate::compile(&patch.def)?;
        let mut params = HashMap::new();
        for def in patch.def.parameters.clone() {
            params.insert(def.name.clone(), SmoothedParam::new(def));
        }
        // Stored even when layers wait for resume, so one-shot ticks and recovery
        // use the same bus `build_patch_layers` would.
        let bus = patch.def.bus.clone().unwrap_or_else(|| "Sfx".to_string());
        let layers = if self.mixer_down() {
            if !self.buses.contains(&bus) {
                return Err(AudioError::UnknownBus(bus));
            }
            Vec::new()
        } else {
            self.build_patch_layers(&patch, &params, space.as_ref().map(|s| s.hearing))?
        };
        let id = self.next_patch_id;
        self.next_patch_id += 1;
        self.patches.push(PatchPlayer {
            id,
            patch,
            params,
            rates,
            space,
            layers,
            bus,
            clock_secs: 0.0,
        });
        Ok(id)
    }

    /// Builds new mixer handles from a patch's retained parameter state.
    fn build_patch_layers(
        &mut self,
        patch: &AudioPatch,
        params: &HashMap<String, SmoothedParam>,
        hearing: Option<PatchHearing>,
    ) -> Result<Vec<PatchLayerRuntime>, AudioError> {
        let bus = patch.def.bus.clone().unwrap_or_else(|| "Sfx".to_string());
        let mut layers = Vec::new();
        for layer in &patch.def.layers {
            let kind = match layer.kind() {
                Ok(kind) => kind,
                Err(error) => {
                    stop_patch_loops(&mut [], &mut layers);
                    return Err(error);
                }
            };
            let mut initial = layer_outputs(layer, params);
            if let Some(h) = hearing {
                h.apply(&mut initial);
            }
            let looping = PlaybackParams {
                bus: Some(bus.clone()),
                loop_region: Some(LoopRegion {
                    start_secs: 0.0,
                    end_secs: None,
                }),
                // Use the retained parameter state from the first sample, including recovery.
                volume_db: initial.volume_db,
                pitch: initial.pitch,
                ..PlaybackParams::default()
            };
            // A filtered layer plays on its own child track under the bus, carrying the low-pass
            // `filter_curves` drive (the emitter pattern): bus volume, ducking and snapshots
            // still apply, and the cutoff shapes what is heard.
            let (mut track, filter, spatial) = if layer.filter_curves.is_empty() && hearing.is_none() {
                (None, None, None)
            } else {
                // Persist until the loops finish, so a despawn's fade-out is heard in full.
                let mut builder = TrackBuilder::new().persist_until_sounds_finish(true);
                let filter = builder.add_effect(
                    FilterBuilder::new()
                        .mode(FilterMode::LowPass)
                        .cutoff(initial.cutoff_hz.unwrap_or(20_000.0))
                        .resonance(0.0),
                );
                let spatial = hearing.map(|h| {
                    use kira::effect::panning_control::PanningControlBuilder;
                    let panner = builder.add_effect(PanningControlBuilder(kira::Panning(h.pan).into()));
                    patch_space::SpatialLayer {
                        panner,
                        gain: h.gain,
                        pan: h.pan,
                    }
                });
                if let Some(h) = hearing {
                    builder = builder.volume(kira::Decibels(crate::spatial::gain_to_db(h.gain)));
                }
                match self.buses.add_child_track(&bus, builder) {
                    Some(track) => (Some(track), Some(filter), spatial),
                    None => {
                        if !self.buses.contains(&bus) {
                            return Err(AudioError::UnknownBus(bus.clone()));
                        }
                        if hearing.is_some() {
                            stop_patch_loops(&mut [], &mut layers);
                            return Err(AudioError::PlayFailed(format!(
                                "no spatial track for '{}'",
                                layer.name
                            )));
                        }
                        tracing::warn!(
                            target: "regia_audio",
                            "patch layer `{}`: no filter track, playing unfiltered", layer.name
                        );
                        (None, None, None)
                    }
                }
            };
            let mut loops = Vec::new();
            let mut shot = None;
            let mut granular = None;
            if kind == PatchLayerKind::OneShot {
                shot = layer
                    .one_shot
                    .as_ref()
                    .map(|def| patch_layers::OneShotRuntime::new(def, params));
            } else if kind == PatchLayerKind::Granular {
                if let (Some(def), Some(asset)) = (&layer.granular, patch.layer_sounds.get(&layer.name)) {
                    let started = self.start_granular(asset, def, &initial, params, track.as_mut(), &bus);
                    match started {
                        Ok(handle) => granular = Some(handle),
                        Err(error) => {
                            stop_patch_loops(&mut loops, &mut layers);
                            return Err(error);
                        }
                    }
                }
            } else if layer.keys.is_empty() {
                let mut start =
                    |asset: &SoundAsset, params: &PlaybackParams| -> Result<SoundInstance, AudioError> {
                        match track.as_mut() {
                            Some(track) => play_data_on_track(track, asset.play_data(params)?),
                            None => play_data_on(&mut self.buses, &bus, asset.play_data(params)?),
                        }
                    };
                if let Some(asset) = patch.layer_sounds.get(&layer.name) {
                    let instance = match start(asset, &looping) {
                        Ok(instance) => instance,
                        Err(error) => {
                            stop_patch_loops(&mut loops, &mut layers);
                            return Err(error);
                        }
                    };
                    loops.push(PatchLoop {
                        instance,
                        volume_offset_db: asset.play_volume_offset_db(),
                        pitch_multiplier: asset.default_pitch(),
                        applied_db: looping.volume_db,
                        applied_pitch: looping.pitch,
                    });
                }
            } else {
                let mut start =
                    |asset: &SoundAsset, params: &PlaybackParams| -> Result<SoundInstance, AudioError> {
                        match track.as_mut() {
                            Some(track) => play_data_on_track(track, asset.play_data(params)?),
                            None => play_data_on(&mut self.buses, &bus, asset.play_data(params)?),
                        }
                    };
                let mut weights = Vec::new();
                let mut order = Vec::new();
                if let Some(param) = layer.parameter.as_ref().and_then(|name| params.get(name)) {
                    crossfade_weights_into(&layer.keys, param.value, &mut order, &mut weights);
                }
                for (index, key) in layer.keys.iter().enumerate() {
                    if let Some(asset) = patch.key_sounds.get(&(layer.name.clone(), index)) {
                        let mut key_params = looping.clone();
                        let weight = weights.iter().find(|(i, _)| *i == index).map_or(0.0, |(_, w)| *w);
                        key_params.volume_db = if weight <= 1e-4 {
                            -100.0
                        } else {
                            initial.volume_db + key.gain_db + gain_to_db(weight)
                        };
                        key_params.pitch = initial.pitch * key.pitch;
                        let instance = match start(asset, &key_params) {
                            Ok(instance) => instance,
                            Err(error) => {
                                stop_patch_loops(&mut loops, &mut layers);
                                return Err(error);
                            }
                        };
                        loops.push(PatchLoop {
                            instance,
                            volume_offset_db: asset.play_volume_offset_db(),
                            pitch_multiplier: asset.default_pitch(),
                            applied_db: key_params.volume_db,
                            applied_pitch: key_params.pitch,
                        });
                    }
                }
            }
            // The track was built at the initial cutoff: the first tick only retargets on change.
            let applied_cutoff = initial.cutoff_hz.filter(|_| filter.is_some());
            layers.push(PatchLayerRuntime {
                kind,
                spatial,
                loops,
                track,
                filter,
                applied: LayerOutputs {
                    cutoff_hz: applied_cutoff,
                    ..LayerOutputs::default()
                },
                shot,
                granular,
            });
        }
        Ok(layers)
    }

    /// Sets a patch parameter (slewed over the following ticks; no zipper noise).
    pub fn patch_set_param(&mut self, id: u64, name: &str, value: f32) -> Result<(), AudioError> {
        let Some(player) = self.patches.iter_mut().find(|p| p.id == id) else {
            return Err(AudioError::UnknownEntry(format!("patch {id}")));
        };
        match player.params.get_mut(name) {
            Some(param) if param.def.derivative.is_none() => param.set_target(value),
            Some(_) => {
                return Err(AudioError::Invalid(format!(
                    "derived parameter `{name}` is read-only"
                )));
            }
            None => return Err(AudioError::Invalid(format!("patch has no parameter `{name}`"))),
        }
        Ok(())
    }

    /// Stops and removes a patch.
    pub fn despawn_patch(&mut self, id: u64) {
        let mut doomed: Vec<&mut PatchPlayer> =
            self.patches.iter_mut().filter(|player| player.id == id).collect();
        for player in &mut doomed {
            for layer in &mut player.layers {
                for voice in &mut layer.loops {
                    voice.instance.stop(Duration::from_millis(50));
                }
                if let Some(granular) = &layer.granular {
                    granular.stop();
                }
            }
        }
        self.patches.retain(|player| player.id != id);
    }

    fn tick_patches(&mut self, dt: f64) {
        if self.mixer_down() {
            return;
        }
        self.refresh_patch_hearing();
        let micro = Duration::from_millis((dt * 2_000.0).clamp(1.0, 50.0) as u64);
        let Audio {
            patches,
            patch_weights,
            patch_order,
            buses,
            ..
        } = self;
        for player in patches.iter_mut() {
            if player.space.is_none() && dt.is_finite() && dt > 0.0 {
                patch_space::advance(player, buses, dt);
            }
            let PatchPlayer {
                patch,
                params,
                layers,
                space,
                ..
            } = player;
            for (layer_def, layer) in patch.def.layers.iter().zip(layers.iter_mut()) {
                let mut out = layer_outputs(layer_def, params);
                if let Some(space) = space.as_ref() {
                    let h = space.hearing;
                    h.apply(&mut out);
                    if let (Some(spatial), Some(track)) = (&mut layer.spatial, &mut layer.track) {
                        if spatial.gain != h.gain {
                            track
                                .set_volume(kira::Decibels(crate::spatial::gain_to_db(h.gain)), tween(micro));
                            spatial.gain = h.gain;
                        }
                        if spatial.pan != h.pan {
                            spatial.panner.set_panning(kira::Panning(h.pan), tween(micro));
                            spatial.pan = h.pan;
                        }
                    }
                }
                match layer.kind {
                    PatchLayerKind::OneShot => {
                        patch_layers::retarget_filter(layer, &out, micro);
                        continue;
                    }
                    PatchLayerKind::Granular => {
                        patch_layers::tick_granular(layer_def, layer, params, &out);
                        patch_layers::retarget_filter(layer, &out, micro);
                        continue;
                    }
                    PatchLayerKind::Loop | PatchLayerKind::Keys => {}
                }
                patch_weights.clear();
                if let Some(param_name) = &layer_def.parameter
                    && let Some(param) = params.get(param_name)
                {
                    crossfade_weights_into(&layer_def.keys, param.value, patch_order, patch_weights);
                }
                if layer_def.keys.is_empty() {
                    if let Some(voice) = layer.loops.first_mut() {
                        if (voice.applied_db - out.volume_db).abs() > 0.05 {
                            voice
                                .instance
                                .set_volume_db(out.volume_db + voice.volume_offset_db, micro);
                            voice.applied_db = out.volume_db;
                        }
                        if (voice.applied_pitch - out.pitch).abs() > 0.005 {
                            voice
                                .instance
                                .set_pitch(out.pitch * voice.pitch_multiplier, micro);
                            voice.applied_pitch = out.pitch;
                        }
                    }
                } else {
                    for (loop_index, voice) in layer.loops.iter_mut().enumerate() {
                        let weight = patch_weights
                            .iter()
                            .find(|(i, _)| *i == loop_index)
                            .map_or(0.0f32, |(_, w)| *w);
                        let key_db = layer_def.keys.get(loop_index).map_or(0.0, |k| k.gain_db);
                        let db = if weight <= 1e-4 {
                            -100.0
                        } else {
                            out.volume_db + key_db + gain_to_db(weight)
                        };
                        if (voice.applied_db - db).abs() > 0.05 {
                            voice.instance.set_volume_db(db + voice.volume_offset_db, micro);
                            voice.applied_db = db;
                        }
                        let key_pitch = layer_def.keys.get(loop_index).map_or(1.0, |k| k.pitch);
                        let pitch = out.pitch * key_pitch;
                        if (voice.applied_pitch - pitch).abs() > 0.005 {
                            voice.instance.set_pitch(pitch * voice.pitch_multiplier, micro);
                            voice.applied_pitch = pitch;
                        }
                    }
                }
                if let Some(cutoff) = out.cutoff_hz
                    && let Some(filter) = layer.filter.as_mut()
                    && layer.applied.cutoff_hz != Some(cutoff)
                {
                    filter.set_cutoff(cutoff, tween(micro));
                    layer.applied.cutoff_hz = Some(cutoff);
                }
            }
        }
    }

    // --------------------------------------------------------------- announcer

    /// Configures the cooldown of a logical announcer line (all variations in a bank).
    pub fn set_announcer_line_cooldown(&mut self, id: &str, cooldown: Duration) {
        self.announcer.set_line_cooldown(id, cooldown);
    }

    /// Configures silence after a completed line; active-line priority pre-emption is immediate.
    pub fn set_announcer_minimum_gap(&mut self, gap: Duration) {
        self.announcer.set_minimum_gap(gap);
    }

    /// Returns configured line cooldown, configured gap and remaining gap (seconds).
    pub fn announcer_pacing(&self, id: &str) -> (Duration, Duration, f64) {
        (
            self.announcer.line_cooldown(id),
            self.announcer.minimum_gap(),
            self.announcer.gap_remaining(),
        )
    }

    /// Registers a bank of interchangeable announcer lines under `id`.
    pub fn register_announcer_bank(&mut self, id: impl Into<String>, bank: AnnouncerBank) {
        let id = id.into();
        self.announcer.set_bank_priority(&id, bank.priority);
        self.announcer_banks.insert(id, bank);
    }

    /// Announces a line: rotation picks the variation, pre-emption and the low-priority queue
    /// follow the spec rules, and the game buses duck while the line plays.
    pub fn announce(&mut self, id: &str) -> AnnounceOutcome {
        self.announce_with(id, None)
    }

    /// Announces one variation the caller already chose.
    ///
    /// `line_id` is an index into the bank registered as `id`. That clip plays. Rotation does
    /// not draw another. An unknown bank or an index outside the bank is
    /// [`AnnounceOutcome::Rejected`] and the line that is already playing keeps going. A queued
    /// low-priority line keeps this index and plays it when the channel frees.
    pub fn announce_line(&mut self, id: &str, line_id: u32) -> AnnounceOutcome {
        self.announce_with(id, Some(line_id))
    }

    fn announce_with(&mut self, id: &str, line_id: Option<u32>) -> AnnounceOutcome {
        if let Some(index) = line_id {
            let playable = self
                .announcer_banks
                .get(id)
                .is_some_and(|bank| bank.has_line(index));
            if !playable {
                return AnnounceOutcome::Rejected;
            }
        }
        let outcome = self.announcer.decide(id);
        match outcome {
            AnnounceOutcome::Started | AnnounceOutcome::Preempted => {
                if outcome == AnnounceOutcome::Preempted
                    && let Some(old) = self.announcer_voice.take()
                {
                    self.stop_voice(old, Duration::from_millis(100));
                }
                self.start_announcer_line(id, line_id);
            }
            AnnounceOutcome::Queued => self.announcer.note_queued_line(id, line_id),
            AnnounceOutcome::Rejected => {}
        }
        outcome
    }

    /// The queued low-priority line, if any.
    pub fn announcer_queued(&self) -> Option<&str> {
        self.announcer.queued()
    }

    /// The playing bank and the variation index that started, when one was recorded.
    #[must_use]
    pub fn announcer_line(&self) -> Option<(&str, u32)> {
        self.announcer.playing_line()
    }

    /// How many variations `id` has, or `None` when that bank is not registered.
    #[must_use]
    pub fn announcer_bank_len(&self, id: &str) -> Option<usize> {
        self.announcer_banks.get(id).map(|bank| bank.sounds.len())
    }

    fn start_announcer_line(&mut self, id: &str, line_id: Option<u32>) {
        let pick = if let Some(index) = line_id {
            self.announcer_banks
                .get_mut(id)
                .and_then(|bank| bank.take_line(index))
        } else {
            let banks = &mut self.announcer_banks;
            let rng = &mut self.rng;
            banks.get_mut(id).and_then(|bank| bank.pick(rng))
        };
        let asset = pick.and_then(|index| {
            self.announcer_banks
                .get(id)
                .and_then(|bank| bank.sounds.get(index).cloned())
        });
        let Some(asset) = asset else {
            // A pre-empted line is already stopped: release the announcer state (and with it the
            // duck) instead of waiting for a voice that will never exist.
            self.finish_announcer_line();
            return;
        };
        let params = PlaybackParams {
            bus: Some("Voice".into()),
            ..PlaybackParams::default()
        };
        match self.play_on_bus("Voice", &asset, &params) {
            Ok(instance) => {
                self.announcer
                    .note_started_line(id, pick.and_then(|index| u32::try_from(index).ok()));
                let id = self.register_voice(asset, params, VoiceKind::Announcer, None, 1.0, instance, None);
                self.announcer_voice = Some(id);
            }
            Err(error) => {
                tracing::warn!(target: "regia_audio", "announcer line `{id}` failed to start: {error}");
                self.finish_announcer_line();
            }
        }
    }

    /// Ends the announcer's current line (when one is recorded) and starts the queued
    /// low-priority line, if any. A no-op while the announcer is idle.
    fn finish_announcer_line(&mut self) {
        if !self.announcer.is_active() {
            return;
        }
        if let Some(queued) = self.announcer.note_finished() {
            self.start_announcer_line(&queued.bank, queued.line_id);
        }
    }

    // --------------------------------------------------------------- voice capture / loopback

    /// Starts voice capture. Android: the `RECORD_AUDIO` permission must already be granted by
    /// the platform layer (Regia Engine never prompts on its own).
    pub fn start_capture(&mut self, settings: crate::voice::VoiceCaptureSettings) -> Result<(), AudioError> {
        self.capture = Some(crate::voice::AudioCapture::start(&settings)?);
        Ok(())
    }

    /// Stops voice capture and releases the microphone.
    pub fn stop_capture(&mut self) {
        self.capture = None;
    }

    /// Drains captured frames (push-to-talk gate open) and, when loopback is running, plays them
    /// back through the [`crate::voice::VoiceStreamData`] sound (the spec's `VoiceStream` source
    /// type). Returns the frames drained (for the game
    /// to encode and send).
    pub fn tick_voice(&mut self, dt: f64) -> Vec<f32> {
        let Some(capture) = self.capture.as_mut() else {
            return Vec::new();
        };
        let frames = capture.drain_talking(dt);
        if let Some(handle) = self.voice_playback.as_ref()
            && !frames.is_empty()
        {
            // Timestamping here measures the pipeline's added latency: from drain (the earliest
            // the game could act on the frames) to first render. The capture callback → drain
            // delay is at most one frame and lives in the ring buffer.
            let chunk: Arc<[f32]> = frames.clone().into();
            handle.push(chunk, Some(Instant::now()));
        }
        frames
    }

    /// Starts (or restarts) the voice loopback stream on the Voice bus; `prebuffer_ms` is the
    /// jitter-buffer target.
    pub fn start_voice_loopback(&mut self, prebuffer_ms: u32) -> Result<(), AudioError> {
        let capture_rate = self
            .capture
            .as_ref()
            .map_or(48_000, crate::voice::AudioCapture::sample_rate);
        let data = crate::voice::VoiceStreamData::new(prebuffer_ms, capture_rate);
        let early = data.early_handle();
        let bus = "Voice".to_string();
        let track = self
            .buses
            .track(&bus)
            .ok_or_else(|| AudioError::UnknownBus(bus.clone()))?;
        track.play(data).map_err(crate::sound::play_error)?;
        self.voice_playback = Some(early);
        Ok(())
    }

    /// Pushes decoded voice frames into the loopback stream (the game's own transport decodes
    /// remote voice chat and hands the frames here). `captured_at` timestamps the chunk for the
    /// latency statistics.
    pub fn push_voice_frames(&mut self, frames: Arc<[f32]>, captured_at: Option<regia_core::clock::Instant>) {
        if let Some(handle) = self.voice_playback.as_ref() {
            handle.push(frames, captured_at);
        }
    }

    /// Stops the voice loopback stream.
    pub fn stop_voice_loopback(&mut self) {
        if let Some(handle) = self.voice_playback.take() {
            handle.stop();
        }
    }

    /// The voice loopback statistics, when running.
    pub fn voice_stats(&self) -> Option<crate::voice::VoiceStreamSnapshot> {
        self.voice_playback.as_ref().map(|h| h.stats())
    }

    /// Places the voice loopback stream in the stereo field (spec 16 § 3b): distance gain, pan
    /// and an optional low-pass cutoff, or [`crate::voice_chat::VoicePlacement::Center`] for the
    /// flat default. A game with an anchored entity does not call this — the `AudioSync` pass
    /// follows [`crate::voice::VoiceStreamAnchor`] each frame. No stream running: ignored.
    pub fn set_voice_stream_placement(&mut self, placement: crate::voice_chat::VoicePlacement) {
        if let Some(handle) = self.voice_playback.as_ref() {
            handle.set_placement(placement);
        }
    }

    /// The loopback stream's current placement, when a stream runs.
    #[must_use]
    pub fn voice_stream_placement(&self) -> Option<crate::voice_chat::VoicePlacement> {
        self.voice_playback.as_ref().map(|handle| handle.placement())
    }

    /// The capture level `(rms, peak)` in dBFS, when capturing.
    pub fn capture_level_db(&self) -> Option<(f32, f32)> {
        self.capture.as_ref().map(crate::voice::AudioCapture::level_db)
    }

    /// The capture device name actually opened (empty when not capturing).
    pub fn capture_device(&self) -> &str {
        self.capture
            .as_ref()
            .map_or("", crate::voice::AudioCapture::device)
    }

    /// The capture sample rate frames arrive at (48 000 when not capturing).
    pub fn capture_sample_rate(&self) -> u32 {
        self.capture
            .as_ref()
            .map_or(48_000, crate::voice::AudioCapture::sample_rate)
    }

    /// The capture session, if its stream is actually open. A suspended session (the microphone
    /// released) does not count: the four state accessors below read through this so they
    /// report "not capturing" for the duration of an output suspend.
    fn live_capture(&self) -> Option<&crate::voice::AudioCapture> {
        self.capture.as_ref().filter(|capture| capture.is_running())
    }

    /// True while a capture stream is open (a microphone is held). False while the output is
    /// suspended — the microphone is released for the duration — so a `!is_capturing()` restart
    /// gate reads correctly across an Android suspend.
    pub fn is_capturing(&self) -> bool {
        self.live_capture().is_some()
    }

    /// The channel count of the open capture stream (0 when not capturing, including while the
    /// output is suspended).
    pub fn capture_channels(&self) -> u16 {
        self.live_capture()
            .map_or(0, crate::voice::AudioCapture::channels)
    }

    /// Frames dropped by the capture ring since it started (0 when not capturing, including
    /// while the output is suspended; the count carries across restarts).
    pub fn capture_dropped_frames(&self) -> u64 {
        self.live_capture()
            .map_or(0, crate::voice::AudioCapture::dropped_frames)
    }

    /// True while the push-to-talk gate is open (false when not capturing, including while the
    /// output is suspended; the gate itself is kept across the suspend).
    pub fn is_talking(&self) -> bool {
        self.live_capture()
            .is_some_and(crate::voice::AudioCapture::is_talking)
    }

    /// True while the VAD hears speech, when capturing.
    pub fn voice_active(&self) -> bool {
        self.capture
            .as_ref()
            .is_some_and(crate::voice::AudioCapture::is_voice_active)
    }

    /// Sets the push-to-talk gate.
    pub fn set_talking(&mut self, talking: bool) {
        if let Some(capture) = self.capture.as_mut() {
            capture.set_talking(talking);
        }
    }

    // --------------------------------------------------------------- lifecycle / backend

    /// The device mixer is down: output is suspended and no render-out take is mixing.
    /// A take keeps its own offline mixer, so patch layers and persistent loops still play
    /// there when the device output is suspended.
    pub(crate) fn mixer_down(&self) -> bool {
        self.suspended && self.mixdown.is_none()
    }

    /// Tears the device output stream down (Android `Suspended`) and releases live mixer handles.
    /// Patches and [`Self::start_persistent_loop`] voices retain their ownership for recovery;
    /// other voices end. Ducking activity and real voice-budget slots are released at once.
    /// A render-out take that is already running keeps its patch layers and persistent-loop
    /// voices: the take mixes on its own offline mixer, which this call does not tear down.
    /// Calling it again while suspended changes nothing but one thing: a resume that a running
    /// render-out take deferred to its end is cancelled, because this newer hold (an audio
    /// interruption, a lifecycle suspend) supersedes it. Counters count only real transitions.
    pub fn suspend_output(&mut self) {
        self.resume_after_mixdown = false;
        if self.suspended {
            return;
        }
        self.suspended = true;
        self.suspend_count += 1;
        regia_core::telemetry::add(regia_core::telemetry::Counter::AudioSuspends, 1);
        // A running take mixes on its own offline mixer. Dropping its layers here would
        // silence audio the take is still rendering. Device teardown does not stop that mixer.
        if self.mixdown.is_none() {
            self.suspend_persistent_voices();
        }
        self.backend.suspend();
        if let Some(capture) = self.capture.as_mut() {
            capture.stop();
        }
    }

    /// [`Audio::suspend_output`] for the stall watchdog's recovery cycle (ADR-10275): the device
    /// stopped rendering by itself, so the plain voices playing now (one-shots, announcer lines,
    /// persistent loops; not emitter voices, filtered cue voices or voices fading out) are kept,
    /// virtualized, and play on from their cursor after the [`Audio::resume_output`] that
    /// reopens the device. Their cursors advance with the game while the output is down, as a
    /// virtual voice's do; one that reaches its end while waiting ends.
    pub fn suspend_output_keeping_voices(&mut self) {
        if self.suspended {
            return;
        }
        self.recovery_keep = self.plain_voice_ids();
        self.suspend_output();
    }

    /// Re-opens the output stream (Android `Resumed`) and rebuilds the bus tracks with the
    /// current bus state (host volumes, mutes, snapshot blend and filter cutoffs). Restarts
    /// spawned patches at their retained parameter values and persistent host loops at their
    /// frozen cursors, with the same ids. Transient sounds on the old tracks are discarded.
    ///
    /// Idempotent: on a live output (never suspended, or already resumed) this does nothing and
    /// returns `true`, so a host resume and the engine's own resume in the same frame rebuild
    /// once. Returns `false` when the device or bus tree could not be re-opened (the next call
    /// retries), or while a mixdown defers recovery until it ends.
    pub fn resume_output(&mut self) -> bool {
        if !self.suspended {
            return true;
        }
        if self.mixdown.is_some() {
            // A render-out mixdown holds the bus tree on its own offline mixer; resuming now
            // would rebuild the buses there and drop the take's stem taps. Defer to
            // `end_mixdown`, which applies it on the restored output.
            self.resume_after_mixdown = true;
            return false;
        }
        #[cfg(test)]
        if self.failing_resumes > 0 {
            self.failing_resumes -= 1;
            return false;
        }
        if !self.backend.resume() {
            return false;
        }
        // The re-opened device may run at another rate (a different default device).
        if let Some(rate) = self.backend.opened_sample_rate() {
            self.output_sample_rate = rate;
            self.streams.set_sample_rate(rate);
        }
        // Anything started while suspended played on the old tracks, which the rebuild drops.
        self.suspend_persistent_voices();
        let conv = self.convolution_context(self.output_sample_rate);
        match self.backend.build_buses(&self.bus_layout, &conv) {
            Ok(buses) => self.buses = buses,
            Err(error) => {
                tracing::error!(target: "regia_audio", "bus rebuild failed: {error}");
                return false;
            }
        }
        self.suspended = false;
        self.resume_count += 1;
        if let Some(capture) = self.capture.as_mut()
            && let Err(error) = capture.resume()
        {
            tracing::warn!(target: "regia_audio", "capture did not resume: {error}");
        }
        self.reapply_bus_state();
        // The emitter tracks died with the old mixer: autoplaying emitters restart on the
        // next sync, reverb zones re-apply.
        self.reset_emitters_after_rebuild();
        let removed: Vec<crate::SoundInstanceId> = self
            .voices
            .entries
            .iter()
            .filter(|e| !self.buses.contains(&e.bus))
            .map(|e| e.id)
            .collect();
        for id in removed {
            self.stop_voice(id, Duration::ZERO);
        }
        self.restart_persistent_voices();
        true
    }

    /// True between [`Audio::suspend_output`] and the [`Audio::resume_output`] that re-opened
    /// the output (also while a resume keeps failing to find a device).
    pub fn output_suspended(&self) -> bool {
        self.suspended
    }

    /// Ends every voice: stops the live handles and forgets every entry, real and virtual, and
    /// stops the voice loopback stream. kira only reports `Stopped` from its renderer, so a voice
    /// whose mixer or track is torn down would otherwise count as live (ducking activity, budget
    /// slot) forever; the loopback's `running` flag likewise only clears on an explicit stop.
    fn release_voices(&mut self) {
        self.persistent_loops.clear();
        self.recovery_keep.clear();
        for player in &mut self.patches {
            stop_patch_loops(&mut [], &mut player.layers);
        }
        self.patches.clear();
        self.stop_voice_loopback();
        self.music.output_lost();
        self.music.forget_restart();
        let released = self.voices.entries.len();
        for entry in &mut self.voices.entries {
            if let Some(mut instance) = entry.instance.take() {
                instance.stop(Duration::ZERO);
            }
        }
        self.voices.clear();
        if released > 0 {
            tracing::debug!(target: "regia_audio", released, "voices released with the output");
        }
    }

    /// Additive master-bus attenuation currently applied for window focus loss, in dB (`0.0` when
    /// not ducked, negative while ducked).
    #[must_use]
    pub fn focus_duck_db(&self) -> f32 {
        self.focus_duck_db
    }

    /// Sets the additive master-bus focus-loss attenuation in dB (clamped to `-100.0..=0.0`;
    /// non-finite values reset to `0.0`). Applied immediately to the root bus without changing the
    /// user's saved bus volume.
    pub fn set_focus_duck_db(&mut self, db: f32) {
        let clamped = if db.is_finite() {
            db.clamp(-100.0, 0.0)
        } else {
            0.0
        };
        if (self.focus_duck_db - clamped).abs() <= f32::EPSILON {
            return;
        }
        self.focus_duck_db = clamped;
        let root_bus = self.master_bus_name().map(str::to_owned);
        let Some(bus) = root_bus else {
            return;
        };
        let muted = self.muted_now(&bus);
        let duck_offset = self.duck.offsets().get(&bus).copied().unwrap_or(0.0);
        let Some(blend) = self.bus_mix.get_mut(&bus) else {
            return;
        };
        let applied = if muted {
            -100.0
        } else {
            blend.current_db + duck_offset + clamped
        };
        self.buses.set_volume(&bus, applied, Duration::ZERO);
        blend.last_applied_db = applied;
        blend.volume_revision = blend.volume_revision.wrapping_add(1);
    }

    /// Name of the layout's master/root bus (`"Master"` when present, otherwise the first root bus).
    fn master_bus_name(&self) -> Option<&str> {
        if self.bus_mix.contains_key("Master") {
            Some("Master")
        } else {
            self.bus_layout
                .buses
                .iter()
                .find(|b| b.parent.is_none() && self.bus_mix.contains_key(&b.name))
                .map(|b| b.name.as_str())
        }
    }

    /// Focus-loss attenuation for `bus`: [`Self::focus_duck_db`] on the root bus, `0.0` elsewhere.
    fn focus_duck_offset(&self, bus: &str) -> f32 {
        if self.focus_duck_db != 0.0 && self.master_bus_name() == Some(bus) {
            self.focus_duck_db
        } else {
            0.0
        }
    }

    /// Pushes the current bus state onto freshly built bus tracks (which start at the layout's
    /// defaults): the composed volume or mute of every bus, then every filter cutoff and send
    /// level from the active snapshot, falling back to the layout's authored values where the
    /// snapshot names none. The snapshot can change while no tree exists (a layout replace
    /// during suspend), so filters and sends are always retargeted here rather than only when
    /// a snapshot sets them. Ducking re-applies on the next tick.
    fn reapply_bus_state(&mut self) {
        let names: Vec<String> = self.bus_mix.keys().cloned().collect();
        for bus in &names {
            let muted = self.muted_now(bus);
            let focus_offset = self.focus_duck_offset(bus);
            let Some(blend) = self.bus_mix.get_mut(bus) else {
                continue;
            };
            let db = if muted {
                -100.0
            } else {
                blend.current_db + focus_offset
            };
            self.buses.set_volume(bus, db, Duration::ZERO);
            blend.last_applied_db = db;
            blend.volume_revision = blend.volume_revision.wrapping_add(1);
        }
        self.retarget_filters(Duration::ZERO);
        self.retarget_sends(Duration::ZERO);
    }

    /// Test fault: the next `count` resumes fail as if the device could not be opened (a fake
    /// output that comes back late, e.g. a Bluetooth headset at `Resumed`).
    #[cfg(test)]
    pub(crate) fn fail_next_resumes(&mut self, count: u32) {
        self.failing_resumes = count;
    }

    /// How many suspend/resume cycles this resource has seen.
    pub fn suspend_count(&self) -> u64 {
        self.suspend_count
    }

    /// How many of the [`Audio::suspend_count`] suspends the engine's output gate made because the
    /// frame loop was throttled (sustained slow frames, see `AudioThrottle`), not because every
    /// window was hidden.
    pub fn throttle_suspend_count(&self) -> u64 {
        self.throttle_suspend_count
    }

    /// The output gate's pause as of its last run (see the `gate_held` field).
    #[must_use]
    pub fn gate_held(&self) -> bool {
        self.gate_held
    }

    /// Records the output gate's pause state (the gate, once a frame).
    pub(crate) fn set_gate_held(&mut self, held: bool) {
        self.gate_held = held;
    }

    /// Counts a slow-frame suspend (the output gate, after a real `suspend_output` transition).
    pub(crate) fn note_throttle_suspend(&mut self) {
        self.throttle_suspend_count += 1;
        regia_core::telemetry::add(regia_core::telemetry::Counter::AudioThrottleSuspends, 1);
    }

    /// How many times the output stream was (re)opened after a suspend (a resume on a live
    /// output does not count). `resume_count() == suspend_count()` while the output is live.
    pub fn resume_count(&self) -> u64 {
        self.resume_count
    }

    /// How many times [`Audio::set_bus_layout`] rebuilt the bus tracks of a live output (a chain,
    /// bypass, route or tap change; level-only edits do not count). Sounds a caller plays straight
    /// onto a bus track (a media or voice-chat feed) must be played again when this moves, as after
    /// a resume; the engine's own feeds do that (ADR-10275).
    pub fn bus_rebuild_count(&self) -> u64 {
        self.bus_rebuild_count
    }

    /// A number that changes whenever the bus tracks a feed plays on were replaced on the device
    /// output: an output suspend or resume, a live bus rebuild, or a mixdown output swap.
    pub fn output_generation(&self) -> u64 {
        self.suspend_count + self.resume_count + self.bus_rebuild_count + self.mixdown_generation
    }

    /// The open requests of the output device: which one is installed, how many were made and how
    /// many were cancelled because a newer request or a suspend overtook them (ADR-16810). Unlike
    /// [`Audio::output_generation`] it moves only with the device itself, not with the bus tracks.
    /// All zero on the offline renderer.
    pub fn output_device_opens(&self) -> crate::OutputDeviceOpens {
        self.backend.device_opens()
    }

    /// The actual mixer WebAudio context's activation control, absent for offline/suspended output.
    /// Reacquire after `output_generation()` changes; an old handle never controls a rebuilt output.
    /// Call `request_resume` directly in a trusted user event and await its returned Promise.
    #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
    pub fn web_audio_control(&mut self) -> Option<crate::web::WebAudioControl> {
        self.backend.web_audio_control()
    }

    /// True when running on the offline backend (no output device).
    pub fn is_headless(&self) -> bool {
        self.backend.is_offline()
    }

    /// Drains output-stream diagnostics (device backends only): cpal stream errors such as device
    /// changes and disconnections. kira's cpal backend restarts the stream itself when the
    /// default device changes or dies, keeping the renderer — and with it all playing sounds —
    /// alive (spec § 4); the surfaced errors are for logging and tooling. Empty on the offline
    /// backend.
    pub fn take_output_errors(&mut self) -> Vec<String> {
        self.backend.take_output_errors()
    }

    /// The output's sample clock, the time base of what is being heard. `None` before the first
    /// rendered block, while suspended and during a render-out mixdown.
    pub fn sample_clock(&self) -> Option<crate::backend::SampleClock> {
        self.backend.sample_clock()
    }

    /// How long the mixer takes to render a block, as a fraction of the block's play time
    /// (ADR-10217 (5); the editor Profiler's Audio "Mix time" metric). `None` before the first
    /// measured block and while suspended.
    pub fn mix_load(&self) -> Option<crate::backend::MixLoad> {
        self.backend.mix_load()
    }

    /// Enables or disables the lock-free main-track final-mix echo reference tap (spec 59 § 2.7,
    /// ADR-11571). Off by default so mixers without echo cancellation pay zero cost.
    pub fn set_echo_reference_tap(&self, enabled: bool) {
        self.backend.set_echo_reference_tap(enabled);
    }

    /// True while the main-track echo reference tap is capturing the final mix.
    #[must_use]
    pub fn echo_reference_tap_enabled(&self) -> bool {
        self.backend.echo_reference_tap_enabled()
    }

    /// Recorded audio output block latency from the main-track echo tap, in milliseconds (0.0
    /// before the first tapped block).
    #[must_use]
    pub fn echo_reference_latency_ms(&self) -> f32 {
        self.backend.echo_reference_latency_ms()
    }

    /// Drains all newly rendered mono final-mix samples from the main-track echo reference tap
    /// into `out` (spec 59 § 2.7, ADR-11571). Returns `None` when no samples are queued or during
    /// a render-out mixdown.
    pub fn drain_echo_reference(&self, out: &mut Vec<f32>) -> Option<crate::EchoTapBatch> {
        self.backend.drain_echo_reference(out)
    }

    /// Enables or disables the lock-free main-track stereo final-mix tap used by live video
    /// capture (ADR-15934). Off by default with a single relaxed atomic check on the audio thread.
    pub fn set_live_capture_tap(&self, enabled: bool) {
        self.backend.set_live_capture_tap(enabled);
    }

    /// True while the main-track stereo live-capture tap is active.
    #[must_use]
    pub fn live_capture_tap_enabled(&self) -> bool {
        self.backend.live_capture_tap_enabled()
    }

    /// Drains all newly rendered interleaved stereo final-mix samples (`L, R, ...`) from the
    /// live-capture tap into `out` (ADR-15934). Returns `None` when nothing is queued or during a
    /// render-out mixdown.
    pub fn drain_live_capture_audio(&self, out: &mut Vec<f32>) -> Option<crate::CaptureAudioBatch> {
        self.backend.drain_live_capture_audio(out)
    }

    /// The mixer sample rate in Hz reported to live capture (the opened backend rate, or the
    /// configured rate before the first block).
    #[must_use]
    pub fn live_capture_sample_rate(&self) -> u32 {
        self.backend
            .live_capture_sample_rate()
            .unwrap_or(self.output_sample_rate)
    }

    /// Renders `frames` stereo frames (offline backend only; used by tests and tooling).
    pub fn render_offline(&mut self, frames: usize) -> Result<Vec<f32>, AudioError> {
        let out = self.backend.render_offline(frames)?;
        self.voices.note_finished_events();
        self.note_rendered_frames(frames);
        Ok(out)
    }

    /// How many one-shots the backend accepted so far; monotonic.
    pub fn played_count(&self) -> u64 {
        self.played_count
    }

    /// How many queued one-shots the backend refused so far (a full mixer, a missing bus);
    /// monotonic. Only the first refusal of a streak of drains that refuse plays is logged as
    /// a WARN.
    pub fn rejected_count(&self) -> u64 {
        self.rejected_count
    }

    /// The one-shots recorded, oldest first (kept on every backend; tests read it). The log
    /// holds at most the most recent 4096 plays (`PLAYED_LOG_CAP`): past the cap the oldest
    /// half is dropped, so a long session does not grow it without bound.
    pub fn played(&self) -> &[PlayedOneShot] {
        &self.played_log
    }

    /// Number of real (non-virtualised) voices right now.
    pub fn real_voice_count(&self) -> usize {
        self.voices.real_count()
    }

    /// Number of virtualised voices right now.
    pub fn virtual_voice_count(&self) -> usize {
        self.voices.virtual_count()
    }

    /// Voice counts and the start-path counters: pre-culled positional plays, cue plays the
    /// per-tick start limit refused, and starts that scanned the full budget for a victim.
    #[must_use]
    pub fn voice_budget_stats(&self) -> crate::VoiceStats {
        crate::VoiceStats {
            real: self.voices.real_count(),
            virtual_voices: self.voices.virtual_count(),
            limit: self.voices.limit(),
            culled_inaudible: self.culled_inaudible,
            rate_limited: self.rate_limited,
            budget_scans: self.voices.budget_scans(),
        }
    }

    /// Live voices by kind name (`"one_shot"`, `"emitter"`, ...), for tools and debugging.
    pub fn voice_kinds(&self) -> Vec<(&'static str, usize)> {
        use VoiceKind::*;
        let mut counts = [
            ("one_shot", 0usize),
            ("emitter", 0),
            ("music", 0),
            ("announcer", 0),
            ("voice_chat", 0),
            ("patch_layer", 0),
            ("protected_speech", 0),
        ];
        for entry in &self.voices.entries {
            match entry.kind {
                OneShot => counts[0].1 += 1,
                Emitter(_) => counts[1].1 += 1,
                Music => counts[2].1 += 1,
                Announcer => counts[3].1 += 1,
                VoiceChat => counts[4].1 += 1,
                PatchLayer => counts[5].1 += 1,
                ProtectedSpeech => counts[6].1 += 1,
            }
        }
        counts.into_iter().filter(|(_, n)| *n > 0).collect()
    }

    /// Current simulation audio clock time in seconds (accumulated across [`Audio::tick`]).
    #[must_use]
    pub fn now_secs(&self) -> f64 {
        self.now_secs
    }

    pub(crate) fn has_instantaneous_emitter(&self, entity: Entity) -> bool {
        self.emitters.contains_key(&entity)
    }

    /// The voice limit in effect.
    pub fn voice_limit(&self) -> usize {
        self.voices.limit()
    }

    // --------------------------------------------------------------- the tick

    /// Advances every audio subsystem by `dt` seconds. Called by the `AudioSync` system; tests
    /// call it directly with a fixed step.
    #[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
    pub fn tick(&mut self, dt: f64) {
        let _span = tracing::trace_span!("audio_tick").entered();
        // Every call opens a new start window for the per-cue limit, a skipped or paused one too.
        self.cue_tick += 1;
        self.backend
            .set_flame_context(regia_core::profiling::TaskFlameContext::capture_current());
        // First: a job started on a paused clock ticks with 0 here, and that is still its first tick.
        if std::mem::take(&mut self.skip_next_tick) {
            return;
        }
        // NaN too: a NaN step would reach `Duration::from_secs_f64` below, which panics.
        if dt.is_nan() || dt <= 0.0 {
            return;
        }
        self.now_secs += dt;
        // An output no device services is mixed here, before the voice bookkeeping below, so
        // the sounds that finished in this step retire in this tick.
        if !self.suspended {
            let _span = tracing::trace_span!("audio_mix_unattended").entered();
            let frames = self.backend.mix_unattended(dt);
            if frames > 0 {
                self.note_rendered_frames(frames);
            }
        }
        self.announcer.advance(dt);
        self.follow_output_rate();
        // Streams: did one run dry since the last tick? (Before voice bookkeeping moves them.)
        self.watch_streams(dt);

        // Music: crossfade tails, transitions, beats and bar-boundary intensity changes.
        self.tick_music(dt);
        // Convolution: free retired slots, follow the mixer's rate, retry a busy zone IR.
        self.tick_convolution();
        self.tick_stretch();

        // Voices: aging, pruning, activity.
        let voices_span = tracing::trace_span!("audio_tick_voices").entered();
        self.voices.tick_state(if self.mixer_down() { 0.0 } else { dt });
        self.persistent_loops.retain(|id| self.voices.get(*id).is_some());
        // Propagation: contact fade, ground-arrival rumbles, path bookkeeping (world sound: a
        // zero step while the gameplay pause is on, ADR-10105).
        self.tick_propagation(self.world_step(dt));
        drop(voices_span);

        // Announcer line finished? Start the queued one. A line the voice budget virtualised is
        // still playing (its cursor runs and it revives in place), so only a retired entry ends it.
        let announcer_done = self
            .announcer_voice
            .is_some_and(|voice| self.voices.get(voice).is_none());
        if announcer_done {
            self.announcer_voice = None;
            if let Some(queued) = self.announcer.note_finished() {
                self.start_announcer_line(&queued.bank, queued.line_id);
            }
        }
        if let Some(queued) = self.announcer.take_ready_queued() {
            self.start_announcer_line(&queued.bank, queued.line_id);
        }
        if self.announcer.is_active() {
            self.voices.bump_activity("Announcer");
        }
        if self.voice_playback.as_ref().is_some_and(|h| h.stats().running) {
            self.voices.bump_activity("Voice");
        }
        // A voice-chat playback feed (and any other feed on the bus named `Voice`) raises the
        // same key. Capture loopback above is a separate path. The match is the layout's exact
        // name, so a feed that resolved to another bus does not duck.
        self.voice_bus_feeds.retain(|handle| !handle.is_stopped());
        if !self.voice_bus_feeds.is_empty() {
            let feeds = u32::try_from(self.voice_bus_feeds.len()).unwrap_or(u32::MAX);
            self.voices.bump_activity_by("Voice", feeds);
        }

        // Ducking + bus volume composition (snapshot blend eased by BusBlend).
        // The activity map is borrowed only for the advance; bus commands are collected when
        // the 0.05 dB gate fires so a steady mix does not clone bus names.
        self.duck.advance(dt, &self.duck_rules, self.voices.activity());
        let mut pending_buses: Vec<(String, f32)> = Vec::new();
        let master_bus = (self.focus_duck_db != 0.0)
            .then(|| self.master_bus_name().map(str::to_owned))
            .flatten();
        let focus_duck_db = self.focus_duck_db;
        {
            let offsets = self.duck.offsets();
            let snapshots = &self.snapshots;
            for (bus, blend) in &mut self.bus_mix {
                let distance = blend.target_db - blend.current_db;
                let step = distance.abs().min(blend.rate_db_per_sec * dt as f32);
                if distance > 0.0 {
                    blend.current_db += step;
                } else {
                    blend.current_db -= step;
                }
                let duck_offset = offsets.get(bus).copied().unwrap_or(0.0);
                let focus_offset = if master_bus.as_deref() == Some(bus.as_str()) {
                    focus_duck_db
                } else {
                    0.0
                };
                // An active snapshot's mute override beats the host mute (`audio-buses` v1).
                let muted = snapshots.target_mute(bus).unwrap_or(blend.muted);
                let final_db = if muted {
                    -100.0
                } else {
                    blend.current_db + duck_offset + focus_offset
                };
                // `last_applied_db` starts as NaN (nothing applied yet): NaN arithmetic is never
                // `> 0.05`, so the first application must be checked for explicitly.
                if blend.last_applied_db.is_nan() || (blend.last_applied_db - final_db).abs() > 0.05 {
                    blend.last_applied_db = final_db;
                    blend.volume_revision = blend.volume_revision.wrapping_add(1);
                    pending_buses.push((bus.clone(), final_db));
                }
            }
        }
        let fade = Duration::from_secs_f64((dt * 2.0).clamp(0.001, 0.05));
        for (bus, final_db) in &pending_buses {
            self.buses.set_volume(bus, *final_db, fade);
        }

        // Streaming decoders report failures out of band; surface them instead of going silent.
        for entry in &mut self.voices.entries {
            if let Some(instance) = entry.instance.as_mut()
                && let Some(error) = instance.pop_error()
            {
                tracing::warn!(
                    target: "regia_audio",
                    sound = %entry.asset.label(),
                    "streaming decoder error: {error}"
                );
            }
        }

        // Virtualisation.
        let _reconcile_span = tracing::trace_span!("audio_tick_reconcile").entered();
        let actions = if self.mixer_down() {
            self.voices.note_reconcile_skipped();
            crate::voices::ReconcileActions::default()
        } else {
            self.voices.reconcile()
        };
        for id in actions.virtualise {
            if let Some(entry) = self.voices.get_mut(id) {
                entry.virtualise();
            }
        }
        for id in actions.revive {
            self.revive_voice(id);
        }
        self.voices.recount_real();

        // Patches (world sound: a zero step while the gameplay pause is on).
        self.tick_patches(self.world_step(dt));
        // Forget shared rotor synth blocks whose voices ended.
        let voices = &self.voices;
        self.rotor_voices.retain(|id, _| voices.get(*id).is_some());
        // Last: tool debug mutes override every volume write above.
        self.reassert_debug_mutes();
    }

    /// Revives a virtualised voice from its cursor.
    fn revive_voice(&mut self, id: SoundInstanceId) {
        let Some(entry) = self.voices.get_mut(id) else {
            return;
        };
        let mut params = entry.params.clone();
        params.start_offset_secs = entry.virtual_cursor_secs.max(0.0);
        // A host rate is absolute: the emitter multiplier does not compose with it (ADR-11865).
        params.pitch *= entry.live_emitter_pitch();
        params.fade_in = Some(Duration::from_millis(30));
        params.volume_db = entry.base_volume_db;
        let gain = entry.gain;
        let asset = entry.asset.clone();
        let bus = entry.bus.clone();
        let played = match self.rotor_voices.get(&id).cloned() {
            Some(shared) => {
                let rate = self.mixdown().map_or(self.output_sample_rate, |j| j.sample_rate);
                let data = PlayData::RotorSynth(crate::rotor_audio::RotorSynthData::new(
                    shared,
                    rate,
                    Duration::from_millis(30),
                ));
                self.play_revived(id, &bus, data)
            }
            None => asset
                .play_data_with_gain(&params, gain)
                .and_then(|data| self.play_revived(id, &bus, data)),
        };
        match played {
            Ok(mut instance) => {
                instance.watch_render_clock(self.backend.limiter().render_clock());
                if let Some(entry) = self.voices.get_mut(id) {
                    entry.instance = Some(instance);
                    entry.virtual_cursor_secs = 0.0;
                    if entry.paused || entry.held {
                        // A pause the host asked for survives the revive: re-apply it at
                        // once (a fresh handle has not been heard, so no declick fade).
                        if let Some(instance) = entry.instance.as_mut() {
                            instance.pause(Duration::ZERO);
                        }
                    }
                }
                self.forget_sent_frame(id);
                self.voices.note_revived(id);
            }
            Err(error) => {
                if self.voices.note_revive_failed(id) {
                    tracing::warn!(target: "regia_audio", "voice {id:?} could not revive: {error}");
                }
            }
        }
    }
}

/// Stops the loops of a patch whose spawn failed part-way: the current layer's `loops` and every
/// finished layer, so no orphaned voice keeps playing without an id.
fn stop_patch_loops(loops: &mut [PatchLoop], layers: &mut [PatchLayerRuntime]) {
    let started = loops
        .iter_mut()
        .chain(layers.iter_mut().flat_map(|layer| layer.loops.iter_mut()));
    for patch_loop in started {
        patch_loop.instance.stop(Duration::ZERO);
    }
    for granular in layers.iter().filter_map(|layer| layer.granular.as_ref()) {
        granular.stop();
    }
}

/// The one-off low-pass child track a filtered cue voice plays on (flat, positional and attached
/// plays; an attached voice's is a sub-track of its emitter's track, ADR-5977):
/// it persists until its sounds finish, so the voice holds its handle until then.
fn low_pass_track(cutoff_hz: f32) -> TrackBuilder {
    let mut builder = TrackBuilder::new().persist_until_sounds_finish(true);
    let _filter = builder.add_effect(
        FilterBuilder::new()
            .mode(FilterMode::LowPass)
            .cutoff(f64::from(cutoff_hz))
            .resonance(0.0),
    );
    builder
}

/// Plays prepared data through a bus track.
fn play_data_on(buses: &mut Buses, bus: &str, data: PlayData) -> Result<SoundInstance, AudioError> {
    let track = buses
        .track(bus)
        .ok_or_else(|| AudioError::UnknownBus(bus.into()))?;
    match data {
        PlayData::Static(data) => Ok(SoundInstance::from_static(
            track.play(data).map_err(crate::sound::play_error)?,
        )),
        #[cfg(not(target_arch = "wasm32"))]
        PlayData::Streaming(data) => Ok(SoundInstance::from_streaming(
            track.play(data).map_err(crate::sound::play_error)?,
        )),
        PlayData::RotorSynth(data) => Ok(SoundInstance::from_rotor(
            track.play(data).map_err(crate::sound::play_error)?,
        )),
    }
}

/// Plays prepared data through an explicit track handle.
fn play_data_on_track(track: &mut TrackHandle, data: PlayData) -> Result<SoundInstance, AudioError> {
    match data {
        PlayData::Static(data) => Ok(SoundInstance::from_static(
            track.play(data).map_err(crate::sound::play_error)?,
        )),
        #[cfg(not(target_arch = "wasm32"))]
        PlayData::Streaming(data) => Ok(SoundInstance::from_streaming(
            track.play(data).map_err(crate::sound::play_error)?,
        )),
        PlayData::RotorSynth(data) => Ok(SoundInstance::from_rotor(
            track.play(data).map_err(crate::sound::play_error)?,
        )),
    }
}

/// The resolved bus name of playback parameters.
/// The bus a play routes to: the params' bus, else the asset's default bus (spec 16 § 2), else
/// `Master`.
fn bus_of(params: &PlaybackParams, asset: Option<&SoundAsset>) -> String {
    params
        .bus
        .clone()
        .or_else(|| asset.and_then(|asset| asset.default_bus().map(str::to_string)))
        .unwrap_or_else(|| "Master".into())
}

/// Resolves the play's bus ([`bus_of`]) and records it in `params.bus`, so the voice's
/// bookkeeping (`VoiceEntry::bus`, revive, ducking) names the track it actually plays on — the
/// asset's default bus included. Returns the resolved bus.
fn resolved_params_bus(params: &mut PlaybackParams, asset: Option<&SoundAsset>) -> String {
    let bus = bus_of(params, asset);
    params.bus = Some(bus.clone());
    bus
}

fn priority_for(kind: VoiceKind) -> f32 {
    match kind {
        VoiceKind::OneShot | VoiceKind::Emitter(_) | VoiceKind::PatchLayer => voice_priority::NORMAL,
        VoiceKind::Music | VoiceKind::Announcer => voice_priority::HIGH,
        VoiceKind::VoiceChat | VoiceKind::ProtectedSpeech => voice_priority::CRITICAL,
    }
}

fn rate_for(from: f32, to: f32, fade_secs: f32) -> f32 {
    if fade_secs <= 1e-4 {
        f32::INFINITY
    } else {
        (to - from).abs() / fade_secs
    }
}

#[cfg(test)]
mod compile_checks {
    use super::*;

    #[test]
    fn audio_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Audio>();
    }
}

#[cfg(test)]
mod capture_state_tests {
    use super::*;
    use crate::voice::VoiceCaptureSettings;

    fn headless() -> Audio {
        Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        })
    }

    /// A headless audio with a live capture session whose stream is closed — the state
    /// `Audio::suspend_output` leaves, reproducible on a host with no microphone. The session
    /// asks for a device name that cannot match, so a resume attempt fails deterministically
    /// even on a host that has a real input.
    fn audio_with_suspended_capture() -> Audio {
        let mut audio = headless();
        let settings = VoiceCaptureSettings {
            device: Some("__regia_test_no_such_device__".into()),
            ..VoiceCaptureSettings::default()
        };
        audio.capture = Some(crate::voice::AudioCapture::stopped_for_test(&settings));
        audio
    }

    #[test]
    fn accessors_report_the_not_capturing_defaults() {
        let audio = headless();
        assert!(!audio.is_capturing());
        assert_eq!(audio.capture_channels(), 0);
        assert_eq!(audio.capture_dropped_frames(), 0);
        assert!(!audio.is_talking());
    }

    #[test]
    fn suspended_capture_reads_as_not_capturing() {
        let mut audio = audio_with_suspended_capture();
        audio.suspend_output();
        assert!(audio.output_suspended());
        // The microphone is released for the suspend: the accessors must read exactly like
        // "not capturing", not report the stale pre-suspend session state (ADR-4870).
        assert!(!audio.is_capturing(), "no microphone is held while suspended");
        assert_eq!(audio.capture_channels(), 0);
        assert_eq!(audio.capture_dropped_frames(), 0);
        assert!(!audio.is_talking());
    }

    #[test]
    fn a_failed_resume_keeps_the_accessors_at_not_capturing() {
        let mut audio = audio_with_suspended_capture();
        audio.suspend_output();
        // The headless host has no input device, so the capture cannot re-open; the output
        // itself resumes. The accessors must keep reading "not capturing" until the
        // microphone really comes back.
        assert!(audio.resume_output(), "the offline output resumes");
        assert!(!audio.output_suspended());
        assert!(!audio.is_capturing());
        assert_eq!(audio.capture_channels(), 0);
        assert_eq!(audio.capture_dropped_frames(), 0);
        assert!(!audio.is_talking());
    }

    #[test]
    fn suspend_while_suspended_is_a_no_op() {
        let mut audio = audio_with_suspended_capture();
        audio.suspend_output();
        let once = (audio.suspend_count(), audio.resume_count());
        audio.suspend_output();
        assert_eq!(
            (audio.suspend_count(), audio.resume_count()),
            once,
            "the counters only count real transitions"
        );
        assert!(!audio.is_capturing());
    }
}

#[cfg(test)]
mod asset_default_tests {
    use super::*;

    fn headless() -> Audio {
        Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        })
    }

    fn tone(len: usize) -> SoundAsset {
        let clip = crate::SoundClip::new(vec![0.1; len], 48_000).expect("clip");
        SoundAsset::from_clip(&clip)
    }

    /// Spec 16 § 2: the sound asset's default bus routes a play whose params name no bus; an
    /// explicit params bus still wins; an asset without a default routes to `Master`.
    #[test]
    fn spec16_section2_the_assets_default_bus_routes_a_bus_less_play() {
        let mut audio = headless();
        let asset = tone(4_800).with_default_bus("Sfx");
        let id = audio
            .start_asset(&asset, PlaybackParams::default())
            .expect("plays");
        assert_eq!(audio.voices.get(id).expect("voice").bus.as_ref(), "Sfx");
        let id = audio
            .start_asset(&asset, PlaybackParams::on_bus("Music"))
            .expect("plays");
        assert_eq!(audio.voices.get(id).expect("voice").bus.as_ref(), "Music");
        let plain = tone(4_800);
        let id = audio
            .start_asset(&plain, PlaybackParams::default())
            .expect("plays");
        assert_eq!(audio.voices.get(id).expect("voice").bus.as_ref(), "Master");
    }
}

/// Spec 16 § 3: a cue plays in 3D — `play_at(cue, …)` at a position, `play_on(entity, cue)`
/// attached to an entity — with the cue's variation, bus, limits and name intact.
#[cfg(test)]
mod cue_place_tests {
    use super::*;
    use crate::spatial::AudioEmitter;
    use regia_core::math::Vec3;

    fn headless() -> Audio {
        Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        })
    }

    fn tone(len: usize) -> SoundAsset {
        let clip = crate::SoundClip::new(vec![0.2; len], 48_000).expect("clip");
        SoundAsset::from_clip(&clip)
    }

    fn single_cue(name: &str) -> crate::cue::SoundCue {
        crate::cue::SoundCue::new(
            name,
            vec![crate::cue::CueEntry {
                asset: tone(4_800),
                weight: 1.0,
            }],
        )
    }

    #[test]
    fn play_cue_at_registers_a_spatial_one_shot_under_the_cue_name() {
        let mut audio = headless();
        audio.register_cue(single_cue("hit"));
        let emitter = AudioEmitter::default();
        let id = audio
            .play_cue_at("hit", Vec3::new(3.0, 0.0, 0.0), &emitter)
            .expect("plays")
            .expect("audible");
        let entry = audio.voices.get(id).expect("voice");
        assert_eq!(entry.kind, VoiceKind::OneShot, "a positional cue is a one-shot");
        assert_eq!(entry.cue.as_deref(), Some("hit"), "tracked under the cue name");
        assert!(entry.gain < 1.0, "distance gain applied: {}", entry.gain);
        assert_eq!(audio.played_count(), 1);
    }

    #[test]
    fn play_cue_at_out_of_range_is_silent_and_not_counted() {
        let mut audio = headless();
        audio.register_cue(single_cue("hit"));
        let emitter = AudioEmitter::default();
        // 1 km away, max_distance 50 m: nothing audible reaches the listener.
        let id = audio
            .play_cue_at("hit", Vec3::new(1_000.0, 0.0, 0.0), &emitter)
            .expect("plays");
        assert_eq!(id, None, "no path is audible");
        assert_eq!(audio.played_count(), 0, "an inaudible play is not counted");
    }

    #[test]
    fn play_cue_at_applies_the_cooldown() {
        let mut audio = headless();
        let mut cue = single_cue("hit");
        cue.cooldown = Duration::from_millis(100);
        audio.register_cue(cue);
        let emitter = AudioEmitter::default();
        assert!(
            audio
                .play_cue_at("hit", Vec3::ZERO, &emitter)
                .expect("plays")
                .is_some()
        );
        assert!(
            audio
                .play_cue_at("hit", Vec3::ZERO, &emitter)
                .expect("plays")
                .is_none(),
            "cooldown"
        );
        audio.tick(0.2);
        assert!(
            audio
                .play_cue_at("hit", Vec3::ZERO, &emitter)
                .expect("plays")
                .is_some(),
            "after"
        );
    }

    #[test]
    fn play_cue_seeded_at_replays_the_same_variation() {
        let mut audio = headless();
        let mut cue = single_cue("vary");
        cue.pitch_range = (0.5, 2.0);
        audio.register_cue(cue);
        let emitter = AudioEmitter::default();
        let seed = crate::cue::cue_event_seed(7, 100);
        let pitch_of = |audio: &Audio, id: SoundInstanceId| audio.voices.get(id).expect("voice").params.pitch;
        let a = audio
            .play_cue_seeded_at("vary", seed, Vec3::ZERO, &emitter)
            .expect("plays")
            .expect("audible");
        let b = audio
            .play_cue_seeded_at("vary", seed, Vec3::ZERO, &emitter)
            .expect("plays")
            .expect("audible");
        assert_eq!(pitch_of(&audio, a), pitch_of(&audio, b), "same seed, same pitch");
        // And the variation actually applied: the pick's pitch is a
        // draw inside the cue's range, not the neutral 1.0, and another seed draws another one.
        let pitch = pitch_of(&audio, a);
        assert!((0.5..=2.0).contains(&pitch), "inside the cue's range: {pitch}");
        assert_ne!(pitch, 1.0, "the variation applied, not the neutral pitch");
        let c = audio
            .play_cue_seeded_at("vary", crate::cue::cue_event_seed(8, 100), Vec3::ZERO, &emitter)
            .expect("plays")
            .expect("audible");
        assert_ne!(pitch_of(&audio, c), pitch, "another seed, another variation");
    }

    #[test]
    fn play_cue_on_attaches_an_emitter_voice_that_follows_the_entity() {
        let mut audio = headless();
        audio.register_cue(single_cue("hit"));
        let entity = Entity::from_raw_u32(9).expect("entity");
        let emitter = AudioEmitter::default();
        let id = audio
            .play_cue_on("hit", entity, &emitter)
            .expect("plays")
            .expect("started");
        let entry = audio.voices.get(id).expect("voice");
        assert_eq!(entry.kind, VoiceKind::Emitter(entity), "attached to the entity");
        assert_eq!(entry.cue.as_deref(), Some("hit"));
        // The emitter reports the live voice.
        assert_eq!(
            audio
                .emitter_status()
                .iter()
                .find(|s| s.entity == entity)
                .map(|s| s.voices),
            Some(1)
        );
    }

    #[test]
    fn play_cue_on_keeps_the_cue_pitch_variation() {
        let mut audio = headless();
        let mut cue = single_cue("vary");
        cue.pitch_range = (1.5, 1.5);
        audio.register_cue(cue);
        let entity = Entity::from_raw_u32(5).expect("entity");
        let emitter = AudioEmitter::default();
        let id = audio
            .play_cue_on("vary", entity, &emitter)
            .expect("plays")
            .expect("started");
        // The attached voice keeps the cue's locked 1.5 pitch in its params (Doppler composes on
        // the live handle, not in params).
        assert_eq!(audio.voices.get(id).expect("voice").params.pitch, 1.5);
    }

    #[test]
    fn an_unknown_cue_in_3d_is_an_error() {
        let mut audio = headless();
        let emitter = AudioEmitter::default();
        assert!(matches!(
            audio.play_cue_at("nope", Vec3::ZERO, &emitter),
            Err(AudioError::UnknownEntry(_))
        ));
        assert!(matches!(
            audio.play_cue_on("nope", Entity::from_raw_u32(1).expect("e"), &emitter),
            Err(AudioError::UnknownEntry(_))
        ));
    }

    /// A two-entry sequential cue whose entries tell apart by length (4 800 / 4 900 frames).
    fn sequential_cue(name: &str) -> crate::cue::SoundCue {
        let mut cue = crate::cue::SoundCue::new(
            name,
            [4_800, 4_900]
                .into_iter()
                .map(|len| crate::cue::CueEntry {
                    asset: tone(len),
                    weight: 1.0,
                })
                .collect(),
        );
        cue.mode = crate::cue::CuePlayMode::Sequential;
        cue.max_concurrent = None;
        cue
    }

    fn frames_of(audio: &Audio, id: SoundInstanceId) -> usize {
        (audio.voices.get(id).expect("voice").asset.duration_secs() * 48_000.0).round() as usize
    }

    /// The selector rollback on the 3D places: a `play_cue_at`
    /// that reaches nothing audible, and a `play_cue_at` / `play_cue_on` that fails, consume no
    /// pick: the sequential cue plays entry 0 next.
    #[test]
    fn a_failed_or_inaudible_3d_cue_play_leaves_the_selector_unchanged() {
        let mut audio = headless();
        audio.register_cue(sequential_cue("seq"));
        let emitter = AudioEmitter::default();
        // Inaudible: 1 km away, nothing reaches the listener.
        let far = audio
            .play_cue_at("seq", Vec3::new(1_000.0, 0.0, 0.0), &emitter)
            .expect("no error");
        assert_eq!(far, None, "out of range");
        // Failed: the cue routes to a bus that does not exist.
        if let Some(cue) = audio.cues.get_mut("seq") {
            cue.bus = Some("no_such_bus".into());
        }
        assert!(
            audio
                .play_cue_at("seq", Vec3::new(2.0, 0.0, 0.0), &emitter)
                .is_err(),
            "unknown bus, positional"
        );
        let entity = Entity::from_raw_u32(21).expect("entity");
        assert!(
            audio.play_cue_on("seq", entity, &emitter).is_err(),
            "unknown bus, attached"
        );
        if let Some(cue) = audio.cues.get_mut("seq") {
            cue.bus = None;
        }
        let first = audio
            .play_cue_at("seq", Vec3::new(2.0, 0.0, 0.0), &emitter)
            .expect("plays")
            .expect("audible");
        assert_eq!(frames_of(&audio, first), 4_800, "entry 0 was not consumed");
        let second = audio
            .play_cue_on("seq", entity, &emitter)
            .expect("plays")
            .expect("started");
        assert_eq!(
            frames_of(&audio, second),
            4_900,
            "a played pick advances the cursor"
        );
    }

    /// The steal waits until the new play is known audible. A far
    /// positional play that reaches nothing keeps the near voice it would have replaced.
    #[test]
    fn an_inaudible_positional_play_steals_nothing() {
        let mut audio = headless();
        let mut cue = single_cue("shot");
        cue.max_concurrent = Some(1);
        cue.steal = StealPolicy::Oldest;
        audio.register_cue(cue);
        let emitter = AudioEmitter::default();
        let near = audio
            .play_cue_at("shot", Vec3::new(2.0, 0.0, 0.0), &emitter)
            .expect("plays")
            .expect("audible");
        let far = audio
            .play_cue_at("shot", Vec3::new(1_000.0, 0.0, 0.0), &emitter)
            .expect("no error");
        assert_eq!(far, None, "nothing audible");
        let entry = audio
            .voices
            .get(near)
            .expect("the near voice is still registered");
        assert!(
            entry.instance.is_some() && !entry.stopping,
            "the near voice was not stolen by an inaudible play"
        );
        // An audible play does steal it.
        let next = audio
            .play_cue_at("shot", Vec3::new(3.0, 0.0, 0.0), &emitter)
            .expect("plays")
            .expect("audible");
        assert_ne!(next, near);
        assert!(
            audio.voices.get(near).is_none_or(|e| e.stopping),
            "an audible play steals the oldest"
        );
    }

    /// A positional play that takes both the airborne and the ground path
    /// registers two voices under the cue, but it is one play: it counts once toward
    /// `max_concurrent`, and a steal stops both voices.
    #[test]
    fn a_two_path_positional_play_counts_once_toward_max_concurrent() {
        let mut audio = headless();
        let mut medium = crate::AudioMedium::earth();
        medium.ground = "bedrock".into();
        audio.set_medium(medium);
        audio.set_listener(crate::ListenerFrame::looking_at(Vec3::ZERO, Vec3::X));
        let mut cue = single_cue("boom");
        cue.max_concurrent = Some(2);
        cue.steal = StealPolicy::None;
        audio.register_cue(cue);
        // One explosion through the medium, tagged with the cue (as `play_cue_at` tags it).
        let loud = AudioEmitter {
            min_distance: 30.0,
            max_distance: 5_000.0,
            ..AudioEmitter::default()
        };
        let first = audio
            .start_request(PlayRequest {
                asset: tone(48_000),
                params: PlaybackParams::on_bus("World"),
                position: Some(Vec3::new(300.0, 0.0, 0.0)),
                kind: VoiceKind::OneShot,
                cue: Some(Arc::from("boom")),
                emitter: Some(loud),
                propagation: Some(crate::coupling::AudioPropagation::for_category(
                    crate::coupling::EmitterCategory::Explosion,
                )),
                filter_cutoff_hz: None,
            })
            .expect("plays")
            .expect("audible");
        let tagged: Vec<SoundInstanceId> = audio
            .voices
            .iter()
            .filter(|e| e.cue.as_deref() == Some("boom") && e.instance.is_some())
            .map(|e| e.id)
            .collect();
        assert_eq!(tagged.len(), 2, "the play took both paths: {tagged:?}");
        assert_eq!(audio.cue_plays_active("boom"), 1, "two path voices, one play");
        assert_eq!(audio.played_log.len(), 1, "one played entry per request");
        // With max 2 and no steal, a second play still fits.
        assert!(
            audio.play_cue("boom").expect("cue").is_some(),
            "the two-path play counted once, so the limit of 2 is not reached"
        );
        assert!(audio.play_cue("boom").expect("cue").is_none(), "now it is");
        // Stealing the play stops both of its voices.
        audio.stop_cue_play(first, Duration::ZERO);
        for id in tagged {
            assert!(
                audio.voices.get(id).is_none_or(|e| e.stopping),
                "voice {id:?} of the stolen play stopped"
            );
        }
    }

    fn live_ids(audio: &Audio, name: &str) -> Vec<SoundInstanceId> {
        audio.cue_play_ids(name)
    }

    /// `StealPolicy::Random` draws victim indices from `Rng::with_stream(world_seed, STEAL_STREAM)`
    /// after the variation pick. A play seed does not move that stream. The same world seed and
    /// the same plays steal the same voices.
    #[test]
    fn random_steal_follows_the_world_seed_stream() {
        fn stolen_sequence(seed: u64, seeded_plays: bool) -> Vec<u64> {
            let mut audio = Audio::new(&AudioSettings {
                headless: true,
                world_seed: seed,
                ..AudioSettings::default()
            });
            let mut cue = single_cue("hit");
            cue.max_concurrent = Some(3);
            cue.steal = StealPolicy::Random;
            // A long clip so a 1/60 step does not retire it on its own.
            cue.entries[0].asset = tone(48_000);
            audio.register_cue(cue);
            let mut stolen = Vec::new();
            for play in 0..9 {
                let before = live_ids(&audio, "hit");
                let started = if seeded_plays {
                    audio.play_cue_seeded("hit", 0xC0FFEE ^ (play as u64).wrapping_mul(17))
                } else {
                    audio.play_cue("hit")
                }
                .expect("play")
                .expect("audible");
                audio.tick(1.0 / 60.0);
                let after = live_ids(&audio, "hit");
                if before.len() >= 3 {
                    let gone: Vec<u64> = before
                        .iter()
                        .filter(|id| !after.contains(id))
                        .map(|id| id.0)
                        .collect();
                    assert_eq!(gone.len(), 1, "one victim, play {play}");
                    stolen.push(gone[0]);
                    assert!(after.contains(&started), "the new play is live");
                }
            }
            assert_eq!(stolen.len(), 6, "the first three plays fill the cap");
            stolen
        }

        let plain = stolen_sequence(0x5A11, false);
        let seeded = stolen_sequence(0x5A11, true);
        assert_eq!(seeded, plain, "a play seed does not change the victim");

        let mut expect = regia_core::math::Rng::with_stream(0x5A11, STEAL_STREAM);
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            world_seed: 0x5A11,
            ..AudioSettings::default()
        });
        let mut cue = single_cue("hit");
        cue.max_concurrent = Some(3);
        cue.steal = StealPolicy::Random;
        cue.entries[0].asset = tone(48_000);
        audio.register_cue(cue);
        let mut draws = 0;
        for _ in 0..9 {
            let before = live_ids(&audio, "hit");
            audio.play_cue("hit").expect("play").expect("audible");
            audio.tick(1.0 / 60.0);
            if before.len() >= 3 {
                let index = expect.range(0..before.len());
                let after = live_ids(&audio, "hit");
                let gone = before.iter().find(|id| !after.contains(id)).expect("victim");
                assert_eq!(*gone, before[index], "draw {draws}");
                draws += 1;
            }
        }
        assert_eq!(draws, 6);

        audio.set_world_seed(0x5A11);
        let before = live_ids(&audio, "hit");
        let mut fresh = regia_core::math::Rng::with_stream(0x5A11, STEAL_STREAM);
        let index = fresh.range(0..before.len());
        audio.play_cue("hit").expect("play").expect("audible");
        let after = live_ids(&audio, "hit");
        let gone = before.iter().find(|id| !after.contains(id)).expect("victim");
        assert_eq!(*gone, before[index], "set_world_seed restarts the stream");
    }

    /// `play_cue_at` keeps the cue's authored low-pass (each path voice
    /// holds its one-off filtered track, like a flat play's).
    #[test]
    fn play_cue_at_keeps_the_cues_low_pass_track() {
        let mut audio = headless();
        let mut cue = single_cue("muffled");
        cue.filter_cutoff_hz = Some(400.0);
        audio.register_cue(cue);
        audio.register_cue(single_cue("open"));
        let emitter = AudioEmitter::default();
        let id = audio
            .play_cue_at("muffled", Vec3::new(2.0, 0.0, 0.0), &emitter)
            .expect("plays")
            .expect("audible");
        assert!(
            audio.voices.get(id).expect("voice").filter_track.is_some(),
            "the positional voice plays on the cue's low-pass track"
        );
        let id = audio
            .play_cue_at("open", Vec3::new(2.0, 0.0, 0.0), &emitter)
            .expect("plays")
            .expect("audible");
        assert!(
            audio.voices.get(id).expect("voice").filter_track.is_none(),
            "an unfiltered cue needs no track"
        );
    }

    /// A cue emitter's voice composes the emitter's `volume_db` with the
    /// cue's level, at start and on every sync.
    #[test]
    fn a_cue_emitter_applies_the_emitters_volume() {
        let mut audio = headless();
        let mut cues = crate::CueAssets::default();
        let mut cue = single_cue("steps");
        cue.volume_db = -3.0;
        cues.add("steps", cue);
        let entity = Entity::from_raw_u32(4).expect("entity");
        let mut update = EmitterUpdate {
            entity,
            emitter: AudioEmitter {
                cue_name: "steps".into(),
                volume_db: -20.0,
                ..AudioEmitter::default()
            },
            frame: crate::spatial::EmitterFrame::default(),
        };
        let base_of = |audio: &Audio| {
            audio
                .voices
                .iter()
                .find(|e| e.kind == VoiceKind::Emitter(entity))
                .map(|e| e.base_volume_db)
        };
        audio.sync_emitter_frames(std::slice::from_ref(&update), 1.0 / 60.0, None, Some(&cues), None);
        assert_eq!(base_of(&audio), Some(-23.0), "cue −3 dB plus emitter −20 dB");
        update.emitter.volume_db = -6.0;
        audio.sync_emitter_frames(std::slice::from_ref(&update), 1.0 / 60.0, None, Some(&cues), None);
        assert_eq!(
            base_of(&audio),
            Some(-9.0),
            "a changed emitter volume applies to the cue voice"
        );
    }

    #[test]
    fn an_emitter_with_a_cue_autoplays_a_variation() {
        let mut audio = headless();
        let mut cues = crate::CueAssets::default();
        cues.add("steps", single_cue("steps"));
        let entity = Entity::from_raw_u32(3).expect("entity");
        let emitter = AudioEmitter {
            cue_name: "steps".into(),
            looping: false,
            ..AudioEmitter::default()
        };
        let update = EmitterUpdate {
            entity,
            emitter: emitter.clone(),
            frame: crate::spatial::EmitterFrame {
                position: Vec3::ZERO,
                ..Default::default()
            },
        };
        audio.sync_emitter_frames(&[update], 1.0 / 60.0, None, Some(&cues), None);
        let status = audio
            .emitter_status()
            .into_iter()
            .find(|s| s.entity == entity)
            .expect("the emitter is tracked");
        assert_eq!(status.voices, 1, "the cue autoplayed one variation");
        let live_emitter_voices = |audio: &Audio| -> Vec<(SoundInstanceId, f64)> {
            audio
                .voices
                .iter()
                .filter(|e| e.kind == VoiceKind::Emitter(entity) && e.instance.is_some() && !e.stopping)
                .map(|e| (e.id, e.asset.duration_secs()))
                .collect()
        };
        let cue_voice = live_emitter_voices(&audio);
        assert_eq!(cue_voice.len(), 1, "one live cue voice: {cue_voice:?}");
        // Switching to a sound drops the cue voice and plays the sound (the switch really goes
        // to a sound). The sound is twice the cue entry's length, so the
        // live voice tells which one plays.
        let mut sounds = crate::SoundAssets::default();
        sounds.add("hum", tone(9_600));
        let sound_emitter = AudioEmitter {
            sound_name: "hum".into(),
            cue_name: "steps".into(),
            ..AudioEmitter::default()
        };
        let update = EmitterUpdate {
            entity,
            emitter: sound_emitter,
            frame: crate::spatial::EmitterFrame::default(),
        };
        audio.sync_emitter_frames(&[update], 1.0 / 60.0, Some(&sounds), Some(&cues), None);
        let now = live_emitter_voices(&audio);
        assert_eq!(now.len(), 1, "only the sound plays: {now:?}");
        assert_ne!(now[0].0, cue_voice[0].0, "the cue voice was dropped");
        assert!(
            (now[0].1 - 0.2).abs() < 1e-9,
            "the live voice is the 9 600-frame sound, not the 4 800-frame cue entry: {now:?}"
        );
        // A silent emitter stops the sound too.
        let silent = AudioEmitter {
            autoplay: false,
            ..AudioEmitter::default()
        };
        let update = EmitterUpdate {
            entity,
            emitter: silent,
            frame: crate::spatial::EmitterFrame::default(),
        };
        audio.sync_emitter_frames(&[update], 1.0 / 60.0, Some(&sounds), Some(&cues), None);
        assert_eq!(audio.real_voice_count(), 0, "a silent emitter stops the voice");
    }

    #[test]
    fn an_emitter_with_an_empty_cue_plays_nothing() {
        // `SoundCue::new("x", vec![])` is accepted by `CueAssets::add` (the rustdoc example in
        // cue.rs builds one); the flat play path guards it (`play_cue_with_no_entries_plays_nothing`),
        // so the emitter autoplay path must not index `entries[0]` either.
        let mut audio = headless();
        let mut cues = crate::CueAssets::default();
        cues.add("empty", crate::cue::SoundCue::new("empty", vec![]));
        let entity = Entity::from_raw_u32(4).expect("entity");
        let emitter = AudioEmitter {
            cue_name: "empty".into(),
            ..AudioEmitter::default()
        };
        let update = EmitterUpdate {
            entity,
            emitter: emitter.clone(),
            frame: crate::spatial::EmitterFrame::default(),
        };
        for _ in 0..2 {
            audio.sync_emitter_frames(std::slice::from_ref(&update), 1.0 / 60.0, None, Some(&cues), None);
            assert_eq!(audio.real_voice_count(), 0, "an empty cue autoplays nothing");
        }
    }

    /// `pause_voice` is public spec surface; the pause must
    /// survive the internal replays that rebuild an emitter's track (here: a bus change) and a
    /// virtualise/revive round trip.
    #[test]
    fn a_paused_emitter_voice_stays_paused_across_rebuilds() {
        use kira::sound::PlaybackState;
        let mut audio = headless();
        let mut sounds = crate::SoundAssets::default();
        sounds.add("hum", tone(9_600));
        let entity = Entity::from_raw_u32(5).expect("entity");
        let base = EmitterUpdate {
            entity,
            emitter: AudioEmitter {
                sound_name: "hum".into(),
                ..AudioEmitter::default()
            },
            frame: crate::spatial::EmitterFrame::default(),
        };
        audio.sync_emitter_frames(std::slice::from_ref(&base), 1.0 / 60.0, Some(&sounds), None, None);
        // Render a block: kira only advances a handle's playback state while the mixer runs.
        let _ = audio.render_offline(480);
        let id = audio
            .voices
            .iter()
            .find(|e| e.kind == VoiceKind::Emitter(entity))
            .map(|e| e.id)
            .expect("the emitter autoplayed a voice");
        audio.pause_voice(id, Duration::ZERO);
        let _ = audio.render_offline(960);
        let entry = audio.voices.get(id).expect("voice");
        assert!(entry.paused, "pause_voice records the pause on the entry");
        assert_eq!(
            entry.instance.as_ref().expect("live").state(),
            PlaybackState::Paused,
            "the live handle paused"
        );

        // A bus change rebuilds the emitter's track and replays every voice onto it.
        let moved = EmitterUpdate {
            emitter: AudioEmitter {
                bus: Some("Sfx".into()),
                ..base.emitter.clone()
            },
            ..base
        };
        audio.sync_emitter_frames(&[moved], 1.0 / 60.0, Some(&sounds), None, None);
        let _ = audio.render_offline(960);
        let entry = audio.voices.get(id).expect("the voice moved, id kept");
        assert!(
            entry.paused,
            "the rebuild replay keeps the pause (the old behaviour un-paused it)"
        );
        assert_eq!(
            entry.instance.as_ref().expect("replayed").state(),
            PlaybackState::Paused,
            "the replayed handle is paused, not playing"
        );

        // A virtualise/revive round trip (the voice fell out of the budget, then came back):
        // the revive must not play either.
        audio.voices.get_mut(id).expect("voice").virtualise();
        assert!(audio.voices.get(id).expect("voice").instance.is_none());
        audio.revive_voice(id);
        let _ = audio.render_offline(960);
        let entry = audio.voices.get(id).expect("voice");
        assert!(entry.paused, "the revive re-applies the pause");
        assert_eq!(
            entry.instance.as_ref().expect("revived").state(),
            PlaybackState::Paused,
            "the revived handle is paused, not playing"
        );

        // `resume_voice` clears it.
        audio.resume_voice(id, Duration::ZERO);
        assert!(!audio.voices.get(id).expect("voice").paused);
    }

    /// The `played_log` cap must not break "one played entry
    /// per request" for a two-path positional play. With the log one entry short of its cap,
    /// the airborne entry fills it and the ground entry overflowed it: the half-drain ran
    /// inside the request, so the truncate back to the saved length did nothing and the
    /// request logged two entries.
    #[test]
    fn a_two_path_play_logs_once_across_the_log_cap() {
        let mut audio = headless();
        let mut medium = crate::AudioMedium::earth();
        medium.ground = "bedrock".into();
        audio.set_medium(medium);
        audio.set_listener(crate::ListenerFrame::looking_at(Vec3::ZERO, Vec3::X));
        let filler = PlayedOneShot {
            clip_len: 1,
            sample_rate: 48_000,
            position: None,
        };
        audio.played_log = vec![filler; Audio::PLAYED_LOG_CAP - 1];
        let position = Vec3::new(300.0, 0.0, 0.0);
        audio
            .start_request(PlayRequest {
                asset: tone(48_000),
                params: PlaybackParams::on_bus("World"),
                position: Some(position),
                kind: VoiceKind::OneShot,
                cue: None,
                emitter: Some(AudioEmitter {
                    min_distance: 30.0,
                    max_distance: 5_000.0,
                    ..AudioEmitter::default()
                }),
                propagation: Some(crate::coupling::AudioPropagation::for_category(
                    crate::coupling::EmitterCategory::Explosion,
                )),
                filter_cutoff_hz: None,
            })
            .expect("plays")
            .expect("audible");
        assert_eq!(
            audio.voices.iter().filter(|e| e.instance.is_some()).count(),
            2,
            "the play took both paths"
        );
        let logged = audio
            .played()
            .iter()
            .filter(|p| p.position == Some(position))
            .count();
        assert_eq!(logged, 1, "one played entry per request, at the cap too");
        assert!(audio.played().len() <= Audio::PLAYED_LOG_CAP);
    }

    /// `played_log` is a diagnostics tail for tests and tools;
    /// a long one-shot-heavy session must not grow it without bound.
    #[test]
    fn played_log_keeps_only_the_recent_tail() {
        let mut audio = headless();
        let total = Audio::PLAYED_LOG_CAP + 100;
        for i in 0..total {
            // Micro-offsets keep every play inaudible-distance-wise identical (full gain) while
            // the recorded position identifies the play. Each voice is stopped at once and
            // reaped every few plays: kira caps the concurrent sounds, and the log — what
            // this test exercises — keeps the entry regardless of the voice's life.
            let at = Vec3::new(i as f32 * 1e-6, 0.0, 0.0);
            let id = audio
                .start_request(PlayRequest {
                    asset: tone(48),
                    params: PlaybackParams::on_bus("World"),
                    position: Some(at),
                    kind: VoiceKind::OneShot,
                    cue: None,
                    emitter: None,
                    propagation: None,
                    filter_cutoff_hz: None,
                })
                .expect("plays")
                .expect("audible at {at:?}");
            audio.stop_voice(id, Duration::ZERO);
            if i % 16 == 15 {
                audio.tick(1.0 / 60.0);
                let _ = audio.render_offline(960);
            }
        }
        let log = audio.played();
        assert!(
            log.len() <= Audio::PLAYED_LOG_CAP,
            "the log is capped: {} entries",
            log.len()
        );
        // The cap drops the oldest half each time it fills: after `total` plays the log holds
        // the tail, in order.
        let expected_len = total - Audio::PLAYED_LOG_CAP / 2;
        assert_eq!(log.len(), expected_len, "one half-drain happened");
        let first_kept = (total - log.len()) as f32 * 1e-6;
        assert_eq!(
            log[0].position,
            Some(Vec3::new(first_kept, 0.0, 0.0)),
            "the oldest retained entry"
        );
        assert_eq!(
            log[log.len() - 1].position,
            Some(Vec3::new((total - 1) as f32 * 1e-6, 0.0, 0.0)),
            "the newest entry is the last play"
        );
    }

    /// A `hz` sine cue lasting `secs`, with the authored low-pass `cutoff`.
    fn sine_cue(name: &str, hz: f32, secs: f64, cutoff: Option<f32>) -> crate::cue::SoundCue {
        let len = (secs * 48_000.0) as usize;
        let samples: Vec<f32> = (0..len)
            .map(|i| (i as f32 / 48_000.0 * hz * std::f32::consts::TAU).sin() * 0.5)
            .collect();
        let clip = crate::SoundClip::new(samples, 48_000).expect("clip");
        let mut cue = crate::cue::SoundCue::new(
            name,
            vec![crate::cue::CueEntry {
                asset: SoundAsset::from_clip(&clip),
                weight: 1.0,
            }],
        );
        cue.max_concurrent = None;
        cue.filter_cutoff_hz = cutoff;
        cue
    }

    /// RMS of the second half of `frames` 60 Hz blocks of offline output.
    fn tail_rms(audio: &mut Audio, frames: usize) -> f32 {
        let mut out = Vec::new();
        for _ in 0..frames {
            out.extend(audio.render_offline(800).expect("offline render"));
        }
        let tail = &out[out.len() / 2..];
        (tail.iter().map(|s| s * s).sum::<f32>() / tail.len().max(1) as f32).sqrt()
    }

    /// ADR-5977: `play_cue_on` holds the
    /// cue's low-pass track on the voice, like the flat and positional plays.
    #[test]
    fn play_cue_on_holds_the_cues_low_pass_track() {
        let mut audio = headless();
        let mut cue = single_cue("muffled");
        cue.filter_cutoff_hz = Some(400.0);
        audio.register_cue(cue);
        audio.register_cue(single_cue("open"));
        let emitter = AudioEmitter::default();
        let entity = Entity::from_raw_u32(31).expect("entity");
        let id = audio
            .play_cue_on("muffled", entity, &emitter)
            .expect("plays")
            .expect("started");
        assert!(
            audio.voices.get(id).expect("voice").filter_track.is_some(),
            "the attached voice plays on the cue's low-pass track"
        );
        let id = audio
            .play_cue_on("open", entity, &emitter)
            .expect("plays")
            .expect("started");
        assert!(
            audio.voices.get(id).expect("voice").filter_track.is_none(),
            "an unfiltered cue needs no track"
        );
    }

    /// ADR-5977: a filtered cue voice that is virtualised and revived plays on its held low-pass
    /// track again — filtered (not the bare bus or emitter track) and filtered once (no second
    /// filter stacked on the first) — for the flat, positional and attached places alike.
    #[test]
    fn a_revived_filtered_cue_voice_keeps_its_low_pass_once() {
        let entity = Entity::from_raw_u32(32).expect("entity");
        let emitter = AudioEmitter::default();
        let play = |audio: &mut Audio, place: usize| -> SoundInstanceId {
            match place {
                0 => audio.play_cue("whine"),
                1 => audio.play_cue_at("whine", Vec3::new(2.0, 0.0, 0.0), &emitter),
                _ => audio.play_cue_on("whine", entity, &emitter),
            }
            .expect("plays")
            .expect("started")
        };
        for (place, name) in ["flat", "at", "on"].into_iter().enumerate() {
            let level = |cutoff: Option<f32>, revive: bool| {
                let mut audio = headless();
                audio.register_cue(sine_cue("whine", 6_000.0, 2.0, cutoff));
                let id = play(&mut audio, place);
                let _ = tail_rms(&mut audio, 3);
                if revive {
                    audio.voices.get_mut(id).expect("voice").virtualise();
                    assert!(audio.voices.get(id).expect("voice").instance.is_none());
                    audio.revive_voice(id);
                    assert!(
                        audio.voices.get(id).expect("voice").instance.is_some(),
                        "{name}: the voice revived"
                    );
                }
                tail_rms(&mut audio, 8)
            };
            let open = level(None, true);
            let fresh = level(Some(300.0), false);
            let revived = level(Some(300.0), true);
            assert!(open > 1e-3, "{name}: control audible: {open}");
            assert!(
                revived < open * 0.2,
                "{name}: the revived voice is still low-passed: {revived} vs {open}"
            );
            assert!(
                revived > fresh * 0.25,
                "{name}: the revived voice is filtered once, not twice: {revived} vs {fresh}"
            );
        }
    }
}

#[cfg(test)]
mod seeded_cue_tests {
    use super::*;
    use crate::cue::{CueEntry, SoundCue};

    fn tone(len: usize) -> SoundAsset {
        let clip = crate::SoundClip::new(vec![0.1; len], 48_000).expect("clip");
        SoundAsset::from_clip(&clip)
    }

    fn audio_with_cues() -> Audio {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        for name in ["hit", "other"] {
            let entries = (0..5)
                .map(|i| CueEntry {
                    asset: tone(4_800 + i * 100),
                    weight: 1.0,
                })
                .collect();
            let mut cue = SoundCue::new(name, entries);
            cue.pitch_range = (0.8, 1.2);
            cue.volume_range_db = (-6.0, 0.0);
            audio.register_cue(cue);
        }
        audio
    }

    /// (clip length, pitch bits, volume bits) of the voice `id`.
    fn picked(audio: &Audio, id: SoundInstanceId) -> (usize, u32, u32) {
        let entry = audio.voices.get(id).expect("voice");
        (
            (entry.asset.duration_secs() * 48_000.0).round() as usize,
            entry.params.pitch.to_bits(),
            entry.params.volume_db.to_bits(),
        )
    }

    /// Plays both seeded APIs for a series of events and returns what each voice drew.
    fn run(names: &[&str]) -> Vec<(usize, u32, u32)> {
        let mut audio = audio_with_cues();
        let mut out = Vec::new();
        for event in 0..24u64 {
            for name in names {
                let a = audio
                    .play_cue_seeded(name, cue_seed(event))
                    .expect("cue")
                    .expect("played");
                out.push(picked(&audio, a));
                let b = audio
                    .play_cue_event(name, event, 1000 + event)
                    .expect("cue")
                    .expect("played");
                out.push(picked(&audio, b));
            }
        }
        out
    }

    fn cue_seed(event: u64) -> u64 {
        crate::cue::cue_event_seed(event, 7)
    }

    #[test]
    fn seeded_cue_apis_repeat_across_runs_and_differ_across_cue_names() {
        assert_eq!(
            run(&["hit"]),
            run(&["hit"]),
            "same seeds replay the same variation"
        );
        assert_eq!(run(&["other"]), run(&["other"]));
        assert_ne!(run(&["hit"]), run(&["other"]), "cue name is part of the stream");
    }

    /// A play that fails (here: an unknown bus) must not commit the pick: the sequential cue
    /// must offer the same entry again once the bus is fixed, not skip it.
    #[test]
    fn a_failed_play_does_not_advance_the_cue_selector() {
        let mut audio = audio_with_cues();
        let mut cue = SoundCue::new(
            "seq",
            vec![
                CueEntry {
                    asset: tone(4_800),
                    weight: 1.0,
                },
                CueEntry {
                    asset: tone(4_900),
                    weight: 1.0,
                },
            ],
        );
        cue.mode = crate::cue::CuePlayMode::Sequential;
        cue.bus = Some("no_such_bus".into());
        audio.register_cue(cue);
        // The pick happens before the bus lookup, and the play fails.
        assert!(audio.play_cue("seq").is_err(), "unknown bus");
        assert!(
            audio.voices.entries.is_empty(),
            "the failed play started no voice"
        );
        // Fix the bus: entry 0 must play — the failed pick was rolled back.
        if let Some(cue) = audio.cues.get_mut("seq") {
            cue.bus = Some("Master".into());
        }
        let first = audio.play_cue("seq").expect("cue").expect("played");
        assert_eq!(
            picked(&audio, first).0,
            4_800,
            "entry 0 plays first, not skipped by the failed attempt"
        );
        let second = audio.play_cue("seq").expect("cue").expect("played");
        assert_eq!(
            picked(&audio, second).0,
            4_900,
            "the successful plays advance the sequential cursor"
        );
    }

    #[test]
    fn filtered_cue_voice_keeps_its_track_alive() {
        let mut audio = audio_with_cues();
        let mut cue = SoundCue::new(
            "dull",
            vec![CueEntry {
                asset: tone(4_800),
                weight: 1.0,
            }],
        );
        cue.filter_cutoff_hz = Some(1_000.0);
        audio.register_cue(cue);
        let id = audio.play_cue("dull").expect("cue").expect("played");
        let entry = audio.voices.get(id).expect("voice");
        assert!(entry.filter_track.is_some(), "the voice owns the filter track");
        let plain = audio.play_cue("hit").expect("cue").expect("played");
        assert!(audio.voices.get(plain).expect("voice").filter_track.is_none());
    }

    #[test]
    fn filtered_cue_on_an_unknown_bus_is_an_error_and_plays_nothing() {
        let mut audio = audio_with_cues();
        let entry = || CueEntry {
            asset: tone(4_800),
            weight: 1.0,
        };
        let mut missing = SoundCue::new("dull_missing", vec![entry()]);
        missing.filter_cutoff_hz = Some(1_000.0);
        missing.bus = Some("Missing".into());
        audio.register_cue(missing);
        let mut master = SoundCue::new("dull_master", vec![entry()]);
        master.filter_cutoff_hz = Some(1_000.0);
        master.bus = Some("Master".into());
        audio.register_cue(master);

        let before = audio.played_count();
        assert!(matches!(
            audio.play_cue("dull_missing"),
            Err(AudioError::UnknownBus(bus)) if bus == "Missing"
        ));
        assert_eq!(audio.played_count(), before, "a refused play is not counted");
        assert_eq!(audio.real_voice_count(), 0, "no voice was registered");

        assert!(matches!(audio.play_cue("dull_master"), Ok(Some(_))));
        assert_eq!(audio.played_count(), before + 1);
    }
}

#[path = "audio_propagation.rs"]
mod propagation_impl;
pub use propagation_impl::{GroundHaptics, GroundRumble, HAPTIC_GAIN, HAPTIC_THRESHOLD};

/// The streaming underrun watch (ADR-872).
mod streams;

mod mixdown;
pub(crate) use mixdown::StemTap;
pub use music::send_music_beats;

/// A video player's PCM feed on a bus (ADR-1670).
mod media;
// The music calls on the facade (ADR-2517).
mod music;

mod convolution;
pub use convolution::{ConvolutionReport, ImpulseResponseInfo};

mod stretch;
pub use stretch::TimeStretchVoiceInfo;

mod ambience_files;
pub use ambience_files::AmbienceFileInfo;

// Low-pass voices for occluded sequence sections (ADR-3197).
mod lowpass_voice;

// One-shot and granular patch layers, the patch state for tools (`.audiopatch.ron` v2, ADR-7226).
mod patch_layers;
mod patch_space;
pub use patch_space::PatchHearing;

// The output rate follows the opened device (ADR-14509).
#[cfg(test)]
mod output_rate_tests;

// The engine mixes the offline fallback each tick; refusal streaks warn once.
#[cfg(test)]
mod unattended_mix_tests;

// The gameplay pause of the mixer (ADR-10105).
mod game_pause;
pub use game_pause::{DEFAULT_PAUSE_EXEMPT_BUSES, GAME_PAUSE_FADE, GamePauseSource};
pub use mixdown::{MAX_MIXDOWN_STEMS, MIXDOWN_SAMPLE_RATES, MixdownAmbience, MixdownBlock, MixdownSettings};
pub use patch_layers::{PatchInfo, PatchLayerInfo, PatchParamInfo};

// The DSP graph runtime's mixer view and the `Audio::dsp_*` methods (spec 130 § 6, ADR-10768).
mod dsp_handles;

#[cfg(test)]
mod partner_input_audio_tests {
    use super::*;

    #[test]
    fn review_x_audio_spec_cites_the_live_emitter_controls_adr() {
        let spec = include_str!("../../../docs/specs/16-audio.md");
        assert!(
            spec.contains("### Live emitter controls (ADR-10916, partner request R43)"),
            "the spec must cite the lane's actual ADR-10916, not the superseded number"
        );
    }

    #[test]
    fn review_x_non_looping_sound_finishes_even_with_an_authored_loop() {
        assert_non_looping_autoplay_finishes(false);
    }

    #[test]
    fn review_x_non_looping_cue_finishes_even_with_an_authored_loop() {
        assert_non_looping_autoplay_finishes(true);
    }

    #[test]
    fn non_looping_autoplay_stays_non_looping_after_revival() {
        for cue_play in [false, true] {
            assert_autoplay_finishes(cue_play, true, false);
        }
    }

    #[test]
    fn non_looping_autoplay_stays_non_looping_after_track_rebuild() {
        for cue_play in [false, true] {
            assert_autoplay_finishes(cue_play, false, true);
        }
    }

    fn assert_non_looping_autoplay_finishes(cue_play: bool) {
        assert_autoplay_finishes(cue_play, false, false);
    }

    fn assert_autoplay_finishes(cue_play: bool, revive: bool, rebuild: bool) {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        let clip = crate::SoundClip::new(vec![0.1; 4_800], 48_000).expect("clip");
        let asset = SoundAsset::from_clip(&clip).with_default_loop_region(crate::LoopRegion {
            start_secs: 0.02,
            end_secs: Some(0.07),
        });
        let mut sounds = crate::SoundAssets::default();
        sounds.add("engine", asset.clone());
        let mut cues = crate::CueAssets::default();
        cues.add(
            "engine",
            crate::SoundCue::new("engine", vec![crate::CueEntry { asset, weight: 1.0 }]),
        );
        let mut update = crate::EmitterUpdate {
            entity: Entity::from_raw_u32(31).expect("entity"),
            emitter: AudioEmitter {
                sound_name: if cue_play { String::new() } else { "engine".into() },
                cue_name: if cue_play { "engine".into() } else { String::new() },
                looping: false,
                ..AudioEmitter::default()
            },
            frame: crate::EmitterFrame::default(),
        };
        audio.sync_emitter_frames(
            std::slice::from_ref(&update),
            1.0 / 60.0,
            Some(&sounds),
            Some(&cues),
            None,
        );
        let id = audio.voices.iter().next().expect("autoplay voice").id;
        if rebuild {
            audio.render_offline(480).expect("begin playback");
            update.emitter.bus = Some("Sfx".into());
            audio.sync_emitter_frames(
                std::slice::from_ref(&update),
                1.0 / 60.0,
                Some(&sounds),
                Some(&cues),
                None,
            );
            assert_eq!(audio.voices.iter().next().expect("same voice").id, id);
        }
        if revive {
            audio.render_offline(480).expect("begin playback");
            audio.voices.get_mut(id).expect("voice").virtualise();
            audio.revive_voice(id);
        }
        audio
            .render_offline(48_000)
            .expect("render one second of a 0.1 second sound");
        assert!(
            audio
                .voices
                .get(id)
                .expect("voice")
                .instance
                .as_ref()
                .expect("handle")
                .is_stopped(),
            "looping:false must finish the selected asset, even with an authored region (cue={cue_play})"
        );
    }

    #[test]
    fn autoplay_uses_authored_loop_region_for_sound_and_cue() {
        for cue_play in [false, true] {
            for authored in [false, true] {
                let mut audio = Audio::new(&AudioSettings {
                    headless: true,
                    ..AudioSettings::default()
                });
                let clip = crate::SoundClip::new(vec![0.1; 48_000], 48_000).expect("clip");
                let region = crate::LoopRegion {
                    start_secs: 0.2,
                    end_secs: Some(0.7),
                };
                let mut asset = SoundAsset::from_clip(&clip);
                if authored {
                    asset = asset.with_default_loop_region(region);
                }
                let mut sounds = crate::SoundAssets::default();
                sounds.add("engine", asset.clone());
                let mut cues = crate::CueAssets::default();
                cues.add(
                    "engine",
                    crate::SoundCue::new("engine", vec![crate::CueEntry { asset, weight: 1.0 }]),
                );
                let emitter = AudioEmitter {
                    sound_name: if cue_play { String::new() } else { "engine".into() },
                    cue_name: if cue_play { "engine".into() } else { String::new() },
                    ..AudioEmitter::default()
                };
                let update = crate::EmitterUpdate {
                    entity: Entity::from_raw_u32(29).expect("entity"),
                    emitter,
                    frame: crate::EmitterFrame::default(),
                };
                audio.sync_emitter_frames(&[update], 1.0 / 60.0, Some(&sounds), Some(&cues), None);
                let voice = audio.voices.iter().next().expect("voice");
                assert_eq!(
                    voice.params.loop_region,
                    Some(if authored {
                        region
                    } else {
                        crate::LoopRegion {
                            start_secs: 0.0,
                            end_secs: None,
                        }
                    })
                );
            }
        }
    }

    #[test]
    fn positional_cue_uses_per_play_emitter_level_and_live_volume_keeps_attenuation() {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        let clip = crate::SoundClip::new(vec![0.1; 48_000], 48_000).expect("clip");
        let mut cue = crate::SoundCue::new(
            "hit",
            vec![crate::CueEntry {
                asset: SoundAsset::from_clip(&clip),
                weight: 1.0,
            }],
        );
        cue.volume_db = -3.0;
        audio.register_cue(cue);
        let emitter = AudioEmitter {
            volume_db: -9.0,
            ..AudioEmitter::default()
        };
        let id = audio
            .play_cue_at("hit", Vec3::new(10.0, 0.0, 0.0), &emitter)
            .expect("play")
            .expect("audible");
        let entry = audio.voices.get(id).expect("voice");
        assert_eq!(entry.base_volume_db, -12.0);
        let gain = entry.gain;
        assert!(gain < 1.0 && gain > 0.0);
        audio.set_voice_volume_db(id, -18.0, 0.0);
        let entry = audio.voices.get(id).expect("voice");
        assert_eq!(entry.base_volume_db, -18.0);
        assert!((entry.effective_volume_db() - (-18.0 + gain_to_db(gain))).abs() < 1e-5);
    }
}

#[cfg(test)]
mod interruption_review_tests {
    use super::*;
    use crate::stall::{AudioStallWatchdog, StallAction, StallTarget};
    use regia_app::{App, TimeUpdateStrategy};

    /// Seeds the watchdog's failed-recovery retry without an audio device or a sample callback.
    struct FailedOutput {
        suspended: bool,
    }

    impl StallTarget for FailedOutput {
        fn sample_clock(&self) -> Option<crate::SampleClock> {
            None
        }

        fn output_suspended(&self) -> bool {
            self.suspended
        }

        fn watched(&self) -> bool {
            true
        }

        fn suspend_output(&mut self) {
            self.suspended = true;
        }

        fn resume_output(&mut self) -> bool {
            false
        }
    }

    /// A watchdog retry can already be pending when a call begins. It must honor that new hold,
    /// just like lifecycle and output-gate retries, even when the window stays visible and active.
    #[test]
    fn review_watchdog_retry_respects_an_audio_interruption() {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
        app.insert_resource(AudioSettings {
            headless: true,
            ..Default::default()
        });
        app.add_plugins(crate::AudioPlugin);
        app.update();

        let mut watchdog = AudioStallWatchdog::new(1);
        watchdog.min_stall = Duration::ZERO;
        assert_eq!(
            watchdog.observe(&mut FailedOutput { suspended: false }, false, Duration::ZERO),
            StallAction::Recovered { reopened: false }
        );
        assert!(watchdog.retry_pending());
        assert_eq!(watchdog.failed_resumes(), 1);
        app.insert_resource(watchdog);
        {
            let mut audio = app.world_mut().resource_mut::<Audio>();
            audio.suspend_output();
            audio.backend.use_suspended_device_for_test();
            // Any erroneous retry fails before reaching cpal: this test never opens hardware.
            audio.fail_next_resumes(10);
        }
        app.world_mut()
            .resource_mut::<crate::AudioSession>()
            .push_interruption(crate::AudioInterruption::Began);

        // The failed recovery backs off to two frames. Neither frame may retry while interrupted.
        app.update();
        app.update();
        assert!(app.world().resource::<crate::AudioSession>().interrupted());
        assert_eq!(
            app.world().resource::<AudioStallWatchdog>().failed_resumes(),
            1,
            "the watchdog must not attempt an output resume during an interruption"
        );
    }
}

#[cfg(test)]
mod notify_cue_bus_tests {
    use super::*;
    use crate::cue::{CueEntry, SoundCue};

    #[test]
    fn positional_cue_bus_override_keeps_authored_routing_and_rolls_back_failures() {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..Default::default()
        });
        let clip = crate::SoundClip::new(vec![0.1; 4800], 48_000).expect("clip");
        let mut cue = SoundCue::new(
            "notify",
            vec![CueEntry {
                asset: SoundAsset::from_clip(&clip),
                weight: 1.0,
            }],
        );
        cue.bus = Some("missing_authored_bus".into());
        audio.register_cue(cue);
        let emitter = AudioEmitter::default();
        assert!(
            audio
                .play_cue_seeded_at_with_bus("notify", 7, Vec3::ZERO, &emitter, "missing_override")
                .is_err()
        );
        let id = audio
            .play_cue_seeded_at_with_bus("notify", 7, Vec3::ZERO, &emitter, "Master")
            .expect("override")
            .expect("voice");
        assert_eq!(audio.voices.get(id).expect("voice").bus.as_ref(), "Master");
        assert_eq!(audio.cues["notify"].bus.as_deref(), Some("missing_authored_bus"));
        assert!(
            audio
                .play_cue_seeded_at("notify", 7, Vec3::ZERO, &emitter)
                .is_err()
        );
        assert_eq!(audio.played_count(), 1);
    }
}

#[cfg(test)]
mod partner_state_tests {
    use super::*;

    #[test]
    fn immediate_bus_level_honors_snapshot_mute_and_does_not_change_on_invalid_input() {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        let mut snapshot = crate::AudioSnapshot::new("speech").with_bus_mute("World", true);
        snapshot.bus_volumes.insert("World".into(), -9.0);
        audio.register_snapshot(snapshot);
        audio.push_snapshot("speech", Duration::ZERO).expect("snapshot");
        audio.set_bus_volume("World", -12.0, Duration::ZERO).expect("bus");
        let blend = &audio.bus_mix["World"];
        assert_eq!(blend.current_db, -9.0);
        assert_eq!(blend.last_applied_db, -100.0);
        let revision = blend.volume_revision;
        assert!(audio.set_bus_volume("World", f32::NAN, Duration::ZERO).is_err());
        assert_eq!(audio.bus_mix["World"].volume_revision, revision);
        assert_eq!(audio.user_base_db["World"], -12.0);
    }

    #[test]
    fn immediate_bus_level_keeps_the_current_duck_offset() {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        let clip = SoundClip::new(vec![0.1; 4800], 48_000).expect("clip");
        audio
            .start_asset(&SoundAsset::from_clip(&clip), PlaybackParams::on_bus("Voice"))
            .expect("voice");
        audio.tick(0.2);
        let duck = audio.duck.offsets().get("Music").copied().expect("Music duck");
        assert!(duck < -1.0);
        audio.set_bus_volume("Music", -12.0, Duration::ZERO).expect("bus");
        assert_eq!(audio.bus_mix["Music"].last_applied_db, -12.0 + duck);
    }

    #[test]
    fn failed_music_recovery_clears_the_old_current_and_clock() {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        let clip = SoundClip::new(vec![0.1; 4800], 48_000).expect("clip");
        let track = crate::MusicAsset::from_stems(
            "bed",
            120.0,
            4,
            vec![crate::MusicStem {
                name: "a".into(),
                asset: SoundAsset::from_clip(&clip),
                base_db: 0.0,
                intensity: Vec::new(),
            }],
        );
        audio.play_music(&track, Duration::ZERO).expect("music");
        audio.music.output_lost();
        assert_eq!(audio.current_music(), Some("bed"));
        audio.music.restart_failed();
        assert_eq!(audio.current_music(), None);
        assert!(audio.music_state().clock_secs.is_none());
        assert!(audio.music.take_restart().is_none());
    }

    #[test]
    fn invalid_voice_priority_is_atomic_and_explicit_start_priority_is_retained() {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        let clip = SoundClip::new(vec![0.1; 4800], 48_000).expect("clip");
        let id = audio
            .start_asset(
                &SoundAsset::from_clip(&clip),
                PlaybackParams {
                    priority: Some(5.0),
                    ..PlaybackParams::default()
                },
            )
            .expect("start");
        assert_eq!(audio.voices.get(id).expect("voice").priority, 5.0);
        assert!(audio.set_voice_priority(id, f32::NAN).is_err());
        assert_eq!(audio.voices.get(id).expect("voice").priority, 5.0);
        audio.set_voice_priority(id, f32::MAX).expect("clamp");
        assert_eq!(audio.voices.get(id).expect("voice").priority, 1_000_000.0);
        audio.stop_voice(id, Duration::ZERO);
        assert!(audio.set_voice_priority(id, 2.0).is_err());
    }
}

#[cfg(test)]
#[path = "partner_priority_regression.rs"]
mod partner_priority_regression;

#[cfg(test)]
mod zero_duration_parameter_tests {
    use super::*;
    use kira::{Decibels, Parameter, StartTime, Tween, Value};

    #[test]
    fn immediate_fixed_zero_duration_has_no_previous_value_ramp() {
        let mut p = Parameter::new(Value::Fixed(Decibels(0.0)), Decibels(0.0));
        p.set(
            Value::Fixed(Decibels(-12.0)),
            Tween {
                duration: Duration::ZERO,
                ..Tween::default()
            },
        );
        assert_eq!(p.value(), Decibels(-12.0));
        assert_eq!(p.previous_value(), Decibels(-12.0));
        assert_eq!(p.interpolated_value(0.0), Decibels(-12.0));
    }

    #[test]
    fn delayed_and_nonzero_duration_controls_keep_their_initial_endpoints() {
        for tween in [
            Tween {
                duration: Duration::from_millis(30),
                ..Tween::default()
            },
            Tween {
                start_time: StartTime::Delayed(Duration::from_secs(1)),
                duration: Duration::ZERO,
                ..Tween::default()
            },
        ] {
            let mut p = Parameter::new(Value::Fixed(Decibels(0.0)), Decibels(0.0));
            p.set(Value::Fixed(Decibels(-12.0)), tween);
            assert_eq!(p.value(), Decibels(0.0));
            assert_eq!(p.previous_value(), Decibels(0.0));
        }
    }
}

#[cfg(test)]
mod immediate_budget_audibility_tests {
    use super::*;

    #[test]
    fn inaudible_high_priority_emitter_does_not_displace_an_audible_voice() {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            voice_limit: Some(1),
            ..AudioSettings::default()
        });
        let clip = SoundClip::new(vec![0.1; 48_000], 48_000).expect("PCM");
        let asset = SoundAsset::from_clip(&clip);
        let audible = audio
            .start_asset(&asset, PlaybackParams::default())
            .expect("audible");
        let params = PlaybackParams {
            priority: Some(5.0),
            volume_db: -100.0,
            ..PlaybackParams::default()
        };
        let instance = audio
            .play_on_bus("Master", &asset, &params)
            .expect("emitter handle");
        let silent = audio.register_voice(
            asset,
            params,
            VoiceKind::Emitter(Entity::PLACEHOLDER),
            None,
            0.0,
            instance,
            None,
        );
        assert!(
            audio.voice_state(audible).is_some(),
            "audible voice keeps its slot"
        );
        assert!(
            audio.voice_state(silent).is_none(),
            "inaudible paths yield even with high importance"
        );
        assert_eq!(audio.real_voice_count(), 1);
    }
}

#[cfg(test)]
mod emitter_play_request_tests {
    use super::*;

    #[test]
    fn play_requests_drain_and_drop_the_oldest() {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        let first = Entity::PLACEHOLDER;
        audio.note_emitter_play(first);
        assert_eq!(audio.take_emitter_play_requests(), vec![first]);
        assert!(audio.take_emitter_play_requests().is_empty());
        for _ in 0..Audio::EMITTER_PLAY_CAP + 3 {
            audio.note_emitter_play(first);
        }
        let kept = audio.take_emitter_play_requests();
        assert_eq!(kept.len(), Audio::EMITTER_PLAY_CAP);
        assert!(audio.emitter_peak_db(first).is_none());
    }
}
