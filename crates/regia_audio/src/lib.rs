// SPDX-License-Identifier: MPL-2.0
//! Audio: buses, snapshots, ducking, cues, spatialisation, virtualisation, streaming music with
//! crossfades and stems, parametric patches, announcers and voice capture
//! (`docs/specs/16-audio.md`).
//!
//! The [`Audio`] resource is the facade; [`AudioPlugin`] wires it into the frame loop. Two output
//! backends exist: the default device through kira (cpal), and an offline renderer used for
//! headless runs, CI and deterministic tests — the whole mixer graph can be rendered frame by
//! frame and asserted on.
//!
//! # How the pieces fit
//!
//! Sounds ([`SoundClip`], [`SoundAsset`]) are played either directly through [`Audio::play`] or
//! through randomised containers ([`SoundCue`]) and parametric generators ([`AudioPatch`]).
//! Everything routes into named [`Buses`] with per-bus effects and side-chain [`DuckEngine`]
//! ducking; [`AudioSnapshot`]/[`SnapshotStack`] fade whole bus states, [`MusicSystem`] streams
//! tracks with crossfades and stems, and [`AudioCapture`] captures/plays voice. Spatial placement
//! ([`AudioEmitter`]/[`AudioListener`], from each entity's `GlobalTransform`) applies distance
//! attenuation, panning, cones and Doppler ([`spatialize`]); emitters with a sound in
//! [`SoundAssets`] play on spawn and stop on despawn, physics occlusion muffles them
//! ([`AudioOcclusion`]), [`AudioReverbZone`]s make rooms reverberate, and headphone listeners
//! can opt into binaural rendering ([`hrtf`]). Sound travels through the level's [`AudioMedium`]
//! (Earth air, Mars CO₂, or none) and, for emitters with [`AudioPropagation::ground_coupling`],
//! through the ground to a listener whose [`ListenerCoupling`] touches it ([`propagate`]).
//! Gameplay reads the [`Audio`] resource; the drain system hands queued one-shots to the backend
//! each frame.
//!
//! See `book/user-guide/audio.md` (buses, cues, patches, spatial audio).
//!
//! # Example
//!
//! ```
//! # use regia_app::App;
//! # use regia_audio::{AudioPlugin, AudioSettings, SoundClip};
//! let mut app = App::new();
//! app.insert_resource(AudioSettings { headless: true, ..Default::default() });
//! app.add_plugins(AudioPlugin);
//! let clip = SoundClip::new(vec![0.25; 16], 48_000).expect("a valid clip");
//! # let _ = (app, clip);
//! ```

mod announcer;
mod audio;
mod audio_zone;
mod backend;
mod bus;
pub mod bus_meter;
mod clip;
mod convolution;
mod coupling;
mod cue;
mod cues;
mod device_slot;
mod ducking;
mod error;
// Sound over the cooked world geometry's portals, rock and section reverb (W-25, ADR-8416).
mod geom_sound;
mod ground;
pub mod hrtf;
mod id_hash;
mod instance;
mod limiter;
mod listener2d;
mod loopgen;
mod loudness;
mod medium;
mod music;
mod occlusion;
mod patch;
mod path;
mod platform;
mod plugin;
mod propagation;
mod propagation_sync;
mod render_stats;
mod reverb_zone;
mod settings;
mod snapshot;
mod sound;
mod sounds;
mod spatial;
mod timestretch;
mod voice;
pub mod voice_chat;
mod voices;
// The video player's PCM feed and audio clock (specs/50 § 3.3, ADR-1670).
pub mod media_feed;
// Loudness at import: the per-sound record, the policy and `loudness.ron` (ADR-1855).
mod loudness_table;
// Ambience that matches the picture: wind/weather bed, point spots, surface footsteps (ADR-2442).
mod ambience;
// Vehicle audio: engine layers, tires, wind, shifts and the voice budget (ADR-3271).
mod vehicle_audio;
// Boost, throttle lift, crackle and blow-off of a vehicle's sound.
mod vehicle_transients;
// A one-shot trigger on how fast an input rises, shared by vehicles and hover drives.
pub mod rate_trigger;
// Cue points stored in a WAV file (RIFF `cue ` and `labl`), ADR-4632.
pub mod wav_cues;
// The cooked sound: source bytes plus loudness record, one pak entry (ADR-2788).
pub mod cooked_sound;
// Whole-file decoding with a size and duration cap (ADR-4922).
mod decode;
// Granular synthesis for the granular patch layer (`.audiopatch.ron` v2, ADR-7226).
pub mod granular;
// Patch parameters bound to reflected fields (`.audiopatch.ron` v3, ADR-7226, ADR-10469).
mod patch_binding;
// The live program-loudness meter on the master output (audio-loudness § 6, ADR-7227).
pub mod program_loudness;
// Parallel voice selection/culling for many emitters near one listener (ADR-16274).
pub mod voice_selection;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod test_support;

pub use ambience::{
    AMBIENCE_VERSION, AmbienceCall, AmbienceDef, AmbienceError, AmbienceOneShot, AmbiencePlayer,
    MAX_AMBIENCE_DISTANCE_M, MAX_AMBIENCE_INTERVAL_SECS, MIN_AMBIENCE_INTERVAL_SECS,
    ambience_migration_sources, ambience_schema_fingerprint,
};
pub use ambience::{
    AmbienceBed, AmbienceInputs, AmbienceSpotState, AmbientCall, AmbientSpot, AmbientSpotKind, BedDrive,
    BedLayer, BedLayerState, FOOTSTEP_LOG_LEN, FootstepBank, FootstepEvent, FootstepPlay, FootstepSet,
    SpotHearing, SpotSchedule, TEST_TONE_PREFIX, ambience_bed_sync, ambience_file_sync, ambient_spot_sync,
    call_position, foliage_flutter, next_interval, pick_variant, spot_hearing, stop_bed_voices,
    test_tone_loopgens,
};
pub use ambience::{RUSTLE_SAMPLE_MIN_M, canopy_wind_at};
pub use announcer::{AnnounceOutcome, AnnouncePriority, Announcer, AnnouncerBank, QueuedLine};
pub use audio::BusStatus;
pub use audio::{AmbienceFileInfo, ConvolutionReport, ImpulseResponseInfo, TimeStretchVoiceInfo};
pub use audio::{
    Audio, EmitterStatus, EmitterUpdate, GroundHaptics, GroundRumble, HAPTIC_GAIN, HAPTIC_THRESHOLD,
    send_music_beats,
};
pub use audio::{MAX_MIXDOWN_STEMS, MIXDOWN_SAMPLE_RATES, MixdownAmbience, MixdownBlock, MixdownSettings};
pub use audio::{PatchInfo, PatchLayerInfo, PatchParamInfo};
// The gameplay pause of the mixer (ADR-10105).
pub use audio::{DEFAULT_PAUSE_EXEMPT_BUSES, GAME_PAUSE_FADE, GamePauseSource};
// The voice list and lifecycle event log for tools (`Audio::voice_list`, `Audio::drain_voice_events`).
pub use audio::{
    VOICE_EVENT_LOG_CAP, VoiceEventBatch, VoiceInfo, VoiceLifecycleEvent, VoiceLifecycleKind, voice_kind_name,
};
// The per-cue start limit (`Audio::set_cue_starts_per_tick`).
pub use audio::DEFAULT_CUE_STARTS_PER_TICK;
pub use audio_zone::{
    ArmedZone, AudioRockField, AudioZonePortals, FieldRoute, FnRockField, PlacedZone, PortalRoute, RockField,
    RockTuning, ZoneField, ZoneHearing, ZonePortal, rock_thickness, scaled_range,
};
pub use backend::{
    MixLoad, OfflineBackend, OfflineSettings, PlayedOneShot, SampleClock, live_output_streams,
};
pub use bus::SendTap;
pub use bus::{
    AUDIO_BUSES_FORMAT_VERSION, BUS_EFFECT_KINDS, audio_buses_migration_sources,
    bus_layout_schema_fingerprint, migrate_audio_buses_ron,
};
pub use bus::{
    BusDef, BusEffect, BusFilterHandle, BusLayout, BusSend, Buses, NoHost, REVERB_BUS, SILENT_SEND_DB,
    SendBusDef, TrackHost,
};
pub use bus::{MAX_BUS_DB, MUTE_DB, ZONE_IR_BUS};
pub use clip::{SoundClip, SoundClipError};
pub use convolution::{
    CONVOLUTION_PARTITION, ConvolutionEffectBuilder, ConvolutionError, ConvolutionHandle, ConvolutionKernel,
    ConvolutionSlot, ConvolutionStats, ConvolutionTier, Convolver, DEFAULT_IR_CROSSFADE_SECS,
    ImpulseResponse, MAX_IR_CROSSFADE_SECS, MAX_PREDELAY_SECS, direct_convolution, resample_sinc,
};
pub use coupling::{
    AudioInteriorVolume, AudioPropagation, COUPLING_FADE_SECS, CouplingFilter, EmitterCategory,
    INTERIOR_RADIATION, InteriorFrame, ListenerContact, ListenerCoupling, PathClass, WALL_TRANSMISSION,
};
pub use cue::{
    CUE_VERSION, CueCaptionDef, CueCaptionKind, CueCaptionPlay, CueEntry, CuePlayMode, CueSelector,
    CueSoundDef, SoundCue, SoundCueDef, StealPolicy, cue_event_seed, cue_migration_sources,
    cue_schema_fingerprint,
};
pub use cues::CueAssets;
pub use decode::{MAX_DECODED_SOUND_BYTES, MAX_DECODED_SOUND_SECS, MAX_SOUND_SAMPLE_RATE, SoundDecodeLimits};
pub use decode::{SoundHeader, probe_sound_header};
pub use device_slot::OutputDeviceOpens;
pub use ducking::{DuckEngine, DuckRule, default_duck_rules};
pub use error::AudioError;
pub use geom_sound::GeomSoundField;
pub use ground::{
    CODA_REFERENCE_HZ, GroundArrival, GroundMaterial, HAPTIC_HZ, MAX_CODA_SECS, MIN_CODA_SECS, Spreading,
    ground_arrival, interface_transmission,
};
pub use instance::DECLICK_FADE;
pub use instance::SoundInstance;
pub use limiter::{MasterLimiter, OutputMeter};
pub use loopgen::{
    FilterMode, LOOPGEN_SUFFIX, LOOPGEN_VERSION, LoopGenCache, LoopGenDef, LoopGenError, LoopGenInfo,
    LoopMixInput, LoopNode, LoopNodeDef, LoopStats, MAX_LENGTH_SECS, MAX_NODES, NoiseColor, OnePoleMode,
    OscShape, RenderedLoop, is_loopgen_path, loopgen_migration_sources, loopgen_schema_fingerprint,
};
pub use loudness::{
    ABSOLUTE_GATE_LUFS, GATING_BLOCK_SECS, GATING_HOP_SECS, LOUDNESS_OFFSET_DB, Loudness, LoudnessError,
    LoudnessMeter, MAX_NORMALIZE_GAIN_DB, MOMENTARY_SECS, REFERENCE_LUFS, RELATIVE_GATE_LU, SHORT_TERM_SECS,
    measure_loudness, normalize_gain, true_peak_oversampling,
};
pub use loudness::{FIVE_ONE_WEIGHTS, channel_weights};
pub use loudness_table::measure_sound_bytes_with_limits;
pub use loudness_table::{
    DEFAULT_TRUE_PEAK_CEILING_DB, DUAL_MONO_OFFSET_LU, LOUDNESS_TABLE_FILE, LOUDNESS_TABLE_VERSION,
    LoudnessPolicy, LoudnessTable, LoudnessTableError, SoundDeliveryMeasure, SoundLoudness,
    loudness_table_migration_sources, loudness_table_schema_fingerprint, measure_delivery,
    measure_delivery_interleaved, measure_sound, measure_sound_bytes,
};
pub use medium::{
    AudioMedium, EARTH_ABSORPTION_DB_PER_M_KHZ2, MARS_ABSORPTION_DB_PER_M_KHZ2, MARS_LEVEL_OFFSET_DB,
    MARS_SPEED_OF_SOUND, MAX_CUTOFF_HZ, MIN_CUTOFF_HZ, MediumKind, absorption_cutoff_hz, doppler_ratio_in,
    doppler_ratio_moving_in,
};
pub use music::{
    BarGate, BeatGrid, MUSIC_ANY_TRACK, MUSIC_SCHEDULE_LEAD_SECS, MUSIC_VERSION, MusicAsset, MusicBeat,
    MusicDef, MusicPending, MusicSchedule, MusicSegment, MusicSegmentDef, MusicState, MusicStem,
    MusicStinger, MusicStingerDef, MusicSync, MusicSystem, MusicTransitionDef, MusicTransitionRequest,
    MusicTransitionRule, StemDef, music_migration_sources, music_schema_fingerprint,
};
pub use occlusion::{AudioOcclusion, OcclusionRay, OcclusionTuning};
pub use patch::{
    AudioPatch, AudioPatchDef, MAX_FIRES_PER_TICK, PATCH_VERSION, PatchBindingDef, PatchBindingSource,
    PatchCurveDef, PatchGranularDef, PatchKeyDef, PatchLayerDef, PatchLayerKind, PatchOneShotDef,
    PatchParamDef, PatchTriggerDef, SmoothedParam, builtin_migrations, granular_controls,
    patch_migration_sources, patch_schema_fingerprint,
};
pub use patch_binding::{AudioPatchSource, PatchBindingState, patch_binding_sync, reflected_f32};
pub use plugin::{
    AudioFocusPolicy, AudioFocusState, AudioPlugin, AudioSyncState, AudioThrottle, audio_lifecycle,
    audio_sync, drain_one_shots, placed_zones,
};
// The audio session: category and interruptions (spec 140 § 6.4, ADR-10925).
pub use listener2d::{AudioListener2d, Listener2dRange, camera2d_emitter, camera2d_listener};
pub use platform::ios_session::{
    AudioInterruption, AudioSession, AudioSessionCategory, MANIFEST_IOS_AUDIO_SESSION, SessionAction,
    audio_session_update, queue_os_interruption,
};
pub use plugin::{AudioResumeRetry, RESUME_RETRY_ATTEMPTS, RESUME_RETRY_FRAMES, audio_resume_retry};
pub use program_loudness::ProgramLoudness;
pub use propagation::{
    AUDIBLE_GAIN, GROUND_PAN_SCALE, PathFrame, Propagation, PropagationContext, propagate,
    step_coupling_weight,
};
pub use propagation_sync::{audio_propagation_sync, ground_haptics};
pub use render_stats::{CLIP_LEVEL, RenderStats};
pub use reverb_zone::{
    AudioReverbZone, PresetParams, ReverbMix, ReverbPreset, ReverbZoneShape, reverb_mix, zone_ir,
};
pub use settings::{AudioSettings, AudioUserSettings, SETTINGS_BUSES, default_voice_limit};
pub use snapshot::{AudioSnapshot, SnapshotSend, SnapshotStack};
pub use sound::{LoopRegion, PlaybackParams, SoundAsset, SoundSource, StreamStats, rejected_value_count};
pub use sounds::{SoundAssets, reload_sound_files};
pub use spatial::{
    AudioActiveCamera, AudioCameraPose, AudioEmitter, AudioListener, AudioListenerFollow, EmitterFrame,
    ListenerFrame, MotionTracker, RolloffCurve, SPEED_OF_SOUND, SpatialFrame, absorption_cutoff, cone_gain,
    db_to_gain, direction_pan, distance_gain, distance_gain_faded, doppler_ratio, doppler_ratio_moving,
    gain_to_db, nearest_listener, spatialize,
};
pub use timestretch::{
    MAX_STRETCH_ASSET_FRAMES, MAX_STRETCH_RATE, MIN_STRETCH_RATE, TimeStretchError, TimeStretchHandle,
    TimeStretchSoundData, WSOLA_HOP, WSOLA_TOLERANCE, WSOLA_WINDOW, check_rate, stretch_asset, time_stretch,
};
pub use vehicle_audio::{
    BumpSoundDef, EmitterPlacementDef, EngineLayerDef, EngineSoundDef, LIMITER_SMOOTHING_SECS,
    MAX_AUDIO_WHEELS, MAX_ENGINE_LAYERS, ONE_SHOT_CAPACITY, PLACEHOLDER_PREFIX, REDUCED_SWITCH_RATIO,
    RevLimiterDef, RollingSoundDef, ShiftSoundDef, SmoothingDef, SquealSoundDef, TireSoundDef,
    VEHICLE_AUDIO_SUFFIX, VEHICLE_AUDIO_VERSION, VOICE_START_AMPLITUDE, VOICE_STOP_AMPLITUDE,
    VOICE_STOP_FADE, VehicleAudioDef, VehicleAudioError, VehicleAudioInputs, VehicleAudioModel,
    VehicleAudioParams, VehicleEmitterEntities, VehicleEmitterSlot, VehicleOneShot, VehicleOneShotKind,
    VehicleSoundBank, VehicleVoiceMode, VehicleVoiceOut, VehicleVoiceRole, VehicleVoiceSet, WheelAudioInput,
    WhineSoundDef, WindSoundDef, engine_crossfade, load_target, one_pole_coefficient, placeholder_sound,
    squeal_amount, vehicle_audio_migration_sources, vehicle_audio_schema_fingerprint,
};
pub use vehicle_transients::{
    BlowOffSoundDef, BoostDef, CrackleSoundDef, MAX_CRACKLE_SOUNDS, MAX_RATE_TRIGGERS, RateTriggerDef,
    ThrottleLiftDef, TurboSoundDef, VEHICLE_RATE_INPUTS,
};
pub use voice::{
    AudioCapture, VadSettings, VoiceActivity, VoiceCaptureSettings, VoiceChunk, VoiceStreamAnchor,
    VoiceStreamData, VoiceStreamHandle, VoiceStreamSnapshot, VoiceStreamStats, stream_placement,
};
pub use voices::VoiceStats;
pub use voices::{SoundInstanceId, VoiceEntry, VoiceFrameCounts, VoiceKind, VoiceManager, voice_priority};

// Pure patch evaluation for hosts that inspect the same laws as playback (ADR-8052).
pub use patch::{LayerOutputs, layer_outputs};
pub use spatial::polyline;

/// Common imports for code that plays audio.
pub mod prelude {
    pub use crate::{
        AnnounceOutcome, AnnouncePriority, AnnouncerBank, Audio, AudioCapture, AudioEmitter,
        AudioFocusPolicy, AudioInteriorVolume, AudioListener, AudioListenerFollow, AudioMedium,
        AudioOcclusion, AudioPatch, AudioPatchDef, AudioPlugin, AudioPropagation, AudioReverbZone,
        AudioSettings, AudioSnapshot, CueEntry, DuckRule, EmitterCategory, EmitterFrame, ListenerContact,
        ListenerCoupling, ListenerFrame, LoopRegion, MusicAsset, MusicBeat, MusicDef, MusicStem, MusicSync,
        PatchCurveDef, PatchKeyDef, PatchLayerDef, PatchParamDef, PlaybackParams, ReverbZoneShape,
        RolloffCurve, SoundAsset, SoundAssets, SoundClip, SoundCue, SoundCueDef, SoundInstanceId,
        SpatialFrame, VadSettings, VoiceCaptureSettings, drain_one_shots, spatialize,
    };
    pub use regia_core::math::Vec3;
}

// Contact sounds: impacts, scrapes, rolls and breaks from physics material pairs (ADR-3270).
pub mod impacts;
pub use impacts::{
    ContactLoop, IMPACT_BANK_FORMAT_VERSION, ImpactAssetRole, ImpactBank, ImpactBankDef, ImpactBankError,
    ImpactBudget, ImpactContact, ImpactCurves, ImpactPair, ImpactPlay, ImpactSet, ImpactSetName,
    ImpactSetRef, ImpactSource, LoopLevel, ResolvedImpactLoop, SetKey,
};

// Output stall watchdog: a device output whose sample clock stopped is reopened (ADR-8830).
pub mod stall;
pub use stall::{AudioStallWatchdog, StallAction, StallTarget, audio_stall_watchdog};

// The DSP graph document `config/audio_graph.ron` (`dsp-graph` v1, spec 130 § 4, ADR-10313): format only.
pub mod dsp_graph;

// The DSP graph modulation runtime: `DspGraphPlugin`, `DspSync`, `Audio::dsp_*` (spec 130 § 3, § 6, ADR-10768).
pub mod dsp;
pub use dsp::{DspGraphPlugin, DspLoad, DspSetError, DspState};

// Lock-free main-track final-mix echo reference tap (spec 59 § 2.7, ADR-11571).
mod echo_tap;
pub use echo_tap::{ECHO_TAP_CAPACITY, EchoTapBatch};

// Spatial acoustics from the world: extended sources, spectral occlusion with diffraction,
// geometry-derived rooms and early reflections, per-tier budgets (ADR-11235).
pub mod acoustics;
pub use acoustics::{AcousticsPlugin, AcousticsTier, AudioAcoustics, AudioExtendedSource};

// Audio stream-thread lifecycle counts, a test diagnostic for the reopen handle tests (ADR-12504).
#[doc(hidden)]
pub use platform::{StreamThreadCounts, stream_thread_counts};

// Offline checks and finite seeded SFX (ADR-12145).
pub mod offline_tools;

/// Activation/lifecycle controls for the non-atomic browser output (ADR-11302).
#[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
#[path = "platform/web.rs"]
pub mod web;

// Browser audio activation: the unlock state machine and the one-shot hold (spec 141 § 6, ADR-11330).
mod web_unlock;
pub use web_unlock::{
    ActivationKind, ActivationRefusal, AudioUnlock, AudioUnlockStatus, OneShotHold, OneShotHoldBounds,
    UnlockAction, UnlockPhase,
};

// Sim-driven surf: shore and bore events in, synthesized wind and grains out (ADR-16501).
pub mod surf;

// The underwater mix switched on the under-water camera flag (ADR-14838).
mod underwater;
pub use underwater::{UNDERWATER_SNAPSHOT, UnderwaterAudio, apply_underwater};

pub mod hover_drive;
mod patch_rate;
pub use audio::PatchHearing;

pub use patch_binding::attached_patch_binding_sync;
pub use spatial::AudioCameraView;

// Simulation-driven sound emitters and event sound hooks (ADR-15931).
pub mod sim_sounds;
pub use sim_sounds::{
    AirWakeSoundConfig, CoolingStepOutput, CoolingTickEval, CoolingTickEvent, CoolingTickModel,
    CoolingTickSpec, FireCrackleEvent, FireSoundEval, FireSoundModel, FireSoundSpec, FireStepInput,
    FireStepOutput, LimbCreakConfig, PoissonTicker, SIM_EVENT_BANK_VERSION, SIM_EVENT_LOG_LEN,
    ShockSoundConfig, ShockSoundKind, SimCueParams, SimCuePlayRequest, SimEventAudioBank, SimEventKind,
    SimEventRecord, SimPlayOutcome, SimSoundError, StartleSoundConfig, cool_temperature, play_sim_cue,
    start_sim_loop,
};

// Multirotor motor, blade-pass, jet-boost, and air-wake sound synthesis (spec 16 § 3h, ADR-15930).
pub mod rotor_audio;
pub use rotor_audio::{
    AirWakeConfig, AirWakeSynthParams, DEFAULT_ROTOR_SAMPLE_RATE, JetBoostConfig, JetBoostSynthParams,
    MAX_BPF_HARMONICS, MAX_MOTOR_HARMONICS, MAX_ROTORS, MotorWhineConfig, PerRotorSynthParams, RotorAudio,
    RotorAudioBudget, RotorAudioConfig, RotorAudioError, RotorAudioInputs, RotorAudioModel, RotorAudioPlugin,
    RotorAudioRuntime, RotorAudioState, RotorBladeConfig, RotorDriveInput, RotorSmoothingConfig,
    RotorSynthCore, RotorSynthData, RotorSynthHandle, RotorSynthParams, RotorSynthShared, RotorVoiceCpuStats,
    default_rotor_emitter, rotor_audio_apply, rotor_audio_step,
};

// Supersonic Doppler, retarded-time propagation, N-wave double sonic booms and ISO 9613-1 air
// absorption over kilometers (spec 16 § 3h, ADR-15929).
pub mod supersonic;
pub use supersonic::{
    AnalyticArrivalInput, AtmosphereConditions, AudioSupersonic, MachConeState, RetardedArrival,
    SonicBoomEvent, SupersonicQuery, SupersonicUpdate, audio_supersonic_sync, send_sonic_booms,
};
// Lock-free main-track stereo final-mix tap for live video capture (ADR-15934).
mod capture_tap;
pub use capture_tap::{CaptureAudioBatch, LIVE_CAPTURE_AUDIO_CAPACITY_FRAMES};

// Real-time hand-off: the audio callback try-locks, fades on a miss, and never frees a swapped graph.
mod rt_handoff;
pub use rt_handoff::{
    CallbackScope, GraphSwap, LastBlock, RtStats, SpscRing, TrySlot, enter_callback, fade_frames,
    leave_callback, note_alloc, note_fade, note_miss, paint_mono_fade, rt_stats,
};

// Pitch-preserving J/K/L shuttle playback and reverse scrub using WSOLA (ADR-16853).
pub mod shuttle;
pub use shuttle::{
    DEFAULT_SCRUB_FADE_SECS, DEFAULT_SCRUB_WINDOW_SECS, MAX_SCRUB_WINDOW_SECS, MAX_SHUTTLE_SPEED,
    MIN_SHUTTLE_SPEED, SHUTTLE_SPEED_STEPS, ShuttleError, ShuttleHandle, ShuttleSoundData, ShuttleState,
    ShuttleVoiceInfo, check_shuttle_speed, next_shuttle_speed, scrub_window, shuttle_render,
};

// IEEE-754 32-bit float WAV I/O and unclamped take recording (ADR-16853).
pub mod wav_float;
pub use wav_float::{
    FloatTakeRecorder, FloatWav, MAX_FLOAT_WAV_CHANNELS, WAV_FORMAT_IEEE_FLOAT, decode_wav_f32,
    encode_wav_f32, load_wav_f32, save_wav_f32_atomic,
};
