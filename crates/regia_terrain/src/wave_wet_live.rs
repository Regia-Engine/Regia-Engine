// SPDX-License-Identifier: MPL-2.0
//! The wave film driven by the running game, with drying rates per ground material (ADR-16959).
//!
//! [`crate::wave_wet`] holds the film's rules. This module runs them without a call: each frame a
//! system steps a window of cells around the camera from the shore strip's water and the open
//! water bodies, dries every cell at the rate of its ground material, and hands the result to the
//! terrain draw through a [`WetFilmHandle`].
//!
//! - **Water.** The shore strip's solver runs on the GPU, and reading it back would stall or lag.
//!   A coarse [`SwashSim`] with the same configuration runs beside it on the CPU ([`SwashTwin`]).
//!   Outside the strip the film reads [`WaterBody::surface_on`].
//! - **Window.** [`WINDOW_CELLS`] cells of [`WINDOW_CELL_M`] on whole-cell world positions, so a
//!   cell keeps its place and its value while the window scrolls. The film fades out toward the
//!   window's rim on the camera's own position, so a cell enters and leaves where it weighs 0.
//! - **Cost.** The window is stepped in [`WINDOW_BANDS`] bands of rows, one band per
//!   [`FILM_TICK_S`]; each band keeps the time it still owes, so no drying time is lost.
//! - **Gameplay.** [`WaveWetLive::sample`] answers from the same bytes the shader samples. It
//!   follows the local camera, so a lockstep or networked rule must keep reading
//!   [`crate::wave_wet::gameplay_wetness`].

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use regia_app::prelude::*;
use regia_ecs::ecs::system::SystemParam;

use crate::sand_slump::{SandMaterial, SandParamError, SandWetnessMask, sample_terrain_material_ids};
use crate::water_body::swash::ResolvedBed;
use crate::water_body::{
    SWASH_WETNESS_THRESHOLD, SwashBed, SwashBedSource, SwashConfig, SwashError, SwashSettings, SwashSim,
    WaterBody, WaterClock, WaterSettings, WaterShore,
};
use crate::wave_wet::{DRY_BASE, DRY_SLOPE_MAX, drying_rate_with, shore_cover};
use crate::{DirtyRect, Terrain, TerrainDeformation, TerrainLayers, TerrainMap, TerrainPaint};

/// Cells along one side of the film window.
pub const WINDOW_CELLS: u32 = 256;
/// Size of one film cell, metres.
pub const WINDOW_CELL_M: f32 = 0.25;
/// Width of the rim over which the film fades to nothing, metres.
pub const WINDOW_FADE_M: f32 = 4.0;
/// Bands of rows the window is stepped in.
pub const WINDOW_BANDS: usize = 4;
/// Seconds of game time per band step.
pub const FILM_TICK_S: f32 = 1.0 / 60.0;
/// Soften length of the live film's waterline fade, metres. A sheet of 1 cm already fills the pores
/// of sand, so cover passes 0.5 at 0.9 cm. [`crate::wave_wet::SHORE_SOFTEN_M`] suits the film a call
/// steps over calm water: it needs 23 cm for the same cover, which no wave's run-up reaches.
pub const LIVE_SOFTEN_M: f32 = 0.01;

/// The window's origin moves in steps of this many cells, so most frames do not scroll.
const SCROLL_CELLS: i32 = 8;
/// Distance the origin may trail the camera before it moves, cells. More than half a scroll step,
/// so a camera resting on a boundary does not scroll back and forth.
const SCROLL_SLACK_CELLS: f32 = 6.0;
/// Metres between the window's edge and the point where the film is already 0: the scroll slack
/// (1.5 m), the bilinear footprint and a margin.
const RIM_MARGIN_M: f32 = 2.5;
/// Largest cell of the CPU shore solver on a strip that fits [`TWIN_MAX_CELLS`], metres. The run-up is a sheet of a
/// few centimetres that a solver of 1 m cells loses: its waterline stops more than a metre short of the drawn one.
const TWIN_CELL_M: f32 = 0.5;
/// Largest number of cells of the CPU shore solver.
const TWIN_MAX_CELLS: f32 = 16_384.0;
/// Game time the CPU shore solver gathers before it steps.
const TWIN_TICK_S: f32 = 1.0 / 30.0;
/// Spacing of the open-water samples, in film cells.
const OPEN_WATER_CELLS: usize = 16;
/// Camera distance from the world origin past which the window stays where it is, metres.
const MAX_FOCUS_M: f32 = 1.0e6;
/// Film below half of one 8-bit step: the cell is dry.
const DRY_EPS: f32 = 0.5 / 255.0;

const N: usize = WINDOW_CELLS as usize;
const BAND_ROWS: usize = N / WINDOW_BANDS;
const _: () = assert!(N.is_multiple_of(WINDOW_BANDS) && BAND_ROWS.is_multiple_of(OPEN_WATER_CELLS));

/// Ground classes with their own drying rates, resolved from the terrain layer's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WetMaterial {
    /// Sand, gravel and other ground water drains through.
    Sand,
    /// Rock: water stays on the face as a film and runs off slopes.
    Rock,
    /// Soil, mud and turf: water is held and leaves slowly.
    Soil,
    /// Every other layer.
    Other,
}

impl WetMaterial {
    /// All classes, in table order.
    pub const ALL: [Self; 4] = [Self::Sand, Self::Rock, Self::Soil, Self::Other];

    /// The class's name in the agent protocol.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sand => "sand",
            Self::Rock => "rock",
            Self::Soil => "soil",
            Self::Other => "other",
        }
    }

    /// The class with [`Self::name`] `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == name)
    }

    /// The class of a terrain layer name.
    #[must_use]
    pub fn from_layer_name(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        let any = |words: &[&str]| words.iter().any(|w| lower.contains(w));
        // Rock first: a "sandstone cliff" is a rock face.
        if any(&["rock", "stone", "cliff", "basalt", "granite", "boulder"]) {
            return Self::Rock;
        }
        match SandMaterial::from_layer_name(name) {
            Some(SandMaterial::Sand | SandMaterial::Gravel) => Self::Sand,
            Some(SandMaterial::Soil) => Self::Soil,
            _ if any(&["grass", "moss", "forest", "clay"]) => Self::Soil,
            _ => Self::Other,
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

/// How fast one ground class dries.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WetRates {
    /// Share of the film that evaporates per second on flat ground.
    pub evaporation_per_s: f32,
    /// Share of the film that soaks into the ground per second on flat ground.
    pub drainage_per_s: f32,
    /// How many times faster a vertical face dries than flat ground.
    pub runoff: f32,
}

impl Default for WetRates {
    /// The film's rule without materials ([`crate::wave_wet::drying_rate`]).
    fn default() -> Self {
        Self {
            evaporation_per_s: DRY_BASE,
            drainage_per_s: 0.0,
            runoff: DRY_SLOPE_MAX,
        }
    }
}

impl WetRates {
    /// Largest rate per second a table accepts.
    pub const MAX_PER_S: f32 = 10.0;
    /// Largest `runoff` a table accepts.
    pub const MAX_RUNOFF: f32 = 64.0;

    /// Whether every value is finite and in range.
    #[must_use]
    pub fn valid(&self) -> bool {
        (0.0..=Self::MAX_PER_S).contains(&self.evaporation_per_s)
            && (0.0..=Self::MAX_PER_S).contains(&self.drainage_per_s)
            && (0.0..=Self::MAX_RUNOFF).contains(&self.runoff)
    }

    /// Share of the film lost per second on ground whose normal has this vertical part.
    #[must_use]
    pub fn per_second(&self, normal_y: f32) -> f32 {
        drying_rate_with(
            self.evaporation_per_s + self.drainage_per_s,
            self.runoff,
            normal_y,
        )
    }
}

/// Drying rates per ground class. The default gives every class the film's shared rate.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub struct WetMaterialTable {
    rates: [WetRates; 4],
}

impl WetMaterialTable {
    /// Sand drains, rock dries fast and sheds water on slopes, soil holds it.
    #[must_use]
    pub const fn with_material_presets() -> Self {
        const fn rates(evaporation_per_s: f32, drainage_per_s: f32, runoff: f32) -> WetRates {
            WetRates {
                evaporation_per_s,
                drainage_per_s,
                runoff,
            }
        }
        Self {
            rates: [
                rates(0.01, 0.04, 2.0),
                rates(0.03, 0.0, 6.0),
                rates(0.006, 0.002, 1.5),
                rates(DRY_BASE, 0.0, DRY_SLOPE_MAX),
            ],
        }
    }

    /// The rates of `material`.
    #[must_use]
    pub const fn get(&self, material: WetMaterial) -> WetRates {
        self.rates[material.index()]
    }

    /// Sets the rates of `material`. Returns `false` and changes nothing when they are out of
    /// range ([`WetRates::valid`]).
    pub fn set(&mut self, material: WetMaterial, rates: WetRates) -> bool {
        let ok = rates.valid();
        if ok {
            self.rates[material.index()] = rates;
        }
        ok
    }
}

/// Who steps the wave film.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WaveWetMode {
    /// The game, whenever a shore strip runs or the film is still wet.
    #[default]
    Auto,
    /// Agent calls (`terrain.wave_wet_step`).
    Manual,
    /// Nobody: the terrain draws no film.
    Off,
}

/// What the film driver is doing now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WaveWetState {
    /// The game steps the film each frame.
    Live,
    /// The film waits for agent calls.
    #[default]
    Manual,
    /// The film is off.
    Off,
}

impl WaveWetMode {
    /// Every mode.
    pub const ALL: [Self; 3] = [Self::Auto, Self::Manual, Self::Off];

    /// The mode's name in the agent protocol.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Off => "off",
        }
    }

    /// The mode with [`Self::name`] `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == name)
    }
}

impl WaveWetState {
    /// The state's name in the agent protocol.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Manual => "manual",
            Self::Off => "off",
        }
    }
}

/// Weight of the film at `(x, z)` for a window that follows `focus`: 1 around the camera, 0 at the
/// rim. `terrain.wgsl` computes the same expression.
#[must_use]
fn rim_fade(focus: [f32; 2], x: f32, z: f32) -> f32 {
    let distance = (x - focus[0]).abs().max((z - focus[1]).abs());
    ((film_reach_m() - distance) / WINDOW_FADE_M).clamp(0.0, 1.0)
}

/// Distance from the camera at which the film reaches 0, metres.
#[must_use]
pub const fn film_reach_m() -> f32 {
    0.5 * WINDOW_CELLS as f32 * WINDOW_CELL_M - RIM_MARGIN_M
}

fn quantize(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// The film as the terrain draw sees it: 8-bit texels and where they lie.
#[derive(Debug, Default)]
struct FilmShared {
    on: bool,
    origin: [f32; 2],
    focus: [f32; 2],
    bytes: Vec<u8>,
    /// Counts every published change.
    generation: u64,
    /// The generation that last wrote each band.
    band_generation: [u64; WINDOW_BANDS],
}

/// Where the film lies this frame ([`WetFilmHandle::snapshot`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FilmFrame {
    pub origin: [f32; 2],
    pub focus: [f32; 2],
    pub generation: u64,
}

/// Shared handle that carries the live film from the driver to a [`crate::TerrainSharedDraw`].
///
/// Cloning shares the same film. A game does not need to touch it: the driver links it to the
/// renderer's terrain draw. A host that keeps its terrain draw elsewhere passes a clone to
/// [`crate::TerrainSharedDraw::set_wet_film_handle`].
#[derive(Resource, Clone, Debug, Default)]
pub struct WetFilmHandle(Arc<Mutex<FilmShared>>);

impl WetFilmHandle {
    fn lock(&self) -> MutexGuard<'_, FilmShared> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `other` shares this film.
    #[must_use]
    pub fn same_film(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Whether the terrain should draw the film.
    #[must_use]
    pub fn is_on(&self) -> bool {
        self.lock().on
    }

    /// Stops the terrain from drawing the film.
    fn clear(&self) {
        let mut shared = self.lock();
        if shared.on {
            shared.on = false;
            shared.generation += 1;
        }
    }

    /// This frame's film, or `None` while it is off.
    pub(crate) fn frame(&self) -> Option<FilmFrame> {
        let shared = self.lock();
        shared.on.then_some(FilmFrame {
            origin: shared.origin,
            focus: shared.focus,
            generation: shared.generation,
        })
    }

    /// Calls `write(first_row, rgba)` for each run of rows written after generation `since`. The
    /// texels hold the film in blue, the channel the terrain's cover masks use for wetness.
    pub(crate) fn changed_rows(&self, since: u64, mut write: impl FnMut(u32, &[u8])) {
        let shared = self.lock();
        if !shared.on || shared.bytes.len() != N * N {
            return;
        }
        for (band, generation) in shared.band_generation.iter().enumerate() {
            if *generation <= since {
                continue;
            }
            let first = band * BAND_ROWS;
            let rgba: Vec<u8> = shared.bytes[first * N..(first + BAND_ROWS) * N]
                .iter()
                .flat_map(|v| [0, 0, *v, 255])
                .collect();
            write(first as u32, &rgba);
        }
    }

    /// The film at world `(x, z)` as the terrain shader reads it: bilinear in the 8-bit texels,
    /// times the rim fade. 0 while the film is off.
    fn sample(&self, x: f32, z: f32) -> f32 {
        let shared = self.lock();
        if !shared.on || shared.bytes.len() != N * N || !x.is_finite() || !z.is_finite() {
            return 0.0;
        }
        let fade = rim_fade(shared.focus, x, z);
        if fade <= 0.0 {
            return 0.0;
        }
        let top = N as f32 - 1.0;
        let u = ((x - shared.origin[0]) / WINDOW_CELL_M - 0.5).clamp(0.0, top);
        let v = ((z - shared.origin[1]) / WINDOW_CELL_M - 0.5).clamp(0.0, top);
        let (c, r) = (u as usize, v as usize);
        let (fu, fv) = (u - c as f32, v - r as f32);
        let at = |c: usize, r: usize| f32::from(shared.bytes[r.min(N - 1) * N + c.min(N - 1)]) / 255.0;
        let near = at(c, r) * (1.0 - fu) + at(c + 1, r) * fu;
        let far = at(c, r + 1) * (1.0 - fu) + at(c + 1, r + 1) * fu;
        (near * (1.0 - fv) + far * fv) * fade
    }
}

/// CPU copy of the shore strip's shallow-water solver, never finer than the drawn one.
///
/// It starts from the same [`SwashConfig`]. With the drawn solver's cells it follows the drawn waterline; with
/// coarser ones the thin sheet at the top of the run-up stops short, by more the larger the cells are.
#[derive(Debug, Clone)]
pub struct SwashTwin {
    sim: SwashSim,
    owed_s: f32,
    /// Water surface height per cell, [`f32::NEG_INFINITY`] where the cell is dry.
    surface: Vec<f32>,
    highest: f32,
}

impl SwashTwin {
    /// The configuration the twin runs for `config`: 0.5 m cells, finer on a small strip, and
    /// coarser on one with too many cells. Never finer than `config` itself.
    #[must_use]
    pub fn config_for(config: &SwashConfig) -> SwashConfig {
        let [length, width] = config.strip_size;
        let target = (length.min(width) / 32.0).min(TWIN_CELL_M);
        let budget = (length * width / TWIN_MAX_CELLS).sqrt();
        SwashConfig {
            cell_size: config.cell_size.max(target).max(budget).min(4.0),
            ..*config
        }
    }

    /// Still water over `bed`.
    ///
    /// # Errors
    ///
    /// [`SwashError`] when `config` is invalid.
    pub fn new(config: &SwashConfig, bed: &dyn SwashBedSource) -> Result<Self, SwashError> {
        config.validate()?;
        let mut twin = Self {
            sim: SwashSim::new(Self::config_for(config), bed)?,
            owed_s: 0.0,
            surface: Vec::new(),
            highest: f32::NEG_INFINITY,
        };
        twin.refresh_surface();
        Ok(twin)
    }

    /// The solver, for tests and diagnostics.
    #[must_use]
    pub const fn sim(&self) -> &SwashSim {
        &self.sim
    }

    /// Advances the water by `dt_s`. Short frames are gathered into steps of at least 1/30 s.
    pub fn step(&mut self, dt_s: f32) {
        self.owed_s += dt_s.max(0.0);
        // Half a millisecond of slack: two 1/60 s frames must reach one 1/30 s step.
        if self.owed_s + 5.0e-4 < TWIN_TICK_S {
            return;
        }
        self.sim.step(self.owed_s);
        self.owed_s = 0.0;
        self.refresh_surface();
    }

    fn refresh_surface(&mut self) {
        self.surface.clear();
        self.surface
            .extend(self.sim.state().iter().map(|[depth, _, _, bed]| {
                if *depth >= SWASH_WETNESS_THRESHOLD {
                    depth + bed
                } else {
                    f32::NEG_INFINITY
                }
            }));
        self.highest = self.surface.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    }

    fn contains(&self, x: f32, z: f32) -> bool {
        self.sim.config().world_to_grid(x, z).is_some()
    }

    /// Height of the water at `(x, z)`, or `None` where no neighbouring cell holds water or the
    /// point lies outside the strip. Dry neighbours do not pull the surface down: the waterline is
    /// where this surface meets the ground, finer than the solver's own cells.
    #[must_use]
    pub fn surface_at(&self, x: f32, z: f32) -> Option<f32> {
        let [u, v] = self.sim.config().world_to_grid(x, z)?;
        let [nx, nz] = self.sim.grid_size();
        wet_bilinear(&self.surface, nx as usize, nz as usize, u - 0.5, v - 0.5)
    }
}

/// Bilinear height over the wet samples of a grid only (dry samples are not finite).
fn wet_bilinear(heights: &[f32], nx: usize, nz: usize, u: f32, v: f32) -> Option<f32> {
    let u = u.clamp(0.0, nx as f32 - 1.0);
    let v = v.clamp(0.0, nz as f32 - 1.0);
    let (c, r) = (u as usize, v as usize);
    let (fu, fv) = (u - c as f32, v - r as f32);
    let (c1, r1) = ((c + 1).min(nx - 1), (r + 1).min(nz - 1));
    let mut sum = 0.0;
    let mut weight = 0.0;
    for (index, w) in [
        (r * nx + c, (1.0 - fu) * (1.0 - fv)),
        (r * nx + c1, fu * (1.0 - fv)),
        (r1 * nx + c, (1.0 - fu) * fv),
        (r1 * nx + c1, fu * fv),
    ] {
        let height = heights[index];
        if height.is_finite() {
            sum += height * w;
            weight += w;
        }
    }
    (weight > 1.0e-4).then(|| sum / weight)
}

/// The ground under the film.
#[derive(Clone, Copy)]
pub struct WetGround<'a> {
    /// Heights and world mapping.
    pub map: &'a TerrainMap,
    /// Layers, for the material of each cell.
    pub layers: &'a TerrainLayers,
    /// Painted layer weights, when the terrain has them.
    pub paint: Option<&'a crate::LayerWeightMap>,
    /// Drying rates per material.
    pub table: &'a WetMaterialTable,
}

/// Water over the film window.
pub struct WetWater<'a> {
    /// The shore strip, when one runs.
    pub swash: Option<&'a SwashTwin>,
    /// Open-water height at `(x, z)`, or `None` where there is none. Asked outside the strip.
    pub open: &'a dyn Fn(f32, f32) -> Option<f32>,
}

/// The film's cells around the camera.
#[derive(Debug, Clone)]
pub struct WetWindow {
    placed: bool,
    origin_cell: [i32; 2],
    focus: [f32; 2],
    wet: Vec<f32>,
    /// Ground height; [`f32::INFINITY`] outside the terrain, where nothing gets wet.
    ground: Vec<f32>,
    /// Share of the film lost per second.
    rate: Vec<f32>,
    row_wet: Vec<bool>,
    /// Game time each band still has to dry for.
    owed_s: [f32; WINDOW_BANDS],
    ground_stale: [bool; WINDOW_BANDS],
    next_band: usize,
    tick_s: f32,
}

impl Default for WetWindow {
    fn default() -> Self {
        Self {
            placed: false,
            origin_cell: [0; 2],
            focus: [0.0; 2],
            wet: vec![0.0; N * N],
            ground: vec![f32::INFINITY; N * N],
            rate: vec![0.0; N * N],
            row_wet: vec![false; N],
            owed_s: [0.0; WINDOW_BANDS],
            ground_stale: [false; WINDOW_BANDS],
            next_band: 0,
            tick_s: 0.0,
        }
    }
}

impl WetWindow {
    /// World position of the window's corner, metres.
    #[must_use]
    pub fn origin(&self) -> [f32; 2] {
        self.origin_cell.map(|c| c as f32 * WINDOW_CELL_M)
    }

    /// The camera position the window follows.
    #[must_use]
    pub const fn focus(&self) -> [f32; 2] {
        self.focus
    }

    /// Film per cell, row-major.
    #[must_use]
    pub fn values(&self) -> &[f32] {
        &self.wet
    }

    /// Whether any cell still holds film.
    #[must_use]
    pub fn any_wet(&self) -> bool {
        self.row_wet.iter().any(|w| *w)
    }

    /// The film of the cell that holds world `(x, z)`, without the rim fade. `None` outside.
    #[must_use]
    pub fn cell_value(&self, x: f32, z: f32) -> Option<f32> {
        let col = (x / WINDOW_CELL_M).floor() as i64 - i64::from(self.origin_cell[0]);
        let row = (z / WINDOW_CELL_M).floor() as i64 - i64::from(self.origin_cell[1]);
        let (col, row) = (usize::try_from(col).ok()?, usize::try_from(row).ok()?);
        (col < N && row < N).then(|| self.wet[row * N + col])
    }

    /// Marks heights, layers or rates as changed: each band reads them again on its next step.
    pub fn ground_changed(&mut self) {
        self.ground_stale = [true; WINDOW_BANDS];
    }

    /// Follows `focus`. Cells that stay in the window keep their film; new ones start dry.
    /// Returns whether the window moved.
    pub fn recenter(&mut self, focus: [f32; 2], ground: &WetGround<'_>) -> bool {
        if !focus.iter().all(|f| f.is_finite() && f.abs() < MAX_FOCUS_M) {
            return false;
        }
        self.focus = focus;
        let want = focus.map(|f| f / WINDOW_CELL_M - 0.5 * N as f32);
        let near = |axis: usize| (want[axis] - self.origin_cell[axis] as f32).abs() <= SCROLL_SLACK_CELLS;
        if self.placed && near(0) && near(1) {
            return false;
        }
        let _span = tracing::info_span!("wave_wet_scroll").entered();
        let origin = want.map(|w| (w / SCROLL_CELLS as f32).round() as i32 * SCROLL_CELLS);
        let shift = [origin[0] - self.origin_cell[0], origin[1] - self.origin_cell[1]];
        let n = N as i32;
        let overlap = self.placed && shift.iter().all(|s| s.abs() < n);
        self.origin_cell = origin;
        self.placed = true;
        if !overlap {
            self.wet.fill(0.0);
            self.row_wet.fill(false);
            self.ground_stale = [false; WINDOW_BANDS];
            self.fill_ground(0..N, 0..N, ground);
            return true;
        }
        // The columns and rows that stay, in the new window.
        let kept = |s: i32| ((-s).max(0) as usize)..((n - s).min(n) as usize);
        let (cols, rows) = (kept(shift[0]), kept(shift[1]));
        let moved = |old: &[f32], fill: f32| {
            let mut new = vec![fill; N * N];
            for r in rows.clone() {
                let from = (r as i32 + shift[1]) as usize * N + (cols.start as i32 + shift[0]) as usize;
                new[r * N + cols.start..r * N + cols.end].copy_from_slice(&old[from..from + cols.len()]);
            }
            new
        };
        self.wet = moved(&self.wet, 0.0);
        self.ground = moved(&self.ground, f32::INFINITY);
        self.rate = moved(&self.rate, 0.0);
        for (r, wet) in self.row_wet.iter_mut().enumerate() {
            *wet = self.wet[r * N..(r + 1) * N].iter().any(|v| *v > 0.0);
        }
        // Rows now sit in other bands: a stale band's cells may have moved into any of them.
        if self.ground_stale.contains(&true) {
            self.ground_changed();
        }
        // A row takes the owed time of the band it lands in. The difference between two bands is
        // below one round of ticks.
        self.fill_ground(0..rows.start, 0..N, ground);
        self.fill_ground(rows.end..N, 0..N, ground);
        self.fill_ground(rows.clone(), 0..cols.start, ground);
        self.fill_ground(rows, cols.end..N, ground);
        true
    }

    fn cell_center(&self, col: usize, row: usize) -> [f32; 2] {
        [
            ((self.origin_cell[0] + col as i32) as f32 + 0.5) * WINDOW_CELL_M,
            ((self.origin_cell[1] + row as i32) as f32 + 0.5) * WINDOW_CELL_M,
        ]
    }

    fn fill_ground(
        &mut self,
        rows: std::ops::Range<usize>,
        cols: std::ops::Range<usize>,
        ground: &WetGround<'_>,
    ) {
        if rows.is_empty() || cols.is_empty() {
            return;
        }
        let map = ground.map;
        let (min, max) = (map.world_min(), map.world_max());
        let last = [map.width() - 1, map.height() - 1];
        let nearest = |p: [f32; 2]| {
            let [u, v] = map.world_to_grid(p[0], p[1]);
            [
                (u.round().max(0.0) as u32).min(last[0]),
                (v.round().max(0.0) as u32).min(last[1]),
            ]
        };
        let lo = nearest(self.cell_center(cols.start, rows.start));
        let hi = nearest(self.cell_center(cols.end - 1, rows.end - 1));
        let rect = DirtyRect {
            col_start: lo[0],
            col_end: hi[0] + 1,
            row_start: lo[1],
            row_end: hi[1] + 1,
        };
        let ids = sample_terrain_material_ids(map, ground.layers, ground.paint, rect);
        let rates: Vec<WetRates> = ground
            .layers
            .layers
            .iter()
            .map(|layer| ground.table.get(WetMaterial::from_layer_name(&layer.name)))
            .collect();
        let other = ground.table.get(WetMaterial::Other);
        let width = (rect.col_end - rect.col_start) as usize;
        for row in rows {
            for col in cols.clone() {
                let index = row * N + col;
                let p = self.cell_center(col, row);
                if p[0] < min[0] || p[1] < min[1] || p[0] > max[0] || p[1] > max[1] {
                    self.ground[index] = f32::INFINITY;
                    self.rate[index] = other.per_second(1.0);
                    continue;
                }
                let [gc, gr] = nearest(p);
                let id = ids.get((gr - rect.row_start) as usize * width + (gc - rect.col_start) as usize);
                // Terrain layers follow five fixed slots in the material ids.
                let rates = id
                    .and_then(|id| rates.get(usize::from(id.saturating_sub(5))))
                    .copied()
                    .unwrap_or(other);
                let height = map.sample_bilinear(p[0], p[1]);
                self.ground[index] = if height.is_finite() { height } else { f32::INFINITY };
                self.rate[index] = rates.per_second(map.normal_at(p[0], p[1])[1]);
            }
        }
    }

    /// Advances the film by `dt_s` of game time. Returns the bands that were stepped.
    pub fn advance(
        &mut self,
        dt_s: f32,
        ground: &WetGround<'_>,
        water: &WetWater<'_>,
    ) -> [bool; WINDOW_BANDS] {
        let mut stepped = [false; WINDOW_BANDS];
        if !self.placed || !dt_s.is_finite() || dt_s <= 0.0 {
            return stepped;
        }
        for owed in &mut self.owed_s {
            *owed += dt_s;
        }
        self.tick_s += dt_s;
        // The slack keeps a fixed 1/60 s frame at one band per frame in spite of rounding.
        let ticks = ((self.tick_s + 1.0e-4) / FILM_TICK_S).floor();
        self.tick_s = (self.tick_s - ticks * FILM_TICK_S).max(0.0);
        for _ in 0..(ticks as usize).min(WINDOW_BANDS) {
            let band = self.next_band;
            self.next_band = (band + 1) % WINDOW_BANDS;
            self.step_band(band, ground, water);
            stepped[band] = true;
        }
        stepped
    }

    fn step_band(&mut self, band: usize, ground: &WetGround<'_>, water: &WetWater<'_>) {
        let rows = band * BAND_ROWS..(band + 1) * BAND_ROWS;
        if std::mem::take(&mut self.ground_stale[band]) {
            self.fill_ground(rows.clone(), 0..N, ground);
        }
        let dt = std::mem::take(&mut self.owed_s[band]);

        // Open water is smooth over metres: sample it coarsely and interpolate.
        const COARSE: usize = N / OPEN_WATER_CELLS + 1;
        let coarse_rows = BAND_ROWS / OPEN_WATER_CELLS + 1;
        let origin = self.origin();
        let step = OPEN_WATER_CELLS as f32 * WINDOW_CELL_M;
        let first_z = origin[1] + rows.start as f32 * WINDOW_CELL_M;
        let mut open = Vec::with_capacity(COARSE * coarse_rows);
        for r in 0..coarse_rows {
            for c in 0..COARSE {
                let height = (water.open)(origin[0] + c as f32 * step, first_z + r as f32 * step);
                open.push(height.filter(|h| h.is_finite()).unwrap_or(f32::NEG_INFINITY));
            }
        }
        let highest = open
            .iter()
            .copied()
            .chain(water.swash.map(|s| s.highest))
            .fold(f32::NEG_INFINITY, f32::max);

        for row in rows.clone() {
            let cells = row * N..(row + 1) * N;
            let floods = self.ground[cells.clone()].iter().any(|g| *g < highest);
            if !floods && !self.row_wet[row] {
                continue;
            }
            let mut any = false;
            for (col, index) in cells.enumerate() {
                let height = self.ground[index];
                let depth = if height < highest {
                    let [x, z] = self.cell_center(col, row);
                    let surface = match water.swash {
                        Some(swash) if swash.contains(x, z) => swash.surface_at(x, z),
                        _ => {
                            let u = (col as f32 + 0.5) / OPEN_WATER_CELLS as f32;
                            let v = ((row - rows.start) as f32 + 0.5) / OPEN_WATER_CELLS as f32;
                            wet_bilinear(&open, COARSE, coarse_rows, u, v)
                        }
                    };
                    surface.map_or(0.0, |s| s - height)
                } else {
                    0.0
                };
                let value = &mut self.wet[index];
                if depth > 0.0 {
                    *value = value.max(shore_cover(depth, LIVE_SOFTEN_M));
                } else {
                    *value *= 1.0 - (dt * self.rate[index]).clamp(0.0, 1.0);
                    if *value < DRY_EPS {
                        *value = 0.0;
                    }
                }
                any |= *value > 0.0;
            }
            self.row_wet[row] = any;
        }
    }

    /// Copies the film into `handle`: the stepped bands, or everything when `all` is set.
    fn publish(&self, handle: &WetFilmHandle, stepped: [bool; WINDOW_BANDS], all: bool) {
        let mut shared = handle.lock();
        let all = all || !shared.on || shared.bytes.len() != N * N;
        let origin = self.origin();
        if !all && !stepped.contains(&true) && shared.focus == self.focus && shared.origin == origin {
            return;
        }
        shared.generation += 1;
        shared.on = true;
        shared.origin = origin;
        shared.focus = self.focus;
        shared.bytes.resize(N * N, 0);
        let generation = shared.generation;
        for (band, stepped) in stepped.into_iter().enumerate() {
            if !(stepped || all) {
                continue;
            }
            let cells = band * BAND_ROWS * N..(band + 1) * BAND_ROWS * N;
            let mut changed = all;
            for (byte, value) in shared.bytes[cells.clone()].iter_mut().zip(&self.wet[cells]) {
                let next = quantize(*value);
                changed |= *byte != next;
                *byte = next;
            }
            if changed {
                shared.band_generation[band] = generation;
            }
        }
    }
}

/// The live film: its mode, its window and the gameplay query.
#[derive(Resource, Debug, Default)]
pub struct WaveWetLive {
    /// Who steps the film.
    pub mode: WaveWetMode,
    state: WaveWetState,
    window: WetWindow,
    handle: WetFilmHandle,
    twin: Option<SwashTwin>,
    /// The swash settings generation the twin was built for, and the ground edit it last read.
    twin_generation: u64,
    bed_revision: u64,
    /// Bed source and [`SwashSettings::bed_revision`] the twin was built on.
    twin_bed: (SwashBed, u64),
    step_us: f32,
    steps: u64,
}

impl WaveWetLive {
    /// Film wetness at world `(x, z)`, `0..=1`: the value the terrain is shaded with, within one
    /// 8-bit step. 0 outside the window and while the film is not live.
    ///
    /// Footprints, friction and other local effects read this each frame; nothing is read back
    /// from the GPU. The window follows the local camera, so two machines may disagree: rules that
    /// must match use [`crate::wave_wet::gameplay_wetness`].
    #[must_use]
    pub fn sample(&self, x: f32, z: f32) -> f32 {
        self.handle.sample(x, z)
    }

    /// The film as moisture on the grid of `map`, for the slump angle of wet sand
    /// ([`crate::TerrainDeformation`]). Samples outside the window are dry.
    ///
    /// # Errors
    ///
    /// [`SandParamError`] when the terrain grid is larger than a moisture mask allows.
    pub fn slump_moisture(&self, map: &TerrainMap) -> Result<SandWetnessMask, SandParamError> {
        let (w, h) = (map.width(), map.height());
        let (min, extent) = (map.world_min(), map.world_extent());
        let step = [
            extent[0] / (w - 1).max(1) as f32,
            extent[1] / (h - 1).max(1) as f32,
        ];
        let mut moisture = Vec::with_capacity(w as usize * h as usize);
        for row in 0..h {
            for col in 0..w {
                let wet = self.sample(min[0] + col as f32 * step[0], min[1] + row as f32 * step[1]);
                moisture.push((wet * 1000.0).round() as u16);
            }
        }
        SandWetnessMask::try_new(w, h, moisture)
    }

    /// What the driver does now. A new [`Self::mode`] counts at once, before the next frame.
    #[must_use]
    pub const fn state(&self) -> WaveWetState {
        match (self.mode, self.state) {
            (WaveWetMode::Manual, _) => WaveWetState::Manual,
            (WaveWetMode::Off, _) => WaveWetState::Off,
            (WaveWetMode::Auto, WaveWetState::Live) => WaveWetState::Live,
            (WaveWetMode::Auto, _) => WaveWetState::Manual,
        }
    }

    /// The film's cells.
    #[must_use]
    pub const fn window(&self) -> &WetWindow {
        &self.window
    }

    /// The film the terrain draw reads.
    #[must_use]
    pub const fn handle(&self) -> &WetFilmHandle {
        &self.handle
    }

    /// CPU time of the last frame's step, microseconds (shore solver and film).
    #[must_use]
    pub const fn step_us(&self) -> f32 {
        self.step_us
    }

    /// Frames stepped since the film went live.
    #[must_use]
    pub const fn steps(&self) -> u64 {
        self.steps
    }

    fn stop(&mut self, state: WaveWetState) {
        if self.state == WaveWetState::Live {
            self.window = WetWindow::default();
            self.twin = None;
            self.steps = 0;
            self.step_us = 0.0;
        }
        self.handle.clear();
        self.state = state;
    }

    /// Keeps the CPU shore solver on the configuration, ground and water state of the drawn one.
    fn sync_twin(
        &mut self,
        swash: &SwashSettings,
        map: &TerrainMap,
        ground_changed: bool,
        deform: Option<&TerrainDeformation>,
    ) {
        let revision = deform.map_or(0, TerrainDeformation::generation);
        let bed = ResolvedBed {
            bed: &swash.bed,
            terrain: Some(map),
            origin: swash.config.origin,
        };
        let bed_changed = self.twin_bed.1 != swash.bed_revision || self.twin_bed.0 != swash.bed;
        if !swash.enabled {
            self.twin = None;
        } else if self.twin.is_none() || self.twin_generation != swash.generation || bed_changed {
            self.twin = SwashTwin::new(&swash.config, &bed)
                .inspect_err(|error| {
                    if self.twin_generation != swash.generation {
                        tracing::warn!(target: "regia_terrain", %error, "shore film has no swash");
                    }
                })
                .ok();
        } else if let Some(twin) = self.twin.as_mut() {
            let edited = revision != self.bed_revision
                && deform.is_some_and(|d| d.edit_intersects_swash(swash.config.world_bounds()));
            // Only a strip on the terrain follows ground edits.
            if swash.bed == SwashBed::Terrain && (edited || ground_changed) {
                twin.sim.sync_bed(&bed);
                twin.refresh_surface();
            }
        }
        self.twin_generation = swash.generation;
        self.bed_revision = revision;
        if bed_changed {
            self.twin_bed = (swash.bed.clone(), swash.bed_revision);
        }
        if swash.reset_requested
            && let Some(twin) = self.twin.as_mut()
        {
            twin.sim.reset_to_sea_level();
            twin.refresh_surface();
        }
    }
}

/// Clocks and switches of [`drive_wave_wet`].
#[derive(SystemParam)]
pub(crate) struct WetClocks<'w> {
    time: Option<Res<'w, Time>>,
    clock: Res<'w, WaterClock>,
    water: Res<'w, WaterSettings>,
    swash: Res<'w, SwashSettings>,
    table: Res<'w, WetMaterialTable>,
    deform: Option<Res<'w, TerrainDeformation>>,
    origin: Option<Res<'w, regia_scene::streaming::OriginOffset>>,
}

/// `Render`, after the water sync and before the swash sync clears its reset request: steps the
/// film around the main camera and publishes it for the terrain draw.
pub(crate) fn drive_wave_wet(
    clocks: WetClocks<'_>,
    mut live: ResMut<WaveWetLive>,
    terrains: Query<(Entity, Ref<Terrain>, Option<Ref<TerrainPaint>>)>,
    cameras: Query<(Entity, &regia_render::Camera, &regia_scene::GlobalTransform)>,
    bodies: Query<(&WaterBody, Option<&WaterShore>)>,
) {
    let live = &mut *live;
    match live.mode {
        WaveWetMode::Auto => {}
        WaveWetMode::Manual => return live.stop(WaveWetState::Manual),
        WaveWetMode::Off => return live.stop(WaveWetState::Off),
    }
    let shore = clocks.swash.enabled && clocks.water.enabled;
    let drying = live.state == WaveWetState::Live && live.window.any_wet();
    // The first terrain by entity, whatever order the archetypes are in.
    let first = terrains.iter().min_by_key(|(entity, ..)| entity.to_bits());
    let Some((_, terrain, paint)) = first.filter(|_| shore || drying) else {
        return live.stop(WaveWetState::Manual);
    };
    let _span = tracing::info_span!("wave_wet_live").entered();
    let started = regia_core::clock::Instant::now();

    let origin = clocks.origin.as_deref().map_or([0.0; 3], |o| o.0);
    let camera = cameras
        .iter()
        .filter_map(|(entity, camera, global)| {
            let p = global.translation();
            p.is_finite().then_some((
                !matches!(camera.target, regia_render::RenderTarget::Window),
                camera.order,
                entity,
                // The film lies in the terrain's space, which a floating-origin move leaves alone.
                [
                    (f64::from(p.x) + origin[0]) as f32,
                    (f64::from(p.z) + origin[2]) as f32,
                ],
            ))
        })
        .min_by_key(|(off_window, order, entity, _)| (*off_window, *order, *entity))
        .map(|(_, _, _, p)| p);
    // Without a camera (a server, a tool) the film stays on the shore strip.
    let focus = camera.unwrap_or(clocks.swash.config.origin);

    let ground_changed = terrain.is_changed();
    let ground = WetGround {
        map: &terrain.map,
        layers: &terrain.layers,
        paint: paint.as_ref().map(|p| &p.0),
        table: &clocks.table,
    };
    if ground_changed || paint.as_ref().is_some_and(|p| p.is_changed()) || clocks.table.is_changed() {
        live.window.ground_changed();
    }
    let moved = live.window.recenter(focus, &ground);

    if shore {
        live.sync_twin(
            &clocks.swash,
            &terrain.map,
            ground_changed,
            clocks.deform.as_deref(),
        );
    } else {
        live.twin = None;
    }
    let frame_s = clocks.clock.step_seconds as f32;
    if !clocks.swash.paused
        && let Some(twin) = live.twin.as_mut()
    {
        // The step the GPU solver takes per frame.
        twin.step(frame_s.clamp(1.0 / 240.0, 0.1));
    }

    let shores = clocks.water.shore;
    let open = |x: f32, z: f32| {
        bodies
            .iter()
            .filter(|(body, _)| !body.look.is_lava())
            .filter_map(|(body, field)| {
                let field = field.filter(|_| shores).map(|f| f.field.as_ref());
                body.surface_on(x, z, &clocks.clock, field).map(|s| s.height)
            })
            .reduce(f32::max)
    };
    let dt = clocks.time.as_deref().map_or(frame_s, Time::delta_secs);
    let none = |_: f32, _: f32| None;
    let water = WetWater {
        swash: live.twin.as_ref(),
        open: if clocks.water.enabled { &open } else { &none },
    };
    let stepped = live.window.advance(dt, &ground, &water);
    live.window.publish(&live.handle, stepped, moved);
    live.state = WaveWetState::Live;
    live.steps += 1;
    live.step_us = started.elapsed().as_secs_f32() * 1.0e6;
}

/// `Render`, before the views render: gives the renderer's terrain draw the live film.
pub(crate) fn link_wet_film(live: Res<WaveWetLive>, runtime: Option<ResMut<regia_render::RuntimeRenderer>>) {
    let Some(mut runtime) = runtime else { return };
    // Handing over a handle draws nothing by itself, so the renderer does not count as changed.
    if let Some(draw) = runtime
        .bypass_change_detection()
        .0
        .shared_draw_mut()
        .and_then(regia_render::SharedPassDraw::as_any_mut)
        .and_then(|draw| draw.downcast_mut::<crate::TerrainSharedDraw>())
        && !draw.wet_film_handle().same_film(&live.handle)
    {
        draw.set_wet_film_handle(live.handle.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wave_wet::drying_rate;

    #[test]
    fn default_rates_are_the_films_own_rule() {
        let table = WetMaterialTable::default();
        for material in WetMaterial::ALL {
            for step in 0..=20 {
                let normal_y = step as f32 / 20.0;
                assert_eq!(
                    table.get(material).per_second(normal_y).to_bits(),
                    drying_rate(normal_y).to_bits()
                );
            }
        }
    }

    #[test]
    fn layer_names_map_to_wet_materials() {
        for (name, material) in [
            ("Beach sand", WetMaterial::Sand),
            ("pebble shore", WetMaterial::Sand),
            ("sandstone cliff", WetMaterial::Rock),
            ("wet mud", WetMaterial::Soil),
            ("meadow grass", WetMaterial::Soil),
            ("snow", WetMaterial::Other),
            ("", WetMaterial::Other),
        ] {
            assert_eq!(WetMaterial::from_layer_name(name), material, "{name}");
        }
        for material in WetMaterial::ALL {
            assert_eq!(WetMaterial::from_name(material.name()), Some(material));
        }
    }

    #[test]
    fn a_table_refuses_rates_out_of_range() {
        let mut table = WetMaterialTable::default();
        for bad in [-0.1, f32::NAN, f32::INFINITY, WetRates::MAX_PER_S * 2.0] {
            let rates = WetRates {
                drainage_per_s: bad,
                ..WetRates::default()
            };
            assert!(!table.set(WetMaterial::Sand, rates));
        }
        assert_eq!(table, WetMaterialTable::default());
    }

    #[test]
    fn the_film_is_zero_wherever_a_cell_can_enter() {
        // The origin may trail by the slack; the nearest rim is then this far from the focus.
        let rim = (0.5 * N as f32 - SCROLL_SLACK_CELLS - 1.0) * WINDOW_CELL_M;
        assert!(rim >= film_reach_m());
        assert_eq!(rim_fade([0.0; 2], rim, 0.0), 0.0);
        assert_eq!(rim_fade([0.0; 2], 0.0, 20.0), 1.0);
    }

    #[test]
    fn a_dry_neighbour_does_not_lower_the_water() {
        let grid = [2.0, f32::NEG_INFINITY, 2.0, f32::NEG_INFINITY];
        assert_eq!(wet_bilinear(&grid, 2, 2, 0.75, 0.5), Some(2.0));
        assert_eq!(wet_bilinear(&grid, 2, 2, 1.0, 0.5), None);
    }

    /// A strip on a host-supplied bed gives the film the water of that bed, and ground edits leave it alone.
    #[test]
    fn the_twin_reads_the_strips_own_bed() {
        let map = TerrainMap::from_heights(2, 2, vec![0.5; 4], 64.0, 2.0, -1.0).expect("map");
        let mut swash = SwashSettings {
            enabled: true,
            generation: 1,
            ..Default::default()
        };
        let mut live = WaveWetLive::default();
        let beds = |live: &WaveWetLive| -> Vec<f32> {
            let twin = live.twin.as_ref().expect("twin");
            twin.sim().state().iter().map(|cell| cell[3]).collect()
        };
        live.sync_twin(&swash, &map, false, None);
        let on_terrain = beds(&live);

        // The generation stays: only the bed source moves.
        let bed =
            crate::water_body::SwashBedGrid::new([0.0; 2], [1.0; 2], [2, 2], vec![-0.75; 4]).expect("grid");
        swash.set_bed(crate::water_body::SwashBed::Grid(bed));
        live.sync_twin(&swash, &map, false, None);
        assert_ne!(beds(&live), on_terrain);
        assert!(beds(&live).iter().all(|h| *h == -0.75), "{:?}", &beds(&live)[..4]);

        live.sync_twin(&swash, &map, true, None);
        assert!(
            beds(&live).iter().all(|h| *h == -0.75),
            "a ground edit moved the bed"
        );
    }

    #[test]
    fn the_twin_stays_within_its_cell_budget() {
        for strip_size in [[24.0, 24.0], [256.0, 48.0], [4096.0, 256.0]] {
            let config = SwashConfig {
                strip_size,
                cell_size: 0.5,
                ..SwashConfig::default()
            };
            let twin = SwashTwin::config_for(&config);
            assert!(twin.cell_size >= config.cell_size && twin.cell_size <= 4.0);
            assert!(strip_size[0] * strip_size[1] / twin.cell_size.powi(2) <= 4.1 * TWIN_MAX_CELLS);
        }
    }
}
