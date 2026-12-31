// SPDX-License-Identifier: MPL-2.0
//! Shallow water that flows, floods and drains in a window around the camera (spec 148, ADR-16945).
//!
//! A height-field solver of the virtual-pipes family: each cell holds its ground, its water depth and four
//! outflows. [`ShallowWaterSim`] is the CPU reference and [`ShallowWaterGpu`] runs the same step in compute.
//!
//! **Visual and local to each machine.** The result depends on the graphics card, the frame rate and the
//! camera. It is not lockstep, not replicated and not saved, and no deterministic simulation code may read it.
//!
//! Off by default ([`ShallowWaterSettings::enabled`]); while off, no GPU object exists.

mod coupling;
mod cpu;
mod draw;
mod gpu;
pub(crate) mod plugin;
mod sediment;
mod sediment_bake;
mod sediment_gpu;

pub use sediment::{
    MAX_SEDIMENT_OFFSET, SedimentBudget, SedimentCell, SedimentConfig, SedimentLayer, SedimentMaterial,
    SedimentSim,
};

pub use coupling::{
    MAX_DISCS, SEA_SAMPLES, SEEP_PATH, SOAK_LIMIT, STRIP_LIMIT, SeaPoint, ShallowBudget, ShallowCoupling,
    ShallowDisc, ShallowSea, ShallowSoakLayer, ShallowSurface, ShoreOwner, sand_moisture, shore_owner,
};
pub use cpu::ShallowWaterSim;
pub(crate) use draw::{Neighbor, ShallowDraw, ShallowTarget, ShallowView, WaterGroups, WaterLayouts};
pub use draw::{ShallowDrawFeed, ShallowDrawStats, ShallowMaps, flowing_source};
pub use gpu::{ShallowReadback, ShallowWaterCost, ShallowWaterGpu};
pub use plugin::{
    ShallowDiscs, ShallowWaterPlugin, ShallowWaterSettings, ShallowWaterState, ShallowWaterStatus,
};

use serde::Serialize;

use crate::SwashBedSource;

/// Rust and WGSL struct pairs of the solver and the draw.
pub(crate) fn contract_rows() -> Vec<regia_render::ContractRow> {
    let mut rows = gpu::contract_rows();
    rows.extend(draw::contract_rows());
    rows.push(sediment_gpu::contract_row());
    rows
}

/// Gravity (m/s²).
pub const GRAVITY: f32 = 9.81;
/// Faces with less water than this carry no flow (m). The water stays in its cell.
pub const DRY_DEPTH: f32 = 1e-4;
/// Largest number of cells a wave may cross in one substep. The two-dimensional limit is `1/√2`.
pub const COURANT: f32 = 0.5;
/// Share of a face's own flow in the flux average (θ). The rest comes from its two neighbors along the axis
/// and damps grid-scale ringing behind a front.
pub const FLUX_WEIGHT: f32 = 0.8;
/// Share of the border cell's own slope-driven flow at an open border. The rest is carried out of the window.
pub const OPEN_SLOPE_WEIGHT: f32 = 0.25;
/// The window follows the camera in jumps of this many cells.
pub const SCROLL_CELLS: i32 = 8;
/// Longest frame that is simulated in full (s).
pub const MAX_FRAME_SECONDS: f32 = 0.05;
/// Most sources a window can have.
pub const MAX_SOURCES: usize = 16;
/// Smallest and largest window (cells per side).
pub const SIZE_RANGE: [u32; 2] = [32, 1024];
/// Smallest and largest cell side (m).
pub const CELL_RANGE: [f32; 2] = [0.1, 8.0];
/// Most substeps a frame may be allowed.
pub const SUBSTEP_LIMIT: u32 = 32;

/// What one side of the window does to the water that reaches it.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShallowBorder {
    /// A wall.
    Closed,
    /// Water leaves and does not come back.
    #[default]
    Open,
    /// Water outside the window at this world height (m); it flows in when it is the higher one.
    Level(f32),
}

/// Kind of a [`ShallowSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShallowSourceKind {
    /// Adds water to every cell.
    Rain,
    /// Adds water inside a disc.
    Spring,
    /// Removes water inside a disc, never more than there is.
    Drain,
}

/// Water added to or removed from the window at a rate per area.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ShallowSource {
    /// Handle for removing it, unique within one [`ShallowWaterConfig`].
    pub id: u32,
    /// Kind of source.
    pub kind: ShallowSourceKind,
    /// World X and Z of the disc's center (m). Rain ignores it.
    pub center: [f32; 2],
    /// Disc radius (m). Rain ignores it.
    pub radius: f32,
    /// Depth added or removed per second (m/s), zero or positive. 10 mm of rain an hour is 2.8e-6.
    pub rate: f32,
}

/// Why a shallow-water window could not be set up.
#[derive(Debug, thiserror::Error)]
pub enum ShallowWaterError {
    /// A setting is outside its range.
    #[error("invalid shallow-water setting: {0}")]
    Config(String),
    /// The device cannot run the solver.
    #[error("this device cannot run shallow water: {0}")]
    Unsupported(String),
    /// A GPU call failed.
    #[error(transparent)]
    Render(#[from] regia_render::RenderError),
}

/// Geometry and tuning of the shallow-water window.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShallowWaterConfig {
    /// Cells per side: a multiple of 16 within [`SIZE_RANGE`].
    pub size: u32,
    /// Cell side (m), within [`CELL_RANGE`].
    pub cell_size: f32,
    /// Manning roughness of the ground (s/m^(1/3)), 0 to 1. Sand is about 0.03, tall grass 0.1.
    pub manning: f32,
    /// Most substeps in one frame, 1 to [`SUBSTEP_LIMIT`]. Past it the water slows down.
    pub max_substeps: u32,
    /// Rules of the −X, +X, −Z and +Z sides.
    pub borders: [ShallowBorder; 4],
    /// World height (m) that cells start at when they enter the window; `None` starts them dry.
    pub rest_level: Option<f32>,
    /// Sources, at most [`MAX_SOURCES`].
    pub sources: Vec<ShallowSource>,
    /// What the window exchanges with the terrain, the sea and the ground.
    pub coupling: ShallowCoupling,
    /// Suspended sediment and visible ground offsets, off by default.
    pub sediment: SedimentConfig,
}

impl Default for ShallowWaterConfig {
    fn default() -> Self {
        Self {
            size: 256,
            cell_size: 0.5,
            manning: 0.03,
            max_substeps: 8,
            borders: [ShallowBorder::Open; 4],
            rest_level: None,
            sources: Vec::new(),
            coupling: ShallowCoupling::default(),
            sediment: SedimentConfig::default(),
        }
    }
}

/// How one frame is split into substeps.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct SubstepPlan {
    /// Number of substeps; 0 when no time passed.
    pub substeps: u32,
    /// Length of one substep (s).
    pub dt: f32,
    /// The stability limit asked for more substeps than allowed: deep water runs slower than it should.
    pub capped: bool,
}

/// Counters of a running solver.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct ShallowWaterStats {
    /// Substeps in the last frame.
    pub substeps: u32,
    /// Length of the last substep (s).
    pub dt: f32,
    /// Deepest water that was last measured (m). On the GPU this is a few frames old.
    pub max_depth: f32,
    /// Frames that wanted more substeps than allowed.
    pub capped_frames: u64,
    /// Cell sides whose flow was held by the stability limit, summed over all substeps.
    pub limited_faces: u64,
    /// Cells whose ground was read again after an edit of the terrain.
    pub edited_cells: u64,
}

fn invalid<T>(message: impl Into<String>) -> Result<T, ShallowWaterError> {
    Err(ShallowWaterError::Config(message.into()))
}

fn validate_grid(size: u32, cell_size: f32) -> Result<(), ShallowWaterError> {
    let [min, max] = SIZE_RANGE;
    if !(min..=max).contains(&size) || !size.is_multiple_of(16) {
        return invalid(format!("size {size} is not a multiple of 16 from {min} to {max}"));
    }
    let [min, max] = CELL_RANGE;
    if !(min..=max).contains(&cell_size) {
        return invalid(format!("cell_size {cell_size} is not from {min} to {max} m"));
    }
    Ok(())
}

impl ShallowWaterConfig {
    /// Checks every range.
    ///
    /// # Errors
    /// [`ShallowWaterError::Config`] names the first bad setting.
    pub fn validate(&self) -> Result<(), ShallowWaterError> {
        validate_grid(self.size, self.cell_size)?;
        if !(0.0..=1.0).contains(&self.manning) {
            return invalid(format!("friction {} is not from 0 to 1", self.manning));
        }
        if !(1..=SUBSTEP_LIMIT).contains(&self.max_substeps) {
            return invalid(format!(
                "max_substeps {} is not from 1 to {SUBSTEP_LIMIT}",
                self.max_substeps
            ));
        }
        let levels = self.borders.iter().filter_map(|border| match border {
            ShallowBorder::Level(level) => Some(*level),
            ShallowBorder::Closed | ShallowBorder::Open => None,
        });
        if levels.chain(self.rest_level).any(|level| !level.is_finite()) {
            return invalid("a water level is not finite");
        }
        if self.sources.len() > MAX_SOURCES {
            return invalid(format!("{} sources, at most {MAX_SOURCES}", self.sources.len()));
        }
        self.sources.iter().try_for_each(ShallowSource::validate)?;
        self.coupling.validate()?;
        self.sediment.validate()
    }

    /// Adds a source and returns its id.
    ///
    /// # Errors
    /// [`ShallowWaterError::Config`] for a bad value or when [`MAX_SOURCES`] are present.
    pub fn add_source(
        &mut self,
        kind: ShallowSourceKind,
        center: [f32; 2],
        radius: f32,
        rate: f32,
    ) -> Result<u32, ShallowWaterError> {
        if self.sources.len() >= MAX_SOURCES {
            return invalid(format!("the window already has {MAX_SOURCES} sources"));
        }
        let id = self.sources.iter().map(|source| source.id).max().unwrap_or(0) + 1;
        let source = ShallowSource {
            id,
            kind,
            center,
            radius,
            rate,
        };
        source.validate()?;
        self.sources.push(source);
        Ok(id)
    }

    /// Removes a source; `false` when there is none with this id.
    pub fn remove_source(&mut self, id: u32) -> bool {
        let before = self.sources.len();
        self.sources.retain(|source| source.id != id);
        self.sources.len() != before
    }

    /// Splits a frame of `frame_seconds` into substeps that are stable at `max_depth` (m).
    #[must_use]
    pub fn plan(&self, frame_seconds: f32, max_depth: f32) -> SubstepPlan {
        if !frame_seconds.is_finite() || frame_seconds <= 0.0 {
            return SubstepPlan {
                substeps: 0,
                dt: 0.0,
                capped: false,
            };
        }
        let frame = frame_seconds.min(MAX_FRAME_SECONDS);
        let speed = (GRAVITY * max_depth.max(DRY_DEPTH)).sqrt();
        let wanted = (frame * speed / (COURANT * self.cell_size)).ceil().max(1.0);
        let capped = wanted > self.max_substeps as f32;
        let substeps = if capped { self.max_substeps } else { wanted as u32 };
        SubstepPlan {
            substeps,
            dt: frame / substeps as f32,
            capped,
        }
    }
}

impl ShallowSource {
    fn validate(&self) -> Result<(), ShallowWaterError> {
        if !self.rate.is_finite() || self.rate < 0.0 {
            return invalid(format!("source rate {} is not zero or positive", self.rate));
        }
        if self.kind != ShallowSourceKind::Rain {
            if !self.center.iter().all(|v| v.is_finite()) {
                return invalid("source center is not finite");
            }
            if !self.radius.is_finite() || self.radius <= 0.0 {
                return invalid(format!("source radius {} is not positive", self.radius));
            }
        }
        Ok(())
    }

    /// Center relative to the center of the window's first cell, radius (negative: everywhere) and signed rate.
    fn packed(&self, window: &ShallowWindow) -> [f32; 4] {
        let rate = match self.kind {
            ShallowSourceKind::Drain => -self.rate,
            ShallowSourceKind::Rain | ShallowSourceKind::Spring => self.rate,
        };
        if self.kind == ShallowSourceKind::Rain {
            return [0.0, 0.0, -1.0, rate];
        }
        let first = window.cell_center(0, 0);
        [
            self.center[0] - first[0],
            self.center[1] - first[1],
            self.radius,
            rate,
        ]
    }
}

/// Where the window is in the world.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ShallowWindow {
    /// World index of the first cell on X and Z: its low corner is at `origin * cell_size`.
    pub origin: [i32; 2],
    /// Cells per side.
    pub size: u32,
    /// Cell side (m).
    pub cell_size: f32,
    /// World height that stored ground heights are relative to (m).
    pub datum: f32,
}

impl ShallowWindow {
    fn around(center: [f32; 2], config: &ShallowWaterConfig, datum: f32) -> Self {
        let jump = f64::from(config.cell_size) * f64::from(SCROLL_CELLS);
        let snap = |v: f32| {
            let v = if v.is_finite() { f64::from(v) } else { 0.0 };
            // The cast saturates, and the limit leaves room for the window and one jump.
            ((v / jump).round() as i32).clamp(-(1 << 26), 1 << 26) * SCROLL_CELLS - config.size as i32 / 2
        };
        Self {
            origin: [snap(center[0]), snap(center[1])],
            size: config.size,
            cell_size: config.cell_size,
            datum,
        }
    }

    /// World X and Z of a cell's center (m).
    #[must_use]
    pub fn cell_center(&self, x: u32, z: u32) -> [f32; 2] {
        let at = |origin: i32, i: u32| {
            ((f64::from(origin) + f64::from(i) + 0.5) * f64::from(self.cell_size)) as f32
        };
        [at(self.origin[0], x), at(self.origin[1], z)]
    }

    /// World bounds `[min_x, min_z, max_x, max_z]` (m).
    #[must_use]
    pub fn world_bounds(&self) -> [f32; 4] {
        let at = |cell: i32| (f64::from(cell) * f64::from(self.cell_size)) as f32;
        let size = self.size as i32;
        [
            at(self.origin[0]),
            at(self.origin[1]),
            at(self.origin[0] + size),
            at(self.origin[1] + size),
        ]
    }
}

/// Ground of one window, kept so that a move only samples the entering cells.
struct Ground {
    window: ShallowWindow,
    /// Height above the datum (m) and seepage (m/s) of every cell.
    cells: Vec<[f32; 2]>,
    /// Lowest ground above the datum (m).
    lowest: f32,
    /// Disturbance of the last lowering edit, consumed before another refresh.
    dig: Option<ShallowDisc>,
    sampled: Option<[u32; 4]>,
}

fn lowest_ground(cells: &[[f32; 2]]) -> f32 {
    cells.iter().map(|cell| cell[0]).fold(f32::INFINITY, f32::min)
}

impl Ground {
    fn new(center: [f32; 2], config: &ShallowWaterConfig, bed: &dyn SwashBedSource) -> Self {
        let mut window = ShallowWindow::around(center, config, 0.0);
        let [x, z] = window.cell_center(config.size / 2, config.size / 2);
        let datum = bed.bed_height(x, z);
        window.datum = if datum.is_finite() { datum } else { 0.0 };
        let all = [0, 0, window.size, window.size];
        let cells = sample_ground(&window, &config.coupling, bed, all, |_, _| None);
        Self {
            window,
            lowest: lowest_ground(&cells),
            dig: None,
            sampled: None,
            cells,
        }
    }

    /// Moves to the window around `center`. Returns the shift in cells, or `None` when nothing changed.
    /// `resample` reads the whole bed again even without a move.
    fn follow(
        &mut self,
        center: [f32; 2],
        config: &ShallowWaterConfig,
        bed: &dyn SwashBedSource,
        resample: bool,
    ) -> Option<[i32; 2]> {
        let old = self.window;
        let new = ShallowWindow::around(center, config, old.datum);
        let shift = [new.origin[0] - old.origin[0], new.origin[1] - old.origin[1]];
        if shift == [0, 0] && !resample {
            return None;
        }
        let all = [0, 0, new.size, new.size];
        let cells = sample_ground(&new, &config.coupling, bed, all, |x, z| {
            if resample {
                return None;
            }
            shifted_index(x, z, shift, old.size).map(|at| self.cells[at])
        });
        self.window = new;
        self.lowest = lowest_ground(&cells);
        self.cells = cells;
        Some(shift)
    }

    /// Reads the bed again inside `bounds` (world `[min_x, min_z, max_x, max_z]`), or everywhere. Returns the
    /// cells `[first_x, first_z, end_x, end_z]` around those that changed, or `None` when none did.
    fn refresh(
        &mut self,
        config: &ShallowWaterConfig,
        bed: &dyn SwashBedSource,
        bounds: Option<[f32; 4]>,
    ) -> Option<[u32; 4]> {
        self.dig = None;
        self.sampled = None;
        let mut cut = 0.0_f32;
        let size = self.window.size;
        let rect = bounds.map_or([0, 0, size, size], |bounds| {
            let cell = |v: f32, axis: usize| {
                f64::from(v) / f64::from(self.window.cell_size) - f64::from(self.window.origin[axis])
            };
            let limit = |v: f64| v.clamp(0.0, f64::from(size)) as u32;
            [
                limit(cell(bounds[0], 0).floor()),
                limit(cell(bounds[1], 1).floor()),
                limit(cell(bounds[2], 0).ceil()),
                limit(cell(bounds[3], 1).ceil()),
            ]
        });
        if rect[0] >= rect[2] || rect[1] >= rect[3] {
            return None;
        }
        self.sampled = Some(rect);
        let fresh = sample_ground(&self.window, &config.coupling, bed, rect, |_, _| None);
        let mut fresh = fresh.into_iter();
        let mut changed: Option<[u32; 4]> = None;
        for z in rect[1]..rect[3] {
            for x in rect[0]..rect[2] {
                let slot = &mut self.cells[(z * size + x) as usize];
                let Some(value) = fresh.next().filter(|value| value != slot) else {
                    continue;
                };
                cut = cut.max(slot[0] - value[0]);
                *slot = value;
                changed = Some(changed.map_or([x, z, x + 1, z + 1], |[x0, z0, x1, z1]| {
                    [x0.min(x), z0.min(z), x1.max(x + 1), z1.max(z + 1)]
                }));
            }
        }
        if let Some([x0, z0, x1, z1]) = changed {
            self.lowest = lowest_ground(&self.cells);
            if config.sediment.enabled && cut > 0.0 {
                let [ax, az] = self.window.cell_center(x0, z0);
                let [bx, end_z] = self.window.cell_center(x1 - 1, z1 - 1);
                self.dig = Some(ShallowDisc {
                    center: [ax.midpoint(bx), az.midpoint(end_z)],
                    radius: 0.5 * (bx - ax).hypot(end_z - az) + self.window.cell_size,
                    bottom: self.lowest + self.window.datum,
                    velocity: [(2.0 * GRAVITY * cut).sqrt(), 0.0],
                });
            }
        }
        changed
    }

    /// Depth of still water at the world height `level` over the cell at `index`; 0 without a level.
    fn rest_depth(&self, index: usize, level: Option<f32>) -> f32 {
        level.map_or(0.0, |level| {
            (level - self.window.datum - self.cells[index][0]).max(0.0)
        })
    }

    /// Deepest that still water at the world height `level` can be in this window (m).
    fn deepest(&self, level: f32) -> f32 {
        (level - self.window.datum - self.lowest).max(0.0)
    }
}

/// Ground of the cells `rect` of `window`, from `known` where it answers and from the bed elsewhere.
fn sample_ground(
    window: &ShallowWindow,
    coupling: &ShallowCoupling,
    bed: &dyn SwashBedSource,
    rect: [u32; 4],
    known: impl Fn(u32, u32) -> Option<[f32; 2]>,
) -> Vec<[f32; 2]> {
    let mut cells = Vec::with_capacity((rect[2] - rect[0]) as usize * (rect[3] - rect[1]) as usize);
    for z in rect[1]..rect[3] {
        for x in rect[0]..rect[2] {
            cells.push(known(x, z).unwrap_or_else(|| {
                let [wx, wz] = window.cell_center(x, z);
                let height = bed.bed_height(wx, wz) - window.datum;
                let soak = if coupling.soak {
                    bed.soak_rate(wx, wz)
                } else {
                    None
                };
                [
                    if height.is_finite() { height } else { 0.0 },
                    soak.filter(|rate| (0.0..=SOAK_LIMIT).contains(rate))
                        .unwrap_or(coupling.soak_rate),
                ]
            }));
        }
    }
    cells
}

/// Level that entering cells are filled to: the sea's where it is coupled, else the configured one.
fn entry_level(config: &ShallowWaterConfig, sea: Option<&ShallowSea>) -> Option<f32> {
    match sea {
        Some(sea) if config.coupling.sea => Some(sea.level),
        _ => config.rest_level,
    }
}

/// Index that cell (x, z) had before the window moved by `shift`, or `None` for an entering cell.
fn shifted_index(x: u32, z: u32, shift: [i32; 2], size: u32) -> Option<usize> {
    let from = |v: u32, by: i32| v.checked_add_signed(by).filter(|v| *v < size);
    Some((from(z, shift[1])? * size + from(x, shift[0])?) as usize)
}
