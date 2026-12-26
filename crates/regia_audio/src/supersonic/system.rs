// SPDX-License-Identifier: MPL-2.0
//! ECS integration and [`Audio`] runtime for supersonic Doppler, retarded-time propagation,
//! and sonic booms (`docs/specs/16-audio.md` § 3h, ADR-15929).

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use regia_core::math::{Vec3, lerp};
use regia_ecs::prelude::*;
use regia_scene::{GlobalTransform, Transform};
use serde::{Deserialize, Serialize};

use crate::audio::Audio;
use crate::medium::{AudioMedium, MAX_CUTOFF_HZ};
use crate::sound::{LoopRegion, SoundAsset};
use crate::sounds::SoundAssets;
use crate::spatial::{
    AudioActiveCamera, AudioEmitter, AudioListener, AudioListenerFollow, EmitterFrame, ListenerFrame,
    cone_gain, db_to_gain, direction_pan, distance_gain_faded,
};
use crate::supersonic::atmosphere::{
    AtmosphereConditions, air_absorption_db, iso9613_filter_cutoffs, iso9613_frequency_for_loss_db,
    medium_absorption_scale,
};
use crate::supersonic::boom::{
    BOOM_REFERENCE_PA, MIN_SHOCK_GAP_SECS, SonicBoomData, SonicBoomEvent, SonicBoomSpec,
    whitham_overpressure_pa,
};
use crate::supersonic::retarded::{
    CausticCrossing, MAX_RETARDED_ARRIVALS, MAX_SUPERSONIC_DOPPLER_RATE, MachConeState, RetardedRoot,
    TrajectoryHistory, TrajectorySample, analytic_mach_cone, find_history_caustics, solve_retarded_roots,
    sphere_arrival_time,
};
use crate::supersonic::sound::{RetardedBranchTarget, RetardedHandle, RetardedSnapshot, RetardedSoundData};

/// Maximum speed (m/s) accepted by the supersonic transform-delta velocity tracker before
/// treating a position jump as a teleport (~Mach 58, covering atmospheric re-entry).
pub const MAX_SUPERSONIC_TRACKED_SPEED: f32 = 20_000.0;

/// Maximum number of recent [`SonicBoomEvent`]s kept on [`Audio`] for agent inspection.
const RECENT_BOOMS_CAP: usize = 32;

/// Enables causal retarded-time acoustic propagation, supersonic Doppler (silence ahead of the
/// Mach cone, late and time-reversed playback inside the cone), kilometer-scale ISO 9613-1 air
/// absorption, and N-wave double sonic booms on an entity (ADR-15929).
///
/// May be placed alongside an [`AudioEmitter`] (to propagate its sound with retarded time and
/// dual forward/reversed branches) or alone on a moving supersonic body (to emit double sonic
/// booms without a continuous engine sound).
#[derive(Component, Reflect, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[reflect(Component, Default)]
pub struct AudioSupersonic {
    /// Whether retarded-time propagation and Mach-cone acoustics are active for this entity.
    pub enabled: bool,
    /// Characteristic body length in meters, setting the spacing between the nose and tail
    /// shocks (`shock_gap_secs = body_length_m / speed_mps`). Default `15.0` m.
    pub body_length_m: f32,
    /// Linear amplitude multiplier for synthesized N-wave sonic booms (default `1.0`; `0.0`
    /// silences the synthesized boom while preserving retarded-time playback and events).
    pub boom_gain: f32,
    /// Maximum propagation distance at which a sonic boom plays audio, meters (default `25_000.0`).
    pub boom_max_distance_m: f32,
    /// Optional explicit world-space velocity in m/s. When `Some`, bypasses transform-delta
    /// estimation so high-Mach bodies and deterministic test harnesses supply exact velocity.
    pub velocity_override: Option<Vec3>,
    /// Maximum trajectory history retained for retarded-time lookups, seconds (default `60.0`).
    pub max_history_secs: f32,
    /// Optional atmospheric conditions override for ISO 9613-1 air absorption; `None` uses
    /// standard 20 °C, 50 % RH, 101.325 kPa (scaled for non-Earth [`AudioMedium`]).
    pub atmosphere: Option<AtmosphereConditions>,
}

impl Default for AudioSupersonic {
    fn default() -> Self {
        Self {
            enabled: true,
            body_length_m: 15.0,
            boom_gain: 1.0,
            boom_max_distance_m: 25_000.0,
            velocity_override: None,
            max_history_secs: 60.0,
            atmosphere: None,
        }
    }
}

/// One supersonic/retarded-time entity's input for a single sync step (direct [`Audio`] API).
#[derive(Clone, Debug)]
pub struct SupersonicUpdate {
    /// The entity carrying [`AudioSupersonic`].
    pub entity: Entity,
    /// Supersonic configuration.
    pub config: AudioSupersonic,
    /// Optional continuous [`AudioEmitter`] attached to this entity.
    pub emitter: Option<AudioEmitter>,
    /// World-space position, velocity (m/s) and facing direction.
    pub frame: EmitterFrame,
}

/// Borrowed ECS update avoiding per-frame string clones.
pub(crate) struct SupersonicUpdateRef<'a> {
    pub entity: Entity,
    pub config: &'a AudioSupersonic,
    pub emitter: Option<&'a AudioEmitter>,
    pub frame: EmitterFrame,
}

/// One active causal retarded-time arrival at the listener, reported by queries and the agent
/// protocol.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RetardedArrival {
    /// Emission time `tau` at which this wavefront left the source, seconds.
    pub emission_time_secs: f64,
    /// Propagation delay `t - tau`, seconds.
    pub delay_secs: f64,
    /// Source world position at emission time `tau`.
    pub emission_position: Vec3,
    /// Propagation distance `||x_l(t) - x_s(tau)||`, meters.
    pub distance_m: f32,
    /// Signed physical Doppler rate `d(tau)/dt` (`> 0` forward, `< 0` time-reversed).
    pub doppler_ratio: f32,
    /// Bounded signed playback rate sent to the audio resampler.
    pub playback_rate: f32,
    /// True when this arrival plays backwards in time (approaching supersonic branch).
    pub time_reversed: bool,
    /// Linear spatial gain `0..=1` at the retarded distance.
    pub gain: f32,
    /// Stereo pan `-1..=1` toward `emission_position`.
    pub pan: f32,
    /// ISO 9613-1 `-3 dB` air-absorption low-pass cutoff at `distance_m`, Hz.
    pub air_cutoff_hz: f32,
    /// ISO 9613-1 atmospheric absorption at 1 kHz over `distance_m`, dB.
    pub absorption_1khz_db: f32,
    /// ISO 9613-1 atmospheric absorption at 4 kHz over `distance_m`, dB.
    pub absorption_4khz_db: f32,
}

/// Snapshot of a source's Mach-cone state, arrival timing and active retarded-time branches.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SupersonicQuery {
    /// Entity id for tracked sources; `None` for analytic queries without an entity.
    pub entity: Option<Entity>,
    /// Audio simulation clock time when the snapshot was computed, seconds.
    pub now_secs: f64,
    /// Listener state relative to the source's Mach cone.
    pub cone_state: MachConeState,
    /// Current source speed, m/s.
    pub speed_mps: f32,
    /// Current Mach number `speed_mps / speed_of_sound`.
    pub mach_number: f32,
    /// Mach cone half-angle `asin(1 / M)` in degrees (`None` when subsonic).
    pub mach_angle_deg: Option<f32>,
    /// True when at least one causal acoustic arrival reaches the listener right now.
    pub heard_now: bool,
    /// Earliest active or upcoming acoustic arrival time on the audio clock, seconds.
    pub arrival_time_secs: Option<f64>,
    /// Remaining wait until `arrival_time_secs` (`0.0` once heard), seconds.
    pub time_until_arrival_secs: Option<f64>,
    /// Arrival time of the nearest upcoming or most recent sonic boom, seconds.
    pub boom_arrival_time_secs: Option<f64>,
    /// Double-boom separation (`body_length_m / speed_mps`), seconds.
    pub shock_gap_secs: Option<f32>,
    /// Active causal retarded-time arrivals reaching the listener right now.
    pub arrivals: Vec<RetardedArrival>,
    /// Most recent sonic boom event fired by this source, if any.
    pub last_boom: Option<SonicBoomEvent>,
}

/// Parameters for an analytic (stateless) arrival-time and Mach-cone query.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnalyticArrivalInput {
    /// Source position at `now_secs`, world space.
    pub position: Vec3,
    /// Source velocity, m/s.
    pub velocity: Vec3,
    /// Characteristic body length, meters (for shock gap `length / speed`).
    pub body_length_m: f32,
    /// Optional emission time `tau_0 <= now_secs` for a finite/impulsive source (e.g. a far flash).
    pub emission_time_secs: Option<f64>,
    /// Optional atmospheric conditions override.
    pub atmosphere: Option<AtmosphereConditions>,
}

#[derive(Clone, Copy, Debug, Default)]
struct SlotMeta {
    active: bool,
    generation: u32,
    time_reversed: bool,
    last_emission_secs: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum VoiceKey {
    Handle(u32, u32, bool, String),
    Name(String, bool, String),
}

struct TrackedSource {
    history: TrajectoryHistory,
    /// Emission times of caustics that have already fired a boom (prevents duplicate triggers).
    triggered_caustics: Vec<f64>,
    slots: [SlotMeta; MAX_RETARDED_ARRIVALS],
    next_generation: u32,
    handle: Option<RetardedHandle>,
    voice_key: Option<VoiceKey>,
    asset_volume_offset_db: f32,
    asset_pitch: f32,
    last_query: SupersonicQuery,
    last_boom: Option<SonicBoomEvent>,
}

impl TrackedSource {
    fn new(now_secs: f64, max_history_secs: f32) -> Self {
        Self {
            history: TrajectoryHistory::with_limits(f64::from(max_history_secs), 4096),
            triggered_caustics: Vec::new(),
            slots: [SlotMeta::default(); MAX_RETARDED_ARRIVALS],
            next_generation: 1,
            handle: None,
            voice_key: None,
            asset_volume_offset_db: 0.0,
            asset_pitch: 1.0,
            last_query: SupersonicQuery {
                entity: None,
                now_secs,
                cone_state: MachConeState::Subsonic,
                speed_mps: 0.0,
                mach_number: 0.0,
                mach_angle_deg: None,
                heard_now: false,
                arrival_time_secs: None,
                time_until_arrival_secs: None,
                boom_arrival_time_secs: None,
                shock_gap_secs: None,
                arrivals: Vec::new(),
                last_boom: None,
            },
            last_boom: None,
        }
    }

    fn stop_voice(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.stop();
        }
        self.voice_key = None;
        self.slots = [SlotMeta::default(); MAX_RETARDED_ARRIVALS];
    }
}

/// Supersonic and retarded-time runtime state owned by [`Audio`].
#[derive(Default)]
pub(crate) struct SupersonicState {
    sources: HashMap<Entity, TrackedSource>,
    active_entities: HashSet<Entity>,
    pending_booms: Vec<SonicBoomEvent>,
    recent_booms: VecDeque<SonicBoomEvent>,
    /// Reusable scratch buffers to keep steady-state sync allocation-free.
    roots_scratch: Vec<RetardedRoot>,
    caustics_scratch: Vec<CausticCrossing>,
    live_scratch: HashSet<Entity>,
}

impl SupersonicState {
    pub(crate) fn is_active(&self, entity: Entity) -> bool {
        self.active_entities.contains(&entity)
    }

    pub(crate) fn has_sources(&self) -> bool {
        !self.sources.is_empty()
    }

    pub(crate) fn shift_origin(&mut self, shift: Vec3) {
        for source in self.sources.values_mut() {
            source.history.shift_origin(shift);
        }
    }

    pub(crate) fn clear_entities(&mut self) {
        for source in self.sources.values_mut() {
            source.stop_voice();
        }
        self.sources.clear();
        self.active_entities.clear();
        self.pending_booms.clear();
        self.recent_booms.clear();
    }

    pub(crate) fn reset_voices_after_rebuild(&mut self) {
        for source in self.sources.values_mut() {
            source.stop_voice();
        }
    }
}

fn resolve_sound_and_key(
    emitter: &AudioEmitter,
    sounds: Option<&SoundAssets>,
    bus: &str,
) -> Option<(VoiceKey, SoundAsset)> {
    let sounds = sounds?;
    match &emitter.sound {
        Some(handle) if handle.index != u32::MAX => sounds.get(handle).cloned().map(|asset| {
            (
                VoiceKey::Handle(handle.index, handle.generation, emitter.looping, bus.into()),
                asset,
            )
        }),
        _ if !emitter.sound_name.is_empty() => sounds.by_name(&emitter.sound_name).cloned().map(|asset| {
            (
                VoiceKey::Name(emitter.sound_name.clone(), emitter.looping, bus.into()),
                asset,
            )
        }),
        _ => None,
    }
}

fn arrival_from_root(
    root: &RetardedRoot,
    listener: &ListenerFrame,
    emitter: Option<&AudioEmitter>,
    medium: &AudioMedium,
    conditions: &AtmosphereConditions,
    medium_scale: f32,
    volume_offset_db: f32,
) -> RetardedArrival {
    let to_emitter = root.emission_position - listener.position;
    let dist = root.distance_m;
    let (gain, pan, cutoff_hz) = if let Some(em) = emitter {
        let dist_gain =
            distance_gain_faded(&em.rolloff, em.min_distance, em.max_distance, dist, em.fade_start);
        let cone = cone_gain(
            root.emission_forward,
            -to_emitter,
            em.cone_inner_degrees,
            em.cone_outer_degrees,
            em.cone_outer_gain,
        );
        let blend = if em.spatial_blend.is_nan() {
            1.0
        } else {
            em.spatial_blend.clamp(0.0, 1.0)
        };
        let spatial_gain = lerp(1.0, dist_gain * cone, blend);
        let level = db_to_gain(em.volume_db + volume_offset_db + medium.level_offset_db);
        let pan = if blend > 0.0 {
            direction_pan(to_emitter, listener.right) * blend
        } else {
            0.0
        };
        let fc = if blend > 0.0 && em.air_absorption {
            iso9613_frequency_for_loss_db(dist, 3.0, conditions, medium_scale)
        } else {
            MAX_CUTOFF_HZ
        };
        ((spatial_gain * level).clamp(0.0, 2.0), pan, fc)
    } else {
        let pan = direction_pan(to_emitter, listener.right);
        let fc = iso9613_frequency_for_loss_db(dist, 3.0, conditions, medium_scale);
        (0.0, pan, fc)
    };
    let a1k = air_absorption_db(1_000.0, dist, conditions, medium_scale);
    let a4k = air_absorption_db(4_000.0, dist, conditions, medium_scale);

    RetardedArrival {
        emission_time_secs: root.emission_time_secs,
        delay_secs: root.delay_secs,
        emission_position: root.emission_position,
        distance_m: dist,
        doppler_ratio: root.raw_doppler_rate,
        playback_rate: root.clamped_doppler_rate,
        time_reversed: root.time_reversed,
        gain,
        pan,
        air_cutoff_hz: cutoff_hz,
        absorption_1khz_db: a1k,
        absorption_4khz_db: a4k,
    }
}

impl Audio {
    /// Syncs supersonic and retarded-time sources for one frame (direct [`Audio`] entry point).
    #[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
    pub fn sync_supersonic(&mut self, updates: &[SupersonicUpdate], dt: f32, sounds: Option<&SoundAssets>) {
        self.sync_supersonic_borrowed(
            updates.iter().map(|u| SupersonicUpdateRef {
                entity: u.entity,
                config: &u.config,
                emitter: u.emitter.as_ref(),
                frame: u.frame,
            }),
            dt,
            sounds,
        );
    }

    /// Borrows ECS components without per-frame cloning.
    pub(crate) fn sync_supersonic_borrowed<'a>(
        &mut self,
        updates: impl Iterator<Item = SupersonicUpdateRef<'a>>,
        dt: f32,
        sounds: Option<&SoundAssets>,
    ) {
        let _span = tracing::debug_span!("audio_supersonic_sync").entered();
        let dt_f64 = if dt.is_finite() && dt > 0.0 {
            f64::from(dt)
        } else {
            0.0
        };
        let now = self.now_secs();
        let medium = self.medium().clone();
        let carries_sound = medium.carries_sound();
        let c = medium.speed_of_sound;
        let medium_scale = medium_absorption_scale(&medium);
        let paused = self.game_paused();

        let mut live = std::mem::take(&mut self.supersonic.live_scratch);
        live.clear();
        self.supersonic.active_entities.clear();

        let mut roots = std::mem::take(&mut self.supersonic.roots_scratch);
        let mut caustics = std::mem::take(&mut self.supersonic.caustics_scratch);

        for update in updates {
            if !update.config.enabled {
                continue;
            }
            let entity = update.entity;
            live.insert(entity);
            self.supersonic.active_entities.insert(entity);

            // Stop any naive instantaneous voice that was playing on this entity before
            // `AudioSupersonic` was enabled.
            if self.has_instantaneous_emitter(entity) {
                self.stop_emitter(entity, Duration::from_millis(15));
            }

            let listener = self.listener_for(update.frame.position);
            let bus = update.emitter.and_then(|e| e.bus.as_deref()).unwrap_or("World");
            let conditions = update.config.atmosphere.unwrap_or_default().sanitized();

            // Resolve static sound asset if an emitter is present and autoplaying.
            let desired_voice = update
                .emitter
                .filter(|e| e.autoplay)
                .and_then(|e| resolve_sound_and_key(e, sounds, bus));

            // Ensure TrackedSource exists and its custom RetardedSound voice is up to date.
            let needs_voice_rebuild = {
                let source = self
                    .supersonic
                    .sources
                    .entry(entity)
                    .or_insert_with(|| TrackedSource::new(now, update.config.max_history_secs));
                source
                    .history
                    .set_max_age_secs(f64::from(update.config.max_history_secs));
                match (&desired_voice, &source.voice_key, &source.handle) {
                    (Some((key, _)), Some(existing), Some(_)) => existing != key,
                    (Some(_), _, _) => true,
                    (None, Some(_), _) | (None, None, Some(_)) => true,
                    (None, None, None) => false,
                }
            };

            if needs_voice_rebuild {
                if let Some(source) = self.supersonic.sources.get_mut(&entity) {
                    source.stop_voice();
                }
                if let Some((key, asset)) = desired_voice
                    && !self.mixer_down()
                    && let Some((frames, sample_rate)) = asset.static_frames_arc()
                {
                    let loop_region = update.emitter.filter(|e| e.looping).map(|_| {
                        asset.default_loop_region().unwrap_or(LoopRegion {
                            start_secs: 0.0,
                            end_secs: None,
                        })
                    });
                    let data = RetardedSoundData::new(frames, sample_rate, loop_region);
                    let started = self.buses.track(bus).and_then(|track| track.play(data).ok());
                    if let Some(handle) = started
                        && let Some(source) = self.supersonic.sources.get_mut(&entity)
                    {
                        source.handle = Some(handle);
                        source.voice_key = Some(key);
                        source.asset_volume_offset_db = asset.play_volume_offset_db();
                        source.asset_pitch = asset.default_pitch();
                    }
                }
            }

            // Record this frame's trajectory sample and solve retarded roots + caustics.
            let velocity = update
                .config
                .velocity_override
                .filter(|v| v.is_finite())
                .unwrap_or(update.frame.velocity);
            let doppler_factor = update.emitter.map_or(1.0, |e| e.doppler_factor);

            let mut booms_to_play: Vec<(SonicBoomEvent, f64)> = Vec::new();
            let mut prebirth: Option<(f64, Vec<RetardedArrival>)> = None;

            if let Some(source) = self.supersonic.sources.get_mut(&entity) {
                source.history.push(TrajectorySample {
                    time_secs: now,
                    position: update.frame.position,
                    velocity,
                    forward: update.frame.forward,
                });
                let spawn_time = source.history.spawn_time_secs().unwrap_or(now);

                roots.clear();
                caustics.clear();
                if carries_sound {
                    solve_retarded_roots(
                        &source.history,
                        now,
                        listener.position,
                        listener.velocity,
                        c,
                        doppler_factor,
                        &mut roots,
                    );
                    find_history_caustics(
                        &source.history,
                        now,
                        listener.position,
                        listener.velocity,
                        c,
                        &mut caustics,
                    );
                }

                // Prune triggered caustic records that aged out of trajectory history.
                if let Some(oldest) = source.history.first() {
                    let min_tau = oldest.time_secs - 1.0;
                    source.triggered_caustics.retain(|&tau| tau >= min_tau);
                }

                // Check for Mach-cone crossings due inside `[now - 2*dt, now + dt]` (with
                // sub-sample lookahead so the boom triggers on the exact physical sample).
                let lookahead_end = now + dt_f64;
                let catchup_start = now - (2.0 * dt_f64).max(0.05);
                let body_len = if update.config.body_length_m.is_finite() {
                    update.config.body_length_m.max(0.0)
                } else {
                    15.0
                };
                let boom_gain = if update.config.boom_gain.is_finite() {
                    update.config.boom_gain.max(0.0)
                } else {
                    1.0
                };
                let boom_max_d = if update.config.boom_max_distance_m.is_finite() {
                    update.config.boom_max_distance_m.max(0.0)
                } else {
                    25_000.0
                };

                for caustic in &caustics {
                    if caustic.arrival_time_secs > lookahead_end || caustic.arrival_time_secs < catchup_start
                    {
                        continue;
                    }
                    let already = source
                        .triggered_caustics
                        .iter()
                        .any(|&prev_tau| (prev_tau - caustic.emission_time_secs).abs() < 0.25);
                    if already {
                        continue;
                    }
                    source.triggered_caustics.push(caustic.emission_time_secs);

                    let shock_gap = (body_len / caustic.speed_mps.max(1.0)).max(MIN_SHOCK_GAP_SECS);
                    let overpressure_pa = whitham_overpressure_pa(
                        caustic.mach_number,
                        caustic.propagation_distance_m,
                        body_len,
                        conditions.pressure_kpa,
                    );
                    let in_range = caustic.propagation_distance_m <= boom_max_d;
                    let amp = if in_range {
                        (overpressure_pa / BOOM_REFERENCE_PA).clamp(0.0, 1.0)
                            * boom_gain
                            * db_to_gain(medium.level_offset_db)
                    } else {
                        0.0
                    };
                    let pan = direction_pan(caustic.emission_position - listener.position, listener.right);
                    let air_cutoff_hz = iso9613_frequency_for_loss_db(
                        caustic.propagation_distance_m,
                        3.0,
                        &conditions,
                        medium_scale,
                    );
                    let mach_angle_rad = (1.0 / caustic.mach_number.max(1.0)).clamp(0.0, 1.0).asin();
                    let event = SonicBoomEvent {
                        entity,
                        emission_time_secs: caustic.emission_time_secs,
                        arrival_time_secs: caustic.arrival_time_secs,
                        delay_secs: caustic.delay_secs,
                        shock_gap_secs: shock_gap,
                        emission_position: caustic.emission_position,
                        propagation_distance_m: caustic.propagation_distance_m,
                        speed_mps: caustic.speed_mps,
                        mach_number: caustic.mach_number,
                        mach_angle_rad,
                        overpressure_pa,
                        amplitude: amp.clamp(0.0, 1.0),
                        pan,
                        air_cutoff_hz,
                    };
                    source.last_boom = Some(event);
                    let delay = (caustic.arrival_time_secs - now).max(0.0);
                    booms_to_play.push((event, delay));

                    // If no continuous retarded roots exist yet at `now`, pre-birth the caustic
                    // branch pair with exact sub-frame delay so continuous audio wakes up cleanly
                    // on the Mach cone sample too.
                    if roots.is_empty() && caustic.arrival_time_secs >= now {
                        let synth_fwd = RetardedRoot {
                            emission_time_secs: caustic.emission_time_secs,
                            delay_secs: caustic.delay_secs,
                            emission_position: caustic.emission_position,
                            emission_velocity: velocity,
                            emission_forward: update.frame.forward,
                            distance_m: caustic.propagation_distance_m,
                            radial_mach: 1.0,
                            raw_doppler_rate: MAX_SUPERSONIC_DOPPLER_RATE,
                            clamped_doppler_rate: MAX_SUPERSONIC_DOPPLER_RATE,
                            time_reversed: false,
                        };
                        let synth_rev = RetardedRoot {
                            raw_doppler_rate: -MAX_SUPERSONIC_DOPPLER_RATE,
                            clamped_doppler_rate: -MAX_SUPERSONIC_DOPPLER_RATE,
                            time_reversed: true,
                            ..synth_fwd
                        };
                        let arr_fwd = arrival_from_root(
                            &synth_fwd,
                            &listener,
                            update.emitter,
                            &medium,
                            &conditions,
                            medium_scale,
                            source.asset_volume_offset_db,
                        );
                        let arr_rev = arrival_from_root(
                            &synth_rev,
                            &listener,
                            update.emitter,
                            &medium,
                            &conditions,
                            medium_scale,
                            source.asset_volume_offset_db,
                        );
                        prebirth = Some((delay, vec![arr_fwd, arr_rev]));
                    }
                }

                // Sub-sample pre-birth for a far subsonic/stationary wavefront (e.g. far flash)
                // whose earliest sound reaches the listener inside `[now, now + dt]`.
                if carries_sound
                    && roots.is_empty()
                    && prebirth.is_none()
                    && let Some(first) = source.history.first().copied()
                {
                    let x0 = [
                        f64::from(first.position.x),
                        f64::from(first.position.y),
                        f64::from(first.position.z),
                    ];
                    let xl = [
                        f64::from(listener.position.x),
                        f64::from(listener.position.y),
                        f64::from(listener.position.z),
                    ];
                    let vl = [
                        f64::from(listener.velocity.x),
                        f64::from(listener.velocity.y),
                        f64::from(listener.velocity.z),
                    ];
                    if let Some(t_arr) = sphere_arrival_time(first.time_secs, x0, now, xl, vl, f64::from(c))
                        && t_arr >= now
                        && t_arr <= now + dt_f64
                    {
                        let delay = (t_arr - now).max(0.0);
                        let l_at_arr = listener.position + listener.velocity * delay as f32;
                        let mut arr_roots = Vec::new();
                        solve_retarded_roots(
                            &source.history,
                            t_arr + 1e-4,
                            l_at_arr,
                            listener.velocity,
                            c,
                            doppler_factor,
                            &mut arr_roots,
                        );
                        let list: Vec<RetardedArrival> = if arr_roots.is_empty() {
                            let dist = (l_at_arr - first.position).length();
                            let synth = RetardedRoot {
                                emission_time_secs: first.time_secs,
                                delay_secs: (t_arr - first.time_secs).max(0.0),
                                emission_position: first.position,
                                emission_velocity: first.velocity,
                                emission_forward: first.forward,
                                distance_m: dist,
                                radial_mach: 0.0,
                                raw_doppler_rate: 1.0,
                                clamped_doppler_rate: 1.0,
                                time_reversed: false,
                            };
                            vec![arrival_from_root(
                                &synth,
                                &listener,
                                update.emitter,
                                &medium,
                                &conditions,
                                medium_scale,
                                source.asset_volume_offset_db,
                            )]
                        } else {
                            arr_roots
                                .iter()
                                .map(|r| {
                                    arrival_from_root(
                                        r,
                                        &listener,
                                        update.emitter,
                                        &medium,
                                        &conditions,
                                        medium_scale,
                                        source.asset_volume_offset_db,
                                    )
                                })
                                .collect()
                        };
                        prebirth = Some((delay, list));
                    }
                }

                // Convert live retarded roots into `RetardedArrival` records.
                let arrivals: Vec<RetardedArrival> = roots
                    .iter()
                    .map(|r| {
                        arrival_from_root(
                            r,
                            &listener,
                            update.emitter,
                            &medium,
                            &conditions,
                            medium_scale,
                            source.asset_volume_offset_db,
                        )
                    })
                    .collect();

                // Push branch snapshot to the live RetardedSound handle.
                if let Some(handle) = &source.handle {
                    let (drive_delay, drive_arrivals): (f64, &[RetardedArrival]) = match &prebirth {
                        Some((d, list)) if arrivals.is_empty() => (*d, list.as_slice()),
                        _ => (0.0, arrivals.as_slice()),
                    };
                    let emitter_pitch = update.emitter.map_or(1.0, |e| {
                        if e.pitch.is_finite() {
                            e.pitch.max(0.0)
                        } else {
                            1.0
                        }
                    }) * source.asset_pitch;
                    let apply_air = update.emitter.is_some_and(|e| e.air_absorption);
                    let snap = build_branch_snapshot(
                        &mut source.slots,
                        &mut source.next_generation,
                        BranchSnapshotArgs {
                            arrivals: drive_arrivals,
                            spawn_time,
                            birth_delay_secs: drive_delay,
                            dt: dt_f64,
                            emitter_pitch,
                            apply_air_absorption: apply_air,
                            conditions: &conditions,
                            medium_scale,
                            paused,
                        },
                    );
                    handle.update(snap);
                }

                // Build query snapshot (cone state, arrival predictions, active branches).
                source.last_query = build_query_snapshot(QuerySnapshotArgs {
                    entity: Some(entity),
                    now,
                    history: &source.history,
                    current_pos: update.frame.position,
                    current_vel: velocity,
                    body_length_m: body_len,
                    listener: &listener,
                    medium: &medium,
                    caustics: &caustics,
                    triggered_caustics: &source.triggered_caustics,
                    arrivals,
                    last_boom: source.last_boom,
                });
            }

            // Enqueue boom events and start N-wave voices on the mixer bus.
            for (event, delay) in booms_to_play {
                self.supersonic.pending_booms.push(event);
                if self.supersonic.recent_booms.len() >= RECENT_BOOMS_CAP {
                    self.supersonic.recent_booms.pop_front();
                }
                self.supersonic.recent_booms.push_back(event);
                if event.amplitude > 1e-5 && !self.mixer_down() {
                    let spec = SonicBoomSpec::from_event(&event, delay, &conditions, medium_scale);
                    if let Some(track) = self.buses.track(bus) {
                        let _ = track.play(SonicBoomData::new(spec));
                    }
                }
            }
        }

        // Stop and remove sources whose entity disappeared or disabled `AudioSupersonic`.
        let gone: Vec<Entity> = self
            .supersonic
            .sources
            .keys()
            .copied()
            .filter(|e| !live.contains(e))
            .collect();
        for entity in gone {
            if let Some(mut old) = self.supersonic.sources.remove(&entity) {
                old.stop_voice();
            }
        }

        self.supersonic.live_scratch = live;
        self.supersonic.roots_scratch = roots;
        self.supersonic.caustics_scratch = caustics;
    }

    /// Shifts every supersonic trajectory history after a world origin rebase (spec 78 § 12.2).
    pub fn shift_supersonic_origin(&mut self, shift: Vec3) {
        self.supersonic.shift_origin(shift);
    }

    /// Drains [`SonicBoomEvent`]s fired since the last call (ECS `send_sonic_booms` and tests).
    pub fn take_sonic_booms(&mut self) -> Vec<SonicBoomEvent> {
        std::mem::take(&mut self.supersonic.pending_booms)
    }

    /// Recent sonic boom events retained on [`Audio`] (oldest to newest, up to 32).
    #[must_use]
    pub fn recent_sonic_booms(&self) -> Vec<SonicBoomEvent> {
        self.supersonic.recent_booms.iter().copied().collect()
    }

    /// Current Mach-cone state, arrival timing and retarded-time branches for a tracked entity.
    #[must_use]
    pub fn supersonic_state(&self, entity: Entity) -> Option<&SupersonicQuery> {
        self.supersonic.sources.get(&entity).map(|s| &s.last_query)
    }

    /// Snapshots for every currently tracked supersonic/retarded source, sorted by entity id.
    #[must_use]
    pub fn all_supersonic_states(&self) -> Vec<&SupersonicQuery> {
        let mut pairs: Vec<(Entity, &SupersonicQuery)> = self
            .supersonic
            .sources
            .iter()
            .map(|(&e, s)| (e, &s.last_query))
            .collect();
        pairs.sort_by_key(|(e, _)| *e);
        pairs.into_iter().map(|(_, q)| q).collect()
    }

    /// Analytic arrival-time and Mach-cone query for a hypothetical source without spawning an
    /// entity (used by `audio.arrival_time` and planning tools).
    #[must_use]
    pub fn query_analytic_arrival(
        &self,
        input: &AnalyticArrivalInput,
        listener_override: Option<ListenerFrame>,
    ) -> SupersonicQuery {
        let now = self.now_secs();
        let medium = self.medium();
        let listener = listener_override.unwrap_or_else(|| self.listener_for(input.position));
        let conditions = input.atmosphere.unwrap_or_default().sanitized();
        let medium_scale = medium_absorption_scale(medium);
        let speed = input.velocity.length();
        let c = medium.speed_of_sound;
        let mach = if medium.carries_sound() { speed / c } else { 0.0 };
        let mach_angle_deg = (mach > 1.001).then(|| (1.0 / mach).asin().to_degrees());
        let body_len = if input.body_length_m.is_finite() {
            input.body_length_m.max(0.0)
        } else {
            15.0
        };

        if !medium.carries_sound() {
            return SupersonicQuery {
                entity: None,
                now_secs: now,
                cone_state: MachConeState::Subsonic,
                speed_mps: speed,
                mach_number: 0.0,
                mach_angle_deg: None,
                heard_now: false,
                arrival_time_secs: None,
                time_until_arrival_secs: None,
                boom_arrival_time_secs: None,
                shock_gap_secs: None,
                arrivals: Vec::new(),
                last_boom: None,
            };
        }

        // Supersonic analytic Mach-cone solve.
        if mach > 1.001 {
            let (cone_state, caustic) = analytic_mach_cone(
                now,
                input.position,
                input.velocity,
                listener.position,
                listener.velocity,
                c,
            );
            let boom_t = caustic.map(|c0| c0.arrival_time_secs);
            let gap = Some((body_len / speed.max(1.0)).max(MIN_SHOCK_GAP_SECS));
            // Compute live analytic arrivals when inside the cone by constructing a short
            // steady-flight segment spanning backward far enough to contain both roots.
            let mut arrivals = Vec::new();
            if matches!(cone_state, MachConeState::InsideCone | MachConeState::OnCone)
                && let Some(c0) = caustic
            {
                let span_back = ((now - c0.emission_time_secs).max(0.0) * 4.0 + 10.0).min(120.0);
                let mut hist = TrajectoryHistory::with_limits(span_back + 5.0, 16);
                let t0 = input.emission_time_secs.unwrap_or(now - span_back);
                hist.push(TrajectorySample {
                    time_secs: t0,
                    position: input.position + input.velocity * (t0 - now) as f32,
                    velocity: input.velocity,
                    forward: input.velocity.normalize_or_zero(),
                });
                hist.push(TrajectorySample {
                    time_secs: now,
                    position: input.position,
                    velocity: input.velocity,
                    forward: input.velocity.normalize_or_zero(),
                });
                let mut roots = Vec::new();
                solve_retarded_roots(
                    &hist,
                    now,
                    listener.position,
                    listener.velocity,
                    c,
                    1.0,
                    &mut roots,
                );
                arrivals = roots
                    .iter()
                    .map(|r| arrival_from_root(r, &listener, None, medium, &conditions, medium_scale, 0.0))
                    .collect();
            }
            let heard_now = !arrivals.is_empty();
            let arrival_t = if heard_now { Some(now) } else { boom_t };
            let until = arrival_t.map(|t| (t - now).max(0.0));
            return SupersonicQuery {
                entity: None,
                now_secs: now,
                cone_state,
                speed_mps: speed,
                mach_number: mach,
                mach_angle_deg,
                heard_now,
                arrival_time_secs: arrival_t,
                time_until_arrival_secs: until,
                boom_arrival_time_secs: boom_t,
                shock_gap_secs: gap,
                arrivals,
                last_boom: None,
            };
        }

        // Subsonic / stationary flash arrival query.
        let tau0 = input.emission_time_secs.unwrap_or(now);
        let src_at_tau0 = input.position + input.velocity * (tau0 - now) as f32;
        let x0 = [
            f64::from(src_at_tau0.x),
            f64::from(src_at_tau0.y),
            f64::from(src_at_tau0.z),
        ];
        let xl = [
            f64::from(listener.position.x),
            f64::from(listener.position.y),
            f64::from(listener.position.z),
        ];
        let vl = [
            f64::from(listener.velocity.x),
            f64::from(listener.velocity.y),
            f64::from(listener.velocity.z),
        ];
        let arrival_t = sphere_arrival_time(tau0, x0, now, xl, vl, f64::from(c));
        let heard_now = arrival_t.is_some_and(|t| t <= now + 1e-6);
        let until = arrival_t.map(|t| (t - now).max(0.0));
        let mut arrivals = Vec::new();
        if let Some(t_arr) = arrival_t {
            let delay = (t_arr - tau0).max(0.0);
            let l_at_arr = listener.position + listener.velocity * (t_arr - now).max(0.0) as f32;
            let dist = (l_at_arr - src_at_tau0).length();
            let line = (l_at_arr - src_at_tau0).normalize_or_zero();
            let vs = input.velocity.dot(line);
            let vl_r = listener.velocity.dot(line);
            let ratio = crate::medium::doppler_ratio_moving_in(c, vs, vl_r, 1.0);
            let root = RetardedRoot {
                emission_time_secs: tau0,
                delay_secs: delay,
                emission_position: src_at_tau0,
                emission_velocity: input.velocity,
                emission_forward: input.velocity.normalize_or_zero(),
                distance_m: dist,
                radial_mach: vs / c,
                raw_doppler_rate: ratio,
                clamped_doppler_rate: ratio,
                time_reversed: false,
            };
            arrivals.push(arrival_from_root(
                &root,
                &listener,
                None,
                medium,
                &conditions,
                medium_scale,
                0.0,
            ));
        }

        SupersonicQuery {
            entity: None,
            now_secs: now,
            cone_state: MachConeState::Subsonic,
            speed_mps: speed,
            mach_number: mach,
            mach_angle_deg: None,
            heard_now,
            arrival_time_secs: arrival_t,
            time_until_arrival_secs: until,
            boom_arrival_time_secs: None,
            shock_gap_secs: None,
            arrivals,
            last_boom: None,
        }
    }
}

struct BranchSnapshotArgs<'a> {
    arrivals: &'a [RetardedArrival],
    spawn_time: f64,
    birth_delay_secs: f64,
    dt: f64,
    emitter_pitch: f32,
    apply_air_absorption: bool,
    conditions: &'a AtmosphereConditions,
    medium_scale: f32,
    paused: bool,
}

/// Maps this frame's solved retarded arrivals onto persistent audio-thread branch slots so
/// forward and reversed branches keep continuous phase without swapping or clicking.
fn build_branch_snapshot(
    slots: &mut [SlotMeta; MAX_RETARDED_ARRIVALS],
    next_generation: &mut u32,
    args: BranchSnapshotArgs<'_>,
) -> RetardedSnapshot {
    let BranchSnapshotArgs {
        arrivals,
        spawn_time,
        birth_delay_secs,
        dt,
        emitter_pitch,
        apply_air_absorption,
        conditions,
        medium_scale,
        paused,
    } = args;
    let mut snap = RetardedSnapshot {
        branches: [RetardedBranchTarget::default(); MAX_RETARDED_ARRIVALS],
        paused,
    };
    let mut assigned_slot = [false; MAX_RETARDED_ARRIVALS];
    let mut arrival_slot: [Option<usize>; MAX_RETARDED_ARRIVALS] = [None; MAX_RETARDED_ARRIVALS];
    let match_tol = f64::from(MAX_SUPERSONIC_DOPPLER_RATE) * dt.max(0.016) + 0.35;

    // Pass 1: match each arrival to an existing active slot with the same time direction and
    // closest previous emission time.
    for (ai, arr) in arrivals.iter().take(MAX_RETARDED_ARRIVALS).enumerate() {
        let mut best: Option<(usize, f64)> = None;
        for (si, slot) in slots.iter().enumerate() {
            if !slot.active || assigned_slot[si] || slot.time_reversed != arr.time_reversed {
                continue;
            }
            let diff = (slot.last_emission_secs - arr.emission_time_secs).abs();
            if diff <= match_tol && best.is_none_or(|(_, d)| diff < d) {
                best = Some((si, diff));
            }
        }
        if let Some((si, _)) = best {
            assigned_slot[si] = true;
            arrival_slot[ai] = Some(si);
        }
    }

    // Pass 2: assign newly born arrivals to free slots with fresh generation IDs.
    for (ai, arr) in arrivals.iter().take(MAX_RETARDED_ARRIVALS).enumerate() {
        let si = match arrival_slot[ai] {
            Some(existing) => existing,
            None => {
                let Some(free) = assigned_slot.iter().position(|used| !*used) else {
                    continue;
                };
                assigned_slot[free] = true;
                *next_generation = next_generation.wrapping_add(1).max(1);
                slots[free] = SlotMeta {
                    active: true,
                    generation: *next_generation,
                    time_reversed: arr.time_reversed,
                    last_emission_secs: arr.emission_time_secs,
                };
                free
            }
        };
        slots[si].active = true;
        slots[si].last_emission_secs = arr.emission_time_secs;

        let (fc1, fc2) = if apply_air_absorption {
            iso9613_filter_cutoffs(arr.distance_m, conditions, medium_scale)
        } else {
            (MAX_CUTOFF_HZ, MAX_CUTOFF_HZ)
        };
        let signed_rate = arr.playback_rate * emitter_pitch;
        snap.branches[si] = RetardedBranchTarget {
            active: true,
            generation: slots[si].generation,
            source_time_secs: (arr.emission_time_secs - spawn_time).max(0.0),
            birth_delay_secs,
            rate: signed_rate.clamp(-MAX_SUPERSONIC_DOPPLER_RATE, MAX_SUPERSONIC_DOPPLER_RATE),
            gain: arr.gain,
            pan: arr.pan,
            air_fc1_hz: fc1,
            air_fc2_hz: fc2,
        };
    }

    // Mark unmatched slots inactive so the audio thread fades them smoothly to silence.
    for (si, slot) in slots.iter_mut().enumerate() {
        if !assigned_slot[si] {
            slot.active = false;
        }
    }

    snap
}

struct QuerySnapshotArgs<'a> {
    entity: Option<Entity>,
    now: f64,
    history: &'a TrajectoryHistory,
    current_pos: Vec3,
    current_vel: Vec3,
    body_length_m: f32,
    listener: &'a ListenerFrame,
    medium: &'a AudioMedium,
    caustics: &'a [CausticCrossing],
    triggered_caustics: &'a [f64],
    arrivals: Vec<RetardedArrival>,
    last_boom: Option<SonicBoomEvent>,
}

fn build_query_snapshot(args: QuerySnapshotArgs<'_>) -> SupersonicQuery {
    let QuerySnapshotArgs {
        entity,
        now,
        history,
        current_pos,
        current_vel,
        body_length_m,
        listener,
        medium,
        caustics,
        triggered_caustics,
        arrivals,
        last_boom,
    } = args;
    let speed = current_vel.length();
    let c = medium.speed_of_sound;
    let mach = if medium.carries_sound() { speed / c } else { 0.0 };
    let mach_angle_deg = (mach > 1.001).then(|| (1.0 / mach).asin().to_degrees());

    // Nearest future caustic from trajectory history, or analytic forward extrapolation if currently
    // supersonic and approaching.
    let future_hist_caustic = caustics
        .iter()
        .find(|c0| c0.arrival_time_secs >= now - 1e-4)
        .copied();
    let past_hist_caustic = caustics
        .iter()
        .rev()
        .find(|c0| c0.arrival_time_secs < now - 1e-4)
        .copied();
    let (_, analytic_caustic) = if medium.carries_sound() && mach > 1.001 {
        analytic_mach_cone(
            now,
            current_pos,
            current_vel,
            listener.position,
            listener.velocity,
            c,
        )
    } else {
        (MachConeState::Subsonic, None)
    };

    let active_caustic = future_hist_caustic
        .or_else(|| analytic_caustic.filter(|c0| c0.arrival_time_secs >= now - 0.025))
        .or(past_hist_caustic)
        .or(analytic_caustic);

    let shock_gap_secs = active_caustic
        .map(|c0| (body_length_m / c0.speed_mps.max(1.0)).max(MIN_SHOCK_GAP_SECS))
        .or_else(|| last_boom.map(|b| b.shock_gap_secs));
    let boom_arrival_time_secs = active_caustic
        .map(|c0| c0.arrival_time_secs)
        .or_else(|| last_boom.map(|b| b.arrival_time_secs));

    let in_boom_window = |t_boom: f64, gap: f32| {
        let dt = now - t_boom;
        dt >= -0.025 && dt <= f64::from(gap) + 0.025
    };

    let cone_state = if !medium.carries_sound() {
        MachConeState::Subsonic
    } else if let Some(b) = last_boom
        && in_boom_window(b.arrival_time_secs, b.shock_gap_secs)
    {
        MachConeState::OnCone
    } else if let Some(c0) = active_caustic
        && in_boom_window(
            c0.arrival_time_secs,
            (body_length_m / c0.speed_mps.max(1.0)).max(MIN_SHOCK_GAP_SECS),
        )
    {
        MachConeState::OnCone
    } else if future_hist_caustic.is_some()
        || (mach > 1.001 && arrivals.is_empty() && triggered_caustics.is_empty())
    {
        MachConeState::AheadOfCone
    } else if !triggered_caustics.is_empty()
        || past_hist_caustic.is_some()
        || arrivals.iter().any(|a| a.time_reversed)
        || (mach > 1.001 && !arrivals.is_empty())
    {
        MachConeState::InsideCone
    } else {
        MachConeState::Subsonic
    };

    let heard_now = !arrivals.is_empty();
    let arrival_time_secs = if heard_now {
        Some(now)
    } else if let Some(c0) =
        future_hist_caustic.or_else(|| analytic_caustic.filter(|c0| c0.arrival_time_secs >= now))
    {
        Some(c0.arrival_time_secs)
    } else if medium.carries_sound()
        && let Some(first) = history.first()
    {
        let x0 = [
            f64::from(first.position.x),
            f64::from(first.position.y),
            f64::from(first.position.z),
        ];
        let xl = [
            f64::from(listener.position.x),
            f64::from(listener.position.y),
            f64::from(listener.position.z),
        ];
        let vl = [
            f64::from(listener.velocity.x),
            f64::from(listener.velocity.y),
            f64::from(listener.velocity.z),
        ];
        sphere_arrival_time(first.time_secs, x0, now, xl, vl, f64::from(c))
    } else {
        None
    };
    let time_until_arrival_secs = arrival_time_secs.map(|t| (t - now).max(0.0));

    SupersonicQuery {
        entity,
        now_secs: now,
        cone_state,
        speed_mps: speed,
        mach_number: mach,
        mach_angle_deg,
        heard_now,
        arrival_time_secs,
        time_until_arrival_secs,
        boom_arrival_time_secs,
        shock_gap_secs,
        arrivals,
        last_boom,
    }
}

/// Per-frame transform-delta velocity state for supersonic entities (without the 2× Mach teleport
/// clamp used by standard subsonic [`crate::MotionTracker`]).
#[derive(Default)]
pub struct SupersonicSyncState {
    prev_pos: HashMap<Entity, (Vec3, bool)>,
    prev_listener_pos: HashMap<Entity, (Vec3, bool)>,
    listener_frames: Vec<(Option<Entity>, ListenerFrame)>,
}

impl SupersonicSyncState {
    fn estimate(map: &mut HashMap<Entity, (Vec3, bool)>, entity: Entity, pos: Vec3, dt: f32) -> Vec3 {
        let entry = map.entry(entity).or_insert((pos, true));
        entry.1 = true;
        let vel = if dt > 0.0 {
            let raw = (pos - entry.0) / dt;
            if raw.is_finite() && raw.length() <= MAX_SUPERSONIC_TRACKED_SPEED {
                raw
            } else {
                Vec3::ZERO
            }
        } else {
            Vec3::ZERO
        };
        entry.0 = pos;
        vel
    }

    fn shift_origin(&mut self, shift: Vec3) {
        for (pos, _) in self.prev_pos.values_mut() {
            *pos -= shift;
        }
        for (pos, _) in self.prev_listener_pos.values_mut() {
            *pos -= shift;
        }
    }

    fn retain_seen(&mut self) {
        self.prev_pos.retain(|_, (_, seen)| std::mem::take(seen));
        self.prev_listener_pos.retain(|_, (_, seen)| std::mem::take(seen));
    }
}

type SupersonicListenerQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static AudioListener,
        Option<&'static GlobalTransform>,
        Option<&'static Transform>,
    ),
>;

type SupersonicSourceQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static AudioSupersonic,
        Option<&'static AudioEmitter>,
        Option<&'static GlobalTransform>,
        Option<&'static Transform>,
    ),
    Without<regia_scene::layers::LayerParked>,
>;

/// `PostUpdate`/`AudioSync` system (before [`crate::audio_sync`]): updates retarded-time
/// trajectories, Mach-cone state, dual-branch audio handles and N-wave sonic boom voices for
/// every entity carrying [`AudioSupersonic`].
///
/// Does no work and allocates nothing when no [`AudioSupersonic`] entities exist.
#[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
pub fn audio_supersonic_sync(
    time: Res<regia_app::Time>,
    mut audio: ResMut<Audio>,
    sounds: Option<Res<SoundAssets>>,
    mut state: Local<SupersonicSyncState>,
    listeners: SupersonicListenerQuery,
    sources: SupersonicSourceQuery,
    (mut origin_shifts, follow, camera): (
        MessageReader<regia_scene::streaming::OriginShifted>,
        Option<Res<AudioListenerFollow>>,
        Option<Res<AudioActiveCamera>>,
    ),
) {
    let has_any = !sources.is_empty() || audio.supersonic.has_sources();
    for message in origin_shifts.read() {
        let shift = Vec3::from_array(message.rebase.shift);
        state.shift_origin(shift);
        audio.shift_supersonic_origin(shift);
    }
    if !has_any {
        return;
    }
    let _span = tracing::debug_span!("audio_supersonic_sync_system").entered();
    let dt = time.delta_secs();

    // Refresh listeners with the same ordering and camera fallback as `audio_sync`, using the
    // extended speed ceiling so high-speed camera drones get accurate listener velocity.
    let mut frames = std::mem::take(&mut state.listener_frames);
    frames.clear();
    for (entity, listener, global, local) in listeners.iter() {
        let (position, rotation) = crate::plugin::pose(global, local);
        let mut frame = ListenerFrame::from_rotation(position, rotation);
        frame.velocity = SupersonicSyncState::estimate(&mut state.prev_listener_pos, entity, position, dt);
        frame.hrtf = listener.hrtf;
        frames.push((Some(entity), frame));
    }
    frames.sort_unstable_by_key(|(e, _)| *e);
    if frames.is_empty()
        && follow.as_deref().copied().unwrap_or_default() == AudioListenerFollow::ActiveCamera
        && let Some(pose) = camera.as_deref().and_then(|c| c.0)
    {
        let mut frame = ListenerFrame::from_rotation(pose.position, pose.rotation);
        frame.velocity =
            SupersonicSyncState::estimate(&mut state.prev_listener_pos, pose.entity, pose.position, dt);
        frames.push((Some(pose.entity), frame));
    }
    audio.set_listeners(&frames);
    state.listener_frames = frames;

    let mut ordered: Vec<(Entity, &AudioSupersonic, Option<&AudioEmitter>, EmitterFrame)> = sources
        .iter()
        .map(|(entity, config, emitter, global, local)| {
            let (position, rotation) = crate::plugin::pose(global, local);
            let derived = SupersonicSyncState::estimate(&mut state.prev_pos, entity, position, dt);
            let velocity = config
                .velocity_override
                .filter(|v| v.is_finite())
                .unwrap_or(derived);
            (
                entity,
                config,
                emitter,
                EmitterFrame {
                    position,
                    velocity,
                    forward: rotation * Vec3::NEG_Z,
                },
            )
        })
        .collect();
    ordered.sort_unstable_by_key(|(entity, ..)| *entity);
    state.retain_seen();

    audio.sync_supersonic_borrowed(
        ordered
            .into_iter()
            .map(|(entity, config, emitter, frame)| SupersonicUpdateRef {
                entity,
                config,
                emitter,
                frame,
            }),
        dt,
        sounds.as_deref(),
    );
}

/// `PostUpdate`/`AudioSync` system (after [`audio_supersonic_sync`]): forwards sonic boom events
/// fired this frame into ECS [`SonicBoomEvent`] messages so gameplay, camera shake and haptics
/// can react to Mach-cone crossings.
#[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
pub fn send_sonic_booms(mut audio: ResMut<Audio>, mut writer: MessageWriter<SonicBoomEvent>) {
    let booms = audio.take_sonic_booms();
    if !booms.is_empty() {
        writer.write_batch(booms);
    }
}
