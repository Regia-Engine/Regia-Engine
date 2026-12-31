// SPDX-License-Identifier: MPL-2.0
//! Impact effect set: expanding shock-front ring with radial distortion edge, ballistic ejecta,
//! budgeted mesh debris, and optional flash / aftermath fire hand-off (`ADR-15935`).

use regia_app::prelude::*;
use regia_core::blast_front::{BlastFront, is_constant_speed};
use regia_core::math::{Vec3, det_sin_cos};

use crate::crash::{BlastGround, GroundHeight};
use crate::debris_mesh::{
    DebrisBursts, DebrisClass, DebrisClassSpec, DebrisClock, DebrisSpec, MAX_FRAGMENTS,
};
use crate::fire_light::FireLights;
use crate::format::{
    BlendMode, ColorKey, DepthCollisionDef, EmitterDef, FloatKey, InitModule, RangeDef, RenderMode,
    RenderModule, ShapeDef, SpawnMode, SpawnModule, SpriteId, StretchDef, SystemModule, UpdateModule,
    VFX_FORMAT_VERSION, VelocityDef, VelocityMode, VfxSystemDef,
};
use crate::impact_fx::far_flash::{FarFlashSpec, FarFlashes};
use crate::impact_fx::persistent_fire::{PersistentFireSiteSpec, PersistentFireSites};
use crate::scene::VfxScene;
use crate::sim::{DistortionMode, SpawnJob};

/// Internal shared library name for expanding shock-front rings.
const SHOCK_RING_SYSTEM: &str = "__regia_shock_front_ring";

/// Configuration for a shock-front ring expanding radially at a configured speed with a dust and
/// condensation rim plus a screen-space radial distortion edge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShockFrontRingSpec {
    /// World-space center of the expanding ring.
    pub center: Vec3,
    /// Unit normal of the plane in which the ring expands (typically `Vec3::Y`).
    pub normal: Vec3,
    /// Initial ring radius at trigger time (metres, >= 0).
    pub initial_radius_m: f32,
    /// Radial expansion speed (m/s, > 0). Radius at time `t` is `initial_radius_m + speed_mps * t`.
    /// `0` with a [`Self::charge_kg`] follows that blast's decaying front instead.
    pub speed_mps: f32,
    /// Effective free-air charge (kg TNT; a surface burst counts
    /// `regia_core::blast_front::SURFACE_BURST_FACTOR` times) whose front the ring follows when
    /// `speed_mps` is 0 (ADR-17526). 0, the default, names none.
    pub charge_kg: f32,
    /// Maximum expansion radius (metres, > `initial_radius_m`).
    pub max_radius_m: f32,
    /// Thickness of the dust/condensation/distortion rim (metres).
    pub ring_thickness_m: f32,
    /// Peak screen-space distortion offset at the shock edge (pixels, >= 0).
    pub distortion_px: f32,
    /// Condensation mist rim intensity (`0..=1`).
    pub condensation: f32,
    /// Ground dust ring intensity (`0..=1`).
    pub dust: f32,
    /// Perimeter segments sampled around the 360-degree ring (`8..=64`).
    pub ring_segments: u32,
    /// Deterministic seed.
    pub seed: u64,
}

impl Default for ShockFrontRingSpec {
    fn default() -> Self {
        Self {
            center: Vec3::ZERO,
            normal: Vec3::Y,
            initial_radius_m: 3.0,
            speed_mps: 343.0,
            charge_kg: 0.0,
            max_radius_m: 180.0,
            ring_thickness_m: 5.0,
            distortion_px: 14.0,
            condensation: 0.7,
            dust: 0.85,
            ring_segments: 28,
            seed: 1,
        }
    }
}

impl ShockFrontRingSpec {
    /// The decaying front the ring follows, or `None` for a constant `speed_mps`.
    #[must_use]
    pub fn front(&self) -> Option<BlastFront> {
        let charged = self.charge_kg.is_finite() && self.charge_kg > 0.0;
        (charged && !is_constant_speed(self.speed_mps)).then(|| BlastFront::new(self.charge_kg))
    }

    /// Radius (metres) and speed (m/s) of the ring `elapsed_s` seconds after its trigger. A
    /// decaying front is taken from the moment it passes `initial_radius_m`.
    #[must_use]
    pub fn radius_and_speed_at(&self, elapsed_s: f32) -> (f32, f32) {
        match self.front() {
            None => (self.initial_radius_m + self.speed_mps * elapsed_s, self.speed_mps),
            Some(front) => {
                let start = front.arrival_seconds(f64::from(self.initial_radius_m));
                let radius = front.radius(start + f64::from(elapsed_s));
                (radius as f32, front.speed_at(radius) as f32)
            }
        }
    }

    /// Total expansion duration in seconds: `(max_radius_m - initial_radius_m) / speed_mps`, or
    /// the decaying front's run between the two radii.
    #[must_use]
    pub fn duration_s(&self) -> f32 {
        if let Some(front) = self.front() {
            let run = front.arrival_seconds(f64::from(self.max_radius_m))
                - front.arrival_seconds(f64::from(self.initial_radius_m));
            return run.max(0.0) as f32;
        }
        let speed = self.speed_mps.max(1e-3);
        let span = (self.max_radius_m - self.initial_radius_m).max(0.0);
        span / speed
    }

    /// Sanitizes finite bounds for runtime simulation.
    fn sanitized(self) -> Self {
        let normal = if self.normal.is_finite() && self.normal.length_squared() > 1e-8 {
            self.normal.normalize()
        } else {
            Vec3::Y
        };
        let initial_radius_m = if self.initial_radius_m.is_finite() {
            self.initial_radius_m.max(0.0)
        } else {
            0.0
        };
        let speed_mps = if self.front().is_some() {
            0.0
        } else if self.speed_mps.is_finite() {
            self.speed_mps.clamp(0.1, 10_000.0)
        } else {
            343.0
        };
        let max_radius_m = if self.max_radius_m.is_finite() {
            self.max_radius_m.max(initial_radius_m + 0.5)
        } else {
            initial_radius_m + 100.0
        };
        let ring_thickness_m = if self.ring_thickness_m.is_finite() {
            self.ring_thickness_m.clamp(0.25, 200.0)
        } else {
            5.0
        };
        let distortion_px = if self.distortion_px.is_finite() {
            self.distortion_px.clamp(0.0, 96.0)
        } else {
            0.0
        };
        Self {
            center: if self.center.is_finite() {
                self.center
            } else {
                Vec3::ZERO
            },
            normal,
            initial_radius_m,
            speed_mps,
            charge_kg: self.charge_kg,
            max_radius_m,
            ring_thickness_m,
            distortion_px,
            condensation: if self.condensation.is_finite() {
                self.condensation.clamp(0.0, 1.0)
            } else {
                0.0
            },
            dust: if self.dust.is_finite() {
                self.dust.clamp(0.0, 1.0)
            } else {
                0.0
            },
            ring_segments: self.ring_segments.clamp(8, 64),
            seed: self.seed,
        }
    }
}

/// Live state of one expanding shock-front ring.
#[derive(Debug, Clone)]
pub struct ShockFrontRingState {
    id: u64,
    spec: ShockFrontRingSpec,
    elapsed_s: f32,
    radius_m: f32,
    instance_id: Option<u64>,
    step_count: u64,
}

impl ShockFrontRingState {
    /// Unique ring id.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Sanitized configuration for this ring.
    #[must_use]
    pub fn spec(&self) -> &ShockFrontRingSpec {
        &self.spec
    }

    /// Elapsed expansion time in seconds.
    #[must_use]
    pub fn elapsed_s(&self) -> f32 {
        self.elapsed_s
    }

    /// Current shock-front radius in metres ([`ShockFrontRingSpec::radius_and_speed_at`]).
    #[must_use]
    pub fn radius_m(&self) -> f32 {
        self.radius_m
    }

    /// Normalized expansion progress in `[0, 1]`.
    #[must_use]
    pub fn progress(&self) -> f32 {
        let span = (self.spec.max_radius_m - self.spec.initial_radius_m).max(1e-4);
        ((self.radius_m - self.spec.initial_radius_m) / span).clamp(0.0, 1.0)
    }

    /// Current distortion amplitude in pixels after distance fade.
    #[must_use]
    pub fn current_distortion_px(&self) -> f32 {
        let fade = 1.0 - smoothstep(0.65, 1.0, self.progress());
        self.spec.distortion_px * fade
    }
}

/// Active shock-front rings driven every frame.
#[derive(Resource, Debug, Default)]
pub struct ShockFrontRings {
    next_id: u64,
    rings: Vec<ShockFrontRingState>,
    ground: Option<GroundHeight>,
    /// Run the rings over the terrain of [`BlastGround`] and not in their flat plane (ADR-17543).
    /// Off by default.
    pub follow_ground: bool,
}

/// Moves `job` from the ring's plane onto the ground: the place it is at after `dt` keeps its
/// distance from `center` (so a ring on a hillside never outruns its front) and its height off
/// the plane becomes its height over the ground. A job off the terrain stays in the plane.
fn onto_ground(job: &mut SpawnJob, center: Vec3, normal: Vec3, ground: &GroundHeight, dt: f32) {
    let velocity = Vec3::from_array(job.velocity);
    let at = Vec3::from_array(job.position) + velocity * dt - center;
    let off = at.dot(normal);
    let radius = (at - normal * off).length();
    let out = at.with_y(0.0).normalize_or_zero();
    let height = |r: f32| ground.at(center.x + out.x * r, center.z + out.z * r);
    // The ground point `radius` from the center, by fixed-point steps from the level one.
    let mut run = radius;
    for _ in 0..4 {
        let Some(y) = height(run) else { return };
        let rise = y - center.y;
        run = (radius * radius - rise * rise).max(0.0).sqrt();
    }
    let Some(y) = height(run) else { return };
    let rise = y - center.y;
    // On a steep face the steps may not meet: pull the point in to the radius.
    let shrink = radius / run.hypot(rise).max(radius).max(1e-4);
    let to = center + (out * run + Vec3::Y * rise) * shrink + Vec3::Y * off;
    let from = to - velocity * dt;
    job.position = from.to_array();
    // The puffs that live on run along the slope there.
    let flat = velocity.dot(out);
    let look = (0.5 * flat * job.lifetime).max(1.0);
    if job.lifetime > 4.0 * dt
        && let Some(ahead) = height(run + look)
    {
        job.velocity[1] += (ahead - y) / look * flat;
    }
}

impl ShockFrontRings {
    /// The terrain the rings run over while [`Self::follow_ground`] is on.
    /// [`drive_shock_front_rings`] sets it from [`BlastGround`].
    pub fn set_ground(&mut self, ground: Option<GroundHeight>) {
        self.ground = ground;
    }

    /// Spawns a new shock-front ring and returns its id.
    pub fn spawn(&mut self, spec: ShockFrontRingSpec) -> u64 {
        let spec = spec.sanitized();
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.rings.push(ShockFrontRingState {
            id,
            radius_m: spec.initial_radius_m,
            spec,
            elapsed_s: 0.0,
            instance_id: None,
            step_count: 0,
        });
        id
    }

    /// Looks up a live ring by id.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&ShockFrontRingState> {
        self.rings.iter().find(|r| r.id == id)
    }

    /// All currently expanding rings.
    #[must_use]
    pub fn rings(&self) -> &[ShockFrontRingState] {
        &self.rings
    }

    /// Number of active rings.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rings.len()
    }

    /// True when no shock-front ring is active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rings.is_empty()
    }

    /// Shifts every active ring center by `-shift` on a floating-origin rebase.
    pub fn shift_origin(&mut self, shift: Vec3) {
        for ring in &mut self.rings {
            ring.spec.center -= shift;
        }
    }

    /// Advances every active ring by `dt` and pushes perimeter distortion-edge, condensation, and
    /// dust ring jobs into `scene`.
    pub fn step(&mut self, scene: &mut VfxScene, dt: f32) {
        let _span = tracing::debug_span!("vfx_shock_rings", count = self.rings.len()).entered();
        if self.rings.is_empty() || !dt.is_finite() || dt <= 0.0 {
            return;
        }
        ensure_shock_ring_system(scene);

        let mut finished = Vec::new();
        let mut distort_jobs = Vec::with_capacity(64);
        let mut cond_jobs = Vec::with_capacity(64);
        let mut dust_jobs = Vec::with_capacity(64);
        let ground = self.ground.clone().filter(|_| self.follow_ground);

        for ring in &mut self.rings {
            ring.elapsed_s += dt;
            let (radius_m, speed_mps) = ring.spec.radius_and_speed_at(ring.elapsed_s);
            ring.radius_m = radius_m;
            ring.step_count = ring.step_count.wrapping_add(1);

            if ring.radius_m > ring.spec.max_radius_m {
                if let Some(inst_id) = ring.instance_id.take() {
                    finished.push(inst_id);
                }
                continue;
            }

            if ring.instance_id.is_none_or(|id| scene.instance(id).is_none()) {
                let spawned = scene.spawn(
                    SHOCK_RING_SYSTEM,
                    ring.spec.center,
                    ring.spec.normal,
                    ring.spec.seed,
                );
                if let Some(inst_id) = spawned
                    && let Some(inst) = scene.instance_mut(inst_id)
                {
                    inst.set_distortion_mode(0, DistortionMode::ShockRing);
                }
                ring.instance_id = spawned;
            }

            let Some(inst_id) = ring.instance_id else {
                continue;
            };

            let progress = ring.progress();
            let fade = 1.0 - smoothstep(0.65, 1.0, progress);
            let distortion_px = ring.spec.distortion_px * fade;

            if let Some(inst) = scene.instance_mut(inst_id) {
                inst.set_transform(ring.spec.center, ring.spec.normal, dt);
                inst.set_distortion_mode(0, DistortionMode::ShockRing);
                inst.set_emitter_heat_haze(0, Some(distortion_px));
            }

            let (t1, t2) = ring_basis(ring.spec.normal);
            let segments = ring.spec.ring_segments;
            let chord = std::f32::consts::TAU * ring.radius_m / segments as f32;
            let card_size = ring.spec.ring_thickness_m.max(chord * 1.45);
            let distort_life = (dt * 1.45).max(0.012);
            // Place distortion cards one step behind the target radius with radial velocity
            // `speed_mps`, so immediately after GPU `update` runs (+dt) they land on `ring.radius_m`.
            let pre_radius = (ring.radius_m - speed_mps * dt).max(0.05);

            distort_jobs.clear();
            cond_jobs.clear();
            dust_jobs.clear();

            for seg in 0..segments {
                let h = mix64(
                    ring.spec
                        .seed
                        .wrapping_add(ring.step_count.wrapping_mul(0x9e37_79b9_7f4a_7c15))
                        .wrapping_add(u64::from(seg).wrapping_mul(0xbf58_476d_1ce4_e5b9)),
                );
                let unit = |shift: u32| ((h >> shift) & 0xFFFF) as f32 / 65536.0;
                let angle = (seg as f32 / segments as f32) * std::f32::consts::TAU;
                let (s, c) = det_sin_cos(angle);
                let outward = (t1 * c + t2 * s).normalize_or(t1);

                if distortion_px > 0.05 {
                    let pos = ring.spec.center
                        + outward * pre_radius
                        + ring.spec.normal * (ring.spec.ring_thickness_m * 0.25);
                    let vel = outward * speed_mps;
                    distort_jobs.push(SpawnJob {
                        position: pos.to_array(),
                        velocity: vel.to_array(),
                        lifetime: distort_life,
                        size: card_size,
                        rotation: 0.0,
                        spin: 0.0,
                        color: [1.0, 1.0, 1.0, 1.0],
                        phase: 0.0,
                        initial_age: 0.0,
                    });
                }

                // Emit condensation and dust puffs around the expanding front every second step
                // (or every step for short bursts) so particle counts stay bounded.
                let emit_plume = ring.step_count.is_multiple_of(2) || ring.elapsed_s < 0.06;
                if emit_plume && ring.spec.condensation > 0.01 {
                    let jitter_a = angle + (unit(0) - 0.5) * (std::f32::consts::TAU / segments as f32);
                    let (js, jc) = det_sin_cos(jitter_a);
                    let dir = (t1 * jc + t2 * js).normalize_or(outward);
                    let pos = ring.spec.center
                        + dir * (ring.radius_m * (0.94 + 0.05 * unit(16)))
                        + ring.spec.normal * (ring.spec.ring_thickness_m * (0.35 + 0.4 * unit(32)));
                    let vel = dir * (speed_mps * 0.22) + ring.spec.normal * (2.5 + 3.0 * unit(48));
                    cond_jobs.push(SpawnJob {
                        position: pos.to_array(),
                        velocity: vel.to_array(),
                        lifetime: 0.35 + 0.25 * unit(8),
                        size: ring.spec.ring_thickness_m * (0.85 + 0.5 * unit(24)),
                        rotation: unit(40) * std::f32::consts::TAU,
                        spin: (unit(4) - 0.5) * 1.6,
                        color: [0.92, 0.95, 0.98, 0.45 * ring.spec.condensation * fade],
                        phase: 0.0,
                        initial_age: 0.0,
                    });
                }

                if emit_plume && ring.spec.dust > 0.01 {
                    let jitter_a = angle + (unit(12) - 0.5) * (std::f32::consts::TAU / segments as f32);
                    let (js, jc) = det_sin_cos(jitter_a);
                    let dir = (t1 * jc + t2 * js).normalize_or(outward);
                    let pos = ring.spec.center
                        + dir * (ring.radius_m * (0.90 + 0.08 * unit(20)))
                        + ring.spec.normal * (ring.spec.ring_thickness_m * (0.15 + 0.25 * unit(28)));
                    let vel = dir * (speed_mps * 0.16) + ring.spec.normal * (3.5 + 5.0 * unit(36));
                    dust_jobs.push(SpawnJob {
                        position: pos.to_array(),
                        velocity: vel.to_array(),
                        lifetime: 1.4 + 1.2 * unit(44),
                        size: ring.spec.ring_thickness_m * (1.0 + 0.65 * unit(52)),
                        rotation: unit(2) * std::f32::consts::TAU,
                        spin: (unit(18) - 0.5) * 1.2,
                        color: [0.58, 0.52, 0.44, 0.65 * ring.spec.dust * fade],
                        phase: 0.0,
                        initial_age: 0.0,
                    });
                }
            }

            if let Some(ground) = &ground {
                for job in distort_jobs
                    .iter_mut()
                    .chain(&mut cond_jobs)
                    .chain(&mut dust_jobs)
                {
                    onto_ground(job, ring.spec.center, ring.spec.normal, ground, dt);
                }
            }

            if !distort_jobs.is_empty() {
                scene.push_direct_jobs(inst_id, 0, &distort_jobs);
            }
            if !cond_jobs.is_empty() {
                scene.push_direct_jobs(inst_id, 1, &cond_jobs);
            }
            if !dust_jobs.is_empty() {
                scene.push_direct_jobs(inst_id, 2, &dust_jobs);
            }
        }

        for inst_id in finished {
            if let Some(inst) = scene.instance_mut(inst_id) {
                inst.set_emitter_heat_haze(0, Some(0.0));
            }
            scene.stop(inst_id);
        }
        self.rings.retain(|r| r.radius_m <= r.spec.max_radius_m);
    }
}

/// `Update` system (before [`crate::plugin::tick_vfx_scene`]): steps all active [`ShockFrontRings`].
pub fn drive_shock_front_rings(
    time: Res<Time>,
    mut scene: ResMut<VfxScene>,
    mut rings: ResMut<ShockFrontRings>,
    ground: Option<Res<BlastGround>>,
) {
    if rings.follow_ground {
        rings.set_ground(ground.and_then(|g| g.height.clone()));
    }
    rings.step(&mut scene, time.delta_secs());
}

/// Ballistic ejecta layer specification for an [`ImpactEffectSetSpec`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImpactEjectaSpec {
    /// Burst particle count.
    pub count: u32,
    /// Minimum launch speed (m/s).
    pub speed_min_mps: f32,
    /// Maximum launch speed (m/s).
    pub speed_max_mps: f32,
    /// Ejecta launch cone half-angle around the impact normal (degrees, `5..=85`).
    pub cone_angle_deg: f32,
    /// Ejecta particle lifetime (seconds).
    pub lifetime_s: f32,
    /// Spatial scale multiplier.
    pub scale: f32,
    /// Deterministic seed.
    pub seed: u64,
}

impl Default for ImpactEjectaSpec {
    fn default() -> Self {
        Self {
            count: 140,
            speed_min_mps: 20.0,
            speed_max_mps: 85.0,
            cone_angle_deg: 55.0,
            lifetime_s: 4.5,
            scale: 1.5,
            seed: 2,
        }
    }
}

/// Ballistic mesh-debris layer specification for an [`ImpactEffectSetSpec`], bridging into
/// [`DebrisBursts`] under a strict fragment budget.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImpactDebrisSpec {
    /// Requested debris fragment count.
    pub count: u32,
    /// Hard fragment budget cap for this impact burst.
    pub fragment_budget: u32,
    /// Minimum launch speed (m/s).
    pub speed_min_mps: f32,
    /// Maximum launch speed (m/s).
    pub speed_max_mps: f32,
    /// Minimum fragment size (metres).
    pub scale_min: f32,
    /// Maximum fragment size (metres).
    pub scale_max: f32,
    /// Fragment lifetime (seconds).
    pub lifetime_s: f32,
    /// Deterministic seed.
    pub seed: u64,
}

impl Default for ImpactDebrisSpec {
    fn default() -> Self {
        Self {
            count: 64,
            fragment_budget: 64,
            speed_min_mps: 16.0,
            speed_max_mps: 65.0,
            scale_min: 0.2,
            scale_max: 1.1,
            lifetime_s: 12.0,
            seed: 3,
        }
    }
}

/// Coordinated impact effect set combining an expanding shock-front ring, ballistic ejecta,
/// budgeted mesh debris, an optional bright impact flash, and optional persistent aftermath fire.
#[derive(Debug, Clone, PartialEq)]
pub struct ImpactEffectSetSpec {
    /// World-space impact origin.
    pub center: Vec3,
    /// Surface normal at the impact site.
    pub normal: Vec3,
    /// Optional expanding shock-front ring (dust/condensation + radial distortion edge).
    pub shock_ring: Option<ShockFrontRingSpec>,
    /// Optional ballistic particle ejecta curtain.
    pub ejecta: Option<ImpactEjectaSpec>,
    /// Optional ballistic mesh debris burst (into [`DebrisBursts`]).
    pub debris: Option<ImpactDebrisSpec>,
    /// Optional bright far/impact flash (into [`FarFlashes`]).
    pub flash: Option<FarFlashSpec>,
    /// Optional long-running aftermath fire and smoke site (into [`PersistentFireSites`]).
    pub persistent_fire: Option<PersistentFireSiteSpec>,
}

impl Default for ImpactEffectSetSpec {
    fn default() -> Self {
        Self {
            center: Vec3::ZERO,
            normal: Vec3::Y,
            shock_ring: Some(ShockFrontRingSpec::default()),
            ejecta: Some(ImpactEjectaSpec::default()),
            debris: Some(ImpactDebrisSpec::default()),
            flash: None,
            persistent_fire: None,
        }
    }
}

/// Handles returned by [`spawn_impact_effect_set`] for each spawned impact layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImpactEffectHandle {
    /// Active shock-front ring id in [`ShockFrontRings`].
    pub shock_ring_id: Option<u64>,
    /// Active ejecta instance id in [`VfxScene`].
    pub ejecta_instance_id: Option<u64>,
    /// Active debris burst id in [`DebrisBursts`].
    pub debris_burst_id: Option<u64>,
    /// Active flash id in [`FarFlashes`].
    pub flash_id: Option<u64>,
    /// Active persistent fire site id in [`PersistentFireSites`].
    pub fire_site_id: Option<u64>,
}

/// Spawns all enabled layers of an [`ImpactEffectSetSpec`] into the ECS `world` resources.
pub fn spawn_impact_effect_set(world: &mut World, spec: &ImpactEffectSetSpec) -> ImpactEffectHandle {
    let _span = tracing::info_span!("vfx_spawn_impact_set").entered();
    let normal = if spec.normal.is_finite() && spec.normal.length_squared() > 1e-8 {
        spec.normal.normalize()
    } else {
        Vec3::Y
    };
    let mut handle = ImpactEffectHandle::default();

    if let Some(mut ring_spec) = spec.shock_ring {
        if !ring_spec.center.is_finite() {
            ring_spec.center = spec.center;
        }
        if let Some(mut rings) = world.get_resource_mut::<ShockFrontRings>() {
            handle.shock_ring_id = Some(rings.spawn(ring_spec));
        }
    }

    if let Some(ejecta) = spec.ejecta
        && let Some(mut scene) = world.get_resource_mut::<VfxScene>()
    {
        let def_name = super::shared_def(scene.library_mut(), "__regia_impact_ejecta_", |name| {
            build_ejecta_def(name, &ejecta)
        });
        if let Some(def_name) = def_name
            && let Some(id) = scene.spawn(&def_name, spec.center, normal, ejecta.seed)
        {
            if let Some(inst) = scene.instance_mut(id) {
                inst.set_scale(ejecta.scale.clamp(0.1, 20.0));
            }
            handle.ejecta_instance_id = Some(id);
        }
    }

    if let Some(debris_spec) = spec.debris {
        let start_frame = world.get_resource::<DebrisClock>().map_or(0, |clock| clock.frame);
        let budget = debris_spec
            .count
            .min(debris_spec.fragment_budget)
            .min(MAX_FRAGMENTS);
        if budget > 0
            && let Some(mut bursts) = world.get_resource_mut::<DebrisBursts>()
        {
            let chunks = (budget / 4).max(1).min(budget);
            let splinters = (budget / 3).min(budget.saturating_sub(chunks));
            let clods = budget.saturating_sub(chunks + splinters);
            let spd_lo = debris_spec.speed_min_mps.clamp(1.0, 500.0);
            let spd_hi = debris_spec.speed_max_mps.clamp(spd_lo, 800.0);
            let sz_lo = debris_spec.scale_min.clamp(0.05, 10.0);
            let sz_hi = debris_spec.scale_max.clamp(sz_lo, 20.0);
            let life = Some(debris_spec.lifetime_s.clamp(0.5, 600.0));

            let mut classes = Vec::new();
            if chunks > 0 {
                classes.push(DebrisClassSpec {
                    class: DebrisClass::Stone,
                    count: chunks,
                    size: [sz_lo * 1.4, sz_hi],
                    speed: [spd_lo, spd_hi * 0.7],
                    drag: 0.08,
                    burial: 0.25,
                    molten_fraction: 0.25,
                    lifetime_s: life,
                    variants: 4,
                });
            }
            if splinters > 0 {
                classes.push(DebrisClassSpec {
                    class: DebrisClass::Hardware,
                    count: splinters,
                    size: [sz_lo, sz_hi * 0.7],
                    speed: [spd_lo * 1.1, spd_hi],
                    drag: 0.14,
                    burial: 0.15,
                    molten_fraction: 0.15,
                    lifetime_s: life,
                    variants: 4,
                });
            }
            if clods > 0 {
                classes.push(DebrisClassSpec {
                    class: DebrisClass::Earth,
                    count: clods,
                    size: [sz_lo * 0.8, sz_hi * 0.65],
                    speed: [spd_lo * 0.85, spd_hi * 0.85],
                    drag: 0.18,
                    burial: 0.35,
                    molten_fraction: 0.0,
                    lifetime_s: life,
                    variants: 4,
                });
            }

            let ground_y = spec.center.y;
            let full_spec = DebrisSpec {
                origin: spec.center + normal * 0.5,
                start_frame,
                fps: 60.0,
                seed: debris_spec.seed,
                gravity: 9.81,
                elevation: [0.22, 1.25],
                fade_s: 1.5,
                friction: 0.65,
                classes,
                cheap: false,
            };
            if let Ok(burst_id) = bursts.spawn(full_spec, &|_, _| ground_y) {
                handle.debris_burst_id = Some(burst_id);
            }
        }
    }

    if let Some(flash_spec) = spec.flash
        && let Some(mut flashes) = world.get_resource_mut::<FarFlashes>()
    {
        handle.flash_id = Some(flashes.trigger(flash_spec));
    }

    if let Some(fire_spec) = spec.persistent_fire
        && world.contains_resource::<VfxScene>()
        && world.contains_resource::<PersistentFireSites>()
        && world.contains_resource::<FireLights>()
    {
        let site_id = world.resource_scope(|world, mut sites: Mut<PersistentFireSites>| {
            world.resource_scope(|world, mut scene: Mut<VfxScene>| {
                let mut lights = world.resource_mut::<FireLights>();
                sites.spawn(&mut scene, &mut lights, fire_spec)
            })
        });
        handle.fire_site_id = Some(site_id);
    }

    handle
}

fn ensure_shock_ring_system(scene: &mut VfxScene) {
    if scene.library().index(SHOCK_RING_SYSTEM).is_some() {
        return;
    }
    let def = VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: SHOCK_RING_SYSTEM.to_string(),
        system: SystemModule {
            bounds: None,
            budget: 4096,
            lod: None,
            parameters: Vec::new(),
            param_bindings: Vec::new(),
        },
        emitters: vec![
            // Emitter 0: radial shock-front distortion edge cards.
            EmitterDef {
                name: "shock_distortion".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate(0.0),
                    lifetime: RangeDef::from(0.05),
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Point,
                    velocity: VelocityDef::default(),
                    size: RangeDef::from(4.0),
                    rotation: RangeDef::from(0.0),
                    spin: RangeDef::from(0.0),
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#ffffff".into(),
                    }],
                },
                update: UpdateModule::default(),
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::SoftDisc,
                    blend: BlendMode::Additive,
                    heat_haze: 14.0,
                    emissive: 1.0,
                    ..RenderModule::default()
                },
            },
            // Emitter 1: expanding bright condensation mist rim.
            EmitterDef {
                name: "shock_condensation".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate(0.0),
                    lifetime: RangeDef::from(0.5),
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Point,
                    velocity: VelocityDef::default(),
                    size: RangeDef::from(4.0),
                    rotation: RangeDef::from(0.0),
                    spin: RangeDef::from(0.0),
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#ebf2f8".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, 1.5, 0.0),
                    drag: 3.2,
                    size_over_life: vec![
                        FloatKey { t: 0.0, v: 0.7 },
                        FloatKey { t: 0.5, v: 1.3 },
                        FloatKey { t: 1.0, v: 1.8 },
                    ],
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 0.0 },
                        FloatKey { t: 0.15, v: 1.0 },
                        FloatKey { t: 1.0, v: 0.0 },
                    ],
                    ..UpdateModule::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::Puff,
                    blend: BlendMode::Alpha,
                    softness: 1.4,
                    alpha_scale: 0.9,
                    lit: true,
                    self_shadow: 0.35,
                    ..RenderModule::default()
                },
            },
            // Emitter 2: rolling ground dust wall behind the shock front.
            EmitterDef {
                name: "shock_dust".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate(0.0),
                    lifetime: RangeDef::from(2.0),
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Point,
                    velocity: VelocityDef::default(),
                    size: RangeDef::from(5.0),
                    rotation: RangeDef::from(0.0),
                    spin: RangeDef::from(0.0),
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#8f806d".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, -1.2, 0.0),
                    drag: 1.9,
                    wind_response: 0.85,
                    wind_drag: 0.5,
                    size_over_life: vec![
                        FloatKey { t: 0.0, v: 0.65 },
                        FloatKey { t: 0.4, v: 1.4 },
                        FloatKey { t: 1.0, v: 2.3 },
                    ],
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 0.0 },
                        FloatKey { t: 0.12, v: 0.9 },
                        FloatKey { t: 0.7, v: 0.5 },
                        FloatKey { t: 1.0, v: 0.0 },
                    ],
                    ..UpdateModule::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::Puff,
                    blend: BlendMode::Alpha,
                    softness: 1.6,
                    alpha_scale: 0.95,
                    lit: true,
                    self_shadow: 0.72,
                    ..RenderModule::default()
                },
            },
        ],
    };
    let _ = scene.library_mut().add(def);
}

fn build_ejecta_def(name: &str, spec: &ImpactEjectaSpec) -> VfxSystemDef {
    let count = spec.count.clamp(4, 2048);
    let spd_lo = spec.speed_min_mps.clamp(2.0, 500.0);
    let spd_hi = spec.speed_max_mps.clamp(spd_lo, 800.0);
    let angle = spec.cone_angle_deg.clamp(5.0, 85.0);
    let life = spec.lifetime_s.clamp(0.4, 30.0);
    let hot_count = (count / 3).max(4);

    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: name.to_string(),
        system: SystemModule {
            bounds: None,
            budget: (count + hot_count).clamp(16, 4096),
            lod: None,
            parameters: Vec::new(),
            param_bindings: Vec::new(),
        },
        emitters: vec![
            // Ballistic dirt and rock ejecta clods.
            EmitterDef {
                name: "ejecta_clods".into(),
                delay: 0.0,
                duration: Some(0.1),
                spawn: SpawnModule {
                    mode: SpawnMode::Burst(count),
                    lifetime: RangeDef {
                        min: life * 0.65,
                        max: life,
                    },
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Cone {
                        angle,
                        length: RangeDef { min: 0.5, max: 3.0 },
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Directional {
                            dir: (0.0, 0.0, 1.0),
                            spread: angle,
                            speed: RangeDef {
                                min: spd_lo,
                                max: spd_hi,
                            },
                        },
                        inherit: 0.0,
                    },
                    size: RangeDef { min: 0.35, max: 1.3 },
                    rotation: RangeDef {
                        min: 0.0,
                        max: std::f32::consts::TAU,
                    },
                    spin: RangeDef { min: -4.0, max: 4.0 },
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#574a3d".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, -9.81, 0.0),
                    drag: 0.35,
                    depth_collision: Some(DepthCollisionDef {
                        kill: false,
                        offset: 0.15,
                    }),
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 0.95 },
                        FloatKey { t: 0.8, v: 0.75 },
                        FloatKey { t: 1.0, v: 0.0 },
                    ],
                    ..UpdateModule::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::Puff,
                    blend: BlendMode::Alpha,
                    softness: 0.4,
                    lit: true,
                    self_shadow: 0.75,
                    ..RenderModule::default()
                },
            },
            // Glowing velocity-stretched incandescent impact sparks.
            EmitterDef {
                name: "ejecta_sparks".into(),
                delay: 0.0,
                duration: Some(0.1),
                spawn: SpawnModule {
                    mode: SpawnMode::Burst(hot_count),
                    lifetime: RangeDef {
                        min: life * 0.3,
                        max: life * 0.65,
                    },
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: RangeDef { min: 0.2, max: 2.0 },
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Directional {
                            dir: (0.0, 0.0, 1.0),
                            spread: angle,
                            speed: RangeDef {
                                min: spd_lo * 1.15,
                                max: spd_hi * 1.3,
                            },
                        },
                        inherit: 0.0,
                    },
                    size: RangeDef { min: 0.12, max: 0.28 },
                    rotation: RangeDef::from(0.0),
                    spin: RangeDef::from(0.0),
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#ffbe5c".into(),
                    }],
                },
                update: UpdateModule {
                    gravity: (0.0, -9.81, 0.0),
                    drag: 0.5,
                    alpha_over_life: vec![
                        FloatKey { t: 0.0, v: 1.0 },
                        FloatKey { t: 0.7, v: 0.6 },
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
                        min_length: 0.4,
                    },
                    emissive: 8.0,
                    screen_floor_px: 1.5,
                    ..RenderModule::default()
                },
            },
        ],
    }
}

fn ring_basis(normal: Vec3) -> (Vec3, Vec3) {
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

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if edge1 <= edge0 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::VfxLibrary;

    #[test]
    fn shock_ring_expands_at_exact_configured_speed_and_rebases() {
        let mut scene = VfxScene::new(VfxLibrary::new());
        let mut rings = ShockFrontRings::default();
        let id = rings.spawn(ShockFrontRingSpec {
            center: Vec3::new(100.0, 0.0, -50.0),
            initial_radius_m: 4.0,
            speed_mps: 250.0,
            max_radius_m: 120.0,
            distortion_px: 16.0,
            ..ShockFrontRingSpec::default()
        });
        rings.shift_origin(Vec3::new(100.0, 0.0, -50.0));
        assert_eq!(rings.get(id).expect("ring").spec().center, Vec3::ZERO);

        let dt = 1.0 / 60.0;
        for step in 1..=12 {
            rings.step(&mut scene, dt);
            let ring = rings.get(id).expect("ring still active");
            let expected = 4.0 + 250.0 * (step as f32 * dt);
            assert!((ring.radius_m() - expected).abs() < 1e-3);
            assert!(ring.current_distortion_px() > 0.0);
        }
    }
}
