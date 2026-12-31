// SPDX-License-Identifier: MPL-2.0
//! The ECS bridge of the water bodies.
//!
//! ```text
//! FixedUpdate: advance_water_clock (one tick per fixed step)
//! Update:      ensure_water_renderer (once a RenderDevice exists; on a warm worker when the
//!              warm queue runs, ADR-11028);
//!              sync_terrain_water (one runtime body per terrain water plane, ADR-1620)
//! Render:      extract_frame → sync_water (bodies, clock, tier, sky; layer installed) → render
//! ```
//!
//! # Terrain water planes in the runtime frame (ADR-1620)
//!
//! A [`crate::Terrain`] with a [`crate::WaterPlane`] (ADR-1237) gets a runtime [`WaterBody`]: a
//! plane over the whole map at the plane's level, with a look derived from the plane's colors and
//! ripples ([`terrain_plane_body`]). It lives on its own entity tagged [`TerrainWater`], so the
//! agent and gameplay see it like any body (`water.state`, `water.surface`, `water.set` for its
//! look or swell). When the terrain's plane changes, the body's shape and look follow and its
//! swell, obstacles and ice stay; when the plane goes, so does the body.

use regia_app::prelude::*;
use regia_ecs::ecs::system::SystemParam;
use regia_render::{ExtractedFrame, RenderDevice, RenderSettings, RuntimeRenderer};
use serde::Serialize;

use std::sync::Arc;

use super::gpu::{WaterDebug, WaterRenderer};
use super::shore::{DEFAULT_SWELL_PERIOD, ShoreField, WaterShore};
use super::{WaterBody, WaterClock, WaterLook, WaterTier, tier_for_preset};
use crate::{Terrain, WaterPlane};

/// Host and agent switches for the water.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WaterSettings {
    /// `false` draws no water (the bodies stay).
    pub enabled: bool,
    /// Forced tier; `None` follows the render preset ([`tier_for_preset`]; a customised profile
    /// gets High when it keeps screen-space reflections on, Low otherwise).
    pub tier: Option<WaterTier>,
    /// Debug view (agent `water.set { debug }`).
    pub debug: WaterDebug,
    /// Each terrain's shoreline water plane gets a runtime body ([`TerrainWater`]); `false`
    /// removes those bodies (agent `water.set { terrain_planes }`).
    pub terrain_planes: bool,
    /// Shore fields ([`super::WaterShore`], spec 87) shoal the swell, add shore and breaker foam
    /// and make dry land answer no water; `false` ignores them everywhere and keeps the bakes
    /// (agent `water.set { shore }`).
    pub shore: bool,
    /// Use the shore travel time and heading to turn the swell, adjust its amplitude and
    /// let crests run up a gentle beach (ADR-16308, ADR-17351). Off by default. Low draws
    /// the unrefracted swell either way (agent `water.set { shore_refraction }`).
    pub shore_refraction: bool,
    /// Draw the FFT ocean on High and Ultra ([`super::FftOcean`], ADR-1969); `false` draws the
    /// swell alone. Queries keep answering the ocean, so gameplay does not depend on it (agent
    /// `water.set { ocean_draw }`).
    pub ocean_draw: bool,
    /// The eye under a plane body's surface sees the water column fog the scene and the surface
    /// from below (ADR-2342; off by default); `false` draws nothing from below, as before (agent
    /// `water.set { underwater }`).
    pub underwater: bool,
    /// Time the water draw on the GPU every this many frames (0 = never; agent
    /// `water.set { gpu_timing }`). Each timing is one extra draw into a private target and waits
    /// for the GPU: a diagnostic, not a shipped setting.
    pub gpu_timing: u32,
    /// The ring grid is drawn as index ranges and a range outside the camera's frustum is left
    /// out (ADR-2342; off by default; agent `water.set { ring_culling }`). The picture is the same
    /// either way.
    pub ring_culling: bool,
    /// Each ring of the swell grid snaps on its own lattice, so the far rings move rarely and by
    /// whole steps (ADR-2342; off by default: it moves the far vertices; agent
    /// `water.set { ring_snap }`).
    pub ring_snap: bool,
    /// Surface and ray queries answer the surface the tier draws rather than the full one
    /// (ADR-2843; off by default): on Low, or with `ocean_draw` off, an ocean plane answers its
    /// swell or the ocean's stand-in, and a swell answers only the waves the tier draws, so a
    /// floater rides the drawn water. Off, gameplay is the same on every tier and machine, which
    /// is what a networked game needs (agent `water.set { queries_follow_tier }`).
    pub queries_follow_tier: bool,
    /// Floaters leave wakes and ripples on the surface ([`super::wake::WakeField`], ADR-15176);
    /// `false` disables emission, query offsets and vertex displacement while retaining
    /// the existing patches (agent `water.set { wake }`).
    pub wake: bool,
    /// Seconds in which an object that left the water loses half of its wetness
    /// (`regia_scene::weather::ObjectWetness`, spec 99 § 18.6). 0 = off: objects never look wet
    /// from the water they were in. Rendering only (agent `water.set { dry_half_life_s }`).
    pub dry_half_life_s: f32,
}

impl Default for WaterSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            tier: None,
            debug: WaterDebug::Off,
            terrain_planes: true,
            shore: true,
            shore_refraction: false,
            ocean_draw: true,
            underwater: false,
            gpu_timing: 0,
            ring_culling: false,
            ring_snap: false,
            queries_follow_tier: false,
            wake: true,
            dry_half_life_s: 4.5,
        }
    }
}

impl WaterSettings {
    /// The tier and the `ocean_draw` switch queries answer for: `None` unless
    /// [`Self::queries_follow_tier`] is on (ADR-2843).
    #[must_use]
    pub fn query_tier(&self, render: Option<&RenderSettings>) -> Option<(WaterTier, bool)> {
        self.queries_follow_tier
            .then(|| (self.effective_tier(render), self.ocean_draw))
    }

    /// The tier in effect under `render` (or High without render settings).
    #[must_use]
    pub fn effective_tier(&self, render: Option<&RenderSettings>) -> WaterTier {
        if let Some(tier) = self.tier {
            return tier;
        }
        match render {
            Some(settings) => match settings.preset() {
                Some(preset) => tier_for_preset(preset),
                None if settings.profile.ssr && settings.profile.screen_space_refraction => WaterTier::High,
                None => WaterTier::Low,
            },
            None => WaterTier::High,
        }
    }
}

/// The water's GPU renderer, inserted once the render device exists.
#[derive(Resource, Clone, Debug)]
pub struct WaterState {
    /// The renderer whose layer the runtime frame draws.
    pub renderer: WaterRenderer,
    /// The tier the last frame used.
    pub tier: WaterTier,
}

/// Adds the water bodies to an app with `regia_render`'s runtime path.
///
/// Spawn entities with a [`WaterBody`]; the plugin draws every one of them (up to
/// [`super::MAX_BODIES`], in entity order) from the first frame after the render device exists.
#[derive(Default)]
pub struct WaterPlugin;

/// Device recovery (ADR-11031): the water renderer goes with the lost device;
/// `ensure_water_renderer` makes it again on the new one.
fn drop_gpu_for_device_recovery(world: &mut World) {
    world.remove_resource::<WaterState>();
    // A warm job still in flight compiles on the lost device and fills the slot it holds: a fresh
    // slot and in-flight flag leave that job nothing the next update reads, so the new device
    // queues its own job.
    if let Some(mut warm) = world.get_resource_mut::<WaterRendererWarm>() {
        let build = warm.build;
        *warm = WaterRendererWarm {
            build,
            ..WaterRendererWarm::default()
        };
    }
}

impl Plugin for WaterPlugin {
    fn build(&self, app: &mut App) {
        regia_render::add_device_recovery_hook(app, "regia_terrain.water", drop_gpu_for_device_recovery);
        if !app.has_plugin(std::any::type_name::<crate::shallow_water::ShallowWaterPlugin>()) {
            app.add_plugins(crate::shallow_water::ShallowWaterPlugin);
        }
        app.init_resource::<WaterSettings>()
            .init_resource::<WaterClock>()
            .init_resource::<super::SeaWind>()
            .init_resource::<super::WaterDrawnOceans>()
            .init_resource::<super::WakeField>()
            .init_resource::<super::SwashSettings>()
            .init_resource::<super::SwashWetnessMask>()
            .init_resource::<super::ContactRippleField>()
            .init_resource::<super::WaterOffscreenReflection>()
            .init_resource::<regia_render::WaterReflectionQueue>()
            .init_resource::<crate::wave_wet_live::WetMaterialTable>()
            .init_resource::<crate::wave_wet_live::WaveWetLive>()
            // Authored bodies save with the level (scene format v16); terrain-derived ones carry
            // no `EntityGuid`, so snapshots skip them.
            .register_type::<WaterBody>()
            .add_systems(
                FixedUpdate,
                (
                    advance_water_clock,
                    super::tick_contact_ripples.after(advance_water_clock),
                ),
            )
            // Queries that follow the drawn surface read a cached drawn body (ADR-3251).
            .add_systems(PreUpdate, super::cache_drawn_water)
            .add_systems(
                PostUpdate,
                sync_water_body_submersion
                    .in_set(PostUpdateSet::Visibility)
                    .before(regia_render::underwater_optics::update_water_camera),
            )
            .add_systems(
                Update,
                (
                    ensure_water_renderer,
                    sync_terrain_water,
                    super::apply_weather_sea.after(sync_terrain_water),
                ),
            )
            .add_systems(
                Render,
                (
                    sync_water
                        .after(regia_render::extract_frame)
                        .before(regia_render::render_texture_views),
                    sync_water_reflections
                        .after(sync_water)
                        .before(regia_render::render_texture_views),
                    sync_swash
                        .after(sync_water)
                        .after(crate::shallow_water::plugin::sync_shallow_water)
                        .before(regia_render::render_texture_views),
                    // Before `sync_swash` clears the reset request both solvers act on.
                    crate::wave_wet_live::drive_wave_wet
                        .after(sync_water)
                        .before(sync_swash),
                    crate::wave_wet_live::link_wet_film
                        .after(crate::wave_wet_live::drive_wave_wet)
                        .after(crate::parked_draw::withhold_parked_terrain_draw)
                        .before(regia_render::render_texture_views),
                ),
            );
    }
}

/// One tick per fixed step, at the fixed step's length.
pub fn advance_water_clock(mut clock: ResMut<WaterClock>, fixed: Option<Res<FixedTime>>) {
    if let Some(fixed) = fixed {
        let step = fixed.step().as_secs_f64();
        if step.is_finite() && step > 0.0 {
            clock.step_seconds = step;
        }
    }
    if clock.running {
        clock.tick = clock.tick.wrapping_add(1);
    }
}

/// Marks the runtime [`WaterBody`] made from a terrain's shoreline plane ([`sync_terrain_water`]).
#[derive(Component, Debug, Clone, PartialEq)]
pub struct TerrainWater {
    /// The terrain entity whose plane this body draws.
    pub terrain: Entity,
    /// The plane the body was last built from.
    pub source: WaterPlane,
    /// The map width the body was last built for (m).
    pub world_width: f32,
    /// The map depth the body was last built for (m).
    pub world_depth: f32,
    /// The map grid origin the body was last built for (m).
    pub grid_origin: [f32; 2],
}

/// The runtime body of a terrain's shoreline plane: a level rectangle over the map at the plane's
/// level, centred on the map's grid origin, with half extents from the map's width and depth.
/// A square map whose origin is `[0, 0]` stays centred on the world origin. The look is
/// [`look_from_plane`].
#[must_use]
pub fn terrain_plane_body(plane: &WaterPlane, map: &crate::TerrainMap) -> WaterBody {
    let half = |extent: f32| {
        if extent.is_finite() {
            (0.5 * extent).max(0.5)
        } else {
            0.5
        }
    };
    let origin = map.grid_origin();
    let ox = if origin[0].is_finite() { origin[0] } else { 0.0 };
    let oz = if origin[1].is_finite() { origin[1] } else { 0.0 };
    WaterBody::plane(
        [ox, plane.level, oz],
        [half(map.world_width()), half(map.world_depth())],
        look_from_plane(plane),
    )
}

/// A runtime [`WaterLook`] for a shoreline plane, from the open-sea preset:
///
/// - extinction `σ = 6 / max_depth` (the optical depth ADR-1237 reaches at `max_depth`), split
///   half into scattering and, per channel, absorption `σ · (1.2 − shallow)` (the channels the
///   shallow color lacks are absorbed first);
/// - in-scatter albedo `deep_color` (deep water shows its own color);
/// - the wet band is `foam_width` wide;
/// - ripple tile `8 · 2π / wave_frequency` (the finest ripple is about an eighth of the tile)
///   and ripple strength in proportion to the plane's ripple slope (`amplitude · frequency`, 1 at
///   the default plane's 0.045).
///
/// `alpha` and `foam_color` have no runtime counterpart (the runtime body's opacity follows from
/// the depth through Beer–Lambert). Every value is clamped into [`WaterLook::validate`]'s ranges.
#[must_use]
pub fn look_from_plane(plane: &WaterPlane) -> WaterLook {
    let sigma = (6.0 / plane.max_depth.max(0.06)).min(100.0);
    let unit = |c: f32| if c.is_finite() { c.clamp(0.0, 1.0) } else { 0.0 };
    let ocean = WaterLook::ocean();
    let tile = std::f32::consts::TAU * 8.0 / plane.wave_frequency.max(1.0e-3);
    let slope = plane.wave_amplitude * plane.wave_frequency;
    WaterLook {
        absorption: plane
            .shallow_color
            .map(|c| (sigma * (1.2 - unit(c))).clamp(0.0, 100.0)),
        scattering: (0.5 * sigma).clamp(0.0, 100.0),
        scatter_color: plane.deep_color.map(unit),
        ripple_scale: if tile.is_finite() {
            tile.clamp(0.1, 1000.0)
        } else {
            ocean.ripple_scale
        },
        normal_strength: if slope.is_finite() {
            (slope / 0.045).clamp(0.0, 8.0)
        } else {
            ocean.normal_strength
        },
        wet_width: if plane.foam_width.is_finite() {
            plane.foam_width.clamp(0.0, 50.0)
        } else {
            ocean.wet_width
        },
        ..ocean
    }
}

/// Frame counter and terrains whose bed changed since the last deformation rebake.
///
/// [`sync_terrain_water`] keeps one as system-local state. Hosts do not construct it.
#[derive(Default)]
pub struct ShoreBakeGate {
    frame: u32,
    /// Terrains that still need a shore rebake after a height edit.
    dirty: Vec<Entity>,
}

/// Keeps one runtime body per terrain water plane (see the module docs); removes them all when
/// [`WaterSettings::terrain_planes`] is off.
pub fn sync_terrain_water(
    mut commands: Commands,
    settings: Res<WaterSettings>,
    terrains: Query<(Entity, Ref<Terrain>)>,
    mut derived: Query<(Entity, &mut TerrainWater, &mut WaterBody, Option<&WaterShore>)>,
    mut gate: Local<ShoreBakeGate>,
) {
    gate.frame = gate.frame.wrapping_add(1);
    let mut covered: Vec<Entity> = Vec::new();
    for (entity, mut tag, mut body, shore) in &mut derived {
        let found = terrains.get(tag.terrain).ok();
        let plane = found
            .as_ref()
            .and_then(|(_, t)| t.water.as_ref().map(|w| (w, &t.map)));
        let Some((plane, map)) = plane.filter(|_| settings.terrain_planes) else {
            commands.entity(entity).despawn();
            continue;
        };
        let width = map.world_width();
        let depth = map.world_depth();
        let origin = map.grid_origin();
        if covered.contains(&tag.terrain) {
            // A second body for the same terrain (should not happen): keep the first.
            commands.entity(entity).despawn();
            continue;
        }
        covered.push(tag.terrain);
        let reshaped = tag.source != *plane
            || tag.world_width != width
            || tag.world_depth != depth
            || tag.grid_origin != origin;
        if reshaped {
            let fresh = terrain_plane_body(plane, map);
            body.shape = fresh.shape;
            body.look = fresh.look;
            tag.source = plane.clone();
            tag.world_width = width;
            tag.world_depth = depth;
            tag.grid_origin = origin;
        }
        // The shore bake (spec 87 § 2.2): on a new or changed plane, a missing field, or a
        // bed marked dirty since the last deformation rebake. A height edit is remembered
        // and baked on the next multiple of SHORE_REBAKE_FRAMES, from the terrain as it is
        // on that frame, so a sculpt that does not land on the multiple still lands.
        let changed = found.as_ref().is_some_and(|(_, t)| t.is_changed());
        if changed && !gate.dirty.contains(&tag.terrain) {
            gate.dirty.push(tag.terrain);
        }
        let deformed = gate.frame.is_multiple_of(SHORE_REBAKE_FRAMES) && gate.dirty.contains(&tag.terrain);
        let period = body
            .active_swell()
            .and_then(|s| s.dominant_period())
            .unwrap_or(DEFAULT_SWELL_PERIOD);
        let stale = shore.is_none_or(|s| s.field.level != plane.level || s.period != period);
        if settings.shore
            && (reshaped || stale || deformed)
            && let Some(field) = bake_terrain_shore(map, plane.level, period)
        {
            commands.entity(entity).insert(WaterShore {
                field: Arc::new(field),
                period,
            });
            gate.dirty.retain(|id| *id != tag.terrain);
        }
    }
    gate.dirty.retain(|id| covered.contains(id));
    if !settings.terrain_planes {
        return;
    }
    for (entity, terrain) in &terrains {
        if covered.contains(&entity) {
            continue;
        }
        if let Some(plane) = &terrain.water {
            let map = &terrain.map;
            let mut spawned = commands.spawn((
                terrain_plane_body(plane, map),
                TerrainWater {
                    terrain: entity,
                    source: plane.clone(),
                    world_width: map.world_width(),
                    world_depth: map.world_depth(),
                    grid_origin: map.grid_origin(),
                },
            ));
            if settings.shore
                && let Some(field) = bake_terrain_shore(map, plane.level, DEFAULT_SWELL_PERIOD)
            {
                spawned.insert(WaterShore {
                    field: Arc::new(field),
                    period: DEFAULT_SWELL_PERIOD,
                });
            }
        }
    }
}

/// Update frames between two re-bakes of a deformed terrain's shore (spec 87 § 2.2).
pub const SHORE_REBAKE_FRAMES: u32 = 32;

/// Immediately rebakes [`WaterShore`] for every derived [`TerrainWater`] entity whose terrain
/// carries a [`WaterPlane`], returning the number of shore fields updated (ADR-16495).
///
/// Useful right after a transactional terrain commit or restore when gameplay queries shoreline
/// distance/depth on the same frame without waiting for [`SHORE_REBAKE_FRAMES`].
pub fn flush_terrain_shore(world: &mut World) -> u32 {
    if world
        .get_resource::<WaterSettings>()
        .is_some_and(|s| !s.shore || !s.terrain_planes)
    {
        return 0;
    }
    let pairs: Vec<(Entity, Entity)> = {
        let mut q = world.query::<(Entity, &TerrainWater)>();
        q.iter(world).map(|(e, tw)| (e, tw.terrain)).collect()
    };
    let mut updated = 0u32;
    for (water_entity, terrain_entity) in pairs {
        let period = world
            .get::<WaterBody>(water_entity)
            .and_then(|b| b.active_swell())
            .and_then(|s| s.dominant_period())
            .unwrap_or(DEFAULT_SWELL_PERIOD);
        let baked = world.get::<Terrain>(terrain_entity).and_then(|t| {
            let plane = t.water.as_ref()?;
            bake_terrain_shore(&t.map, plane.level, period)
        });
        if let Some(field) = baked {
            world.entity_mut(water_entity).insert(WaterShore {
                field: Arc::new(field),
                period,
            });
            updated += 1;
        }
    }
    updated
}

/// The shore field of a terrain's water plane over the whole map (`None`, with a warning, when the
/// map cannot be baked), for the swell of period `period` (s). The rectangle is the map's saved
/// corners. A non-finite corner falls back to the unit square the old zero-width path used.
fn bake_terrain_shore(map: &crate::TerrainMap, level: f32, period: f32) -> Option<ShoreField> {
    let min = map.world_min();
    let max = map.world_max();
    let (lo, hi) = if min.iter().chain(&max).all(|v| v.is_finite()) {
        (min, max)
    } else {
        ([-0.5, -0.5], [0.5, 0.5])
    };
    match ShoreField::bake_terrain(map, level, lo, hi, period) {
        Ok(field) => Some(field),
        Err(error) => {
            tracing::warn!(target: "regia_terrain", %error, "terrain water: shore bake failed");
            None
        }
    }
}

/// How the water renderer is built once the render device exists (ADR-11028).
///
/// `WaterRenderer::new` compiles the water's pipelines (the caustics and probe compute passes and
/// the HDR surface pipeline): on a cold DX12 cache that is seconds of driver compiles. With a
/// started [`regia_render::PipelineWarmQueue`] (any windowed app) it is built by a map-tier warm
/// job, so the frame thread keeps presenting and a quit abandons the build like any warm job;
/// [`WaterState`] is inserted on the first update after the job lands (no water is drawn before).
/// Without live warm workers (headless tools, tests) it is built on the first update, as before. A
/// job that ended without a renderer (a panic the queue caught) is queued once more, then the
/// renderer is built on the frame thread as the last resort; nothing is built while the queue
/// shuts down.
#[derive(Resource)]
pub struct WaterRendererWarm {
    /// The [`RenderDevice::device_id`] this warm state tracks.
    device: Option<u64>,
    slot: WaterSlot,
    /// Jobs queued so far.
    queued: u32,
    /// Whether the job in flight is still expected to fill the slot.
    in_flight: Arc<std::sync::atomic::AtomicBool>,
    build: fn(&RenderDevice) -> WaterRenderer,
}

/// Where the warm job leaves the built renderer and the [`RenderDevice::device_id`] it built on.
type WaterSlot = Arc<std::sync::Mutex<Option<(u64, WaterRenderer)>>>;

/// Times a lost water job is queued again before the frame thread builds the renderer.
const WATER_JOB_RETRIES: u32 = 1;

impl Default for WaterRendererWarm {
    fn default() -> Self {
        Self {
            device: None,
            slot: Arc::default(),
            queued: 0,
            in_flight: Arc::default(),
            build: WaterRenderer::new,
        }
    }
}

impl WaterRendererWarm {
    /// Warm jobs queued for the renderer so far (0: none yet, or it was built inline).
    #[must_use]
    pub fn jobs_queued(&self) -> u32 {
        self.queued
    }

    /// Whether a queued job is still building the renderer.
    #[must_use]
    pub fn is_building(&self) -> bool {
        self.in_flight.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Detaches any completed or in-flight job from a previous device so its resources are never
    /// installed onto `device_id`.
    fn reset_if_device_changed(&mut self, device_id: u64) {
        if self.device.is_some_and(|previous| previous != device_id) {
            self.slot = Arc::default();
            self.queued = 0;
            self.in_flight = Arc::default();
        }
        self.device = Some(device_id);
    }

    fn take_for(&self, device_id: u64) -> Option<WaterRenderer> {
        self.slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .and_then(|(built_id, renderer)| (built_id == device_id).then_some(renderer))
    }

    fn queue_job(&mut self, queue: &regia_render::PipelineWarmQueue) {
        /// Marks the job ended (filled or not) when it drops: returned, unwound or dropped unrun.
        struct Ended(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Ended {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.queued += 1;
        self.in_flight.store(true, std::sync::atomic::Ordering::SeqCst);
        let slot = Arc::clone(&self.slot);
        let ended = Ended(Arc::clone(&self.in_flight));
        let build = self.build;
        queue.push(
            regia_render::WarmTier::Map,
            "water renderer",
            move |device: &RenderDevice| {
                let _ended = ended;
                let _span = tracing::info_span!("water_renderer_warm").entered();
                let renderer = build(device);
                *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((device.device_id(), renderer));
                Ok(())
            },
        );
    }
}

/// What [`ensure_water_renderer`] does this update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaterStep {
    /// Build the renderer here (no live warm worker, or the last resort).
    Inline,
    /// Queue a warm job.
    Queue,
    /// A job is building it, or the queue shuts down: nothing this update.
    Wait,
}

/// The decision table of [`ensure_water_renderer`]: `workers` (live warm workers), `stopping`
/// (the queue shuts down), `queued` (jobs so far), `building` (one still in flight).
fn water_step(workers: bool, stopping: bool, queued: u32, building: bool) -> WaterStep {
    if stopping || building {
        WaterStep::Wait
    } else if queued == 0 && !workers {
        WaterStep::Inline
    } else if queued <= WATER_JOB_RETRIES && workers {
        WaterStep::Queue
    } else {
        // Every job ended without a renderer (or the workers went away): the last resort.
        WaterStep::Inline
    }
}

fn ensure_water_renderer(world: &mut World) {
    if world.contains_resource::<WaterState>() {
        return;
    }
    let Some(device) = world.get_resource::<RenderDevice>().cloned() else {
        return;
    };
    let device_id = device.device_id();
    let queue = world.get_resource::<regia_render::PipelineWarmQueue>().cloned();
    let stopping = queue
        .as_ref()
        .is_some_and(regia_render::PipelineWarmQueue::is_shutting_down);
    // Only use a warm queue whose workers were started on the world's current RenderDevice.
    let matching_queue =
        queue.filter(|q| q.is_started() && q.live_workers() > 0 && q.device_id() == Some(device_id));
    let mut warm = world.get_resource_or_insert_with(WaterRendererWarm::default);
    warm.reset_if_device_changed(device_id);
    // Read before the slot: a job that ends between the two left its renderer there first.
    let building = warm.is_building();
    let renderer = if let Some(renderer) = warm.take_for(device_id) {
        tracing::info!(target: "regia_terrain", "water renderer created (warm worker)");
        renderer
    } else {
        let step = water_step(matching_queue.is_some(), stopping, warm.queued, building);
        match (step, matching_queue) {
            (WaterStep::Queue, Some(queue)) => {
                if warm.queued > 0 {
                    tracing::warn!(target: "regia_terrain", "water renderer job ended without a renderer: queued again");
                }
                warm.queue_job(&queue);
                return;
            }
            (WaterStep::Wait, _) => return,
            (WaterStep::Inline | WaterStep::Queue, _) => {
                if warm.queued > 0 {
                    tracing::warn!(
                        target: "regia_terrain",
                        "water renderer jobs ended without a renderer: built on the frame thread"
                    );
                }
                let _span = tracing::info_span!("water_renderer_inline").entered();
                let renderer = (warm.build)(&device);
                tracing::info!(target: "regia_terrain", "water renderer created");
                renderer
            }
        }
    };
    world.insert_resource(WaterState {
        renderer,
        tier: WaterTier::High,
    });
}

/// The entities the renderer was last given, its per-body ocean answer and the fallback list being
/// built (kept between frames so the report allocates nothing per frame).
#[derive(Default)]
pub struct DrawnScratch {
    last: Vec<Entity>,
    flags: Vec<bool>,
    fallback: Vec<Entity>,
}

/// What [`sync_water`] needs to publish the renderer's ocean fallbacks (ADR-3251).
#[derive(SystemParam)]
pub struct DrawnOceansReport<'w, 's> {
    drawn: Option<ResMut<'w, super::WaterDrawnOceans>>,
    scratch: Local<'s, DrawnScratch>,
}

/// The extracted frame, floating origin, shared world displacement, and underwater medium settings `sync_water` reads.
type SyncFrameInputs<'w> = (
    Option<Res<'w, ExtractedFrame>>,
    Option<Res<'w, regia_scene::streaming::OriginOffset>>,
    Option<Res<'w, crate::WorldDisplacement>>,
    Option<Res<'w, regia_render::UnderwaterMediumSettings>>,
    Option<Res<'w, super::WakeField>>,
);

/// Hands this frame's bodies, clock, tier and ambient light to the renderer and keeps its layer
/// `PostUpdate` (before `update_water_camera`): probes the active camera against every non-lava
/// [`WaterBody`] when [`WaterSettings::underwater`] is on, publishing
/// [`regia_render::WaterBodySubmersion`] so `WaterCamera`, marine snow, underwater audio, the
/// D3 waterline meniscus and the D1 wet lens follow terrain water bodies without a separate
/// `WaterVolume` (ADR-16507).
#[tracing::instrument(target = "regia_terrain", skip_all, level = "trace")]
pub fn sync_water_body_submersion(
    settings: Res<WaterSettings>,
    clock: Res<WaterClock>,
    cameras: Query<(Entity, &regia_render::Camera, &regia_scene::GlobalTransform)>,
    bodies: Query<(Entity, &WaterBody, Option<&WaterShore>)>,
    origin: Option<Res<regia_scene::streaming::OriginOffset>>,
    sub: Option<ResMut<regia_render::WaterBodySubmersion>>,
    shallow: Option<Res<crate::shallow_water::ShallowWaterState>>,
) {
    let Some(mut sub) = sub else { return };
    if !settings.enabled || !settings.underwater {
        if *sub != regia_render::WaterBodySubmersion::default() {
            *sub = regia_render::WaterBodySubmersion::default();
        }
        return;
    }
    let eye = cameras
        .iter()
        .filter_map(|(entity, camera, global)| {
            let p = global.translation();
            p.is_finite().then_some((
                !matches!(camera.target, regia_render::RenderTarget::Window),
                camera.order,
                entity,
                p.to_array(),
            ))
        })
        .min_by_key(|(off_window, order, entity, _)| (*off_window, *order, *entity))
        .map(|(_, _, _, p)| p);
    let Some(eye) = eye else {
        if *sub != regia_render::WaterBodySubmersion::default() {
            *sub = regia_render::WaterBodySubmersion::default();
        }
        return;
    };
    // Bodies are world-anchored, the camera is in the local frame (spec 78 § 12.2): the surface is
    // asked for at the eye's world point, and its height goes back to the local frame.
    let offset = origin.map_or([0.0; 3], |o| o.0);
    let world = |axis: usize| (f64::from(eye[axis]) + offset[axis]) as f32;
    let mut best: Option<(f32, [f32; 2], f32, WaterLook)> = None;
    for (_, body, shore) in &bodies {
        if body.look.is_lava() {
            continue;
        }
        let shore_ref = shore.filter(|_| settings.shore).map(|s| s.field.as_ref());
        let Some(sample) = body.surface_bed(
            world(0),
            world(2),
            &clock,
            super::query::BedQuery {
                field: shore_ref,
                turn: settings.shore_refraction,
                lift: 0.0,
            },
        ) else {
            continue;
        };
        if best.is_none_or(|(h, _, _, _)| sample.height > h) {
            let ny = sample.normal[1].max(0.05);
            let slope = [-sample.normal[0] / ny, -sample.normal[2] / ny];
            best = Some((
                sample.height,
                slope,
                sample.depth.unwrap_or(10.0).max(0.5),
                body.look,
            ));
        }
    }
    let next = match best {
        Some((height, slope, depth, look)) => {
            let optics = regia_render::WaterOptics {
                absorption: look.absorption,
                scattering: [
                    look.scattering * look.scatter_color[0],
                    look.scattering * look.scatter_color[1],
                    look.scattering * look.scatter_color[2],
                ],
            };
            let height = (f64::from(height) - offset[1]) as f32;
            let underwater = eye[1] < height;
            let sediment = shallow
                .as_deref()
                .and_then(|s| s.sediment_at(eye[0], eye[2]))
                .unwrap_or(0.0);
            regia_render::WaterBodySubmersion {
                sediment,
                underwater,
                surface_height: Some(height),
                surface_slope: slope,
                water_depth_m: depth,
                medium: optics.with_sediment(sediment).to_underwater_fog(),
                optics: Some(optics),
            }
        }
        None => regia_render::WaterBodySubmersion::default(),
    };
    if *sub != next {
        *sub = next;
    }
}

/// installed first among the frame renderer's translucent layers (under the effects).
pub fn sync_water(
    state: Option<ResMut<WaterState>>,
    settings: Res<WaterSettings>,
    clock: Res<WaterClock>,
    bodies: Query<(Entity, &WaterBody, Option<&WaterShore>)>,
    render: Option<Res<RenderSettings>>,
    (frame, origin, world, medium_settings, wakes): SyncFrameInputs<'_>,
    (renderer, mut report, contact): (
        Option<ResMut<RuntimeRenderer>>,
        DrawnOceansReport,
        Option<Res<super::ContactRippleField>>,
    ),
) {
    let Some(mut state) = state else { return };
    let _span = tracing::info_span!("water_sync").entered();
    let mut list: Vec<(Entity, &WaterBody, Option<&WaterShore>)> = bodies.iter().collect();
    list.sort_by_key(|(entity, _, _)| *entity);
    // The oceans the last frame left to their swell (ADR-3251), by the entities it was given.
    let DrawnOceansReport { drawn, scratch } = &mut report;
    if let Some(drawn) = drawn.as_deref_mut() {
        let DrawnScratch {
            last,
            flags,
            fallback,
        } = &mut **scratch;
        state.renderer.oceans_drawn_into(flags);
        fallback.clear();
        fallback.extend(last.iter().zip(flags.iter()).filter_map(|(entity, drew)| {
            let ocean = bodies
                .get(*entity)
                .is_ok_and(|(_, body, _)| body.active_ocean().is_some());
            (ocean && !*drew).then_some(*entity)
        }));
        fallback.sort_unstable();
        if drawn.swell_fallback != *fallback {
            drawn.swell_fallback.clone_from(fallback);
        }
        last.clear();
        last.extend(list.iter().map(|(entity, _, _)| *entity));
    }
    let refs: Vec<&WaterBody> = list.iter().map(|(_, body, _)| *body).collect();
    let shores: Vec<Option<Arc<ShoreField>>> = list
        .iter()
        .map(|(_, _, shore)| shore.filter(|_| settings.shore).map(|s| Arc::clone(&s.field)))
        .collect();
    let tier = settings.effective_tier(render.as_deref());
    state.tier = tier;
    let water = &state.renderer;
    water.set_origin_offset(origin.map_or([0.0; 3], |o| o.0.map(|axis| axis as f32)));
    // The shared world displacement (ADR-16462): the same field the terrain draws.
    water.set_world_displacement(&world.map(|w| w.field()).unwrap_or_default());
    water.set_bodies(&refs);
    water.set_shores(&shores);
    water.set_clock(*clock);
    water.set_wakes(wakes.as_deref().filter(|_| settings.wake));
    match contact.as_deref() {
        Some(field) => water.set_contact_ripples(field),
        None => water.set_contact_ripples(&super::ContactRippleField::default()),
    }
    // The heat-haze pass reads these columns before post (ADR-16606). Strength 0 records nothing.
    let haze = render.as_deref().map(|s| s.profile.lava_heat_haze).unwrap_or(0.0);
    water.publish_lava_haze(haze);
    water.set_tier(tier);
    water.set_enabled(settings.enabled);
    water.set_ocean_draw(settings.ocean_draw);
    water.set_debug(settings.debug);
    water.set_underwater(settings.underwater);
    water.set_external_medium(medium_settings.is_some_and(|m| m.enabled));
    water.set_gpu_timing(settings.gpu_timing);
    water.set_ring_culling(settings.ring_culling);
    water.set_ring_snap(settings.ring_snap);
    water.set_shore_refraction(settings.shore_refraction);
    if let Some(frame) = frame.as_deref() {
        water.set_ambient_lux(frame.environment.ambient_lux);
    }
    if let Some(mut renderer) = renderer {
        // A camera cut restarts the ocean's lingering foam (ADR-2843).
        water.set_camera_cuts(renderer.0.camera_cut_count());
        // Publish the frame's own water pass GPU time (ADR-11579).
        water.set_frame_gpu_ms(renderer.0.gpu_timings().water_ms);
        if !renderer
            .0
            .translucent_layers()
            .iter()
            .any(|layer| water.owns_layer(layer))
        {
            renderer.0.insert_translucent_layer(0, water.layer());
        }
        // The haze pass joins with the first lava body, like the ocean pass below.
        if refs.iter().any(|body| body.look.is_lava()) {
            renderer.0.enable_lava_haze();
        }
        // The compute pass joins the graph with the first ocean: a frame without one stays free
        // of extensions. Asking the renderer, like the layer above, also covers a new renderer.
        if refs.iter().any(|body| body.active_ocean().is_some())
            && !renderer
                .0
                .registered_passes()
                .iter()
                .any(|name| name == super::OCEAN_PASS_NAME)
            && let Err(error) = renderer.0.register_pass(water.ocean_pass())
        {
            tracing::warn!(target: "regia_terrain", %error, "water ocean pass not registered");
        }
    }
}

/// Tracks the last swash settings generation and bed revision synced to [`WaterRenderer`].
#[derive(Default)]
struct SwashSyncState {
    enabled: bool,
    generation: u64,
    /// The strip exists for the synced settings (its last setup did not fail).
    live: bool,
    /// Bed source and [`super::SwashSettings::bed_revision`] the strip was last built on.
    bed: super::SwashBed,
    bed_revision: u64,
    /// Terrain deformation generation last seen.
    deform_revision: u64,
}

/// Synchronizes [`super::SwashSettings`] with [`WaterRenderer`] and exports the live
/// [`super::SwashWetnessMask`] texture view for wet-sand consumers (ADR-16505, ADR-16528).
fn sync_swash(
    state: Option<Res<WaterState>>,
    mut swash: ResMut<super::SwashSettings>,
    mut wetness: ResMut<super::SwashWetnessMask>,
    terrains: Query<Ref<Terrain>>,
    deform: Option<Res<crate::TerrainDeformation>>,
    shallow: Option<Res<crate::shallow_water::ShallowWaterState>>,
    mut synced: Local<SwashSyncState>,
) {
    let Some(state) = state else {
        if wetness.texture_view.is_some() {
            *wetness = super::SwashWetnessMask::default();
        }
        return;
    };
    let water = &state.renderer;
    water.set_swash_paused(swash.paused);
    water.set_swash_owned(shallow.as_ref().and_then(|shallow| shallow.owned_area()));
    water.set_shallow(shallow.as_ref().and_then(|shallow| shallow.draw_feed()));

    let deform_revision = deform.as_ref().map(|d| d.generation()).unwrap_or(0);
    let terrain = terrains.iter().next();
    let on_terrain = swash.bed == super::SwashBed::Terrain;
    let changed = synced.enabled != swash.enabled || synced.generation != swash.generation;
    let bed_changed = synced.bed_revision != swash.bed_revision || synced.bed != swash.bed;
    if changed || (synced.live && bed_changed) {
        if swash.enabled {
            let bed = super::swash::ResolvedBed {
                bed: &swash.bed,
                terrain: terrain.as_ref().map(|t| &t.map),
                origin: swash.config.origin,
            };
            let result = if changed {
                water.enable_swash(swash.config, &bed)
            } else {
                Ok(())
            };
            synced.live = result.is_ok();
            match result {
                Ok(()) if bed_changed => {
                    // A strip that keeps its grid keeps its bed through `enable_swash`.
                    water.rebuild_swash_bed(&bed);
                    synced.bed = swash.bed.clone();
                    synced.bed_revision = swash.bed_revision;
                }
                Ok(()) => {}
                Err(error) => {
                    tracing::warn!(target: "regia_terrain", %error, "swash GPU setup failed");
                    water.disable_swash();
                }
            }
        } else {
            water.disable_swash();
            synced.live = false;
        }
        synced.enabled = swash.enabled;
        synced.generation = swash.generation;
        synced.deform_revision = deform_revision;
    } else if swash.enabled && on_terrain && synced.deform_revision != deform_revision {
        let bounds = swash.config.world_bounds();
        if deform.as_ref().is_some_and(|d| d.edit_intersects_swash(bounds))
            && let Some(terrain) = &terrain
        {
            water.sync_swash_bed(&super::DeformedBed::new(&terrain.map, deform_revision));
        }
        synced.deform_revision = deform_revision;
    } else if swash.enabled
        && on_terrain
        && let Some(terrain) = &terrain
        && terrain.is_changed()
    {
        water.sync_swash_bed(&terrain.map);
    }

    if swash.reset_requested {
        water.reset_swash();
        swash.reset_requested = false;
    }

    if swash.enabled {
        *wetness = water.swash_wetness_mask();
    } else if wetness.texture_view.is_some() || wetness.grid_size != [0, 0] {
        *wetness = super::SwashWetnessMask::default();
    }
}

/// Frame and water-state resources consumed by [`sync_water_reflections`].
type WaterReflectionContext<'w> = (
    Option<Res<'w, ExtractedFrame>>,
    Option<Res<'w, regia_scene::streaming::OriginOffset>>,
    Option<Res<'w, WaterState>>,
);

/// Populates [`regia_render::WaterReflectionQueue`] from active [`WaterBody`] entities that opted
/// into off-screen reflections (either globally via [`super::WaterOffscreenReflection`] or per
/// entity via [`super::WaterReflector`], ADR-15932) and syncs the water renderer's SSR blend flag.
pub fn sync_water_reflections(
    settings: Res<WaterSettings>,
    offscreen: Option<Res<super::WaterOffscreenReflection>>,
    render: Option<Res<RenderSettings>>,
    (frame, origin, state): WaterReflectionContext<'_>,
    bodies: Query<(Entity, &WaterBody, Option<&super::WaterReflector>)>,
    queue: Option<ResMut<regia_render::WaterReflectionQueue>>,
) {
    let _span = tracing::info_span!("water_reflection_sync").entered();
    let Some(mut queue) = queue else { return };
    let offscreen = offscreen.as_deref().copied().unwrap_or_default();
    let preset = render
        .as_deref()
        .and_then(RenderSettings::preset)
        .unwrap_or_else(regia_render::RenderProfilePreset::runtime_default);
    let policy = offscreen
        .overrides
        .apply_to(regia_render::WaterReflectionPolicy::for_preset(preset));
    if let Some(state) = state.as_deref() {
        state.renderer.set_planar_ssr_blend(policy.ssr_blend);
    }
    queue.enabled = offscreen.enabled;
    queue.overrides = offscreen.overrides;
    queue.requests.clear();
    if !settings.enabled || !policy.mode.uses_planar() {
        return;
    }
    let Some(eye) = frame
        .as_deref()
        .and_then(|f| f.window_view_refs().first().map(|(_, v)| v.camera.eye))
    else {
        return;
    };
    let origin_offset = origin.map_or([0.0; 3], |o| o.0.map(|axis| axis as f32));
    let mut list: Vec<(Entity, &WaterBody, Option<&super::WaterReflector>)> = bodies
        .iter()
        .filter(|(_, _, reflector)| offscreen.enabled || reflector.is_some())
        .collect();
    list.sort_by_key(|(entity, _, _)| *entity);
    for (entity, body, reflector) in list {
        let base_settings = reflector.map_or(policy.settings, |r| r.settings_over(policy.settings));
        if let Some(request) =
            super::water_reflection_request(body, entity.to_bits(), eye, origin_offset, base_settings)
        {
            queue.requests.push(regia_render::WaterReflectionRequest {
                entity,
                shape: super::water_shape_name(&body.shape),
                request,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::RenderProfilePreset;

    /// After a floating-origin rebase the camera is local and the bodies stay in the world: the
    /// submersion is the one of the same world eye, with its height in the camera's frame.
    #[test]
    fn submersion_follows_the_floating_origin() {
        let probe = |offset: [f64; 3], world_eye: [f32; 3]| {
            let mut world = World::new();
            world.init_resource::<WaterSettings>();
            world.resource_mut::<WaterSettings>().underwater = true;
            world.init_resource::<WaterClock>();
            world.init_resource::<regia_render::WaterBodySubmersion>();
            world.insert_resource(regia_scene::streaming::OriginOffset(offset));
            let local: [f32; 3] = std::array::from_fn(|a| (f64::from(world_eye[a]) - offset[a]) as f32);
            world.spawn((
                regia_render::Camera::default(),
                regia_scene::GlobalTransform(regia_core::glam::Affine3A::from_translation(local.into())),
            ));
            world.spawn(WaterBody::plane(
                [1000.0, 2.0, 1000.0],
                [50.0, 50.0],
                WaterLook::lake(),
            ));
            world
                .run_system_cached(sync_water_body_submersion)
                .expect("submersion");
            *world.resource::<regia_render::WaterBodySubmersion>()
        };
        for (eye, under) in [([1000.0f32, -1.0, 1000.0], true), ([1000.0, 5.0, 1000.0], false)] {
            let still = probe([0.0; 3], eye);
            assert_eq!(still.underwater, under);
            assert_eq!(still.surface_height, Some(2.0));
            let moved = probe([1000.0, 64.0, 1000.0], eye);
            assert_eq!(moved.underwater, under, "eye {eye:?} after a rebase");
            assert_eq!(moved.surface_height, Some(2.0 - 64.0));
        }
        // The body's place in the world is not a place in the rebased frame.
        assert_eq!(
            probe([1000.0, 0.0, 1000.0], [2000.0, -1.0, 2000.0]).surface_height,
            None
        );
    }

    #[test]
    fn a_plane_uses_the_saved_depth_and_origin() {
        let square = crate::TerrainMap::from_heights(2, 2, vec![0.0; 4], 128.0, 1.0, 0.0).expect("map");
        let plane = WaterPlane::default();
        let body = terrain_plane_body(&plane, &square);
        match body.shape {
            super::super::WaterShape::Plane {
                center, half_extent, ..
            } => {
                assert_eq!(center, [0.0, plane.level, 0.0]);
                assert_eq!(half_extent, [64.0, 64.0]);
            }
            _ => panic!("a terrain plane"),
        }
        let deep = square
            .with_world_depth(64.0)
            .expect("depth")
            .with_grid_origin([12.0, 12.0])
            .expect("origin");
        let body = terrain_plane_body(&plane, &deep);
        match body.shape {
            super::super::WaterShape::Plane {
                center, half_extent, ..
            } => {
                assert_eq!(center, [12.0, plane.level, 12.0]);
                assert_eq!(half_extent, [64.0, 32.0]);
            }
            _ => panic!("a terrain plane"),
        }
    }

    /// The shore travel-time refraction is off by default (ADR-16308 § 4): a default frame draws
    /// the unrefracted swell, so no golden changes until a host opts in.
    #[test]
    fn shore_refraction_is_off_by_default() {
        assert!(!WaterSettings::default().shore_refraction);
    }

    #[test]
    fn tier_follows_the_preset_unless_forced() {
        let settings = WaterSettings::default();
        let deck = RenderSettings::from_profile(RenderProfilePreset::Deck);
        assert_eq!(settings.effective_tier(Some(&deck)), WaterTier::Low);
        let ultra = RenderSettings::from_profile(RenderProfilePreset::DesktopUltra);
        assert_eq!(settings.effective_tier(Some(&ultra)), WaterTier::Ultra);
        assert_eq!(settings.effective_tier(None), WaterTier::High);
        let forced = WaterSettings {
            tier: Some(WaterTier::Low),
            ..settings
        };
        assert_eq!(forced.effective_tier(Some(&ultra)), WaterTier::Low);
    }

    /// Mobile, the Deck and Desktop Low draw no ocean; Desktop High and Ultra do (ADR-1969).
    #[test]
    fn only_high_and_ultra_presets_draw_the_ocean() {
        let settings = WaterSettings::default();
        let size = |preset| {
            settings
                .effective_tier(Some(&RenderSettings::from_profile(preset)))
                .ocean_size()
        };
        for preset in [
            RenderProfilePreset::MobileLow,
            RenderProfilePreset::MobileHigh,
            RenderProfilePreset::DesktopLow,
            RenderProfilePreset::Deck,
        ] {
            assert_eq!(size(preset), 0, "{preset:?}");
        }
        assert_eq!(size(RenderProfilePreset::DesktopHigh), 128);
        assert_eq!(size(RenderProfilePreset::DesktopUltra), 256);
    }

    /// The runtime path adds the compute pass with the first ocean, once, and a world without an
    /// ocean adds none (ADR-1969). The runtime renderer carries its own passes from the start
    /// (the lens effects pass, ADR-1863, records nothing unless a view asks), so the ocean is
    /// measured against those.
    #[test]
    fn the_ocean_pass_joins_the_graph_with_the_first_ocean() {
        // The process's one test device (ADR-7557): a device of its own would be dropped at the
        // end of this test while other test threads name objects (the loader race of ADR-2113).
        let Ok(device) = RenderDevice::shared_headless() else {
            eprintln!("skipping: no GPU adapter (lavapipe) available");
            return;
        };
        let mut app = App::new();
        app.init_resource::<WaterSettings>()
            .init_resource::<WaterClock>()
            .insert_resource(WaterState {
                renderer: WaterRenderer::new(&device),
                tier: WaterTier::High,
            })
            .insert_resource(RuntimeRenderer::default())
            .add_systems(Update, sync_water);
        let passes = |app: &App| -> Vec<String> {
            let report = app.world().resource::<RuntimeRenderer>().0.graph_report();
            report.extensions.iter().map(|p| p.name.clone()).collect()
        };
        let own = passes(&app);
        assert!(
            !own.iter().any(|name| name == super::super::OCEAN_PASS_NAME),
            "{own:?}"
        );
        let body = WaterBody::plane([0.0; 3], [100.0, 100.0], WaterLook::ocean());
        let plain = app.world_mut().spawn(body.clone()).id();
        app.update();
        assert_eq!(passes(&app), own, "a plane without an ocean adds no pass");
        let mut sea = body;
        sea.ocean = Some(super::super::FftOcean::default());
        app.world_mut().entity_mut(plain).insert(sea);
        app.update();
        app.update();
        let mut want = own;
        want.push(super::super::OCEAN_PASS_NAME.to_string());
        assert_eq!(passes(&app), want, "the ocean pass joins once");
    }

    fn terrain(water: Option<WaterPlane>) -> Terrain {
        use crate::{CdlodConfig, TerrainLayers, TerrainMap};
        let n = 33u32;
        let heights = (0..n * n).map(|i| (i % n) as f32 * 0.5).collect();
        let map = TerrainMap::from_heights(n, n, heights, 128.0, 100.0, 0.0).expect("map");
        let mut t = Terrain::new(
            &map.to_heightfield(),
            128.0,
            100.0,
            0.0,
            CdlodConfig::default(),
            3,
            TerrainLayers::default(),
        )
        .expect("terrain");
        t.water = water;
        t
    }

    /// An app running only the swash sync over a small strip, or `None` without a GPU adapter.
    fn swash_app(bed: super::super::SwashBed) -> Option<App> {
        let Ok(device) = RenderDevice::shared_headless() else {
            eprintln!("skipping: no GPU adapter (lavapipe) available");
            return None;
        };
        let mut settings = super::super::SwashSettings {
            enabled: true,
            generation: 1,
            config: super::super::SwashConfig {
                origin: [3.0, -2.0],
                strip_size: [16.0, 12.0],
                cell_size: 0.5,
                edge_margin: [1.0, 1.0],
                rim_width: 1.0,
                ..super::super::SwashConfig::default()
            },
            ..super::super::SwashSettings::default()
        };
        if bed != super::super::SwashBed::Terrain {
            settings.set_bed(bed);
        }
        let mut app = App::new();
        app.insert_resource(settings)
            .init_resource::<super::super::SwashWetnessMask>()
            .insert_resource(WaterState {
                renderer: WaterRenderer::new(&device),
                tier: WaterTier::High,
            })
            .add_systems(Update, sync_swash);
        app.update();
        Some(app)
    }

    /// Sampled dune: a ridge along x that no plain slope reproduces.
    fn dune_grid(lift: f32) -> super::super::SwashBedGrid {
        let heights: Vec<f32> = (0..41 * 41)
            .map(|i| {
                let (col, row) = ((i % 41) as f32, (i / 41) as f32);
                lift + 0.4 * (col * 0.3).sin() - 0.05 * row
            })
            .collect();
        super::super::SwashBedGrid::new([-17.0, -22.0], [1.0, 1.0], [41, 41], heights).expect("grid")
    }

    fn swash_cells(app: &App) -> Vec<[f32; 4]> {
        app.world()
            .resource::<WaterState>()
            .renderer
            .swash_readback()
            .state
    }

    /// Asserts that every cell of the strip holds exactly `bed`, with still water up to sea level.
    #[track_caller]
    fn assert_still_strip_over(app: &App, bed: &dyn super::super::SwashBedSource) {
        let config = app.world().resource::<super::super::SwashSettings>().config;
        let [nx, _] = config.grid_size();
        for (cell, state) in swash_cells(app).into_iter().enumerate() {
            let [x, z] = config.cell_center(cell as u32 % nx, cell as u32 / nx);
            let want = bed.bed_height(x, z);
            assert_eq!(
                state[3].to_bits(),
                want.to_bits(),
                "bed of cell {cell} at {x}, {z}"
            );
            assert_eq!(
                state[0],
                (config.sea_level - want).max(0.0),
                "depth of cell {cell}"
            );
        }
    }

    /// Asserts that every cell of the strip sits on exactly `bed`, whatever water it holds.
    #[track_caller]
    fn assert_strip_bed(app: &App, bed: &dyn super::super::SwashBedSource) {
        let config = app.world().resource::<super::super::SwashSettings>().config;
        let [nx, _] = config.grid_size();
        for (cell, state) in swash_cells(app).into_iter().enumerate() {
            let [x, z] = config.cell_center(cell as u32 % nx, cell as u32 / nx);
            assert_eq!(state[3], bed.bed_height(x, z), "bed of cell {cell}");
        }
    }

    fn step_swash(app: &App, frames: u32) {
        for _ in 0..frames {
            app.world()
                .resource::<WaterState>()
                .renderer
                .step_swash_once(1.0 / 60.0);
        }
    }

    /// A scene whose sand is a mesh has no `Terrain` entity; the strip runs over the bed the host
    /// supplies, not over the plain fallback beach.
    #[test]
    fn swash_uses_the_host_bed_in_a_scene_without_terrain() {
        let grid = dune_grid(-0.2);
        let Some(app) = swash_app(super::super::SwashBed::Grid(grid.clone())) else {
            return;
        };
        assert_still_strip_over(&app, &grid);

        let func = |x: f32, z: f32| 0.1 * x - 0.03 * z;
        let app = swash_app(super::super::SwashBed::function(func)).expect("adapter");
        assert_still_strip_over(&app, &super::super::AnalyticBed::new(func));

        let app = swash_app(super::super::SwashBed::Slope { slope: 0.15 }).expect("adapter");
        assert_still_strip_over(&app, &super::super::AnalyticBed::new(|_, z| (z + 2.0) * 0.15));
    }

    /// A new source on a running strip replaces its bed and its water on the next sync, without
    /// the strip's `generation` moving.
    #[test]
    fn changing_the_swash_bed_source_rebuilds_a_running_strip() {
        let Some(mut app) = swash_app(super::super::SwashBed::Terrain) else {
            return;
        };
        step_swash(&app, 4);
        let first = dune_grid(-0.2);
        let bed = super::super::SwashBed::Grid(first.clone());
        app.world_mut()
            .resource_mut::<super::super::SwashSettings>()
            .set_bed(bed);
        app.update();
        assert_still_strip_over(&app, &first);

        // A write to the field alone is seen as well.
        step_swash(&app, 4);
        let second = dune_grid(0.3);
        app.world_mut().resource_mut::<super::super::SwashSettings>().bed =
            super::super::SwashBed::Grid(second.clone());
        app.update();
        assert_still_strip_over(&app, &second);

        // An unchanged source leaves the running water alone.
        step_swash(&app, 4);
        let running = swash_cells(&app);
        app.update();
        assert_eq!(swash_cells(&app), running);

        // A source set while the strip is off is there when it comes back on.
        {
            let mut swash = app.world_mut().resource_mut::<super::super::SwashSettings>();
            swash.enabled = false;
        }
        app.update();
        app.world_mut()
            .resource_mut::<super::super::SwashSettings>()
            .set_bed(super::super::SwashBed::Grid(first.clone()));
        app.update();
        app.world_mut()
            .resource_mut::<super::super::SwashSettings>()
            .enabled = true;
        app.update();
        assert_still_strip_over(&app, &first);

        // `refresh_bed` samples a function again after its data moved.
        let level = Arc::new(std::sync::atomic::AtomicU32::new((-0.5_f32).to_bits()));
        let shared = level.clone();
        let read = move |_: f32, _: f32| f32::from_bits(shared.load(std::sync::atomic::Ordering::Relaxed));
        app.world_mut()
            .resource_mut::<super::super::SwashSettings>()
            .set_bed(super::super::SwashBed::function(read));
        app.update();
        assert_still_strip_over(&app, &super::super::AnalyticBed::new(|_, _| -0.5));
        level.store((-0.25_f32).to_bits(), std::sync::atomic::Ordering::Relaxed);
        app.world_mut()
            .resource_mut::<super::super::SwashSettings>()
            .refresh_bed();
        app.update();
        assert_still_strip_over(&app, &super::super::AnalyticBed::new(|_, _| -0.25));
    }

    /// The default source is the terrain bed, or the 8 % beach without a terrain, bit for bit.
    #[test]
    fn the_default_swash_bed_is_unchanged() {
        let Some(app) = swash_app(super::super::SwashBed::default()) else {
            return;
        };
        assert_still_strip_over(&app, &super::super::AnalyticBed::new(|_, z| (z - -2.0) * 0.08));

        let mut app = swash_app(super::super::SwashBed::default()).expect("adapter");
        let sand = terrain(None);
        let map = sand.map.clone();
        app.world_mut().spawn(sand);
        {
            let mut swash = app.world_mut().resource_mut::<super::super::SwashSettings>();
            swash.config.strip_size = [18.0, 12.0];
            swash.generation += 1;
        }
        app.update();
        assert_still_strip_over(&app, &map);
    }

    /// Terrain edits reach a strip on the terrain bed and leave a host-supplied bed alone.
    #[test]
    fn a_terrain_edit_leaves_the_host_bed_alone() {
        let grid = dune_grid(-0.2);
        let Some(mut app) = swash_app(super::super::SwashBed::Grid(grid.clone())) else {
            return;
        };
        let entity = app.world_mut().spawn(terrain(None)).id();
        app.update();
        app.world_mut()
            .entity_mut(entity)
            .get_mut::<Terrain>()
            .expect("terrain")
            .set_changed();
        app.update();
        step_swash(&app, 1);
        let config = app.world().resource::<super::super::SwashSettings>().config;
        let [nx, _] = config.grid_size();
        for (cell, state) in swash_cells(&app).into_iter().enumerate() {
            let [x, z] = config.cell_center(cell as u32 % nx, cell as u32 / nx);
            let want = super::super::SwashBedSource::bed_height(&grid, x, z);
            assert_eq!(state[3], want, "bed of cell {cell}");
        }

        app.world_mut()
            .resource_mut::<super::super::SwashSettings>()
            .set_bed(super::super::SwashBed::Terrain);
        app.update();
        let map = terrain(None).map;
        assert_still_strip_over(&app, &map);
    }

    /// A deform transaction uploads the strip's bed itself, without waiting for the next sync, and
    /// only when the strip reads the terrain.
    #[test]
    fn a_deform_transaction_leaves_the_host_bed_alone() {
        let grid = dune_grid(-0.2);
        let Some(mut app) = swash_app(super::super::SwashBed::Grid(grid.clone())) else {
            return;
        };
        let sand = terrain(None);
        let map = sand.map.clone();
        app.world_mut().spawn(sand);
        let everywhere = ([-1000.0; 3], [1000.0; 3]);
        crate::transaction::sync_swash_bed_after_deform(app.world_mut(), everywhere.0, everywhere.1);
        assert_still_strip_over(&app, &grid);
        // An uploaded bed reaches the cells on the next step, so only a stepped strip shows a write.
        step_swash(&app, 1);
        assert_strip_bed(&app, &grid);

        // The same call on the terrain source does write, so the check above is not vacuous.
        app.world_mut().resource_mut::<super::super::SwashSettings>().bed = super::super::SwashBed::Terrain;
        crate::transaction::sync_swash_bed_after_deform(app.world_mut(), everywhere.0, everywhere.1);
        step_swash(&app, 1);
        assert_strip_bed(&app, &map);
    }

    fn terrain_bodies(app: &mut App) -> Vec<(Entity, WaterBody, TerrainWater)> {
        let mut q = app.world_mut().query::<(Entity, &WaterBody, &TerrainWater)>();
        q.iter(app.world())
            .map(|(e, b, t)| (e, b.clone(), t.clone()))
            .collect()
    }

    /// DO-5: a terrain's shoreline plane becomes a runtime water body over the whole map at its
    /// level; it follows the plane's edits, keeps an added swell, and goes with the plane or the
    /// switch.
    #[test]
    fn terrain_water_plane_becomes_a_runtime_body() {
        let mut app = App::new();
        app.add_plugins(WaterPlugin);
        let plane = WaterPlane {
            level: 12.5,
            ..WaterPlane::default()
        };
        let dry = app.world_mut().spawn(terrain(None)).id();
        let wet = app.world_mut().spawn(terrain(Some(plane.clone()))).id();
        app.update();
        app.update();
        let found = terrain_bodies(&mut app);
        assert_eq!(found.len(), 1, "one body, for the terrain with water");
        let (body_entity, body, tag) = &found[0];
        assert_eq!(tag.terrain, wet);
        assert_ne!(tag.terrain, dry);
        assert!(body.validate().is_ok(), "{:?}", body.validate());
        assert_eq!(
            body.shape,
            crate::water_body::WaterShape::Plane {
                center: [0.0, 12.5, 0.0],
                half_extent: [64.0, 64.0],
                flow: [0.0, 0.0],
            }
        );
        assert!(body.probe(63.0, -63.0).is_some() && body.probe(65.0, 0.0).is_none());
        // A swell added to the runtime body survives a level change; the level follows.
        let swell = crate::water_body::Swell::open_sea([1.0, 0.0], 0.5, 12.0, 4);
        app.world_mut()
            .get_mut::<WaterBody>(*body_entity)
            .expect("body")
            .swell = Some(swell.clone());
        app.world_mut()
            .get_mut::<Terrain>(wet)
            .expect("terrain")
            .water
            .as_mut()
            .expect("plane")
            .level = 13.0;
        app.update();
        let found = terrain_bodies(&mut app);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, *body_entity, "the same entity is updated");
        let crate::water_body::WaterShape::Plane { center, .. } = found[0].1.shape else {
            panic!("a plane");
        };
        assert_eq!(center[1], 13.0);
        assert_eq!(found[0].1.swell.as_ref(), Some(&swell));
        // The switch removes it and brings it back.
        app.world_mut().resource_mut::<WaterSettings>().terrain_planes = false;
        app.update();
        app.update();
        assert!(terrain_bodies(&mut app).is_empty());
        app.world_mut().resource_mut::<WaterSettings>().terrain_planes = true;
        app.update();
        app.update();
        assert_eq!(terrain_bodies(&mut app).len(), 1);
        // No plane, no body.
        app.world_mut().get_mut::<Terrain>(wet).expect("terrain").water = None;
        app.update();
        app.update();
        assert!(terrain_bodies(&mut app).is_empty());
    }

    fn shore_depth(app: &mut App, x: f32, z: f32) -> f32 {
        let mut q = app.world_mut().query::<&WaterShore>();
        let shore = q.iter(app.world()).next().expect("a shore field");
        shore.field.sample(x, z).expect("inside the field").depth
    }

    fn raise_center(app: &mut App, terrain: Entity, height: f32) {
        let mut t = app.world_mut().get_mut::<Terrain>(terrain).expect("terrain");
        let w = t.map.width() as usize;
        let index = (t.map.height() as usize / 2) * w + w / 2;
        t.map.set_height(index, height);
    }

    /// Spec 87 § 8 (world query): a terrain's map-wide plane over its own hill, with the field
    /// the plugin baked, answers nothing on the hill and the level offshore; with the switch off
    /// the hill answers the level again.
    #[test]
    fn a_terrain_plane_over_its_hill_is_dry_with_the_field_and_wet_without() {
        use regia_ecs::ecs::system::SystemState;
        let mut app = App::new();
        app.add_plugins(WaterPlugin);
        let level = 12.5;
        let wet = app
            .world_mut()
            .spawn(terrain(Some(WaterPlane {
                level,
                ..WaterPlane::default()
            })))
            .id();
        app.update();
        app.update();
        let (hill, sea) = {
            let map = &app.world().get::<Terrain>(wet).expect("terrain").map;
            (map.sample_bilinear(60.0, 0.0), map.sample_bilinear(-60.0, 0.0))
        };
        assert!(
            hill > level + 1.0 && sea < level - 1.0,
            "the bed rises along x: {sea} .. {hill}"
        );
        let surface = |app: &mut App, x: f32| {
            let mut state: SystemState<crate::water_body::query::WaterQuery> =
                SystemState::new(app.world_mut());
            state
                .get(app.world())
                .expect("query")
                .surface(x, 0.0, None)
                .map(|(_, s)| s)
        };
        assert!(
            surface(&mut app, 60.0).is_none(),
            "the hill under the plane is dry"
        );
        let offshore = surface(&mut app, -60.0).expect("offshore is water");
        assert!((offshore.height - level).abs() < 1.0e-3, "{offshore:?}");
        assert!(
            offshore.depth.is_some_and(|d| (d - (level - sea)).abs() < 0.5),
            "{offshore:?}"
        );
        app.world_mut().resource_mut::<WaterSettings>().shore = false;
        let flat = surface(&mut app, 60.0).expect("switch off: the plane answers everywhere");
        assert!((flat.height - level).abs() < 1.0e-3, "{flat:?}");
        assert!(flat.depth.is_none(), "no field, no depth: {flat:?}");
    }

    /// Spec 87 § 2.2: with `WaterSettings::shore` off the plugin bakes nothing, and a field baked
    /// while it was on is kept (not rebaked after a deformation) until the switch comes back.
    #[test]
    fn the_shore_switch_off_bakes_nothing_and_keeps_existing_fields() {
        let mut app = App::new();
        app.add_plugins(WaterPlugin);
        app.world_mut().resource_mut::<WaterSettings>().shore = false;
        let plane = WaterPlane {
            level: 12.5,
            ..WaterPlane::default()
        };
        let wet = app.world_mut().spawn(terrain(Some(plane))).id();
        app.update();
        app.update();
        assert_eq!(terrain_bodies(&mut app).len(), 1, "the plane body exists");
        let fields = |app: &mut App| app.world_mut().query::<&WaterShore>().iter(app.world()).count();
        assert_eq!(fields(&mut app), 0, "switch off: no bake");
        app.world_mut().resource_mut::<WaterSettings>().shore = true;
        app.update();
        assert_eq!(fields(&mut app), 1, "switch on: the missing field bakes");
        let before = shore_depth(&mut app, 0.0, 0.0);
        app.world_mut().resource_mut::<WaterSettings>().shore = false;
        raise_center(&mut app, wet, 40.0);
        for _ in 0..(2 * SHORE_REBAKE_FRAMES) {
            app.update();
        }
        assert_eq!(fields(&mut app), 1, "switch off keeps the baked field");
        assert_eq!(
            shore_depth(&mut app, 0.0, 0.0),
            before,
            "and does not rebake it after a deformation"
        );
        app.world_mut().resource_mut::<WaterSettings>().shore = true;
        for _ in 0..SHORE_REBAKE_FRAMES {
            app.update();
        }
        assert_ne!(
            shore_depth(&mut app, 0.0, 0.0),
            before,
            "back on: the remembered edit bakes on the next multiple"
        );
    }

    /// A height edit that misses a multiple of [`SHORE_REBAKE_FRAMES`] is remembered and baked
    /// on the next multiple, from the terrain as it is then. A drag that continues past a
    /// multiple ends on the last heights, not the heights at that multiple.
    #[test]
    fn a_deformed_shore_rebakes_on_the_next_multiple_not_only_that_frame() {
        let mut app = App::new();
        app.add_plugins(WaterPlugin);
        let plane = WaterPlane {
            level: 12.5,
            ..WaterPlane::default()
        };
        let wet = app.world_mut().spawn(terrain(Some(plane))).id();
        app.update();
        app.update();
        let before = shore_depth(&mut app, 0.0, 0.0);
        raise_center(&mut app, wet, 40.0);
        app.update();
        assert_eq!(
            shore_depth(&mut app, 0.0, 0.0),
            before,
            "an edit off the 32-frame multiple does not rebake on that frame"
        );
        // Frames so far: 3. Stay dirty, with no further edit, through frame 31.
        for _ in 0..28 {
            app.update();
        }
        assert_eq!(shore_depth(&mut app, 0.0, 0.0), before);
        app.update();
        assert_ne!(
            shore_depth(&mut app, 0.0, 0.0),
            before,
            "the remembered edit bakes on the next multiple"
        );

        // A drag from frame 33 through 70 crosses the multiple at 64 and keeps going.
        // The shore after frame 70 is still the frame-64 bed; frame 96 bakes the final bed.
        for height in 33..=70 {
            raise_center(&mut app, wet, height as f32);
            app.update();
        }
        let at_seventy = shore_depth(&mut app, 0.0, 0.0);
        for _ in 0..25 {
            app.update();
        }
        assert_eq!(shore_depth(&mut app, 0.0, 0.0), at_seventy);
        app.update();
        let settled = shore_depth(&mut app, 0.0, 0.0);
        assert_ne!(
            settled, at_seventy,
            "the drag's final heights bake on the next multiple"
        );
        let expected = {
            let map = &app.world().get::<Terrain>(wet).expect("terrain").map;
            let half = 0.5 * map.world_width();
            super::ShoreField::bake_terrain(map, 12.5, [-half, -half], [half, half], DEFAULT_SWELL_PERIOD)
                .expect("bake")
                .sample(0.0, 0.0)
                .expect("sample")
                .depth
        };
        assert_eq!(settled, expected);
    }

    /// The runtime look follows the plane: deeper `max_depth` means clearer water, ripples scale
    /// with the plane's, and the look always validates.
    #[test]
    fn look_from_plane_is_valid_and_monotonic() {
        let base = WaterPlane::default();
        let look = look_from_plane(&base);
        assert!(look.validate().is_ok(), "{:?}", look.validate());
        assert!((look.normal_strength - 1.0).abs() < 1.0e-5);
        let deep = look_from_plane(&WaterPlane {
            max_depth: 40.0,
            ..base.clone()
        });
        assert!(deep.scattering < look.scattering);
        assert!(deep.absorption.iter().zip(look.absorption).all(|(d, l)| *d < l));
        let wild = look_from_plane(&WaterPlane {
            max_depth: 0.0,
            wave_frequency: 0.0,
            wave_amplitude: 1.0e9,
            foam_width: f32::NAN,
            ..base
        });
        assert!(wild.validate().is_ok(), "{:?}", wild.validate());
    }

    /// `docs/specs/water.md` § 2 by value: extinction `6 / max_depth`, half of it scattering,
    /// absorption `σ (1.2 − shallow_color)` per channel, in-scatter albedo `deep_color`, wet band
    /// `foam_width`, ripple tile `8 · 2π / wave_frequency`, ripple strength in proportion to
    /// `wave_amplitude · wave_frequency`.
    #[test]
    fn look_from_plane_follows_the_spec_formulas() {
        let plane = WaterPlane {
            max_depth: 12.0,
            shallow_color: [0.2, 0.5, 0.7],
            deep_color: [0.1, 0.2, 0.3],
            foam_width: 2.0,
            wave_frequency: 0.5,
            wave_amplitude: 0.03,
            ..WaterPlane::default()
        };
        let look = look_from_plane(&plane);
        let close = |a: f32, b: f32| (a - b).abs() < 1.0e-5;
        let sigma = 6.0 / 12.0;
        for (got, shallow) in look.absorption.iter().zip(plane.shallow_color) {
            assert!(close(*got, sigma * (1.2 - shallow)), "{:?}", look.absorption);
        }
        assert!(close(look.scattering, 0.5 * sigma));
        assert_eq!(look.scatter_color, plane.deep_color);
        assert_eq!(look.wet_width, 2.0);
        assert!(close(look.ripple_scale, 8.0 * std::f32::consts::TAU / 0.5));
        // Twice the slope, twice the strength.
        let steeper = look_from_plane(&WaterPlane {
            wave_amplitude: 0.06,
            ..plane.clone()
        });
        assert!(close(steeper.normal_strength, 2.0 * look.normal_strength));
        assert!(look.normal_strength > 0.0);
    }

    /// The clock advances once per fixed step, by the fixed step's length; a stopped clock holds.
    #[test]
    fn clock_ticks_once_per_fixed_step() {
        let mut app = App::new();
        regia_app::enable_fixed_step(&mut app, 30.0);
        app.add_plugins(WaterPlugin);
        for _ in 0..5 {
            app.update();
        }
        let clock = *app.world().resource::<WaterClock>();
        assert_eq!(clock.tick, 5, "{clock:?}");
        assert!((clock.step_seconds - 1.0 / 30.0).abs() < 1.0e-9);
        app.world_mut().resource_mut::<WaterClock>().running = false;
        app.update();
        assert_eq!(app.world().resource::<WaterClock>().tick, 5);
    }

    /// ADR-11028: the decision table of the water renderer's build.
    #[test]
    fn the_water_renderer_is_queued_on_workers_and_built_here_only_without_them() {
        // No live warm worker (headless tools, tests): built on the first update, as before.
        assert_eq!(water_step(false, false, 0, false), WaterStep::Inline);
        // A started queue: a warm job, then wait for it.
        assert_eq!(water_step(true, false, 0, false), WaterStep::Queue);
        assert_eq!(water_step(true, false, 1, true), WaterStep::Wait);
        // A job that ended without a renderer is queued once more, then the frame thread builds it.
        assert_eq!(water_step(true, false, 1, false), WaterStep::Queue);
        assert_eq!(water_step(true, false, 2, false), WaterStep::Inline);
        // Workers gone after a job was queued: the last resort at once.
        assert_eq!(water_step(false, false, 1, false), WaterStep::Inline);
        // A quitting app builds nothing.
        for queued in 0..3 {
            for workers in [false, true] {
                assert_eq!(water_step(workers, true, queued, false), WaterStep::Wait);
            }
        }
    }

    /// One app with a device at a time in the slow tests below (they share [`SLOW_GATE`]); it also
    /// serializes the tests that open fresh headless devices (ADR-1439).
    static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

    static REVIEW_BUILT_ON: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn review_record_water_device(device: &RenderDevice) -> WaterRenderer {
        REVIEW_BUILT_ON.store(device.device_id(), std::sync::atomic::Ordering::SeqCst);
        WaterRenderer::new(device)
    }

    /// A host may replace its device before replacing its warm queue. The water renderer must
    /// belong to the current device, as the VFX and game-frame warm paths already require.
    #[test]
    fn review_water_build_uses_the_world_device_when_the_queue_belongs_to_another_device() {
        let _serial = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = RenderDevice::headless().expect("old headless device (lavapipe)");
        let current = RenderDevice::headless().expect("current headless device (lavapipe)");
        assert_ne!(old.device_id(), current.device_id());
        let expected = current.device_id();
        REVIEW_BUILT_ON.store(0, std::sync::atomic::Ordering::SeqCst);
        let queue = regia_render::PipelineWarmQueue::new(1);
        queue.start(&old);
        let mut app = App::new();
        app.insert_resource(current)
            .insert_resource(queue.clone())
            .insert_resource(WaterRendererWarm {
                build: review_record_water_device,
                ..WaterRendererWarm::default()
            })
            .add_systems(Update, ensure_water_renderer);
        app.update();
        assert!(queue.wait_tier(regia_render::WarmTier::Map, std::time::Duration::from_secs(300)));
        app.update();
        queue.shutdown();
        // Deferring until a matching queue exists is safe too. Normal matching-queue
        // availability is covered by a_slow_water_renderer_build_runs_on_a_warm_worker.
        if app.world().contains_resource::<WaterState>() {
            assert_eq!(
                REVIEW_BUILT_ON.load(std::sync::atomic::Ordering::SeqCst),
                expected,
                "installed water GPU resources must belong to the world's current RenderDevice"
            );
        }
    }

    /// Even when the queue matched at submission, a completed result from before device
    /// replacement must not be installed into the replacement device's frame renderer.
    #[test]
    fn review_water_discards_a_completed_build_from_a_replaced_device() {
        let _serial = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = RenderDevice::headless().expect("old headless device (lavapipe)");
        let current = RenderDevice::headless().expect("current headless device (lavapipe)");
        let expected = current.device_id();
        assert_ne!(old.device_id(), expected);
        REVIEW_BUILT_ON.store(0, std::sync::atomic::Ordering::SeqCst);
        let queue = regia_render::PipelineWarmQueue::new(1);
        queue.start(&old);
        let mut app = App::new();
        app.insert_resource(old)
            .insert_resource(queue.clone())
            .insert_resource(WaterRendererWarm {
                build: review_record_water_device,
                ..WaterRendererWarm::default()
            })
            .add_systems(Update, ensure_water_renderer);
        app.update();
        assert!(queue.wait_tier(regia_render::WarmTier::Map, std::time::Duration::from_secs(300)));
        assert!(!app.world().contains_resource::<WaterState>());
        queue.shutdown();
        let replacement = regia_render::PipelineWarmQueue::new(1);
        replacement.start(&current);
        app.insert_resource(current).insert_resource(replacement.clone());
        // Allow separate updates to discard the stale result, queue its replacement,
        // and install the completed replacement. Each wait synchronizes actual work.
        for _ in 0..4 {
            app.update();
            assert!(replacement.wait_tier(regia_render::WarmTier::Map, std::time::Duration::from_secs(300)));
            if app.world().contains_resource::<WaterState>() {
                break;
            }
        }
        replacement.shutdown();
        assert!(app.world().contains_resource::<WaterState>());
        assert_eq!(
            REVIEW_BUILT_ON.load(std::sync::atomic::Ordering::SeqCst),
            expected,
            "a completed water job from the old device must be discarded and rebuilt"
        );
    }

    /// Replacing the render device while an older warm job is still blocked in flight detaches
    /// that job's slot and in-flight flag: the replacement device queues immediately, ignores the
    /// old job's late completion, and installs the renderer built on the new device.
    #[test]
    fn water_replaces_an_in_flight_build_when_the_render_device_changes() {
        let _serial = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (on_old_worker, release_old) = set_gate();
        let old = RenderDevice::headless().expect("old headless device (lavapipe)");
        let current = RenderDevice::headless().expect("current headless device (lavapipe)");
        let expected = current.device_id();
        assert_ne!(old.device_id(), expected);
        REVIEW_BUILT_ON.store(0, std::sync::atomic::Ordering::SeqCst);

        let old_queue = regia_render::PipelineWarmQueue::new(1);
        old_queue.start(&old);
        let mut app = App::new();
        app.insert_resource(old)
            .insert_resource(old_queue.clone())
            .insert_resource(WaterRendererWarm {
                build: slow_water,
                ..WaterRendererWarm::default()
            })
            .add_systems(Update, ensure_water_renderer);
        app.update();
        on_old_worker
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("old water job started on worker");

        let replacement = regia_render::PipelineWarmQueue::new(1);
        let (hold_tx, hold_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        replacement.push(regia_render::WarmTier::Map, "hold replacement", move |_| {
            let _ = hold_tx.send(());
            let _ = resume_rx.recv();
            Ok(())
        });
        replacement.start(&current);
        hold_rx
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("replacement worker held");

        app.world_mut().resource_mut::<WaterRendererWarm>().build = review_record_water_device;
        app.insert_resource(current).insert_resource(replacement.clone());
        app.update();
        assert_eq!(
            app.world().resource::<WaterRendererWarm>().jobs_queued(),
            1,
            "replacement device resets the warm retry count and queues its own job"
        );
        assert!(
            replacement.jobs().iter().any(|job| job.label == "water renderer"),
            "replacement water job must be queued even while the old device's job is in flight"
        );

        // Let the old device's in-flight job finish: it must neither install nor clear `is_building`.
        assert!(release_old.send(true).is_ok());
        assert!(old_queue.wait_tier(regia_render::WarmTier::Map, std::time::Duration::from_secs(300)));
        app.update();
        assert!(
            !app.world().contains_resource::<WaterState>(),
            "late completion from the old device must not be installed"
        );
        assert!(
            app.world().resource::<WaterRendererWarm>().is_building(),
            "old job completion must not clear the replacement device's in-flight state"
        );

        assert!(resume_tx.send(()).is_ok());
        assert!(replacement.wait_tier(regia_render::WarmTier::Map, std::time::Duration::from_secs(300)));
        app.update();
        assert!(app.world().contains_resource::<WaterState>());
        assert_eq!(
            REVIEW_BUILT_ON.load(std::sync::atomic::Ordering::SeqCst),
            expected,
            "water renderer must be built on the replacement device"
        );
        old_queue.shutdown();
        replacement.shutdown();
    }

    /// The slow fake compiler's controls: [`slow_water`] takes them, reports its thread and blocks
    /// until released (`true`: it builds the real renderer; `false`: it panics, a job that ends
    /// without a renderer).
    static SLOW_GATE: std::sync::Mutex<Option<SlowGate>> = std::sync::Mutex::new(None);

    struct SlowGate {
        started: std::sync::mpsc::Sender<std::thread::ThreadId>,
        release: std::sync::mpsc::Receiver<bool>,
    }

    /// A `WaterRenderer::new` stand-in for a cold DX12 compile: no cancel check inside, it
    /// returns only when the test releases it.
    fn slow_water(device: &RenderDevice) -> WaterRenderer {
        let gate = SLOW_GATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gate) = gate {
            let _ = gate.started.send(std::thread::current().id());
            if !gate.release.recv().unwrap_or(false) {
                panic!("slow water stand-in ends without a renderer on purpose");
            }
        }
        WaterRenderer::new(device)
    }

    fn set_gate() -> (
        std::sync::mpsc::Receiver<std::thread::ThreadId>,
        std::sync::mpsc::Sender<bool>,
    ) {
        let (started, on_worker) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        *SLOW_GATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(SlowGate {
            started,
            release: resume,
        });
        (on_worker, release)
    }

    /// An app with the water renderer's build only, on the process's test device, and a warm
    /// queue (started with one worker when `workers`); `None` without an adapter.
    fn water_app(
        build: fn(&RenderDevice) -> WaterRenderer,
        workers: bool,
    ) -> Option<(App, regia_render::PipelineWarmQueue)> {
        let Ok(device) = RenderDevice::shared_headless() else {
            eprintln!("skipping: no GPU adapter (lavapipe) available");
            return None;
        };
        let queue = regia_render::PipelineWarmQueue::new(1);
        if workers {
            queue.start(&device);
        }
        let mut app = App::new();
        app.insert_resource(device)
            .insert_resource(queue.clone())
            .insert_resource(WaterRendererWarm {
                build,
                ..WaterRendererWarm::default()
            })
            .add_systems(Update, ensure_water_renderer);
        Some((app, queue))
    }

    /// ADR-11028: with a started warm queue the water renderer (seconds of driver compiles on a
    /// cold DX12 cache) is built by a warm job: while the slow fake compile runs, every update
    /// returns, no `WaterState` is inserted and the frame thread compiles no pipeline; the update
    /// after the job lands inserts the renderer it built. Built inline, the first update would not
    /// return until the release, which comes only after the updates (the `recv_timeout` guard
    /// turns that into a failure). Needs the headless device (lavapipe).
    #[test]
    fn a_slow_water_renderer_build_runs_on_a_warm_worker() {
        let _serial = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (on_worker, release) = set_gate();
        let Some((mut app, queue)) = water_app(slow_water, true) else {
            return;
        };
        let here = regia_render::pipeline_cache::pipelines_created_on_this_thread();
        app.update();
        let worker = on_worker
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the water build started on a worker");
        assert_ne!(worker, std::thread::current().id(), "built off the frame thread");
        for _ in 0..30 {
            app.update();
        }
        assert!(
            !app.world().contains_resource::<WaterState>(),
            "no renderer before the job lands"
        );
        assert_eq!(
            app.world().resource::<WaterRendererWarm>().jobs_queued(),
            1,
            "one job"
        );
        assert!(release.send(true).is_ok(), "the stand-in waits for its release");
        assert!(
            queue.wait_tier(regia_render::WarmTier::Map, std::time::Duration::from_secs(300)),
            "map tier"
        );
        app.update();
        assert!(
            app.world().contains_resource::<WaterState>(),
            "installed after the job"
        );
        assert_eq!(
            regia_render::pipeline_cache::pipelines_created_on_this_thread(),
            here,
            "the frame thread compiled no water pipeline"
        );
        assert_eq!(app.world().resource::<WaterRendererWarm>().jobs_queued(), 1);
        queue.shutdown();
    }

    /// Without live warm workers the renderer is built on the first update, as before, and that
    /// build is visible to the per-thread pipeline counter the worker test relies on.
    #[test]
    fn without_warm_workers_the_water_renderer_is_built_on_the_first_update() {
        let _serial = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((mut app, _queue)) = water_app(WaterRenderer::new, false) else {
            return;
        };
        let here = regia_render::pipeline_cache::pipelines_created_on_this_thread();
        app.update();
        assert!(app.world().contains_resource::<WaterState>());
        assert_eq!(app.world().resource::<WaterRendererWarm>().jobs_queued(), 0);
        assert!(
            regia_render::pipeline_cache::pipelines_created_on_this_thread() > here,
            "the inline build compiles on this thread (the counter sees water pipelines)"
        );
    }

    /// A job that ends without a renderer (a panic the queue catches) is queued once more; the
    /// second job's renderer is installed, and the frame thread built none.
    #[test]
    fn a_water_job_lost_once_is_queued_again() {
        let _serial = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (on_worker, release) = set_gate();
        let Some((mut app, queue)) = water_app(slow_water, true) else {
            return;
        };
        let here = regia_render::pipeline_cache::pipelines_created_on_this_thread();
        app.update();
        on_worker
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the water build started on a worker");
        assert!(release.send(false).is_ok(), "the stand-in waits for its release");
        assert!(
            queue.wait_tier(regia_render::WarmTier::Map, std::time::Duration::from_secs(120)),
            "map tier"
        );
        assert!(!app.world().resource::<WaterRendererWarm>().is_building());
        app.update();
        assert!(!app.world().contains_resource::<WaterState>());
        assert_eq!(
            app.world().resource::<WaterRendererWarm>().jobs_queued(),
            2,
            "queued again"
        );
        // The gate was taken by the first job: the second builds at once.
        assert!(
            queue.wait_tier(regia_render::WarmTier::Map, std::time::Duration::from_secs(300)),
            "map tier"
        );
        app.update();
        assert!(app.world().contains_resource::<WaterState>());
        assert_eq!(
            regia_render::pipeline_cache::pipelines_created_on_this_thread(),
            here
        );
        queue.shutdown();
    }

    /// ADR-11028: a quit while the water build is inside its slow compile: the bounded stop
    /// returns with the build still running (its worker left compiling), and the updates after it
    /// build no renderer on the frame thread. Needs the headless device (lavapipe).
    #[test]
    fn a_quitting_app_builds_no_water_renderer_on_the_frame_thread() {
        let _serial = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (on_worker, release) = set_gate();
        let Some((mut app, queue)) = water_app(slow_water, true) else {
            return;
        };
        let here = regia_render::pipeline_cache::pipelines_created_on_this_thread();
        app.update();
        on_worker
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the water build started on a worker");
        let left = queue.shutdown_within(std::time::Duration::from_millis(500));
        assert_eq!(left, 1, "the stop left the compiling worker to finish on its own");
        for _ in 0..3 {
            app.update();
        }
        assert!(!app.world().contains_resource::<WaterState>());
        assert_eq!(
            regia_render::pipeline_cache::pipelines_created_on_this_thread(),
            here
        );
        // Only now does the "compile" end (without a renderer); nothing waits for it.
        assert!(
            release.send(false).is_ok(),
            "the stand-in was still in its compile"
        );
        app.update();
        assert!(
            !app.world().contains_resource::<WaterState>(),
            "nothing built at shutdown"
        );
    }
}

/// Regression check: device recovery and the water warm job.
#[cfg(test)]
mod pregate_review_a_tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use regia_app::prelude::*;

    use super::{WaterRendererWarm, drop_gpu_for_device_recovery};

    /// A device loss while the water renderer's warm job still compiles on the old device: the
    /// recovery hook drops `WaterState` but keeps `WaterRendererWarm`, whose slot the orphaned job
    /// fills when it finishes. `ensure_water_renderer` then takes that old-device renderer and draws
    /// it with the new device (a cross-device validation error). The hook must detach the slot (or
    /// drop the warm) so only a job on the new device can fill what the next update takes.
    #[test]
    fn pregate_review_a_recovery_forgets_the_lost_devices_water_job() {
        let mut world = World::new();
        let warm = WaterRendererWarm::default();
        warm.in_flight.store(true, Ordering::SeqCst);
        // What the old device's job holds and fills when its compile ends.
        let job_slot = Arc::clone(&warm.slot);
        world.insert_resource(warm);
        drop_gpu_for_device_recovery(&mut world);
        if let Some(warm) = world.get_resource::<WaterRendererWarm>() {
            assert!(
                !Arc::ptr_eq(&warm.slot, &job_slot),
                "the lost device's water job still fills the slot the next update takes"
            );
            assert!(
                !warm.is_building(),
                "the new device waits for a job that runs on the old one"
            );
        }
    }
}
