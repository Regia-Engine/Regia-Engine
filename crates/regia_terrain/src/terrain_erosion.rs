// SPDX-License-Identifier: MPL-2.0
//! Whole-terrain erosion that writes maps (spec 82 § 16, ADR-16079): water and slope failure in one
//! run, over a full terrain or a region with a simulated border, with progress and cancel.
//!
//! A run has two parts that share one height grid:
//!
//! - **Water**: the pipe-model grid of [`crate::erosion_maps`], with a rain pattern and an optional
//!   still water level (a sea or lake that takes water and sediment in). The sediment capacity uses
//!   the bed slope along the flow and grows with the depth up to a channel depth, so cutting gathers
//!   in channels.
//! - **Slope settling**: material above its talus angle slides to the neighbor below. A pair of
//!   neighbors whose drop exceeds the talus step moves half of the excess, which is the orthogonal
//!   projection of the two heights onto the set "this pair is stable". Cycling through all pairs is
//!   the method of successive projections (Bregman 1965), so the sweeps converge to a surface on
//!   which every pair is stable, and each move takes from one sample exactly what it gives to the
//!   other. Eight neighbors with distance-scaled steps keep a sand pile close to a cone. The talus
//!   criterion is Musgrave, Kolb and Mace (1989); running it on the water grid between water steps
//!   follows Jakó and Tóth (2011).
//!
//! Pairs are visited in eight groups of disjoint pairs, and every sample draws its rain from a
//! stream keyed by row and step, so output bytes do not depend on the thread count.
//!
//! The run returns seven maps ([`TerrainErosionMap`]) whose ids are stable: layer and scatter rules
//! name a map by id. Four of them account for every height change:
//! `after - before = deposit - wear + talus - slope_failure`.

use std::borrow::Cow;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use regia_core::math::det_tan;

use crate::bake_report::{BakeError, BakeReport};
use crate::erosion_maps::{
    Cell, GridErosionParams, GridSolver, MaskCurve, QuantizedMask, StepInput, check_grid, check_grid_params,
    contributing_area, elapsed_ms, invalid, one_step_report, quantize_mask_with_scale, refuse_over,
    worker_threads,
};
use crate::layers::MAX_LAYERS;
use crate::noise::fbm2;

/// Water steps one run may take.
pub const MAX_WATER_STEPS: u32 = 10_000;
/// Settling sweeps one run may take.
pub const MAX_SETTLE_SWEEPS: u32 = 20_000;
/// Largest talus angle, degrees. Steeper settings would not limit a height grid in practice.
pub const MAX_TALUS_DEG: f32 = 85.0;
/// Memory limit of an interactive editor run, bytes (4 GiB). The editor is desktop-only, so this is
/// above the graph-run limit of [`PlatformClass`](crate::bake_report::PlatformClass).
pub const EDITOR_EROSION_BUDGET: u64 = 4 << 30;

/// Ground materials with a typical angle of repose, for the talus table.
///
/// The angles are rounded values from the range soil-mechanics handbooks list for each material;
/// rock stands by cohesion, not friction, so its value is a look choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TalusMaterial {
    /// Dry sand, 33°.
    DrySand,
    /// Gravel and scree, 38°.
    Gravel,
    /// Earth and turf, 42°.
    Soil,
    /// Damp sand, 45°.
    DampSand,
    /// Weathered rock, 65°.
    Rock,
}

impl TalusMaterial {
    /// Every material, in table order.
    pub const ALL: [Self; 5] = [
        Self::DrySand,
        Self::Gravel,
        Self::Soil,
        Self::DampSand,
        Self::Rock,
    ];

    /// Stable id.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::DrySand => "dry_sand",
            Self::Gravel => "gravel",
            Self::Soil => "soil",
            Self::DampSand => "damp_sand",
            Self::Rock => "rock",
        }
    }

    /// The material with this id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.id() == id)
    }

    /// Talus angle from horizontal, degrees.
    #[must_use]
    pub const fn angle_deg(self) -> f32 {
        match self {
            Self::DrySand => 33.0,
            Self::Gravel => 38.0,
            Self::Soil => 42.0,
            Self::DampSand => 45.0,
            Self::Rock => 65.0,
        }
    }

    /// The material a terrain layer's name suggests, for filling the talus table before the user
    /// changes it.
    #[must_use]
    pub fn from_layer_name(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| name.contains(w));
        if has(&["gravel", "scree", "pebble", "shingle", "rubble"]) {
            Some(Self::Gravel)
        } else if has(&["rock", "cliff", "stone", "granite", "basalt"]) {
            Some(Self::Rock)
        } else if has(&["damp", "wet sand", "wet_sand"]) {
            Some(Self::DampSand)
        } else if has(&["sand", "dune", "beach"]) {
            Some(Self::DrySand)
        } else if has(&["soil", "dirt", "mud", "grass", "earth", "forest", "moss"]) {
            Some(Self::Soil)
        } else {
            None
        }
    }
}

/// Where rain falls. Every pattern averages the same amount over the simulated area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RainPattern {
    /// The same expected rain everywhere.
    Uniform,
    /// Showers: smooth noise with patches about `scale_m` meters across.
    Patches {
        /// Patch size, meters.
        scale_m: f32,
    },
    /// More rain on high ground, so channels start on the ridges.
    Highland,
}

impl RainPattern {
    /// Stable id.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Uniform => "uniform",
            Self::Patches { .. } => "patches",
            Self::Highland => "highland",
        }
    }
}

/// Settings of one terrain erosion run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainErosionParams {
    /// Water steps (0 runs the settling only).
    pub iterations: u32,
    /// Time step of the water grid, seconds.
    pub dt: f32,
    /// Rain per step, meters of water.
    pub rain: f32,
    /// Random variation of the rain of each sample and step, `0..=1`.
    pub rain_jitter: f32,
    /// Where the rain falls.
    pub rain_pattern: RainPattern,
    /// Fraction of the water that evaporates each step, `0..=1`.
    pub evaporate: f32,
    /// Sediment capacity factor.
    pub capacity: f32,
    /// Smallest slope sine the capacity uses, `0..=1`.
    pub min_tilt: f32,
    /// Water depth at which the capacity reaches its full value, meters. Shallower water carries in
    /// proportion to its depth, so the cutting gathers where the water does; 0 lets a thin sheet
    /// cut as hard as a channel.
    pub channel_depth_m: f32,
    /// Fraction of the free capacity dissolved each step, `0..=1`.
    pub erode_rate: f32,
    /// Fraction of the excess sediment laid down each step, `0..=1`.
    pub deposit_rate: f32,
    /// Talus angle where no material raster is given, and of materials without their own angle,
    /// degrees.
    pub talus_deg: f32,
    /// Talus angle per material index, degrees.
    pub material_talus_deg: [Option<f32>; MAX_LAYERS],
    /// Run one settling sweep after every this many water steps (0: only at the end).
    pub settle_every: u32,
    /// Most settling sweeps after the water. The run stops earlier once the surface is stable.
    pub settle_sweeps: u32,
    /// A pair counts as stable when its drop is at most this far above its talus step, meters.
    pub settle_tolerance_m: f32,
    /// Height of a still water body (sea or lake), meters.
    pub water_level: Option<f32>,
    /// Distance over which wet ground dries out away from water, meters.
    pub wet_reach_m: f32,
    /// Height above the water at which the ground is dry, meters.
    pub wet_rise_m: f32,
    /// Seed of the rain.
    pub seed: u64,
    /// Worker threads; 0 uses the host's, up to 8. The result does not depend on it.
    pub threads: u32,
}

impl Default for TerrainErosionParams {
    fn default() -> Self {
        ErosionPreset::LightWeathering.params()
    }
}

/// Ready-made settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErosionPreset {
    /// Softens fresh sculpting: small gullies and a little scree.
    LightWeathering,
    /// Cuts channels from the ridges down and fills the valley floors.
    RiverCarving,
    /// Lets loose sand slide to its angle of repose, with a light rain for the wetness map.
    SandSettle,
}

impl ErosionPreset {
    /// Every preset, in menu order.
    pub const ALL: [Self; 3] = [Self::LightWeathering, Self::RiverCarving, Self::SandSettle];

    /// Stable id.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::LightWeathering => "light_weathering",
            Self::RiverCarving => "river_carving",
            Self::SandSettle => "sand_settle",
        }
    }

    /// The preset with this id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }

    /// The preset's settings.
    #[must_use]
    pub fn params(self) -> TerrainErosionParams {
        let light = TerrainErosionParams {
            iterations: 120,
            dt: 0.05,
            rain: 0.004,
            rain_jitter: 0.5,
            rain_pattern: RainPattern::Uniform,
            evaporate: 0.03,
            capacity: 0.05,
            min_tilt: 0.05,
            channel_depth_m: 0.2,
            erode_rate: 0.1,
            deposit_rate: 0.1,
            talus_deg: 50.0,
            material_talus_deg: [None; MAX_LAYERS],
            settle_every: 8,
            settle_sweeps: 60,
            settle_tolerance_m: 0.005,
            water_level: None,
            wet_reach_m: 6.0,
            wet_rise_m: 0.6,
            seed: 1,
            threads: 0,
        };
        match self {
            Self::LightWeathering => light,
            Self::RiverCarving => TerrainErosionParams {
                iterations: 1_000,
                rain: 0.002,
                rain_pattern: RainPattern::Highland,
                evaporate: 0.005,
                capacity: 0.1,
                channel_depth_m: 0.5,
                erode_rate: 0.05,
                deposit_rate: 0.05,
                talus_deg: 48.0,
                settle_every: 4,
                settle_sweeps: 200,
                ..light
            },
            Self::SandSettle => TerrainErosionParams {
                iterations: 40,
                rain: 0.002,
                capacity: 0.02,
                talus_deg: TalusMaterial::DrySand.angle_deg(),
                settle_every: 1,
                settle_sweeps: 2_000,
                settle_tolerance_m: 0.002,
                wet_reach_m: 12.0,
                wet_rise_m: 0.8,
                ..light
            },
        }
    }
}

impl TerrainErosionParams {
    fn grid(&self, cell_m: f32) -> GridErosionParams {
        GridErosionParams {
            iterations: self.iterations,
            dt: self.dt,
            cell_m,
            pipe_area: cell_m * cell_m,
            rain: self.rain,
            rain_jitter: self.rain_jitter,
            capacity: self.capacity,
            min_tilt: self.min_tilt,
            erode_rate: self.erode_rate,
            deposit_rate: self.deposit_rate,
            evaporate: self.evaporate,
            threads: self.threads,
            ..GridErosionParams::default()
        }
    }

    /// Checks every setting for a terrain with `cell_m` meters between samples.
    ///
    /// # Errors
    /// [`BakeError::InvalidParams`] naming the first setting out of range.
    pub fn validate(&self, cell_m: f32) -> Result<(), BakeError> {
        check_grid_params(&self.grid(cell_m))?;
        if self.iterations > MAX_WATER_STEPS {
            return Err(invalid(
                "iterations",
                format!("must be at most {MAX_WATER_STEPS}"),
            ));
        }
        if self.settle_sweeps > MAX_SETTLE_SWEEPS {
            return Err(invalid(
                "settle_sweeps",
                format!("must be at most {MAX_SETTLE_SWEEPS}"),
            ));
        }
        let angle = |param, deg: f32| {
            if deg > 0.0 && deg <= MAX_TALUS_DEG {
                Ok(())
            } else {
                Err(invalid(
                    param,
                    format!("must be above 0 and at most {MAX_TALUS_DEG}"),
                ))
            }
        };
        angle("talus_deg", self.talus_deg)?;
        for deg in self.material_talus_deg.into_iter().flatten() {
            angle("material_talus_deg", deg)?;
        }
        for (param, value) in [
            ("settle_tolerance_m", self.settle_tolerance_m),
            ("wet_reach_m", self.wet_reach_m),
            ("wet_rise_m", self.wet_rise_m),
        ] {
            if !value.is_finite() || value <= 0.0 {
                return Err(invalid(param, "must be finite and above 0"));
            }
        }
        if !self.channel_depth_m.is_finite() || self.channel_depth_m < 0.0 {
            return Err(invalid("channel_depth_m", "must be finite and not negative"));
        }
        if self.water_level.is_some_and(|level| !level.is_finite()) {
            return Err(invalid("water_level", "must be finite"));
        }
        if let RainPattern::Patches { scale_m } = self.rain_pattern
            && (!scale_m.is_finite() || scale_m <= 0.0)
        {
            return Err(invalid("rain_scale_m", "must be finite and above 0"));
        }
        Ok(())
    }
}

/// A region of a terrain and the larger window the run simulates around it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErosionWindow {
    /// `[column, row, width, height]` of the region that changes, in terrain samples.
    pub rect: [u32; 4],
    /// `[column, row, width, height]` simulated: the region with its border, in terrain samples.
    pub window: [u32; 4],
    /// Which sides of the region (left, right, top, bottom) meet ground that keeps its heights.
    pub open: [bool; 4],
}

impl ErosionWindow {
    /// The window for `rect` with `padding` samples around it, cut at the edge of a terrain of
    /// `size` samples.
    ///
    /// # Errors
    /// [`BakeError::InvalidParams`] when the region is empty or leaves the terrain, or when the
    /// window is under 3 samples on a side.
    pub fn new(size: [u32; 2], rect: [u32; 4], padding: u32) -> Result<Self, BakeError> {
        let [col, row, w, h] = rect;
        let (Some(col_end), Some(row_end)) = (col.checked_add(w), row.checked_add(h)) else {
            return Err(invalid("rect", "leaves the terrain"));
        };
        if w == 0 || h == 0 || col_end > size[0] || row_end > size[1] {
            return Err(invalid("rect", "must be non-empty and inside the terrain"));
        }
        let (c0, r0) = (col.saturating_sub(padding), row.saturating_sub(padding));
        let c1 = col_end.saturating_add(padding).min(size[0]);
        let r1 = row_end.saturating_add(padding).min(size[1]);
        if c1 - c0 < 3 || r1 - r0 < 3 {
            return Err(invalid("rect", "needs at least 3 samples a side with its border"));
        }
        Ok(Self {
            rect,
            window: [c0, r0, c1 - c0, r1 - r0],
            open: [col > 0, col_end < size[0], row > 0, row_end < size[1]],
        })
    }

    /// The whole terrain.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn full(size: [u32; 2]) -> Result<Self, BakeError> {
        Self::new(size, [0, 0, size[0], size[1]], 0)
    }

    /// How much of the change sample `(x, z)` of the region takes: 1 inside, easing to 0 over
    /// `feather` samples toward each open side, so the region meets its surroundings.
    fn edge_weight(&self, x: u32, z: u32, feather: u32) -> f32 {
        if feather == 0 {
            return 1.0;
        }
        let [_, _, w, h] = self.rect;
        let mut near = u32::MAX;
        for (open, distance) in self.open.into_iter().zip([x, w - 1 - x, z, h - 1 - z]) {
            if open {
                near = near.min(distance);
            }
        }
        if near >= feather {
            return 1.0;
        }
        let t = near as f32 / feather as f32;
        t * t * (3.0 - 2.0 * t)
    }
}

/// What a run reads.
#[derive(Clone, Copy, Debug)]
pub struct ErosionInput<'a> {
    /// Heights of the window, meters, row-major.
    pub heights: &'a [f32],
    /// Meters between samples.
    pub cell_m: f32,
    /// Material index per window sample, for [`TerrainErosionParams::material_talus_deg`].
    pub material: Option<&'a [u8]>,
    /// How much of the change each sample of the **region** takes, `0..=1`.
    pub mask: Option<&'a [f32]>,
    /// Samples over which the change eases out toward the region's open sides.
    pub feather: u32,
}

/// A map of a run. The ids are stable: rules refer to a map by id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerrainErosionMap {
    /// Flow accumulation: the water that ran through each sample, m³, so channels stand out and
    /// still pools do not. A run without water steps gives the contributing area in samples.
    Flow,
    /// How wet the ground is, `0..=1`: 1 in channels, pools and under the water level, falling to 0
    /// over the wet reach and rise.
    Wetness,
    /// Sediment laid down by water, meters.
    Deposit,
    /// Ground removed by water, meters.
    Wear,
    /// Scree and sand that slope failure brought to rest here, meters.
    Talus,
    /// Ground lost to slope failure, meters.
    SlopeFailure,
    /// Loose material: everything laid down less everything removed, never below 0, meters.
    Loose,
}

impl TerrainErosionMap {
    /// Every map, in list order.
    pub const ALL: [Self; 7] = [
        Self::Flow,
        Self::Wetness,
        Self::Deposit,
        Self::Wear,
        Self::Talus,
        Self::SlopeFailure,
        Self::Loose,
    ];

    /// Stable id, also the file stem of a saved mask.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Flow => "flow",
            Self::Wetness => "wetness",
            Self::Deposit => "deposit",
            Self::Wear => "wear",
            Self::Talus => "talus",
            Self::SlopeFailure => "slope_failure",
            Self::Loose => "loose",
        }
    }

    /// The map with this id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.id() == id)
    }

    /// Unit of the values, for a run that had water steps or not.
    #[must_use]
    pub const fn unit(self, water: bool) -> &'static str {
        match self {
            Self::Flow if water => "m3",
            Self::Flow => "samples",
            Self::Wetness => "ratio",
            _ => "m",
        }
    }

    /// How values become mask intensities.
    #[must_use]
    pub const fn curve(self) -> MaskCurve {
        match self {
            Self::Flow => MaskCurve::Square,
            _ => MaskCurve::Linear,
        }
    }

    /// The value that always reads as full intensity, for a map with an absolute range.
    #[must_use]
    pub const fn fixed_scale(self) -> Option<f32> {
        match self {
            Self::Wetness => Some(1.0),
            _ => None,
        }
    }
}

/// The maps of a run, or of a whole terrain put together from runs.
#[derive(Clone, Debug, PartialEq)]
pub struct ErosionMapSet {
    size: [u32; 2],
    /// Whether the flow map holds water volume (a run with water steps).
    water: bool,
    flow: Vec<f32>,
    wetness: Vec<f32>,
    deposit: Vec<f32>,
    wear: Vec<f32>,
    /// Net height change by slope failure: positive at rest, negative where it broke away.
    slide: Vec<f32>,
}

impl ErosionMapSet {
    /// Empty (all zero) maps of `size` samples.
    #[must_use]
    pub fn zeros(size: [u32; 2]) -> Self {
        let n = size[0] as usize * size[1] as usize;
        Self {
            size,
            water: false,
            flow: vec![0.0; n],
            wetness: vec![0.0; n],
            deposit: vec![0.0; n],
            wear: vec![0.0; n],
            slide: vec![0.0; n],
        }
    }

    /// `[columns, rows]`.
    #[must_use]
    pub fn size(&self) -> [u32; 2] {
        self.size
    }

    /// Unit of `map` in this set.
    #[must_use]
    pub fn unit(&self, map: TerrainErosionMap) -> &'static str {
        map.unit(self.water)
    }

    /// Row-major values of `map`.
    #[must_use]
    pub fn values(&self, map: TerrainErosionMap) -> Cow<'_, [f32]> {
        match map {
            TerrainErosionMap::Flow => Cow::Borrowed(&self.flow),
            TerrainErosionMap::Wetness => Cow::Borrowed(&self.wetness),
            TerrainErosionMap::Deposit => Cow::Borrowed(&self.deposit),
            TerrainErosionMap::Wear => Cow::Borrowed(&self.wear),
            TerrainErosionMap::Talus => Cow::Owned(self.slide.iter().map(|v| v.max(0.0)).collect()),
            TerrainErosionMap::SlopeFailure => Cow::Owned(self.slide.iter().map(|v| (-v).max(0.0)).collect()),
            TerrainErosionMap::Loose => Cow::Owned(
                self.deposit
                    .iter()
                    .zip(&self.wear)
                    .zip(&self.slide)
                    .map(|((d, w), s)| (d - w + s).max(0.0))
                    .collect(),
            ),
        }
    }

    /// Replaces the samples under `part`, placed with its first sample at `at`.
    ///
    /// # Errors
    /// [`BakeError::InvalidParams`] when `part` leaves this set.
    pub fn paste(&mut self, part: &Self, at: [u32; 2]) -> Result<(), BakeError> {
        let fits = |k: usize| {
            at[k]
                .checked_add(part.size[k])
                .is_some_and(|end| end <= self.size[k])
        };
        if !fits(0) || !fits(1) {
            return Err(invalid("rect", "the part leaves the map"));
        }
        let (w, pw) = (self.size[0] as usize, part.size[0] as usize);
        if pw == 0 {
            return Ok(());
        }
        let start = at[1] as usize * w + at[0] as usize;
        for (to, from) in [
            (&mut self.flow, &part.flow),
            (&mut self.wetness, &part.wetness),
            (&mut self.deposit, &part.deposit),
            (&mut self.wear, &part.wear),
            (&mut self.slide, &part.slide),
        ] {
            for (r, row) in from.chunks_exact(pw).enumerate() {
                let i = start + r * w;
                to[i..i + pw].copy_from_slice(row);
            }
        }
        self.water = part.water;
        Ok(())
    }

    /// `map` as a 16-bit mask in the raster format mask rules read. Wetness is absolute; the other
    /// maps are scaled by their largest value, which the result carries as `scale`.
    ///
    /// # Errors
    /// As [`crate::quantize_mask`].
    pub fn mask(&self, map: TerrainErosionMap) -> Result<QuantizedMask, BakeError> {
        quantize_mask_with_scale(&self.values(map), self.size, map.curve(), map.fixed_scale())
    }

    /// Summary of `map`.
    #[must_use]
    pub fn stats(&self, map: TerrainErosionMap) -> ErosionMapStats {
        ErosionMapStats::of(&self.values(map))
    }
}

/// Summary of one map's values.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ErosionMapStats {
    /// Smallest value.
    pub min: f32,
    /// Largest value.
    pub max: f32,
    /// Mean value.
    pub mean: f64,
    /// Median, to 1/1024 of the largest value.
    pub p50: f32,
    /// 95th percentile, to 1/1024 of the largest value.
    pub p95: f32,
    /// Fraction of samples above 1 % of the largest value.
    pub coverage: f64,
}

impl ErosionMapStats {
    /// The summary of `values`, which are finite and not negative.
    #[must_use]
    pub fn of(values: &[f32]) -> Self {
        const BINS: usize = 1024;
        if values.is_empty() {
            return Self::default();
        }
        let (mut min, mut max, mut sum) = (f32::INFINITY, 0.0f32, 0.0f64);
        for v in values {
            min = min.min(*v);
            max = max.max(*v);
            sum += f64::from(*v);
        }
        let n = values.len() as f64;
        let mut stats = Self {
            min,
            max,
            mean: sum / n,
            ..Self::default()
        };
        if max <= 0.0 {
            return stats;
        }
        let mut bins = [0u64; BINS];
        let mut above = 0u64;
        for v in values {
            let t = v / max;
            bins[((t * BINS as f32) as usize).min(BINS - 1)] += 1;
            above += u64::from(t > 0.01);
        }
        stats.coverage = above as f64 / n;
        let quantile = |q: f64| {
            let want = q * n;
            let mut seen = 0u64;
            for (k, count) in bins.iter().enumerate() {
                seen += count;
                if seen as f64 >= want {
                    // The lowest bin reads as 0, so a mostly empty map has a zero median.
                    return max * k as f32 / BINS as f32;
                }
            }
            max
        };
        stats.p50 = quantile(0.5);
        stats.p95 = quantile(0.95);
        stats
    }
}

/// Numbers of a finished run. Sums are over the simulated window, in meters times samples.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ErosionStats {
    /// Water steps taken.
    pub water_steps: u32,
    /// Settling sweeps taken, during and after the water.
    pub settle_sweeps: u32,
    /// Whether every pair of neighbors ended within the tolerance of its talus step.
    pub settled: bool,
    /// Largest drop above its talus step left between two neighbors, meters.
    pub max_excess_m: f64,
    /// Sum of heights before the run.
    pub height_sum_before: f64,
    /// Sum of heights after the run, before the mask and the eased border.
    pub height_sum_after: f64,
    /// Ground dissolved by water.
    pub dissolved: f64,
    /// Sediment laid down by water.
    pub deposited: f64,
    /// Samples of the region whose height changed.
    pub changed: u64,
}

/// A finished run.
#[derive(Clone, Debug)]
pub struct TerrainErosion {
    /// New heights of the region, meters, row-major.
    pub heights: Vec<f32>,
    /// Maps of the region.
    pub maps: ErosionMapSet,
    /// Run numbers.
    pub stats: ErosionStats,
    /// Time and estimated memory (step id `terrain_erosion`).
    pub report: BakeReport,
}

/// Why a run returned nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum TerrainErosionError {
    /// Bad input or too much memory.
    Bake(BakeError),
    /// The progress callback asked to stop.
    Canceled,
}

impl From<BakeError> for TerrainErosionError {
    fn from(error: BakeError) -> Self {
        Self::Bake(error)
    }
}

impl std::fmt::Display for TerrainErosionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bake(error) => error.fmt(f),
            Self::Canceled => f.write_str("canceled"),
        }
    }
}

impl std::error::Error for TerrainErosionError {}

/// What a run is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErosionStage {
    /// Water steps.
    Water,
    /// Settling sweeps.
    Settle,
    /// Building the maps.
    Maps,
}

/// Estimated peak memory of a run over a window of `size` samples, bytes.
#[must_use]
pub fn terrain_erosion_peak_bytes(size: [u32; 2]) -> u64 {
    // Water grid 56 (input included), slide 4, water presence 4, rain weight 4, material 1; the
    // maps reuse the space of the transport buffers freed before them.
    u64::from(size[0]) * u64::from(size[1]) * 72
}

/// A height the settling sweeps can move.
trait Column: Send {
    fn height(&mut self) -> &mut f64;
}

impl Column for Cell {
    fn height(&mut self) -> &mut f64 {
        &mut self.b
    }
}

/// Talus steps per material: the largest stable drop to an edge neighbor and to a diagonal one.
struct TalusSteps {
    axis: [f64; MAX_LAYERS],
    diagonal: [f64; MAX_LAYERS],
}

impl TalusSteps {
    fn new(p: &TerrainErosionParams, cell_m: f32) -> Self {
        let mut axis = [0.0; MAX_LAYERS];
        let mut diagonal = [0.0; MAX_LAYERS];
        for (k, (a, d)) in axis.iter_mut().zip(&mut diagonal).enumerate() {
            let deg = p.material_talus_deg[k].unwrap_or(p.talus_deg);
            *a = f64::from(cell_m) * f64::from(det_tan(deg.to_radians()));
            *d = *a * std::f64::consts::SQRT_2;
        }
        Self { axis, diagonal }
    }
}

/// Makes one pair stable by moving half of its excess down. Returns the excess found.
#[inline]
fn settle_pair<C: Column>(
    a: &mut C,
    b: &mut C,
    slide_a: &mut f32,
    slide_b: &mut f32,
    step_a: f64,
    step_b: f64,
) -> f64 {
    let (ha, hb) = (a.height(), b.height());
    let drop = *ha - *hb;
    if drop > step_a {
        let moved = (drop - step_a) * 0.5;
        *ha -= moved;
        *hb += moved;
        *slide_a -= moved as f32;
        *slide_b += moved as f32;
        moved * 2.0
    } else if -drop > step_b {
        let moved = (-drop - step_b) * 0.5;
        *ha += moved;
        *hb -= moved;
        *slide_a += moved as f32;
        *slide_b -= moved as f32;
        moved * 2.0
    } else {
        0.0
    }
}

/// One settling sweep over all neighbor pairs. Returns the largest excess it found.
///
/// The pairs of one parity never share a sample, and the pairs across rows only join a row to the
/// next one, so whole rows (then blocks of two rows) run in parallel with the same result.
fn settle_sweep<C: Column>(
    threads: usize,
    w: usize,
    cells: &mut [C],
    slide: &mut [f32],
    material: Option<&[u8]>,
    steps: &TalusSteps,
) -> f64 {
    // The bits of non-negative floats order like the floats, so an integer maximum collects the
    // result of all bands in any order.
    let worst = AtomicU64::new(0);
    let kind = |i: usize| material.map_or(0, |m| usize::from(m[i]).min(MAX_LAYERS - 1));
    bands(threads, w, 1, 0, cells, slide, |first, cells, slide| {
        let mut found = 0.0f64;
        for (r, (row, slides)) in cells.chunks_mut(w).zip(slide.chunks_mut(w)).enumerate() {
            let base = (first + r) * w;
            for parity in 0..2usize {
                let pairs = row[parity..].as_chunks_mut::<2>().0.iter_mut();
                let slid = slides[parity..].as_chunks_mut::<2>().0.iter_mut();
                for (k, ([a, b], [sa, sb])) in pairs.zip(slid).enumerate() {
                    let i = base + parity + k * 2;
                    let excess = settle_pair(a, b, sa, sb, steps.axis[kind(i)], steps.axis[kind(i + 1)]);
                    found = found.max(excess);
                }
            }
        }
        worst.fetch_max(found.to_bits(), Ordering::Relaxed);
    });
    for parity in 0..2usize {
        bands(threads, w, 2, parity, cells, slide, |first, cells, slide| {
            let mut found = 0.0f64;
            for (block, (rows, slides)) in cells
                .chunks_exact_mut(w * 2)
                .zip(slide.chunks_exact_mut(w * 2))
                .enumerate()
            {
                let base = (first + block * 2) * w;
                let (upper, lower) = rows.split_at_mut(w);
                let (slide_up, slide_low) = slides.split_at_mut(w);
                // Straight down, then down-right, then down-left.
                for (from, to, table) in [
                    (0usize, 0usize, &steps.axis),
                    (0, 1, &steps.diagonal),
                    (1, 0, &steps.diagonal),
                ] {
                    let n = w - from.max(to);
                    for k in 0..n {
                        let (x, y) = (k + from, k + to);
                        let excess = settle_pair(
                            &mut upper[x],
                            &mut lower[y],
                            &mut slide_up[x],
                            &mut slide_low[y],
                            table[kind(base + x)],
                            table[kind(base + w + y)],
                        );
                        found = found.max(excess);
                    }
                }
            }
            worst.fetch_max(found.to_bits(), Ordering::Relaxed);
        });
    }
    f64::from_bits(worst.into_inner())
}

/// Runs `f(first_row, cells, slide)` over bands of rows from row `skip` on. Each band holds a
/// multiple of `block` rows; the rest after the last whole block goes to the last band.
fn bands<C: Send>(
    threads: usize,
    w: usize,
    block: usize,
    skip: usize,
    cells: &mut [C],
    slide: &mut [f32],
    f: impl Fn(usize, &mut [C], &mut [f32]) + Sync,
) {
    let cells = &mut cells[skip * w..];
    let slide = &mut slide[skip * w..];
    let rows = cells.len() / w;
    if threads <= 1 || rows < block * 2 {
        f(skip, cells, slide);
        return;
    }
    let per_band = (rows / block).div_ceil(threads) * block;
    std::thread::scope(|scope| {
        for (k, (c, s)) in cells
            .chunks_mut(per_band * w)
            .zip(slide.chunks_mut(per_band * w))
            .enumerate()
        {
            let f = &f;
            scope.spawn(move || f(skip + k * per_band, c, s));
        }
    });
}

/// The largest drop above its talus step between two neighbors, meters.
fn max_excess(cells: &[Cell], [w, h]: [usize; 2], material: Option<&[u8]>, steps: &TalusSteps) -> f64 {
    let kind = |i: usize| material.map_or(0, |m| usize::from(m[i]).min(MAX_LAYERS - 1));
    let mut worst = 0.0f64;
    let mut check = |i: usize, j: usize, table: &[f64; MAX_LAYERS]| {
        let drop = cells[i].b - cells[j].b;
        worst = worst.max(drop - table[kind(i)]).max(-drop - table[kind(j)]);
    };
    for z in 0..h {
        for x in 0..w {
            let i = z * w + x;
            if x + 1 < w {
                check(i, i + 1, &steps.axis);
            }
            if z + 1 < h {
                check(i, i + w, &steps.axis);
                if x + 1 < w {
                    check(i, i + w + 1, &steps.diagonal);
                }
                if x > 0 {
                    check(i, i + w - 1, &steps.diagonal);
                }
            }
        }
    }
    worst
}

/// Rain multipliers of the window, averaging 1.
fn rain_weights(p: &TerrainErosionParams, input: &ErosionInput<'_>, window: [u32; 4]) -> Option<Vec<f32>> {
    let [col, row, w, _] = window;
    let mut weights: Vec<f32> = match p.rain_pattern {
        RainPattern::Uniform => return None,
        RainPattern::Patches { scale_m } => {
            let step = input.cell_m / scale_m;
            let seed = (p.seed ^ (p.seed >> 32)) as u32;
            (0..input.heights.len())
                .map(|i| {
                    // Terrain coordinates, so a region run sees the showers of a full run.
                    let x = col as f32 + (i % w as usize) as f32;
                    let z = row as f32 + (i / w as usize) as f32;
                    let n = fbm2(x * step, z * step, seed);
                    n * n
                })
                .collect()
        }
        RainPattern::Highland => {
            let (lo, hi) = input
                .heights
                .iter()
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), h| {
                    (lo.min(*h), hi.max(*h))
                });
            if hi <= lo {
                return None;
            }
            input.heights.iter().map(|h| 0.1 + (h - lo) / (hi - lo)).collect()
        }
    };
    let mean = weights.iter().map(|v| f64::from(*v)).sum::<f64>() / weights.len() as f64;
    if mean <= 0.0 {
        return None;
    }
    for v in &mut weights {
        *v = (f64::from(*v) / mean) as f32;
    }
    Some(weights)
}

/// Spreads wetness from wet samples over dry ground. One step costs its length over `reach` plus
/// its climb over `rise`; water seeps down for free. Sweeps in alternating raster order reach the
/// cheapest path for the short distances a wet band spans.
fn seep(wet: &mut [f32], cells: &[Cell], [w, h]: [usize; 2], cell_m: f64, reach: f64, rise: f64) {
    const ROUNDS: usize = 4;
    let axis = (cell_m / reach) as f32;
    let diagonal = (cell_m * std::f64::consts::SQRT_2 / reach) as f32;
    for _ in 0..ROUNDS {
        let mut changed = false;
        let mut pull = |i: usize, j: usize, length: f32| {
            let climb = ((cells[i].b - cells[j].b).max(0.0) / rise) as f32;
            let reached = wet[j] - length - climb;
            if reached > wet[i] {
                wet[i] = reached;
                changed = true;
            }
        };
        for z in 0..h {
            for x in 0..w {
                let i = z * w + x;
                if x > 0 {
                    pull(i, i - 1, axis);
                }
                if z > 0 {
                    pull(i, i - w, axis);
                    if x > 0 {
                        pull(i, i - w - 1, diagonal);
                    }
                    if x + 1 < w {
                        pull(i, i - w + 1, diagonal);
                    }
                }
            }
        }
        for z in (0..h).rev() {
            for x in (0..w).rev() {
                let i = z * w + x;
                if x + 1 < w {
                    pull(i, i + 1, axis);
                }
                if z + 1 < h {
                    pull(i, i + w, axis);
                    if x + 1 < w {
                        pull(i, i + w + 1, diagonal);
                    }
                    if x > 0 {
                        pull(i, i + w - 1, diagonal);
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
}

/// Wetness of the window: standing and running water against the depth a flat, closed sample would
/// hold (`flat_depth`), everything under the water level, and the seep around both.
fn wetness(
    presence: &[f32],
    flat_depth: f64,
    cells: &[Cell],
    size: [usize; 2],
    cell_m: f32,
    p: &TerrainErosionParams,
) -> Vec<f32> {
    // Twice the flat depth starts to count as water, four times is a pool or a channel.
    const DAMP: f64 = 2.0;
    const WET: f64 = 4.0;
    let level = p.water_level.map_or(f64::NEG_INFINITY, f64::from);
    let mut wet: Vec<f32> = cells
        .iter()
        .zip(presence)
        .map(|(cell, depth)| {
            if cell.b < level {
                1.0
            } else if flat_depth > 0.0 {
                let t = ((f64::from(*depth) / flat_depth - DAMP) / (WET - DAMP)).clamp(0.0, 1.0);
                (t * t * (3.0 - 2.0 * t)) as f32
            } else {
                0.0
            }
        })
        .collect();
    seep(
        &mut wet,
        cells,
        size,
        f64::from(cell_m),
        f64::from(p.wet_reach_m),
        f64::from(p.wet_rise_m),
    );
    wet
}

fn check_input(
    input: &ErosionInput<'_>,
    window: &ErosionWindow,
    params: &TerrainErosionParams,
    budget: u64,
) -> Result<u64, BakeError> {
    let [col, row, w, h] = window.rect;
    let [wc, wr, ww, wh] = window.window;
    let inside = |start: u32, len: u32, outer: u32, outer_len: u32| {
        len > 0
            && start >= outer
            && u64::from(start) + u64::from(len) <= u64::from(outer) + u64::from(outer_len)
    };
    if !inside(col, w, wc, ww) || !inside(row, h, wr, wh) {
        return Err(invalid("rect", "must be non-empty and inside its window"));
    }
    params.validate(input.cell_m)?;
    let estimate = terrain_erosion_peak_bytes([ww, wh]);
    refuse_over(estimate, budget)?;
    check_grid(input.heights, [ww, wh])?;
    if input.material.is_some_and(|m| m.len() != input.heights.len()) {
        return Err(invalid("material", "length is not the window's sample count"));
    }
    if let Some(mask) = input.mask {
        if mask.len() as u64 != u64::from(w) * u64::from(h) {
            return Err(invalid("mask", "length is not the region's sample count"));
        }
        if !mask.iter().all(|v| (0.0..=1.0).contains(v)) {
            return Err(invalid("mask", "values must be in 0..=1"));
        }
    }
    Ok(estimate)
}

/// Erodes the window of `input` and returns the region's new heights, its maps and the run numbers.
///
/// `progress` gets the stage and the finished fraction before every water step and settling sweep;
/// returning [`ControlFlow::Break`] stops the run.
///
/// # Errors
/// [`TerrainErosionError::Bake`] for bad input, for an estimate above `budget` bytes (nothing is
/// allocated then) and for a result outside the `f32` range; [`TerrainErosionError::Canceled`] when
/// `progress` asked to stop.
pub fn erode_terrain(
    input: &ErosionInput<'_>,
    window: &ErosionWindow,
    params: &TerrainErosionParams,
    budget: u64,
    progress: &mut dyn FnMut(ErosionStage, f64) -> ControlFlow<()>,
) -> Result<TerrainErosion, TerrainErosionError> {
    let estimate = check_input(input, window, params, budget)?;
    let [_, _, ww, wh] = window.window;
    let _span =
        tracing::info_span!(target: "regia_terrain", "terrain.erode_terrain", cols = ww, rows = wh).entered();
    let started = Instant::now();
    let (w, h) = (ww as usize, wh as usize);
    let threads = worker_threads(params.threads, [ww, wh]);
    let steps = TalusSteps::new(params, input.cell_m);
    let grid = params.grid(input.cell_m);
    let mut stats = ErosionStats {
        height_sum_before: input.heights.iter().map(|v| f64::from(*v)).sum(),
        ..ErosionStats::default()
    };
    let mut report = |stage, done: f64| match progress(stage, done) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(()) => Err(TerrainErosionError::Canceled),
    };

    let mut solver = GridSolver::new(input.heights, [ww, wh], &grid, params.seed);
    let mut slide = vec![0.0f32; input.heights.len()];
    let rain_weight = if params.iterations > 0 {
        rain_weights(params, input, window.window)
    } else {
        None
    };
    let step_input = StepInput {
        rain_weight: rain_weight.as_deref(),
        water_level: params.water_level.map(f64::from),
        channel_depth: f64::from(params.channel_depth_m),
        along_flow: true,
        count_discharge: true,
    };
    // Water counts toward wetness over the last quarter of the steps, when the channels stand.
    let late = params.iterations - params.iterations.div_ceil(4);
    let mut presence = vec![0.0f32; input.heights.len()];
    let (mut flat_now, mut flat_depth) = (0.0f64, 0.0f64);
    let keep = 1.0 - f64::from(params.evaporate);
    for iter in 0..params.iterations {
        report(
            ErosionStage::Water,
            f64::from(iter) / f64::from(params.iterations),
        )?;
        solver.step(iter, &step_input);
        flat_now = (flat_now + f64::from(params.rain)) * keep;
        if iter >= late {
            flat_depth += flat_now;
            for (sum, cell) in presence.iter_mut().zip(&solver.cells) {
                *sum += cell.d;
            }
        }
        if params.settle_every > 0 && (iter + 1).is_multiple_of(params.settle_every) {
            settle_sweep(threads, w, &mut solver.cells, &mut slide, input.material, &steps);
            stats.settle_sweeps += 1;
        }
    }
    stats.water_steps = params.iterations;
    drop(rain_weight);
    let mut cells = solver.into_settled_cells()?;

    let tolerance = f64::from(params.settle_tolerance_m);
    for sweep in 0..params.settle_sweeps {
        report(
            ErosionStage::Settle,
            f64::from(sweep) / f64::from(params.settle_sweeps),
        )?;
        let worst = settle_sweep(threads, w, &mut cells, &mut slide, input.material, &steps);
        stats.settle_sweeps += 1;
        if worst <= tolerance {
            break;
        }
    }
    report(ErosionStage::Maps, 0.0)?;
    stats.max_excess_m = max_excess(&cells, [w, h], input.material, &steps);
    stats.settled = stats.max_excess_m <= tolerance;
    stats.height_sum_after = cells.iter().map(|c| c.b).sum();
    stats.dissolved = cells.iter().map(|c| f64::from(c.wear)).sum();
    stats.deposited = cells.iter().map(|c| f64::from(c.deposit)).sum();
    if !stats.height_sum_after.is_finite() || cells.iter().any(|c| !(c.b as f32).is_finite()) {
        return Err(invalid("heights", "erosion result exceeds finite f32 range").into());
    }

    let wet = wetness(&presence, flat_depth, &cells, [w, h], input.cell_m, params);
    drop(presence);
    let flow: Vec<f32> = if params.iterations > 0 {
        cells.iter().map(|c| c.flow).collect()
    } else {
        let settled: Vec<f32> = cells.iter().map(|c| c.b as f32).collect();
        contributing_area(&settled, [w, h])
    };
    report(ErosionStage::Maps, 0.5)?;

    let [col, row, rw, rh] = window.rect;
    let (dx, dz) = (col - window.window[0], row - window.window[1]);
    let mut maps = ErosionMapSet::zeros([rw, rh]);
    maps.water = params.iterations > 0;
    let mut heights = Vec::with_capacity(rw as usize * rh as usize);
    for z in 0..rh {
        for x in 0..rw {
            let i = (z + dz) as usize * w + (x + dx) as usize;
            let k = z as usize * rw as usize + x as usize;
            let mut weight = window.edge_weight(x, z, input.feather);
            if let Some(mask) = input.mask {
                weight *= mask[k];
            }
            let before = input.heights[i];
            let after = if weight >= 1.0 {
                cells[i].b as f32
            } else {
                (f64::from(before) + (cells[i].b - f64::from(before)) * f64::from(weight)) as f32
            };
            stats.changed += u64::from(after.to_bits() != before.to_bits());
            heights.push(after);
            maps.flow[k] = flow[i];
            maps.wetness[k] = wet[i];
            maps.deposit[k] = cells[i].deposit * weight;
            maps.wear[k] = cells[i].wear * weight;
            maps.slide[k] = slide[i] * weight;
        }
    }
    let report = one_step_report(
        "terrain_erosion",
        params.seed,
        [ww, wh],
        elapsed_ms(started),
        estimate,
    );
    Ok(TerrainErosion {
        heights,
        maps,
        stats,
        report,
    })
}
