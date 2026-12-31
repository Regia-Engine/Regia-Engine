// SPDX-License-Identifier: MPL-2.0
//! Grid hydraulic erosion and an anisotropic thermal pass that return erosion maps (ADR-15404).
//!
//! Both passes take a row-major height grid like [`crate::generate::thermal_erode`]
//! (`heights[z * cols + x]`, meters). The checked entry points take `[cols, rows]`; the plain
//! ones take a square side `n`. They return three per-sample maps:
//!
//! - **flow**: accumulated water. For [`grid_erode`] this is water exposure: the volume present
//!   after transport times `dt`, summed over every iteration (m³·s). For [`thermal_erode_aniso`] there is no water, so it is the
//!   steepest-descent contributing area (in samples) of the finished heights.
//! - **deposit**: material laid down on the cell, in meters of height, summed over the run.
//! - **wear**: material removed from the cell, in meters of height, summed over the run.
//!
//! # Grid hydraulic erosion
//!
//! A water, sediment and pipe-flux grid after Mei, Decaudin and Hu (2007), with the layered
//! terrain of Št'ava et al. (2008) reduced to one layer. Each iteration rains on every cell, moves
//! water through a virtual pipe on every edge between two samples (one signed flux per edge,
//! accelerated by the water-surface height difference), limits each cell's outflow to the water it
//! holds, carries suspended sediment with the water that leaves a cell, erodes or deposits toward a
//! capacity `Kc · max(sin α, min_tilt) · |v|`, and evaporates a fraction of the water. Sediment
//! moves as donor-cell transport (each cell sends the fraction of its sediment that equals the
//! fraction of its water that left), so terrain plus suspended sediment is conserved up to
//! rounding. The grid edge is closed. Sediment still suspended at the end is laid down where it is.
//!
//! # Anisotropic thermal pass
//!
//! [`thermal_erode`](crate::generate::thermal_erode) with a talus per direction: material moving
//! down the strata dip direction slides at `talus_dip`, material moving against it holds to
//! `talus_scarp`, and the two axes between take the linear blend by the direction's dot product
//! with the dip. With equal talus values the per-cell choice, the moved amount and the order the
//! moves land in are those of `thermal_erode`.
//!
//! # Determinism
//!
//! Every pass reads only the state the previous pass finished and writes only the rows it owns,
//! so the output bytes do not depend on [`GridErosionParams::threads`] or
//! [`AnisoThermalParams::threads`]. Rain jitter draws from a [`Rng`] per row and iteration. The
//! conserved quantities are `f64`; water and flux are `f32`. No libm transcendental is used.
//!
//! # Memory
//!
//! [`grid_erosion_peak_bytes`] and [`thermal_aniso_peak_bytes`] count every buffer the passes hold
//! at once, including the caller's `f32` grid, in the convention of
//! [`estimate_peak_bytes`](crate::bake_report::estimate_peak_bytes). The checked entry points
//! refuse with [`BakeError::LimitExceeded`] before allocating when the estimate is above the
//! budget.

use std::time::Instant;

use regia_core::math::Rng;

use crate::bake_report::{BakeError, BakeReport, BakeStepReport, BakeTotals};

/// Largest side a mask asset may have: `MaskImage` in `regia_procgen` refuses images over
/// `4096 × 4096` pixels.
pub const MASK_MAX_SIDE: u32 = 4096;

/// Settings for [`grid_erode`]. Every float must be finite.
#[derive(Clone, Debug, PartialEq)]
pub struct GridErosionParams {
    /// Simulation iterations.
    pub iterations: u32,
    /// Time step in seconds.
    pub dt: f32,
    /// Distance between neighboring samples in meters. Must be positive.
    pub cell_m: f32,
    /// Cross-section of each virtual pipe in square meters.
    pub pipe_area: f32,
    /// Gravity in m/s².
    pub gravity: f32,
    /// Rain per iteration in meters of water on each cell.
    pub rain: f32,
    /// Per-cell rain variation in `0..=1`: each cell gets `rain · (1 ± rain_jitter)`.
    pub rain_jitter: f32,
    /// Sediment capacity constant `Kc`.
    pub capacity: f32,
    /// Smallest `sin α` the capacity uses, so flat water still carries sediment.
    pub min_tilt: f32,
    /// Fraction of the capacity shortfall dissolved per iteration (`Ks`, `0..=1`).
    pub erode_rate: f32,
    /// Fraction of the capacity excess laid down per iteration (`Kd`, `0..=1`).
    pub deposit_rate: f32,
    /// Fraction of the water that evaporates per iteration (`Ke`, `0..=1`).
    pub evaporate: f32,
    /// Worker threads; 0 picks the host's parallelism (at most 8). The result does not depend on it.
    pub threads: u32,
}

impl Default for GridErosionParams {
    fn default() -> Self {
        Self {
            iterations: 200,
            dt: 0.05,
            cell_m: 1.0,
            pipe_area: 1.0,
            gravity: 9.81,
            rain: 0.01,
            rain_jitter: 0.5,
            capacity: 0.1,
            min_tilt: 0.05,
            erode_rate: 0.1,
            deposit_rate: 0.1,
            evaporate: 0.02,
            threads: 0,
        }
    }
}

impl GridErosionParams {
    /// Checks the coefficients without allocating a grid.
    ///
    /// # Errors
    /// [`BakeError::InvalidParams`] for a non-finite, negative or out-of-range coefficient.
    pub fn validate(&self) -> Result<(), BakeError> {
        check_grid_params(self)
    }
}

/// Settings for [`thermal_erode_aniso`]. Every float must be finite.
#[derive(Clone, Debug, PartialEq)]
pub struct AnisoThermalParams {
    /// Direction the strata dip toward, `[x, z]` in grid axes. Normalized internally; a zero
    /// vector gives every direction the mean of the two talus values.
    pub dip: [f32; 2],
    /// Talus in meters of height over one cell for material moving down the dip.
    pub talus_dip: f32,
    /// Talus in meters of height over one cell for material moving against the dip.
    pub talus_scarp: f32,
    /// Fraction of the excess moved per sweep (`thermal_erode`'s `amount`).
    pub amount: f32,
    /// Sweeps. Stops early when a sweep moves nothing.
    pub iterations: u32,
    /// Worker threads; 0 picks the host's parallelism (at most 8). The result does not depend on it.
    pub threads: u32,
}

impl AnisoThermalParams {
    /// Checks the coefficients without allocating a grid.
    ///
    /// # Errors
    /// [`BakeError::InvalidParams`] for a non-finite, negative or out-of-range coefficient.
    pub fn validate(&self) -> Result<(), BakeError> {
        check_aniso_params(self)
    }

    /// The isotropic case: both talus values equal `talus`, so the pass matches
    /// [`thermal_erode`](crate::generate::thermal_erode).
    pub fn isotropic(talus: f32, amount: f32, iterations: u32) -> Self {
        Self {
            dip: [1.0, 0.0],
            talus_dip: talus,
            talus_scarp: talus,
            amount,
            iterations,
            threads: 0,
        }
    }

    /// Talus for the four neighbor directions in `thermal_erode`'s order: +x, -x, +z, -z.
    pub fn direction_talus(&self) -> [f64; 4] {
        let (dx, dz) = (f64::from(self.dip[0]), f64::from(self.dip[1]));
        let len = (dx * dx + dz * dz).sqrt();
        let (ux, uz) = if len > 0.0 && len.is_finite() {
            (dx / len, dz / len)
        } else {
            (0.0, 0.0)
        };
        let (dip, scarp) = (f64::from(self.talus_dip), f64::from(self.talus_scarp));
        let blend = |a: f64| scarp + (dip - scarp) * ((a + 1.0) * 0.5);
        [blend(ux), blend(-ux), blend(uz), blend(-uz)]
    }
}

/// The three maps of one erosion run, row-major like the heights.
#[derive(Clone, Debug, PartialEq)]
pub struct ErosionMaps {
    /// `[cols, rows]`: samples per row and rows.
    pub size: [u32; 2],
    /// Accumulated water (see the module docs for each pass's unit).
    pub flow: Vec<f32>,
    /// Material laid down, meters of height.
    pub deposit: Vec<f32>,
    /// Material removed, meters of height.
    pub wear: Vec<f32>,
}

/// Which map of an [`ErosionMaps`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErosionMap {
    /// [`ErosionMaps::flow`].
    Flow,
    /// [`ErosionMaps::deposit`].
    Deposit,
    /// [`ErosionMaps::wear`].
    Wear,
}

impl ErosionMap {
    /// All three, in report order.
    pub const ALL: [Self; 3] = [Self::Flow, Self::Deposit, Self::Wear];

    /// Stable id: `flow`, `deposit`, `wear`.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Flow => "flow",
            Self::Deposit => "deposit",
            Self::Wear => "wear",
        }
    }

    /// The mask response: square for flow to separate concentrated water from diffuse sheet
    /// water, linear for the other maps.
    pub const fn curve(self) -> MaskCurve {
        match self {
            Self::Flow => MaskCurve::Square,
            Self::Deposit | Self::Wear => MaskCurve::Linear,
        }
    }
}

impl ErosionMaps {
    /// The values of `map`.
    pub fn get(&self, map: ErosionMap) -> &[f32] {
        match map {
            ErosionMap::Flow => &self.flow,
            ErosionMap::Deposit => &self.deposit,
            ErosionMap::Wear => &self.wear,
        }
    }
}

/// A finished checked run: the step report plus the maps. The heights were changed in place.
#[derive(Clone, Debug, PartialEq)]
pub struct ErosionRun {
    /// The maps.
    pub maps: ErosionMaps,
    /// The R7 report with one step (`grid_hydraulic` or `thermal_aniso`).
    pub report: BakeReport,
}

/// Bytes [`grid_erode`] holds at its peak for a `[cols, rows]` grid, counting the caller's `f32`
/// grid: per sample 4 (heights) + 32 (cell state) + 8 (edge fluxes) + 8 (next sediment) + 4
/// (scratch). Saturates at `u64::MAX` when the byte count cannot be represented.
pub fn grid_erosion_peak_bytes(size: [u32; 2]) -> u64 {
    let cells = u64::from(size[0]) * u64::from(size[1]);
    cells.saturating_mul(4 + 32 + 8 + 8 + 4)
}

/// Bytes [`thermal_erode_aniso`] holds at its peak for a `[cols, rows]` grid, counting the
/// caller's `f32` grid: per sample 4 (heights) + 16 (cell state) + 8 (move amount) + 1 (move
/// direction). Saturates at `u64::MAX` when the byte count cannot be represented.
pub fn thermal_aniso_peak_bytes(size: [u32; 2]) -> u64 {
    let cells = u64::from(size[0]) * u64::from(size[1]);
    cells.saturating_mul(4 + 16 + 8 + 1)
}

pub(crate) fn invalid(param: &'static str, message: impl Into<String>) -> BakeError {
    BakeError::InvalidParams {
        param,
        message: message.into(),
    }
}

pub(crate) fn check_grid(heights: &[f32], [cols, rows]: [u32; 2]) -> Result<(), BakeError> {
    if !(3..=65_535).contains(&cols) || !(3..=65_535).contains(&rows) {
        return Err(invalid("resolution", "each side must be in 3..=65535"));
    }
    let want = u64::from(cols) * u64::from(rows);
    if heights.len() as u64 != want {
        return Err(invalid(
            "heights",
            format!("length {} is not {cols} × {rows}", heights.len()),
        ));
    }
    if heights.iter().any(|h| !h.is_finite()) {
        return Err(invalid("heights", "holds a non-finite sample"));
    }
    Ok(())
}

fn check_unit(param: &'static str, value: f32) -> Result<(), BakeError> {
    if !(0.0..=1.0).contains(&value) {
        return Err(invalid(param, "must be in 0..=1"));
    }
    Ok(())
}

pub(crate) fn check_grid_params(p: &GridErosionParams) -> Result<(), BakeError> {
    let floats = [
        ("dt", p.dt),
        ("cell_m", p.cell_m),
        ("pipe_area", p.pipe_area),
        ("gravity", p.gravity),
        ("rain", p.rain),
        ("rain_jitter", p.rain_jitter),
        ("capacity", p.capacity),
        ("min_tilt", p.min_tilt),
        ("erode_rate", p.erode_rate),
        ("deposit_rate", p.deposit_rate),
        ("evaporate", p.evaporate),
    ];
    for (name, value) in floats {
        if !value.is_finite() || value < 0.0 {
            return Err(invalid(name, "must be finite and not negative"));
        }
    }
    if p.cell_m <= 0.0 {
        return Err(invalid("cell_m", "must be positive"));
    }
    check_unit("rain_jitter", p.rain_jitter)?;
    check_unit("min_tilt", p.min_tilt)?;
    check_unit("erode_rate", p.erode_rate)?;
    check_unit("deposit_rate", p.deposit_rate)?;
    check_unit("evaporate", p.evaporate)?;
    Ok(())
}

fn check_aniso_params(p: &AnisoThermalParams) -> Result<(), BakeError> {
    let floats = [
        ("dip", p.dip[0]),
        ("dip", p.dip[1]),
        ("talus_dip", p.talus_dip),
        ("talus_scarp", p.talus_scarp),
        ("amount", p.amount),
    ];
    for (name, value) in floats {
        if !value.is_finite() {
            return Err(invalid(name, "must be finite"));
        }
    }
    if p.talus_dip < 0.0 || p.talus_scarp < 0.0 {
        return Err(invalid("talus_dip", "talus values must not be negative"));
    }
    check_unit("amount", p.amount)
}

pub(crate) fn worker_threads(requested: u32, [cols, rows]: [u32; 2]) -> usize {
    if cols.min(rows) < 128 {
        return 1;
    }
    match requested {
        0 => std::thread::available_parallelism()
            .map(|p| p.get().min(8))
            .unwrap_or(1),
        t => t.min(64) as usize,
    }
}

/// Runs `f(first_row, rows)` over bands of whole rows (`w` samples each) of `out`, one band per
/// worker.
pub(crate) fn par_rows<T: Send>(threads: usize, w: usize, out: &mut [T], f: impl Fn(usize, &mut [T]) + Sync) {
    if threads <= 1 || w == 0 {
        f(0, out);
        return;
    }
    let rows = (out.len() / w).div_ceil(threads);
    std::thread::scope(|scope| {
        for (k, chunk) in out.chunks_mut(rows * w).enumerate() {
            let f = &f;
            scope.spawn(move || f(k * rows, chunk));
        }
    });
}

/// [`par_rows`] over two buffers split on the same rows.
pub(crate) fn par_rows2<A: Send, B: Send>(
    threads: usize,
    w: usize,
    a: &mut [A],
    b: &mut [B],
    f: impl Fn(usize, &mut [A], &mut [B]) + Sync,
) {
    if threads <= 1 || w == 0 {
        f(0, a, b);
        return;
    }
    let rows = (a.len() / w).div_ceil(threads);
    std::thread::scope(|scope| {
        for (k, (ca, cb)) in a.chunks_mut(rows * w).zip(b.chunks_mut(rows * w)).enumerate() {
            let f = &f;
            scope.spawn(move || f(k * rows, ca, cb));
        }
    });
}

/// State of one sample of the hydraulic grid.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Cell {
    /// Terrain height, meters.
    pub b: f64,
    /// Suspended sediment, meters of height.
    pub s: f64,
    /// Water depth, meters.
    pub d: f32,
    /// Accumulated water: exposure in m³·s, or the volume that ran through in m³.
    pub flow: f32,
    /// Accumulated wear, meters.
    pub wear: f32,
    /// Accumulated deposit, meters.
    pub deposit: f32,
}

/// Fraction of a donor's water (and so of its sediment) that crosses one edge in one step.
/// Both sides of the edge call this with the same inputs, so the sediment one cell sends is
/// bit-identical to the sediment the other receives.
fn edge_fraction(q_abs: f32, dt: f64, volume: f64) -> f64 {
    if volume <= 0.0 {
        0.0
    } else {
        (f64::from(q_abs) * dt / volume).min(1.0)
    }
}

/// Grid hydraulic erosion (pipe model) over `heights`, in place. Returns the three maps.
///
/// A malformed grid (`n < 3` or `heights.len() != n²`), a non-finite sample, or a parameter that
/// fails validation leaves `heights` untouched and returns empty maps; use [`grid_erode_checked`]
/// to get the reason. A result outside the finite `f32` range is refused the same way.
pub fn grid_erode(heights: &mut [f32], n: u32, params: &GridErosionParams, seed: u64) -> ErosionMaps {
    let size = [n, n];
    let _span = tracing::info_span!(target: "regia_terrain", "terrain.grid_erode", n).entered();
    if check_grid(heights, size).is_err() || check_grid_params(params).is_err() {
        return ErosionMaps {
            size,
            flow: Vec::new(),
            deposit: Vec::new(),
            wear: Vec::new(),
        };
    }
    grid_erode_core(heights, size, params, seed).unwrap_or_else(|_| empty_maps(size))
}

fn empty_maps(size: [u32; 2]) -> ErosionMaps {
    ErosionMaps {
        size,
        flow: Vec::new(),
        deposit: Vec::new(),
        wear: Vec::new(),
    }
}

fn grid_erode_core(
    heights: &mut [f32],
    size: [u32; 2],
    p: &GridErosionParams,
    seed: u64,
) -> Result<ErosionMaps, BakeError> {
    let mut solver = GridSolver::new(heights, size, p, seed);
    for iter in 0..p.iterations {
        solver.step(iter, &StepInput::default());
    }
    let cells = solver.into_settled_cells()?;
    for (h, c) in heights.iter_mut().zip(&cells) {
        *h = c.b as f32;
    }
    let maps = ErosionMaps {
        size,
        flow: cells.iter().map(|c| c.flow).collect(),
        deposit: cells.iter().map(|c| c.deposit).collect(),
        wear: cells.iter().map(|c| c.wear).collect(),
    };
    drop(cells);
    Ok(maps)
}

/// What one [`GridSolver::step`] reads besides the solver's own state.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StepInput<'a> {
    /// Rain multiplier per sample; `None` rains the same expected amount everywhere.
    pub rain_weight: Option<&'a [f32]>,
    /// Height of a still water body, meters. Cells below it take water and sediment in and
    /// never release water.
    pub water_level: Option<f64>,
    /// Water depth at which the capacity reaches its full value, meters; shallower water carries
    /// in proportion. 0 gives every depth the full capacity.
    pub channel_depth: f64,
    /// Take the slope along the flow instead of the steepest slope, so water that runs up the far
    /// side of a pit drops its load there and fills the pit.
    pub along_flow: bool,
    /// Accumulate the water that runs through each cell, m³, in place of the water present.
    pub count_discharge: bool,
}

/// The water, sediment and pipe-flux state of a hydraulic run.
pub(crate) struct GridSolver {
    size: [usize; 2],
    threads: usize,
    seed: u64,
    params: GridErosionParams,
    pub cells: Vec<Cell>,
    /// `[right, down]`: signed flux through the edge to `(x+1, z)` and to `(x, z+1)`, m³/s.
    edges: Vec<[f32; 2]>,
    scratch: Vec<f32>,
    s_next: Vec<f64>,
}

impl GridSolver {
    /// A dry grid over `heights`; the caller has validated the grid and the parameters.
    pub(crate) fn new(heights: &[f32], size: [u32; 2], p: &GridErosionParams, seed: u64) -> Self {
        let n = heights.len();
        Self {
            size: [size[0] as usize, size[1] as usize],
            threads: worker_threads(p.threads, size),
            seed,
            params: p.clone(),
            cells: heights
                .iter()
                .map(|h| Cell {
                    b: f64::from(*h),
                    ..Cell::default()
                })
                .collect(),
            edges: vec![[0.0; 2]; n],
            scratch: vec![0.0; n],
            s_next: vec![0.0; n],
        }
    }

    /// One iteration: rain, flux, transport, then erosion or deposition and evaporation.
    pub(crate) fn step(&mut self, iter: u32, input: &StepInput<'_>) {
        let p = &self.params;
        let [w, hgt] = self.size;
        let (threads, seed) = (self.threads, self.seed);
        let dt = f64::from(p.dt);
        let l = f64::from(p.cell_m);
        let area = l * l;
        let accel = dt * f64::from(p.pipe_area) * f64::from(p.gravity) / l;
        let (rain, jitter) = (f64::from(p.rain), f64::from(p.rain_jitter));
        let (kc, min_tilt) = (f64::from(p.capacity), f64::from(p.min_tilt));
        let (ks, kd) = (f64::from(p.erode_rate), f64::from(p.deposit_rate));
        let keep = 1.0 - f64::from(p.evaporate);
        let level = input.water_level.unwrap_or(f64::NEG_INFINITY);
        let channel_depth = input.channel_depth;
        let (along_flow, count_discharge) = (input.along_flow, input.count_discharge);
        let cells = &mut self.cells;
        let edges = &mut self.edges;
        let scratch = &mut self.scratch;
        let s_next = &mut self.s_next;

        // Rain: one generator per row and iteration, so bands draw the same numbers.
        par_rows(threads, w, cells, |z0, rows| {
            for (r, row) in rows.chunks_mut(w).enumerate() {
                let z = (z0 + r) as u64;
                let mut rng = Rng::with_stream(seed.wrapping_add(u64::from(iter)), z);
                for (x, c) in row.iter_mut().enumerate() {
                    let u = rng.f64();
                    let mut amount = rain * (1.0 + jitter * (2.0 * u - 1.0));
                    if let Some(weight) = input.rain_weight {
                        amount *= f64::from(weight[(z0 + r) * w + x]);
                    }
                    c.d = (f64::from(c.d) + amount) as f32;
                }
            }
        });

        // Pipe flux: accelerate each owned edge by the water-surface drop across it.
        {
            let cells = &*cells;
            par_rows(threads, w, edges, |z0, rows| {
                for (k, e) in rows.iter_mut().enumerate() {
                    let i = z0 * w + k;
                    let (x, z) = (i % w, i / w);
                    let c = cells[i];
                    let h = c.b.max(level) + f64::from(c.d);
                    e[0] = if x + 1 < w {
                        let o = cells[i + 1];
                        (f64::from(e[0]) + accel * (h - (o.b.max(level) + f64::from(o.d)))) as f32
                    } else {
                        0.0
                    };
                    e[1] = if z + 1 < hgt {
                        let o = cells[i + w];
                        (f64::from(e[1]) + accel * (h - (o.b.max(level) + f64::from(o.d)))) as f32
                    } else {
                        0.0
                    };
                }
            });
        }

        // Outflow limit: K = min(1, water / outflow) per cell.
        {
            let (cells, edges) = (&*cells, &*edges);
            par_rows(threads, w, scratch, |z0, rows| {
                for (k, out_k) in rows.iter_mut().enumerate() {
                    let i = z0 * w + k;
                    let out = outflow_sum(edges, i, w);
                    let total = out * dt;
                    let volume = f64::from(cells[i].d) * area;
                    *out_k = if total > volume && total > 0.0 {
                        (volume / total) as f32
                    } else {
                        1.0
                    };
                }
            });
        }
        {
            let limit = &*scratch;
            par_rows(threads, w, edges, |z0, rows| {
                for (k, e) in rows.iter_mut().enumerate() {
                    let i = z0 * w + k;
                    let x = i % w;
                    if x + 1 < w {
                        let donor = if e[0] > 0.0 { i } else { i + 1 };
                        e[0] *= limit[donor];
                    }
                    if i + w < w * hgt {
                        let donor = if e[1] > 0.0 { i } else { i + w };
                        e[1] *= limit[donor];
                    }
                }
            });
        }

        // Sediment transport (donor cell) and the slope sine for the capacity.
        {
            let (cells, edges) = (&*cells, &*edges);
            par_rows2(threads, w, s_next, scratch, |z0, next, sine| {
                for (k, (s_out, sin_out)) in next.iter_mut().zip(sine.iter_mut()).enumerate() {
                    let i = z0 * w + k;
                    *s_out = transported_sediment(cells, edges, i, [w, hgt], dt, area);
                    *sin_out = if along_flow {
                        flow_slope_sine(cells, edges, i, [w, hgt], l) as f32
                    } else {
                        slope_sine(cells, i, [w, hgt], l) as f32
                    };
                }
            });
        }

        // Water update, velocity, erosion and deposition, evaporation.
        {
            let (edges, next, sine) = (&*edges, &*s_next, &*scratch);
            par_rows(threads, w, cells, |z0, rows| {
                for (k, c) in rows.iter_mut().enumerate() {
                    let i = z0 * w + k;
                    let (x, z) = (i % w, i / w);
                    let left = if x > 0 { edges[i - 1][0] } else { 0.0 };
                    let up = if z > 0 { edges[i - w][1] } else { 0.0 };
                    let [right, down] = edges[i];
                    let (left, up, right, down) =
                        (f64::from(left), f64::from(up), f64::from(right), f64::from(down));
                    let d1 = f64::from(c.d);
                    let net_in = left - right + up - down;
                    let d2 = (d1 + net_in * dt / area).max(0.0);
                    let (qx, qz) = ((left + right) * 0.5, (up + down) * 0.5);
                    let through = (qx * qx + qz * qz).sqrt();
                    let water = if count_discharge { through } else { d2 * area };
                    c.flow = (f64::from(c.flow) + water * dt) as f32;
                    let mean_d = (d1 + d2) * 0.5;
                    let speed = if mean_d > 1.0e-6 {
                        through / (mean_d * l)
                    } else {
                        0.0
                    };
                    let still = c.b < level;
                    let fill = if channel_depth > 0.0 {
                        (mean_d / channel_depth).min(1.0)
                    } else {
                        1.0
                    };
                    let mut s = next[i];
                    let cap = if still {
                        0.0
                    } else {
                        kc * f64::from(sine[i]).max(min_tilt) * speed * fill
                    };
                    if cap > s {
                        let amt = (ks * (cap - s)).min(d2);
                        c.b -= amt;
                        s += amt;
                        c.wear = (f64::from(c.wear) + amt) as f32;
                    } else {
                        let amt = kd * (s - cap);
                        c.b += amt;
                        s -= amt;
                        c.deposit = (f64::from(c.deposit) + amt) as f32;
                    }
                    c.s = s;
                    // The still water body absorbs what reaches it.
                    c.d = if still { 0.0 } else { (d2 * keep) as f32 };
                }
            });
        }
    }

    /// Lays down what is still suspended, frees the transport buffers and returns the cells.
    pub(crate) fn into_settled_cells(self) -> Result<Vec<Cell>, BakeError> {
        let Self {
            mut cells,
            edges,
            scratch,
            s_next,
            ..
        } = self;
        drop(edges);
        drop(scratch);
        drop(s_next);
        if cells.iter().any(|c| {
            !((c.b + c.s) as f32).is_finite()
                || !c.d.is_finite()
                || !c.flow.is_finite()
                || !((f64::from(c.deposit) + c.s.max(0.0)) as f32).is_finite()
                || !((f64::from(c.wear) - c.s.min(0.0)) as f32).is_finite()
        }) {
            return Err(invalid("heights", "erosion result exceeds finite f32 range"));
        }
        for c in &mut cells {
            c.b += c.s;
            if c.s >= 0.0 {
                c.deposit = (f64::from(c.deposit) + c.s) as f32;
            } else {
                c.wear = (f64::from(c.wear) - c.s) as f32;
            }
            c.s = 0.0;
        }
        Ok(cells)
    }
}

/// Positive outflow through the four edges of cell `i`, m³/s.
fn outflow_sum(edges: &[[f32; 2]], i: usize, w: usize) -> f64 {
    let (x, z) = (i % w, i / w);
    let [right, down] = edges[i];
    let mut out = f64::from(right.max(0.0)) + f64::from(down.max(0.0));
    if x > 0 {
        out += f64::from((-edges[i - 1][0]).max(0.0));
    }
    if z > 0 {
        out += f64::from((-edges[i - w][1]).max(0.0));
    }
    out
}

/// Suspended sediment of cell `i` after one donor-cell transport step.
fn transported_sediment(
    cells: &[Cell],
    edges: &[[f32; 2]],
    i: usize,
    [w, hgt]: [usize; 2],
    dt: f64,
    area: f64,
) -> f64 {
    let (x, z) = (i % w, i / w);
    let own = cells[i];
    let own_v = f64::from(own.d) * area;
    let mut s = own.s;
    // Edges in a fixed order: left, up, right, down. A positive flux on the left or up edge
    // flows into this cell; a positive flux on the right or down edge flows out.
    let mut exchange = |q: f32, neighbor: usize, inward_positive: bool| {
        let into_self = (q > 0.0) == inward_positive;
        if q == 0.0 {
            return;
        }
        if into_self {
            let o = cells[neighbor];
            s += o.s * edge_fraction(q.abs(), dt, f64::from(o.d) * area);
        } else {
            s -= own.s * edge_fraction(q.abs(), dt, own_v);
        }
    };
    if x > 0 {
        exchange(edges[i - 1][0], i - 1, true);
    }
    if z > 0 {
        exchange(edges[i - w][1], i - w, true);
    }
    if x + 1 < w {
        exchange(edges[i][0], i + 1, false);
    }
    if z + 1 < hgt {
        exchange(edges[i][1], i + w, false);
    }
    s
}

/// `sin α` of the terrain at cell `i` from central differences (one-sided on the border).
fn slope_sine(cells: &[Cell], i: usize, size: [usize; 2], l: f64) -> f64 {
    let [gx, gz] = gradient(cells, i, size, l);
    let tan2 = gx * gx + gz * gz;
    (tan2 / (1.0 + tan2)).sqrt()
}

/// Sine of the bed slope along the water's direction at cell `i`: positive downstream, negative
/// where the water climbs, 0 where it stands.
fn flow_slope_sine(cells: &[Cell], edges: &[[f32; 2]], i: usize, size: [usize; 2], l: f64) -> f64 {
    let w = size[0];
    let left = if !i.is_multiple_of(w) {
        edges[i - 1][0]
    } else {
        0.0
    };
    let up = if i >= w { edges[i - w][1] } else { 0.0 };
    let qx = f64::from(left) + f64::from(edges[i][0]);
    let qz = f64::from(up) + f64::from(edges[i][1]);
    let q = (qx * qx + qz * qz).sqrt();
    if q <= 0.0 {
        return 0.0;
    }
    let [gx, gz] = gradient(cells, i, size, l);
    let fall = -(gx * qx + gz * qz) / q;
    fall / (1.0 + fall * fall).sqrt()
}

/// Height gradient `[d/dx, d/dz]` at cell `i` from central differences (one-sided on the border).
fn gradient(cells: &[Cell], i: usize, [w, hgt]: [usize; 2], l: f64) -> [f64; 2] {
    let (x, z) = (i % w, i / w);
    let b = |xx: usize, zz: usize| cells[zz * w + xx].b;
    let (x0, x1) = (x.saturating_sub(1), (x + 1).min(w - 1));
    let (z0, z1) = (z.saturating_sub(1), (z + 1).min(hgt - 1));
    [
        (b(x1, z) - b(x0, z)) / (((x1 - x0) as f64) * l),
        (b(x, z1) - b(x, z0)) / (((z1 - z0) as f64) * l),
    ]
}

/// State of one sample of the thermal pass.
#[derive(Clone, Copy, Debug, Default)]
struct TCell {
    h: f64,
    wear: f32,
    deposit: f32,
}

/// No move from this cell in this sweep.
const NO_MOVE: u8 = 4;

/// The four neighbor offsets in `thermal_erode`'s order: +x, -x, +z, -z.
const DIRS: [(i32, i32); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];

/// Anisotropic thermal erosion over `heights`, in place. Returns the three maps.
///
/// A malformed grid, a non-finite sample or a parameter that fails validation leaves `heights`
/// untouched and returns empty maps; use [`thermal_erode_aniso_checked`] to get the reason.
/// A result outside the finite `f32` range is refused the same way.
pub fn thermal_erode_aniso(heights: &mut [f32], n: u32, params: &AnisoThermalParams) -> ErosionMaps {
    let size = [n, n];
    let _span = tracing::info_span!(target: "regia_terrain", "terrain.thermal_erode_aniso", n).entered();
    if check_grid(heights, size).is_err() || check_aniso_params(params).is_err() {
        return ErosionMaps {
            size,
            flow: Vec::new(),
            deposit: Vec::new(),
            wear: Vec::new(),
        };
    }
    thermal_aniso_core(heights, size, params).unwrap_or_else(|_| empty_maps(size))
}

fn thermal_aniso_core(
    heights: &mut [f32],
    size: [u32; 2],
    p: &AnisoThermalParams,
) -> Result<ErosionMaps, BakeError> {
    let (w, hgt) = (size[0] as usize, size[1] as usize);
    let threads = worker_threads(p.threads, size);
    let talus = p.direction_talus();
    let amount = f64::from(p.amount);
    let mut cells: Vec<TCell> = heights
        .iter()
        .map(|h| TCell {
            h: f64::from(*h),
            ..TCell::default()
        })
        .collect();
    let mut moves: Vec<f64> = vec![0.0; w * hgt];
    let mut dirs: Vec<u8> = vec![NO_MOVE; w * hgt];
    for _ in 0..p.iterations {
        {
            let cells = &cells;
            par_rows2(threads, w, &mut moves, &mut dirs, |z0, amounts, dir_out| {
                for (k, (m, d)) in amounts.iter_mut().zip(dir_out.iter_mut()).enumerate() {
                    let i = z0 * w + k;
                    let (x, z) = (i % w, i / w);
                    *m = 0.0;
                    *d = NO_MOVE;
                    if x == 0 || z == 0 || x + 1 == w || z + 1 == hgt {
                        continue;
                    }
                    let h = cells[i].h;
                    let mut best = 0.0f64;
                    for (k_dir, (dx, dz)) in DIRS.iter().enumerate() {
                        let nx = (x as i64 + i64::from(*dx)) as usize;
                        let nz = (z as i64 + i64::from(*dz)) as usize;
                        let drop = h - cells[nz * w + nx].h;
                        let excess = drop - talus[k_dir];
                        if drop > 0.0 && excess > best {
                            best = excess;
                            *d = k_dir as u8;
                        }
                    }
                    if *d != NO_MOVE {
                        *m = best * 0.5 * amount;
                    }
                }
            });
        }
        if dirs.iter().all(|d| *d == NO_MOVE) {
            break;
        }
        {
            let (moves, dirs) = (&moves, &dirs);
            par_rows(threads, w, &mut cells, |z0, rows| {
                for (k, c) in rows.iter_mut().enumerate() {
                    let i = z0 * w + k;
                    let (x, z) = (i % w, i / w);
                    // Moves land in the row-major order of their source cell, as in
                    // `thermal_erode`: up, left, self, right, down.
                    let mut gained = 0.0f64;
                    if z > 0 && dirs[i - w] == 2 {
                        c.h += moves[i - w];
                        gained += moves[i - w];
                    }
                    if x > 0 && dirs[i - 1] == 0 {
                        c.h += moves[i - 1];
                        gained += moves[i - 1];
                    }
                    if dirs[i] != NO_MOVE {
                        c.h -= moves[i];
                        c.wear = (f64::from(c.wear) + moves[i]) as f32;
                    }
                    if x + 1 < w && dirs[i + 1] == 1 {
                        c.h += moves[i + 1];
                        gained += moves[i + 1];
                    }
                    if z + 1 < hgt && dirs[i + w] == 3 {
                        c.h += moves[i + w];
                        gained += moves[i + w];
                    }
                    if gained > 0.0 {
                        c.deposit = (f64::from(c.deposit) + gained) as f32;
                    }
                }
            });
        }
    }
    drop(moves);
    drop(dirs);
    if cells
        .iter()
        .any(|c| !(c.h as f32).is_finite() || !c.wear.is_finite() || !c.deposit.is_finite())
    {
        return Err(invalid("heights", "erosion result exceeds finite f32 range"));
    }
    for (h, c) in heights.iter_mut().zip(&cells) {
        *h = c.h as f32;
    }
    let deposit: Vec<f32> = cells.iter().map(|c| c.deposit).collect();
    let wear: Vec<f32> = cells.iter().map(|c| c.wear).collect();
    drop(cells);
    let flow = contributing_area(heights, [w, hgt]);
    Ok(ErosionMaps {
        size,
        flow,
        deposit,
        wear,
    })
}

/// Steepest-descent (four-neighbor) contributing area of each sample, in samples, counting the
/// sample itself. Ties between neighbors keep the first in `+x, -x, +z, -z` order; equal heights
/// are ordered by index, so the result is a pure function of the heights.
pub(crate) fn contributing_area(heights: &[f32], [w, hgt]: [usize; 2]) -> Vec<f32> {
    let mut order: Vec<u32> = (0..heights.len() as u32).collect();
    order.sort_unstable_by(|a, b| {
        heights[*b as usize]
            .total_cmp(&heights[*a as usize])
            .then(a.cmp(b))
    });
    let mut acc = vec![1.0f32; heights.len()];
    for i in order {
        let i = i as usize;
        let (x, z) = (i % w, i / w);
        let h = heights[i];
        let mut best = 0.0f32;
        let mut target = usize::MAX;
        for (dx, dz) in DIRS {
            let nx = x as i64 + i64::from(dx);
            let nz = z as i64 + i64::from(dz);
            if nx < 0 || nz < 0 || nx >= w as i64 || nz >= hgt as i64 {
                continue;
            }
            let j = nz as usize * w + nx as usize;
            let drop = h - heights[j];
            if drop > best {
                best = drop;
                target = j;
            }
        }
        if target != usize::MAX {
            acc[target] += acc[i];
        }
    }
    acc
}

pub(crate) fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn one_step_report(
    id: &'static str,
    seed: u64,
    size: [u32; 2],
    ms: u64,
    peak_bytes: u64,
) -> BakeReport {
    BakeReport {
        seed,
        resolution: size[0].max(size[1]),
        steps: vec![BakeStepReport {
            id,
            ms,
            peak_bytes,
            warnings: Vec::new(),
        }],
        totals: BakeTotals {
            steps: 1,
            ms,
            peak_bytes,
            warnings: Vec::new(),
        },
    }
}

pub(crate) fn refuse_over(estimate: u64, budget: u64) -> Result<(), BakeError> {
    if estimate > budget {
        return Err(BakeError::LimitExceeded {
            limit: "memory_bytes",
            estimate,
            budget,
        });
    }
    Ok(())
}

/// [`grid_erode`] with validation, the memory check and an R7 report (step id `grid_hydraulic`).
///
/// # Errors
/// [`BakeError::InvalidParams`] for a malformed grid or parameter, or
/// [`BakeError::LimitExceeded`] when [`grid_erosion_peak_bytes`] is above `budget`; in both
/// cases `heights` is unchanged. Invalid inputs and excess budgets are refused before working
/// buffers are allocated. A non-finite result is also refused before writing back any heights.
pub fn grid_erode_checked(
    heights: &mut [f32],
    size: [u32; 2],
    params: &GridErosionParams,
    seed: u64,
    budget: u64,
) -> Result<ErosionRun, BakeError> {
    check_grid(heights, size)?;
    check_grid_params(params)?;
    let estimate = grid_erosion_peak_bytes(size);
    refuse_over(estimate, budget)?;
    let _span =
        tracing::info_span!(target: "regia_terrain", "terrain.grid_erode", cols = size[0], rows = size[1])
            .entered();
    let started = Instant::now();
    let maps = grid_erode_core(heights, size, params, seed)?;
    let report = one_step_report("grid_hydraulic", seed, size, elapsed_ms(started), estimate);
    Ok(ErosionRun { maps, report })
}

/// [`thermal_erode_aniso`] with validation, the memory check and an R7 report (step id
/// `thermal_aniso`). The report's seed is 0: the pass draws no random numbers.
///
/// # Errors
/// [`BakeError::InvalidParams`] for a malformed grid or parameter, or
/// [`BakeError::LimitExceeded`] when [`thermal_aniso_peak_bytes`] is above `budget`; in both
/// cases `heights` is unchanged. Invalid inputs and excess budgets are refused before working
/// buffers are allocated. A non-finite result is also refused before writing back any heights.
pub fn thermal_erode_aniso_checked(
    heights: &mut [f32],
    size: [u32; 2],
    params: &AnisoThermalParams,
    budget: u64,
) -> Result<ErosionRun, BakeError> {
    check_grid(heights, size)?;
    check_aniso_params(params)?;
    let estimate = thermal_aniso_peak_bytes(size);
    refuse_over(estimate, budget)?;
    let _span = tracing::info_span!(target: "regia_terrain", "terrain.thermal_erode_aniso", cols = size[0], rows = size[1]).entered();
    let started = Instant::now();
    let maps = thermal_aniso_core(heights, size, params)?;
    let report = one_step_report("thermal_aniso", 0, size, elapsed_ms(started), estimate);
    Ok(ErosionRun { maps, report })
}

/// How map values become mask intensities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaskCurve {
    /// `value / scale`.
    Linear,
    /// `sqrt(value / scale)`.
    Sqrt,
    /// `(value / scale)²`, emphasizing concentrated flow over diffuse sheet water.
    Square,
}

/// A map quantized for a mask asset.
#[derive(Clone, Debug, PartialEq)]
pub struct QuantizedMask {
    /// `[width, height]` in pixels: the map's size, halved until neither side is above
    /// [`MASK_MAX_SIDE`].
    pub size: [u32; 2],
    /// The value that maps to full intensity (the map's largest value; 0 for an empty map).
    pub scale: f32,
    /// Row-major 16-bit intensities.
    pub samples: Vec<u16>,
}

/// Halves a node-aligned `[w, h]` grid to `[(w + 1) / 2, (h + 1) / 2]` samples with a `[1, 2, 1]`
/// tent centered on every second input sample. Odd-sized grids retain both endpoint positions.
fn halve(values: &[f32], [w, h]: [usize; 2]) -> (Vec<f32>, [usize; 2]) {
    let (mw, mh) = (w.div_ceil(2), h.div_ceil(2));
    let at = |x: usize, z: usize| f64::from(values[z * w + x]);
    let mut out = Vec::with_capacity(mw * mh);
    for zo in 0..mh {
        for xo in 0..mw {
            let (x, z) = (xo * 2, zo * 2);
            let mut sum = 0.0f64;
            let mut weight = 0.0f64;
            for (dz, wz) in [(-1i64, 1.0f64), (0, 2.0), (1, 1.0)] {
                for (dx, wx) in [(-1i64, 1.0f64), (0, 2.0), (1, 1.0)] {
                    let (sx, sz) = (x as i64 + dx, z as i64 + dz);
                    if sx < 0 || sz < 0 || sx >= w as i64 || sz >= h as i64 {
                        continue;
                    }
                    let k = wx * wz;
                    sum += at(sx as usize, sz as usize) * k;
                    weight += k;
                }
            }
            out.push((sum / weight) as f32);
        }
    }
    (out, [mw, mh])
}

/// Quantizes `values` (a row-major `[cols, rows]` map) to 16-bit mask intensities. Negative
/// values read as 0. Maps with a side above [`MASK_MAX_SIDE`] are halved (tent filter) until they
/// fit.
///
/// # Errors
/// [`BakeError::InvalidParams`] when a side is 0 or `values.len() != cols × rows`.
pub fn quantize_mask(values: &[f32], size: [u32; 2], curve: MaskCurve) -> Result<QuantizedMask, BakeError> {
    quantize_mask_with_scale(values, size, curve, None)
}

/// [`quantize_mask`] with the value that reads as full intensity given by `scale` instead of taken
/// from the largest value, so masks of separate runs compare directly. Values above `scale` clamp.
///
/// # Errors
/// [`BakeError::InvalidParams`] as [`quantize_mask`], or when `scale` is not finite and positive.
pub fn quantize_mask_with_scale(
    values: &[f32],
    size: [u32; 2],
    curve: MaskCurve,
    scale: Option<f32>,
) -> Result<QuantizedMask, BakeError> {
    if scale.is_some_and(|s| !s.is_finite() || s <= 0.0) {
        return Err(invalid("scale", "must be finite and above 0"));
    }
    if size[0] == 0 || size[1] == 0 || values.len() as u64 != u64::from(size[0]) * u64::from(size[1]) {
        return Err(invalid("map", "length is not cols × rows"));
    }
    let mut dims = [size[0] as usize, size[1] as usize];
    let mut owned: Option<Vec<f32>> = None;
    while dims[0].max(dims[1]) > MASK_MAX_SIDE as usize {
        let (next, m) = halve(owned.as_deref().unwrap_or(values), dims);
        owned = Some(next);
        dims = m;
    }
    let src = owned.as_deref().unwrap_or(values);
    let scale = scale.unwrap_or_else(|| {
        src.iter()
            .fold(0.0f32, |acc, v| if v.is_finite() && *v > acc { *v } else { acc })
    });
    let samples = src
        .iter()
        .map(|v| {
            if scale <= 0.0 || !v.is_finite() || *v <= 0.0 {
                return 0u16;
            }
            let t = (f64::from(*v) / f64::from(scale)).min(1.0);
            let t = match curve {
                MaskCurve::Linear => t,
                MaskCurve::Sqrt => t.sqrt(),
                MaskCurve::Square => t * t,
            };
            (t * 65_535.0 + 0.5) as u16
        })
        .collect();
    Ok(QuantizedMask {
        size: [dims[0] as u32, dims[1] as u32],
        scale,
        samples,
    })
}

impl QuantizedMask {
    /// A 16-bit grayscale PNG without timestamps or text chunks, the mask asset format
    /// `MaskImage::from_png` reads (a 16-bit sample reads back as `sample / 65535`).
    ///
    /// # Errors
    /// [`BakeError::InvalidParams`] with the encoder's message when the PNG encoder fails.
    pub fn encode_png(&self) -> Result<Vec<u8>, BakeError> {
        let mut raw = Vec::with_capacity(self.samples.len() * 2);
        for s in &self.samples {
            raw.extend_from_slice(&s.to_be_bytes());
        }
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, self.size[0], self.size[1]);
            encoder.set_color(png::ColorType::Grayscale);
            encoder.set_depth(png::BitDepth::Sixteen);
            let mut writer = encoder
                .write_header()
                .map_err(|e| invalid("png", e.to_string()))?;
            writer
                .write_image_data(&raw)
                .map_err(|e| invalid("png", e.to_string()))?;
            writer.finish().map_err(|e| invalid("png", e.to_string()))?;
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    // A wrong fixture panics; the assertions are the check.
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::generate::{synthetic_mountains, thermal_erode};

    fn volume(h: &[f32]) -> f64 {
        h.iter().map(|v| f64::from(*v)).sum()
    }

    fn mountains(n: u32) -> Vec<f32> {
        synthetic_mountains(n, 256.0, 60.0, 0x5eed_0001)
    }

    fn quick_grid() -> GridErosionParams {
        GridErosionParams {
            iterations: 60,
            ..GridErosionParams::default()
        }
    }

    fn bytes(h: &[f32], m: &ErosionMaps) -> Vec<u8> {
        let mut out = Vec::new();
        for v in h.iter().chain(&m.flow).chain(&m.deposit).chain(&m.wear) {
            out.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        out
    }

    /// Relative volume tolerance for an `f32` write-back: one `f32` rounding per sample.
    fn rounding_bound(h: &[f32]) -> f64 {
        let peak = h.iter().fold(0.0f64, |a, v| a.max(f64::from(v.abs())));
        peak * f64::from(f32::EPSILON) * h.len() as f64
    }

    #[test]
    fn grid_erosion_conserves_volume_up_to_rounding() {
        let n = 65;
        let mut h = mountains(n);
        let before = volume(&h);
        let maps = grid_erode(&mut h, n, &quick_grid(), 7);
        let after = volume(&h);
        assert!(
            (after - before).abs() <= rounding_bound(&h),
            "before {before} after {after}"
        );
        let worn: f64 = maps.wear.iter().map(|v| f64::from(*v)).sum();
        let laid: f64 = maps.deposit.iter().map(|v| f64::from(*v)).sum();
        assert!(worn > 0.0, "the pass must erode something");
        assert!(
            ((worn - laid) / worn).abs() < 1.0e-3,
            "wear {worn} deposit {laid}"
        );
    }

    #[test]
    fn grid_erosion_twice_gives_identical_bytes() {
        let n = 65;
        let (mut a, mut b) = (mountains(n), mountains(n));
        let ma = grid_erode(&mut a, n, &quick_grid(), 11);
        let mb = grid_erode(&mut b, n, &quick_grid(), 11);
        assert_eq!(bytes(&a, &ma), bytes(&b, &mb));
    }

    #[test]
    fn grid_erosion_does_not_depend_on_thread_count() {
        let n = 160;
        let base = mountains(n);
        let mut runs = Vec::new();
        for threads in [1u32, 2, 3, 7] {
            let mut h = base.clone();
            let p = GridErosionParams {
                iterations: 20,
                threads,
                ..GridErosionParams::default()
            };
            let m = grid_erode(&mut h, n, &p, 3);
            runs.push(bytes(&h, &m));
        }
        for r in &runs[1..] {
            assert!(r == &runs[0], "a thread count changed the output bytes");
        }
    }

    #[test]
    fn thermal_aniso_does_not_depend_on_thread_count() {
        let n = 160;
        let base = mountains(n);
        let mut runs = Vec::new();
        for threads in [1u32, 2, 5] {
            let mut h = base.clone();
            let p = AnisoThermalParams {
                dip: [0.6, 0.8],
                talus_dip: 0.2,
                talus_scarp: 1.5,
                amount: 0.5,
                iterations: 30,
                threads,
            };
            let m = thermal_erode_aniso(&mut h, n, &p);
            runs.push(bytes(&h, &m));
        }
        for r in &runs[1..] {
            assert!(r == &runs[0], "a thread count changed the output bytes");
        }
    }

    #[test]
    fn isotropic_aniso_matches_thermal_erode() {
        let n = 65;
        let mut a = mountains(n);
        let mut b = a.clone();
        thermal_erode(&mut a, n, 0.4, 0.5, 40);
        thermal_erode_aniso(&mut b, n, &AnisoThermalParams::isotropic(0.4, 0.5, 40));
        let worst = a
            .iter()
            .zip(&b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f32, f32::max);
        let peak = a.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(worst <= peak * f32::EPSILON * 4.0, "worst {worst}");
    }

    /// Height-weighted mean x of a grid.
    fn centroid_x(h: &[f32], n: u32) -> f64 {
        let (mut sum, mut weight) = (0.0f64, 0.0f64);
        for (i, v) in h.iter().enumerate() {
            sum += f64::from(*v) * (i % n as usize) as f64;
            weight += f64::from(*v);
        }
        sum / weight
    }

    #[test]
    fn thermal_aniso_conserves_volume_and_sheds_down_dip() {
        // A symmetric ridge along z with 2 m per cell flanks. With the dip toward +x the +x face
        // slides at talus 0.3 and the -x face holds at talus 3, so material moves toward +x.
        let n = 41u32;
        let ridge: Vec<f32> = (0..n * n)
            .map(|i| {
                let x = (i % n) as f32;
                (20.0 - (x - 20.0).abs()) * 2.0
            })
            .collect();
        let start = centroid_x(&ridge, n);
        for (dip, sign) in [([1.0f32, 0.0f32], 1.0f64), ([-1.0, 0.0], -1.0)] {
            let mut h = ridge.clone();
            let p = AnisoThermalParams {
                dip,
                talus_dip: 0.3,
                talus_scarp: 3.0,
                amount: 0.5,
                iterations: 60,
                threads: 1,
            };
            let maps = thermal_erode_aniso(&mut h, n, &p);
            assert!((volume(&h) - volume(&ridge)).abs() <= rounding_bound(&h));
            let shift = (centroid_x(&h, n) - start) * sign;
            assert!(shift > 0.1, "dip {dip:?} shift {shift}");
            assert!(maps.wear.iter().any(|v| *v > 0.0));
        }
    }

    /// A V valley along z that falls toward +z: rain gathers in the axis and runs down it.
    fn valley(n: u32) -> Vec<f32> {
        let c = (n / 2) as f32;
        (0..n * n)
            .map(|i| {
                let (x, z) = ((i % n) as f32, (i / n) as f32);
                (x - c).abs() * 0.5 + (n as f32 - 1.0 - z) * 0.1
            })
            .collect()
    }

    #[test]
    fn flow_follows_the_valley_axis() {
        let n = 65u32;
        let mut h = valley(n);
        let maps = grid_erode(&mut h, n, &quick_grid(), 5);
        let c = (n / 2) as usize;
        let nu = n as usize;
        let (mut axis, mut flank) = (0.0f64, 0.0f64);
        for z in 8..nu - 8 {
            axis += f64::from(maps.flow[z * nu + c]);
            for x in [4, 8, nu - 9, nu - 5] {
                flank += f64::from(maps.flow[z * nu + x]) * 0.25;
            }
        }
        assert!(axis > flank * 5.0, "axis {axis} flank {flank}");
    }

    #[test]
    #[ignore = "reference mask hash is pending"]
    fn flow_mask_matches_reference_hash() {
        let n = 65u32;
        let mut h = valley(n);
        let maps = grid_erode(&mut h, n, &quick_grid(), 5);
        let q = quantize_mask(&maps.flow, [n, n], ErosionMap::Flow.curve()).unwrap();
        let mut raw = Vec::new();
        for s in &q.samples {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let hash = blake3::hash(&raw).to_hex().to_string();
        assert_eq!(hash, VALLEY_FLOW_HASH, "valley flow mask changed");
    }

    /// blake3 of the valley fixture's quantized flow mask (little-endian u16 samples).
    const VALLEY_FLOW_HASH: &str = "unset";

    #[test]
    fn flow_mask_curve_preserves_concentrated_water_contrast() {
        let q = quantize_mask(&[0.0, 1.0, 2.0, 4.0], [4, 1], ErosionMap::Flow.curve()).unwrap();
        assert_eq!(q.scale, 4.0);
        assert_eq!(q.samples, [0, 4096, 16384, 65535]);
    }

    #[test]
    fn malformed_input_is_refused_without_touching_the_grid() {
        let mut h = vec![1.0f32; 10];
        let m = grid_erode(&mut h, 4, &quick_grid(), 1);
        assert!(m.flow.is_empty());
        assert_eq!(h, vec![1.0f32; 10]);
        let mut h = mountains(16);
        let keep = h.clone();
        let bad = GridErosionParams {
            dt: f32::NAN,
            ..quick_grid()
        };
        assert!(grid_erode_checked(&mut h, [16, 16], &bad, 1, u64::MAX).is_err());
        let bad = AnisoThermalParams {
            talus_dip: f32::INFINITY,
            ..AnisoThermalParams::isotropic(0.5, 0.5, 4)
        };
        assert!(thermal_erode_aniso_checked(&mut h, [16, 16], &bad, u64::MAX).is_err());
        assert_eq!(h, keep);
    }

    #[test]
    fn over_budget_is_refused_before_running() {
        let mut h = mountains(64);
        let keep = h.clone();
        let err = grid_erode_checked(&mut h, [64, 64], &quick_grid(), 1, 1024).unwrap_err();
        assert!(matches!(err, BakeError::LimitExceeded { .. }));
        let err = thermal_erode_aniso_checked(
            &mut h,
            [64, 64],
            &AnisoThermalParams::isotropic(0.5, 0.5, 4),
            1024,
        )
        .unwrap_err();
        assert!(matches!(err, BakeError::LimitExceeded { .. }));
        assert_eq!(h, keep);
    }

    #[test]
    fn masks_halve_past_the_mask_cap_and_encode() {
        let n = 33u32;
        let values: Vec<f32> = (0..n * n).map(|i| (i % n) as f32).collect();
        let q = quantize_mask(&values, [n, n], MaskCurve::Linear).unwrap();
        assert_eq!(q.size, [33, 33]);
        assert_eq!(q.scale, 32.0);
        assert_eq!(q.samples[32], 65_535);
        let (half, m) = halve(&values, [33, 33]);
        assert_eq!(m, [17, 17]);
        // The tent weights renormalize at the edge: (0·2 + 1·1) / 3. Inside: (1 + 2·2 + 3) / 4.
        assert!((half[0] - 1.0 / 3.0).abs() < 1e-6, "{}", half[0]);
        assert_eq!(half[1], 2.0);
        let png = q.encode_png().unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let reader = decoder.read_info().unwrap();
        let info = reader.info();
        assert_eq!((info.width, info.height), (33, 33));
        assert_eq!(info.bit_depth, png::BitDepth::Sixteen);
    }

    #[test]
    fn rectangular_grids_conserve_volume_and_ignore_thread_count() {
        let (cols, rows) = (150usize, 131usize);
        let base: Vec<f32> = (0..cols * rows)
            .map(|i| {
                let (x, z) = ((i % cols) as f32, (i / cols) as f32);
                40.0 - (x - 75.0).abs() * 0.3 + z * 0.05 + ((i * 7919) % 13) as f32 * 0.01
            })
            .collect();
        let before: f64 = base.iter().map(|v| f64::from(*v)).sum();
        let run = |threads: u32| {
            let mut h = base.clone();
            let p = GridErosionParams {
                iterations: 20,
                threads,
                ..quick_grid()
            };
            let maps = grid_erode_checked(&mut h, [cols as u32, rows as u32], &p, 9, u64::MAX)
                .unwrap()
                .maps;
            (h, maps)
        };
        let (h1, m1) = run(1);
        let (h3, m3) = run(3);
        assert_eq!(h1, h3);
        assert_eq!(m1, m3);
        assert_eq!(m1.size, [cols as u32, rows as u32]);
        let after: f64 = h1.iter().map(|v| f64::from(*v)).sum();
        assert!(
            (after - before).abs() < before.abs() * 1e-5,
            "{before} vs {after}"
        );
        let mut h = base.clone();
        let p = AnisoThermalParams {
            threads: 3,
            ..AnisoThermalParams::isotropic(0.2, 0.5, 10)
        };
        let t3 = thermal_erode_aniso_checked(&mut h, [cols as u32, rows as u32], &p, u64::MAX).unwrap();
        let mut h1t = base.clone();
        let p1 = AnisoThermalParams { threads: 1, ..p };
        let t1 = thermal_erode_aniso_checked(&mut h1t, [cols as u32, rows as u32], &p1, u64::MAX).unwrap();
        assert_eq!(h, h1t);
        assert_eq!(t1.maps, t3.maps);
        let q = quantize_mask(&vec![1.0; 5000 * 3], [5000, 3], MaskCurve::Linear).unwrap();
        assert_eq!(q.size, [2500, 2]);
    }

    #[test]
    fn non_finite_results_are_refused_without_changing_heights() {
        let mut h: Vec<f32> = (0..25).map(|i| i as f32).collect();
        let original = h.clone();
        let extreme = GridErosionParams {
            iterations: 2,
            dt: f32::MAX,
            pipe_area: f32::MAX,
            rain: f32::MAX,
            rain_jitter: 0.0,
            ..GridErosionParams::default()
        };
        assert!(grid_erode_checked(&mut h, [5, 5], &extreme, 1, u64::MAX).is_err());
        assert_eq!(h, original);

        let mut h = vec![f32::MAX; 25];
        h[12] = 0.0;
        let original = h.clone();
        assert!(
            thermal_erode_aniso_checked(
                &mut h,
                [5, 5],
                &AnisoThermalParams::isotropic(0.0, 1.0, 1),
                u64::MAX,
            )
            .is_err()
        );
        assert_eq!(h, original);
    }

    #[test]
    fn memory_estimates_saturate_instead_of_wrapping() {
        assert_eq!(grid_erosion_peak_bytes([u32::MAX; 2]), u64::MAX);
        assert_eq!(thermal_aniso_peak_bytes([u32::MAX; 2]), u64::MAX);
    }

    #[test]
    fn direction_talus_blends_between_dip_and_scarp() {
        let p = AnisoThermalParams {
            dip: [0.0, -2.0],
            talus_dip: 0.5,
            talus_scarp: 2.5,
            amount: 0.5,
            iterations: 1,
            threads: 1,
        };
        assert_eq!(p.direction_talus(), [1.5, 1.5, 2.5, 0.5]);
        let iso = AnisoThermalParams::isotropic(0.7, 0.5, 1);
        let t = iso.direction_talus();
        assert!(t.iter().all(|v| *v == f64::from(0.7f32)));
    }
}
