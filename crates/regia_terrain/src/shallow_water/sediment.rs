// SPDX-License-Identifier: MPL-2.0
//! Sand carried in shallow water (spec 148 § 14). All solid amounts are volumes divided by cell area.
//! The cumulative bed exchange is independent of the visible relief, which can relax or be capped.

use std::collections::BTreeMap;

use bytemuck::{Pod, Zeroable};
use serde::{Deserialize, Serialize};

use super::{DRY_DEPTH, MAX_DISCS, ShallowDisc, ShallowWaterError, ShallowWindow, invalid, shifted_index};
use crate::SwashBedSource;

/// Maximum absolute height change of the visual bed, in meters.
pub const MAX_SEDIMENT_OFFSET: f32 = 0.1;
/// A dig and a moving body can each contribute one list of disturbances.
const STIR_SLOTS: usize = 2 * MAX_DISCS;

/// Material of the exposed ground.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SedimentMaterial {
    /// Loose sand.
    #[default]
    Sand,
    /// Cohesive soil.
    Soil,
    /// Solid rock. Suspended material may settle on it.
    Rock,
}

impl SedimentMaterial {
    pub(super) fn mobility(self) -> f32 {
        match self {
            Self::Sand => 1.0,
            Self::Soil => 0.25,
            Self::Rock => 0.0,
        }
    }
}

/// Transport and appearance of suspended ground. Independent of the switch for the water itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SedimentConfig {
    /// Allocate the layer and step it with the shallow water.
    pub enabled: bool,
    /// Ground where no named layer applies.
    pub material: SedimentMaterial,
    /// Material by terrain layer name. The strongest terrain layer selects the material.
    pub layers: BTreeMap<String, SedimentMaterial>,
    /// Carrying depth per unit of speed and slope (seconds), 0 to 1.
    pub capacity: f32,
    /// Fractional approach to capacity on sand (per second), 0 to 100.
    pub pickup_rate: f32,
    /// Exponential decay rate of excess suspension (per second), 0 to 100.
    pub settling_rate: f32,
    /// Exponential return of visible offsets to zero (per second), 0 to 10. Zero keeps the relief.
    pub relaxation_rate: f32,
    /// Multiplier on the solids volume fraction for water optics, 0 to 10,000.
    pub turbidity: f32,
}

impl Default for SedimentConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            material: SedimentMaterial::Sand,
            layers: BTreeMap::new(),
            capacity: 0.025,
            pickup_rate: 2.0,
            settling_rate: 0.6,
            relaxation_rate: 0.01,
            turbidity: 180.0,
        }
    }
}

impl SedimentConfig {
    pub(super) fn validate(&self) -> Result<(), ShallowWaterError> {
        for (name, value, max) in [
            ("capacity", self.capacity, 1.0),
            ("pickup_rate", self.pickup_rate, 100.0),
            ("settling_rate", self.settling_rate, 100.0),
            ("relaxation_rate", self.relaxation_rate, 10.0),
            ("turbidity", self.turbidity, 10_000.0),
        ] {
            if !(0.0..=max).contains(&value) {
                return invalid(format!("sediment.{name} must be from 0 to {max}"));
            }
        }
        if self.layers.keys().any(|name| name.trim().is_empty()) {
            return invalid("sediment layer names cannot be empty");
        }
        Ok(())
    }

    /// Dimensionless optical load from the local suspended thickness and water depth in meters.
    #[must_use]
    pub fn optical_load(&self, suspended: f32, depth: f32) -> f32 {
        if self.enabled && depth > DRY_DEPTH {
            (self.turbidity * suspended / depth.max(0.01)).clamp(0.0, 4.0)
        } else {
            0.0
        }
    }
}

/// One cell in the local sediment window, in meters of solid material.
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
#[repr(C)]
pub struct SedimentCell {
    /// Thickness in suspension.
    pub suspended: f32,
    /// Net deposition since this cell entered. Negative for erosion.
    pub bed: f32,
    /// Bounded, relaxing height difference used for drawing and baking.
    pub offset: f32,
    /// Signed balance lost on scroll. This accumulator stays at its buffer index.
    exported: f32,
}

impl SedimentCell {
    /// Match the dry cutoff of the picture map and the sea blend of `shallow_load` at the eye.
    pub(super) fn camera_load(
        self,
        window: ShallowWindow,
        config: &super::ShallowWaterConfig,
        [x, z]: [f32; 2],
        depth: f32,
    ) -> f32 {
        if depth - self.offset <= DRY_DEPTH {
            return 0.0;
        }
        let [x0, z0] = window.cell_center(0, 0);
        let span = (window.size - 1) as f32 * window.cell_size;
        let inset = (x - x0).min(z - z0).min(x0 + span - x).min(z0 + span - z);
        let ring = inset / (config.coupling.strip_cells as f32 * window.cell_size);
        let weight = crate::water_body::swash::smoothstep(0.25, 1.0, ring);
        config.sediment.optical_load(self.suspended, depth) * weight
    }
}

/// Sediment volumes in cubic meters. Deposits and cuts are net per cell and both positive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct SedimentBudget {
    /// Material still traveling with water.
    pub suspended: f64,
    /// Net deposits on the bed.
    pub dropped: f64,
    /// Material missing from the bed.
    pub removed: f64,
    /// Signed suspension plus bed exchange in discarded parts of the moving window.
    pub exported: f64,
}

impl SedimentBudget {
    /// Unexplained volume in cubic meters. A fresh window has no suspended sediment or deposits.
    #[must_use]
    pub fn error(self) -> f64 {
        self.suspended + self.dropped + self.exported - self.removed
    }
}

/// A CPU snapshot of the sediment window. No terrain reference is retained.
#[derive(Debug, Clone)]
pub struct SedimentLayer {
    pub(super) window: ShallowWindow,
    pub(super) cells: Vec<SedimentCell>,
}

impl SedimentLayer {
    /// Location of these cells.
    #[must_use]
    pub fn window(&self) -> ShallowWindow {
        self.window
    }

    /// Row-major cells, along world +X then +Z.
    #[must_use]
    pub fn cells(&self) -> &[SedimentCell] {
        &self.cells
    }

    /// Sums independent balances, including the material left behind on a move.
    #[must_use]
    pub fn budget(&self) -> SedimentBudget {
        let _span = tracing::info_span!(target: "regia_terrain", "sediment_budget").entered();
        let area = f64::from(self.window.cell_size).powi(2);
        let mut total = SedimentBudget::default();
        for cell in &self.cells {
            total.suspended += f64::from(cell.suspended) * area;
            total.dropped += f64::from(cell.bed.max(0.0)) * area;
            total.removed += f64::from((-cell.bed).max(0.0)) * area;
            total.exported += f64::from(cell.exported) * area;
        }
        total
    }
}

/// The compute uniform. Rates become per-step fractions here so both backends use the same exponentials.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub(super) struct SedimentParams {
    pub grid: [i32; 4],
    pub step: [f32; 4],
    pub rates: [f32; 4],
    pub discs: [[f32; 4]; 2 * STIR_SLOTS],
}

impl SedimentParams {
    pub(super) fn new(
        window: ShallowWindow,
        config: &SedimentConfig,
        dt: f32,
        bodies: &[ShallowDisc],
        digs: &[ShallowDisc],
    ) -> Self {
        let cell = window.cell_size;
        let share = |rate: f32| -(-dt * rate).exp_m1();
        let mut params = Self {
            grid: [window.size as i32, 0, 0, 0],
            step: [dt / cell, 0.5 / cell, config.capacity, cell],
            rates: [
                share(config.pickup_rate),
                share(config.settling_rate),
                share(config.relaxation_rate),
                MAX_SEDIMENT_OFFSET,
            ],
            ..Self::zeroed()
        };
        let [x, z] = window.cell_center(0, 0);
        for disc in bodies.iter().take(MAX_DISCS).chain(digs.iter().take(MAX_DISCS)) {
            let [u, v] = disc.velocity;
            let speed = u.hypot(v);
            let shape = [
                disc.center[0] - x,
                disc.center[1] - z,
                disc.radius,
                disc.bottom - window.datum,
            ];
            if !(speed > 0.0 && speed.is_finite() && disc.radius > 0.0 && shape.iter().all(|n| n.is_finite()))
            {
                continue;
            }
            let i = params.grid[1] as usize;
            params.discs[2 * i] = shape;
            params.discs[2 * i + 1][0] = speed.min(4.0);
            params.grid[1] += 1;
        }
        params
    }

    fn stirring(&self, x: usize, z: usize, level: f32) -> f32 {
        let mut speed = 0.0_f32;
        for i in 0..self.grid[1] as usize {
            let [cx, cz, radius, bottom] = self.discs[2 * i];
            let dx = (x as f32 * self.step[3] - cx) / radius;
            let dz = (z as f32 * self.step[3] - cz) / radius;
            if level > bottom {
                speed = speed.max(self.discs[2 * i + 1][0] * (1.0 - dx * dx - dz * dz));
            }
        }
        speed
    }
}

/// Material sampling and dig impulses shared by the reference and compute paths.
#[derive(Default)]
pub(super) struct SedimentBed {
    pub mobility: Vec<f32>,
    pub digs: Vec<ShallowDisc>,
}

impl SedimentBed {
    pub(super) fn sample(
        &mut self,
        window: ShallowWindow,
        config: &SedimentConfig,
        bed: &dyn SwashBedSource,
        rect: [u32; 4],
    ) {
        let _span = tracing::info_span!(target: "regia_terrain", "sediment_materials").entered();
        let size = window.size;
        self.mobility
            .resize((size * size) as usize, config.material.mobility());
        for z in rect[1]..rect[3] {
            for x in rect[0]..rect[2] {
                let [wx, wz] = window.cell_center(x, z);
                let material = bed.sediment_material(wx, wz).unwrap_or(config.material);
                self.mobility[(z * size + x) as usize] = material.mobility();
            }
        }
    }

    pub(super) fn dig(&mut self, disc: Option<ShallowDisc>) {
        if self.digs.len() < MAX_DISCS {
            self.digs.extend(disc);
        }
    }
}

/// CPU reference for a prescribed depth and velocity field, also stepped by the shallow-water solver.
pub struct SedimentSim {
    config: SedimentConfig,
    layer: SedimentLayer,
    next: Vec<SedimentCell>,
    pub(super) ground: SedimentBed,
}

impl SedimentSim {
    /// Starts a clear window over the supplied ground.
    ///
    /// # Errors
    /// Returns a configuration error for invalid settings, dimensions, datum or window bounds.
    pub fn new(
        window: ShallowWindow,
        config: SedimentConfig,
        bed: &dyn SwashBedSource,
    ) -> Result<Self, ShallowWaterError> {
        config.validate()?;
        let n = window.size;
        super::validate_grid(n, window.cell_size)?;
        if !window.datum.is_finite()
            || window
                .origin
                .iter()
                .any(|axis| axis.checked_add(n as i32).is_none())
        {
            return invalid("sediment needs a finite datum and representable window bounds");
        }
        let mut ground = SedimentBed::default();
        ground.sample(window, &config, bed, [0, 0, n, n]);
        let cells = vec![SedimentCell::default(); (n * n) as usize];
        Ok(Self {
            config,
            ground,
            next: cells.clone(),
            layer: SedimentLayer { window, cells },
        })
    }

    /// The current suspended material and bed changes.
    #[must_use]
    pub fn layer(&self) -> &SedimentLayer {
        &self.layer
    }

    pub(super) fn follow(&mut self, window: ShallowWindow, shift: [i32; 2], bed: &dyn SwashBedSource) {
        let size = window.size;
        self.ground.sample(window, &self.config, bed, [0, 0, size, size]);
        self.layer.window = window;
        if shift == [0, 0] {
            return;
        }
        let old = &self.layer.cells;
        for z in 0..size {
            for x in 0..size {
                let i = (z * size + x) as usize;
                let mut cell =
                    shifted_index(x, z, shift, size).map_or_else(SedimentCell::default, |j| old[j]);
                cell.exported = old[i].exported;
                if shifted_index(x, z, shift.map(|v| -v), size).is_none() {
                    cell.exported += old[i].suspended + old[i].bed;
                }
                self.next[i] = cell;
            }
        }
        std::mem::swap(&mut self.layer.cells, &mut self.next);
    }

    /// Carries material by a prescribed field of `[ground above datum, depth, u, v]` and stirs it with discs.
    ///
    /// # Errors
    /// Refuses a mismatched field, nonfinite samples, negative depths or an invalid step
    /// without advancing.
    pub fn step(
        &mut self,
        dt: f32,
        water: &[[f32; 4]],
        discs: &[ShallowDisc],
    ) -> Result<(), ShallowWaterError> {
        if water.len() != self.layer.cells.len() || !dt.is_finite() || dt <= 0.0 {
            return invalid("sediment needs one water sample per cell and a positive, finite time step");
        }
        if water
            .iter()
            .any(|cell| cell[1] < 0.0 || cell.iter().any(|v| !v.is_finite()))
        {
            return invalid("sediment needs finite water samples and nonnegative depths");
        }
        self.advance(dt, water, discs);
        Ok(())
    }

    pub(super) fn advance(&mut self, dt: f32, water: &[[f32; 4]], discs: &[ShallowDisc]) {
        let _span = tracing::info_span!(target: "regia_terrain", "shallow_sediment").entered();
        let params = SedimentParams::new(self.layer.window, &self.config, dt, discs, &self.ground.digs);
        self.ground.digs.clear();
        let size = self.layer.window.size as usize;
        let old = &self.layer.cells;
        // A donor moves at most 90% of its load. Each receiver evaluates its donor's identical
        // signed transfer. A face at the window edge has no receiver and sends nothing.
        let transfer = |i: usize| {
            let [_, d, u, v] = water[i];
            if d <= DRY_DEPTH {
                return [0.0; 2];
            }
            let scale = old[i].suspended * params.step[0].min(0.9 / (u.abs() + v.abs()).max(1e-8));
            [u * scale, v * scale]
        };
        for (i, out) in self.next.iter_mut().enumerate() {
            let (x, z) = (i % size, i / size);
            let l = if x > 0 { i - 1 } else { i };
            let r = if x + 1 < size { i + 1 } else { i };
            let t = if z > 0 { i - size } else { i };
            let b = if z + 1 < size { i + size } else { i };
            let [qx, qz] = transfer(i);
            let mut carried = old[i].suspended;
            if l != i {
                carried += transfer(l)[0].max(0.0) + qx.min(0.0);
            }
            if r != i {
                carried -= transfer(r)[0].min(0.0) + qx.max(0.0);
            }
            if t != i {
                carried += transfer(t)[1].max(0.0) + qz.min(0.0);
            }
            if b != i {
                carried -= transfer(b)[1].min(0.0) + qz.max(0.0);
            }
            let [ground, depth, u, v] = water[i];
            let speed = (u * u + v * v).sqrt();
            let slope = ((water[l][0] - water[r][0]) * u + (water[t][0] - water[b][0]) * v) * params.step[1]
                / speed.max(1e-6);
            let tilt = (slope / (1.0 + slope * slope).sqrt() + 0.12).max(0.0);
            let stir = params.stirring(x, z, ground + depth);
            let drive = (speed - 0.04).max(0.0) * tilt + 0.3 * stir;
            let capacity =
                (params.step[2] * drive * (depth / 0.25).clamp(0.0, 1.0)).min(0.1 * depth.max(0.0));
            let change = if depth <= DRY_DEPTH {
                -carried
            } else if capacity > carried {
                let pickup = (capacity - carried) * params.rates[0] * self.ground.mobility[i];
                pickup.min((params.rates[3] + old[i].offset).max(0.0))
            } else {
                (capacity - carried) * params.rates[1]
            };
            let relief = old[i].offset * (1.0 - params.rates[2]) - change;
            *out = SedimentCell {
                suspended: carried + change,
                bed: old[i].bed - change,
                offset: relief.clamp(-params.rates[3], params.rates[3]),
                exported: old[i].exported,
            };
        }
        std::mem::swap(&mut self.layer.cells, &mut self.next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shallow_water::{ShallowCoupling, ShallowWaterConfig};

    #[test]
    fn camera_silt_fades_at_the_sea_and_disappears_on_a_dry_deposit() {
        let config = ShallowWaterConfig {
            size: 32,
            cell_size: 0.5,
            coupling: ShallowCoupling {
                strip_cells: 8,
                ..Default::default()
            },
            sediment: SedimentConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let window = ShallowWindow::around([0.0; 2], &config, 0.0);
        let mut cell = SedimentCell {
            suspended: 0.002,
            ..Default::default()
        };
        let depth = 0.5;
        let full = config.sediment.optical_load(cell.suspended, depth);
        assert!(full > 0.0);
        for (x, z, share) in [(2, 16, 0.0), (16, 26, 0.5), (8, 8, 1.0)] {
            let point = window.cell_center(x, z);
            assert_eq!(cell.camera_load(window, &config, point, depth), full * share);
        }
        cell.offset = 0.04;
        assert_eq!(cell.camera_load(window, &config, [0.0; 2], 0.03), 0.0);
    }
}
