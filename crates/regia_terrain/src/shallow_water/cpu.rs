// SPDX-License-Identifier: MPL-2.0
//! CPU reference of the shallow-water step (spec 148 § 3). `shallow_water.wgsl` runs the same operations in the
//! same order; a change here belongs there too.

use super::coupling::{
    CouplingParams, LEDGER_BORDERS, LEDGER_MOVED, LEDGER_SEA, LEDGER_SLOTS, LEDGER_SOAK, LEDGER_SOURCES,
};
use super::{
    COURANT, DRY_DEPTH, FLUX_WEIGHT, GRAVITY, Ground, MAX_FRAME_SECONDS, OPEN_SLOPE_WEIGHT, ShallowBorder,
    ShallowBudget, ShallowDisc, ShallowSea, ShallowSourceKind, ShallowSurface, ShallowWaterConfig,
    ShallowWaterError, ShallowWaterStats, ShallowWindow, SubstepPlan, entry_level, shifted_index,
};
use crate::SwashBedSource;

/// The shallow-water solver on the CPU: the reference that the compute solver is tested against.
///
/// Visual only, like the rest of [this module](super): not for lockstep or replicated state.
pub struct ShallowWaterSim {
    config: ShallowWaterConfig,
    sediment: Option<super::SedimentSim>,
    ground: Ground,
    /// Ground, depth, u, v.
    cells: Vec<[f32; 4]>,
    /// Outflow to −X, +X, −Z, +Z (m²/s). A slot on the window's border is signed: negative is inflow.
    flux: Vec<[f32; 4]>,
    next_flux: Vec<[f32; 4]>,
    stats: ShallowWaterStats,
    sea: Option<ShallowSea>,
    discs: Vec<ShallowDisc>,
    /// The ground below the coupled sea has been filled.
    sea_filled: bool,
    /// Depth changes since `start`, summed over the cells (m).
    ledger: [f64; LEDGER_SLOTS],
    /// Summed depth when the ledger was cleared (m).
    start: f64,
}

/// Values that are the same for every cell of a step.
struct Step<'a> {
    coupling: &'a CouplingParams,
    dt: f32,
    cell: f32,
    /// `g n²`.
    drag: f32,
    /// Deepest water whose waves this step can carry.
    depth_cap: f32,
    /// Fastest flow this step can carry.
    speed_cap: f32,
}

impl Step<'_> {
    /// Semi-implicit Manning friction on a flow over water of depth `h`.
    fn friction(&self, q: f32, h: f32) -> f32 {
        let speed = q.abs() / h;
        q / (1.0 + self.dt * self.drag * speed / (h * h.cbrt()))
    }

    /// New flow from cell `a` to cell `b` (positive that way) and whether the stability limit held it.
    /// `old` has the old flows of the previous, this and the next face on the axis, `at` is the position of the
    /// face from the first cell's center.
    fn face(&self, a: [f32; 4], b: [f32; 4], old: [f32; 3], axis: usize, at: [f32; 2]) -> (f32, bool) {
        let [before, own, after] = old;
        let rise = b[0] - a[0];
        let h = (a[1] - rise.max(0.0)).max(b[1] - (-rise).max(0.0));
        if h <= DRY_DEPTH {
            return (0.0, false);
        }
        let head = (a[0] - b[0]) + (a[1] - b[1]);
        let blended = FLUX_WEIGHT * own + (1.0 - FLUX_WEIGHT) * 0.5 * (before + after);
        let pushed = blended + self.dt * GRAVITY * h.min(self.depth_cap) * head / self.cell;
        let surface = (a[0] + a[1]).max(b[0] + b[1]);
        let q = self.coupling.push(self.friction(pushed, h), axis, at, surface, h);
        let limit = h * self.speed_cap;
        (q.clamp(-limit, limit), h > self.depth_cap || q.abs() > limit)
    }

    /// Outward flow between the border cell `edge` and a sea with this level and outward velocity: the sea's own
    /// flow, corrected by the wave that leaves the window (Flather 1976).
    fn sea_border(&self, edge: [f32; 4], [level, outward]: [f32; 2]) -> f32 {
        let outside = (level - edge[0]).max(0.0);
        let h = edge[1].max(outside);
        if h <= DRY_DEPTH {
            return 0.0;
        }
        let limit = h * self.speed_cap;
        let q = outward * h + (GRAVITY * h.min(self.depth_cap)).sqrt() * (edge[1] - outside);
        q.clamp(-limit, limit)
    }

    /// Outward flow through the window's border at `edge`, whose neighbor inside is `inner`. `own` and
    /// `inside` are the old outward flows of the border and of the face one cell in.
    fn border(
        &self,
        rule: ShallowBorder,
        datum: f32,
        edge: [f32; 4],
        inner: [f32; 4],
        own: f32,
        inside: f32,
    ) -> f32 {
        match rule {
            ShallowBorder::Closed => 0.0,
            ShallowBorder::Open => {
                let h = edge[1];
                if h <= DRY_DEPTH {
                    return 0.0;
                }
                let depth = h.min(self.depth_cap);
                let carried =
                    own + ((GRAVITY * depth).sqrt() * self.dt / self.cell).min(1.0) * (inside - own);
                let head = (inner[0] - edge[0]) + (inner[1] - edge[1]);
                let driven = self.friction(own + self.dt * GRAVITY * depth * head / self.cell, h);
                let q = (1.0 - OPEN_SLOPE_WEIGHT) * carried + OPEN_SLOPE_WEIGHT * driven;
                q.clamp(0.0, h * self.speed_cap)
            }
            ShallowBorder::Level(level) => {
                let outside = (level - datum - edge[0]).max(0.0);
                let h = edge[1].max(outside);
                if h <= DRY_DEPTH {
                    return 0.0;
                }
                let limit = h * self.speed_cap;
                let q = (GRAVITY * h.min(self.depth_cap)).sqrt() * (edge[1] - outside);
                q.clamp(-limit, limit)
            }
        }
    }
}

impl ShallowWaterSim {
    /// A window around `center` (world X and Z) over `bed`, at rest.
    ///
    /// # Errors
    /// [`ShallowWaterError::Config`] when a setting is out of range.
    pub fn new(
        config: ShallowWaterConfig,
        center: [f32; 2],
        bed: &dyn SwashBedSource,
    ) -> Result<Self, ShallowWaterError> {
        config.validate()?;
        let ground = Ground::new(center, &config, bed);
        let cells: Vec<[f32; 4]> = (0..ground.cells.len())
            .map(|at| {
                [
                    ground.cells[at][0],
                    ground.rest_depth(at, config.rest_level),
                    0.0,
                    0.0,
                ]
            })
            .collect();
        let flux = vec![[0.0; 4]; cells.len()];
        let sediment = config
            .sediment
            .enabled
            .then(|| super::SedimentSim::new(ground.window, config.sediment.clone(), bed))
            .transpose()?;
        let mut sim = Self {
            sediment,
            config,
            ground,
            cells,
            next_flux: flux.clone(),
            flux,
            stats: ShallowWaterStats::default(),
            sea: None,
            discs: Vec::new(),
            sea_filled: false,
            ledger: [0.0; LEDGER_SLOTS],
            start: 0.0,
        };
        sim.restart_budget();
        Ok(sim)
    }

    /// Position of the window.
    #[must_use]
    pub fn window(&self) -> ShallowWindow {
        self.ground.window
    }

    /// Ground above the datum, depth, and velocity along X and Z of every cell, row by row along +Z.
    #[must_use]
    pub fn cells(&self) -> &[[f32; 4]] {
        &self.cells
    }

    /// The visual sediment layer when its switch is on.
    #[must_use]
    pub fn sediment(&self) -> Option<&super::SedimentLayer> {
        self.sediment.as_ref().map(super::SedimentSim::layer)
    }

    /// Outflow of every cell to −X, +X, −Z and +Z (m²/s). A negative slot on the window's border is inflow.
    #[must_use]
    pub fn fluxes(&self) -> &[[f32; 4]] {
        &self.flux
    }

    /// Counters since the start.
    #[must_use]
    pub fn stats(&self) -> ShallowWaterStats {
        self.stats
    }

    /// Water in the window (m³).
    #[must_use]
    pub fn volume(&self) -> f64 {
        self.stored() * self.area()
    }

    fn area(&self) -> f64 {
        f64::from(self.config.cell_size) * f64::from(self.config.cell_size)
    }

    fn stored(&self) -> f64 {
        self.cells.iter().map(|cell| f64::from(cell[1])).sum()
    }

    /// Where the water came from and went since the depths were last set.
    #[must_use]
    pub fn budget(&self) -> ShallowBudget {
        ShallowBudget::from_ledger(self.start, self.stored(), self.ledger, self.area())
    }

    fn restart_budget(&mut self) {
        self.ledger = [0.0; LEDGER_SLOTS];
        self.start = self.stored();
        self.measure();
    }

    /// The water as the visual query and the wetness read it.
    #[must_use]
    pub fn surface(&self) -> ShallowSurface {
        ShallowSurface {
            window: self.ground.window,
            cells: self.cells.clone(),
            tick: 0,
        }
    }

    /// Sets the sea around the window, or takes it away. When the sea is coupled, the next frame after it first
    /// appears fills the ground below its level.
    pub fn set_sea(&mut self, sea: Option<ShallowSea>) {
        self.sea = sea;
    }

    /// Sets the bodies that push the water, at most [`super::MAX_DISCS`].
    pub fn set_discs(&mut self, discs: &[ShallowDisc]) {
        self.discs = discs.to_vec();
    }

    /// Reads the ground again inside `bounds` (world `[min_x, min_z, max_x, max_z]`), or everywhere. The water
    /// keeps its volume. Returns the number of cells in the rectangle that changed.
    pub fn refresh(&mut self, bed: &dyn SwashBedSource, bounds: Option<[f32; 4]>) -> u32 {
        let changed = self.ground.refresh(&self.config, bed, bounds);
        if let Some(sediment) = &mut self.sediment {
            sediment.ground.dig(self.ground.dig.take());
            if let Some(rect) = self.ground.sampled {
                sediment
                    .ground
                    .sample(self.ground.window, &self.config.sediment, bed, rect);
            }
        }
        let Some([x0, z0, x1, z1]) = changed else {
            return 0;
        };
        for z in z0..z1 {
            for x in x0..x1 {
                let at = (z * self.config.size + x) as usize;
                self.cells[at][0] = self.ground.cells[at][0];
            }
        }
        let edited = (x1 - x0) * (z1 - z0);
        self.stats.edited_cells += u64::from(edited);
        edited
    }

    /// Sets every depth from its cell index and stops all flow. Negative and non-finite depths count as 0.
    pub fn set_depths(&mut self, depth: impl Fn(u32, u32) -> f32) {
        let size = self.config.size as usize;
        for (at, cell) in self.cells.iter_mut().enumerate() {
            let d = depth((at % size) as u32, (at / size) as u32);
            *cell = [cell[0], if d.is_finite() { d.max(0.0) } else { 0.0 }, 0.0, 0.0];
        }
        self.flux.fill([0.0; 4]);
        self.restart_budget();
    }

    /// Adds a source ([`ShallowWaterConfig::add_source`]).
    ///
    /// # Errors
    /// [`ShallowWaterError::Config`] for a bad value or too many sources.
    pub fn add_source(
        &mut self,
        kind: ShallowSourceKind,
        center: [f32; 2],
        radius: f32,
        rate: f32,
    ) -> Result<u32, ShallowWaterError> {
        self.config.add_source(kind, center, radius, rate)
    }

    /// Removes every source.
    pub fn clear_sources(&mut self) {
        self.config.sources.clear();
    }

    /// Moves the window to `center` in whole jumps, and reads the whole bed again when `resample` is set.
    /// Cells inside both windows keep their water and flow. Returns whether anything changed.
    pub fn follow(&mut self, center: [f32; 2], bed: &dyn SwashBedSource, resample: bool) -> bool {
        let Some(shift) = self.ground.follow(center, &self.config, bed, resample) else {
            return false;
        };
        let size = self.config.size;
        if let Some(sediment) = &mut self.sediment {
            sediment.follow(self.ground.window, shift, bed);
        }
        let level = entry_level(&self.config, self.sea.as_ref());
        let before = self.stored();
        let (cells, flux) = (self.cells.clone(), self.flux.clone());
        for z in 0..size {
            for x in 0..size {
                let at = (z * size + x) as usize;
                let ground = self.ground.cells[at][0];
                match shifted_index(x, z, shift, size) {
                    Some(from) => {
                        self.cells[at] = [ground, cells[from][1], cells[from][2], cells[from][3]];
                        self.flux[at] = flux[from];
                    }
                    None => {
                        let depth = self.ground.rest_depth(at, level);
                        self.cells[at] = [ground, depth, 0.0, 0.0];
                        self.flux[at] = [0.0; 4];
                    }
                }
            }
        }
        self.ledger[LEDGER_MOVED] += self.stored() - before;
        self.measure();
        true
    }

    /// Advances by a frame, split into substeps by the stability limit.
    pub fn advance(&mut self, frame_seconds: f32) -> SubstepPlan {
        let mut deepest = self.stats.max_depth;
        if let Some(sea) = self.sea.as_ref().filter(|_| self.config.coupling.sea) {
            deepest = deepest.max(self.ground.deepest(sea.highest()));
        }
        let plan = self.config.plan(frame_seconds, deepest);
        self.stats.capped_frames += u64::from(plan.capped);
        self.stats.substeps = plan.substeps;
        if plan.substeps > 0 {
            let sea = self.config.coupling.sea && self.sea.is_some();
            let filled = std::mem::replace(&mut self.sea_filled, sea);
            let fill = sea && !filled;
            let coupling = self.coupling_params([frame_seconds.min(MAX_FRAME_SECONDS), plan.dt], fill);
            self.couple(&coupling);
            for _ in 0..plan.substeps {
                self.substep(plan.dt, &coupling);
            }
        }
        plan
    }

    fn coupling_params(&self, times: [f32; 2], fill: bool) -> CouplingParams {
        let sea = self.sea.as_ref();
        CouplingParams::new(&self.config, &self.ground.window, sea, &self.discs, times, fill)
    }

    /// Seepage and the sea's strip, once a frame.
    fn couple(&mut self, coupling: &CouplingParams) {
        let size = self.config.size;
        for z in 0..size {
            for x in 0..size {
                let at = (z * size + x) as usize;
                let [ground, depth, ..] = self.cells[at];
                let seeped = coupling.seep(ground, depth, self.ground.cells[at][1]);
                let blended = coupling.blend_sea(x, z, size, ground, seeped);
                self.ledger[LEDGER_SOAK] += f64::from(seeped - depth);
                self.ledger[LEDGER_SEA] += f64::from(blended - seeped);
                self.cells[at][1] = blended;
            }
        }
    }

    /// One substep of `dt` seconds. Seepage and the sea's strip run once a frame, in [`Self::advance`].
    pub fn step(&mut self, dt: f32) {
        if dt.is_finite() && dt > 0.0 {
            let coupling = self.coupling_params([0.0, dt], false);
            self.substep(dt, &coupling);
        }
    }

    fn substep(&mut self, dt: f32, coupling: &CouplingParams) {
        let speed_cap = COURANT * self.config.cell_size / dt;
        let step = Step {
            coupling,
            dt,
            cell: self.config.cell_size,
            drag: GRAVITY * self.config.manning * self.config.manning,
            depth_cap: speed_cap * speed_cap / GRAVITY,
            speed_cap,
        };
        let limited = self.flux_pass(&step);
        self.depth_pass(&step);
        if let Some(sediment) = &mut self.sediment {
            let discs = if self.config.coupling.bodies {
                self.discs.as_slice()
            } else {
                &[]
            };
            sediment.advance(dt, &self.cells, discs);
        }
        self.stats.limited_faces += limited;
        self.stats.dt = dt;
        self.measure();
    }

    fn measure(&mut self) {
        self.stats.max_depth = self.cells.iter().map(|cell| cell[1]).fold(0.0, f32::max);
    }

    /// Net flow through the face on the high side of a cell along `axis` (0 = X, 1 = Z). Index −1 along the
    /// axis is the window's low border.
    fn net(&self, axis: usize, x: i32, z: i32) -> f32 {
        let size = self.config.size as i32;
        let along = if axis == 0 { x } else { z };
        let slot = |x: i32, z: i32, side: usize| self.flux[(z * size + x) as usize][axis * 2 + side];
        let next = if axis == 0 { (x + 1, z) } else { (x, z + 1) };
        if along < 0 {
            -slot(next.0, next.1, 0)
        } else if along == size - 1 {
            slot(x, z, 1)
        } else {
            slot(x, z, 1) - slot(next.0, next.1, 0)
        }
    }

    fn flux_pass(&mut self, step: &Step<'_>) -> u64 {
        let size = self.config.size as i32;
        let datum = self.ground.window.datum;
        let cell = |x: i32, z: i32| self.cells[(z * size + x) as usize];
        let mut out = std::mem::take(&mut self.next_flux);
        let mut limited = 0u64;
        for z in 0..size {
            for x in 0..size {
                let own = cell(x, z);
                let mut slots = [0.0f32; 4];
                for axis in 0..2usize {
                    let along = if axis == 0 { x } else { z };
                    let at = |by: i32| if axis == 0 { (x + by, z) } else { (x, z + by) };
                    let flow = |by: i32| {
                        let (x, z) = at(by);
                        self.net(axis, x, z)
                    };
                    let near = |by: i32| {
                        let (x, z) = at(by);
                        cell(x, z)
                    };
                    let rules = &self.config.borders[axis * 2..];
                    let across = if axis == 0 { z } else { x } as u32;
                    let sea = |side: usize| {
                        step.coupling
                            .sea_border(axis * 2 + side, across, size as u32, own[0])
                    };
                    let place = |by: f32| {
                        let mut at = [x as f32 * step.cell, z as f32 * step.cell];
                        at[axis] = (along as f32 + by) * step.cell;
                        at
                    };
                    slots[axis * 2] = if along == 0 {
                        match sea(0) {
                            Some(sea) => step.sea_border(own, sea),
                            None => step.border(rules[0], datum, own, near(1), -flow(-1), -flow(0)),
                        }
                    } else {
                        let old = [flow(-2), flow(-1), flow(0)];
                        let (q, held) = step.face(near(-1), own, old, axis, place(-0.5));
                        limited += u64::from(held);
                        (-q).max(0.0)
                    };
                    slots[axis * 2 + 1] = if along == size - 1 {
                        match sea(1) {
                            Some(sea) => step.sea_border(own, sea),
                            None => step.border(rules[1], datum, own, near(-1), flow(0), flow(-1)),
                        }
                    } else {
                        let old = [flow(-1), flow(0), flow(1)];
                        let (q, held) = step.face(own, near(1), old, axis, place(0.5));
                        limited += u64::from(held);
                        q.max(0.0)
                    };
                }
                let leaving =
                    (slots[0].max(0.0) + slots[1].max(0.0)) + (slots[2].max(0.0) + slots[3].max(0.0));
                let wanted = leaving * step.dt;
                let held = own[1] * step.cell;
                if wanted > held {
                    let share = held / wanted;
                    slots = slots.map(|q| if q > 0.0 { q * share } else { q });
                }
                out[(z * size + x) as usize] = slots;
            }
        }
        self.next_flux = std::mem::replace(&mut self.flux, out);
        limited
    }

    fn depth_pass(&mut self, step: &Step<'_>) {
        let window = self.ground.window;
        let size = self.config.size as i32;
        let sources: Vec<[f32; 4]> = self.config.sources.iter().map(|s| s.packed(&window)).collect();
        for z in 0..size {
            for x in 0..size {
                let (low_x, high_x) = (self.net(0, x - 1, z), self.net(0, x, z));
                let (low_z, high_z) = (self.net(1, x, z - 1), self.net(1, x, z));
                let at = [x as f32 * step.cell, z as f32 * step.cell];
                let mut rate = 0.0f32;
                for source in &sources {
                    let (dx, dz) = (at[0] - source[0], at[1] - source[1]);
                    if source[2] < 0.0 || dx * dx + dz * dz <= source[2] * source[2] {
                        rate += source[3];
                    }
                }
                let cell = &mut self.cells[(z * size + x) as usize];
                let gain = ((low_x - high_x) + (low_z - high_z)) / step.cell;
                let depth = (cell[1] + step.dt * gain + step.dt * rate).max(0.0);
                if rate != 0.0 {
                    self.ledger[LEDGER_SOURCES] += f64::from(depth - (cell[1] + step.dt * gain));
                }
                let mut inflow = 0.0;
                for (at_border, q) in [
                    (x == 0, low_x),
                    (x == size - 1, -high_x),
                    (z == 0, low_z),
                    (z == size - 1, -high_z),
                ] {
                    inflow += if at_border { q } else { 0.0 };
                }
                self.ledger[LEDGER_BORDERS] += f64::from(step.dt * inflow / step.cell);
                let mean = 0.5 * (cell[1] + depth);
                let speed = |q: f32| {
                    if mean <= DRY_DEPTH {
                        0.0
                    } else {
                        (q / mean).clamp(-step.speed_cap, step.speed_cap)
                    }
                };
                *cell = [
                    cell[0],
                    depth,
                    speed(0.5 * (low_x + high_x)),
                    speed(0.5 * (low_z + high_z)),
                ];
            }
        }
    }
}
