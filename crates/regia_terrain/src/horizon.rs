// SPDX-License-Identifier: MPL-2.0
//! Far-field horizon panorama (ADR-16492).
//!
//! Past the last drawn streaming ring the frame has nothing to rasterise, so a
//! forest ends in a hard edge that fog only hides. This module bakes that far
//! field once per world cell into an unlit cylindrical strip (albedo, normal,
//! distance, height, coverage) and relights the strip from the frame's sun, sky
//! and fog. A tick bakes at most [`HorizonSettings::rays_per_step`] texels, so
//! the bake never fills a frame by itself.
//!
//! The strip is cylindrical: column 0 faces +Z and rows run from
//! [`HorizonSettings::elev_min`] up to [`HorizonSettings::elev_max`]. Yaw `0` is
//! +Z, matching a sun azimuth measured from north in the same frame. Live
//! geometry inside the radius keeps the pixel; a hit closer than the radius is
//! stored with coverage `0`.

use std::sync::{Arc, Mutex, PoisonError};

// The glob is required: `Resource`'s derive emits `bevy_ecs::...`, and that name
// is in scope only through the prelude re-export.
use regia_app::prelude::*;
use regia_render::{FogSettings, QualityTier, apply_fog};

use crate::TerrainView;

/// Azimuth columns of a default strip.
pub const DEFAULT_COLUMNS: u32 = 256;
/// Elevation rows of a default strip.
pub const DEFAULT_ROWS: u32 = 64;
/// World radius (meters) past which the strip owns the pixel. Matches the
/// scatter impostor far end.
pub const DEFAULT_RADIUS_M: f32 = 2000.0;
/// World-cell size (meters) the bake is anchored to.
pub const DEFAULT_CELL_M: f32 = 256.0;
/// Extra meters past the cell edge before a camera move starts another bake.
pub const DEFAULT_HYSTERESIS_M: f32 = 32.0;
/// Texels one tick may trace.
pub const DEFAULT_RAYS_PER_STEP: u32 = 4096;
/// Width (meters) of the smoothstep that blends the strip in across the radius.
pub const DEFAULT_SEAM_BAND_M: f32 = 64.0;
/// Lowest elevation (radians) stored in the strip.
pub const DEFAULT_ELEV_MIN: f32 = -0.15;
/// Highest elevation (radians) stored in the strip.
pub const DEFAULT_ELEV_MAX: f32 = 0.45;
/// Largest column count a bake will allocate.
pub const MAX_COLUMNS: u32 = 2048;
/// Largest row count a bake will allocate.
pub const MAX_ROWS: u32 = 512;
/// Largest ray count one tick will trace, whatever the settings ask.
pub const MAX_RAYS_PER_STEP: u32 = 65_536;
/// Workgroup size of the GPU bake. [`dispatch_groups`] rounds a ray count up to this.
pub const BAKE_WORKGROUP: u32 = 64;

/// Whether the panorama is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HorizonMode {
    /// Medium, High and Ultra on desktop. Low, VeryLow, Deck, mobile tiers and
    /// Android stay off until [`HorizonSettings::measured_cheap`] is set.
    #[default]
    Auto,
    /// Draw on every tier, including Android.
    On,
    /// Do not draw and do not spend bake rays.
    Off,
}

impl HorizonMode {
    /// Protocol name: `auto`, `on` or `off`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// Bake and draw settings. Public fields are the host-facing settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HorizonSettings {
    /// Master switch. See [`HorizonMode`].
    pub mode: HorizonMode,
    /// Radius R (meters). Hits closer than this are stored with coverage 0.
    pub radius_m: f32,
    /// Cell size (meters) on XZ. The bake center is the cell center at the camera height.
    pub cell_m: f32,
    /// Meters past the cell border the camera may travel before a new bake starts.
    pub hysteresis_m: f32,
    /// Azimuth columns.
    pub columns: u32,
    /// Elevation rows.
    pub rows: u32,
    /// Maximum texels traced in one [`HorizonBaker::tick`].
    pub rays_per_step: u32,
    /// Full width (meters) of the seam smoothstep, centered on [`Self::radius_m`].
    pub seam_band_m: f32,
    /// Lowest stored elevation (radians).
    pub elev_min: f32,
    /// Highest stored elevation (radians). Must be above [`Self::elev_min`].
    pub elev_max: f32,
    /// Lets Auto enable the panorama on Low, mobile, Deck and Android after a
    /// measured frame says the draw is cheap.
    pub measured_cheap: bool,
}

impl Default for HorizonSettings {
    fn default() -> Self {
        Self {
            mode: HorizonMode::Auto,
            radius_m: DEFAULT_RADIUS_M,
            cell_m: DEFAULT_CELL_M,
            hysteresis_m: DEFAULT_HYSTERESIS_M,
            columns: DEFAULT_COLUMNS,
            rows: DEFAULT_ROWS,
            rays_per_step: DEFAULT_RAYS_PER_STEP,
            seam_band_m: DEFAULT_SEAM_BAND_M,
            elev_min: DEFAULT_ELEV_MIN,
            elev_max: DEFAULT_ELEV_MAX,
            measured_cheap: false,
        }
    }
}

impl HorizonSettings {
    /// Replaces non-finite or empty values with the defaults and clamps the counts.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let mut out = self;
        out.radius_m = finite_positive(self.radius_m, DEFAULT_RADIUS_M);
        out.cell_m = finite_positive(self.cell_m, DEFAULT_CELL_M);
        out.hysteresis_m = if self.hysteresis_m.is_finite() && self.hysteresis_m >= 0.0 {
            self.hysteresis_m
        } else {
            DEFAULT_HYSTERESIS_M
        };
        out.columns = self.columns.clamp(1, MAX_COLUMNS);
        out.rows = self.rows.clamp(1, MAX_ROWS);
        out.rays_per_step = self.rays_per_step.clamp(1, MAX_RAYS_PER_STEP);
        out.seam_band_m = finite_positive(self.seam_band_m, DEFAULT_SEAM_BAND_M);
        out.elev_min = if self.elev_min.is_finite() {
            self.elev_min
        } else {
            DEFAULT_ELEV_MIN
        };
        out.elev_max = if self.elev_max.is_finite() && self.elev_max > out.elev_min {
            self.elev_max
        } else {
            out.elev_min + 0.5
        };
        out
    }

    /// Texels in one strip.
    #[must_use]
    pub fn texel_count(self) -> u32 {
        let s = self.sanitized();
        s.columns.saturating_mul(s.rows)
    }
}

/// Ground the bake rays can hit.
#[derive(Clone, Debug, PartialEq)]
pub enum HorizonGround {
    /// Infinite plane `y = height`.
    Plane {
        /// World Y of the plane (meters).
        height: f32,
        /// Linear albedo.
        albedo: [f32; 3],
    },
    /// Height samples on a regular XZ grid. `samples` is row-major, X fastest,
    /// length `width * depth`. A grid that fails that check is missed, not panicked.
    Grid {
        /// World XZ of sample (0, 0).
        origin: [f32; 2],
        /// Meters between samples. Must be positive.
        spacing: f32,
        /// Sample count along X. At least 2.
        width: u32,
        /// Sample count along Z. At least 2.
        depth: u32,
        /// Heights (meters), X fastest.
        samples: Vec<f32>,
        /// Linear albedo of every sample.
        albedo: [f32; 3],
    },
}

impl Default for HorizonGround {
    fn default() -> Self {
        Self::Plane {
            height: 0.0,
            albedo: [0.32, 0.34, 0.28],
        }
    }
}

/// A streaming proxy the bake draws as a bounding sphere with a flat albedo.
/// Live meshes still draw inside the radius; the sphere only fills the strip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HorizonProxy {
    /// Sphere center (meters).
    pub center: [f32; 3],
    /// Sphere radius (meters). Non-positive radii are missed.
    pub radius: f32,
    /// Linear albedo.
    pub albedo: [f32; 3],
}

/// A scatter impostor the bake draws as a vertical card facing the bake center.
/// The card is not a resample of the impostor atlas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HorizonImpostor {
    /// Card center (meters).
    pub position: [f32; 3],
    /// Half width along the card's horizontal axis (meters).
    pub half_w: f32,
    /// Half height along Y (meters).
    pub half_h: f32,
    /// Linear albedo.
    pub albedo: [f32; 3],
}

/// What one bake traces. The baker copies this when a bake starts, so a later
/// edit does not move rays that are already in flight.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HorizonScene {
    /// Terrain stand-in.
    pub ground: HorizonGround,
    /// HLOD proxies past the radius.
    pub proxies: Vec<HorizonProxy>,
    /// Scatter impostors past the radius.
    pub impostors: Vec<HorizonImpostor>,
}

/// One unlit texel of the cylindrical strip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HorizonTexel {
    /// Linear albedo. Zero when nothing was hit.
    pub albedo: [f32; 3],
    /// World normal. Up when nothing was hit.
    pub normal: [f32; 3],
    /// Distance from the bake center (meters).
    pub depth: f32,
    /// World Y of the hit (meters).
    pub height: f32,
    /// 1 when the hit is at or beyond the radius, otherwise 0.
    pub coverage: f32,
}

impl Default for HorizonTexel {
    fn default() -> Self {
        Self {
            albedo: [0.0; 3],
            normal: [0.0, 1.0, 0.0],
            depth: 0.0,
            height: 0.0,
            coverage: 0.0,
        }
    }
}

/// A finished or in-progress cylindrical strip.
#[derive(Clone, Debug, PartialEq)]
pub struct HorizonStrip {
    /// Azimuth columns.
    pub columns: u32,
    /// Elevation rows.
    pub rows: u32,
    /// Bake center (meters).
    pub center: [f32; 3],
    /// Row-major texels, X (column) fastest. Length `columns * rows`.
    pub texels: Vec<HorizonTexel>,
}

impl HorizonStrip {
    /// Texel at `column`, `row`, if it is inside the strip.
    #[must_use]
    pub fn texel(&self, column: u32, row: u32) -> Option<&HorizonTexel> {
        let index = row as usize * self.columns as usize + column as usize;
        if column >= self.columns || row >= self.rows {
            None
        } else {
            self.texels.get(index)
        }
    }
}

/// Sun, sky and fog a frame relights the strip with.
///
/// `sun_dir` is the direction of light travel (from the sun toward the scene),
/// the same vector the forward pass stores.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HorizonLight {
    /// Light travel direction.
    pub sun_dir: [f32; 3],
    /// Linear sun colour.
    pub sun_color: [f32; 3],
    /// Sky hemisphere radiance.
    pub sky: [f32; 3],
    /// Ground hemisphere radiance.
    pub ground: [f32; 3],
    /// Height and aerial fog. Disabled fog leaves the lit colour unchanged.
    pub fog: FogSettings,
    /// Radius the seam is centered on (meters).
    pub radius_m: f32,
    /// Seam band (meters). See [`seam_weight`].
    pub seam_band_m: f32,
}

impl Default for HorizonLight {
    fn default() -> Self {
        Self {
            sun_dir: [-0.4, -0.8, -0.2],
            sun_color: [1.0, 0.96, 0.9],
            sky: [0.45, 0.55, 0.7],
            ground: [0.12, 0.11, 0.09],
            fog: FogSettings::default(),
            radius_m: DEFAULT_RADIUS_M,
            seam_band_m: DEFAULT_SEAM_BAND_M,
        }
    }
}

/// Where a bake is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HorizonBakeState {
    /// No strip yet, and no bake is running.
    Idle,
    /// A strip is being traced. The previous strip, if any, stays shown.
    Baking,
    /// A strip is shown and no bake is running.
    Ready,
}

impl HorizonBakeState {
    /// Protocol name: `idle`, `baking` or `ready`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Baking => "baking",
            Self::Ready => "ready",
        }
    }
}

/// What one [`HorizonBaker::tick`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HorizonTick {
    /// Texels traced during this tick. Never above the sanitized ray budget.
    pub baked_this_step: u32,
    /// Texels still untraced in the in-flight bake. Zero when no bake is running.
    pub remaining: u32,
    /// Bake state after the tick.
    pub state: HorizonBakeState,
    /// Generation of the strip that is shown. Zero before the first bake finishes.
    pub generation: u64,
    /// Whether the tier and the settings allow the panorama.
    pub enabled: bool,
}

/// The strip a draw should sample, plus the light it was last published with.
#[derive(Clone, Debug)]
pub struct HorizonPublished {
    /// The tier allows a draw.
    pub enabled: bool,
    /// Generation of `strip`. Zero when `strip` is `None`.
    pub generation: u64,
    /// Shown strip. `None` until the first bake finishes.
    pub strip: Option<HorizonStrip>,
    /// Light the next draw relights with.
    pub light: HorizonLight,
    /// Lowest stored elevation (radians).
    pub elev_min: f32,
    /// Highest stored elevation (radians).
    pub elev_max: f32,
}

impl Default for HorizonPublished {
    fn default() -> Self {
        Self {
            enabled: false,
            generation: 0,
            strip: None,
            light: HorizonLight::default(),
            elev_min: DEFAULT_ELEV_MIN,
            elev_max: DEFAULT_ELEV_MAX,
        }
    }
}

#[derive(Clone, Debug)]
struct BakeJob {
    center: [f32; 3],
    scene: HorizonScene,
    strip: HorizonStrip,
    cursor: u32,
    generation: u64,
}

/// Budgeted baker. One [`Self::tick`] traces at most the ray budget and does
/// not restart a bake that is already running.
#[derive(Clone, Debug)]
pub struct HorizonBaker {
    settings: HorizonSettings,
    scene: HorizonScene,
    shown: Option<HorizonStrip>,
    job: Option<BakeJob>,
    shown_generation: u64,
    next_generation: u64,
    rebake: bool,
}

impl Default for HorizonBaker {
    fn default() -> Self {
        Self::new(HorizonSettings::default())
    }
}

impl HorizonBaker {
    /// A baker with `settings` and an empty ground plane. Nothing is baked yet.
    #[must_use]
    pub fn new(settings: HorizonSettings) -> Self {
        Self {
            settings: settings.sanitized(),
            scene: HorizonScene::default(),
            shown: None,
            job: None,
            shown_generation: 0,
            next_generation: 0,
            rebake: false,
        }
    }

    /// Settings the next bake will use. A bake already running keeps the copy it started with.
    #[must_use]
    pub fn settings(&self) -> HorizonSettings {
        self.settings
    }

    /// Replaces the settings. A bake already running is left alone.
    pub fn set_settings(&mut self, settings: HorizonSettings) {
        self.settings = settings.sanitized();
    }

    /// Replaces the scene the next bake copies. A bake already running keeps its copy.
    pub fn set_scene(&mut self, scene: HorizonScene) {
        self.scene = scene;
    }

    /// The strip currently shown.
    #[must_use]
    pub fn shown(&self) -> Option<&HorizonStrip> {
        self.shown.as_ref()
    }

    /// Generation of the shown strip. Zero before the first bake finishes.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.shown_generation
    }

    /// Generation the next bake start will publish.
    #[must_use]
    pub fn pending_generation(&self) -> u64 {
        self.next_generation.saturating_add(1)
    }

    /// Asks the baker to start another bake after the current one finishes.
    /// A request during a bake does not move that bake's cursor.
    pub fn request_rebake(&mut self) {
        self.rebake = true;
    }

    /// Whether a rebake is waiting for the in-flight bake to finish.
    #[must_use]
    pub fn rebake_pending(&self) -> bool {
        self.rebake
    }

    /// Bake state.
    #[must_use]
    pub fn state(&self) -> HorizonBakeState {
        if self.job.is_some() {
            HorizonBakeState::Baking
        } else if self.shown.is_some() {
            HorizonBakeState::Ready
        } else {
            HorizonBakeState::Idle
        }
    }

    /// Texels traced so far in the in-flight bake, or the full strip when one is shown and idle.
    #[must_use]
    pub fn baked_texels(&self) -> u32 {
        if let Some(job) = &self.job {
            job.cursor
        } else {
            self.shown
                .as_ref()
                .map_or(0, |strip| u32::try_from(strip.texels.len()).unwrap_or(u32::MAX))
        }
    }

    /// Traces up to the ray budget from `eye`.
    ///
    /// When the panorama is off, the tick traces nothing and leaves any in-flight
    /// bake where it is. A camera that stays inside the expanded cell does not
    /// start a bake. Leaving that cell, or [`Self::request_rebake`], starts one
    /// after the current bake finishes. The shown strip stays until the new bake
    /// completes.
    pub fn tick(&mut self, eye: [f32; 3], tier: QualityTier) -> HorizonTick {
        let enabled = horizon_enabled(tier, &self.settings);
        if !enabled {
            return self.report(0, false);
        }
        if self.job.is_some() {
            let baked = self.trace_budget();
            return self.report(baked, true);
        }
        let need = self.shown.is_none()
            || self.rebake
            || self.shown.as_ref().is_some_and(|strip| {
                outside_expanded(
                    eye,
                    strip.center,
                    self.settings.cell_m,
                    self.settings.hysteresis_m,
                )
            });
        if !need {
            return self.report(0, true);
        }
        self.start(eye);
        let baked = self.trace_budget();
        self.report(baked, true)
    }

    fn start(&mut self, eye: [f32; 3]) {
        let settings = self.settings;
        let count = settings.texel_count() as usize;
        self.next_generation = self.next_generation.saturating_add(1);
        self.rebake = false;
        self.job = Some(BakeJob {
            center: cell_center(eye, settings.cell_m),
            scene: self.scene.clone(),
            strip: HorizonStrip {
                columns: settings.columns,
                rows: settings.rows,
                center: cell_center(eye, settings.cell_m),
                texels: vec![HorizonTexel::default(); count],
            },
            cursor: 0,
            generation: self.next_generation,
        });
    }

    fn trace_budget(&mut self) -> u32 {
        let Some(job) = self.job.as_mut() else {
            return 0;
        };
        let total = u32::try_from(job.strip.texels.len()).unwrap_or(u32::MAX);
        let room = total.saturating_sub(job.cursor);
        let step = room.min(self.settings.rays_per_step);
        let settings = self.settings;
        let center = job.center;
        for _ in 0..step {
            let index = job.cursor;
            let texel = trace_index(&job.scene, &settings, center, index);
            if let Some(slot) = job.strip.texels.get_mut(index as usize) {
                *slot = texel;
            }
            job.cursor = job.cursor.saturating_add(1);
        }
        if job.cursor >= total {
            let job = self.job.take();
            if let Some(job) = job {
                self.shown_generation = job.generation;
                self.shown = Some(job.strip);
            }
        }
        step
    }

    fn report(&self, baked: u32, enabled: bool) -> HorizonTick {
        let remaining = self.job.as_ref().map_or(0, |job| {
            let total = u32::try_from(job.strip.texels.len()).unwrap_or(u32::MAX);
            total.saturating_sub(job.cursor)
        });
        HorizonTick {
            baked_this_step: baked,
            remaining,
            state: self.state(),
            generation: self.shown_generation,
            enabled,
        }
    }
}

/// Runtime resource [`crate::TerrainPlugin`] inserts. The draw reads [`Self::share`].
#[derive(Resource)]
pub struct HorizonRuntime {
    baker: HorizonBaker,
    tier: QualityTier,
    last_eye: [f32; 3],
    light: HorizonLight,
    share: Arc<Mutex<HorizonPublished>>,
}

impl Default for HorizonRuntime {
    fn default() -> Self {
        Self {
            baker: HorizonBaker::default(),
            tier: QualityTier::Medium,
            last_eye: [0.0, 10.0, 0.0],
            light: HorizonLight::default(),
            share: Arc::new(Mutex::new(HorizonPublished::default())),
        }
    }
}

impl HorizonRuntime {
    /// The baker.
    #[must_use]
    pub fn baker(&self) -> &HorizonBaker {
        &self.baker
    }

    /// The baker, for a host that replaces the scene or the settings.
    #[must_use]
    pub fn baker_mut(&mut self) -> &mut HorizonBaker {
        &mut self.baker
    }

    /// Quality tier the Auto switch reads. The default is Medium (on).
    pub fn set_tier(&mut self, tier: QualityTier) {
        self.tier = tier;
    }

    /// The tier last set.
    #[must_use]
    pub fn tier(&self) -> QualityTier {
        self.tier
    }

    /// Light the next publish stores. The sun moving does not rebake the strip.
    pub fn set_light(&mut self, light: HorizonLight) {
        self.light = light;
    }

    /// The light the next publish stores.
    #[must_use]
    pub fn light(&self) -> HorizonLight {
        self.light
    }

    /// Shared with [`crate::gpu::TerrainSharedDraw::attach_horizon`].
    #[must_use]
    pub fn share(&self) -> Arc<Mutex<HorizonPublished>> {
        Arc::clone(&self.share)
    }

    /// Forces a new bake. Returns the generation the next bake start will publish.
    pub fn request_rebake(&mut self) -> u64 {
        self.baker.request_rebake();
        self.baker.pending_generation()
    }

    /// Steps the baker from `eye` and publishes the shown strip.
    pub fn tick(&mut self, eye: [f32; 3]) -> HorizonTick {
        self.last_eye = eye;
        let tick = self.baker.tick(eye, self.tier);
        self.publish(tick.enabled);
        tick
    }

    /// Last eye the runtime was ticked with.
    #[must_use]
    pub fn eye(&self) -> [f32; 3] {
        self.last_eye
    }

    fn publish(&mut self, enabled: bool) {
        let mut slot = self.share.lock().unwrap_or_else(PoisonError::into_inner);
        let generation = self.baker.generation();
        let settings = self.baker.settings();
        slot.enabled = enabled;
        slot.light = self.light;
        slot.light.radius_m = settings.radius_m;
        slot.light.seam_band_m = settings.seam_band_m;
        slot.elev_min = settings.elev_min;
        slot.elev_max = settings.elev_max;
        if slot.generation != generation {
            slot.strip = self.baker.shown().cloned();
            slot.generation = generation;
        }
    }
}

/// `Update` system: steps the horizon bake from [`TerrainView`] when that resource exists.
#[tracing::instrument(skip_all, target = "regia_terrain")]
pub fn pump_horizon(mut runtime: ResMut<HorizonRuntime>, view: Option<Res<TerrainView>>) {
    let eye = view.as_ref().map_or(runtime.eye(), |view| view.position);
    runtime.tick(eye);
}

/// Whether the panorama draws for `tier`.
///
/// Android is read from the compile target. Tests pass an explicit flag to
/// [`horizon_enabled_for`] so the Android rule runs on other hosts.
#[must_use]
pub fn horizon_enabled(tier: QualityTier, settings: &HorizonSettings) -> bool {
    horizon_enabled_for(tier, settings, cfg!(target_os = "android"))
}

/// [`horizon_enabled`] with an explicit Android flag.
#[must_use]
pub fn horizon_enabled_for(tier: QualityTier, settings: &HorizonSettings, android: bool) -> bool {
    match settings.mode {
        HorizonMode::Off => false,
        HorizonMode::On => true,
        HorizonMode::Auto => {
            if android && !settings.measured_cheap {
                return false;
            }
            match tier {
                QualityTier::Medium | QualityTier::High | QualityTier::Ultra => true,
                _ => settings.measured_cheap,
            }
        }
    }
}

/// Cell center on XZ at the camera height. Negative coordinates use `floor`.
#[must_use]
pub fn cell_center(position: [f32; 3], cell_m: f32) -> [f32; 3] {
    let cell = finite_positive(cell_m, DEFAULT_CELL_M);
    let ix = (position[0] / cell).floor();
    let iz = (position[2] / cell).floor();
    [(ix + 0.5) * cell, position[1], (iz + 0.5) * cell]
}

/// Whether `eye` has left the expanded cell of `bake_center`.
#[must_use]
pub fn outside_expanded(eye: [f32; 3], bake_center: [f32; 3], cell_m: f32, hysteresis_m: f32) -> bool {
    let cell = finite_positive(cell_m, DEFAULT_CELL_M);
    let hyst = if hysteresis_m.is_finite() && hysteresis_m >= 0.0 {
        hysteresis_m
    } else {
        0.0
    };
    let ix = (bake_center[0] / cell).floor();
    let iz = (bake_center[2] / cell).floor();
    let min_x = ix * cell - hyst;
    let max_x = (ix + 1.0) * cell + hyst;
    let min_z = iz * cell - hyst;
    let max_z = (iz + 1.0) * cell + hyst;
    eye[0] < min_x || eye[0] > max_x || eye[2] < min_z || eye[2] > max_z
}

/// Direction of the texel at `column`, `row`. Yaw 0 faces +Z.
///
/// `dir = (sin(yaw) cos(elev), sin(elev), cos(yaw) cos(elev))` with
/// `yaw = (column + 0.5) / columns * τ` and
/// `elev = elev_min + (row + 0.5) / rows * (elev_max - elev_min)`.
#[must_use]
pub fn ray_direction(
    column: u32,
    row: u32,
    columns: u32,
    rows: u32,
    elev_min: f32,
    elev_max: f32,
) -> [f32; 3] {
    let columns = columns.max(1) as f32;
    let rows = rows.max(1) as f32;
    let yaw = (column as f32 + 0.5) / columns * std::f32::consts::TAU;
    let elev = elev_min + (row as f32 + 0.5) / rows * (elev_max - elev_min);
    let ce = elev.cos();
    [yaw.sin() * ce, elev.sin(), yaw.cos() * ce]
}

/// Weight of the far strip at `depth`.
///
/// Smoothstep across `[radius - band/2, radius + band/2]`. At `depth == radius`
/// the weight is 0.5. A non-finite depth is fully far (weight 1). A band at or
/// below `1e-3` is treated as `1e-3`.
#[must_use]
pub fn seam_weight(depth: f32, radius: f32, band: f32) -> f32 {
    if !depth.is_finite() {
        return 1.0;
    }
    let band = if band <= 1.0e-3 { 1.0e-3 } else { band };
    let half = band * 0.5;
    let t = ((depth - (radius - half)) / band).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The smaller of the seam weights of a live depth and a baked depth.
/// A non-finite live depth is treated as `radius + band` (the sky).
#[must_use]
pub fn seam_weight_pair(live_depth: f32, bake_depth: f32, radius: f32, band: f32) -> f32 {
    let band = if band <= 1.0e-3 { 1.0e-3 } else { band };
    let live = if live_depth.is_finite() {
        live_depth
    } else {
        radius + band
    };
    seam_weight(live, radius, band).min(seam_weight(bake_depth, radius, band))
}

/// `near * (1 - w) + far * w` with [`seam_weight`] at `depth`.
#[must_use]
pub fn composite_luma(near: f32, far: f32, depth: f32, radius: f32, band: f32) -> f32 {
    let w = seam_weight(depth, radius, band);
    near * (1.0 - w) + far * w
}

/// Rec. 709 luma of a linear RGB triple.
#[must_use]
pub fn luma(rgb: [f32; 3]) -> f32 {
    0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]
}

/// Relights one texel.
///
/// Lambert uses the direction toward the sun, which is the negation of
/// `light.sun_dir`. The ambient term mixes `ground` and `sky` by
/// `normal.y * 0.5 + 0.5`. Fog is [`apply_fog`] along `texel.depth` at
/// `texel.height`. Alpha is the seam weight times coverage. Coverage at or
/// below zero returns transparent black.
#[must_use]
pub fn shade_texel(texel: &HorizonTexel, light: &HorizonLight) -> [f32; 4] {
    if texel.coverage <= 0.0 {
        return [0.0; 4];
    }
    let toward = normalize([-light.sun_dir[0], -light.sun_dir[1], -light.sun_dir[2]]);
    let normal = normalize(texel.normal);
    let ndotl = (normal[0] * toward[0] + normal[1] * toward[1] + normal[2] * toward[2]).max(0.0);
    let hemi = normal[1].clamp(-1.0, 1.0) * 0.5 + 0.5;
    let ambient = [
        light.ground[0] + (light.sky[0] - light.ground[0]) * hemi,
        light.ground[1] + (light.sky[1] - light.ground[1]) * hemi,
        light.ground[2] + (light.sky[2] - light.ground[2]) * hemi,
    ];
    let lit = [
        texel.albedo[0] * (light.sun_color[0] * ndotl + ambient[0]),
        texel.albedo[1] * (light.sun_color[1] * ndotl + ambient[1]),
        texel.albedo[2] * (light.sun_color[2] * ndotl + ambient[2]),
    ];
    let fogged = apply_fog(lit, texel.depth, texel.height, &light.fog);
    let alpha = seam_weight(texel.depth, light.radius_m, light.seam_band_m) * texel.coverage.clamp(0.0, 1.0);
    [fogged[0], fogged[1], fogged[2], alpha]
}

/// Workgroups of [`BAKE_WORKGROUP`] threads that cover `ray_count` rays.
#[must_use]
pub fn dispatch_groups(ray_count: u32) -> u32 {
    ray_count.div_ceil(BAKE_WORKGROUP)
}

/// Traces the strip texel `index` (column fastest).
#[must_use]
pub fn trace_index(
    scene: &HorizonScene,
    settings: &HorizonSettings,
    center: [f32; 3],
    index: u32,
) -> HorizonTexel {
    let settings = settings.sanitized();
    let column = index % settings.columns;
    let row = index / settings.columns;
    let direction = ray_direction(
        column,
        row,
        settings.columns,
        settings.rows,
        settings.elev_min,
        settings.elev_max,
    );
    trace_ray(scene, settings.radius_m, center, direction)
}

/// Traces one ray. The closest hit with `t > 1e-3` wins. Coverage is 1 only
/// when that distance is at least `radius`.
#[must_use]
pub fn trace_ray(scene: &HorizonScene, radius: f32, center: [f32; 3], direction: [f32; 3]) -> HorizonTexel {
    let direction = normalize(direction);
    let mut best_t = f32::MAX;
    let mut best: Option<Hit> = None;
    if let Some(hit) = hit_ground(&scene.ground, center, direction)
        && hit.t < best_t
    {
        best_t = hit.t;
        best = Some(hit);
    }
    for proxy in &scene.proxies {
        if let Some(hit) = hit_sphere(center, direction, proxy.center, proxy.radius, proxy.albedo)
            && hit.t < best_t
        {
            best_t = hit.t;
            best = Some(hit);
        }
    }
    for card in &scene.impostors {
        if let Some(hit) = hit_card(center, direction, card)
            && hit.t < best_t
        {
            best_t = hit.t;
            best = Some(hit);
        }
    }
    match best {
        Some(hit) => HorizonTexel {
            albedo: hit.albedo,
            normal: hit.normal,
            depth: hit.t,
            height: hit.height,
            coverage: if hit.t >= radius { 1.0 } else { 0.0 },
        },
        None => HorizonTexel {
            depth: radius,
            ..HorizonTexel::default()
        },
    }
}

/// RGBA8 (sRGB) image of a relit strip, one pixel per texel, row 0 at the top.
#[must_use]
pub fn capture_strip_rgba(strip: &HorizonStrip, light: &HorizonLight) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(strip.texels.len() * 4);
    for row in (0..strip.rows).rev() {
        for column in 0..strip.columns {
            let texel = strip.texel(column, row).copied().unwrap_or_default();
            let shaded = shade_texel(&texel, light);
            pixels.push(crate::linear_to_srgb8(shaded[0]));
            pixels.push(crate::linear_to_srgb8(shaded[1]));
            pixels.push(crate::linear_to_srgb8(shaded[2]));
            pixels.push((shaded[3].clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    pixels
}

/// RGBA8 (sRGB) image of a flat sky colour, the panorama switched off.
#[must_use]
pub fn capture_sky_rgba(columns: u32, rows: u32, sky: [f32; 3]) -> Vec<u8> {
    let pixel = [
        crate::linear_to_srgb8(sky[0]),
        crate::linear_to_srgb8(sky[1]),
        crate::linear_to_srgb8(sky[2]),
        255,
    ];
    let count = columns as usize * rows as usize;
    pixel.repeat(count)
}

struct Hit {
    t: f32,
    albedo: [f32; 3],
    normal: [f32; 3],
    height: f32,
}

fn hit_ground(ground: &HorizonGround, origin: [f32; 3], direction: [f32; 3]) -> Option<Hit> {
    match ground {
        HorizonGround::Plane { height, albedo } => hit_plane(origin, direction, *height, *albedo),
        HorizonGround::Grid {
            origin: grid_origin,
            spacing,
            width,
            depth,
            samples,
            albedo,
        } => {
            if *width < 2
                || *depth < 2
                || !spacing.is_finite()
                || *spacing <= 0.0
                || samples.len() != (*width as usize) * (*depth as usize)
            {
                return None;
            }
            // Step one sample at a time and keep the first crossing from above the
            // surface to on or below it. A fixed step keeps the trace bounded.
            let steps = (*width + *depth).clamp(2, 64);
            let mut t = 1.0e-3;
            let mut previous: Option<f32> = None;
            for _ in 0..steps {
                let point = add_scaled(origin, direction, t);
                let u = (point[0] - grid_origin[0]) / spacing;
                let v = (point[2] - grid_origin[1]) / spacing;
                let inside = u >= 0.0 && v >= 0.0 && u <= (*width - 1) as f32 && v <= (*depth - 1) as f32;
                if inside {
                    let height = sample_grid(samples, *width, *depth, u, v);
                    let gap = point[1] - height;
                    if let Some(before) = previous
                        && before > 0.0
                        && gap <= 0.0
                    {
                        return Some(Hit {
                            t,
                            albedo: *albedo,
                            normal: grid_normal(samples, *width, *depth, *spacing, u, v),
                            height,
                        });
                    }
                    previous = Some(gap);
                } else {
                    previous = None;
                }
                t += spacing;
            }
            None
        }
    }
}

fn hit_plane(origin: [f32; 3], direction: [f32; 3], height: f32, albedo: [f32; 3]) -> Option<Hit> {
    if direction[1].abs() <= 1.0e-6 {
        return None;
    }
    let t = (height - origin[1]) / direction[1];
    if t <= 1.0e-3 {
        return None;
    }
    Some(Hit {
        t,
        albedo,
        normal: [0.0, 1.0, 0.0],
        height,
    })
}

fn sample_grid(samples: &[f32], width: u32, depth: u32, u: f32, v: f32) -> f32 {
    let x0 = (u.floor() as u32).min(width - 2);
    let z0 = (v.floor() as u32).min(depth - 2);
    let tx = (u - x0 as f32).clamp(0.0, 1.0);
    let tz = (v - z0 as f32).clamp(0.0, 1.0);
    let h00 = grid_at(samples, width, x0, z0);
    let h10 = grid_at(samples, width, x0 + 1, z0);
    let h01 = grid_at(samples, width, x0, z0 + 1);
    let h11 = grid_at(samples, width, x0 + 1, z0 + 1);
    let hx0 = h00 + (h10 - h00) * tx;
    let hx1 = h01 + (h11 - h01) * tx;
    hx0 + (hx1 - hx0) * tz
}

fn grid_at(samples: &[f32], width: u32, x: u32, z: u32) -> f32 {
    samples
        .get((z as usize) * (width as usize) + x as usize)
        .copied()
        .unwrap_or(0.0)
}

fn grid_normal(samples: &[f32], width: u32, depth: u32, spacing: f32, u: f32, v: f32) -> [f32; 3] {
    let step = 1.0;
    let hl = sample_grid(samples, width, depth, (u - step).max(0.0), v);
    let hr = sample_grid(samples, width, depth, (u + step).min((width - 1) as f32), v);
    let hd = sample_grid(samples, width, depth, u, (v - step).max(0.0));
    let hu = sample_grid(samples, width, depth, u, (v + step).min((depth - 1) as f32));
    let dx = hr - hl;
    let dz = hu - hd;
    normalize([-dx, 2.0 * spacing, -dz])
}

fn hit_sphere(
    origin: [f32; 3],
    direction: [f32; 3],
    center: [f32; 3],
    radius: f32,
    albedo: [f32; 3],
) -> Option<Hit> {
    if !(radius.is_finite() && radius > 0.0) {
        return None;
    }
    let oc = sub(origin, center);
    let b = dot(oc, direction);
    let c = dot(oc, oc) - radius * radius;
    let disc = b * b - c;
    if disc < 0.0 {
        return None;
    }
    let root = disc.sqrt();
    let t0 = -b - root;
    let t1 = -b + root;
    let t = if t0 > 1.0e-3 {
        t0
    } else if t1 > 1.0e-3 {
        t1
    } else {
        return None;
    };
    let point = add_scaled(origin, direction, t);
    Some(Hit {
        t,
        albedo,
        normal: normalize(sub(point, center)),
        height: point[1],
    })
}

fn hit_card(origin: [f32; 3], direction: [f32; 3], card: &HorizonImpostor) -> Option<Hit> {
    if card.half_w <= 0.0 || card.half_h <= 0.0 {
        return None;
    }
    let flat = [card.position[0] - origin[0], 0.0, card.position[2] - origin[2]];
    let normal = normalize([-flat[0], 0.0, -flat[2]]);
    if normal == [0.0, 1.0, 0.0] && flat[0].abs() <= 1.0e-6 && flat[2].abs() <= 1.0e-6 {
        return None;
    }
    let denom = dot(direction, normal);
    if denom.abs() <= 1.0e-6 {
        return None;
    }
    let t = dot(sub(card.position, origin), normal) / denom;
    if t <= 1.0e-3 {
        return None;
    }
    let point = add_scaled(origin, direction, t);
    let tangent = [-normal[2], 0.0, normal[0]];
    let local_x = dot(sub(point, card.position), tangent);
    let local_y = point[1] - card.position[1];
    if local_x.abs() > card.half_w || local_y.abs() > card.half_h {
        return None;
    }
    Some(Hit {
        t,
        albedo: card.albedo,
        normal,
        height: point[1],
    })
}

fn finite_positive(value: f32, fallback: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn add_scaled(origin: [f32; 3], direction: [f32; 3], t: f32) -> [f32; 3] {
    [
        origin[0] + direction[0] * t,
        origin[1] + direction[1] * t,
        origin[2] + direction[2] * t,
    ]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = dot(v, v).sqrt();
    if len <= 1.0e-8 {
        [0.0, 1.0, 0.0]
    } else {
        [v[0] / len, v[1] / len, v[2] / len]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn light_for_sun(travel: [f32; 3]) -> HorizonLight {
        HorizonLight {
            sun_dir: travel,
            sun_color: [1.0, 1.0, 1.0],
            sky: [0.0; 3],
            ground: [0.0; 3],
            fog: FogSettings {
                enabled: false,
                ..FogSettings::default()
            },
            radius_m: 1.0,
            seam_band_m: 1.0,
        }
    }

    fn lit_texel() -> HorizonTexel {
        HorizonTexel {
            albedo: [1.0, 1.0, 1.0],
            normal: [1.0, 0.0, 0.0],
            depth: 10.0,
            height: 0.0,
            coverage: 1.0,
        }
    }

    #[test]
    fn seam_fade_has_no_luminance_step_above_the_bound() {
        let near = 0.2_f32;
        let far = 0.8_f32;
        let radius = 2000.0;
        let band = 64.0;
        let hard = (far - near).abs();
        assert!(hard > 0.02, "the unfaded step is the thing the bound rejects");
        let mut prev = composite_luma(near, far, radius - band, radius, band);
        let mut max_step = 0.0_f32;
        let mut previous_luma = prev;
        for delta in -32..=32 {
            let depth = radius + delta as f32;
            let sample = composite_luma(near, far, depth, radius, band);
            max_step = max_step.max((sample - prev).abs());
            assert!(
                sample + 1.0e-5 >= previous_luma,
                "seam luma must not fall across the band"
            );
            previous_luma = sample;
            prev = sample;
        }
        assert!(max_step <= 0.02, "luminance step {max_step} exceeds 0.02");
        let at_radius = composite_luma(near, far, radius, radius, band);
        assert!((at_radius - 0.5).abs() < 1.0e-4, "{at_radius}");
        let before = composite_luma(near, far, radius - band * 0.5, radius, band);
        let after = composite_luma(near, far, radius + band * 0.5, radius, band);
        assert!((before - near).abs() < 1.0e-4, "{before}");
        assert!((after - far).abs() < 1.0e-4, "{after}");
    }

    #[test]
    fn relight_follows_the_sun_angle() {
        let texel = lit_texel();
        let mut previous = f32::MAX;
        for degrees in [0.0_f32, 30.0, 60.0, 90.0] {
            let theta = degrees.to_radians();
            let travel = [-theta.cos(), -theta.sin(), 0.0];
            let shaded = shade_texel(&texel, &light_for_sun(travel));
            let sample = luma([shaded[0], shaded[1], shaded[2]]);
            assert!(
                (sample - theta.cos()).abs() < 1.0e-3,
                "{degrees}° luma {sample} expected {}",
                theta.cos()
            );
            assert!(sample < previous + 1.0e-5);
            previous = sample;
        }
        let dark = shade_texel(&texel, &light_for_sun([1.0, 0.0, 0.0]));
        assert!(luma([dark[0], dark[1], dark[2]]) < 1.0e-4);
        let mut foggy = light_for_sun([-1.0, 0.0, 0.0]);
        foggy.fog.enabled = true;
        foggy.fog.density = 0.02;
        foggy.fog.color = [0.2, 0.4, 0.8];
        let near = shade_texel(&HorizonTexel { depth: 10.0, ..texel }, &foggy);
        let far = shade_texel(
            &HorizonTexel {
                depth: 4000.0,
                ..texel
            },
            &foggy,
        );
        let fog_luma = luma(foggy.fog.color);
        assert!(
            (luma([far[0], far[1], far[2]]) - fog_luma).abs()
                < (luma([near[0], near[1], near[2]]) - fog_luma).abs()
        );
    }

    #[test]
    fn bake_budget_and_hysteresis_hold() {
        let mut baker = HorizonBaker::new(HorizonSettings {
            columns: 10,
            rows: 10,
            rays_per_step: 7,
            cell_m: 256.0,
            hysteresis_m: 32.0,
            radius_m: 50.0,
            ..HorizonSettings::default()
        });
        let eye = [10.0, 8.0, 10.0];
        let mut finished = 0u32;
        for step in 0..15 {
            let tick = baker.tick(eye, QualityTier::High);
            assert!(
                tick.baked_this_step <= 7,
                "step {step} baked {}",
                tick.baked_this_step
            );
            assert!(tick.enabled);
            finished += tick.baked_this_step;
            if step < 14 {
                assert_eq!(tick.state, HorizonBakeState::Baking);
                assert_eq!(tick.generation, 0);
            }
        }
        assert_eq!(finished, 100);
        let done = baker.tick(eye, QualityTier::High);
        assert_eq!(done.baked_this_step, 0);
        assert_eq!(done.state, HorizonBakeState::Ready);
        assert_eq!(done.generation, 1);
        let jitter = baker.tick([200.0, 8.0, 200.0], QualityTier::High);
        assert_eq!(jitter.baked_this_step, 0);
        assert_eq!(jitter.generation, 1);
        let mut mid = HorizonBaker::new(HorizonSettings {
            columns: 8,
            rows: 1,
            rays_per_step: 3,
            ..HorizonSettings::default()
        });
        let first = mid.tick(eye, QualityTier::Medium);
        assert_eq!(first.baked_this_step, 3);
        mid.request_rebake();
        let second = mid.tick(eye, QualityTier::Medium);
        assert_eq!(second.baked_this_step, 3, "a rebake must not rewind the cursor");
        assert_eq!(mid.baked_texels(), 6);
        let third = mid.tick(eye, QualityTier::Medium);
        assert_eq!(third.baked_this_step, 2);
        assert_eq!(third.generation, 1);
        let fourth = mid.tick(eye, QualityTier::Medium);
        assert_eq!(fourth.state, HorizonBakeState::Baking);
        assert_eq!(
            fourth.generation, 1,
            "the shown strip stays until the new bake finishes"
        );
        let mut crossed = HorizonBaker::new(HorizonSettings {
            columns: 4,
            rows: 2,
            rays_per_step: 3,
            cell_m: 256.0,
            hysteresis_m: 32.0,
            ..HorizonSettings::default()
        });
        while crossed.state() != HorizonBakeState::Ready {
            crossed.tick(eye, QualityTier::Ultra);
        }
        assert_eq!(crossed.generation(), 1);
        let leaving = crossed.tick([300.0, 8.0, 10.0], QualityTier::Ultra);
        assert_eq!(leaving.state, HorizonBakeState::Baking);
        assert_eq!(leaving.generation, 1);
        assert!(dispatch_groups(0) == 0);
        assert_eq!(dispatch_groups(1), 1);
        assert_eq!(dispatch_groups(64), 1);
        assert_eq!(dispatch_groups(65), 2);
        assert!(dispatch_groups(100) * BAKE_WORKGROUP >= 100);
    }

    #[test]
    fn quality_tiers_follow_the_switch() {
        let auto = HorizonSettings::default();
        for tier in [QualityTier::Medium, QualityTier::High, QualityTier::Ultra] {
            assert!(horizon_enabled_for(tier, &auto, false), "{}", tier.name());
        }
        for tier in [
            QualityTier::Low,
            QualityTier::VeryLow,
            QualityTier::MobileLow,
            QualityTier::MobileHigh,
            QualityTier::Deck,
        ] {
            assert!(!horizon_enabled_for(tier, &auto, false), "{}", tier.name());
        }
        let cheap = HorizonSettings {
            measured_cheap: true,
            ..HorizonSettings::default()
        };
        assert!(horizon_enabled_for(QualityTier::Low, &cheap, false));
        assert!(horizon_enabled_for(QualityTier::Deck, &cheap, true));
        assert!(!horizon_enabled_for(QualityTier::Medium, &auto, true));
        assert!(horizon_enabled_for(QualityTier::Medium, &cheap, true));
        let on = HorizonSettings {
            mode: HorizonMode::On,
            ..HorizonSettings::default()
        };
        assert!(horizon_enabled_for(QualityTier::Low, &on, true));
        let off = HorizonSettings {
            mode: HorizonMode::Off,
            ..HorizonSettings::default()
        };
        assert!(!horizon_enabled_for(QualityTier::Ultra, &off, false));
    }

    #[test]
    fn rays_hit_ground_proxies_and_cards() {
        let scene = HorizonScene {
            ground: HorizonGround::Plane {
                height: 0.0,
                albedo: [0.2, 0.3, 0.1],
            },
            proxies: vec![HorizonProxy {
                center: [0.0, 50.0, 200.0],
                radius: 10.0,
                albedo: [0.8, 0.1, 0.1],
            }],
            impostors: vec![HorizonImpostor {
                position: [0.0, 50.0, 300.0],
                half_w: 5.0,
                half_h: 5.0,
                albedo: [0.1, 0.7, 0.2],
            }],
        };
        let center = [0.0, 50.0, 0.0];
        let ground = trace_ray(&scene, 40.0, center, [0.0, -1.0, 0.0]);
        assert_eq!(ground.coverage, 1.0);
        assert!((ground.depth - 50.0).abs() < 1.0e-3);
        assert_eq!(ground.albedo, [0.2, 0.3, 0.1]);
        let hidden = trace_ray(&scene, 80.0, center, [0.0, -1.0, 0.0]);
        assert_eq!(hidden.coverage, 0.0);
        let sphere = trace_ray(&scene, 100.0, center, [0.0, 0.0, 1.0]);
        assert_eq!(sphere.coverage, 1.0);
        assert_eq!(sphere.albedo, [0.8, 0.1, 0.1]);
        assert!((sphere.depth - 190.0).abs() < 1.0e-2);
        let far_scene = HorizonScene {
            proxies: Vec::new(),
            ..scene.clone()
        };
        let card = trace_ray(&far_scene, 100.0, center, [0.0, 0.0, 1.0]);
        assert_eq!(card.albedo, [0.1, 0.7, 0.2]);
        assert!((card.depth - 300.0).abs() < 1.0e-2);
        let cell = cell_center([-300.0, 5.0, -10.0], 256.0);
        assert!((cell[0] - (-384.0)).abs() < 1.0e-3);
        assert!((cell[2] - (-128.0)).abs() < 1.0e-3);
        assert!((cell[1] - 5.0).abs() < 1.0e-4);
    }

    #[test]
    fn disabled_tick_does_not_spend_rays() {
        let mut baker = HorizonBaker::new(HorizonSettings {
            mode: HorizonMode::Off,
            columns: 4,
            rows: 4,
            rays_per_step: 8,
            ..HorizonSettings::default()
        });
        let tick = baker.tick([0.0, 1.0, 0.0], QualityTier::Ultra);
        assert!(!tick.enabled);
        assert_eq!(tick.baked_this_step, 0);
        assert_eq!(tick.state, HorizonBakeState::Idle);
    }
}
