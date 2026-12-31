// SPDX-License-Identifier: MPL-2.0
//! The switch of the shallow-water window and the system that moves and steps it with the camera (spec 148).

use regia_app::prelude::*;
use regia_ecs::ecs::system::SystemParam;
use regia_render::{ExtractedFrame, ExtractedTarget, RenderDevice};
use serde::Serialize;

use super::{
    SeaPoint, ShallowBudget, ShallowCoupling, ShallowDisc, ShallowDrawFeed, ShallowSea, ShallowSurface,
    ShallowWaterConfig, ShallowWaterError, ShallowWaterGpu, ShallowWindow, ShoreOwner, sand_moisture,
    shore_owner,
};
use crate::sand_wet::WetnessMask;
use crate::water_body::WaterQuery;
use crate::water_body::swash::incident_wave;
use crate::{
    AnalyticBed, SandWetnessMask, SwashBedSource, SwashConfig, SwashSettings, Terrain, TerrainDeformation,
    TerrainHeightsChanged, TerrainMap, WaterClock, WaterState,
};

/// Time between two copies of the water for the visual query and the wetness (s).
const SURFACE_SECONDS: f64 = 0.25;
/// Time in which wet ground dries, for a mask that this window makes (s).
const DRY_SECONDS: f32 = 90.0;

/// Bodies that push the water while [`ShallowCoupling::bodies`] is on. The game fills it; the solver takes the
/// first [`super::MAX_DISCS`] of them each frame.
#[derive(Resource, Debug, Clone, PartialEq, Default)]
pub struct ShallowDiscs(pub Vec<ShallowDisc>);

/// Host and agent switch of the shallow-water window. Off by default.
///
/// The water is visual and local to this machine: never lockstep, never replicated, and not for gameplay queries.
#[derive(Resource, Debug, Clone, PartialEq, Default, Serialize)]
pub struct ShallowWaterSettings {
    /// `true` runs the solver. `false` frees everything it holds.
    pub enabled: bool,
    /// Window, friction, borders and sources. A new size, cell or rest level starts the water again; the
    /// rest applies to the running window.
    pub config: ShallowWaterConfig,
}

/// What the shallow-water window is doing.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case", tag = "status", content = "reason")]
pub enum ShallowWaterStatus {
    /// Switched off. Nothing exists on the GPU.
    #[default]
    Off,
    /// Switched on, and no render device exists yet.
    Waiting,
    /// Running.
    Running,
    /// A setting or a GPU call failed. It is tried again when the settings change.
    Failed(String),
    /// The device cannot run the solver. The water looks as it does with the switch off.
    Unsupported(String),
}

/// The running shallow-water window; empty while it is off.
#[derive(Resource, Debug, Default)]
pub struct ShallowWaterState {
    gpu: Option<ShallowWaterGpu>,
    status: ShallowWaterStatus,
    /// Settings that failed. They are not tried again until they change.
    refused: Option<ShallowWaterConfig>,
    /// Water clock tick of the last step.
    tick: Option<u64>,
    /// Terrain and deformation generation the ground was read from.
    ground: Option<(Entity, u64)>,
    /// The last copy of the water that arrived, and its volume budget.
    surface: Option<(ShallowSurface, ShallowBudget)>,
    /// Water clock tick of the last copy that was asked for.
    asked: Option<u64>,
    /// How wet the ground of the window is, texel for cell.
    film: Option<WetnessMask>,
}

impl ShallowWaterState {
    /// The solver, while it runs.
    #[must_use]
    pub fn gpu(&self) -> Option<&ShallowWaterGpu> {
        self.gpu.as_ref()
    }

    /// The solver, for a tool that reads the water back.
    #[must_use]
    pub fn gpu_mut(&mut self) -> Option<&mut ShallowWaterGpu> {
        self.gpu.as_mut()
    }

    /// What the window is doing.
    #[must_use]
    pub fn status(&self) -> &ShallowWaterStatus {
        &self.status
    }

    /// The terrain whose height samples supplied the current window.
    #[must_use]
    pub fn terrain_entity(&self) -> Option<Entity> {
        self.ground.map(|(entity, _)| entity)
    }

    /// Latest paired optical sample for the underwater medium, inside the drawn window.
    pub(crate) fn sediment_at(&self, x: f32, z: f32) -> Option<f32> {
        let [min_x, min_z, max_x, max_z] = self.owned_area()?;
        if x < min_x || x >= max_x || z < min_z || z >= max_z {
            return None;
        }
        let gpu = self.gpu()?;
        let layer = gpu.sediment_copy()?;
        let water = self.surface().filter(|s| s.window == layer.window())?;
        let at = water.cell_at(x, z)?;
        let cell = layer.cells().get(at)?;
        Some(cell.camera_load(gpu.window(), gpu.config(), [x, z], water.cells.get(at)?[1]))
    }

    /// The most recent copy for the visual query, wetness or suspended sediment.
    #[must_use]
    pub fn surface(&self) -> Option<&ShallowSurface> {
        self.surface.as_ref().map(|(surface, _)| surface)
    }

    /// Where the water of [`Self::surface`] came from and went.
    #[must_use]
    pub fn budget(&self) -> Option<&ShallowBudget> {
        self.surface.as_ref().map(|(_, budget)| budget)
    }

    /// The area `[min_x, min_z, max_x, max_z]` that this window owns while it runs with
    /// [`ShallowCoupling::own_shore`] on. No other surface is drawn or counted there.
    #[must_use]
    pub fn owned_area(&self) -> Option<[f32; 4]> {
        let gpu = self.gpu.as_ref()?;
        gpu.config()
            .coupling
            .own_shore
            .then(|| gpu.window().world_bounds())
    }

    /// The water to draw, while this window owns the shore ([`Self::owned_area`]). With
    /// [`ShallowCoupling::own_shore`] off the window is computed and other surfaces are drawn.
    #[must_use]
    pub fn draw_feed(&self) -> Option<ShallowDrawFeed> {
        self.owned_area()?;
        self.gpu.as_ref().map(ShallowDrawFeed::new)
    }

    /// GPU memory held (bytes); 0 while off.
    #[must_use]
    pub fn gpu_bytes(&self) -> u64 {
        self.gpu.as_ref().map_or(0, ShallowWaterGpu::gpu_bytes)
    }

    fn refuse(&mut self, config: &ShallowWaterConfig, error: &ShallowWaterError) {
        tracing::warn!(target: "regia_terrain", "shallow water is not running: {error}");
        let reason = error.to_string();
        *self = Self {
            status: match error {
                ShallowWaterError::Unsupported(_) => ShallowWaterStatus::Unsupported(reason),
                ShallowWaterError::Config(_) | ShallowWaterError::Render(_) => {
                    ShallowWaterStatus::Failed(reason)
                }
            },
            refused: Some(config.clone()),
            ..Self::default()
        };
    }
}

/// Adds the shallow-water window, switched off. [`crate::WaterPlugin`] adds it too.
#[derive(Debug, Default)]
pub struct ShallowWaterPlugin;

impl Plugin for ShallowWaterPlugin {
    fn build(&self, app: &mut App) {
        regia_render::add_device_recovery_hook(app, "regia_terrain.shallow_water", drop_for_device_recovery);
        app.init_resource::<ShallowWaterSettings>()
            .init_resource::<ShallowWaterState>()
            .init_resource::<ShallowDiscs>()
            .add_message::<TerrainHeightsChanged>()
            .add_systems(
                Render,
                (wet_shallow_ground, sync_shallow_water)
                    .chain()
                    .after(regia_render::extract_frame)
                    .before(regia_render::render_texture_views),
            );
    }
}

/// The buffers go with the lost device; the next frame starts again on the new one.
fn drop_for_device_recovery(world: &mut World) {
    if let Some(mut state) = world.get_resource_mut::<ShallowWaterState>() {
        *state = ShallowWaterState::default();
    }
}

/// Whether the map covers world (x, z).
fn covers(map: &TerrainMap, [x, z]: [f32; 2]) -> bool {
    let origin = map.grid_origin();
    (x - origin[0]).abs() <= 0.5 * map.world_width() && (z - origin[1]).abs() <= 0.5 * map.world_depth()
}

/// The terrain under the window: its height, and its seepage by material.
struct TerrainBed<'a> {
    terrain: &'a Terrain,
    coupling: &'a ShallowCoupling,
    sediment: &'a super::SedimentConfig,
    revision: u64,
}

impl SwashBedSource for TerrainBed<'_> {
    fn bed_height(&self, x: f32, z: f32) -> f32 {
        self.terrain.map.sample_bilinear(x, z)
    }

    fn bed_revision(&self) -> u64 {
        self.revision
    }

    fn sediment_material(&self, x: f32, z: f32) -> Option<super::SedimentMaterial> {
        if self.sediment.layers.is_empty() {
            return None;
        }
        let map = &self.terrain.map;
        let layers = &self.terrain.layers;
        let weights = layers.weights_full(
            map.normal_at(x, z)[1].clamp(-1.0, 1.0).acos(),
            map.sample_bilinear(x, z),
            map.aspect_at(x, z),
            |radius| map.curvature_at(x, z, radius),
            None,
        );
        let (layer, _) = layers
            .layers
            .iter()
            .zip(weights.iter())
            .max_by(|a, b| a.1.total_cmp(b.1))?;
        self.sediment.layers.get(&layer.name).copied()
    }

    fn soak_rate(&self, x: f32, z: f32) -> Option<f32> {
        if self.coupling.soak_layers.is_empty() {
            return None;
        }
        let map = &self.terrain.map;
        let slope = map.normal_at(x, z)[1].clamp(-1.0, 1.0).acos();
        let layers = &self.terrain.layers;
        let weights = layers.weights_full(
            slope,
            map.sample_bilinear(x, z),
            map.aspect_at(x, z),
            |radius| map.curvature_at(x, z, radius),
            None,
        );
        let named = layers.layers.iter().zip(&weights);
        Some(
            named
                .map(|(layer, weight)| weight * self.coupling.layer_rate(&layer.name))
                .sum(),
        )
    }
}

/// What the window reads from the world.
#[derive(SystemParam)]
pub(crate) struct Surroundings<'w, 's> {
    clock: Option<Res<'w, WaterClock>>,
    deformation: Option<Res<'w, TerrainDeformation>>,
    terrains: Query<'w, 's, (Entity, Ref<'static, Terrain>)>,
    edits: MessageReader<'w, 's, TerrainHeightsChanged>,
    water: WaterQuery<'w, 's>,
    renderer: Option<Res<'w, WaterState>>,
    swash: Option<Res<'w, SwashSettings>>,
    discs: Res<'w, ShallowDiscs>,
}

impl Surroundings<'_, '_> {
    /// The swash strip while it runs.
    fn swash(&self) -> Option<&SwashConfig> {
        self.swash
            .as_deref()
            .filter(|swash| swash.enabled)
            .map(|swash| &swash.config)
    }

    /// Reads the sea around the window, or `None` when nothing uses it or it has no level.
    fn sea(
        &self,
        coupling: &ShallowCoupling,
        window: &ShallowWindow,
        plane: Option<f32>,
        bed: &dyn SwashBedSource,
    ) -> Option<ShallowSea> {
        if !(coupling.sea || coupling.soak) {
            return None;
        }
        let level = coupling.sea_level.or(plane)?;
        if !coupling.sea {
            return Some(ShallowSea::still(level));
        }
        let _span = tracing::info_span!(target: "regia_terrain", "shallow_water_sea").entered();
        // An explicit level moves the terrain's water with its waves.
        let tide = plane.map_or(0.0, |plane| level - plane);
        let strip = self.swash().filter(|_| coupling.own_shore);
        let time = self
            .renderer
            .as_ref()
            .map_or(0.0, |water| water.renderer.swash_time());
        Some(ShallowSea::sampled(level, window, coupling, |x, z| {
            if let Some(strip) = strip.filter(|strip| strip.world_to_grid(x, z).is_some()) {
                let (wave, [along, across]) =
                    incident_wave(strip, [x, z], time, level - bed.bed_height(x, z));
                let (axis_x, axis_z) = strip.strip_axes();
                return Some(SeaPoint {
                    height: level + wave,
                    velocity: [
                        along * axis_x[0] + across * axis_z[0],
                        along * axis_x[1] + across * axis_z[1],
                    ],
                });
            }
            match self.water.surface(x, z, None) {
                Some((_, surface)) => Some(SeaPoint {
                    height: surface.height + tide,
                    velocity: [surface.velocity[0], surface.velocity[2]],
                }),
                None => coupling.sea_level.map(|height| SeaPoint {
                    height,
                    velocity: [0.0, 0.0],
                }),
            }
        }))
    }
}

/// Creates, moves and steps the window, or frees it when the switch is off.
pub(crate) fn sync_shallow_water(
    settings: Res<ShallowWaterSettings>,
    mut state: ResMut<ShallowWaterState>,
    device: Option<Res<RenderDevice>>,
    frame: Option<Res<ExtractedFrame>>,
    mut around: Surroundings,
) {
    let edits: Vec<(Option<Entity>, [f32; 4])> = around
        .edits
        .read()
        .map(|edit| {
            let (low, high) = (edit.world_min, edit.world_max);
            (edit.entity, [low[0], low[2], high[0], high[2]])
        })
        .collect();
    if !settings.enabled {
        if state.status != ShallowWaterStatus::Off {
            *state = ShallowWaterState::default();
        }
        return;
    }
    let _span = tracing::info_span!(target: "regia_terrain", "sync_shallow_water").entered();
    let config = &settings.config;
    if state.refused.as_ref() == Some(config) {
        return;
    }
    let Some(device) = device else {
        *state = ShallowWaterState {
            status: ShallowWaterStatus::Waiting,
            ..ShallowWaterState::default()
        };
        return;
    };
    let center = frame
        .as_ref()
        .and_then(|frame| {
            let window = |view: &&regia_render::ExtractedView| matches!(view.target, ExtractedTarget::Window);
            frame.views.iter().find(window).or(frame.views.first())
        })
        .map_or([0.0, 0.0], |view| [view.camera.eye[0], view.camera.eye[2]]);
    let terrain = around
        .terrains
        .iter()
        .find(|(_, terrain)| covers(&terrain.map, center))
        .or_else(|| around.terrains.iter().next());
    let generation = (around.deformation.as_ref()).map_or(0, |deformation| deformation.generation());
    let flat = AnalyticBed::new(|_: f32, _: f32| 0.0);
    let terrain_bed = terrain.as_ref().map(|(_, terrain)| TerrainBed {
        terrain,
        coupling: &config.coupling,
        sediment: &config.sediment,
        revision: generation,
    });
    let bed: &dyn SwashBedSource = match &terrain_bed {
        Some(bed) => bed,
        None => &flat,
    };
    let ground = terrain.as_ref().map(|(entity, _)| (*entity, generation));
    let plane = (terrain.as_ref())
        .and_then(|(_, terrain)| terrain.water.as_ref())
        .map(|plane| plane.level);
    let clock = around.clock.as_deref().copied().unwrap_or_default();

    let running = match state.gpu.as_mut().map(|gpu| gpu.retune_with_bed(config, bed)) {
        Some(Ok(same_window)) => same_window,
        Some(Err(error)) => return state.refuse(config, &error),
        None => false,
    };
    if !running {
        match ShallowWaterGpu::new(&device, config.clone(), center, bed) {
            Ok(mut gpu) => {
                gpu.set_sea(around.sea(&config.coupling, &gpu.window(), plane, bed));
                *state = ShallowWaterState {
                    gpu: Some(gpu),
                    status: ShallowWaterStatus::Running,
                    tick: Some(clock.tick),
                    ground,
                    ..ShallowWaterState::default()
                };
            }
            Err(error) => state.refuse(config, &error),
        }
        return;
    }
    let state = &mut *state;
    let Some(gpu) = state.gpu.as_mut() else { return };
    let same_terrain = state.ground.map(|(entity, _)| entity) == ground.map(|(entity, _)| entity);
    if !same_terrain {
        // A different authored surface can occupy the same world coordinates.
        // Never bake the previous terrain's relief into its replacement.
        gpu.clear_sediment();
        state.asked = None;
    }
    gpu.follow(center, bed, !same_terrain);
    if let Some((entity, terrain)) = terrain
        .as_ref()
        .filter(|_| same_terrain && config.coupling.ground)
    {
        // A cell between two samples changes with either of them.
        let (reach_x, reach_z) = (terrain.map.sample_spacing(), terrain.map.sample_spacing_z());
        let mut told = false;
        for (_, [x0, z0, x1, z1]) in edits.iter().filter(|(edited, _)| *edited == Some(*entity)) {
            gpu.refresh(
                bed,
                Some([x0 - reach_x, z0 - reach_z, x1 + reach_x, z1 + reach_z]),
            );
            told = true;
        }
        if !told && (state.ground != ground || terrain.is_changed()) {
            gpu.refresh(bed, None);
        }
    }
    state.ground = ground;
    gpu.set_sea(around.sea(&config.coupling, &gpu.window(), plane, bed));
    gpu.set_discs(if config.coupling.bodies {
        &around.discs.0
    } else {
        &[]
    });
    let ticks = clock.tick.saturating_sub(state.tick.unwrap_or(clock.tick));
    state.tick = Some(clock.tick);
    gpu.advance((ticks as f64 * clock.step_seconds) as f32);

    if !config.coupling.needs_surface() && !config.sediment.enabled {
        state.surface = None;
        state.film = None;
        state.asked = None;
        return;
    }
    let due = |asked: u64| clock.tick.saturating_sub(asked) as f64 * clock.step_seconds >= SURFACE_SECONDS;
    if state.asked.is_none_or(due) {
        gpu.request_surface(clock.tick);
        state.asked = Some(clock.tick);
    }
}

/// Takes a copy of the water that arrived and wets the ground with it.
pub(crate) fn wet_shallow_ground(
    mut commands: Commands,
    mut state: ResMut<ShallowWaterState>,
    clock: Option<Res<WaterClock>>,
    swash: Option<Res<SwashSettings>>,
    terrains: Query<&Terrain>,
    mask: Option<ResMut<WetnessMask>>,
    sand: Option<ResMut<SandWetnessMask>>,
) {
    let state = &mut *state;
    let Some(gpu) = state
        .gpu
        .as_mut()
        .filter(|gpu| gpu.config().coupling.needs_surface() || gpu.config().sediment.enabled)
    else {
        return;
    };
    let Some((surface, budget)) = gpu.take_surface() else {
        return;
    };
    let coupling = gpu.config().coupling.clone();
    let owned = coupling.own_shore.then(|| gpu.window().world_bounds());
    let before = state
        .surface
        .as_ref()
        .map_or(surface.tick, |(before, _)| before.tick);
    let step = clock.map_or(0.0, |clock| clock.step_seconds);
    let seconds = (surface.tick.saturating_sub(before) as f64 * step) as f32;
    if coupling.wetness || coupling.sand_angle {
        let _span = tracing::info_span!(target: "regia_terrain", "wet_shallow_ground").entered();
        let strip = swash
            .as_deref()
            .filter(|swash| swash.enabled)
            .map(|swash| &swash.config);
        let skip = |x: f32, z: f32| shore_owner(x, z, owned, strip) == ShoreOwner::Swash;
        let mut film = film_over(&surface.window, state.film.as_ref());
        if let Some(film) = film.as_mut()
            && let Err(error) = surface.wet_mask(film, seconds, skip)
        {
            tracing::warn!(target: "regia_terrain", "shallow water wets no ground: {error}");
        }
        if coupling.wetness
            && let Some(film) = film.as_ref()
        {
            match mask {
                // The mask that an earlier copy put here follows the window. Any other one belongs to the game
                // and keeps its place.
                Some(mut mask) if !state.film.as_ref().is_some_and(|old| same_grid(old, &mask)) => {
                    if let Err(error) = surface.wet_mask(&mut mask, seconds, skip) {
                        tracing::warn!(target: "regia_terrain", "shallow water wets no mask: {error}");
                    }
                }
                Some(mut mask) => *mask = film.clone(),
                None => commands.insert_resource(film.clone()),
            }
        }
        if coupling.sand_angle
            && let Some(film) = film.as_ref()
            && let Some(terrain) = terrains.iter().next()
            && let Some(moisture) = sand_moisture(&terrain.map, film, sand.as_deref())
        {
            match sand {
                Some(mut sand) => {
                    sand.set_if_neq(moisture);
                }
                None => commands.insert_resource(moisture),
            }
        }
        state.film = film;
    } else {
        state.film = None;
    }
    state.surface = Some((surface, budget));
}

/// Whether two masks cover the same texels.
fn same_grid(a: &WetnessMask, b: &WetnessMask) -> bool {
    [a.origin_x, a.origin_z, a.cell_m] == [b.origin_x, b.origin_z, b.cell_m]
        && [a.width, a.depth] == [b.width, b.depth]
}

/// The film over a window. Ground that `before` covers keeps its wetness; the rest is dry.
fn film_over(window: &ShallowWindow, before: Option<&WetnessMask>) -> Option<WetnessMask> {
    let [x, z, ..] = window.world_bounds();
    let (cell, size) = (window.cell_size, window.size);
    let mut film = WetnessMask::try_new(x, z, cell, size, size, DRY_SECONDS).ok()?;
    let Some(before) = before.filter(|before| before.cell_m == cell) else {
        return Some(film);
    };
    if same_grid(before, &film) {
        return Some(before.clone());
    }
    let shift = |new: f32, old: f32| ((new - old) / cell).round() as i64;
    let (dx, dz) = (shift(x, before.origin_x), shift(z, before.origin_z));
    for row in 0..i64::from(size) {
        for column in 0..i64::from(size) {
            let (old_x, old_z) = (column + dx, row + dz);
            if (0..i64::from(before.width)).contains(&old_x) && (0..i64::from(before.depth)).contains(&old_z)
            {
                let from = (old_z * i64::from(before.width) + old_x) as usize;
                let to = (row * i64::from(size) + column) as usize;
                film.wetness[to] = before.wetness[from];
                film.reach[to] = before.reach[from];
                film.last_wet_s[to] = before.last_wet_s[from];
            }
        }
    }
    film.time_s = before.time_s;
    film.writer = before.writer;
    Some(film)
}
