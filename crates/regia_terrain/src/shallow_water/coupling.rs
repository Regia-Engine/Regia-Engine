// SPDX-License-Identifier: MPL-2.0
//! What the shallow-water window exchanges with the world around it (spec 148 § 12, ADR-17028): the sea at its
//! border, seepage through the ground, bodies that push the water, and the wetness it leaves behind.
//!
//! [`CouplingParams`] is the uniform block of the compute solver. The CPU reference reads the same block through
//! the methods here, which `shallow_water.wgsl` repeats in the same order.

use bytemuck::{Pod, Zeroable};
use serde::Serialize;

use super::{DRY_DEPTH, ShallowWaterConfig, ShallowWaterError, ShallowWindow, invalid};
use crate::sand_wet::{SandWetError, WetnessMask};
use crate::wave_wet::{WaveWetInput, WetStep, step_wave_wet};
use crate::{SandWetnessMask, SwashConfig, TerrainMap, WaterSurface};

/// Points along one side of the window where the sea is read.
pub const SEA_SAMPLES: usize = 65;
/// Widest strip that blends the sea into the window (cells).
pub const STRIP_LIMIT: u32 = 32;
/// Most bodies that push the water at once.
pub const MAX_DISCS: usize = 16;
/// Fastest seepage a ground material may have (m/s). Coarse gravel is about 0.01.
pub const SOAK_LIMIT: f32 = 0.05;
/// Length of the path through the ground that water seeps along (m). A surface this far from the water table
/// seeps at the material's full rate.
pub const SEEP_PATH: f32 = 0.25;
/// Time in which the water inside a moving body takes on the body's velocity (s).
const DISC_SECONDS: f32 = 0.1;
/// Frame length that the strip's weights are given for (s).
const STRIP_SECONDS: f32 = 1.0 / 60.0;
/// The outer and the inner row of sea samples of each side.
const SEA_ROWS: usize = 2;

/// Seepage of one terrain layer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShallowSoakLayer {
    /// Name of the terrain layer.
    pub layer: String,
    /// Depth that soaks away per second (m/s), 0 to [`SOAK_LIMIT`]; 0 is watertight.
    pub rate: f32,
}

/// Switches and rates of the coupling between the window and the world.
///
/// Only [`Self::ground`] is on by default.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShallowCoupling {
    /// Edits of the terrain change the ground under the water. The water keeps its volume.
    pub ground: bool,
    /// The sea and its tide stand at the window's border.
    pub sea: bool,
    /// Sides (−X, +X, −Z, +Z) that the sea may stand at. The others keep their [`super::ShallowBorder`].
    pub sea_sides: [bool; 4],
    /// Still level of the sea (world height, m). `None` takes the level of the terrain's water plane.
    pub sea_level: Option<f32>,
    /// Width of the strip that blends the sea into the window (cells), 1 to [`STRIP_LIMIT`].
    pub strip_cells: u32,
    /// Water above the sea's still level soaks away, and ground below it fills through the sand.
    pub soak: bool,
    /// Seepage of ground whose layer is not in [`Self::soak_layers`] (m/s), 0 to [`SOAK_LIMIT`].
    pub soak_rate: f32,
    /// Seepage by terrain layer.
    pub soak_layers: Vec<ShallowSoakLayer>,
    /// The window owns the shore inside its bounds: the swash strip is not drawn there and feeds the sea at the
    /// window's border instead. Off, the swash keeps its strip and this window writes no wetness there.
    pub own_shore: bool,
    /// The visual query answers from this window ([`crate::VisualWaterQuery`]).
    pub query: bool,
    /// Wet cells darken the ground through the present [`WetnessMask`].
    pub wetness: bool,
    /// Wet cells set the moisture that sand slumps at ([`SandWetnessMask`]). That changes the terrain edits of
    /// this machine: never switch it on in a lockstep or networked host.
    pub sand_angle: bool,
    /// The bodies of [`super::ShallowDiscs`] push the water.
    pub bodies: bool,
}

impl Default for ShallowCoupling {
    fn default() -> Self {
        Self {
            ground: true,
            sea: false,
            sea_sides: [true; 4],
            sea_level: None,
            strip_cells: 16,
            soak: false,
            soak_rate: 2.0e-4,
            soak_layers: Vec::new(),
            own_shore: false,
            query: false,
            wetness: false,
            sand_angle: false,
            bodies: false,
        }
    }
}

impl ShallowCoupling {
    pub(super) fn validate(&self) -> Result<(), ShallowWaterError> {
        if !(1..=STRIP_LIMIT).contains(&self.strip_cells) {
            return invalid(format!(
                "strip_cells {} is not from 1 to {STRIP_LIMIT}",
                self.strip_cells
            ));
        }
        if self.sea_level.is_some_and(|level| !level.is_finite()) {
            return invalid("the sea level is not finite");
        }
        let layers = self.soak_layers.iter().map(|layer| layer.rate);
        for rate in layers.chain([self.soak_rate]) {
            if !(0.0..=SOAK_LIMIT).contains(&rate) {
                return invalid(format!("soak rate {rate} is not from 0 to {SOAK_LIMIT} m/s"));
            }
        }
        Ok(())
    }

    /// Whether the ground's seepage differs, so that it has to be read again.
    pub(super) fn same_soak(&self, other: &Self) -> bool {
        self.soak == other.soak && self.soak_rate == other.soak_rate && self.soak_layers == other.soak_layers
    }

    /// Whether something reads the water back every few frames.
    #[must_use]
    pub fn needs_surface(&self) -> bool {
        self.query || self.wetness || self.sand_angle
    }

    /// Seepage of a terrain layer (m/s).
    #[must_use]
    pub fn layer_rate(&self, layer: &str) -> f32 {
        self.soak_layers
            .iter()
            .find(|entry| entry.layer == layer)
            .map_or(self.soak_rate, |entry| entry.rate)
    }
}

/// The sea at one point.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct SeaPoint {
    /// World height of the surface (m).
    pub height: f32,
    /// Velocity along X and Z (m/s).
    pub velocity: [f32; 2],
}

/// The sea around one window: its still level, and its surface along the window's border.
#[derive(Debug, Clone, PartialEq)]
pub struct ShallowSea {
    /// Still level (world height, m): the tide without waves. It is also the water table of the ground.
    pub level: f32,
    /// By side and row: height, velocity along X and Z, and 1 where there is sea.
    samples: [[[f32; 4]; SEA_SAMPLES]; 4 * SEA_ROWS],
}

impl ShallowSea {
    /// A sea without waves.
    #[must_use]
    pub fn still(level: f32) -> Self {
        Self {
            level,
            samples: [[[level, 0.0, 0.0, 1.0]; SEA_SAMPLES]; 4 * SEA_ROWS],
        }
    }

    /// Reads the sea at the outer and the inner edge of the strip along the sides of `window` that the sea may
    /// stand at. `at` takes world X and Z and answers `None` where there is no sea.
    #[must_use]
    pub fn sampled(
        level: f32,
        window: &ShallowWindow,
        coupling: &ShallowCoupling,
        at: impl Fn(f32, f32) -> Option<SeaPoint>,
    ) -> Self {
        let bounds = window.world_bounds();
        let half = 0.5 * window.cell_size;
        let mut sea = Self::still(level);
        for side in (0..4).filter(|side| coupling.sea_sides[*side]) {
            for row in 0..SEA_ROWS {
                let inset = half + (row as u32 * coupling.strip_cells) as f32 * window.cell_size;
                for (i, slot) in sea.samples[side * SEA_ROWS + row].iter_mut().enumerate() {
                    let t = i as f32 / (SEA_SAMPLES - 1) as f32;
                    let x = bounds[0] + t * (bounds[2] - bounds[0]);
                    let z = bounds[1] + t * (bounds[3] - bounds[1]);
                    let [x, z] = match side {
                        0 => [bounds[0] + inset, z],
                        1 => [bounds[2] - inset, z],
                        2 => [x, bounds[1] + inset],
                        _ => [x, bounds[3] - inset],
                    };
                    *slot = match at(x, z).filter(|point| point.height.is_finite()) {
                        Some(SeaPoint { height, velocity }) => [height, velocity[0], velocity[1], 1.0],
                        None => [level, 0.0, 0.0, 0.0],
                    };
                }
            }
        }
        sea
    }

    /// Highest sampled surface (world height, m).
    pub(super) fn highest(&self) -> f32 {
        self.samples
            .iter()
            .flatten()
            .map(|sample| sample[0])
            .fold(self.level, f32::max)
    }
}

/// A body that pushes the water: an upright cylinder.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ShallowDisc {
    /// World X and Z of the center (m).
    pub center: [f32; 2],
    /// Radius (m).
    pub radius: f32,
    /// World height of the underside (m). Water below it is not pushed.
    pub bottom: f32,
    /// Velocity along X and Z (m/s).
    pub velocity: [f32; 2],
}

/// Where the water came from and where it went since the window was last filled (m³). Gains are positive.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct ShallowBudget {
    /// Water when the budget started.
    pub start: f64,
    /// Water now.
    pub stored: f64,
    /// Rain, springs and drains.
    pub sources: f64,
    /// Flow through the window's border.
    pub borders: f64,
    /// Blending of the sea inside its strip.
    pub sea: f64,
    /// Seepage: negative where water soaked away, positive where it came up through the ground.
    pub soaked: f64,
    /// Water that entered or left with the window's moves.
    pub moved: f64,
}

impl ShallowBudget {
    /// Water that the entries do not explain (m³).
    #[must_use]
    pub fn error(&self) -> f64 {
        self.stored - self.start - self.sources - self.borders - self.sea - self.soaked - self.moved
    }

    /// Volumes from summed depths of cells with this area. `ledger` is in the order of the slots.
    pub(super) fn from_ledger(start: f64, stored: f64, ledger: [f64; LEDGER_SLOTS], area: f64) -> Self {
        let [sources, borders, sea, soaked, moved] = ledger.map(|depth| depth * area);
        Self {
            start: start * area,
            stored: stored * area,
            sources,
            borders,
            sea,
            soaked,
            moved,
        }
    }
}

/// Entries of the volume ledger, in the order of the shader's slots.
pub(super) const LEDGER_SLOTS: usize = 5;
pub(super) const LEDGER_SOURCES: usize = 0;
pub(super) const LEDGER_BORDERS: usize = 1;
pub(super) const LEDGER_SEA: usize = 2;
pub(super) const LEDGER_SOAK: usize = 3;
pub(super) const LEDGER_MOVED: usize = 4;

/// `ShallowCoupling` in the shader. Heights are above the window's datum.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub(super) struct CouplingParams {
    /// Sea on, seepage on, number of discs, a water table exists.
    pub modes: [u32; 4],
    /// Sea may stand at −X, +X, −Z, +Z.
    pub sea_sides: [u32; 4],
    /// Still level, frame / seep path (s/m), strip width (cells), frame (s).
    pub still: [f32; 4],
    /// Share of the body's velocity that water inside a disc takes on per substep; 1 when this frame fills the
    /// ground below the sea.
    pub disc: [f32; 4],
    /// First cell on X and Z and the end of the rectangle whose ground is refreshed.
    pub refresh: [i32; 4],
    /// Share of the sea's depth that a cell takes on this frame, by distance from the border.
    pub weights: [[f32; 4]; STRIP_LIMIT as usize / 4],
    /// Height, velocity on X and Z, and presence of the sea, by side, row and point.
    pub samples: [[f32; 4]; 4 * SEA_ROWS * SEA_SAMPLES],
    /// By disc: center from the first cell's center, radius, underside; then velocity.
    pub discs: [[f32; 4]; 2 * MAX_DISCS],
}

impl CouplingParams {
    pub(super) fn new(
        config: &ShallowWaterConfig,
        window: &ShallowWindow,
        sea: Option<&ShallowSea>,
        discs: &[ShallowDisc],
        [frame, dt]: [f32; 2],
        fill: bool,
    ) -> Self {
        let coupling = &config.coupling;
        let mut params = Self::zeroed();
        params.modes = [
            u32::from(coupling.sea && sea.is_some()),
            u32::from(coupling.soak),
            0,
            u32::from(sea.is_some()),
        ];
        params.sea_sides = coupling.sea_sides.map(u32::from);
        let level = sea.map_or(0.0, |sea| sea.level - window.datum);
        params.still = [level, frame / SEEP_PATH, coupling.strip_cells as f32, frame];
        // A relaxation strip: the share falls from 1 at the border to nearly 0 at the strip's inner edge. The
        // exponent keeps the time it takes independent of the frame rate.
        for ring in 0..coupling.strip_cells.min(STRIP_LIMIT) as usize {
            let reach = 8.0 * ring as f32 / coupling.strip_cells as f32;
            let share = 1.0 - (0.5 * reach).tanh();
            params.weights[ring / 4][ring % 4] = 1.0 - (1.0 - share).powf(frame / STRIP_SECONDS);
        }
        if let Some(sea) = sea {
            for (slot, sample) in params.samples.iter_mut().zip(sea.samples.iter().flatten()) {
                *slot = [sample[0] - window.datum, sample[1], sample[2], sample[3]];
            }
        }
        params.disc[1] = f32::from(u8::from(fill));
        if coupling.bodies {
            let first = window.cell_center(0, 0);
            let usable = |disc: &&ShallowDisc| {
                let values = [
                    disc.center[0],
                    disc.center[1],
                    disc.radius,
                    disc.bottom,
                    disc.velocity[0],
                    disc.velocity[1],
                ];
                disc.radius > 0.0 && values.iter().all(|v| v.is_finite())
            };
            for (i, disc) in discs.iter().filter(usable).take(MAX_DISCS).enumerate() {
                params.discs[2 * i] = [
                    disc.center[0] - first[0],
                    disc.center[1] - first[1],
                    disc.radius,
                    disc.bottom - window.datum,
                ];
                params.discs[2 * i + 1] = [disc.velocity[0], disc.velocity[1], 0.0, 0.0];
                params.modes[2] = i as u32 + 1;
            }
            params.disc[0] = 1.0 - (-dt / DISC_SECONDS).exp();
        }
        params
    }

    /// The sea beside the cell `along` a side, `ring` cells in from it.
    pub(super) fn sea_at(&self, side: usize, along: u32, ring: u32, size: u32) -> [f32; 4] {
        let t = (along as f32 + 0.5) / size as f32 * (SEA_SAMPLES - 1) as f32;
        let i = (t.floor() as usize).min(SEA_SAMPLES - 2);
        let f = t - i as f32;
        let across = (ring as f32 / self.still[2]).min(1.0);
        let row = |row: usize| {
            let at = (side * SEA_ROWS + row) * SEA_SAMPLES + i;
            mix4(self.samples[at], self.samples[at + 1], f)
        };
        mix4(row(0), row(1), across)
    }

    /// Whether the sea stands over a border cell with this ground.
    fn meets_sea(&self, side: usize, sea: [f32; 4], ground: f32) -> bool {
        self.modes[0] != 0 && self.sea_sides[side] != 0 && sea[3] > 0.999 && ground < sea[0]
    }

    /// Level and outward velocity of the sea at a border cell, or `None` where the side keeps its own rule.
    pub(super) fn sea_border(&self, side: usize, along: u32, size: u32, ground: f32) -> Option<[f32; 2]> {
        let sea = self.sea_at(side, along, 0, size);
        self.meets_sea(side, sea, ground).then(|| {
            let outward = if side.is_multiple_of(2) { -1.0 } else { 1.0 };
            [sea[0], outward * sea[1 + side / 2]]
        })
    }

    /// Depth after a frame of seepage. `soak` is the ground's rate (m/s).
    pub(super) fn seep(&self, ground: f32, depth: f32, soak: f32) -> f32 {
        if self.modes[1] == 0 || soak <= 0.0 {
            return depth;
        }
        let mut pull = -SEEP_PATH;
        if self.modes[3] != 0 {
            pull = (self.still[0] - (ground + depth)).clamp(-SEEP_PATH, SEEP_PATH);
        }
        (depth + soak * self.still[1] * pull).max(0.0)
    }

    /// Depth after the sea took its share of a cell in the strip.
    pub(super) fn blend_sea(&self, x: u32, z: u32, size: u32, ground: f32, depth: f32) -> f32 {
        if self.modes[0] == 0 {
            return depth;
        }
        let depth = if self.disc[1] != 0.0 {
            depth.max(self.still[0] - ground)
        } else {
            depth
        };
        let rings = [x, size - 1 - x, z, size - 1 - z];
        let mut side = 4;
        let mut ring = self.still[2] as u32;
        for (candidate, distance) in rings.into_iter().enumerate() {
            if self.sea_sides[candidate] != 0 && distance < ring {
                side = candidate;
                ring = distance;
            }
        }
        if side == 4 {
            return depth;
        }
        let along = if side < 2 { z } else { x };
        let sea = self.sea_at(side, along, ring, size);
        if !self.meets_sea(side, sea, ground) {
            return depth;
        }
        let share = self.weights[ring as usize / 4][ring as usize % 4];
        depth + share * ((sea[0] - ground) - depth)
    }

    /// Flow through a face after the bodies pushed it. `at` is the face's position from the first cell's center,
    /// `surface` the higher water surface beside it and `h` the depth of the face.
    pub(super) fn push(&self, mut q: f32, axis: usize, at: [f32; 2], surface: f32, h: f32) -> f32 {
        for i in 0..self.modes[2] as usize {
            let disc = self.discs[2 * i];
            let (dx, dz) = (at[0] - disc[0], at[1] - disc[1]);
            if dx * dx + dz * dz <= disc[2] * disc[2] && surface > disc[3] {
                q += self.disc[0] * (self.discs[2 * i + 1][axis] * h - q);
            }
        }
        q
    }
}

fn mix4(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

/// Who draws and counts the water at a point of the shore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShoreOwner {
    /// The ocean or another water body.
    Ocean,
    /// The swash strip.
    Swash,
    /// The shallow-water window.
    Shallow,
}

/// The one owner of the water at world (x, z). `shallow` is the area that the window owns
/// ([`super::ShallowWaterState::owned_area`]), `swash` the strip while it runs.
#[must_use]
pub fn shore_owner(x: f32, z: f32, shallow: Option<[f32; 4]>, swash: Option<&SwashConfig>) -> ShoreOwner {
    if shallow.is_some_and(|area| area_contains(area, x, z)) {
        ShoreOwner::Shallow
    } else if swash.is_some_and(|strip| strip.world_to_grid(x, z).is_some()) {
        ShoreOwner::Swash
    } else {
        ShoreOwner::Ocean
    }
}

/// Whether `[min_x, min_z, max_x, max_z]` holds the point. The low edges belong to the area, the high ones do not.
fn area_contains(area: [f32; 4], x: f32, z: f32) -> bool {
    x >= area[0] && z >= area[1] && x < area[2] && z < area[3]
}

/// A copy of the water that is a few frames old, for the visual query and the wetness it leaves.
#[derive(Debug, Clone, PartialEq)]
pub struct ShallowSurface {
    /// Where the window was.
    pub window: ShallowWindow,
    /// Ground above the datum, depth, and velocity along X and Z of every cell, row by row along +Z.
    pub cells: Vec<[f32; 4]>,
    /// Water clock tick of the copy.
    pub tick: u64,
}

impl ShallowSurface {
    /// Index of the cell that holds world (x, z).
    #[must_use]
    pub fn cell_at(&self, x: f32, z: f32) -> Option<usize> {
        let index = |v: f32, origin: i32| {
            let cell = (f64::from(v) / f64::from(self.window.cell_size)).floor() - f64::from(origin);
            (cell >= 0.0 && cell < f64::from(self.window.size)).then_some(cell as usize)
        };
        let [x, z] = [index(x, self.window.origin[0])?, index(z, self.window.origin[1])?];
        Some(z * self.window.size as usize + x)
    }

    /// Water depth at world (x, z), or `None` outside the window.
    #[must_use]
    pub fn depth_at(&self, x: f32, z: f32) -> Option<f32> {
        self.cells.get(self.cell_at(x, z)?).map(|cell| cell[1])
    }

    /// The visible surface at world (x, z); `None` outside the window and on dry ground.
    #[must_use]
    pub fn surface_at(&self, x: f32, z: f32) -> Option<WaterSurface> {
        let at = self.cell_at(x, z)?;
        let own = *self.cells.get(at)?;
        if own[1] <= DRY_DEPTH {
            return None;
        }
        let size = self.window.size as usize;
        let height = own[0] + own[1];
        // A dry neighbor has no surface to lean toward.
        let near = |inside: bool, at: usize| match self.cells.get(at) {
            Some(cell) if inside && cell[1] > DRY_DEPTH => cell[0] + cell[1],
            _ => height,
        };
        let (cx, cz) = (at % size, at / size);
        let span = 2.0 * self.window.cell_size;
        let slope_x = (near(cx + 1 < size, at + 1) - near(cx > 0, at.wrapping_sub(1))) / span;
        let slope_z = (near(cz + 1 < size, at + size) - near(cz > 0, at.wrapping_sub(size))) / span;
        let length = (slope_x * slope_x + slope_z * slope_z + 1.0).sqrt();
        Some(WaterSurface {
            height: self.window.datum + height,
            normal: [-slope_x / length, 1.0 / length, -slope_z / length],
            velocity: [own[2], 0.0, own[3]],
            crest_foam: 0.0,
            rest: [x, z],
            miss: 0.0,
            depth: Some(own[1]),
            shore_distance: None,
            breaking: 0.0,
            shore_foam: 0.0,
        })
    }

    /// Water in the window (m³).
    #[must_use]
    pub fn volume(&self) -> f64 {
        let side = f64::from(self.window.cell_size);
        self.cells.iter().map(|cell| f64::from(cell[1])).sum::<f64>() * side * side
    }

    /// Steps the ground's wetness by `seconds`: covered ground gets wet, bare ground dries. Texels outside the
    /// window, and those that `skip` names, keep their value.
    ///
    /// # Errors
    /// [`SandWetError`] when the mask is not a valid grid.
    pub fn wet_mask(
        &self,
        mask: &mut WetnessMask,
        seconds: f32,
        skip: impl Fn(f32, f32) -> bool,
    ) -> Result<(), SandWetError> {
        let texels = mask.wetness.len();
        if mask.reach.len() != texels || mask.last_wet_s.len() != texels {
            return Err(SandWetError::BadParams);
        }
        let (width, cell) = (mask.width.max(1) as usize, mask.cell_m);
        let mut keep = Vec::new();
        let mut depths = Vec::with_capacity(mask.wetness.len());
        for (i, wetness) in mask.wetness.iter().enumerate() {
            let x = mask.origin_x + ((i % width) as f32 + 0.5) * cell;
            let z = mask.origin_z + ((i / width) as f32 + 0.5) * cell;
            let depth = self.depth_at(x, z).filter(|_| !skip(x, z));
            if depth.is_none() {
                keep.push((i, *wetness, mask.reach[i], mask.last_wet_s[i]));
            }
            depths.push(depth.map_or(0.0, |d| if d > DRY_DEPTH { d } else { 0.0 }));
        }
        let time_s = mask.time_s + seconds;
        step_wave_wet(
            mask,
            &WaveWetInput {
                time_s,
                step: WetStep {
                    dt_s: seconds,
                    rain: 0.0,
                    weather: 0.0,
                    soften_m: crate::wave_wet::SHORE_SOFTEN_M,
                },
                depth_m: Some(&depths),
                normal_y: None,
                occlusion: None,
            },
        )?;
        for (i, wetness, reach, last_wet) in keep {
            mask.wetness[i] = wetness;
            mask.reach[i] = reach;
            mask.last_wet_s[i] = last_wet;
        }
        Ok(())
    }
}

/// Moisture of every terrain sample from `wetness`, for the angle that sand slumps at. Samples that the wetness
/// grid does not cover keep their value in `before`, or are dry.
#[must_use]
pub fn sand_moisture(
    map: &TerrainMap,
    wetness: &WetnessMask,
    before: Option<&SandWetnessMask>,
) -> Option<SandWetnessMask> {
    let _span = tracing::info_span!("shallow_sand_moisture").entered();
    let (width, height) = (map.width(), map.height());
    let mut moisture = match before.filter(|mask| mask.matches_grid(width, height)) {
        Some(mask) => mask.moisture_milli.clone(),
        None => vec![0; width as usize * height as usize],
    };
    let end = [
        wetness.origin_x + wetness.width as f32 * wetness.cell_m,
        wetness.origin_z + wetness.depth as f32 * wetness.cell_m,
    ];
    let low = map.world_to_grid(wetness.origin_x, wetness.origin_z);
    let high = map.world_to_grid(end[0], end[1]);
    let range = |axis: usize, count: u32| {
        let last = high[axis].floor().max(-1.0) + 1.0;
        (low[axis].ceil().max(0.0) as u32).min(count)..(last as u32).min(count)
    };
    for row in range(1, height) {
        for column in range(0, width) {
            let [x, z] = map.sample_to_world(column, row);
            if x < end[0] && z < end[1] {
                let milli = (wetness.sample(x, z).clamp(0.0, 1.0) * 1000.0).round() as u16;
                moisture[row as usize * width as usize + column as usize] = milli;
            }
        }
    }
    SandWetnessMask::try_new(width, height, moisture).ok()
}
