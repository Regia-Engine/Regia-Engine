// SPDX-License-Identifier: MPL-2.0
//! Sheltering of the wind field (spec 141 § 5.3, ADR-11116): terrain, world geometry and canopy.
//!
//! - **Obstruction table** ([`ShelterTable`]): for each coarse cell and each of
//!   [`SHELTER_SECTORS`] wind directions, the largest upwind obstruction slope
//!   `o = max (h_upwind − z) / d` over the scan distances, the obstacle height `H` at that maximum,
//!   the obstacle's solidity (1 for terrain and buildings, less for a porous canopy edge) and the
//!   low-hill speed-up `Δu/u = 2 h_hill / L_half` of the cell (capped at [`SHELTER_HILL_MAX`]).
//!   Built by [`ShelterTable::build`] from a terrain [`HeightGrid`], an optional world-geometry
//!   top-height grid (spec 121 volumes rasterized with [`HeightGrid::raise_box`]) and an optional
//!   [`CanopyMap`]; it is a derived run-time cache (nothing is written to disk), rebuilt by a
//!   background job when its inputs change ([`ShelterInputs`]).
//! - **Windbreak curve** ([`windbreak_speed`]): behind an obstacle of height `H` at `x = H / o`,
//!   the mean speed is 0.35 of the free stream out to 5 `H` and recovers as
//!   `1 − 0.65 e^(−(x/H − 5)/8)` (0.81 at 15 `H`), after the measured windbreak curves (Heisler and
//!   DeWalle 1988); a porous obstacle scales the deficit by its solidity, and the shelter fades out
//!   between `H` and `2H` above the ground. Turbulence in the wake rises by up to
//!   [`SHELTER_WAKE_MAX`]×.
//! - **Hills**: Jackson and Hunt's low-hill relation (1975), fading with height over `L_half / 2`.
//! - **Canopy** ([`CanopyMap`]): the canopy height and density at 4 m from scatter and placed
//!   plants; the field's exponential canopy profile reads its local height and an attenuation
//!   `1 + 3 × density`, so a clearing is windier than the forest floor around it.
//!
//! The run time ([`WindShelter::factors`]) interpolates the two sectors around the mean wind
//! direction and the four cells around the point, in the fixed `f32` order the GPU wind volume
//! repeats (`shaders/wind_field.wgsl`). Original code (spec 141 § 17).

use std::sync::Arc;

use regia_ecs::prelude::*;

/// Wind-direction sectors of the obstruction table.
pub const SHELTER_SECTORS: usize = 16;
/// Floats per table entry: `o`, `H`, solidity, hill speed-up fraction, `L_half`.
pub const SHELTER_ENTRY_FLOATS: usize = 5;
/// Speed fraction of the free stream in the quiet zone behind a solid obstacle (out to 5 `H`).
pub const SHELTER_QUIET_SPEED: f32 = 0.35;
/// The `x / H` the quiet zone ends at.
pub const SHELTER_QUIET_END_H: f32 = 5.0;
/// Recovery length of the lee, in obstacle heights.
pub const SHELTER_RECOVERY_H: f32 = 8.0;
/// Turbulence factor at most in a wake.
pub const SHELTER_WAKE_MAX: f32 = 1.5;
/// Low-hill speed-up fraction at most (1.6×).
pub const SHELTER_HILL_MAX: f32 = 0.6;
/// The shelter speed factor never goes below this (spec 141 § 5.3: `s ∈ [0.1, 1]`).
pub const SHELTER_MIN_SPEED: f32 = 0.1;
/// Solidity of a canopy edge per unit canopy density.
pub const CANOPY_EDGE_SOLIDITY: f32 = 0.7;
/// Canopy map cell size by default, metres (spec 141 § 5.3).
pub const CANOPY_CELL_DEFAULT_M: f32 = 4.0;
/// World-geometry top-height raster cell by default, metres (spec 141 § 5.3).
pub const GEOMETRY_CELL_DEFAULT_M: f32 = 2.0;

/// Heights on a regular grid of world X and Z, sampled at cell centres.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeightGrid {
    /// World `[x, z]` of cell (0, 0)'s corner, metres.
    pub origin_m: [f32; 2],
    /// Cell size, metres.
    pub cell_m: f32,
    /// Cells along X.
    pub width: u32,
    /// Cells along Z.
    pub depth: u32,
    /// `width × depth` heights, row-major along X, world Y metres.
    pub heights_m: Vec<f32>,
}

impl HeightGrid {
    /// A grid filled with `height_m`.
    #[must_use]
    pub fn filled(origin_m: [f32; 2], cell_m: f32, width: u32, depth: u32, height_m: f32) -> Self {
        Self {
            origin_m,
            cell_m,
            width,
            depth,
            heights_m: vec![height_m; width as usize * depth as usize],
        }
    }

    /// A grid sampled from `height(x, z)` at each cell centre.
    #[must_use]
    pub fn from_fn(
        origin_m: [f32; 2],
        cell_m: f32,
        width: u32,
        depth: u32,
        height: impl Fn(f32, f32) -> f32,
    ) -> Self {
        let mut grid = Self::filled(origin_m, cell_m, width, depth, 0.0);
        for cz in 0..depth {
            for cx in 0..width {
                let [x, z] = grid.centre(cx, cz);
                grid.heights_m[cz as usize * width as usize + cx as usize] = height(x, z);
            }
        }
        grid
    }

    /// Whether the grid has cells and consistent sizes.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.width > 0
            && self.depth > 0
            && self.cell_m > 0.0
            && self.cell_m.is_finite()
            && self.heights_m.len() == self.width as usize * self.depth as usize
    }

    /// The world `[x, z]` of cell `(cx, cz)`'s centre.
    #[must_use]
    pub fn centre(&self, cx: u32, cz: u32) -> [f32; 2] {
        [
            self.origin_m[0] + (cx as f32 + 0.5) * self.cell_m,
            self.origin_m[1] + (cz as f32 + 0.5) * self.cell_m,
        ]
    }

    /// The height of the cell holding `(x, z)`, `None` outside the grid.
    #[must_use]
    pub fn nearest(&self, x: f32, z: f32) -> Option<f32> {
        if !self.is_valid() {
            return None;
        }
        let cx = ((x - self.origin_m[0]) / self.cell_m).floor();
        let cz = ((z - self.origin_m[1]) / self.cell_m).floor();
        if !(cx >= 0.0 && cz >= 0.0 && cx < self.width as f32 && cz < self.depth as f32) {
            return None;
        }
        self.heights_m
            .get(cz as usize * self.width as usize + cx as usize)
            .copied()
    }

    /// The height at `(x, z)` interpolated bilinearly between cell centres (clamped at the edges),
    /// `None` outside the grid.
    #[must_use]
    pub fn bilinear(&self, x: f32, z: f32) -> Option<f32> {
        self.nearest(x, z)?;
        let (w, d) = (self.width as usize, self.depth as usize);
        let fx = ((x - self.origin_m[0]) / self.cell_m - 0.5).clamp(0.0, (w - 1) as f32);
        let fz = ((z - self.origin_m[1]) / self.cell_m - 0.5).clamp(0.0, (d - 1) as f32);
        let (x0, z0) = (fx.floor() as usize, fz.floor() as usize);
        let (x1, z1) = ((x0 + 1).min(w - 1), (z0 + 1).min(d - 1));
        let (tx, tz) = (fx - x0 as f32, fz - z0 as f32);
        let h = |cx: usize, cz: usize| self.heights_m[cz * w + cx];
        let a = h(x0, z0) * (1.0 - tx) + h(x1, z0) * tx;
        let b = h(x0, z1) * (1.0 - tx) + h(x1, z1) * tx;
        Some(a * (1.0 - tz) + b * tz)
    }

    /// Raises every cell whose centre lies inside the world box `[min, max]` (`[x, z]`) to at
    /// least `top_m`: how a spec 121 volume is rasterized to its top height.
    pub fn raise_box(&mut self, min_m: [f32; 2], max_m: [f32; 2], top_m: f32) {
        if !self.is_valid() || !top_m.is_finite() {
            return;
        }
        let w = self.width as usize;
        for cz in 0..self.depth {
            for cx in 0..self.width {
                let [x, z] = self.centre(cx, cz);
                if x >= min_m[0] && x <= max_m[0] && z >= min_m[1] && z <= max_m[1] {
                    let h = &mut self.heights_m[cz as usize * w + cx as usize];
                    *h = h.max(top_m);
                }
            }
        }
    }
}

/// The canopy height and density on a grid of world X and Z (spec 141 § 5.3): rasterized from
/// scatter and placed plants by [`CanopyMap::add_plant`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CanopyMap {
    /// World `[x, z]` of cell (0, 0)'s corner, metres.
    pub origin_m: [f32; 2],
    /// Cell size, metres ([`CANOPY_CELL_DEFAULT_M`]).
    pub cell_m: f32,
    /// Cells along X.
    pub width: u32,
    /// Cells along Z.
    pub depth: u32,
    /// Canopy height above the ground per cell, metres (0: open).
    pub height_m: Vec<f32>,
    /// Canopy density per cell, `0..1` (the fraction of the cell the crowns cover).
    pub density: Vec<f32>,
}

impl CanopyMap {
    /// An open (empty) map.
    #[must_use]
    pub fn open(origin_m: [f32; 2], cell_m: f32, width: u32, depth: u32) -> Self {
        let n = width as usize * depth as usize;
        Self {
            origin_m,
            cell_m,
            width,
            depth,
            height_m: vec![0.0; n],
            density: vec![0.0; n],
        }
    }

    /// Whether the map has cells and consistent sizes.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let n = self.width as usize * self.depth as usize;
        n > 0
            && self.cell_m > 0.0
            && self.cell_m.is_finite()
            && self.height_m.len() == n
            && self.density.len() == n
    }

    fn index(&self, x: f32, z: f32) -> Option<usize> {
        if !self.is_valid() {
            return None;
        }
        let cx = ((x - self.origin_m[0]) / self.cell_m).floor();
        let cz = ((z - self.origin_m[1]) / self.cell_m).floor();
        if !(cx >= 0.0 && cz >= 0.0 && cx < self.width as f32 && cz < self.depth as f32) {
            return None;
        }
        Some(cz as usize * self.width as usize + cx as usize)
    }

    /// `(height, density)` of the cell holding `(x, z)`, `None` outside the map.
    #[must_use]
    pub fn at(&self, x: f32, z: f32) -> Option<(f32, f32)> {
        self.index(x, z).map(|i| (self.height_m[i], self.density[i]))
    }

    /// Adds a plant at world `(x, z)` with crown radius `radius_m` and height `height_m`: each cell
    /// whose centre the crown covers takes the taller height and gains the crown's cover.
    pub fn add_plant(&mut self, x: f32, z: f32, radius_m: f32, height_m: f32) {
        if !self.is_valid() || !(radius_m > 0.0 && height_m > 0.0) || !x.is_finite() || !z.is_finite() {
            return;
        }
        let cell_area = self.cell_m * self.cell_m;
        let crown_area = std::f32::consts::PI * radius_m * radius_m;
        let reach = radius_m;
        let w = self.width as usize;
        let lo = |o: f32, v: f32| (((v - reach - o) / self.cell_m).floor().max(0.0)) as u32;
        let hi = |o: f32, v: f32, n: u32| {
            (((v + reach - o) / self.cell_m).floor() as i64).clamp(-1, i64::from(n) - 1)
        };
        let (x0, z0) = (lo(self.origin_m[0], x), lo(self.origin_m[1], z));
        let (x1, z1) = (
            hi(self.origin_m[0], x, self.width),
            hi(self.origin_m[1], z, self.depth),
        );
        if x1 < 0 || z1 < 0 {
            return;
        }
        let mut cells = Vec::new();
        for cz in z0..=z1 as u32 {
            for cx in x0..=x1 as u32 {
                let c = [
                    self.origin_m[0] + (cx as f32 + 0.5) * self.cell_m,
                    self.origin_m[1] + (cz as f32 + 0.5) * self.cell_m,
                ];
                let (dx, dz) = (c[0] - x, c[1] - z);
                if (dx * dx + dz * dz).sqrt() <= reach {
                    cells.push(cz as usize * w + cx as usize);
                }
            }
        }
        if cells.is_empty() {
            // A small crown between cell centres covers the cell it stands in.
            if let Some(i) = self.index(x, z) {
                cells.push(i);
            }
        }
        // The crown's area is shared among the cells it covers.
        let cover = crown_area / (cell_area * cells.len().max(1) as f32);
        for i in cells {
            self.height_m[i] = self.height_m[i].max(height_m);
            self.density[i] = (self.density[i] + cover).min(1.0);
        }
    }
}

/// The canopy attenuation `a` of the exponential canopy profile for a canopy `density` (`0..1`):
/// `1 + 3 × density` (2.5 at the default forest density 0.5).
#[must_use]
pub fn canopy_attenuation(density: f32) -> f32 {
    let d = if density.is_finite() {
        density.clamp(0.0, 1.0)
    } else {
        0.0
    };
    1.0 + 3.0 * d
}

/// Settings of the obstruction scan.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShelterSettings {
    /// Table cell size, metres (the coarse level: 16 m).
    pub cell_m: f32,
    /// Nearest scan distance, metres.
    pub scan_min_m: f32,
    /// Farthest scan distance, metres (320 m).
    pub scan_max_m: f32,
    /// Scan step, metres; 0 picks the finest input grid's cell (at least 1 m).
    pub step_m: f32,
}

impl Default for ShelterSettings {
    fn default() -> Self {
        Self {
            cell_m: 16.0,
            scan_min_m: 2.0,
            scan_max_m: 320.0,
            step_m: 0.0,
        }
    }
}

/// What a shelter table is built from: the terrain heights, the world geometry's top heights and
/// the canopy. As a resource, the background job (`rebuild_wind_shelter`) rebuilds the field's
/// shelter on the async compute pool whenever `generation` differs from the installed one: a
/// terrain edit, a world-geometry change or new plants bump it.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct ShelterInputs {
    /// Terrain ground heights (world Y).
    pub terrain: HeightGrid,
    /// World-geometry top heights (world Y; spec 121 volumes), if any.
    pub geometry: Option<HeightGrid>,
    /// The canopy, if any.
    pub canopy: Option<CanopyMap>,
    /// Scan settings.
    pub settings: ShelterSettings,
    /// Bumped by whoever edits the inputs (a terrain edit, a geometry change, new plants).
    pub generation: u64,
}

impl ShelterInputs {
    /// Builds the table and wraps it with the canopy for the field.
    #[must_use]
    pub fn build(&self) -> WindShelter {
        let _span = tracing::debug_span!("wind_shelter_build").entered();
        let table = ShelterTable::build(
            &self.terrain,
            self.geometry.as_ref(),
            self.canopy.as_ref(),
            self.settings,
        );
        WindShelter {
            table: table.map(Arc::new),
            canopy: self.canopy.clone().filter(CanopyMap::is_valid).map(Arc::new),
            generation: self.generation,
        }
    }
}

/// The obstruction table (spec 141 § 5.3).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShelterTable {
    /// World `[x, z]` of cell (0, 0)'s corner, metres.
    pub origin_m: [f32; 2],
    /// Cell size, metres.
    pub cell_m: f32,
    /// Cells along X.
    pub width: u32,
    /// Cells along Z.
    pub depth: u32,
    /// The ground height of each cell's centre (the surface a point's height is measured from:
    /// the terrain, or the roof of a building standing there), world Y metres.
    pub ground_m: Vec<f32>,
    /// Entries `(cell * SHELTER_SECTORS + sector) * SHELTER_ENTRY_FLOATS`: `o`, `H`, solidity,
    /// hill speed-up fraction, `L_half`.
    pub entries: Vec<f32>,
}

/// The unit direction a wind of sector `s` travels toward, world `[x, z]`.
#[must_use]
pub fn sector_direction(s: usize) -> [f32; 2] {
    let a = (s % SHELTER_SECTORS) as f64 * std::f64::consts::TAU / SHELTER_SECTORS as f64;
    [a.cos() as f32, a.sin() as f32]
}

/// The two sectors around the wind direction `mean` (world `[x, z]`, the direction it blows
/// toward) and the blend toward the second, computed once per tick on the CPU (the GPU reads the
/// result, so both interpolate identically).
#[must_use]
pub fn sector_blend(mean: [f32; 2]) -> (u32, u32, f32) {
    let (x, z) = (f64::from(mean[0]), f64::from(mean[1]));
    if !(x.is_finite() && z.is_finite()) || (x == 0.0 && z == 0.0) {
        return (0, 1, 0.0);
    }
    let n = SHELTER_SECTORS as f64;
    let u = (z.atan2(x) / std::f64::consts::TAU * n).rem_euclid(n);
    let i0 = (u.floor() as u32) % SHELTER_SECTORS as u32;
    let t = (u - u.floor()) as f32;
    (i0, (i0 + 1) % SHELTER_SECTORS as u32, t)
}

/// The windbreak speed factor at `x / H = r` behind a solid obstacle (1 upwind, `r ≤ 0`).
#[must_use]
pub fn windbreak_speed(r: f32) -> f32 {
    if r.is_nan() || r <= 0.0 {
        return 1.0;
    }
    if r <= SHELTER_QUIET_END_H {
        return SHELTER_QUIET_SPEED;
    }
    1.0 - (1.0 - SHELTER_QUIET_SPEED) * (-(r - SHELTER_QUIET_END_H) / SHELTER_RECOVERY_H).exp()
}

/// The wake's turbulence shape at `x / H = r`: 1 out to 8 `H`, then decaying over 8 `H`.
fn wake_shape(r: f32) -> f32 {
    if r.is_nan() || r <= 0.0 {
        0.0
    } else if r <= 8.0 {
        1.0
    } else {
        (-(r - 8.0) / 8.0).exp()
    }
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The `(speed, wake)` factors of one table entry for a point `z_rel` metres above the ground.
/// The GPU's `entry_factors` is the same sequence of `f32` operations.
#[must_use]
pub fn entry_factors(entry: &[f32], z_rel: f32) -> (f32, f32) {
    let (o, h, solidity, hill, l_half) = (entry[0], entry[1], entry[2], entry[3], entry[4]);
    let mut speed = 1.0f32;
    let mut wake = 1.0f32;
    if o > 0.0 && h > 0.0 {
        let r = 1.0 / o;
        let fade = 1.0 - smoothstep(h, 2.0 * h, z_rel);
        let k = fade * solidity;
        speed = 1.0 - (1.0 - windbreak_speed(r)) * k;
        wake = 1.0 + (SHELTER_WAKE_MAX - 1.0) * wake_shape(r) * k;
    }
    if hill > 0.0 && l_half > 0.0 {
        speed *= 1.0 + hill * (-z_rel / (0.5 * l_half)).exp();
    }
    (speed, wake)
}

impl ShelterTable {
    /// Scans `terrain`, the optional world-geometry top heights and the optional canopy into a
    /// table covering the terrain grid. `None` when the terrain grid is empty or inconsistent.
    #[must_use]
    pub fn build(
        terrain: &HeightGrid,
        geometry: Option<&HeightGrid>,
        canopy: Option<&CanopyMap>,
        settings: ShelterSettings,
    ) -> Option<Self> {
        if !terrain.is_valid() {
            return None;
        }
        let geometry = geometry.filter(|g| g.is_valid());
        let canopy = canopy.filter(|c| c.is_valid());
        let cell_m = if settings.cell_m.is_finite() && settings.cell_m > 0.0 {
            settings.cell_m
        } else {
            16.0
        };
        let span = [
            terrain.width as f32 * terrain.cell_m,
            terrain.depth as f32 * terrain.cell_m,
        ];
        let width = (span[0] / cell_m).ceil().max(1.0) as u32;
        let depth = (span[1] / cell_m).ceil().max(1.0) as u32;
        let finest = [
            Some(terrain.cell_m),
            geometry.map(|g| g.cell_m),
            canopy.map(|c| c.cell_m),
        ]
        .into_iter()
        .flatten()
        .fold(f32::INFINITY, f32::min);
        let step = if settings.step_m > 0.0 && settings.step_m.is_finite() {
            settings.step_m
        } else {
            finest.max(1.0)
        };
        let scan_min = settings.scan_min_m.max(step.min(settings.scan_max_m));
        let scan_max = settings.scan_max_m.max(scan_min);
        let solid_at = |x: f32, z: f32| -> Option<f32> {
            let t = terrain.bilinear(x, z)?;
            Some(geometry.and_then(|g| g.nearest(x, z)).map_or(t, |g| g.max(t)))
        };
        let mut table = Self {
            origin_m: terrain.origin_m,
            cell_m,
            width,
            depth,
            ground_m: vec![0.0; width as usize * depth as usize],
            entries: vec![0.0; width as usize * depth as usize * SHELTER_SECTORS * SHELTER_ENTRY_FLOATS],
        };
        let samples = ((scan_max - scan_min) / step).floor() as usize + 1;
        // Sample the nominal cell centre for full cells, or the centre of the terrain-covered
        // portion for partial edge/small-tile cells so elevated flat terrain is never replaced by 0.
        let covered_axis = |origin: f32, span_axis: f32, idx: u32| -> f32 {
            let lo = origin + idx as f32 * cell_m;
            let end = origin + span_axis;
            if lo + cell_m <= end {
                origin + (idx as f32 + 0.5) * cell_m
            } else {
                let mid = 0.5 * (lo.min(end) + end);
                if mid >= end {
                    origin + (span_axis - 0.5 * terrain.cell_m).max(0.0)
                } else {
                    mid.max(origin)
                }
            }
        };
        for cz in 0..depth {
            for cx in 0..width {
                let c = cz as usize * width as usize + cx as usize;
                let p = [
                    covered_axis(table.origin_m[0], span[0], cx),
                    covered_axis(table.origin_m[1], span[1], cz),
                ];
                let ground = solid_at(p[0], p[1]).unwrap_or(0.0);
                let terrain_here = terrain.bilinear(p[0], p[1]).unwrap_or(ground);
                // Under a canopy the canopy profile already calms the air: a canopy edge only
                // shelters cells whose own canopy is lower than half of it (a clearing, a field).
                let own_canopy = canopy.and_then(|m| m.at(p[0], p[1])).map_or(0.0, |(h, _)| h);
                table.ground_m[c] = ground;
                for s in 0..SHELTER_SECTORS {
                    let dir = sector_direction(s);
                    let (mut best_o, mut best_h, mut best_solid) = (0.0f32, 0.0f32, 0.0f32);
                    let mut lowest = terrain_here;
                    let mut profile: Vec<(f32, f32)> = Vec::with_capacity(samples);
                    for j in 0..samples {
                        let d = scan_min + j as f32 * step;
                        let q = [p[0] - dir[0] * d, p[1] - dir[1] * d];
                        let Some(solid) = solid_at(q[0], q[1]) else {
                            break;
                        };
                        // Keep the obstacle that shelters most (deficit × solidity), the steeper
                        // one on a tie: solid ground and buildings, then a porous canopy edge.
                        let mut offer = |rise: f32, solidity: f32| {
                            if !(rise > 0.0 && solidity > 0.0) {
                                return;
                            }
                            let o = rise / d;
                            let gain = (1.0 - windbreak_speed(1.0 / o)) * solidity;
                            let have = if best_o > 0.0 {
                                (1.0 - windbreak_speed(1.0 / best_o)) * best_solid
                            } else {
                                0.0
                            };
                            if gain > have || (gain == have && o > best_o) {
                                best_o = o;
                                best_h = rise;
                                best_solid = solidity;
                            }
                        };
                        offer(solid - ground, 1.0);
                        if let Some((ch, cd)) = canopy.and_then(|m| m.at(q[0], q[1]))
                            && own_canopy < 0.5 * ch
                        {
                            let ground_q = terrain.bilinear(q[0], q[1]).unwrap_or(solid);
                            offer(
                                ground_q + ch - ground,
                                (cd * CANOPY_EDGE_SOLIDITY).clamp(0.0, 1.0),
                            );
                        }
                        if let Some(t) = terrain.bilinear(q[0], q[1]) {
                            lowest = lowest.min(t);
                            profile.push((d, t));
                        }
                    }
                    // Low-hill speed-up (terrain only): the cell stands `h_hill` above the lowest
                    // upwind ground; `L_half` is the upwind distance to half that height.
                    let h_hill = terrain_here - lowest;
                    let (mut hill, mut l_half) = (0.0f32, 0.0f32);
                    if h_hill > 0.0 && best_o <= 0.0 {
                        let half = terrain_here - 0.5 * h_hill;
                        l_half = profile
                            .iter()
                            .find(|(_, t)| *t <= half)
                            .map_or(scan_max, |(d, _)| *d);
                        hill = (2.0 * h_hill / l_half.max(step)).min(SHELTER_HILL_MAX);
                    }
                    let e = (c * SHELTER_SECTORS + s) * SHELTER_ENTRY_FLOATS;
                    table.entries[e..e + SHELTER_ENTRY_FLOATS]
                        .copy_from_slice(&[best_o, best_h, best_solid, hill, l_half]);
                }
            }
        }
        Some(table)
    }

    /// Whether the table has cells and consistent sizes.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let n = self.width as usize * self.depth as usize;
        n > 0
            && self.cell_m > 0.0
            && self.ground_m.len() == n
            && self.entries.len() == n * SHELTER_SECTORS * SHELTER_ENTRY_FLOATS
    }

    /// The four cells around `(x, z)` (centres, clamped at the edges) and their bilinear weights,
    /// `None` outside the table.
    #[must_use]
    pub fn corners(&self, x: f32, z: f32) -> Option<[(usize, f32); 4]> {
        if !self.is_valid() {
            return None;
        }
        let (w, d) = (self.width as usize, self.depth as usize);
        let gx = (x - self.origin_m[0]) / self.cell_m;
        let gz = (z - self.origin_m[1]) / self.cell_m;
        if !(gx >= 0.0 && gz >= 0.0 && gx < w as f32 && gz < d as f32) {
            return None;
        }
        let fx = (gx - 0.5).clamp(0.0, (w - 1) as f32);
        let fz = (gz - 0.5).clamp(0.0, (d - 1) as f32);
        let (x0, z0) = (fx.floor() as usize, fz.floor() as usize);
        let (x1, z1) = ((x0 + 1).min(w - 1), (z0 + 1).min(d - 1));
        let (tx, tz) = (fx - x0 as f32, fz - z0 as f32);
        Some([
            (z0 * w + x0, (1.0 - tx) * (1.0 - tz)),
            (z0 * w + x1, tx * (1.0 - tz)),
            (z1 * w + x0, (1.0 - tx) * tz),
            (z1 * w + x1, tx * tz),
        ])
    }

    /// The ground height at `(x, z)` (bilinear between cell centres), `None` outside the table.
    #[must_use]
    pub fn ground_at(&self, x: f32, z: f32) -> Option<f32> {
        let c = self.corners(x, z)?;
        let mut g = 0.0f32;
        for (i, w) in c {
            g += self.ground_m[i] * w;
        }
        Some(g)
    }

    /// The entry of cell `cell`, sector `sector`.
    #[must_use]
    pub fn entry(&self, cell: usize, sector: usize) -> &[f32] {
        let e = (cell * SHELTER_SECTORS + sector) * SHELTER_ENTRY_FLOATS;
        &self.entries[e..e + SHELTER_ENTRY_FLOATS]
    }
}

/// The field's shelter data: the obstruction table and the canopy map (both optional), shared by
/// reference so cloning the field per tick stays cheap.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindShelter {
    /// The obstruction table.
    pub table: Option<Arc<ShelterTable>>,
    /// The canopy map.
    pub canopy: Option<Arc<CanopyMap>>,
    /// The [`ShelterInputs::generation`] this was built from.
    pub generation: u64,
}

impl WindShelter {
    /// The `(speed, wake)` factors at `position` for a wind blowing toward `mean` (world
    /// `[x, z]`), with `ground_m` the ground height the point's height is measured from. `(1, 1)`
    /// without a table or outside it. The speed factor is in `[0.1, 1.6]`.
    #[must_use]
    pub fn factors(&self, position: [f32; 3], blend: (u32, u32, f32), ground_m: f32) -> (f32, f32) {
        let Some(table) = self.table.as_deref() else {
            return (1.0, 1.0);
        };
        let Some(corners) = table.corners(position[0], position[2]) else {
            return (1.0, 1.0);
        };
        let z_rel = position[1] - ground_m;
        let (s0, s1, t) = (blend.0 as usize, blend.1 as usize, blend.2);
        let (mut speed, mut wake) = (0.0f32, 0.0f32);
        for (cell, w) in corners {
            let (a_s, a_w) = entry_factors(table.entry(cell, s0), z_rel);
            let (b_s, b_w) = entry_factors(table.entry(cell, s1), z_rel);
            speed += (a_s * (1.0 - t) + b_s * t) * w;
            wake += (a_w * (1.0 - t) + b_w * t) * w;
        }
        (
            speed.clamp(SHELTER_MIN_SPEED, 1.0 + SHELTER_HILL_MAX),
            wake.clamp(1.0, SHELTER_WAKE_MAX),
        )
    }

    /// The canopy `(height, attenuation)` at `(x, z)` from the map, `None` where it has no cell.
    #[must_use]
    pub fn canopy_at(&self, x: f32, z: f32) -> Option<(f32, f32)> {
        let (h, d) = self.canopy.as_deref()?.at(x, z)?;
        Some((h, canopy_attenuation(d)))
    }
}

/// The shelter build in flight (the background job's handle and the generation it builds).
#[derive(Resource, Default)]
pub struct ShelterJob {
    task: Option<(u64, regia_core::tasks::Task<WindShelter>)>,
    /// Builds finished and installed so far.
    pub builds: u64,
}

impl ShelterJob {
    /// Whether a build is running.
    #[must_use]
    pub fn running(&self) -> bool {
        self.task.is_some()
    }
}

/// `Update` system while [`ShelterInputs`] and a [`super::WindField`] exist: when the inputs'
/// generation differs from the installed shelter's (and from the build in flight), starts a
/// background build on the async compute pool; when a build finishes, installs it (a build for an
/// older generation is dropped). The table never blocks a frame.
pub fn rebuild_wind_shelter(
    inputs: Option<Res<ShelterInputs>>,
    field: Option<ResMut<super::WindField>>,
    mut job: ResMut<ShelterJob>,
) {
    let (Some(inputs), Some(mut field)) = (inputs, field) else {
        return;
    };
    let generation = inputs.generation;
    if let Some((built, task)) = job.task.take() {
        if !task.is_finished() {
            job.task = Some((built, task));
            return;
        }
        let shelter = regia_core::tasks::block_on(task);
        if built == generation {
            field.set_shelter(shelter);
            job.builds += 1;
        }
    }
    let stale = field.shelter.generation != generation;
    let missing = field.shelter.table.is_none() && inputs.terrain.is_valid() && job.builds == 0;
    if job.task.is_none() && (stale || missing) {
        let snapshot = inputs.clone();
        let _span = tracing::debug_span!("wind_shelter_spawn", generation).entered();
        job.task = Some((
            generation,
            regia_core::tasks::spawn(async move { snapshot.build() }),
        ));
    }
}

#[cfg(test)]
#[path = "shelter_tests.rs"]
mod tests;
