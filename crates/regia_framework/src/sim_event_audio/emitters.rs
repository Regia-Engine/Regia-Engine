// SPDX-License-Identifier: MPL-2.0
//! ECS components and fixed-step systems for fire sound emitters and cooling-metal tick emitters
//! (ADR-15931).

use std::collections::BTreeSet;

use regia_app::FixedTime;
use regia_audio::sim_sounds::{
    CoolingTickModel, CoolingTickSpec, FireSoundModel, FireSoundSpec, SimEventAudioBank, SimEventKind,
    SimEventRecord,
};
use regia_audio::{Audio, CueAssets, SoundAssets};
use regia_core::math::Vec3;
use regia_ecs::ecs::system::SystemParam;
use regia_ecs::prelude::*;
use regia_physics::Velocity;
use regia_scene::weather::SceneWind;
use regia_scene::wind_field::WindField;
use regia_scene::{GlobalTransform, Transform};
use regia_vfx::format::VfxParamValue;
use regia_vfx::{FireLights, VfxScene};
use serde::{Deserialize, Serialize};

use crate::camera_body::CameraBody;
use crate::effect_input_drive::EffectInputDrive;

use super::SimEventAudioState;

/// How a [`FireSoundEmitter`] binds its fire size and air speed to VFX or simulation parameters.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum FireVfxBinding {
    /// Reads `fire_size_m` and `airspeed_m_s` directly from [`FireSoundEmitter`] (optionally
    /// adding world wind/velocity when `use_world_airspeed` is true).
    #[default]
    Manual,
    /// Binds to a live [`VfxScene`] instance by id (reads flame emitter size, `fire_envelope`,
    /// `scale`, `intensity`, origin, and velocity, plus local wind).
    VfxInstance {
        /// Instance id returned by `VfxScene::spawn`.
        instance_id: u64,
        /// Scale multiplier converting the VFX instance's effective flame size into metres.
        size_scale: f32,
    },
    /// Binds to named float parameters on the entity's [`EffectInputDrive`] (`.vfx.ron` v9).
    EffectInputs {
        /// Float input name carrying fire size in metres (for example `"fire_size"`).
        size_input: String,
        /// Optional float input name carrying air speed in m/s. When `None` or missing, air speed
        /// is derived from `(entity_velocity - local_wind).length()`.
        airspeed_input: Option<String>,
    },
    /// Binds to an entry in [`FireLights`] by index (reads live intensity, radius, and position,
    /// plus local wind).
    FireLight {
        /// Index in `FireLights::fires()`.
        index: usize,
        /// Fire-light radius (metres) corresponding to `1.0` m of acoustic fire size.
        radius_to_size: f32,
    },
}

/// Entity component driving a fire sound emitter whose roar level, pitch, and crackle density
/// follow fire size and air speed across the fire.
#[derive(Component, Clone, Debug, PartialEq)]
pub struct FireSoundEmitter {
    /// Acoustic law and data-driven cue/sound names.
    pub spec: FireSoundSpec,
    /// How size and airspeed bind to VFX fire parameters (default [`FireVfxBinding::Manual`]).
    pub binding: FireVfxBinding,
    /// Manual or resolved fire size, metres. Updated from VFX bindings every fixed step.
    pub fire_size_m: f32,
    /// Manual or resolved air speed across the fire, m/s. Updated from bindings / wind every step.
    pub airspeed_m_s: f32,
    /// When true under [`FireVfxBinding::Manual`], derives `airspeed_m_s` from entity velocity
    /// minus local wind (`WindField`, `SceneWind`, `VfxScene`, and `CameraBody`).
    pub use_world_airspeed: bool,
    /// Deterministic seed for crackle timing and cue variation.
    pub seed: u64,
    /// Enables or disables this emitter.
    pub enabled: bool,
}

impl Default for FireSoundEmitter {
    fn default() -> Self {
        Self {
            spec: FireSoundSpec::default(),
            binding: FireVfxBinding::Manual,
            fire_size_m: 1.0,
            airspeed_m_s: 0.0,
            use_world_airspeed: false,
            seed: 1,
            enabled: true,
        }
    }
}

/// Entity component driving a cooling-metal tick emitter whose tick rate and pitch fall as
/// temperature decays exponentially with a time constant, stopping when cool.
#[derive(Component, Clone, Debug, PartialEq)]
pub struct CoolingTickEmitter {
    /// Acoustic and thermal cooling specification (time constant, thresholds, cue name).
    pub spec: CoolingTickSpec,
    /// Current metal temperature, °C. Updated every fixed step when `auto_cool` is true.
    pub temperature_c: f32,
    /// When true, applies exponential Newton cooling each fixed step; when false, reads
    /// externally updated `temperature_c`.
    pub auto_cool: bool,
    /// Deterministic seed for Poisson tick timing and cue variation.
    pub seed: u64,
    /// Enables or disables this emitter.
    pub enabled: bool,
}

impl Default for CoolingTickEmitter {
    fn default() -> Self {
        Self {
            spec: CoolingTickSpec::default(),
            temperature_c: 500.0,
            auto_cool: true,
            seed: 1,
            enabled: true,
        }
    }
}

/// Samples the world air velocity at `position` from the highest-fidelity active wind source
/// (`WindField`, then `SceneWind`, then `VfxScene::wind()`), plus any `CameraBody` wake gust.
#[must_use]
pub fn local_wind_at(
    position: Vec3,
    wind_field: Option<&WindField>,
    scene_wind: Option<&SceneWind>,
    vfx_scene: Option<&VfxScene>,
    camera_body: Option<&CameraBody>,
) -> Vec3 {
    let base = if let Some(field) = wind_field {
        Vec3::from_array(field.sample(position.to_array(), field.tick).velocity)
    } else if let Some(scene) = scene_wind {
        Vec3::from_array(scene.velocity3())
    } else if let Some(vfx) = vfx_scene {
        vfx.wind()
    } else {
        Vec3::ZERO
    };
    let wake = camera_body.map_or(Vec3::ZERO, |body| body.wake_at(position).gust);
    let total = base + wake;
    if total.is_finite() { total } else { Vec3::ZERO }
}

/// Borrowed world inputs used by [`resolve_fire_parameters`].
#[derive(Clone, Copy, Default)]
pub struct FireResolveWorld<'a> {
    /// Optional per-entity `.vfx.ron` v9 named effect input state.
    pub input_drive: Option<&'a EffectInputDrive>,
    /// Optional VFX scene containing live effect instances.
    pub vfx_scene: Option<&'a VfxScene>,
    /// Optional scene fire lights resource.
    pub fire_lights: Option<&'a FireLights>,
    /// Optional full 3D wind field.
    pub wind_field: Option<&'a WindField>,
    /// Optional global scene wind.
    pub scene_wind: Option<&'a SceneWind>,
    /// Optional physical camera body wake.
    pub camera_body: Option<&'a CameraBody>,
}

/// Resolves `(world_position, fire_size_m, airspeed_m_s)` for one [`FireSoundEmitter`] against
/// optional VFX and wind resources.
#[must_use]
pub fn resolve_fire_parameters(
    emitter: &FireSoundEmitter,
    entity_position: Vec3,
    entity_velocity: Vec3,
    world: &FireResolveWorld<'_>,
) -> (Vec3, f32, f32) {
    match &emitter.binding {
        FireVfxBinding::Manual => {
            let airspeed = if emitter.use_world_airspeed {
                let wind = local_wind_at(
                    entity_position,
                    world.wind_field,
                    world.scene_wind,
                    world.vfx_scene,
                    world.camera_body,
                );
                (entity_velocity - wind).length()
            } else {
                emitter.airspeed_m_s
            };
            (entity_position, emitter.fire_size_m, airspeed)
        }
        FireVfxBinding::VfxInstance {
            instance_id,
            size_scale,
        } => {
            let scale_mult = if size_scale.is_finite() && *size_scale >= 0.0 {
                *size_scale
            } else {
                1.0
            };
            let Some(vfx) = world.vfx_scene else {
                return (entity_position, 0.0, 0.0);
            };
            let Some(inst) = vfx.instance(*instance_id) else {
                return (entity_position, 0.0, 0.0);
            };
            if inst.is_dead() || !inst.is_active() {
                return (inst.origin(), 0.0, 0.0);
            }
            let def = vfx.library().def(inst.def_index());
            let flame_emitter = def
                .emitters
                .iter()
                .find(|e| {
                    let lower = e.name.to_ascii_lowercase();
                    lower.contains("flame") || lower.contains("fire")
                })
                .or_else(|| def.emitters.first());
            let base_size = flame_emitter.map_or(1.0, |e| {
                let mean = 0.5 * (e.init.size.min + e.init.size.max);
                let env = regia_vfx::scene::fire_envelope(e, inst.age() - e.delay);
                mean.max(0.0) * env.max(0.0)
            });
            let pos = inst.origin();
            let size_m = base_size * inst.scale().max(0.0) * inst.intensity().max(0.0) * scale_mult;
            let wind = local_wind_at(
                pos,
                world.wind_field,
                world.scene_wind,
                Some(vfx),
                world.camera_body,
            );
            let vel = if inst.velocity().length_squared() > 0.0 {
                inst.velocity()
            } else {
                entity_velocity
            };
            let airspeed = (vel - wind).length();
            (pos, size_m, airspeed)
        }
        FireVfxBinding::EffectInputs {
            size_input,
            airspeed_input,
        } => {
            let size_m = world
                .input_drive
                .and_then(|drive| drive.state.resolved(size_input))
                .and_then(|v| match v {
                    VfxParamValue::Float(x) => Some(x),
                    _ => None,
                })
                .unwrap_or(emitter.fire_size_m);
            let airspeed = airspeed_input
                .as_deref()
                .and_then(|name| world.input_drive.and_then(|drive| drive.state.resolved(name)))
                .and_then(|v| match v {
                    VfxParamValue::Float(x) => Some(x),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    let wind = local_wind_at(
                        entity_position,
                        world.wind_field,
                        world.scene_wind,
                        world.vfx_scene,
                        world.camera_body,
                    );
                    (entity_velocity - wind).length()
                });
            (entity_position, size_m, airspeed)
        }
        FireVfxBinding::FireLight {
            index,
            radius_to_size,
        } => {
            let Some(lights) = world.fire_lights else {
                return (entity_position, 0.0, 0.0);
            };
            let Some(fire) = lights.fires().get(*index) else {
                return (entity_position, 0.0, 0.0);
            };
            let Some(age) = lights.frame().checked_sub(fire.start_frame) else {
                return (fire.position, 0.0, 0.0);
            };
            let sample = fire.light.sample(age);
            if sample.intensity <= 0.0 || fire.radius <= 0.0 {
                return (fire.position, 0.0, 0.0);
            }
            let norm = if radius_to_size.is_finite() && *radius_to_size > 0.1 {
                *radius_to_size
            } else {
                10.0
            };
            let size_m = (fire.radius / norm) * sample.intensity.sqrt();
            let wind = local_wind_at(
                fire.position,
                world.wind_field,
                world.scene_wind,
                world.vfx_scene,
                world.camera_body,
            );
            let airspeed = (entity_velocity - wind).length();
            (fire.position, size_m, airspeed)
        }
    }
}

/// Shared audio and environment resources for fire sound stepping.
#[derive(SystemParam)]
pub struct FireAudioEnv<'w> {
    fixed: Option<Res<'w, FixedTime>>,
    bank: Option<Res<'w, SimEventAudioBank>>,
    audio: Option<ResMut<'w, Audio>>,
    cues: Option<Res<'w, CueAssets>>,
    sounds: Option<Res<'w, SoundAssets>>,
    vfx_scene: Option<Res<'w, VfxScene>>,
    fire_lights: Option<Res<'w, FireLights>>,
    wind_field: Option<Res<'w, WindField>>,
    scene_wind: Option<Res<'w, SceneWind>>,
    camera_body: Option<Res<'w, CameraBody>>,
}

/// Query tuple for [`step_fire_sound_emitters`].
type FireEmitterRow<'a> = (
    Entity,
    &'a mut FireSoundEmitter,
    Option<&'a GlobalTransform>,
    Option<&'a Transform>,
    Option<&'a Velocity>,
    Option<&'a EffectInputDrive>,
);

/// `FixedUpdate` system: binds every [`FireSoundEmitter`] to its VFX/wind inputs, updates its
/// roar loop level and pitch, and plays deterministic crackle cues.
pub fn step_fire_sound_emitters(
    mut env: FireAudioEnv<'_>,
    mut state: ResMut<SimEventAudioState>,
    mut emitters: Query<FireEmitterRow<'_>>,
) {
    let _span = tracing::debug_span!(target: "regia_framework", "sim_fire_sound_emitters").entered();
    let dt = fixed_dt_secs(env.fixed.as_deref());
    let step = state.step;
    let enabled_global = env.bank.as_deref().is_none_or(|b| b.enabled);

    let mut order: Vec<Entity> = emitters.iter().map(|(e, ..)| e).collect();
    order.sort_unstable_by_key(|e| e.to_bits());
    let alive: BTreeSet<Entity> = order.iter().copied().collect();

    // Stop roar voices of despawned fire emitters.
    let stale: Vec<Entity> = state
        .fire_models
        .keys()
        .copied()
        .filter(|e| !alive.contains(e))
        .collect();
    for entity in stale {
        if let Some(mut model) = state.fire_models.remove(&entity)
            && let Some(audio) = env.audio.as_deref_mut()
        {
            model.stop_roar(audio);
        }
        state.fire_prev_pos.remove(&entity);
    }

    for entity in order {
        let Ok((_, mut emitter, global, local, velocity, drive)) = emitters.get_mut(entity) else {
            continue;
        };
        let entity_pos = world_position(global, local);
        let prev = state.fire_prev_pos.insert(entity, (entity_pos, step));
        let derived_vel = prev
            .and_then(|(p, s)| {
                (step > s && dt > 0.0).then(|| (entity_pos - p) / ((step - s) as f32 * dt as f32))
            })
            .unwrap_or(Vec3::ZERO);
        let entity_vel = velocity
            .map(|v| v.linear)
            .filter(|v| v.length_squared() > 0.0)
            .unwrap_or(derived_vel);

        let world = FireResolveWorld {
            input_drive: drive,
            vfx_scene: env.vfx_scene.as_deref(),
            fire_lights: env.fire_lights.as_deref(),
            wind_field: env.wind_field.as_deref(),
            scene_wind: env.scene_wind.as_deref(),
            camera_body: env.camera_body.as_deref(),
        };
        let (position, fire_size_m, airspeed_m_s) =
            resolve_fire_parameters(&emitter, entity_pos, entity_vel, &world);
        emitter.fire_size_m = fire_size_m;
        emitter.airspeed_m_s = airspeed_m_s;

        let active_size = if enabled_global && emitter.enabled {
            fire_size_m
        } else {
            0.0
        };
        let seed = emitter.seed;
        let spec = emitter.spec.clone();
        let model = state
            .fire_models
            .entry(entity)
            .or_insert_with(|| FireSoundModel::new(spec.clone(), seed));
        if model.spec() != &spec {
            model.set_spec(spec.clone());
        }

        let (output, started_crackles) = if let Some(audio) = env.audio.as_deref_mut() {
            match model.step_audio(
                audio,
                env.cues.as_deref(),
                env.sounds.as_deref(),
                regia_audio::sim_sounds::FireStepInput {
                    position,
                    dt_s: dt,
                    fire_size_m: active_size,
                    airspeed_m_s,
                },
            ) {
                Ok(res) => res,
                Err(error) => {
                    tracing::warn!(target: "regia_framework", "fire sound emitter error: {error}");
                    (
                        regia_audio::sim_sounds::FireStepOutput {
                            eval: model.eval(),
                            crackles: Vec::new(),
                        },
                        0,
                    )
                }
            }
        } else {
            (model.step_events(dt, active_size, airspeed_m_s), 0)
        };

        let crackle_count = output.crackles.len() as u64;
        state.stats.fire_crackles = state.stats.fire_crackles.saturating_add(crackle_count);
        for (idx, crackle) in output.crackles.into_iter().enumerate() {
            state.record(SimEventRecord {
                kind: SimEventKind::FireCrackle,
                step,
                source_id: entity.to_bits(),
                cue: spec.crackle_cue.clone(),
                position: Some(position.to_array()),
                volume_db: crackle.volume_db,
                pitch: crackle.pitch,
                seed: crackle.seed,
                started: (idx as u32) < started_crackles,
                detail: format!(
                    "size={:.2}m air={:.1}m/s",
                    output.eval.fire_size_m, output.eval.airspeed_m_s
                ),
            });
        }
    }
}

/// `FixedUpdate` system: advances every [`CoolingTickEmitter`] under exponential cooling and
/// plays deterministic random-timed tick cues while hot.
pub fn step_cooling_tick_emitters(
    fixed: Option<Res<FixedTime>>,
    bank: Option<Res<SimEventAudioBank>>,
    mut audio: Option<ResMut<Audio>>,
    cues: Option<Res<CueAssets>>,
    sounds: Option<Res<SoundAssets>>,
    mut state: ResMut<SimEventAudioState>,
    mut emitters: Query<(
        Entity,
        &mut CoolingTickEmitter,
        Option<&GlobalTransform>,
        Option<&Transform>,
    )>,
) {
    let _span = tracing::debug_span!(target: "regia_framework", "sim_cooling_tick_emitters").entered();
    let dt = fixed_dt_secs(fixed.as_deref());
    let step = state.step;
    let enabled_global = bank.as_deref().is_none_or(|b| b.enabled);

    let mut order: Vec<Entity> = emitters.iter().map(|(e, ..)| e).collect();
    order.sort_unstable_by_key(|e| e.to_bits());
    let alive: BTreeSet<Entity> = order.iter().copied().collect();
    state.cooling_models.retain(|e, _| alive.contains(e));

    for entity in order {
        let Ok((_, mut emitter, global, local)) = emitters.get_mut(entity) else {
            continue;
        };
        let position = world_position(global, local);
        let spec = emitter.spec.clone();
        let initial_temp = emitter.temperature_c;
        let seed = emitter.seed;
        let auto_cool = emitter.auto_cool;
        let model = state
            .cooling_models
            .entry(entity)
            .or_insert_with(|| CoolingTickModel::new(spec.clone(), initial_temp, seed));
        if model.spec() != &spec {
            model.set_spec(spec.clone());
        }
        model.set_auto_cool(auto_cool);
        // Honor external temperature changes made to the component between steps.
        if (model.temperature_c() - initial_temp).abs() > 1.0e-4 {
            model.set_temperature_c(initial_temp);
        }

        if !enabled_global || !emitter.enabled {
            continue;
        }

        let (output, started_ticks) = if let Some(audio) = audio.as_deref_mut() {
            match model.step_audio(audio, cues.as_deref(), sounds.as_deref(), position, dt) {
                Ok(res) => res,
                Err(error) => {
                    tracing::warn!(target: "regia_framework", "cooling tick emitter error: {error}");
                    (
                        regia_audio::sim_sounds::CoolingStepOutput {
                            eval: model.eval(),
                            ticks: Vec::new(),
                        },
                        0,
                    )
                }
            }
        } else {
            (model.step_events(dt), 0)
        };
        emitter.temperature_c = model.temperature_c();

        let tick_count = output.ticks.len() as u64;
        state.stats.cooling_ticks = state.stats.cooling_ticks.saturating_add(tick_count);
        for (idx, tick) in output.ticks.into_iter().enumerate() {
            state.record(SimEventRecord {
                kind: SimEventKind::CoolingTick,
                step,
                source_id: entity.to_bits(),
                cue: spec.cue.clone(),
                position: Some(position.to_array()),
                volume_db: tick.volume_db,
                pitch: tick.pitch,
                seed: tick.seed,
                started: (idx as u32) < started_ticks,
                detail: format!(
                    "temp={:.1}C rate={:.2}Hz",
                    tick.temperature_c, output.eval.tick_rate_hz
                ),
            });
        }
    }
}

pub(crate) fn fixed_dt_secs(fixed: Option<&FixedTime>) -> f64 {
    fixed
        .map(|f| f.step().as_secs_f64())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0 / 60.0)
}

pub(crate) fn world_position(global: Option<&GlobalTransform>, local: Option<&Transform>) -> Vec3 {
    let unpropagated = |g: &GlobalTransform| {
        *g == GlobalTransform::IDENTITY && local.is_some_and(|l| *l != Transform::IDENTITY)
    };
    match (global, local) {
        (Some(g), _) if !unpropagated(g) => g.translation(),
        (_, Some(l)) => l.translation,
        _ => Vec3::ZERO,
    }
}
