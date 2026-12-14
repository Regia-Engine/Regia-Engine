// SPDX-License-Identifier: MPL-2.0
//! Level audio in edit mode (ADR-12904, `book/agents/viewport-tools.md`): a viewport pane's camera
//! is the listener of the level's sound emitters while the editor is not playing.
//!
//! **The toggle** is per pane ([`crate::views::PaneDisplay::level_audio`], view state: never on the
//! undo stack, never saved with the level). The pane heard from is the active pane when its toggle
//! is on and it is shown, else the first shown pane whose toggle is on ([`listener_pane`]). The
//! perspective pane listens at its eye, facing its forward; an orthographic pane listens at the
//! centre of its view, facing into it. Only the main viewport's panes (the `ViewportLayout`
//! resource) are heard; with no pane toggled on, nothing plays.
//!
//! **Emitters.** Every edit-world `AudioEmitter` with `autoplay` plays one voice on the editor's
//! audio output (the edit world's `Audio`, else the preview output the asset viewer plays on):
//! its `sound` handle, else its `sound_name` (the edit world's `SoundAssets`, else the project file
//! of that name), else the first variation of its cue (`cue`, then `cue_name`). A looping emitter
//! loops (the sound's own loop region, else all of it); a one-shot plays once per toggle-on or
//! emitter appearance. An emitter past its `max_distance` is silent (its voice stops), as the
//! runtime virtualises it, and at most [`MAX_VOICES`] of the nearest play.
//!
//! **Spatialization** is the runtime's own: `regia_audio::spatialize` against the listener (gain,
//! pan, air absorption, cone). With the pane's Doppler on
//! ([`crate::views::PaneDisplay::level_doppler`]) the listener's velocity is the eye's change over
//! the step and an emitter's is its world position's change over the step (a jump faster than
//! `LISTENER_CUT_SPEED` counts as still, so a camera snap or a gizmo drop hears no shift), and the
//! emitter's own `doppler_factor` scales the shift exactly as in the game. Off, both velocities are
//! zero. **Occlusion** (an emitter's `occlusion`) counts the solid colliders between the listener
//! and the emitter through the same edit-world physics mirror as the sequence preview (the
//! emitter's own body and its ancestors never occlude), within `max_distance`; the amount, its
//! smoothing, the volume change and the low-pass cutoff come from the edit world's
//! `AudioOcclusion` tuning, else the default.
//!
//! **Stopping.** Turning the toggle off, Play (any play-in-editor session), and a level change (the
//! emitters are gone) stop every voice. [`tick`] advances on the frame clock in `Last`;
//! `editor.level_audio { clock: "manual", step }` hands the clock to the caller for deterministic
//! checks.

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use regia_agent::protocol::RpcError;
use regia_audio::{
    Audio, AudioEmitter, AudioOcclusion, CueAssets, DECLICK_FADE, EmitterFrame, ListenerFrame, LoopRegion,
    OcclusionTuning, PlaybackParams, SoundAsset, SoundAssets, SoundInstanceId, spatialize,
};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_framework::sequencer::LISTENER_CUT_SPEED;
use serde_json::{Value, json};

use crate::views::{ViewCamera, ViewKind, ViewportLayout};

/// Most level voices that play at once (the nearest emitters in range).
pub const MAX_VOICES: usize = 32;

/// The longest frame step that still measures motion (seconds): a longer gap between frames (an
/// idle editor that rendered nothing) hears no Doppler.
pub const MAX_MOTION_STEP: f32 = 0.25;

/// The low-pass cutoff of a filtered voice with nothing to filter (Hz): the top of the audible band.
const OPEN_CUTOFF_HZ: f32 = 20_000.0;

/// What a voice was started from: a change restarts it.
#[derive(Debug, Clone, PartialEq)]
struct VoiceKey {
    sound: String,
    bus: Option<String>,
    looping: bool,
    /// Started on a low-pass voice (occlusion or air absorption on).
    filtered: bool,
}

/// One level voice.
#[derive(Debug, Clone)]
struct LevelVoice {
    id: SoundInstanceId,
    key: VoiceKey,
    volume_db: f32,
    pan: f32,
    pitch: f32,
    cutoff_hz: Option<f32>,
    occlusion: f32,
}

/// Where the level audio's clock comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LevelAudioClock {
    /// [`tick`] advances it by the wall time between frames.
    #[default]
    Frame,
    /// Only [`step`] (`editor.level_audio { step }`) advances it.
    Manual,
}

impl LevelAudioClock {
    /// The protocol name (`frame`, `manual`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Frame => "frame",
            Self::Manual => "manual",
        }
    }
}

/// The level audio's state (a world resource, created on first use). View state: never saved.
#[derive(Resource, Default)]
pub struct ViewportAudio {
    voices: BTreeMap<Entity, LevelVoice>,
    /// One-shot emitters that have played since the toggle went on (not restarted).
    played_once: BTreeMap<Entity, VoiceKey>,
    /// Each emitter's last world position (Doppler).
    last_positions: HashMap<Entity, Vec3>,
    last_eye: Option<Vec3>,
    occlusion: Option<crate::seq_tracks::OcclusionMirror>,
    /// Project sound files by name (`None`: missing or unreadable).
    files: HashMap<String, Option<SoundAsset>>,
    clock: LevelAudioClock,
    last_frame: Option<Instant>,
    pane: Option<usize>,
    listener: Option<ListenerFrame>,
    started: u64,
    stopped: u64,
    emitters_json: Vec<Value>,
}

impl std::fmt::Debug for ViewportAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewportAudio")
            .field("voices", &self.voices.len())
            .field("pane", &self.pane)
            .field("clock", &self.clock)
            .field("started", &self.started)
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

impl ViewportAudio {
    /// Voices playing now.
    #[must_use]
    pub fn voice_count(&self) -> usize {
        self.voices.len()
    }

    /// Voices started and stopped since the resource was created.
    #[must_use]
    pub fn counts(&self) -> (u64, u64) {
        (self.started, self.stopped)
    }

    /// The pane heard from at the last step (`None`: nothing plays).
    #[must_use]
    pub fn pane(&self) -> Option<usize> {
        self.pane
    }
}

/// The pane whose camera is the listener: the active pane when its toggle is on and it is shown,
/// else the first shown pane with its toggle on.
#[must_use]
pub fn listener_pane(layout: &ViewportLayout) -> Option<usize> {
    let active = layout.active.min(3);
    let shown: Vec<usize> = if layout.quad {
        (0..layout.split.pane_count().min(4)).collect()
    } else {
        vec![active]
    };
    if shown.contains(&active) && layout.display(active).level_audio {
        return Some(active);
    }
    shown.into_iter().find(|&pane| layout.display(pane).level_audio)
}

/// Where pane `pane` listens from and which way it faces (see the module docs).
#[must_use]
pub fn listener_pose(world: &World, layout: &ViewportLayout, pane: usize) -> (Vec3, Vec3) {
    let (kind, camera) = layout.pane_camera(world, pane);
    if kind == ViewKind::Perspective {
        (camera.eye(), camera.forward())
    } else {
        (camera.target, ViewCamera::of(kind, &camera).forward())
    }
}

/// `Last`: advances the level audio by the frame's wall time (nothing under the manual clock).
pub fn tick(world: &mut World) {
    let now = Instant::now();
    let dt = {
        let mut state = world.get_resource_or_insert_with(ViewportAudio::default);
        if state.clock == LevelAudioClock::Manual {
            return;
        }
        let dt = state
            .last_frame
            .map_or(0.0, |last| now.saturating_duration_since(last).as_secs_f32());
        state.last_frame = Some(now);
        dt
    };
    step(world, dt);
}

/// One level-audio step of `dt` seconds (see the module docs): picks the listener pane, starts,
/// updates and stops the voices. A `dt` of 0 or above [`MAX_MOTION_STEP`] measures no motion.
pub fn step(world: &mut World, dt: f32) {
    let _span = tracing::debug_span!(target: "regia_editor", "viewport_level_audio").entered();
    let mut state = world.remove_resource::<ViewportAudio>().unwrap_or_default();
    step_with(world, &mut state, dt);
    world.insert_resource(state);
}

/// Stops every level voice (Play, the toggle off, a level change).
fn stop_all(world: &mut World, state: &mut ViewportAudio) {
    state.last_eye = None;
    state.last_positions.clear();
    state.played_once.clear();
    // Re-read project sound files on the next start: a file added or edited since stays current.
    state.files.clear();
    state.listener = None;
    state.emitters_json.clear();
    if state.voices.is_empty() {
        return;
    }
    let voices = std::mem::take(&mut state.voices);
    let mut stopped = 0;
    crate::seq_tracks::with_output(world, |audio| {
        for voice in voices.into_values() {
            audio.stop_voice(voice.id, DECLICK_FADE);
            stopped += 1;
        }
    });
    state.stopped += stopped;
}

/// One emitter this step.
struct Heard {
    entity: Entity,
    emitter: AudioEmitter,
    position: Vec3,
    distance: f32,
    velocity: Vec3,
}

/// The sound an emitter plays: `(description, asset)`, or why it has none.
fn emitter_sound(
    world: &World,
    state: &mut ViewportAudio,
    emitter: &AudioEmitter,
) -> Result<(String, SoundAsset), &'static str> {
    let sounds = world.get_resource::<SoundAssets>();
    if let Some(handle) = emitter.sound.as_ref() {
        return sounds
            .and_then(|s| {
                s.get(handle)
                    .map(|asset| (s.name_of(handle).unwrap_or("").to_string(), asset.clone()))
            })
            .ok_or("unknown_sound");
    }
    if !emitter.sound_name.is_empty() {
        let name = emitter.sound_name.as_str();
        if let Some(asset) = sounds.and_then(|s| s.by_name(name)) {
            return Ok((name.to_string(), asset.clone()));
        }
        if let Some(cached) = state.files.get(name) {
            return cached
                .clone()
                .map(|asset| (name.to_string(), asset))
                .ok_or("unknown_sound");
        }
        let loaded = crate::seq_curve_panel::project_root(world)
            .map(|root| root.join(name))
            .filter(|file| file.is_file())
            .and_then(|file| match SoundAsset::from_file_static(&file) {
                Ok(asset) => Some(asset),
                Err(error) => {
                    tracing::debug!(target: "regia_editor", "level audio: sound {name}: {error}");
                    None
                }
            });
        state.files.insert(name.to_string(), loaded.clone());
        return loaded
            .map(|asset| (name.to_string(), asset))
            .ok_or("unknown_sound");
    }
    let cues = world.get_resource::<CueAssets>();
    let cue = match emitter.cue.as_ref() {
        Some(handle) => cues.and_then(|c| c.get(handle)),
        None if !emitter.cue_name.is_empty() => cues.and_then(|c| c.by_name(&emitter.cue_name)),
        None => return Err("no_sound"),
    };
    let cue = cue.ok_or("unknown_cue")?;
    cue.entries
        .first()
        .map(|entry| (format!("{}#0", cue.name), entry.asset.clone()))
        .ok_or("empty_cue")
}

fn step_with(world: &mut World, state: &mut ViewportAudio, dt: f32) {
    let playing = world
        .get_resource::<crate::pie::PieStatus>()
        .is_some_and(|status| status.mode.is_some());
    let layout = world.get_resource::<ViewportLayout>().cloned();
    let pane = if playing {
        None
    } else {
        layout.as_ref().and_then(listener_pane)
    };
    let (Some(pane), Some(layout)) = (pane, layout) else {
        state.pane = None;
        stop_all(world, state);
        return;
    };
    if state.pane != Some(pane) {
        // A new listener pane: its camera's jump from the old one is not motion.
        state.last_eye = None;
    }
    state.pane = Some(pane);
    let doppler = layout.display(pane).level_doppler;
    let motion = doppler && dt > 0.0 && dt <= MAX_MOTION_STEP;
    let (eye, forward) = listener_pose(world, &layout, pane);
    let mut listener = ListenerFrame::looking_at(eye, forward);
    if motion && let Some(last) = state.last_eye {
        let v = (eye - last) / dt;
        if v.is_finite() && v.length() <= LISTENER_CUT_SPEED {
            listener.velocity = v;
        }
    }
    state.last_eye = Some(eye);
    state.listener = Some(listener);

    // The emitters, nearest first.
    let mut query = world.query::<(Entity, &AudioEmitter)>();
    let found: Vec<(Entity, AudioEmitter)> = query
        .iter(world)
        .filter(|(_, emitter)| emitter.autoplay)
        .map(|(entity, emitter)| (entity, emitter.clone()))
        .collect();
    let mut heard: Vec<Heard> = Vec::with_capacity(found.len());
    for (entity, emitter) in found {
        let Some((position, _)) = crate::seq_tracks::entity_pose(world, entity) else {
            continue;
        };
        let velocity = match state.last_positions.insert(entity, position) {
            Some(last) if motion => {
                let v = (position - last) / dt;
                if v.is_finite() && v.length() <= LISTENER_CUT_SPEED {
                    v
                } else {
                    Vec3::ZERO
                }
            }
            _ => Vec3::ZERO,
        };
        let distance = (position - eye).length();
        heard.push(Heard {
            entity,
            emitter,
            position,
            distance,
            velocity,
        });
    }
    let present: std::collections::BTreeSet<Entity> = heard.iter().map(|h| h.entity).collect();
    state.last_positions.retain(|entity, _| present.contains(entity));
    state.played_once.retain(|entity, _| present.contains(entity));
    heard.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.entity.cmp(&b.entity)));

    let tuning: OcclusionTuning = world
        .get_resource::<AudioOcclusion>()
        .map(|o| o.tuning)
        .unwrap_or_default();
    if heard
        .iter()
        .filter(|h| h.distance < h.emitter.max_distance)
        .take(MAX_VOICES)
        .any(|h| h.emitter.occlusion)
    {
        crate::seq_tracks::ensure_mirror(world, &mut state.occlusion);
    }

    // What each emitter plays, and how it is heard.
    struct Plan {
        key: Option<VoiceKey>,
        asset: Option<SoundAsset>,
        error: Option<&'static str>,
        volume_db: f32,
        pan: f32,
        pitch: f32,
        doppler: f32,
        gain: f32,
        cutoff_hz: Option<f32>,
        occlusion: f32,
    }
    let mut plans: Vec<Plan> = Vec::with_capacity(heard.len());
    // The voice cap counts emitters that get a voice, not silent or out-of-range ones.
    let mut planned = 0usize;
    for h in &heard {
        let emitter = &h.emitter;
        let params = AudioEmitter {
            doppler_factor: if doppler { emitter.doppler_factor } else { 0.0 },
            ..emitter.clone()
        };
        let frame = spatialize(
            &listener,
            &EmitterFrame {
                position: h.position,
                velocity: h.velocity,
                forward: crate::seq_tracks::entity_pose(world, h.entity)
                    .map_or(Vec3::ZERO, |(_, rotation)| rotation * Vec3::NEG_Z),
            },
            &params,
        );
        let audible = h.distance < emitter.max_distance;
        let in_range = audible && planned < MAX_VOICES;
        let mut plan = Plan {
            key: None,
            asset: None,
            error: None,
            volume_db: 0.0,
            pan: frame.pan,
            pitch: (emitter.pitch * frame.pitch_ratio).max(0.0),
            doppler: frame.pitch_ratio,
            gain: frame.gain,
            cutoff_hz: None,
            occlusion: 0.0,
        };
        if !in_range {
            plan.error = Some(if audible { "voice_limit" } else { "out_of_range" });
            plans.push(plan);
            continue;
        }
        match emitter_sound(world, state, emitter) {
            Ok((sound, asset)) => {
                planned += 1;
                let filtered = emitter.occlusion || emitter.air_absorption;
                plan.key = Some(VoiceKey {
                    sound,
                    bus: emitter.bus.clone(),
                    looping: emitter.looping,
                    filtered,
                });
                plan.asset = Some(asset);
            }
            Err(error) => {
                plan.error = Some(error);
                plans.push(plan);
                continue;
            }
        }
        let target = if emitter.occlusion {
            let mut ignore = Vec::new();
            match state.occlusion.as_ref() {
                Some(mirror) => {
                    crate::seq_tracks::mirrored_ancestors(world, mirror, h.entity, &mut ignore);
                    tuning
                        .amount_for_obstacles(crate::seq_tracks::obstacles(mirror, eye, h.position, &ignore))
                }
                None => 0.0,
            }
        } else {
            0.0
        };
        plan.occlusion = match state.voices.get(&h.entity) {
            Some(running) if emitter.occlusion && dt > 0.0 => tuning.smooth(running.occlusion, target, dt),
            _ => target,
        };
        let air = frame.cutoff_hz.map(|hz| hz as f32);
        let occluded = emitter.occlusion.then(|| tuning.cutoff_hz(plan.occlusion) as f32);
        plan.cutoff_hz = match (air, occluded) {
            (Some(a), Some(o)) => Some(a.min(o)),
            (a, o) => a.or(o),
        };
        if plan.key.as_ref().is_some_and(|k| k.filtered) && plan.cutoff_hz.is_none() {
            plan.cutoff_hz = Some(OPEN_CUTOFF_HZ);
        }
        let occlusion_db = if emitter.occlusion {
            regia_audio::gain_to_db(tuning.gain(plan.occlusion))
        } else {
            0.0
        };
        plan.volume_db = emitter.volume_db + regia_audio::gain_to_db(frame.gain).max(-100.0) + occlusion_db;
        plans.push(plan);
    }

    // Voices whose emitter is gone, out of range or changed stop; the rest update; new ones start.
    let ended: Vec<Entity> = state
        .voices
        .iter()
        .filter(|(entity, voice)| {
            !heard
                .iter()
                .zip(&plans)
                .any(|(h, plan)| h.entity == **entity && plan.key.as_ref() == Some(&voice.key))
        })
        .map(|(entity, _)| *entity)
        .collect();
    let ended: Vec<SoundInstanceId> = ended
        .iter()
        .filter_map(|entity| state.voices.remove(entity))
        .map(|voice| voice.id)
        .collect();
    let tween = if dt > 0.0 && dt <= MAX_MOTION_STEP {
        dt
    } else {
        0.0
    };
    let mut emitters_json = Vec::with_capacity(heard.len());
    let names: Vec<String> = heard
        .iter()
        .map(|h| crate::outliner::display_name(world, h.entity))
        .collect();
    let ViewportAudio {
        voices,
        played_once,
        started,
        stopped,
        ..
    } = state;
    crate::seq_tracks::with_output(world, |audio: &mut Audio| {
        for id in ended {
            audio.stop_voice(id, DECLICK_FADE);
            *stopped += 1;
        }
        for ((h, plan), name) in heard.iter().zip(plans).zip(names) {
            let mut error = plan.error.map(str::to_string);
            if let (Some(key), Some(asset)) = (plan.key.as_ref(), plan.asset.as_ref()) {
                if let Some(voice) = voices.get_mut(&h.entity) {
                    if !key.looping && !audio.voice_playing(voice.id) {
                        // A one-shot reached its end: it does not play again until the toggle
                        // turns on again or the emitter changes.
                        let id = voice.id;
                        voices.remove(&h.entity);
                        audio.stop_voice(id, DECLICK_FADE);
                        *stopped += 1;
                        played_once.insert(h.entity, key.clone());
                    } else {
                        if (voice.volume_db - plan.volume_db).abs() > 0.01 {
                            audio.set_voice_volume_db(voice.id, plan.volume_db, tween);
                            voice.volume_db = plan.volume_db;
                        }
                        if (voice.pan - plan.pan).abs() > 1.0e-3 {
                            audio.set_voice_pan(voice.id, plan.pan, tween);
                            voice.pan = plan.pan;
                        }
                        if (voice.pitch - plan.pitch).abs() > 1.0e-6 {
                            // Over the step: the pitch glides with the motion instead of stepping.
                            audio.set_voice_pitch(voice.id, plan.pitch, tween);
                            voice.pitch = plan.pitch;
                        }
                        if let (Some(hz), Some(last)) = (plan.cutoff_hz, voice.cutoff_hz)
                            && (hz - last).abs() > last * 0.01
                        {
                            audio.set_voice_lowpass(voice.id, hz, tween);
                            voice.cutoff_hz = Some(hz);
                        }
                        voice.occlusion = plan.occlusion;
                    }
                } else if played_once.get(&h.entity) == Some(key) {
                    error = Some("played".to_string());
                } else {
                    let params = PlaybackParams {
                        bus: Some(key.bus.clone().unwrap_or_else(|| "World".to_string())),
                        volume_db: plan.volume_db,
                        pitch: plan.pitch,
                        panning: Some(plan.pan),
                        loop_region: key.looping.then(|| {
                            asset.default_loop_region().unwrap_or(LoopRegion {
                                start_secs: 0.0,
                                end_secs: None,
                            })
                        }),
                        ..PlaybackParams::default()
                    };
                    let result = match plan.cutoff_hz {
                        Some(hz) if key.filtered => audio.start_asset_lowpass(asset, params, hz),
                        _ => audio.start_asset(asset, params),
                    };
                    match result {
                        Ok(id) => {
                            voices.insert(
                                h.entity,
                                LevelVoice {
                                    id,
                                    key: key.clone(),
                                    volume_db: plan.volume_db,
                                    pan: plan.pan,
                                    pitch: plan.pitch,
                                    cutoff_hz: plan.cutoff_hz.filter(|_| key.filtered),
                                    occlusion: plan.occlusion,
                                },
                            );
                            *started += 1;
                            if !key.looping {
                                played_once.remove(&h.entity);
                            }
                        }
                        Err(e) => error = Some(e.to_string()),
                    }
                }
            }
            emitters_json.push(json!({
                "entity": h.entity.to_bits(),
                "name": name,
                "sound": plan.key.as_ref().map(|k| k.sound.clone()),
                "position": h.position.to_array(),
                "distance": h.distance,
                "volume_db": plan.volume_db,
                "gain": plan.gain,
                "pan": plan.pan,
                "pitch": plan.pitch,
                "doppler": plan.doppler,
                "velocity": h.velocity.to_array(),
                "occlusion": plan.occlusion,
                "cutoff_hz": plan.cutoff_hz,
                "playing": voices.contains_key(&h.entity),
                "error": error,
            }));
        }
    });
    state.emitters_json = emitters_json;
}

/// The level audio's state as JSON (`editor.level_audio`'s result).
#[must_use]
pub fn state_json(world: &World) -> Value {
    let Some(state) = world.get_resource::<ViewportAudio>() else {
        return json!({
            "pane": null, "doppler": false, "clock": "frame", "listener": null,
            "voices": 0, "started": 0, "stopped": 0, "emitters": [],
        });
    };
    let doppler = state.pane.is_some_and(|pane| {
        world
            .get_resource::<ViewportLayout>()
            .is_some_and(|layout| layout.display(pane).level_doppler)
    });
    json!({
        "pane": state.pane,
        "doppler": doppler,
        "clock": state.clock.name(),
        "listener": state.listener.map(|l| json!({
            "position": l.position.to_array(),
            "forward": l.forward.to_array(),
            "velocity": l.velocity.to_array(),
        })),
        "voices": state.voices.len(),
        "started": state.started,
        "stopped": state.stopped,
        "emitters": state.emitters_json,
    })
}

/// `editor.level_audio`.
fn level_audio(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let clock = match params.get("clock") {
        None | Some(Value::Null) => None,
        Some(value) => Some(match value.as_str() {
            Some("frame") => LevelAudioClock::Frame,
            Some("manual") => LevelAudioClock::Manual,
            _ => {
                return Err(RpcError::invalid_params(
                    "`clock` must be \"frame\" or \"manual\"",
                ));
            }
        }),
    };
    let dt = match params.get("step") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_f64()
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                .ok_or_else(|| RpcError::invalid_params("`step` must be a number of seconds in 0..=1"))?
                as f32,
        ),
    };
    if let Some(clock) = clock {
        let mut state = world.get_resource_or_insert_with(ViewportAudio::default);
        state.clock = clock;
        state.last_frame = None;
    }
    if let Some(dt) = dt {
        step(world, dt);
    }
    Ok(state_json(world))
}

/// The methods of this module (`editor.level_audio`).
#[must_use]
pub fn methods() -> Vec<(regia_agent::schema::MethodSchema, crate::viewport_agent::Handler)> {
    use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
    vec![(
        MethodSchema {
            name: "editor.level_audio",
            tool: "level_audio",
            description: "The level's sound emitters heard in edit mode from a viewport pane's camera (ADR-12904): \
                editor.set_viewport { pane, level_audio, level_doppler } turns it on per pane. Lists the listener \
                pane, the listener and every autoplay emitter with its volume_db, gain, pan, pitch, doppler ratio, \
                velocity, occlusion amount and low-pass cutoff. clock manual stops the frame clock so only step \
                advances it (deterministic checks); clock frame gives it back. Emitter errors: no_sound, \
                unknown_sound, unknown_cue, empty_cue, out_of_range, voice_limit, played (a one-shot that \
                already played).",
            params: &[
                ParamSchema {
                    name: "clock",
                    kind: "string",
                    required: false,
                    description: "frame (default: every editor frame advances the level audio) or manual (only step does).",
                },
                ParamSchema {
                    name: "step",
                    kind: "number",
                    required: false,
                    description: "Advance the level audio by this many seconds (0-1) now, then report.",
                },
            ],
            result: "{ pane, doppler, clock, listener: { position, forward, velocity }, voices, started, stopped, \
                emitters: [{ entity, name, sound, position, distance, volume_db, gain, pan, pitch, doppler, velocity, \
                occlusion, cutoff_hz, playing, error }] }",
            mutating: false,
            permission: Permission::Read,
        },
        level_audio as crate::viewport_agent::Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewport::EditorCamera;
    use regia_audio::{AudioSettings, SoundClip};
    use regia_scene::prelude::{GlobalTransform, Transform};

    fn world_with_emitter(at: Vec3, emitter: AudioEmitter) -> (World, Entity) {
        let mut world = World::new();
        world.insert_resource(Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        }));
        let clip = SoundClip::new(vec![0.1; 48_000 * 2], 48_000).expect("clip");
        let mut sounds = SoundAssets::default();
        sounds.add("hum", SoundAsset::from_clip(&clip));
        world.insert_resource(sounds);
        world.insert_resource(ViewportLayout::default());
        // Eye at the origin looking down -Z.
        world.insert_resource(camera_at(Vec3::ZERO));
        let transform = Transform::from_translation(at);
        let entity = world
            .spawn((
                transform,
                GlobalTransform::IDENTITY.mul_transform(&transform),
                AudioEmitter {
                    sound_name: "hum".into(),
                    ..emitter
                },
            ))
            .id();
        (world, entity)
    }

    /// An editor camera whose eye is at `eye`, looking down -Z.
    fn camera_at(eye: Vec3) -> EditorCamera {
        let camera = EditorCamera {
            yaw: 0.0,
            pitch: 0.0,
            distance: 10.0,
            ..EditorCamera::default()
        };
        let offset = camera.eye() - camera.target;
        EditorCamera {
            target: eye - offset,
            ..camera
        }
    }

    fn set_pane(world: &mut World, level_audio: bool, level_doppler: bool) {
        let mut layout = world.resource_mut::<ViewportLayout>();
        let display = layout.display_mut(0);
        display.level_audio = level_audio;
        display.level_doppler = level_doppler;
    }

    fn emitter_json(world: &World) -> Value {
        state_json(world)["emitters"][0].clone()
    }

    /// VPD-11: with the pane toggle on, a positional emitter plays in edit mode and its pan and
    /// gain follow the camera; with it off nothing plays and the voice stops.
    #[test]
    fn level_audio_toggle_follows_the_camera() {
        let (mut world, _) = world_with_emitter(Vec3::new(5.0, 0.0, -5.0), AudioEmitter::default());
        step(&mut world, 0.0);
        assert_eq!(
            world.resource::<ViewportAudio>().voice_count(),
            0,
            "off by default"
        );

        set_pane(&mut world, true, false);
        step(&mut world, 0.0);
        let out = emitter_json(&world);
        assert_eq!(state_json(&world)["pane"], json!(0), "{out}");
        assert_eq!(out["playing"], json!(true), "{out}");
        let right = out["pan"].as_f64().expect("pan");
        let near_gain = out["gain"].as_f64().expect("gain");
        assert!(right > 0.2, "an emitter ahead-right pans right: {out}");

        // Move the camera past the emitter (it is now behind-left of the eye facing -Z).
        world.insert_resource(camera_at(Vec3::new(20.0, 0.0, -30.0)));
        step(&mut world, 0.0);
        let out = emitter_json(&world);
        assert!(
            out["pan"].as_f64().expect("pan") < -0.2,
            "the pan follows the camera: {out}"
        );
        assert!(
            out["gain"].as_f64().expect("gain") < near_gain,
            "farther is quieter: {out}"
        );
        assert_eq!(
            world.resource::<ViewportAudio>().counts(),
            (1, 0),
            "one voice plays on"
        );

        // Out of range: the voice stops.
        world.insert_resource(camera_at(Vec3::new(500.0, 0.0, 0.0)));
        step(&mut world, 0.0);
        assert_eq!(emitter_json(&world)["error"], json!("out_of_range"));
        assert_eq!(world.resource::<ViewportAudio>().voice_count(), 0);

        // Toggle off: nothing plays.
        world.insert_resource(camera_at(Vec3::ZERO));
        step(&mut world, 0.0);
        assert_eq!(world.resource::<ViewportAudio>().voice_count(), 1);
        set_pane(&mut world, false, false);
        step(&mut world, 0.0);
        assert_eq!(world.resource::<ViewportAudio>().voice_count(), 0, "toggled off");
        assert_eq!(state_json(&world)["pane"], Value::Null);
        assert_eq!(world.resource::<ViewportAudio>().counts(), (2, 2));
    }

    /// VPD-11: Play stops the level voices; the toggle is view state, off the undo stack.
    #[test]
    fn play_in_editor_silences_level_audio() {
        let (mut world, _) = world_with_emitter(Vec3::new(0.0, 0.0, -5.0), AudioEmitter::default());
        set_pane(&mut world, true, false);
        step(&mut world, 0.0);
        assert_eq!(world.resource::<ViewportAudio>().voice_count(), 1);
        world.insert_resource(crate::pie::PieStatus {
            mode: Some(crate::pie::PlayMode::Playing),
            ..crate::pie::PieStatus::default()
        });
        step(&mut world, 0.0);
        assert_eq!(
            world.resource::<ViewportAudio>().voice_count(),
            0,
            "Play silences it"
        );
    }

    /// SEQ-11: with the pane's Doppler on, a camera moving toward an emitter raises its pitch and
    /// moving away lowers it, by the emitter's own doppler_factor; off, the pitch stays put.
    #[test]
    fn level_audio_doppler_shifts_pitch_with_camera_motion() {
        let emitter = AudioEmitter {
            doppler_factor: 1.0,
            max_distance: 500.0,
            ..AudioEmitter::default()
        };
        let (mut world, _) = world_with_emitter(Vec3::new(0.0, 0.0, -100.0), emitter);
        set_pane(&mut world, true, true);
        step(&mut world, 0.1);
        // 2 m toward it in 0.1 s: 20 m/s closing.
        world.insert_resource(camera_at(Vec3::new(0.0, 0.0, -2.0)));
        step(&mut world, 0.1);
        let out = emitter_json(&world);
        let pitch = out["pitch"].as_f64().expect("pitch");
        let c = f64::from(regia_audio::SPEED_OF_SOUND);
        let expected = (c + 20.0) / c;
        assert!(
            (pitch - expected).abs() < 0.005,
            "approach raises the pitch ({expected}): {out}"
        );
        let listener = &state_json(&world)["listener"]["velocity"];
        assert!(
            (listener[2].as_f64().expect("v") + 20.0).abs() < 1e-3,
            "{listener}"
        );

        // Away: lower.
        world.insert_resource(camera_at(Vec3::new(0.0, 0.0, 0.0)));
        step(&mut world, 0.1);
        assert!(emitter_json(&world)["pitch"].as_f64().expect("pitch") < 0.99);

        // A snap faster than the cut speed hears no shift.
        world.insert_resource(camera_at(Vec3::new(0.0, 0.0, -90.0)));
        step(&mut world, 0.01);
        let out = emitter_json(&world);
        assert!(
            (out["pitch"].as_f64().expect("pitch") - 1.0).abs() < 1e-6,
            "{out}"
        );

        // Doppler off: no shift for the same motion.
        set_pane(&mut world, true, false);
        world.insert_resource(camera_at(Vec3::new(0.0, 0.0, -88.0)));
        step(&mut world, 0.1);
        let out = emitter_json(&world);
        assert!(
            (out["pitch"].as_f64().expect("pitch") - 1.0).abs() < 1e-6,
            "{out}"
        );
    }

    /// SEQ-11: an emitter moving toward the still camera raises its pitch (its motion over the
    /// step), as in the game.
    #[test]
    fn level_audio_doppler_hears_a_moving_emitter() {
        let emitter = AudioEmitter {
            doppler_factor: 1.0,
            max_distance: 500.0,
            ..AudioEmitter::default()
        };
        let (mut world, entity) = world_with_emitter(Vec3::new(0.0, 0.0, -100.0), emitter);
        set_pane(&mut world, true, true);
        step(&mut world, 0.1);
        let moved = Transform::from_translation(Vec3::new(0.0, 0.0, -98.0));
        world
            .entity_mut(entity)
            .insert((moved, GlobalTransform::IDENTITY.mul_transform(&moved)));
        step(&mut world, 0.1);
        let out = emitter_json(&world);
        let c = f64::from(regia_audio::SPEED_OF_SOUND);
        let expected = c / (c - 20.0);
        assert!(
            (out["pitch"].as_f64().expect("pitch") - expected).abs() < 0.005,
            "{out}"
        );
    }

    /// SEQ-11: a collider between the camera and an occluding emitter muffles and quietens it,
    /// like the game; with occlusion off on the emitter it does not.
    #[test]
    fn level_audio_occludes_behind_a_collider() {
        let (mut world, _) = world_with_emitter(Vec3::new(0.0, 0.0, -10.0), AudioEmitter::default());
        set_pane(&mut world, true, false);
        step(&mut world, 0.0);
        let clear = emitter_json(&world);
        assert_eq!(clear["occlusion"], json!(0.0), "{clear}");
        let wall = Transform::from_translation(Vec3::new(0.0, 0.0, -5.0));
        world.spawn((
            wall,
            GlobalTransform::IDENTITY.mul_transform(&wall),
            regia_physics::Collider {
                shape: regia_physics::ColliderShape::Box {
                    half_extents: Vec3::new(4.0, 4.0, 0.25),
                },
                ..regia_physics::Collider::default()
            },
        ));
        step(&mut world, 0.0);
        let out = emitter_json(&world);
        let amount = out["occlusion"].as_f64().expect("occlusion");
        assert!(amount > 0.0, "the wall occludes: {out}");
        assert!(
            out["volume_db"].as_f64().expect("db") < clear["volume_db"].as_f64().expect("db"),
            "quieter: {out}"
        );
        assert!(
            out["cutoff_hz"].as_f64().expect("cutoff") < clear["cutoff_hz"].as_f64().expect("cutoff"),
            "muffled: {out}"
        );
    }

    /// The listener pane: the active pane with its toggle on, else the first shown pane with it on.
    #[test]
    fn the_listener_pane_prefers_the_active_shown_pane() {
        let mut layout = ViewportLayout::default();
        assert_eq!(listener_pane(&layout), None);
        layout.quad = true;
        layout.display_mut(2).level_audio = true;
        assert_eq!(listener_pane(&layout), Some(2));
        layout.display_mut(1).level_audio = true;
        assert_eq!(listener_pane(&layout), Some(1));
        layout.active = 2;
        assert_eq!(listener_pane(&layout), Some(2));
        layout.quad = false;
        layout.active = 0;
        assert_eq!(listener_pane(&layout), None, "pane 0 alone is shown and off");
    }
}
