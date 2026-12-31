// SPDX-License-Identifier: MPL-2.0
//! Pure offline snow, sand and shoreline wetness rasters (spec 26 § 9).
//!
//! Fearing (2000), Onoue/Nishita (2005) and Bagnold (1941) motivate slope stability,
//! shelter and accumulation. The visual heightfield composition here is original.

use crate::{Rgba8Image, TerrainMap, water_body::shore::ShoreField};
use regia_app::prelude::*;
use serde::{Deserialize, Serialize};

/// Maximum samples per generated map, bounding offline memory and work.
pub const MAX_COVER_SAMPLES: usize = 4_194_304;

/// Invalid generator settings or mismatched raster inputs.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("invalid terrain cover input: {0}")]
pub struct CoverError(pub &'static str);

/// Sample-aligned scalar data, row zero at the terrain's minimum Z.
#[derive(Debug, Clone, PartialEq)]
pub struct CoverRaster {
    /// Columns.
    pub width: u32,
    /// Rows.
    pub height: u32,
    /// Row-major meters or dimensionless coverage, depending on the map.
    pub values: Vec<f32>,
}

impl CoverRaster {
    /// Checks dimensions, sample budget and finite nonnegative values.
    ///
    /// # Errors
    /// Returns [`CoverError`] for an invalid raster.
    pub fn validate(&self) -> Result<(), CoverError> {
        if self.width < 2
            || self.height < 2
            || u64::from(self.width) * u64::from(self.height) != self.values.len() as u64
            || self.values.len() > MAX_COVER_SAMPLES
            || self.values.iter().any(|v| !v.is_finite() || *v < 0.0)
        {
            return Err(CoverError("raster dimensions, budget or values"));
        }
        Ok(())
    }

    /// Quantizes to an existing grayscale mask raster: `round(value / white * 65535)`.
    /// Depth uses an explicit meters-at-white scale; coverage uses `white = 1`.
    ///
    /// # Errors
    /// Returns [`CoverError`] for bad data or a nonpositive scale.
    pub fn mask_u16(&self, white: f32) -> Result<Vec<u16>, CoverError> {
        self.validate()?;
        positive(white, "meters at white")?;
        Ok(self
            .values
            .iter()
            .map(|v| {
                (f64::from(*v) / f64::from(white) * 65535.0)
                    .clamp(0.0, 65535.0)
                    .round() as u16
            })
            .collect())
    }
}

/// Generated loose-cover depth and its coverage, on the input heightfield's samples.
#[derive(Debug, Clone, PartialEq)]
pub struct CoverMap {
    /// Vertical depth in meters.
    pub depth: CoverRaster,
    /// Coverage in 0..1.
    pub coverage: CoverRaster,
}
impl CoverMap {
    /// BLAKE3 of dimensions followed by little-endian depth then coverage f32 bits.
    #[must_use]
    pub fn hash(&self) -> String {
        let mut hash = blake3::Hasher::new();
        hash.update(&self.depth.width.to_le_bytes());
        hash.update(&self.depth.height.to_le_bytes());
        for v in self.depth.values.iter().chain(&self.coverage.values) {
            hash.update(&v.to_bits().to_le_bytes());
        }
        hash.finalize().to_hex().to_string()
    }
}

/// Optional R1 rasters, aligned one-to-one with the input terrain samples.
/// Flow scours cover; deposition and loose material add meter-valued supply.
#[derive(Debug, Clone, Copy, Default)]
pub struct CoverInputs<'a> {
    /// Dimensionless flow/scouring strength in 0..1.
    pub flow: Option<&'a [f32]>,
    /// Additional deposited depth in meters.
    pub deposition: Option<&'a [f32]>,
    /// Additional loose-material depth in meters.
    pub loose_material: Option<&'a [f32]>,
}

/// Snow supply, solar exposure, shelter and stability controls.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SnowSettings {
    /// Uniform snowfall depth in meters before terrain modulation.
    pub depth_m: f32,
    /// Depth reaching full coverage in meters.
    pub coverage_depth_m: f32,
    /// Lowest altitude of the snow-line ramp in meters.
    pub altitude_min_m: f32,
    /// Height of the snow-line transition in meters.
    pub altitude_fade_m: f32,
    /// Unit direction toward the sun (normalized by the generator).
    pub sun_direction: [f32; 3],
    /// Fraction of cover removed by direct sun exposure, 0..1.
    pub sun_melt: f32,
    /// Maximum stable bed slope in degrees, strictly below 90.
    pub slide_limit_deg: f32,
    /// Horizontal direction toward which wind travels; zero means calm.
    pub wind_direction: [f32; 2],
    /// Lee accumulation and windward scouring strength, 0..1.
    pub wind_strength: f32,
    /// Hollow accumulation response, in meters of curvature radius.
    pub curvature_strength: f32,
}
impl Default for SnowSettings {
    fn default() -> Self {
        Self {
            depth_m: 0.3,
            coverage_depth_m: 0.1,
            altitude_min_m: -100.0,
            altitude_fade_m: 100.0,
            sun_direction: [0.3, 0.8, 0.5],
            sun_melt: 0.5,
            slide_limit_deg: 45.0,
            wind_direction: [1.0, 0.0],
            wind_strength: 0.5,
            curvature_strength: 2.0,
        }
    }
}

/// Loose-sand supply, shelter and angle-of-repose controls.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandSettings {
    /// Uniform supplied depth in meters before shelter modulation.
    pub depth_m: f32,
    /// Depth reaching full coverage in meters.
    pub coverage_depth_m: f32,
    /// Maximum stable bed slope in degrees (33 for dry sand by default).
    pub repose_angle_deg: f32,
    /// Horizontal direction toward which wind travels; zero means calm.
    pub wind_direction: [f32; 2],
    /// Lee accumulation and windward scouring strength, 0..1.
    pub wind_strength: f32,
    /// Hollow accumulation response, in meters of curvature radius.
    pub curvature_strength: f32,
}
impl Default for SandSettings {
    fn default() -> Self {
        Self {
            depth_m: 0.2,
            coverage_depth_m: 0.1,
            repose_angle_deg: 33.0,
            wind_direction: [1.0, 0.0],
            wind_strength: 0.8,
            curvature_strength: 3.0,
        }
    }
}

/// Shoreline wet band controls. Widths are meters; fine sand can use a larger rise.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WetBandSettings {
    /// Vertical capillary rise above the waterline (default 1 meter).
    pub capillary_rise_m: f32,
    /// Additional vertical recent-swash reach, zero when absent.
    pub recent_swash_m: f32,
    /// Maximum landward horizontal reach from the baked shoreline.
    pub shore_reach_m: f32,
}
impl Default for WetBandSettings {
    fn default() -> Self {
        Self {
            capillary_rise_m: 1.0,
            recent_swash_m: 0.0,
            shore_reach_m: 20.0,
        }
    }
}

fn positive(v: f32, field: &'static str) -> Result<(), CoverError> {
    if v.is_finite() && v > 0.0 {
        Ok(())
    } else {
        Err(CoverError(field))
    }
}
fn nonnegative(v: f32, field: &'static str) -> Result<(), CoverError> {
    if v.is_finite() && v >= 0.0 {
        Ok(())
    } else {
        Err(CoverError(field))
    }
}
fn unit(v: f32, field: &'static str) -> Result<(), CoverError> {
    if v.is_finite() && (0.0..=1.0).contains(&v) {
        Ok(())
    } else {
        Err(CoverError(field))
    }
}
fn check_map(map: &TerrainMap) -> Result<(), CoverError> {
    if map.heights().len() > MAX_COVER_SAMPLES {
        return Err(CoverError("sample budget"));
    }
    positive(map.sample_spacing(), "sample spacing")?;
    positive(map.sample_spacing_z(), "sample spacing z")?;
    if map.heights().iter().any(|v| !v.is_finite()) {
        return Err(CoverError("nonfinite heights"));
    }
    Ok(())
}
fn check_inputs(inputs: CoverInputs<'_>, len: usize) -> Result<(), CoverError> {
    for data in [inputs.flow, inputs.deposition, inputs.loose_material]
        .into_iter()
        .flatten()
    {
        if data.len() != len || data.iter().any(|v| !v.is_finite() || *v < 0.0) {
            return Err(CoverError("optional raster size or values"));
        }
    }
    if inputs.flow.is_some_and(|v| v.iter().any(|x| *x > 1.0)) {
        return Err(CoverError("flow outside 0..1"));
    }
    Ok(())
}
fn raster(map: &TerrainMap, values: Vec<f32>) -> CoverRaster {
    CoverRaster {
        width: map.width(),
        height: map.height(),
        values,
    }
}
fn smooth(v: f64) -> f64 {
    let t = v.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub(crate) struct Shape {
    pub(crate) gx: f64,
    pub(crate) gz: f64,
    pub(crate) curvature: f64,
}
pub(crate) fn shape(map: &TerrainMap, col: u32, row: u32) -> Shape {
    let x = i64::from(col);
    let z = i64::from(row);
    let at = |x, z| f64::from(map.height_at_sample(x, z));
    let x0 = x.saturating_sub(1).max(0);
    let x1 = (x + 1).min(i64::from(map.width() - 1));
    let z0 = z.saturating_sub(1).max(0);
    let z1 = (z + 1).min(i64::from(map.height() - 1));
    let dx = f64::from(map.sample_spacing());
    let dz = f64::from(map.sample_spacing_z());
    let h = at(x, z);
    Shape {
        gx: (at(x1, z) - at(x0, z)) / ((x1 - x0) as f64 * dx),
        gz: (at(x, z1) - at(x, z0)) / ((z1 - z0) as f64 * dz),
        curvature: if x0 < x && x1 > x {
            (at(x0, z) - h + (at(x1, z) - h)) / (dx * dx)
        } else {
            0.0
        } + if z0 < z && z1 > z {
            (at(x, z0) - h + (at(x, z1) - h)) / (dz * dz)
        } else {
            0.0
        },
    }
}

struct Supply {
    depth: f32,
    coverage: f32,
    limit: f32,
    wind: [f32; 2],
    strength: f32,
    curvature: f32,
}

fn generate(
    map: &TerrainMap,
    s: &Supply,
    inputs: CoverInputs<'_>,
    solar: Option<&SnowSettings>,
) -> Result<CoverMap, CoverError> {
    check_map(map)?;
    check_inputs(inputs, map.heights().len())?;
    nonnegative(s.depth, "depth_m")?;
    positive(s.coverage, "coverage_depth_m")?;
    unit(s.strength, "wind_strength")?;
    nonnegative(s.curvature, "curvature_strength")?;
    if !s.limit.is_finite() || !(0.0..90.0).contains(&s.limit) || s.wind.iter().any(|v| !v.is_finite()) {
        return Err(CoverError("slope limit or wind direction"));
    }
    let (sin, cos) = regia_core::math::det_sin_cos(s.limit * std::f32::consts::PI / 180.0);
    let limit = f64::from(sin) / f64::from(cos);
    let wx = f64::from(s.wind[0]);
    let wz = f64::from(s.wind[1]);
    let wl = (wx * wx + wz * wz).sqrt();
    let wind = if wl > 0.0 { [wx / wl, wz / wl] } else { [0.0, 0.0] };
    let sun = solar.map(|p| {
        let [x, y, z] = p.sun_direction.map(f64::from);
        let len = (x * x + y * y + z * z).sqrt();
        [x / len, y / len, z / len]
    });
    let n = map.heights().len();
    let mut depth = vec![0.0f64; n];
    let mut stable = vec![false; n];
    for row in 0..map.height() {
        for col in 0..map.width() {
            let i = (row * map.width() + col) as usize;
            let shape = shape(map, col, row);
            let slope2 = shape.gx * shape.gx + shape.gz * shape.gz;
            let norm = (1.0 + slope2).sqrt();
            stable[i] = slope2 <= limit * limit;
            // A lee slope descends in the direction of travel; its normal faces downwind.
            let lee = (-shape.gx * wind[0] - shape.gz * wind[1]) / norm;
            let hollow = (shape.curvature * f64::from(s.curvature)).clamp(-0.9, 4.0);
            let shelter = (1.0 + 2.0 * f64::from(s.strength) * lee).max(0.0);
            let mut supply = f64::from(s.depth) * (1.0 + hollow) * shelter;
            if let (Some(p), Some(sun)) = (solar, sun) {
                let altitude = smooth(
                    (f64::from(map.heights()[i]) - f64::from(p.altitude_min_m))
                        / f64::from(p.altitude_fade_m),
                );
                let exposure = ((-shape.gx * sun[0] + sun[1] - shape.gz * sun[2]) / norm).clamp(0.0, 1.0);
                supply *= altitude * (1.0 - f64::from(p.sun_melt) * exposure);
            }
            supply += inputs.deposition.map_or(0.0, |v| f64::from(v[i]));
            supply += inputs.loose_material.map_or(0.0, |v| f64::from(v[i]));
            depth[i] = supply * (1.0 - inputs.flow.map_or(0.0, |v| f64::from(v[i])));
        }
    }
    // Descending transport is a DAG; a same-height stable neighbor can receive the final toe.
    let mut order: Vec<usize> = (0..n).filter(|i| !stable[*i]).collect();
    order.sort_unstable_by(|a, b| map.heights()[*b].total_cmp(&map.heights()[*a]).then(a.cmp(b)));
    let w = map.width() as usize;
    let h = map.height() as usize;
    for i in order {
        if stable[i] {
            continue;
        }
        let x = i % w;
        let z = i / w;
        let mut lowest = i;
        for j in [
            x.checked_sub(1).map(|x| z * w + x),
            (x + 1 < w).then_some(z * w + x + 1),
            z.checked_sub(1).map(|z| z * w + x),
            (z + 1 < h).then_some((z + 1) * w + x),
        ]
        .into_iter()
        .flatten()
        {
            if map.heights()[j] < map.heights()[lowest]
                || (lowest == i && stable[j] && map.heights()[j] == map.heights()[i])
            {
                lowest = j;
            }
        }
        if lowest != i {
            depth[lowest] += depth[i];
        }
        depth[i] = 0.0;
    }
    let depth: Vec<f32> = depth
        .into_iter()
        .map(|d| d.min(f64::from(f32::MAX)) as f32)
        .collect();
    let coverage = depth
        .iter()
        .map(|d| (f64::from(*d) / f64::from(s.coverage)).clamp(0.0, 1.0) as f32)
        .collect();
    Ok(CoverMap {
        depth: raster(map, depth),
        coverage: raster(map, coverage),
    })
}

/// Generates snow without editing the bed. Fixed-order f64 arithmetic is rounded to f32 only
/// at output; slope trigonometry uses the deterministic kernel. Transport visits height then
/// sample index, and adds each source once to a lower destination or a stable equal-height toe.
///
/// # Errors
/// Returns [`CoverError`] for nonfinite/out-of-range settings or mismatched optional maps.
pub fn snow(map: &TerrainMap, s: &SnowSettings, inputs: CoverInputs<'_>) -> Result<CoverMap, CoverError> {
    let _span = tracing::info_span!("terrain_cover_snow").entered();
    positive(s.altitude_fade_m, "altitude_fade_m")?;
    unit(s.sun_melt, "sun_melt")?;
    if !s.altitude_min_m.is_finite()
        || s.sun_direction.iter().any(|v| !v.is_finite())
        || s.sun_direction == [0.0; 3]
    {
        return Err(CoverError("altitude or sun direction"));
    }
    generate(
        map,
        &Supply {
            depth: s.depth_m,
            coverage: s.coverage_depth_m,
            limit: s.slide_limit_deg,
            wind: s.wind_direction,
            strength: s.wind_strength,
            curvature: s.curvature_strength,
        },
        inputs,
        Some(s),
    )
}

/// Generates loose sand on bed slopes at/below its repose angle, exposing unstable rock.
/// Uses the same fixed-order arithmetic and downhill transport as [`snow`].
///
/// # Errors
/// Returns [`CoverError`] for invalid settings or optional maps.
pub fn sand(map: &TerrainMap, s: &SandSettings, inputs: CoverInputs<'_>) -> Result<CoverMap, CoverError> {
    let _span = tracing::info_span!("terrain_cover_sand").entered();
    generate(
        map,
        &Supply {
            depth: s.depth_m,
            coverage: s.coverage_depth_m,
            limit: s.repose_angle_deg,
            wind: s.wind_direction,
            strength: s.wind_strength,
            curvature: s.curvature_strength,
        },
        inputs,
        None,
    )
}

/// Generates local wetness using a body's baked shoreline and the terrain's current height.
/// A point outside the field is dry. Vertical and horizontal smoothstep falloffs multiply.
///
/// # Errors
/// Returns [`CoverError`] for invalid settings, a bad shore field or an oversized terrain.
pub fn wet_band(
    map: &TerrainMap,
    shore: &ShoreField,
    s: &WetBandSettings,
) -> Result<CoverRaster, CoverError> {
    let _span = tracing::info_span!("terrain_cover_wet_band").entered();
    check_map(map)?;
    positive(s.capillary_rise_m, "capillary_rise_m")?;
    nonnegative(s.recent_swash_m, "recent_swash_m")?;
    positive(s.shore_reach_m, "shore_reach_m")?;
    if !shore.is_consistent()
        || !shore.cell.is_finite()
        || shore.cell <= 0.0
        || shore.origin.iter().any(|v| !v.is_finite())
        || !shore.level.is_finite()
        || shore.distance.iter().chain(&shore.depth).any(|v| !v.is_finite())
    {
        return Err(CoverError("shore field"));
    }
    let rise = f64::from(s.capillary_rise_m) + f64::from(s.recent_swash_m);
    let mut values = Vec::with_capacity(map.heights().len());
    for row in 0..map.height() {
        for col in 0..map.width() {
            let [x, z] = map.sample_to_world(col, row);
            let value = shore.sample(x, z).map_or(0.0, |sample| {
                let above = f64::from(map.height_at_sample(col.into(), row.into())) - f64::from(shore.level);
                let vertical = if above <= 0.0 {
                    1.0
                } else {
                    1.0 - smooth(above / rise)
                };
                vertical * (1.0 - smooth(f64::from((-sample.distance).max(0.0)) / f64::from(s.shore_reach_m)))
            });
            values.push(value as f32);
        }
    }
    Ok(raster(map, values))
}

/// Session cover maps installed on a terrain entity. Export masks or bake weights to persist.
#[derive(Component, Debug, Clone, Default)]
pub struct TerrainCoverMaps {
    /// Snow maps, when generated.
    pub snow: Option<CoverMap>,
    /// Sand maps, when generated.
    pub sand: Option<CoverMap>,
    /// Shoreline wetness, when generated.
    pub wetness: Option<CoverRaster>,
}
impl TerrainCoverMaps {
    /// Packs snow/sand coverage and wetness into linear RGBA8 for the ground look.
    /// Dimensions must match the given map; absent channels are zero.
    ///
    /// # Errors
    /// Returns [`CoverError`] for invalid, unaligned or out-of-range channels.
    pub fn packed(&self, map: &TerrainMap) -> Result<Rgba8Image, CoverError> {
        check_map(map)?;
        let channels = [
            self.snow.as_ref().map(|m| &m.coverage),
            self.sand.as_ref().map(|m| &m.coverage),
            self.wetness.as_ref(),
        ];
        for raster in channels.into_iter().flatten() {
            raster.validate()?;
            if raster.width != map.width()
                || raster.height != map.height()
                || raster.values.iter().any(|v| *v > 1.0)
            {
                return Err(CoverError("cover channels do not match terrain"));
            }
        }
        let mut image = Rgba8Image::solid(map.width(), map.height(), [0, 0, 0, 255]);
        for (i, px) in image.data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            for (c, raster) in channels.iter().enumerate() {
                px[c] = raster.map_or(0, |r| (f64::from(r.values[i]) * 255.0).round() as u8);
            }
        }
        Ok(image)
    }
}
