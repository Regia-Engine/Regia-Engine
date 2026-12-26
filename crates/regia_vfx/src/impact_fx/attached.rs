// SPDX-License-Identifier: MPL-2.0
//! High-speed velocity-inheriting emitters with sub-frame spawning and attached heat haze
//! (`ADR-15935`).
//!
//! Bodies moving at 120–150+ m/s travel 2–5 m per frame at 30–60 fps. [`AttachedEmitter`] links
//! an ECS entity's [`Transform`] to a [`VfxScene`] instance with sub-frame spawn interpolation
//! enabled, inheriting the body's velocity and optionally trailing an [`AttachedHeatHaze`]
//! screen-space distortion ribbon along the exact same trajectory.

use std::collections::{HashMap, HashSet};

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_scene::Transform;

use crate::format::{
    BlendMode, ColorKey, EmitterDef, FloatKey, InitModule, LodDef, RangeDef, RenderMode, RenderModule,
    ShapeDef, SpawnMode, SpawnModule, SpriteId, StretchDef, SystemModule, UpdateModule, VFX_FORMAT_VERSION,
    VelocityDef, VelocityMode, VfxSystemDef,
};
use crate::plugin::VfxView;
use crate::scene::VfxScene;

/// Reusable specification for a high-speed burning-body trail (fireball head, embers and
/// continuous smoke wake) built for emitters travelling at 120–150+ m/s.
#[derive(Debug, Clone, PartialEq)]
pub struct HighSpeedTrailSpec {
    /// Particle emission spacing for the continuous smoke wake (metres per puff, > 0).
    pub smoke_spacing_m: f32,
    /// Emission rate for the incandescent fireball core (particles/s).
    pub fire_rate_hz: f32,
    /// Fraction of the emitter body's velocity inherited by freshly spawned flame cards (`0..=1`).
    pub fire_velocity_inherit: f32,
    /// Fraction of the emitter body's velocity inherited by freshly spawned smoke puffs (`0..=1`).
    pub smoke_velocity_inherit: f32,
    /// Base diameter of the fireball core (metres).
    pub core_size_m: f32,
    /// Base diameter of smoke puffs (metres).
    pub smoke_size_m: f32,
    /// Lifetime of smoke trail puffs (seconds).
    pub smoke_lifetime_s: f32,
    /// Emissive multiplier of the fire core (> 1 feeds HDR bloom).
    pub fire_emissive: f32,
    /// Maximum live particle budget for this trail system.
    pub budget: u32,
}

impl Default for HighSpeedTrailSpec {
    fn default() -> Self {
        Self {
            smoke_spacing_m: 0.6,
            fire_rate_hz: 180.0,
            fire_velocity_inherit: 0.55,
            smoke_velocity_inherit: 0.18,
            core_size_m: 1.6,
            smoke_size_m: 2.2,
            smoke_lifetime_s: 3.5,
            fire_emissive: 6.0,
            budget: 2048,
        }
    }
}

/// Builds a reusable `.vfx.ron`-compatible [`VfxSystemDef`] for a high-speed burning object
/// trail (incandescent fireball core, velocity-stretched sparks, and distance-spaced smoke wake).
#[must_use]
pub fn high_speed_trail_def(name: &str, spec: &HighSpeedTrailSpec) -> VfxSystemDef {
    let smoke_spacing = if spec.smoke_spacing_m.is_finite() {
        spec.smoke_spacing_m.clamp(0.05, 10.0)
    } else {
        0.6
    };
    let fire_rate = if spec.fire_rate_hz.is_finite() {
        spec.fire_rate_hz.clamp(1.0, 2000.0)
    } else {
        180.0
    };
    let fire_inherit = spec.fire_velocity_inherit.clamp(0.0, 1.0);
    let smoke_inherit = spec.smoke_velocity_inherit.clamp(0.0, 1.0);
    let core_size = spec.core_size_m.clamp(0.1, 40.0);
    let smoke_size = spec.smoke_size_m.clamp(0.1, 60.0);
    let smoke_life = spec.smoke_lifetime_s.clamp(0.2, 30.0);
    let emissive = spec.fire_emissive.clamp(0.5, 200.0);
    let budget = spec.budget.clamp(64, 32_768);

    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: name.to_string(),
        system: SystemModule {
            bounds: None,
            budget,
            lod: Some(LodDef {
                distances: vec![250.0, 900.0, 2500.0],
                rate_scale: vec![1.0, 0.5, 0.2, 0.0],
            }),
            parameters: Vec::new(),
            param_bindings: Vec::new(),
        },
        emitters: vec![
            // Fire core: high-rate incandescent cards inheriting a large share of body velocity.
            EmitterDef {
                name: "fire_core".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate(fire_rate),
                    lifetime: RangeDef { min: 0.16, max: 0.30 },
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: RangeDef {
                            min: 0.0,
                            max: core_size * 0.25,
                        },
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Radial {
                            speed: RangeDef { min: 1.0, max: 4.0 },
                        },
                        inherit: fire_inherit,
                    },
                    size: RangeDef {
                        min: core_size * 0.8,
                        max: core_size * 1.25,
                    },
                    rotation: RangeDef {
                        min: 0.0,
                        max: std::f32::consts::TAU,
                    },
                    spin: RangeDef { min: -2.0, max: 2.0 },
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#ff9d3b".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, 4.0, 0.0),
                    drag: 3.5,
                    size_over_life: vec![
                        FloatKey { t: 0.0, v: 0.7 },
                        FloatKey { t: 0.35, v: 1.15 },
                        FloatKey { t: 1.0, v: 1.5 },
                    ],
                    color_over_life: vec![
                        ColorKey {
                            t: 0.0,
                            color: "#fff2cc".into(),
                        },
                        ColorKey {
                            t: 0.35,
                            color: "#ff8822".into(),
                        },
                        ColorKey {
                            t: 1.0,
                            color: "#4a1204".into(),
                        },
                    ],
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 0.95 },
                        FloatKey { t: 0.65, v: 0.6 },
                        FloatKey { t: 1.0, v: 0.0 },
                    ],
                    ..UpdateModule::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::SoftDisc,
                    blend: BlendMode::Additive,
                    softness: 0.6,
                    alpha_scale: 0.85,
                    emissive,
                    lit: false,
                    screen_floor_px: 2.0,
                    ..RenderModule::default()
                },
            },
            // Velocity-stretched hot embers stripped off the wake.
            EmitterDef {
                name: "sparks".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate((fire_rate * 0.4).max(12.0)),
                    lifetime: RangeDef { min: 0.35, max: 0.85 },
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: RangeDef {
                            min: 0.0,
                            max: core_size * 0.35,
                        },
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Radial {
                            speed: RangeDef { min: 4.0, max: 14.0 },
                        },
                        inherit: (fire_inherit * 0.75).clamp(0.0, 1.0),
                    },
                    size: RangeDef { min: 0.08, max: 0.18 },
                    rotation: RangeDef::from(0.0),
                    spin: RangeDef::from(0.0),
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#ffd68a".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, -9.81, 0.0),
                    drag: 1.8,
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 1.0 },
                        FloatKey { t: 0.7, v: 0.7 },
                        FloatKey { t: 1.0, v: 0.0 },
                    ],
                    ..UpdateModule::default()
                },
                render: RenderModule {
                    mode: RenderMode::Stretched,
                    sprite: SpriteId::Spark,
                    blend: BlendMode::Additive,
                    stretch: StretchDef {
                        velocity_scale: 0.035,
                        min_length: 0.25,
                    },
                    emissive: (emissive * 0.8).max(2.0),
                    screen_floor_px: 1.5,
                    ..RenderModule::default()
                },
            },
            // Continuous distance-spaced lit smoke wake (no frame-step gaps with sub-frame spawn).
            EmitterDef {
                name: "smoke_wake".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::PerDistance { every: smoke_spacing },
                    lifetime: RangeDef {
                        min: smoke_life * 0.8,
                        max: smoke_life,
                    },
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: RangeDef {
                            min: 0.0,
                            max: core_size * 0.3,
                        },
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Radial {
                            speed: RangeDef { min: 0.8, max: 2.8 },
                        },
                        inherit: smoke_inherit,
                    },
                    size: RangeDef {
                        min: smoke_size * 0.85,
                        max: smoke_size * 1.15,
                    },
                    rotation: RangeDef {
                        min: 0.0,
                        max: std::f32::consts::TAU,
                    },
                    spin: RangeDef { min: -0.6, max: 0.6 },
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#3b3835".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, 1.4, 0.0),
                    drag: 2.2,
                    wind_response: 0.8,
                    wind_drag: 0.6,
                    size_over_life: vec![
                        FloatKey { t: 0.0, v: 0.65 },
                        FloatKey { t: 0.35, v: 1.5 },
                        FloatKey { t: 1.0, v: 2.8 },
                    ],
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 0.0 },
                        FloatKey { t: 0.08, v: 0.65 },
                        FloatKey { t: 0.75, v: 0.38 },
                        FloatKey { t: 1.0, v: 0.0 },
                    ],
                    ..UpdateModule::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::Puff,
                    blend: BlendMode::Alpha,
                    softness: 1.4,
                    alpha_scale: 0.85,
                    emissive: 1.0,
                    lit: true,
                    self_shadow: 0.7,
                    screen_floor_px: 2.0,
                    ..RenderModule::default()
                },
            },
        ],
    }
}

/// Screen-space heat-haze distortion attached to an entity or paired with an [`AttachedEmitter`].
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Default)]
pub struct AttachedHeatHaze {
    /// Peak screen-space refraction offset in pixels (> 0 enables distortion).
    pub strength_px: f32,
    /// World-space diameter of each haze card (metres).
    pub radius_m: f32,
    /// Lifetime of each haze card in seconds (how long shimmer lingers behind a moving source).
    pub trail_lifetime_s: f32,
    /// Spawn rate in cards per second.
    pub spawn_rate: f32,
    /// Fraction of the host entity's velocity inherited by haze cards (`0..=1`).
    pub velocity_inherit: f32,
    /// Interpolate haze card positions across the frame motion segment for high-speed bodies.
    pub subframe_spawning: bool,
    /// Upward thermal buoyancy speed (m/s).
    pub rise_speed_mps: f32,
    /// Camera distance beyond which heat haze pauses (metres), saving the scene copy & fill cost.
    pub max_distance_m: f32,
    /// Deterministic seed.
    pub seed: u64,
}

impl Default for AttachedHeatHaze {
    fn default() -> Self {
        Self {
            strength_px: 10.0,
            radius_m: 2.6,
            trail_lifetime_s: 0.45,
            spawn_rate: 48.0,
            velocity_inherit: 0.35,
            subframe_spawning: true,
            rise_speed_mps: 2.2,
            max_distance_m: 220.0,
            seed: 701,
        }
    }
}

/// Builds a reusable heat-haze [`VfxSystemDef`] from an [`AttachedHeatHaze`] configuration.
#[must_use]
pub fn attached_heat_haze_def(name: &str, cfg: &AttachedHeatHaze) -> VfxSystemDef {
    let strength = if cfg.strength_px.is_finite() {
        cfg.strength_px.clamp(0.5, 64.0)
    } else {
        10.0
    };
    let radius = if cfg.radius_m.is_finite() {
        cfg.radius_m.clamp(0.1, 80.0)
    } else {
        2.6
    };
    let life = if cfg.trail_lifetime_s.is_finite() {
        cfg.trail_lifetime_s.clamp(0.05, 8.0)
    } else {
        0.45
    };
    let rate = if cfg.spawn_rate.is_finite() {
        cfg.spawn_rate.clamp(1.0, 500.0)
    } else {
        48.0
    };
    let inherit = if cfg.velocity_inherit.is_finite() {
        cfg.velocity_inherit.clamp(0.0, 1.0)
    } else {
        0.35
    };
    let rise = if cfg.rise_speed_mps.is_finite() {
        cfg.rise_speed_mps.clamp(0.0, 20.0)
    } else {
        2.2
    };
    let max_dist = if cfg.max_distance_m.is_finite() {
        cfg.max_distance_m.clamp(1.0, 5000.0)
    } else {
        220.0
    };
    let budget = ((rate * life * 1.5).ceil() as u32).clamp(16, 1024);

    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: name.to_string(),
        system: SystemModule {
            bounds: None,
            budget,
            lod: Some(LodDef {
                distances: vec![max_dist * 0.55, max_dist],
                rate_scale: vec![1.0, 0.45, 0.0],
            }),
            parameters: Vec::new(),
            param_bindings: Vec::new(),
        },
        emitters: vec![EmitterDef {
            name: "heat_haze".into(),
            delay: 0.0,
            duration: None,
            spawn: SpawnModule {
                mode: SpawnMode::Rate(rate),
                lifetime: RangeDef {
                    min: life * 0.8,
                    max: life,
                },
                count_scale: 1.0,
            },
            init: InitModule {
                shape: ShapeDef::Sphere {
                    radius: RangeDef {
                        min: 0.0,
                        max: radius * 0.25,
                    },
                    surface: false,
                },
                velocity: VelocityDef {
                    mode: VelocityMode::Directional {
                        dir: (0.0, 1.0, 0.0),
                        spread: 20.0,
                        speed: RangeDef {
                            min: rise * 0.7,
                            max: rise * 1.3,
                        },
                    },
                    inherit,
                },
                size: RangeDef {
                    min: radius * 0.85,
                    max: radius * 1.15,
                },
                rotation: RangeDef {
                    min: 0.0,
                    max: std::f32::consts::TAU,
                },
                spin: RangeDef { min: -0.5, max: 0.5 },
                color: vec![ColorKey {
                    t: 0.0,
                    color: "#ffffff".into(),
                }],
            },
            update: UpdateModule {
                gravity: (0.0, rise * 0.6, 0.0),
                drag: 2.0,
                size_over_life: vec![
                    FloatKey { t: 0.0, v: 0.75 },
                    FloatKey { t: 0.4, v: 1.15 },
                    FloatKey { t: 1.0, v: 1.5 },
                ],
                alpha_over_life: vec![
                    FloatKey { t: 0.0, v: 0.0 },
                    FloatKey { t: 0.15, v: 0.85 },
                    FloatKey { t: 0.7, v: 0.55 },
                    FloatKey { t: 1.0, v: 0.0 },
                ],
                ..UpdateModule::default()
            },
            render: RenderModule {
                mode: RenderMode::Billboard,
                sprite: SpriteId::SoftDisc,
                blend: BlendMode::Additive,
                heat_haze: strength,
                emissive: 1.0,
                ..RenderModule::default()
            },
        }],
    }
}

/// Attaches a named [`VfxScene`] effect to an entity's [`Transform`], inheriting the entity's
/// velocity with optional sub-frame spawning and an optional companion [`AttachedHeatHaze`].
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Default)]
pub struct AttachedEmitter {
    /// Name of the system in [`crate::scene::VfxLibrary`].
    pub effect: String,
    /// Optional heat-haze distortion attached to the same body.
    pub heat_haze: Option<AttachedHeatHaze>,
    /// Offset from the entity's `Transform` in local entity coordinates (metres).
    pub local_offset: Vec3,
    /// Enable sub-frame spawn interpolation so trails at 120–150+ m/s stay gap-free.
    pub subframe_spawning: bool,
    /// Explicit world-space velocity (m/s); when `None`, derived from `Transform` motion.
    pub velocity_override: Option<Vec3>,
    /// Spatial scale (`VfxInstance::set_scale`).
    pub scale: f32,
    /// Emission intensity multiplier (`VfxInstance::set_intensity`).
    pub intensity: f32,
    /// Optional distance cut-off in metres beyond which emission pauses (`None`: system LOD).
    pub max_distance_m: Option<f32>,
    /// Whether emission is active (`false` stops spawning while live particles play out).
    pub active: bool,
    /// Deterministic seed.
    pub seed: u64,
}

impl Default for AttachedEmitter {
    fn default() -> Self {
        Self {
            effect: String::new(),
            heat_haze: None,
            local_offset: Vec3::ZERO,
            subframe_spawning: true,
            velocity_override: None,
            scale: 1.0,
            intensity: 1.0,
            max_distance_m: None,
            active: true,
            seed: 1,
        }
    }
}

/// Live tracking entry for one entity driven by [`drive_attached_emitters`].
#[derive(Debug, Clone)]
pub(crate) struct AttachedLink {
    pub(crate) effect_name: String,
    pub(crate) effect_instance: Option<u64>,
    pub(crate) haze_name: Option<String>,
    pub(crate) haze_instance: Option<u64>,
    pub(crate) last_world_pos: Vec3,
    pub(crate) last_speed_mps: f32,
    pub(crate) subframe_spawning: bool,
}

/// Snapshot of one live attached emitter for inspection and agent reporting.
#[derive(Debug, Clone, PartialEq)]
pub struct AttachedEmitterStatus {
    /// ECS entity bits.
    pub entity_bits: u64,
    /// Effect name in `VfxLibrary`.
    pub effect: String,
    /// Active main `VfxScene` instance id, if spawned.
    pub effect_instance: Option<u64>,
    /// Active companion heat-haze `VfxScene` instance id, if any.
    pub haze_instance: Option<u64>,
    /// Last measured world speed (m/s).
    pub speed_mps: f32,
    /// Whether sub-frame spawning is active.
    pub subframe_spawning: bool,
}

/// Tracks active [`AttachedEmitter`] and standalone [`AttachedHeatHaze`] entity-to-instance links.
#[derive(Resource, Debug, Default)]
pub struct AttachedEmitterLinks {
    pub(crate) links: HashMap<Entity, AttachedLink>,
    pub(crate) standalone_haze: HashMap<Entity, (String, u64, Vec3)>,
}

impl AttachedEmitterLinks {
    /// Shifts remembered world positions by `-shift` on a floating-origin rebase so derived
    /// velocity never spikes.
    pub fn shift_origin(&mut self, shift: Vec3) {
        for link in self.links.values_mut() {
            link.last_world_pos -= shift;
        }
        for (_, _, pos) in self.standalone_haze.values_mut() {
            *pos -= shift;
        }
    }

    /// Status snapshots of all active [`AttachedEmitter`] entities.
    #[must_use]
    pub fn statuses(&self) -> Vec<AttachedEmitterStatus> {
        let mut out: Vec<_> = self
            .links
            .iter()
            .map(|(entity, link)| AttachedEmitterStatus {
                entity_bits: entity.to_bits(),
                effect: link.effect_name.clone(),
                effect_instance: link.effect_instance,
                haze_instance: link.haze_instance,
                speed_mps: link.last_speed_mps,
                subframe_spawning: link.subframe_spawning,
            })
            .collect();
        out.sort_by_key(|s| s.entity_bits);
        out
    }

    /// Number of tracked attached emitter entities (including standalone heat-haze entities).
    #[must_use]
    pub fn len(&self) -> usize {
        self.links.len() + self.standalone_haze.len()
    }

    /// True when no attached emitters are tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.links.is_empty() && self.standalone_haze.is_empty()
    }
}

/// `Update` system (before [`crate::plugin::tick_vfx_scene`]): synchronizes every entity carrying
/// [`AttachedEmitter`] or standalone [`AttachedHeatHaze`] with its [`VfxScene`] instances,
/// enabling sub-frame spawning, body-velocity inheritance, and distance cutoffs.
pub fn drive_attached_emitters(
    time: Res<Time>,
    view: Res<VfxView>,
    mut scene: ResMut<VfxScene>,
    mut registry: ResMut<AttachedEmitterLinks>,
    emitters: Query<(Entity, &Transform, &AttachedEmitter)>,
    standalone_hazes: Query<(Entity, &Transform, &AttachedHeatHaze), Without<AttachedEmitter>>,
) {
    let _span = tracing::debug_span!("vfx_attached_emitters").entered();
    let dt = time.delta_secs();
    let eye = view.camera.eye;
    let mut seen_emitters = HashSet::new();

    for (entity, transform, attached) in &emitters {
        seen_emitters.insert(entity);
        let world_pos = transform.translation + transform.rotation * attached.local_offset;
        let forward = (transform.rotation * Vec3::Z).normalize_or(Vec3::Z);
        let up = (transform.rotation * Vec3::Y).normalize_or(Vec3::Y);
        let dist = (world_pos - eye).length();
        let within_lod = attached
            .max_distance_m
            .is_none_or(|max_d| !max_d.is_finite() || dist <= max_d);

        let entry = registry.links.entry(entity).or_insert_with(|| AttachedLink {
            effect_name: attached.effect.clone(),
            effect_instance: None,
            haze_name: None,
            haze_instance: None,
            last_world_pos: world_pos,
            last_speed_mps: 0.0,
            subframe_spawning: attached.subframe_spawning,
        });

        let derived_vel = if let Some(v) = attached.velocity_override {
            if v.is_finite() { v } else { Vec3::ZERO }
        } else if dt > 1e-5 {
            (world_pos - entry.last_world_pos) / dt
        } else {
            Vec3::ZERO
        };
        entry.last_world_pos = world_pos;
        entry.last_speed_mps = derived_vel.length();
        entry.subframe_spawning = attached.subframe_spawning;

        // Main attached effect.
        if entry.effect_name != attached.effect {
            if let Some(old) = entry.effect_instance.take() {
                scene.stop(old);
            }
            entry.effect_name = attached.effect.clone();
        }
        if attached.active && !attached.effect.is_empty() {
            let needs_spawn = entry
                .effect_instance
                .is_none_or(|id| scene.instance(id).is_none());
            if needs_spawn {
                entry.effect_instance = scene.spawn(&attached.effect, world_pos, forward, attached.seed);
            }
            if let Some(id) = entry.effect_instance
                && let Some(inst) = scene.instance_mut(id)
            {
                inst.set_oriented_transform(world_pos, forward, up, dt);
                inst.set_velocity(derived_vel);
                inst.set_subframe_spawning(attached.subframe_spawning);
                inst.set_scale(attached.scale);
                inst.set_intensity(if within_lod { attached.intensity } else { 0.0 });
            }
        } else if let Some(old) = entry.effect_instance.take() {
            scene.stop(old);
        }

        // Optional companion heat-haze distortion.
        match &attached.heat_haze {
            Some(haze) if attached.active && haze.strength_px > 0.0 => {
                let haze_within = !haze.max_distance_m.is_finite() || dist <= haze.max_distance_m;
                let haze_name = entry
                    .haze_name
                    .get_or_insert_with(|| format!("__attached_haze_{}", entity.to_bits()))
                    .clone();
                if scene.library().index(&haze_name).is_none() {
                    let def = attached_heat_haze_def(&haze_name, haze);
                    if let Err(err) = scene.library_mut().add(def) {
                        tracing::warn!(target: "regia_vfx", "attached heat haze rejected: {err}");
                    }
                }
                let needs_haze = entry.haze_instance.is_none_or(|id| scene.instance(id).is_none());
                if needs_haze && haze_within {
                    entry.haze_instance = scene.spawn(&haze_name, world_pos, up, haze.seed);
                }
                if let Some(id) = entry.haze_instance
                    && let Some(inst) = scene.instance_mut(id)
                {
                    inst.set_oriented_transform(world_pos, up, forward, dt);
                    inst.set_velocity(derived_vel);
                    inst.set_subframe_spawning(haze.subframe_spawning);
                    inst.set_intensity(if haze_within { 1.0 } else { 0.0 });
                    inst.set_emitter_heat_haze(0, Some(if haze_within { haze.strength_px } else { 0.0 }));
                }
            }
            _ => {
                if let Some(old) = entry.haze_instance.take() {
                    scene.stop(old);
                }
            }
        }
    }

    // Stop instances whose host entity despawned or lost AttachedEmitter.
    registry.links.retain(|entity, link| {
        if seen_emitters.contains(entity) {
            return true;
        }
        if let Some(id) = link.effect_instance {
            scene.stop(id);
        }
        if let Some(id) = link.haze_instance {
            scene.stop(id);
        }
        false
    });

    // Standalone AttachedHeatHaze entities (attached directly to any entity without AttachedEmitter).
    let mut seen_standalone = HashSet::new();
    for (entity, transform, haze) in &standalone_hazes {
        seen_standalone.insert(entity);
        let world_pos = transform.translation;
        let forward = (transform.rotation * Vec3::Z).normalize_or(Vec3::Z);
        let up = (transform.rotation * Vec3::Y).normalize_or(Vec3::Y);
        let dist = (world_pos - eye).length();
        let haze_within = !haze.max_distance_m.is_finite() || dist <= haze.max_distance_m;

        let entry = registry.standalone_haze.entry(entity);
        let (name, id, last_pos) = match entry {
            std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let name = format!("__standalone_haze_{}", entity.to_bits());
                if scene.library().index(&name).is_none() {
                    let _ = scene.library_mut().add(attached_heat_haze_def(&name, haze));
                }
                let Some(id) = scene.spawn(&name, world_pos, up, haze.seed) else {
                    continue;
                };
                v.insert((name, id, world_pos))
            }
        };
        let vel = if dt > 1e-5 {
            (world_pos - *last_pos) / dt
        } else {
            Vec3::ZERO
        };
        *last_pos = world_pos;
        if scene.instance(*id).is_none()
            && haze_within
            && let Some(new_id) = scene.spawn(name, world_pos, up, haze.seed)
        {
            *id = new_id;
        }
        if let Some(inst) = scene.instance_mut(*id) {
            inst.set_oriented_transform(world_pos, up, forward, dt);
            inst.set_velocity(vel);
            inst.set_subframe_spawning(haze.subframe_spawning);
            inst.set_intensity(if haze_within { 1.0 } else { 0.0 });
            inst.set_emitter_heat_haze(0, Some(if haze_within { haze.strength_px } else { 0.0 }));
        }
    }

    registry.standalone_haze.retain(|entity, (_, id, _)| {
        if seen_standalone.contains(entity) {
            return true;
        }
        scene.stop(*id);
        false
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_speed_trail_and_haze_defs_sanitize_non_finite_fields() {
        let trail = high_speed_trail_def(
            "sanitized_trail",
            &HighSpeedTrailSpec {
                smoke_spacing_m: f32::NAN,
                fire_rate_hz: f32::INFINITY,
                fire_velocity_inherit: 5.0,
                smoke_velocity_inherit: -1.0,
                budget: 4,
                ..HighSpeedTrailSpec::default()
            },
        );
        assert_eq!(trail.emitters.len(), 3);
        assert_eq!(trail.system.budget, 64);

        let haze = attached_heat_haze_def(
            "sanitized_haze",
            &AttachedHeatHaze {
                strength_px: f32::NAN,
                radius_m: f32::NEG_INFINITY,
                trail_lifetime_s: f32::NAN,
                spawn_rate: f32::INFINITY,
                velocity_inherit: f32::NAN,
                rise_speed_mps: f32::NAN,
                max_distance_m: f32::NAN,
                ..AttachedHeatHaze::default()
            },
        );
        assert_eq!(haze.emitters.len(), 1);
        assert!(haze.emitters[0].render.heat_haze > 0.0);
    }

    #[test]
    fn attached_links_shift_origin_prevents_velocity_spike() {
        let mut links = AttachedEmitterLinks::default();
        let e = Entity::from_bits(42);
        links.links.insert(
            e,
            AttachedLink {
                effect_name: "trail".into(),
                effect_instance: Some(1),
                haze_name: None,
                haze_instance: None,
                last_world_pos: Vec3::new(1000.0, 20.0, -500.0),
                last_speed_mps: 150.0,
                subframe_spawning: true,
            },
        );
        links.shift_origin(Vec3::new(1000.0, 0.0, -500.0));
        assert_eq!(links.links[&e].last_world_pos, Vec3::new(0.0, 20.0, 0.0));
        assert_eq!(links.len(), 1);
        assert!(!links.is_empty());
    }
}
