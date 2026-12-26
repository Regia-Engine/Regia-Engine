// SPDX-License-Identifier: MPL-2.0
//! ECS plugin and runtime for multirotor audio (ADR-15930).
//!
//! Put [`RotorAudio`] and [`RotorAudioInputs`] on any entity with a `Transform` and add
//! [`RotorAudioPlugin`] (alongside [`AudioPlugin`](crate::AudioPlugin)). Each fixed step
//! [`rotor_audio_step`] advances the pure [`RotorAudioModel`]; each frame [`rotor_audio_apply`]
//! ranks entities against the nearest listener under [`RotorAudioBudget`] and drives each active
//! entity's spatialized procedural voice on its [`AudioEmitter`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_scene::layers::LayerParked;
use regia_scene::{GlobalTransform, Transform};

use super::{RotorAudioConfig, RotorAudioInputs, RotorAudioModel, RotorSynthShared, RotorVoiceCpuStats};
use crate::audio::Audio;
use crate::plugin::pose;
use crate::spatial::AudioEmitter;
use crate::voices::SoundInstanceId;

/// Fade used when a multirotor voice stops due to budget eviction, despawn, or config rebuild.
const ROTOR_STOP_FADE: Duration = Duration::from_millis(60);

/// Default emitter settings for a multirotor body.
#[must_use]
pub fn default_rotor_emitter() -> AudioEmitter {
    AudioEmitter {
        autoplay: false,
        looping: true,
        min_distance: 3.0,
        max_distance: 500.0,
        doppler_factor: 1.0,
        ..AudioEmitter::default()
    }
}

/// Attaches a multirotor synthesizer to an entity.
///
/// Pair with [`RotorAudioInputs`] (populated by a flight controller or gameplay) and an
/// [`AudioEmitter`] (inserted automatically via `#[require]` if absent).
#[derive(Component, Clone, Debug, PartialEq)]
#[require(AudioEmitter = default_rotor_emitter(), RotorAudioInputs)]
pub struct RotorAudio {
    /// Multirotor sound configuration.
    pub config: RotorAudioConfig,
}

impl RotorAudio {
    /// Standard quadcopter preset.
    #[must_use]
    pub fn quadcopter() -> Self {
        Self {
            config: RotorAudioConfig::quadcopter(),
        }
    }

    /// Six-rotor hexacopter preset.
    #[must_use]
    pub fn hexacopter() -> Self {
        Self {
            config: RotorAudioConfig::hexacopter(),
        }
    }

    /// High-speed jet-boosted multirotor preset.
    #[must_use]
    pub fn boosted_drone() -> Self {
        Self {
            config: RotorAudioConfig::boosted_drone(),
        }
    }
}

/// Voice budget for multirotor entities.
#[derive(Resource, Reflect, Clone, Copy, Debug, PartialEq)]
#[reflect(Resource)]
pub struct RotorAudioBudget {
    /// Maximum number of nearest multirotor entities with active voices.
    pub max_voices: usize,
    /// Entities beyond this distance from every listener are silenced, meters.
    pub max_distance: f32,
}

impl Default for RotorAudioBudget {
    fn default() -> Self {
        Self {
            max_voices: 8,
            max_distance: 500.0,
        }
    }
}

/// Live runtime state of one multirotor audio entity.
pub struct RotorAudioState {
    /// Parameter synthesis model.
    pub model: RotorAudioModel,
    /// Last inputs stepped.
    pub inputs: RotorAudioInputs,
    /// Active emitter voice id, if playing.
    pub voice: Option<SoundInstanceId>,
    /// Shared lock-free control & CPU stats channel to the audio thread.
    pub shared: Option<Arc<RotorSynthShared>>,
    /// Whether this entity is active under the current voice budget.
    pub active: bool,
    /// Distance to the nearest listener, meters.
    pub distance: f32,
    /// Voices started since creation.
    pub voices_started: u64,
    /// Voices stopped since creation.
    pub voices_stopped: u64,
    /// Problem description if a voice failed to start.
    pub problem: Option<String>,
    /// True when `rotor_audio_step` stepped this entity since the last apply pass.
    stepped_in_fixed: bool,
}

impl RotorAudioState {
    fn new(config: RotorAudioConfig) -> Result<Self, String> {
        let model = RotorAudioModel::new(config).map_err(|e| e.to_string())?;
        Ok(Self {
            model,
            inputs: RotorAudioInputs::default(),
            voice: None,
            shared: None,
            active: false,
            distance: f32::INFINITY,
            voices_started: 0,
            voices_stopped: 0,
            problem: None,
            stepped_in_fixed: false,
        })
    }

    /// Live per-voice CPU telemetry, if a voice has been created.
    #[must_use]
    pub fn cpu_stats(&self) -> RotorVoiceCpuStats {
        self.shared
            .as_ref()
            .map_or_else(RotorVoiceCpuStats::default, |s| s.cpu_stats())
    }
}

/// Runtime registry of every multirotor audio entity (ordered by `Entity` for deterministic digests).
#[derive(Resource, Default)]
pub struct RotorAudioRuntime {
    /// Active multirotor states by entity.
    pub drones: BTreeMap<Entity, RotorAudioState>,
    /// Rejected configurations by entity.
    pub rejected: BTreeMap<Entity, String>,
    /// Voices retired by config rebuilds, stopped during the next apply pass.
    retired: Vec<SoundInstanceId>,
    /// Scratch buffer for distance ranking (reused across frames).
    ranking: Vec<(f32, Entity)>,
    /// Scratch buffer for world positions of live entities.
    positions: BTreeMap<Entity, Vec3>,
    /// Last seen `Audio::output_generation()` so suspend/rebuild restarts voices cleanly.
    output_generation: u64,
}

impl RotorAudioRuntime {
    /// Counts `(active, silent)` multirotor entities.
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        let mut counts = (0, 0);
        for state in self.drones.values() {
            if state.active {
                counts.0 += 1;
            } else {
                counts.1 += 1;
            }
        }
        counts
    }

    /// Deterministic FNV-1a digest over every multirotor entity's parameter digest.
    #[must_use]
    pub fn digest(&self) -> u64 {
        let mut h = 0xCBF2_9CE4_8422_2325_u64;
        for (entity, state) in &self.drones {
            for byte in entity
                .to_bits()
                .to_le_bytes()
                .into_iter()
                .chain(state.model.parameter_digest().to_le_bytes())
            {
                h = (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3);
            }
        }
        h
    }

    fn ensure_state(&mut self, entity: Entity, config: &RotorAudioConfig, changed: bool) -> bool {
        let rebuild = changed || !self.drones.contains_key(&entity);
        if !rebuild {
            return true;
        }
        if !changed && self.rejected.contains_key(&entity) {
            return false;
        }
        match RotorAudioState::new(config.clone()) {
            Ok(state) => {
                if let Some(old) = self.drones.remove(&entity)
                    && let Some(voice) = old.voice
                {
                    self.retired.push(voice);
                }
                self.rejected.remove(&entity);
                self.drones.insert(entity, state);
                true
            }
            Err(error) => {
                tracing::warn!(target: "regia_audio", "rotor audio {entity:?} rejected: {error}");
                if let Some(old) = self.drones.remove(&entity)
                    && let Some(voice) = old.voice
                {
                    self.retired.push(voice);
                }
                self.rejected.insert(entity, error);
                false
            }
        }
    }
}

/// Registers multirotor audio systems (`FixedUpdate` step + `PostUpdate` emitter apply).
#[derive(Default)]
pub struct RotorAudioPlugin;

impl Plugin for RotorAudioPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<RotorAudioRuntime>()
            .init_resource::<RotorAudioBudget>()
            .register_type::<RotorAudioBudget>()
            .register_type::<RotorAudioInputs>()
            .add_systems(FixedUpdate, rotor_audio_step)
            .add_systems(
                PostUpdate,
                rotor_audio_apply
                    .after(PostUpdateSet::TransformPropagate)
                    .before(PostUpdateSet::AudioSync),
            );
    }
}

type StepQuery<'w, 's> =
    Query<'w, 's, (Entity, Ref<'static, RotorAudio>, &'static RotorAudioInputs), Without<LayerParked>>;

type ApplyQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Ref<'static, RotorAudio>,
        Option<&'static RotorAudioInputs>,
        Option<&'static AudioEmitter>,
        Option<&'static GlobalTransform>,
        Option<&'static Transform>,
    ),
    Without<LayerParked>,
>;

/// `FixedUpdate` system: steps every multirotor's parameter model by the fixed time step.
pub fn rotor_audio_step(
    fixed: Option<Res<FixedTime>>,
    runtime: Option<ResMut<RotorAudioRuntime>>,
    drones: StepQuery,
) {
    let (Some(fixed), Some(mut runtime)) = (fixed, runtime) else {
        return;
    };
    let _span = tracing::debug_span!("rotor_audio_step").entered();
    let dt = fixed.step().as_secs_f32();
    let runtime = &mut *runtime;
    for (entity, rotor_audio, inputs) in &drones {
        if !runtime.ensure_state(entity, &rotor_audio.config, rotor_audio.is_changed()) {
            continue;
        }
        if let Some(state) = runtime.drones.get_mut(&entity) {
            state.inputs = *inputs;
            state.model.step(inputs, dt);
            state.stepped_in_fixed = true;
        }
    }
}

/// `PostUpdate` system (before `AudioSync`): enforces [`RotorAudioBudget`], pushes synthesized
/// parameters to each active voice, and starts/stops spatialized voices on the entity's emitter.
pub fn rotor_audio_apply(
    time: Option<Res<Time>>,
    audio: Option<ResMut<Audio>>,
    runtime: Option<ResMut<RotorAudioRuntime>>,
    budget: Option<Res<RotorAudioBudget>>,
    drones: ApplyQuery,
) {
    let (Some(mut audio), Some(mut runtime)) = (audio, runtime) else {
        return;
    };
    let _span = tracing::debug_span!("rotor_audio_apply").entered();
    let dt = time.as_deref().map_or(1.0 / 60.0, Time::delta_secs);
    let budget = budget.as_deref().copied().unwrap_or_default();
    let runtime = &mut *runtime;

    // Stop voices retired by configuration rebuilds.
    for voice in runtime.retired.drain(..) {
        audio.stop_voice(voice, ROTOR_STOP_FADE);
    }

    // Track mixer rebuilds (output suspend/resume or bus layout change).
    let generation = audio.output_generation();
    if generation != runtime.output_generation {
        runtime.output_generation = generation;
        for state in runtime.drones.values_mut() {
            state.voice = None;
        }
    }

    // Collect live entities and step any that did not run inside `FixedUpdate` this frame.
    runtime.positions.clear();
    for (entity, rotor_audio, inputs, _emitter, global, local) in &drones {
        let (position, _) = pose(global, local);
        runtime.positions.insert(entity, position);
        if !runtime.ensure_state(entity, &rotor_audio.config, rotor_audio.is_changed()) {
            continue;
        }
        if let Some(state) = runtime.drones.get_mut(&entity) {
            if !state.stepped_in_fixed {
                let drive = inputs.copied().unwrap_or_default();
                state.inputs = drive;
                state.model.step(&drive, dt);
            }
            state.stepped_in_fixed = false;
        }
    }

    // Clean up despawned, parked, or component-removed entities.
    let gone: Vec<Entity> = runtime
        .drones
        .keys()
        .copied()
        .filter(|e| !runtime.positions.contains_key(e))
        .collect();
    for entity in gone {
        if let Some(state) = runtime.drones.remove(&entity)
            && let Some(voice) = state.voice
        {
            audio.stop_voice(voice, ROTOR_STOP_FADE);
        }
    }
    runtime.rejected.retain(|e, _| runtime.positions.contains_key(e));

    // Rank entities by distance to nearest listener (ties broken deterministically by Entity).
    runtime.ranking.clear();
    let listeners = audio.listeners();
    for (&entity, state) in &mut runtime.drones {
        let pos = runtime.positions.get(&entity).copied().unwrap_or(Vec3::ZERO);
        let dist = if listeners.is_empty() {
            pos.length()
        } else {
            listeners
                .iter()
                .map(|(_, listener)| listener.position.distance(pos))
                .fold(f32::INFINITY, f32::min)
        };
        state.distance = dist;
        runtime.ranking.push((dist, entity));
    }
    runtime
        .ranking
        .sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let max_dist = budget.max_distance.max(0.0);
    let mut granted = 0usize;
    for &(dist, entity) in &runtime.ranking {
        let Some(state) = runtime.drones.get_mut(&entity) else {
            continue;
        };
        let within_budget = granted < budget.max_voices && dist <= max_dist;
        state.active = within_budget;
        if within_budget {
            granted += 1;
        }
    }

    // Apply budget decisions and push synthesized parameters into live voices.
    let output_rate = audio.output_sample_rate();
    let default_emitter = default_rotor_emitter();
    for (&entity, state) in &mut runtime.drones {
        if let Some(id) = state.voice
            && !audio.voice_alive(id)
        {
            state.voice = None;
        }

        if !state.active {
            if let Some(id) = state.voice.take() {
                audio.stop_voice(id, ROTOR_STOP_FADE);
                state.voices_stopped += 1;
            }
            continue;
        }

        let emitter = drones
            .get(entity)
            .ok()
            .and_then(|(_, _, _, e, _, _)| e)
            .unwrap_or(&default_emitter);

        let shared = state.shared.get_or_insert_with(|| {
            RotorSynthShared::new(state.model.config(), state.model.params(), output_rate)
        });
        shared.publish(state.model.params());

        if state.voice.is_none() {
            match audio.start_rotor_emitter(entity, emitter, Arc::clone(shared), emitter.volume_db) {
                Ok(id) => {
                    state.voice = Some(id);
                    state.voices_started += 1;
                    state.problem = None;
                }
                Err(error) => {
                    state.problem = Some(error.to_string());
                    tracing::debug!(target: "regia_audio", "rotor voice for {entity:?} did not start: {error}");
                }
            }
        } else if let Some(id) = state.voice {
            audio.set_emitter_voice_layer(id, emitter.volume_db, 1.0);
        }
    }
}
