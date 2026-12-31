// SPDX-License-Identifier: MPL-2.0
//! Long-running crash-site fire and smoke with distance LOD, strict particle and light budgets,
//! and bounded steady-state memory over hours of continuous simulation (`ADR-15935`).

use std::collections::{HashMap, HashSet};

use regia_app::prelude::*;
use regia_core::math::{Vec3, det_sin_cos};
use regia_scene::Transform;

use crate::fire_light::{FIRE_LIGHT_PERSISTENT, FireLight, FireLightInstance, FireLights};
use crate::format::{
    BlendMode, ColorKey, EmitterDef, FloatKey, InitModule, LodDef, RangeDef, RenderMode, RenderModule,
    ShapeDef, SpawnMode, SpawnModule, SpriteId, StretchDef, SystemModule, UpdateModule, VFX_FORMAT_VERSION,
    VelocityDef, VelocityMode, VfxSystemDef,
};
use crate::lights::ParticleLight;
use crate::plugin::VfxView;
use crate::scene::VfxScene;

/// Maximum fire seats allowed in a single [`PersistentFireSiteSpec`].
pub const MAX_PERSISTENT_FIRE_SEATS: u32 = 16;

/// Distance LOD thresholds (metres) for a persistent fire and smoke site.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PersistentFireLod {
    /// Full-detail distance (metres): flames, smoke, embers, heat haze and fire lights at 100 %.
    pub near_m: f32,
    /// Medium-detail distance (metres): reduced particle rate with size-compensated smoke.
    pub mid_m: f32,
    /// Far silhouette distance (metres): sparse smoke column and ember glow only.
    pub far_m: f32,
    /// Distance beyond which the site pauses spawning completely (metres).
    pub cull_m: f32,
}

impl Default for PersistentFireLod {
    fn default() -> Self {
        Self {
            near_m: 60.0,
            mid_m: 200.0,
            far_m: 600.0,
            cull_m: 1200.0,
        }
    }
}

impl PersistentFireLod {
    /// Returns strictly ordered, finite positive thresholds.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let near = if self.near_m.is_finite() {
            self.near_m.clamp(5.0, 2_000.0)
        } else {
            60.0
        };
        let mid = if self.mid_m.is_finite() {
            self.mid_m.max(near + 10.0)
        } else {
            near + 140.0
        };
        let far = if self.far_m.is_finite() {
            self.far_m.max(mid + 20.0)
        } else {
            mid + 400.0
        };
        let cull = if self.cull_m.is_finite() {
            self.cull_m.max(far + 20.0)
        } else {
            far + 600.0
        };
        Self {
            near_m: near,
            mid_m: mid,
            far_m: far,
            cull_m: cull,
        }
    }

    /// Classifies `distance_m` into a discrete [`PersistentFireBand`].
    #[must_use]
    pub fn classify(self, distance_m: f32) -> PersistentFireBand {
        let s = self.sanitized();
        if !distance_m.is_finite() || distance_m > s.cull_m {
            PersistentFireBand::Culled
        } else if distance_m <= s.near_m {
            PersistentFireBand::Near
        } else if distance_m <= s.mid_m {
            PersistentFireBand::Mid
        } else {
            PersistentFireBand::Far
        }
    }
}

/// Active distance LOD band of a persistent fire site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistentFireBand {
    /// Within `near_m`: full fire, smoke, embers, haze and lights.
    Near,
    /// Between `near_m` and `mid_m`: reduced rate, larger smoke puffs.
    Mid,
    /// Between `mid_m` and `cull_m`: silhouette smoke and glow only.
    Far,
    /// Past `cull_m`: paused (`0` new spawns).
    Culled,
}

impl PersistentFireBand {
    /// Lower-case band name for diagnostics and agent responses.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Near => "near",
            Self::Mid => "mid",
            Self::Far => "far",
            Self::Culled => "culled",
        }
    }
}

/// Configuration for a long-running aftermath fire and smoke site.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PersistentFireSiteSpec {
    /// World-space center of the site.
    pub center: Vec3,
    /// Upward normal of the ground surface.
    pub normal: Vec3,
    /// Scatter radius across which fire seats are distributed around `center` (metres).
    pub scatter_radius_m: f32,
    /// Number of persistent fire/smoke seats (`1..=16`).
    pub fire_count: u32,
    /// Spatial scale of flames and smoke plumes.
    pub scale: f32,
    /// Strict live particle budget summed across all seats of this site.
    pub particle_budget: u32,
    /// Maximum active flickering point lights contributed by this site.
    pub light_budget: u32,
    /// Whether near-field heat haze distortion is attached to the fire seats.
    pub heat_haze: bool,
    /// Heat-haze refraction strength in pixels when within [`Self::haze_cull_distance_m`].
    pub haze_strength_px: f32,
    /// Distance beyond which heat haze disables to save the scene-copy pass (metres).
    pub haze_cull_distance_m: f32,
    /// Distance beyond which fire point lights cull out (metres).
    pub light_cull_distance_m: f32,
    /// Distance LOD thresholds for particle emission.
    pub lod: PersistentFireLod,
    /// Deterministic seed.
    pub seed: u64,
}

impl Default for PersistentFireSiteSpec {
    fn default() -> Self {
        Self {
            center: Vec3::ZERO,
            normal: Vec3::Y,
            scatter_radius_m: 20.0,
            fire_count: 4,
            scale: 1.4,
            particle_budget: 512,
            light_budget: 4,
            heat_haze: true,
            haze_strength_px: 8.0,
            haze_cull_distance_m: 110.0,
            light_cull_distance_m: 200.0,
            lod: PersistentFireLod::default(),
            seed: 1,
        }
    }
}

impl PersistentFireSiteSpec {
    fn sanitized(self) -> Self {
        let normal = if self.normal.is_finite() && self.normal.length_squared() > 1e-8 {
            self.normal.normalize()
        } else {
            Vec3::Y
        };
        let fire_count = self.fire_count.clamp(1, MAX_PERSISTENT_FIRE_SEATS);
        Self {
            center: if self.center.is_finite() {
                self.center
            } else {
                Vec3::ZERO
            },
            normal,
            scatter_radius_m: if self.scatter_radius_m.is_finite() {
                self.scatter_radius_m.clamp(0.0, 500.0)
            } else {
                20.0
            },
            fire_count,
            scale: if self.scale.is_finite() {
                self.scale.clamp(0.2, 10.0)
            } else {
                1.4
            },
            particle_budget: self.particle_budget.clamp(fire_count * 16, 16_384),
            light_budget: self.light_budget.min(fire_count),
            heat_haze: self.heat_haze,
            haze_strength_px: if self.haze_strength_px.is_finite() {
                self.haze_strength_px.clamp(0.0, 48.0)
            } else {
                8.0
            },
            haze_cull_distance_m: if self.haze_cull_distance_m.is_finite() {
                self.haze_cull_distance_m.clamp(5.0, 2_000.0)
            } else {
                110.0
            },
            light_cull_distance_m: if self.light_cull_distance_m.is_finite() {
                self.light_cull_distance_m.clamp(5.0, 4_000.0)
            } else {
                200.0
            },
            lod: self.lod.sanitized(),
            seed: self.seed,
        }
    }
}

/// ECS component that registers a persistent fire site on startup/spawn when attached to an entity.
#[derive(Component, Debug, Clone, Copy, PartialEq)]
pub struct PersistentFireSite {
    /// Site specification (center overridden by the entity's `Transform` if present).
    pub spec: PersistentFireSiteSpec,
}

/// Runtime diagnostic report for one persistent fire site.
#[derive(Debug, Clone, PartialEq)]
pub struct PersistentFireSiteReport {
    /// Site id.
    pub id: u64,
    /// World center.
    pub center: Vec3,
    /// Distance from the active camera in metres.
    pub distance_m: f32,
    /// Active distance LOD band.
    pub lod_band: PersistentFireBand,
    /// Live particles summed across the site's seats.
    pub live_particles: u32,
    /// Strict particle budget configured for this site.
    pub particle_budget: u32,
    /// Whether heat haze distortion is active at the current camera distance.
    pub haze_active: bool,
    /// Active flickering point lights within `light_cull_distance_m` and `light_budget`.
    pub active_lights: usize,
    /// Number of persistent fire seats.
    pub seat_count: usize,
}

#[derive(Debug, Clone)]
struct SeatRecord {
    position: Vec3,
    instance_id: u64,
    /// Key of its light in [`FireLights`].
    light: Option<u64>,
}

#[derive(Debug, Clone)]
struct SiteEntry {
    id: u64,
    spec: PersistentFireSiteSpec,
    seats: Vec<SeatRecord>,
    last_band: PersistentFireBand,
    last_haze_active: bool,
    last_distance_m: f32,
}

/// Resource owning all active long-running aftermath fire and smoke sites.
#[derive(Resource, Debug, Default)]
pub struct PersistentFireSites {
    next_id: u64,
    sites: Vec<SiteEntry>,
    /// Lights of removed sites, taken out of [`FireLights`] by the next [`Self::step`].
    orphaned_lights: Vec<u64>,
    entity_sites: HashMap<Entity, u64>,
}

impl PersistentFireSites {
    /// Spawns a persistent fire site into `scene` and registers its indefinite flickering
    /// [`FireLight`]s into `fire_lights`. Returns the site id.
    pub fn spawn(
        &mut self,
        scene: &mut VfxScene,
        fire_lights: &mut FireLights,
        spec: PersistentFireSiteSpec,
    ) -> u64 {
        let spec = spec.sanitized();
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        let per_seat_budget = (spec.particle_budget / spec.fire_count).max(16);
        let def_name = super::shared_def(scene.library_mut(), "__regia_persistent_fire_", |name| {
            build_persistent_fire_def(name, &spec, per_seat_budget)
        })
        .unwrap_or_default();

        let (t1, t2) = tangent_basis(spec.normal);
        let start_frame = fire_lights.frame();
        let mut seats = Vec::with_capacity(spec.fire_count as usize);

        for k in 0..spec.fire_count {
            let h = mix64(
                spec.seed
                    .wrapping_add(u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15)),
            );
            let unit = |shift: u32| ((h >> shift) & 0xFFFF) as f32 / 65536.0;
            let pos = if k == 0 || spec.scatter_radius_m <= 1e-3 {
                spec.center
            } else {
                // Golden-angle spiral keeps fire seats evenly distributed across the site.
                let angle = k as f32 * 2.399_963_2 + unit(0) * 0.5;
                let r = spec.scatter_radius_m
                    * ((k as f32 + 0.35 + 0.3 * unit(16)) / spec.fire_count as f32).sqrt();
                let (s, c) = det_sin_cos(angle);
                spec.center + t1 * (c * r) + t2 * (s * r)
            };

            let seat_scale = if k == 0 {
                spec.scale
            } else {
                spec.scale * (0.65 + 0.45 * unit(24))
            };
            let Some(inst_id) = scene.spawn(&def_name, pos, spec.normal, h) else {
                continue;
            };
            if let Some(inst) = scene.instance_mut(inst_id) {
                inst.set_scale(seat_scale);
            }

            let light = if k < spec.light_budget {
                Some(fire_lights.spawn_keyed(FireLightInstance {
                    position: pos + spec.normal * (0.9 * seat_scale),
                    radius: (26.0 * seat_scale).clamp(12.0, 90.0),
                    light: FireLight {
                        base_intensity: if k == 0 { 0.85 } else { 0.35 + 0.25 * unit(32) },
                        color_temperature_k: 1750.0 + 350.0 * unit(40),
                        flicker_depth: 0.35,
                        flicker_hz: 4.5 + 3.0 * unit(48),
                        seed: mix64(h ^ 0x55AA),
                        lifetime_frames: FIRE_LIGHT_PERSISTENT,
                    },
                    start_frame,
                }))
            } else {
                None
            };

            seats.push(SeatRecord {
                position: pos,
                instance_id: inst_id,
                light,
            });
        }

        self.sites.push(SiteEntry {
            id,
            spec,
            seats,
            last_band: PersistentFireBand::Near,
            last_haze_active: spec.heat_haze && spec.haze_strength_px > 0.0,
            last_distance_m: 0.0,
        });
        id
    }

    /// Number of registered persistent fire sites.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sites.len()
    }

    /// True when no persistent fire site exists.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sites.is_empty()
    }

    /// Stops and removes persistent fire site `id`, returning true if it existed. Its lights leave
    /// [`FireLights`] on the next [`Self::step`].
    pub fn remove(&mut self, scene: &mut VfxScene, id: u64) -> bool {
        let Some(pos) = self.sites.iter().position(|s| s.id == id) else {
            return false;
        };
        let removed = self.sites.remove(pos);
        for seat in removed.seats {
            self.orphaned_lights.extend(seat.light);
            if let Some(inst) = scene.instance_mut(seat.instance_id) {
                inst.set_emitter_heat_haze(3, Some(0.0));
            }
            scene.stop(seat.instance_id);
        }
        true
    }

    /// Shifts every site center and seat position by `-shift` on a floating-origin rebase.
    pub fn shift_origin(&mut self, shift: Vec3) {
        for site in &mut self.sites {
            site.spec.center -= shift;
            for seat in &mut site.seats {
                seat.position -= shift;
            }
        }
    }

    /// Updates distance LOD (emission rate scaling, haze cutoff, and light culling) for every
    /// persistent fire site without creating or dropping instances or allocating per frame.
    pub fn step(&mut self, scene: &mut VfxScene, fire_lights: &mut FireLights, camera_eye: Vec3, dt: f32) {
        let _span = tracing::debug_span!("vfx_persistent_fires", sites = self.sites.len()).entered();
        for key in self.orphaned_lights.drain(..) {
            fire_lights.remove_keyed(key);
        }
        if dt.is_finite() && dt > 0.0 {
            fire_lights.advance_frame();
        }

        for site in &mut self.sites {
            let dist = (site.spec.center - camera_eye).length();
            let band = site.spec.lod.classify(dist);
            let haze_active = site.spec.heat_haze
                && site.spec.haze_strength_px > 0.0
                && dist <= site.spec.haze_cull_distance_m;
            site.last_distance_m = dist;
            site.last_band = band;
            site.last_haze_active = haze_active;

            let intensity = match band {
                PersistentFireBand::Near => 1.0,
                PersistentFireBand::Mid => 0.75,
                PersistentFireBand::Far => 0.45,
                PersistentFireBand::Culled => 0.0,
            };
            let haze_px = if haze_active {
                site.spec.haze_strength_px
            } else {
                0.0
            };

            for seat in &site.seats {
                if let Some(inst) = scene.instance_mut(seat.instance_id) {
                    inst.set_intensity(intensity);
                    inst.set_emitter_heat_haze(3, Some(haze_px));
                }
            }
        }
    }

    /// Evaluates active distance-culled flickering point lights belonging to site `id`, capped by
    /// the site's `light_budget` and `light_cull_distance_m`.
    #[must_use]
    pub fn active_light_candidates(
        &self,
        id: u64,
        fire_lights: &FireLights,
        camera_eye: Vec3,
    ) -> Vec<ParticleLight> {
        let Some(site) = self.sites.iter().find(|s| s.id == id) else {
            return Vec::new();
        };
        let max_d2 = site.spec.light_cull_distance_m * site.spec.light_cull_distance_m;
        let frame = fire_lights.frame();
        let mut ranked: Vec<(f32, ParticleLight)> = Vec::new();
        for seat in &site.seats {
            let Some(fire) = seat.light.and_then(|key| fire_lights.keyed(key)) else {
                continue;
            };
            let d2 = (fire.position - camera_eye).length_squared();
            if d2 > max_d2 {
                continue;
            }
            let Some(age) = frame.checked_sub(fire.start_frame) else {
                continue;
            };
            let sample = fire.light.sample(age);
            if sample.intensity <= 0.0 || fire.radius <= 0.0 {
                continue;
            }
            ranked.push((
                d2,
                ParticleLight {
                    position: fire.position,
                    color: [
                        sample.color[0] * sample.intensity,
                        sample.color[1] * sample.intensity,
                        sample.color[2] * sample.intensity,
                    ],
                    radius: fire.radius,
                },
            ));
        }
        ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
        ranked
            .into_iter()
            .take(site.spec.light_budget as usize)
            .map(|(_, light)| light)
            .collect()
    }

    /// Diagnostic report for persistent fire site `id`.
    #[must_use]
    pub fn site_report(
        &self,
        id: u64,
        scene: &VfxScene,
        fire_lights: &FireLights,
        camera_eye: Vec3,
    ) -> Option<PersistentFireSiteReport> {
        let site = self.sites.iter().find(|s| s.id == id)?;
        let live_particles = site
            .seats
            .iter()
            .filter_map(|seat| scene.instance(seat.instance_id))
            .map(|inst| inst.live_particles())
            .sum();
        let active_lights = self.active_light_candidates(id, fire_lights, camera_eye).len();
        Some(PersistentFireSiteReport {
            id: site.id,
            center: site.spec.center,
            distance_m: site.last_distance_m,
            lod_band: site.last_band,
            live_particles,
            particle_budget: site.spec.particle_budget,
            haze_active: site.last_haze_active,
            active_lights,
            seat_count: site.seats.len(),
        })
    }

    /// Diagnostic reports for all active persistent fire sites.
    #[must_use]
    pub fn reports(
        &self,
        scene: &VfxScene,
        fire_lights: &FireLights,
        camera_eye: Vec3,
    ) -> Vec<PersistentFireSiteReport> {
        self.sites
            .iter()
            .filter_map(|s| self.site_report(s.id, scene, fire_lights, camera_eye))
            .collect()
    }
}

/// `Update` system (before [`crate::plugin::tick_vfx_scene`]): ingests any entity carrying
/// [`PersistentFireSite`], removes sites whose host entity despawned, and updates distance LOD
/// and haze cutoffs for every persistent fire site.
pub fn drive_persistent_fires(
    view: Res<VfxView>,
    mut scene: ResMut<VfxScene>,
    mut sites: ResMut<PersistentFireSites>,
    mut fire_lights: ResMut<FireLights>,
    components: Query<(Entity, &PersistentFireSite, Option<&Transform>)>,
) {
    let mut seen = HashSet::new();
    for (entity, site_comp, transform) in &components {
        seen.insert(entity);
        if !sites.entity_sites.contains_key(&entity) {
            let mut spec = site_comp.spec;
            if let Some(tf) = transform {
                spec.center = tf.translation;
            }
            let id = sites.spawn(&mut scene, &mut fire_lights, spec);
            sites.entity_sites.insert(entity, id);
        }
    }
    let stale: Vec<Entity> = sites
        .entity_sites
        .keys()
        .copied()
        .filter(|e| !seen.contains(e))
        .collect();
    for entity in stale {
        if let Some(id) = sites.entity_sites.remove(&entity) {
            sites.remove(&mut scene, id);
        }
    }
    // `drive_fire_lights` already advances the ECS `FireLights` clock once per frame, so pass 0.0
    // here to update distance LOD & haze cutoffs without double-stepping `FireLights`.
    sites.step(&mut scene, &mut fire_lights, view.camera.eye, 0.0);
}

fn build_persistent_fire_def(
    name: &str,
    spec: &PersistentFireSiteSpec,
    per_seat_budget: u32,
) -> VfxSystemDef {
    let lod = spec.lod.sanitized();
    let haze_px = if spec.heat_haze {
        spec.haze_strength_px
    } else {
        0.0
    };

    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: name.to_string(),
        system: SystemModule {
            bounds: None,
            budget: per_seat_budget,
            lod: Some(LodDef {
                distances: vec![lod.near_m, lod.mid_m, lod.far_m, lod.cull_m],
                rate_scale: vec![1.0, 0.55, 0.22, 0.08, 0.0],
            }),
            parameters: Vec::new(),
            param_bindings: Vec::new(),
        },
        emitters: vec![
            // Emitter 0: continuous open-ended flames (`duration: None`).
            EmitterDef {
                name: "persistent_fire".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate(10.0),
                    lifetime: RangeDef { min: 0.55, max: 0.95 },
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: RangeDef { min: 0.2, max: 1.2 },
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Directional {
                            dir: (0.0, 0.0, 1.0),
                            spread: 18.0,
                            speed: RangeDef { min: 2.2, max: 4.5 },
                        },
                        inherit: 0.0,
                    },
                    size: RangeDef { min: 1.4, max: 2.6 },
                    rotation: RangeDef {
                        min: 0.0,
                        max: std::f32::consts::TAU,
                    },
                    spin: RangeDef { min: -1.4, max: 1.4 },
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#ff9b30".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, 3.2, 0.0),
                    drag: 1.6,
                    wind_response: 0.4,
                    wind_drag: 0.5,
                    size_over_life: vec![
                        FloatKey { t: 0.0, v: 0.7 },
                        FloatKey { t: 0.4, v: 1.2 },
                        FloatKey { t: 1.0, v: 0.45 },
                    ],
                    color_over_life: vec![
                        ColorKey {
                            t: 0.0,
                            color: "#ffe6a6".into(),
                        },
                        ColorKey {
                            t: 0.4,
                            color: "#ff7a18".into(),
                        },
                        ColorKey {
                            t: 1.0,
                            color: "#521404".into(),
                        },
                    ],
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 0.0 },
                        FloatKey { t: 0.15, v: 0.9 },
                        FloatKey { t: 0.75, v: 0.55 },
                        FloatKey { t: 1.0, v: 0.0 },
                    ],
                    ..UpdateModule::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::SoftDisc,
                    blend: BlendMode::Additive,
                    softness: 0.8,
                    alpha_scale: 0.85,
                    emissive: 4.5,
                    lit: false,
                    screen_floor_px: 2.0,
                    ..RenderModule::default()
                },
            },
            // Emitter 1: continuous rising smoke plume with LOD size compensation.
            EmitterDef {
                name: "persistent_smoke".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate(5.5),
                    lifetime: RangeDef { min: 3.2, max: 4.4 },
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: RangeDef { min: 0.4, max: 1.6 },
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Directional {
                            dir: (0.0, 0.0, 1.0),
                            spread: 22.0,
                            speed: RangeDef { min: 2.5, max: 5.0 },
                        },
                        inherit: 0.0,
                    },
                    size: RangeDef { min: 2.2, max: 3.6 },
                    rotation: RangeDef {
                        min: 0.0,
                        max: std::f32::consts::TAU,
                    },
                    spin: RangeDef { min: -0.5, max: 0.5 },
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#363330".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, 1.6, 0.0),
                    drag: 1.2,
                    wind_response: 0.9,
                    wind_drag: 0.65,
                    size_over_life: vec![
                        FloatKey { t: 0.0, v: 0.65 },
                        FloatKey { t: 0.45, v: 1.65 },
                        FloatKey { t: 1.0, v: 2.9 },
                    ],
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 0.0 },
                        FloatKey { t: 0.14, v: 0.7 },
                        FloatKey { t: 0.72, v: 0.42 },
                        FloatKey { t: 1.0, v: 0.0 },
                    ],
                    ..UpdateModule::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::Puff,
                    blend: BlendMode::Alpha,
                    softness: 1.5,
                    alpha_scale: 0.85,
                    lit: true,
                    self_shadow: 0.75,
                    screen_floor_px: 2.0,
                    ..RenderModule::default()
                },
            },
            // Emitter 2: rising glowing embers.
            EmitterDef {
                name: "persistent_embers".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate(4.5),
                    lifetime: RangeDef { min: 1.2, max: 2.2 },
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: RangeDef { min: 0.3, max: 1.5 },
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Directional {
                            dir: (0.0, 0.0, 1.0),
                            spread: 32.0,
                            speed: RangeDef { min: 3.0, max: 7.5 },
                        },
                        inherit: 0.0,
                    },
                    size: RangeDef { min: 0.07, max: 0.14 },
                    rotation: RangeDef::from(0.0),
                    spin: RangeDef::from(0.0),
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#ffbe55".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, 1.0, 0.0),
                    drag: 1.4,
                    wind_response: 1.0,
                    wind_drag: 0.8,
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 1.0 },
                        FloatKey { t: 0.75, v: 0.7 },
                        FloatKey { t: 1.0, v: 0.0 },
                    ],
                    ..UpdateModule::default()
                },
                render: RenderModule {
                    mode: RenderMode::Stretched,
                    sprite: SpriteId::Spark,
                    blend: BlendMode::Additive,
                    stretch: StretchDef {
                        velocity_scale: 0.04,
                        min_length: 0.18,
                    },
                    emissive: 6.0,
                    screen_floor_px: 1.5,
                    ..RenderModule::default()
                },
            },
            // Emitter 3: near-field heat haze (amplitude overridden to 0 past `haze_cull_distance_m`).
            EmitterDef {
                name: "persistent_haze".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate(5.0),
                    lifetime: RangeDef { min: 0.45, max: 0.65 },
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: RangeDef { min: 0.2, max: 1.0 },
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Directional {
                            dir: (0.0, 0.0, 1.0),
                            spread: 15.0,
                            speed: RangeDef { min: 2.0, max: 4.0 },
                        },
                        inherit: 0.0,
                    },
                    size: RangeDef { min: 2.4, max: 3.8 },
                    rotation: RangeDef::from(0.0),
                    spin: RangeDef::from(0.0),
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#ffffff".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, 2.5, 0.0),
                    drag: 1.5,
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 0.0 },
                        FloatKey { t: 0.2, v: 0.85 },
                        FloatKey { t: 0.8, v: 0.5 },
                        FloatKey { t: 1.0, v: 0.0 },
                    ],
                    ..UpdateModule::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::SoftDisc,
                    blend: BlendMode::Additive,
                    heat_haze: haze_px,
                    emissive: 1.0,
                    ..RenderModule::default()
                },
            },
        ],
    }
}

fn tangent_basis(normal: Vec3) -> (Vec3, Vec3) {
    let hint = if normal.y.abs() > 0.9 { Vec3::X } else { Vec3::Y };
    let t1 = normal.cross(hint).normalize_or(Vec3::X);
    let t2 = normal.cross(t1).normalize_or(Vec3::Z);
    (t1, t2)
}

fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VfxPlugin;

    #[test]
    fn lod_sanitizes_unordered_and_non_finite_thresholds() {
        let lod = PersistentFireLod {
            near_m: f32::NAN,
            mid_m: 10.0,
            far_m: 5.0,
            cull_m: 1.0,
        }
        .sanitized();
        assert!(lod.near_m < lod.mid_m && lod.mid_m < lod.far_m && lod.far_m < lod.cull_m);
        assert_eq!(lod.classify(0.0), PersistentFireBand::Near);
        assert_eq!(lod.classify(lod.near_m + 1.0), PersistentFireBand::Mid);
        assert_eq!(lod.classify(lod.mid_m + 1.0), PersistentFireBand::Far);
        assert_eq!(lod.classify(lod.cull_m + 1.0), PersistentFireBand::Culled);
        assert_eq!(lod.classify(f32::NAN), PersistentFireBand::Culled);
    }

    #[test]
    fn persistent_fire_component_auto_spawns_and_despawns_cleanly() {
        let mut app = App::new();
        app.add_plugins(VfxPlugin);
        let entity = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(12.0, 0.0, -8.0)),
                PersistentFireSite {
                    spec: PersistentFireSiteSpec {
                        fire_count: 2,
                        particle_budget: 128,
                        light_budget: 2,
                        ..PersistentFireSiteSpec::default()
                    },
                },
            ))
            .id();
        app.update();

        let sites = app.world().resource::<PersistentFireSites>();
        assert_eq!(sites.len(), 1);
        let reports = sites.reports(
            app.world().resource::<VfxScene>(),
            app.world().resource::<FireLights>(),
            Vec3::ZERO,
        );
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].center, Vec3::new(12.0, 0.0, -8.0));

        app.world_mut().despawn(entity);
        app.update();
        assert!(app.world().resource::<PersistentFireSites>().is_empty());
    }

    /// A site's lights are its own whatever other fires end, and they go with the site.
    #[test]
    fn site_lights_survive_other_fires_and_leave_with_the_site() {
        let mut scene = VfxScene::new(crate::scene::VfxLibrary::new());
        let mut lights = FireLights::default();
        let mut sites = PersistentFireSites::default();
        let brief = FireLightInstance {
            position: Vec3::new(900.0, 0.0, 0.0),
            radius: 10.0,
            light: FireLight {
                base_intensity: 1.0,
                color_temperature_k: 1800.0,
                flicker_depth: 0.2,
                flicker_hz: 5.0,
                seed: 1,
                lifetime_frames: 5,
            },
            start_frame: 0,
        };
        lights.spawn(brief);
        let spec = PersistentFireSiteSpec {
            fire_count: 2,
            light_budget: 2,
            ..PersistentFireSiteSpec::default()
        };
        let first = sites.spawn(&mut scene, &mut lights, spec);
        let second = sites.spawn(&mut scene, &mut lights, spec);
        for _ in 0..10 {
            lights.advance_frame();
        }
        assert_eq!(lights.fires().len(), 4, "the brief fire ended");
        for id in [first, second] {
            let seats = sites.active_light_candidates(id, &lights, Vec3::ZERO);
            assert_eq!(seats.len(), 2, "site {id}");
        }
        assert!(sites.remove(&mut scene, first));
        sites.step(&mut scene, &mut lights, Vec3::ZERO, 0.0);
        assert_eq!(lights.fires().len(), 2, "the removed site's lights are gone");
        assert_eq!(
            sites.active_light_candidates(second, &lights, Vec3::ZERO).len(),
            2
        );
        assert!(sites.remove(&mut scene, second));
        sites.step(&mut scene, &mut lights, Vec3::ZERO, 0.0);
        assert!(lights.fires().is_empty());
    }
}
