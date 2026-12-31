// SPDX-License-Identifier: MPL-2.0
//! The shore bake (spec 87 § 2, ADR-1828): a signed distance to the shoreline and the water depth
//! per texel over a plane body, from any bed (a [`crate::TerrainMap`] or a height function), and
//! the shoaling and breaking it drives (spec 87 § 3).
//!
//! The distance is the exact Euclidean distance transform of the wet and the dry texels by the
//! separable lower envelope of parabolas (Felzenszwalb and Huttenlocher, "Distance Transforms of
//! Sampled Functions", Theory of Computing 8, 2012). Shoaling is linear wave theory's
//! energy-flux coefficient (Dean and Dalrymple, *Water Wave Mechanics for Engineers and
//! Scientists*, ch. 4), capped by McCowan's (1894) breaking index.
//!
//! A [`ShoreField`] is a derived cache, not content: a reader that finds another
//! [`SHORE_FORMAT_VERSION`] refuses it ([`ShoreError::Version`]) and the caller bakes again.

use std::sync::Arc;

use regia_app::prelude::*;
use serde::{Deserialize, Serialize};

use super::GRAVITY;
use crate::sampler::TerrainMap;

/// Version of the serialized [`ShoreField`] ([`ShoreField::to_bytes`]).
///
/// 2 adds the travel-time field ([`ShoreField::travel_time`], [`ShoreField::travel_dir`]); a
/// v1 field is refused and re-baked (a derived cache, spec 87 § 2.3).
pub const SHORE_FORMAT_VERSION: u32 = 2;

/// Magic bytes in front of a serialized [`ShoreField`].
pub const SHORE_MAGIC: [u8; 4] = *b"RGSH";

/// Most texels along either side of a field; the cell grows until the rectangle fits.
pub const MAX_SHORE_SIZE: u32 = 1024;

/// Smallest texel (m).
pub const MIN_SHORE_CELL: f32 = 0.25;

/// McCowan's breaking index: a wave breaks where its height reaches this fraction of the depth.
pub const BREAKING_INDEX: f32 = 0.78;

/// Largest shoaling scale on a wave's amplitude.
pub const SHOAL_MAX: f32 = 2.0;

/// `k h` at and above which the water counts as deep (the shoaling scale is 1): one wavelength of
/// depth, where the coefficient is within 5e-5 of 1 (at half a wavelength it is still 1 % off, a
/// visible step).
pub const DEEP_KH: f32 = std::f32::consts::TAU;

/// Smallest `k h` the shoaling coefficient is evaluated at.
pub const MIN_KH: f32 = 1.0e-4;

/// The depth a point outside every shore field counts as (deep water: waves unscaled); the GPU
/// pads the shore texture with it.
pub const SHORE_DEEP: f32 = 1.0e30;

/// Travel time (s) where no shore is reachable (a wet texel with no shoreline in the field).
pub const TRAVEL_TIME_FAR: f32 = 1.0e6;

/// The swell period (s) the travel-time bake uses when the caller gives none (about an 8 s ocean
/// swell; the shallow-limit speed `√(g h)` is independent of the period, so the field only differs
/// by it in intermediate depth).
pub const DEFAULT_SWELL_PERIOD: f32 = 8.0;

/// Meters out from the shoreline over which the swell's phase and direction blend toward the
/// travel-time field (ADR-16308 § 4); offshore of this the swell is unchanged.
pub const SHORE_REFRACT_BAND: f32 = 200.0;

/// Safety cap on the fast-sweeping rounds of the eikonal solver; a field converges in far fewer.
const MAX_FAST_SWEEPS: usize = 256;

/// Breaker foam starts where a wave's shoaled amplitude reaches this fraction of the breaking cap.
pub const BREAKER_ONSET: f32 = 0.7;

/// Errors from the shore bake and its reader.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ShoreError {
    /// A level, corner or cell is NaN or infinite.
    #[error("{0} is not finite")]
    NotFinite(&'static str),
    /// The rectangle is empty or inverted.
    #[error("the shore rectangle is empty (min {min:?}, max {max:?})")]
    EmptyRect {
        /// Smallest x and z.
        min: [f32; 2],
        /// Largest x and z.
        max: [f32; 2],
    },
    /// The bytes do not start with [`SHORE_MAGIC`].
    #[error("not a shore field (bad magic)")]
    BadMagic,
    /// The bytes were written by another format version: bake again.
    #[error("shore field version {found}, this build reads {expected}: bake it again")]
    Version {
        /// Version in the bytes.
        found: u32,
        /// [`SHORE_FORMAT_VERSION`].
        expected: u32,
    },
    /// The payload does not decode or its arrays do not match its size.
    #[error("corrupt shore field: {0}")]
    Corrupt(String),
}

/// What to bake: the water level and the rectangle (world x and z) the field covers.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ShoreBakeDesc {
    /// Water level (m).
    pub level: f32,
    /// Smallest x and z (m).
    pub min: [f32; 2],
    /// Largest x and z (m).
    pub max: [f32; 2],
    /// Wanted texel (m); raised to [`MIN_SHORE_CELL`] and until [`MAX_SHORE_SIZE`] fits.
    pub cell: f32,
    /// The swell's period (s) the travel-time field is baked for; its linear-theory crest speed
    /// decides how fast a front crosses each depth. A finite positive value; [`DEFAULT_SWELL_PERIOD`]
    /// when unknown.
    pub period: f32,
}

/// The bed under one point of a [`ShoreField`] ([`ShoreField::sample`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ShoreSample {
    /// Signed horizontal distance to the shoreline (m): positive in the water, negative on land.
    pub distance: f32,
    /// Water depth (m): the level minus the bed; negative on land.
    pub depth: f32,
}

/// The travel time and crest direction at one point of a [`ShoreField`]
/// ([`ShoreField::travel`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ShoreTravel {
    /// Seconds a crest takes from this point to the nearest shore at the local crest speed.
    pub time: f32,
    /// Unit direction a crest travels (shoreward, the negative of the travel-time gradient);
    /// `[0, 0]` where there is no shore.
    pub dir: [f32; 2],
}

/// The travel-time refraction blend at one point of a [`ShoreField`] (ADR-16308 § 4):
/// the travel time and crest direction with how far the swell blends toward them there.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ShoreRefraction {
    /// Blend weight 0..=1 (1 at the shoreline, 0 at and beyond [`SHORE_REFRACT_BAND`], 0 on land).
    pub weight: f32,
    /// Seconds a crest takes from this point to the nearest shore ([`ShoreTravel::time`]).
    pub time: f32,
    /// Unit direction a crest travels ([`ShoreTravel::dir`]).
    pub dir: [f32; 2],
}

/// Summary numbers of a field (agent `water.state`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ShoreStats {
    /// Texels along x and z.
    pub size: [u32; 2],
    /// Texel (m).
    pub cell: f32,
    /// Level the field was baked for (m).
    pub level: f32,
    /// Fraction of texels in the water.
    pub wet_fraction: f32,
    /// Deepest texel (m).
    pub max_depth: f32,
    /// Wet texels with a dry 4-neighbor.
    pub shoreline_texels: u32,
}

/// Signed shoreline distance and depth on a regular grid (spec 87 § 2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShoreField {
    /// [`SHORE_FORMAT_VERSION`] when baked.
    pub format_version: u32,
    /// World x and z of texel (0, 0)'s center.
    pub origin: [f32; 2],
    /// Texel (m).
    pub cell: f32,
    /// Texels along x and z.
    pub size: [u32; 2],
    /// Water level the field was baked for (m).
    pub level: f32,
    /// Signed distance to the shoreline per texel, row-major (z rows), m: + water, − land.
    pub distance: Vec<f32>,
    /// Level minus bed per texel, row-major, m: + water, − land.
    pub depth: Vec<f32>,
    /// Seconds a crest takes from each wet texel to the nearest shore at the local crest speed,
    /// row-major; 0 on land (the shore itself) and where no shoreline exists in the field.
    pub travel_time: Vec<f32>,
    /// Unit direction a crest travels per texel (shoreward, the negative of the travel-time
    /// gradient), row-major; `[0, 0]` on land and where the gradient vanishes.
    pub travel_dir: Vec<[f32; 2]>,
}

/// The shore field of a plane body, on the body's entity (spec 87 § 2.2).
#[derive(Component, Debug, Clone)]
pub struct WaterShore {
    /// The baked field (shared with the GPU upload).
    pub field: Arc<ShoreField>,
    /// The swell period (s) the field's travel time was baked for (ADR-16308); a swell whose
    /// dominant period differs re-bakes.
    pub period: f32,
}

/// Four neighboring texels, with fractional coordinates relative to the first.
struct ShoreCell {
    index: [usize; 4],
    u: f32,
    v: f32,
    cell: f32,
}

impl ShoreCell {
    fn interpolate(&self, [a, b, c, d]: [f32; 4]) -> f32 {
        let top = a + (b - a) * self.u;
        let bottom = c + (d - c) * self.u;
        top + (bottom - top) * self.v
    }

    fn gradient(&self, data: &[f32]) -> [f32; 2] {
        let [a, b, c, d] = self.index.map(|i| data[i]);
        let top = a + (b - a) * self.u;
        let bottom = c + (d - c) * self.u;
        [
            ((b - a) + ((d - c) - (b - a)) * self.v) / self.cell,
            (bottom - top) / self.cell,
        ]
    }

    fn sample(&self, field: &ShoreField) -> ShoreSample {
        ShoreSample {
            distance: self.interpolate(self.index.map(|i| field.distance[i])),
            depth: self.interpolate(self.index.map(|i| field.depth[i])),
        }
    }

    fn travel(&self, field: &ShoreField) -> ShoreTravel {
        let [x, z] = [0, 1].map(|axis| self.interpolate(self.index.map(|i| field.travel_dir[i][axis])));
        let len = (x * x + z * z).sqrt();
        ShoreTravel {
            time: self.interpolate(self.index.map(|i| field.travel_time[i])),
            dir: if len > 1.0e-6 {
                [x / len, z / len]
            } else {
                [0.0; 2]
            },
        }
    }
}

/// The coefficients at a rest point. All gradients use the same four taps as the depth.
#[derive(Clone, Copy, Default)]
pub(super) struct WaveBed {
    pub depth: Option<f32>,
    pub refract: Option<ShoreRefraction>,
    pub slope: f32,
    pub time_gradient: [f32; 2],
}

impl WaveBed {
    pub(super) fn at(field: Option<&ShoreField>, [x, z]: [f32; 2], turn: bool) -> Self {
        let Some(field) = field else {
            return Self::default();
        };
        let Some(cell) = field.cell_at(x, z) else {
            return Self::default();
        };
        if !field.is_consistent() {
            return Self {
                depth: field.sample(x, z).map(|s| s.depth),
                ..Self::default()
            };
        }
        let sample = cell.sample(field);
        let mut bed = Self {
            depth: Some(sample.depth),
            ..Self::default()
        };
        if turn && sample.distance < SHORE_REFRACT_BAND {
            let travel = cell.travel(field);
            let [gx, gz] = cell.gradient(&field.depth);
            bed.slope = (gx * gx + gz * gz).sqrt();
            // The bake has no direction on dry sand. Continue the last crest up the bed.
            let dir = if travel.dir != [0.0; 2] {
                travel.dir
            } else if bed.slope > 1.0e-6 {
                [-gx / bed.slope, -gz / bed.slope]
            } else {
                return bed;
            };
            bed.time_gradient = cell.gradient(&field.travel_time);
            bed.refract = Some(ShoreRefraction {
                weight: shore_refract_weight(sample.distance.max(0.0)),
                time: travel.time,
                dir,
            });
        }
        bed
    }
}

impl ShoreField {
    /// Bakes a field over `desc`'s rectangle from `bed(x, z)` (the bed height, m).
    ///
    /// # Errors
    ///
    /// [`ShoreError::NotFinite`] or [`ShoreError::EmptyRect`] for a bad description.
    pub fn bake(desc: &ShoreBakeDesc, bed: impl Fn(f32, f32) -> f32) -> Result<Self, ShoreError> {
        let _span = tracing::debug_span!("water_shore_bake").entered();
        if !desc.level.is_finite() {
            return Err(ShoreError::NotFinite("shore.level"));
        }
        if !desc.min.iter().chain(&desc.max).all(|v| v.is_finite()) {
            return Err(ShoreError::NotFinite("shore.rect"));
        }
        if !(desc.period.is_finite() && desc.period > 0.0) {
            return Err(ShoreError::NotFinite("shore.period"));
        }
        let span = [desc.max[0] - desc.min[0], desc.max[1] - desc.min[1]];
        if !(span[0] > 0.0 && span[1] > 0.0) {
            return Err(ShoreError::EmptyRect {
                min: desc.min,
                max: desc.max,
            });
        }
        let mut cell = if desc.cell.is_finite() {
            desc.cell.max(MIN_SHORE_CELL)
        } else {
            MIN_SHORE_CELL
        };
        let longest = span[0].max(span[1]);
        let fit = longest / (MAX_SHORE_SIZE - 1) as f32;
        if cell < fit {
            cell = fit;
        }
        // Spec 87 § 2.1: the cell is raised until both sides fit. `fit` rounded in f32 can leave
        // `longest / cell` a hair above `MAX_SHORE_SIZE - 1`; clamping the count then would cut
        // the far edge off the field, so step the cell up instead (a few ulps at most).
        while (longest / cell).ceil() as u32 + 1 > MAX_SHORE_SIZE {
            cell = cell.next_up();
        }
        let texels = |s: f32| ((s / cell).ceil() as u32 + 1).max(2);
        let size = [texels(span[0]), texels(span[1])];
        let (w, h) = (size[0] as usize, size[1] as usize);
        let mut depth = Vec::with_capacity(w * h);
        for j in 0..h {
            let z = desc.min[1] + j as f32 * cell;
            for i in 0..w {
                let x = desc.min[0] + i as f32 * cell;
                let b = bed(x, z);
                depth.push(if b.is_finite() { desc.level - b } else { -1.0e6 });
            }
        }
        let distance = signed_distance(&depth, w, h, cell);
        let (travel_time, travel_dir) = travel_time_field(&depth, w, h, cell, desc.period);
        Ok(Self {
            format_version: SHORE_FORMAT_VERSION,
            origin: desc.min,
            cell,
            size,
            level: desc.level,
            distance,
            depth,
            travel_time,
            travel_dir,
        })
    }

    /// Bakes a field from a terrain's bilinear height over `min..max` at the map's sample spacing
    /// (at least [`MIN_SHORE_CELL`]), for the swell of period `period` (s) the travel-time field
    /// uses (ADR-16308).
    ///
    /// # Errors
    ///
    /// As [`Self::bake`].
    pub fn bake_terrain(
        map: &TerrainMap,
        level: f32,
        min: [f32; 2],
        max: [f32; 2],
        period: f32,
    ) -> Result<Self, ShoreError> {
        let spacing = map.world_width() / (map.width().max(2) - 1) as f32;
        Self::bake(
            &ShoreBakeDesc {
                level,
                min,
                max,
                cell: spacing,
                period,
            },
            |x, z| map.sample_bilinear(x, z),
        )
    }

    /// Whether the size is at least 2 × 2 and both arrays hold at least `size[0] * size[1]`
    /// texels. The fields are public, so a hand-built or deserialized field may not.
    #[must_use]
    pub fn is_consistent(&self) -> bool {
        let (w, h) = (self.size[0] as usize, self.size[1] as usize);
        let n = w.saturating_mul(h);
        w >= 2
            && h >= 2
            && self.distance.len() >= n
            && self.depth.len() >= n
            && self.travel_time.len() >= n
            && self.travel_dir.len() >= n
    }

    fn cell_at(&self, x: f32, z: f32) -> Option<ShoreCell> {
        let u = (x - self.origin[0]) / self.cell;
        let v = (z - self.origin[1]) / self.cell;
        let (w, h) = (self.size[0] as usize, self.size[1] as usize);
        if w < 2
            || h < 2
            || w.checked_mul(h).is_none()
            || !(u >= 0.0 && v >= 0.0 && u <= (w - 1) as f32 && v <= (h - 1) as f32)
        {
            return None;
        }
        let i = (u.floor() as usize).min(w - 2);
        let j = (v.floor() as usize).min(h - 2);
        let a = j * w + i;
        Some(ShoreCell {
            index: [a, a + 1, a + w, a + w + 1],
            u: u - i as f32,
            v: v - j as f32,
            cell: self.cell,
        })
    }

    /// The bed at world `(x, z)`, bilinear between texel centers; `None` outside the field.
    #[must_use]
    pub fn sample(&self, x: f32, z: f32) -> Option<ShoreSample> {
        let cell = self.cell_at(x, z)?;
        let n = self.size[0] as usize * self.size[1] as usize;
        (self.distance.len() >= n && self.depth.len() >= n).then(|| cell.sample(self))
    }

    /// The travel time and crest direction at world `(x, z)`, bilinear between texel centers;
    /// `None` outside the field or when it is inconsistent.
    #[must_use]
    pub fn travel(&self, x: f32, z: f32) -> Option<ShoreTravel> {
        let cell = self.cell_at(x, z)?;
        let n = self.size[0] as usize * self.size[1] as usize;
        (self.travel_time.len() >= n && self.travel_dir.len() >= n).then(|| cell.travel(self))
    }

    /// The travel-time refraction blend at world `(x, z)` (ADR-16308 § 4): the travel time and
    /// crest direction ([`Self::travel`]) with the blend weight ([`shore_refract_weight`]) from
    /// the signed shoreline distance ([`Self::sample`]). `None` outside the field or when it is
    /// inconsistent.
    #[must_use]
    pub fn refract(&self, x: f32, z: f32) -> Option<ShoreRefraction> {
        let distance = self.sample(x, z)?.distance;
        let travel = self.travel(x, z)?;
        Some(ShoreRefraction {
            weight: shore_refract_weight(distance),
            time: travel.time,
            dir: travel.dir,
        })
    }

    /// The field's summary numbers.
    #[must_use]
    pub fn stats(&self) -> ShoreStats {
        let (w, h) = (self.size[0] as usize, self.size[1] as usize);
        if !self.is_consistent() {
            return ShoreStats {
                size: self.size,
                cell: self.cell,
                level: self.level,
                wet_fraction: 0.0,
                max_depth: 0.0,
                shoreline_texels: 0,
            };
        }
        // `is_consistent` allows longer arrays: only the field's own `w * h` texels count.
        let depth = &self.depth[..w * h];
        let wet = depth.iter().filter(|d| **d > 0.0).count();
        let max_depth = depth.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let mut shoreline = 0u32;
        for j in 0..h {
            for i in 0..w {
                if self.depth[j * w + i] <= 0.0 {
                    continue;
                }
                let dry = |ii: usize, jj: usize| self.depth[jj * w + ii] <= 0.0;
                if (i > 0 && dry(i - 1, j))
                    || (i + 1 < w && dry(i + 1, j))
                    || (j > 0 && dry(i, j - 1))
                    || (j + 1 < h && dry(i, j + 1))
                {
                    shoreline += 1;
                }
            }
        }
        ShoreStats {
            size: self.size,
            cell: self.cell,
            level: self.level,
            wet_fraction: wet as f32 / (w * h).max(1) as f32,
            max_depth,
            shoreline_texels: shoreline,
        }
    }

    /// The field as bytes: [`SHORE_MAGIC`], [`SHORE_FORMAT_VERSION`] (u32 little endian), then the
    /// postcard payload.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + 8 * self.depth.len() + 64);
        out.extend_from_slice(&SHORE_MAGIC);
        out.extend_from_slice(&SHORE_FORMAT_VERSION.to_le_bytes());
        // A `Vec` sink cannot fail; an error here would be a postcard bug, and an empty payload
        // then fails `from_bytes` loudly rather than panicking at runtime.
        if let Ok(payload) = postcard::to_allocvec(self) {
            out.extend_from_slice(&payload);
        }
        out
    }

    /// Reads [`Self::to_bytes`].
    ///
    /// # Errors
    ///
    /// [`ShoreError::BadMagic`], [`ShoreError::Version`] (bake again) or [`ShoreError::Corrupt`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ShoreError> {
        if bytes.len() < 8 || bytes[..4] != SHORE_MAGIC {
            return Err(ShoreError::BadMagic);
        }
        let found = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if found != SHORE_FORMAT_VERSION {
            return Err(ShoreError::Version {
                found,
                expected: SHORE_FORMAT_VERSION,
            });
        }
        let field: Self =
            postcard::from_bytes(&bytes[8..]).map_err(|e| ShoreError::Corrupt(e.to_string()))?;
        let n = (field.size[0] as usize).saturating_mul(field.size[1] as usize);
        if field.size[0] < 2
            || field.size[1] < 2
            || field.distance.len() != n
            || field.depth.len() != n
            || field.travel_time.len() != n
            || field.travel_dir.len() != n
            || !(field.cell.is_finite() && field.cell > 0.0)
            || field.format_version != SHORE_FORMAT_VERSION
        {
            return Err(ShoreError::Corrupt("size, cell or arrays do not agree".into()));
        }
        Ok(field)
    }
}

/// Signed distance per texel (spec 87 § 2.1 step 3) from the depths of a `w × h` grid.
fn signed_distance(depth: &[f32], w: usize, h: usize, cell: f32) -> Vec<f32> {
    let wet: Vec<bool> = depth.iter().map(|d| *d > 0.0).collect();
    let any_wet = wet.iter().any(|b| *b);
    let any_dry = wet.iter().any(|b| !*b);
    if !(any_wet && any_dry) {
        let far = w.max(h) as f32 * cell;
        return wet.iter().map(|b| if *b { far } else { -far }).collect();
    }
    // Squared distance (in texels²) to the nearest dry texel, and to the nearest wet texel.
    let to_dry = edt(&wet.iter().map(|b| !*b).collect::<Vec<_>>(), w, h);
    let to_wet = edt(&wet, w, h);
    let half = 0.5 * cell;
    wet.iter()
        .enumerate()
        .map(|(i, b)| {
            if *b {
                to_dry[i].sqrt() * cell - half
            } else {
                -(to_wet[i].sqrt() * cell - half)
            }
        })
        .collect()
}

/// A squared distance larger than any on the grid: texels with no feature in a row keep it until
/// the column pass.
const FAR: f32 = 1.0e20;

/// Squared Euclidean distance (texels²) from every texel to the nearest `feature` texel, by two
/// separable passes of the 1D lower-envelope transform (Felzenszwalb and Huttenlocher 2012).
#[must_use]
pub fn edt(feature: &[bool], w: usize, h: usize) -> Vec<f32> {
    if w == 0 || h == 0 || feature.len() < w.saturating_mul(h) {
        return Vec::new();
    }
    let mut grid: Vec<f32> = feature.iter().map(|f| if *f { 0.0 } else { FAR }).collect();
    let n = w.max(h);
    let mut f = vec![0.0f32; n];
    let mut d = vec![0.0f32; n];
    let mut v = vec![0usize; n];
    let mut z = vec![0.0f32; n + 1];
    for j in 0..h {
        f[..w].copy_from_slice(&grid[j * w..(j + 1) * w]);
        edt_1d(&f[..w], &mut d[..w], &mut v, &mut z);
        grid[j * w..(j + 1) * w].copy_from_slice(&d[..w]);
    }
    for i in 0..w {
        for (j, fj) in f[..h].iter_mut().enumerate() {
            *fj = grid[j * w + i];
        }
        edt_1d(&f[..h], &mut d[..h], &mut v, &mut z);
        for (j, dj) in d[..h].iter().enumerate() {
            grid[j * w + i] = *dj;
        }
    }
    grid
}

/// One 1D pass: `d[q] = min_p ((q − p)² + f[p])`. `v` and `z` are scratch of at least `f.len()`
/// and `f.len() + 1`.
fn edt_1d(f: &[f32], d: &mut [f32], v: &mut [usize], z: &mut [f32]) {
    // Sample positions with an infinite value never enter the envelope; with none finite the
    // output stays FAR.
    let mut k: usize = 0;
    let mut started = false;
    for (q, &fq) in f.iter().enumerate() {
        if fq >= FAR {
            continue;
        }
        if !started {
            v[0] = q;
            z[0] = f32::NEG_INFINITY;
            z[1] = f32::INFINITY;
            started = true;
            continue;
        }
        let qf = q as f32;
        loop {
            let p = v[k];
            let pf = p as f32;
            let s = ((fq + qf * qf) - (f[p] + pf * pf)) / (2.0 * qf - 2.0 * pf);
            // z[0] is −∞, so a finite `s` never pops the first parabola.
            if s <= z[k] && k > 0 {
                k -= 1;
                continue;
            }
            k += 1;
            v[k] = q;
            z[k] = s;
            z[k + 1] = f32::INFINITY;
            break;
        }
    }
    if !started {
        d.fill(FAR);
        return;
    }
    let mut k = 0usize;
    for (q, dq) in d.iter_mut().enumerate() {
        let qf = q as f32;
        while z[k + 1] < qf {
            k += 1;
        }
        let p = v[k];
        let diff = qf - p as f32;
        *dq = diff * diff + f[p];
    }
}

/// The wave number `k` solving the linear-theory dispersion `ω² = g k tanh(k h)` (Dean and
/// Dalrymple, *Water Wave Mechanics*, ch. 3) at angular frequency `omega` in water `depth` deep:
/// Eckart's (1952) approximation `k₀ / √(tanh(k₀ h))` refined by one Newton step. `depth` is
/// clamped to a few centimetres so the shallow limit stays finite; as `h → 0` the phase speed
/// `ω / k` tends to `√(g h)`.
#[must_use]
pub fn wave_number(omega: f32, depth: f32) -> f32 {
    let k0 = omega * omega / GRAVITY;
    let h = depth.max(0.01);
    let k = k0 / (k0 * h).tanh().sqrt();
    let t = (k * h).tanh();
    let f = GRAVITY * k * t - omega * omega;
    let df = GRAVITY * (t + k * h * (1.0 - t * t));
    k - f / df
}

/// The phase (crest) speed `ω / k` in water `depth` deep (m/s): `√(g h)` in the shallows, the
/// deep-water `g / ω` far out.
#[must_use]
pub fn wave_speed(omega: f32, depth: f32) -> f32 {
    omega / wave_number(omega, depth)
}

/// The travel time `T` (s) from each wet texel to the nearest shore at the local crest speed, and
/// the unit direction a crest travels there (shoreward, the negative of `∇T`; `[0, 0]` where there
/// is no shore). Solves the eikonal equation `|∇T| = 1 / c(h)` on the wet texels with `T = 0` on
/// the shore (dry texels and the wet texels that touch them), by fast sweeping (Zhao 2005,
/// "A fast sweeping method for eikonal equations", Math. Comp. 74): four alternating Gauss-Seidel
/// sweeps of the Godunov upwind update, repeated until a round changes nothing. `c(h)` is the
/// linear-theory phase speed [`wave_speed`] for the swell of period `period` (s).
///
/// A grid with no shoreline (all wet or all dry) has no travel time: both arrays come back zero.
/// The result is a pure, fixed-order function of the depths (IEEE `f32`, no heap ordering).
#[must_use]
pub fn travel_time_field(
    depth: &[f32],
    w: usize,
    h: usize,
    cell: f32,
    period: f32,
) -> (Vec<f32>, Vec<[f32; 2]>) {
    let n = w.saturating_mul(h);
    if w < 2 || h < 2 || depth.len() < n {
        return (vec![0.0; n], vec![[0.0; 2]; n]);
    }
    let omega = std::f32::consts::TAU / period.max(1.0e-3);
    let wet: Vec<bool> = depth[..n].iter().map(|d| *d > 0.0).collect();
    // The shoreline: wet texels with a dry 4-neighbor inside the field (the field edge is not a
    // shore; outside the rectangle the bed is simply unknown).
    let dry = |i: isize, j: isize| {
        i >= 0 && j >= 0 && i < w as isize && j < h as isize && !wet[j as usize * w + i as usize]
    };
    let mut has_shore = false;
    for j in 0..h {
        for i in 0..w {
            if wet[j * w + i]
                && (dry(i as isize - 1, j as isize)
                    || dry(i as isize + 1, j as isize)
                    || dry(i as isize, j as isize - 1)
                    || dry(i as isize, j as isize + 1))
            {
                has_shore = true;
            }
        }
    }
    if !has_shore {
        return (vec![0.0; n], vec![[0.0; 2]; n]);
    }
    // Time to cross one texel at the local speed, and `T = 0` on dry texels, FAR on wet.
    let mut cross = vec![0.0f32; n];
    let mut t = vec![0.0f32; n];
    for (i, &is_wet) in wet.iter().enumerate() {
        if is_wet {
            let c = wave_speed(omega, depth[i].max(0.01));
            cross[i] = cell / c.max(1.0e-3);
            t[i] = TRAVEL_TIME_FAR;
        }
    }
    fast_sweep(&mut t, &wet, &cross, w, h);
    // Crest direction = −∇T, by central differences, unit; zero where the gradient vanishes.
    let mut dir = vec![[0.0f32; 2]; n];
    for j in 0..h {
        for i in 0..w {
            let idx = j * w + i;
            if !wet[idx] {
                continue;
            }
            let left = if i > 0 { t[idx - 1] } else { t[idx] };
            let right = if i + 1 < w { t[idx + 1] } else { t[idx] };
            let down = if j > 0 { t[idx - w] } else { t[idx] };
            let up = if j + 1 < h { t[idx + w] } else { t[idx] };
            let gx = (right - left) / (2.0 * cell);
            let gz = (up - down) / (2.0 * cell);
            let len = (gx * gx + gz * gz).sqrt();
            if len > 1.0e-9 {
                dir[idx] = [-gx / len, -gz / len];
            }
        }
    }
    (t, dir)
}

/// One upwind update of the eikonal equation (the Godunov solver, Zhao 2005): the time the front
/// reaches a texel whose earlier neighbours are `a` (along x) and `b` (along z), `f` the time to
/// cross one texel at the local speed. `a` or `b` at [`TRAVEL_TIME_FAR`] means "no neighbour known
/// that way yet".
fn arrival(a: f32, b: f32, f: f32) -> f32 {
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    if lo >= TRAVEL_TIME_FAR {
        return TRAVEL_TIME_FAR;
    }
    if hi - lo >= f {
        return lo + f;
    }
    let d = hi - lo;
    0.5 * (lo + hi + (2.0 * f * f - d * d).sqrt())
}

/// Fast sweeping (Zhao 2005): four alternating Gauss-Seidel sweeps of [`arrival`], repeated until a
/// round leaves every wet texel unchanged. Monotone (`T` only decreases), so it converges to the
/// upwind solution; [`MAX_FAST_SWEEPS`] is a safety cap, never reached on a bounded field.
fn fast_sweep(t: &mut [f32], wet: &[bool], cross: &[f32], w: usize, h: usize) {
    let mut update = |i: usize, j: usize| -> bool {
        let idx = j * w + i;
        if !wet[idx] {
            return false;
        }
        let a = (if i > 0 { t[idx - 1] } else { TRAVEL_TIME_FAR }).min(if i + 1 < w {
            t[idx + 1]
        } else {
            TRAVEL_TIME_FAR
        });
        let b = (if j > 0 { t[idx - w] } else { TRAVEL_TIME_FAR }).min(if j + 1 < h {
            t[idx + w]
        } else {
            TRAVEL_TIME_FAR
        });
        let v = arrival(a, b, cross[idx]);
        if v < t[idx] {
            t[idx] = v;
            true
        } else {
            false
        }
    };
    for _ in 0..MAX_FAST_SWEEPS {
        let mut changed = false;
        for j in 0..h {
            for i in 0..w {
                changed |= update(i, j);
            }
        }
        for j in 0..h {
            for i in (0..w).rev() {
                changed |= update(i, j);
            }
        }
        for j in (0..h).rev() {
            for i in (0..w).rev() {
                changed |= update(i, j);
            }
        }
        for j in (0..h).rev() {
            for i in 0..w {
                changed |= update(i, j);
            }
        }
        if !changed {
            return;
        }
    }
}

/// Linear theory's shoaling coefficient for wave number `k` (deep water) at depth `h`:
/// `1 / √(tanh(kh) · (1 + 2kh / sinh(2kh)))`, with `kh` clamped to [`MIN_KH`]..; 1 at and above
/// [`DEEP_KH`] (mirrors `water_body.wgsl` `shoal_coefficient`).
#[must_use]
pub fn shoal_coefficient(k: f32, h: f32) -> f32 {
    let kh = (k * h).max(MIN_KH);
    if kh >= DEEP_KH {
        return 1.0;
    }
    let two = 2.0 * kh;
    let n = 1.0 + two / two.sinh();
    1.0 / (kh.tanh() * n).sqrt()
}

/// The amplitude scale of a wave of wave number `k` and amplitude `amplitude` at depth `depth`:
/// shoaled ([`shoal_coefficient`]) and capped at McCowan's limit `γ h / 2`, 0 on land, at most
/// [`SHOAL_MAX`]; and how close the shoaled wave is to breaking (shoaled amplitude over the cap).
/// Mirrors `water_body.wgsl` `shoal_scale`.
#[must_use]
pub fn shoal_scale(k: f32, amplitude: f32, depth: f32) -> (f32, f32) {
    if depth.is_nan() || depth <= 0.0 {
        return (0.0, 1.0);
    }
    let ks = shoal_coefficient(k, depth);
    let cap = 0.5 * BREAKING_INDEX * depth;
    if amplitude.is_nan() || amplitude <= 0.0 {
        return (ks.min(SHOAL_MAX), 0.0);
    }
    let ratio = ks * amplitude / cap;
    (ks.min(cap / amplitude).clamp(0.0, SHOAL_MAX), ratio)
}

/// Breaker foam, 0..=1, from the largest shoaled-amplitude-over-cap ratio of the waves:
/// `smoothstep(BREAKER_ONSET, 1, ratio)` (mirrors `water_body.wgsl` `breaker_foam`).
#[must_use]
pub fn breaker_foam(ratio: f32) -> f32 {
    smoothstep(BREAKER_ONSET, 1.0, ratio)
}

/// Shore foam, 0..=1, over the band `band` meters out from the shoreline:
/// `1 − smoothstep(0, band, distance)` in the water, 0 on land (mirrors `water_body.wgsl`
/// `shore_foam`).
#[must_use]
pub fn shore_foam(distance: f32, band: f32) -> f32 {
    if distance.is_nan() || distance < 0.0 || band.is_nan() || band <= 0.0 {
        return 0.0;
    }
    1.0 - smoothstep(0.0, band, distance)
}

pub(super) fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// How far the swell blends toward the travel-time field `distance` meters out from the shoreline:
/// 1 at the shore, 0 at and beyond [`SHORE_REFRACT_BAND`], 0 on land (mirrors `water_body.wgsl`
/// `shore_refract_weight`).
#[must_use]
pub fn shore_refract_weight(distance: f32) -> f32 {
    // `!(distance >= 0.0)` is true for NaN as well as for land. A bare `<` would
    // treat NaN as water and blend a crest that has no shoreline.
    if distance.is_nan() || distance < 0.0 {
        return 0.0;
    }
    1.0 - smoothstep(0.0, SHORE_REFRACT_BAND, distance)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic pseudo-random mask (xorshift).
    fn mask(w: usize, h: usize, seed: u32, density: u32) -> Vec<bool> {
        let mut s = seed;
        (0..w * h)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                s % 100 < density
            })
            .collect()
    }

    /// The separable transform equals brute force on random masks, including empty rows and
    /// columns and a single feature.
    #[test]
    fn edt_matches_brute_force() {
        for (w, h, seed, density) in [(17, 9, 7, 8), (31, 23, 99, 2), (8, 40, 5, 30), (5, 5, 3, 0)] {
            let mut m = mask(w, h, seed, density);
            if density == 0 {
                m[12] = true;
            }
            let got = edt(&m, w, h);
            for j in 0..h {
                for i in 0..w {
                    let mut best = FAR;
                    for jj in 0..h {
                        for ii in 0..w {
                            if m[jj * w + ii] {
                                let d = (i as f32 - ii as f32).powi(2) + (j as f32 - jj as f32).powi(2);
                                best = best.min(d);
                            }
                        }
                    }
                    assert_eq!(got[j * w + i], best, "texel ({i}, {j}) of {w}x{h} seed {seed}");
                }
            }
        }
        // No feature anywhere: every texel stays far.
        assert!(edt(&[false; 12], 4, 3).iter().all(|d| *d >= FAR));
    }

    /// A beach sloping 1:10 down toward +x with the level at 0: the shoreline is at x = 50; the
    /// signed distance crosses zero there within half a texel and grows by one meter per meter.
    #[test]
    fn sloped_beach_puts_the_shoreline_where_the_bed_meets_the_level() {
        let desc = ShoreBakeDesc {
            level: 0.0,
            min: [0.0, -10.0],
            max: [100.0, 10.0],
            cell: 1.0,
            period: DEFAULT_SWELL_PERIOD,
        };
        let field = ShoreField::bake(&desc, |x, _| (50.0 - x) * 0.1).expect("bake");
        assert_eq!(field.size, [101, 21]);
        let s = field.sample(70.0, 0.0).expect("inside");
        assert!((s.depth - 2.0).abs() < 1.0e-5, "{s:?}");
        assert!((s.distance - 20.0).abs() < 0.51, "{s:?}");
        let land = field.sample(30.0, 3.0).expect("inside");
        assert!(
            land.depth < 0.0 && (land.distance + 20.0).abs() < 0.51,
            "{land:?}"
        );
        // The zero crossing.
        let mut x = 45.0;
        while field.sample(x, 0.0).expect("inside").distance < 0.0 {
            x += 0.01;
        }
        // The texel at x = 50 has depth 0 and counts as land: the crossing is half a texel out.
        assert!((x - 50.0).abs() <= 0.55, "crossing at {x}");
        assert!(field.sample(-1.0, 0.0).is_none());
        assert!(field.sample(50.0, 10.5).is_none());
        let stats = field.stats();
        assert_eq!(stats.shoreline_texels, 21);
        assert!((stats.wet_fraction - 50.0 / 101.0).abs() < 0.02, "{stats:?}");
    }

    /// A round lake in a bowl: wet inside, dry outside, the distance is the radial gap to the rim.
    #[test]
    fn bowl_lake_is_wet_inside() {
        let desc = ShoreBakeDesc {
            level: 5.0,
            min: [-40.0, -40.0],
            max: [40.0, 40.0],
            cell: 0.5,
            period: DEFAULT_SWELL_PERIOD,
        };
        // Bed z = r² / 80: the rim at the level is r = 20.
        let field = ShoreField::bake(&desc, |x, z| (x * x + z * z) / 80.0).expect("bake");
        let center = field.sample(0.0, 0.0).expect("inside");
        assert!((center.depth - 5.0).abs() < 1.0e-4);
        assert!((center.distance - 20.0).abs() < 0.6, "{center:?}");
        let outside = field.sample(30.0, 0.0).expect("inside");
        assert!(
            outside.depth < 0.0 && (outside.distance + 10.0).abs() < 0.6,
            "{outside:?}"
        );
        let diag = field.sample(10.0, 10.0).expect("inside");
        assert!((diag.distance - (20.0 - 200f32.sqrt())).abs() < 0.6, "{diag:?}");
    }

    /// All water or all land: no shoreline, distances say "far"; the cell grows to fit the cap;
    /// bad descriptions are refused.
    #[test]
    fn degenerate_fields_and_caps() {
        let desc = ShoreBakeDesc {
            level: 1.0,
            min: [0.0, 0.0],
            max: [4000.0, 100.0],
            cell: 0.1,
            period: DEFAULT_SWELL_PERIOD,
        };
        let field = ShoreField::bake(&desc, |_, _| -3.0).expect("bake");
        assert!(field.size[0] <= MAX_SHORE_SIZE && field.size[1] >= 2);
        assert!(field.cell >= 4000.0 / (MAX_SHORE_SIZE - 1) as f32);
        assert!(field.distance.iter().all(|d| *d > 1000.0));
        let dry = ShoreField::bake(&desc, |_, _| 10.0).expect("bake");
        assert!(dry.distance.iter().all(|d| *d < -1000.0));
        assert_eq!(dry.stats().wet_fraction, 0.0);
        let bad = ShoreBakeDesc {
            max: [0.0, 1.0],
            ..desc
        };
        assert!(matches!(
            ShoreField::bake(&bad, |_, _| 0.0),
            Err(ShoreError::EmptyRect { .. })
        ));
        let nan = ShoreBakeDesc {
            level: f32::NAN,
            ..desc
        };
        assert_eq!(
            ShoreField::bake(&nan, |_, _| 0.0),
            Err(ShoreError::NotFinite("shore.level"))
        );
        // A NaN bed is land, not poison.
        let holes = ShoreField::bake(&desc, |x, _| if x > 2000.0 { f32::NAN } else { -1.0 }).expect("bake");
        assert!(holes.distance.iter().all(|d| d.is_finite()));
    }

    /// Spec 87 § 2.1: the cell is raised until both sides fit, so a span whose `span / 1023`
    /// rounds down in f32 still covers its far corner (clamping the count to 1024 used to cut
    /// it off: `sample(max)` was `None`).
    #[test]
    fn a_raised_cell_still_covers_the_far_edge() {
        // 1000.1781 m: `fl(span / 1023)` is just too small, `ceil(span / cell) + 1` is 1025.
        let span = 1000.1781_f32;
        for max in [[span, span], [span, 10.0], [10.0, span]] {
            let desc = ShoreBakeDesc {
                level: 1.0,
                min: [0.0, 0.0],
                max,
                cell: MIN_SHORE_CELL,
                period: DEFAULT_SWELL_PERIOD,
            };
            let field = ShoreField::bake(&desc, |x, _| x * 0.01 - 2.0).expect("bake");
            assert!(field.size[0] <= MAX_SHORE_SIZE && field.size[1] <= MAX_SHORE_SIZE);
            assert!(field.size.contains(&MAX_SHORE_SIZE), "{:?}", field.size);
            assert!(field.cell >= span / (MAX_SHORE_SIZE - 1) as f32);
            for corner in [[0.0, 0.0], [max[0], 0.0], [0.0, max[1]], max] {
                assert!(
                    field.sample(corner[0], corner[1]).is_some(),
                    "corner {corner:?} of {max:?} outside the field: size {:?}, cell {}",
                    field.size,
                    field.cell
                );
            }
        }
    }

    /// Bytes round-trip; another version, bad magic and a truncated payload are refused.
    #[test]
    fn bytes_round_trip_and_versions_are_checked() {
        let desc = ShoreBakeDesc {
            level: 0.0,
            min: [0.0, 0.0],
            max: [20.0, 10.0],
            cell: 1.0,
            period: DEFAULT_SWELL_PERIOD,
        };
        let field = ShoreField::bake(&desc, |x, _| 10.0 - x).expect("bake");
        let bytes = field.to_bytes();
        assert_eq!(&bytes[..4], b"RGSH");
        assert_eq!(ShoreField::from_bytes(&bytes).expect("read"), field);
        // The same bake gives the same bytes.
        assert_eq!(
            ShoreField::bake(&desc, |x, _| 10.0 - x).expect("bake").to_bytes(),
            bytes
        );
        let mut other = bytes.clone();
        other[4..8].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            ShoreField::from_bytes(&other),
            Err(ShoreError::Version {
                found: 1,
                expected: 2
            })
        );
        assert_eq!(
            ShoreField::from_bytes(b"NOPE\x01\0\0\0"),
            Err(ShoreError::BadMagic)
        );
        assert!(matches!(
            ShoreField::from_bytes(&bytes[..bytes.len() / 2]),
            Err(ShoreError::Corrupt(_))
        ));
    }

    /// The terrain bake samples the map's bilinear height.
    #[test]
    fn terrain_bake_follows_the_map() {
        // 3 × 3 samples over 20 m: the middle row is high.
        let heights = vec![-2.0, -2.0, -2.0, 3.0, 3.0, 3.0, -2.0, -2.0, -2.0];
        let map = TerrainMap::from_heights(3, 3, heights, 20.0, 1.0, 0.0).expect("map");
        let field = ShoreField::bake_terrain(&map, 0.0, [-10.0, -10.0], [10.0, 10.0], DEFAULT_SWELL_PERIOD)
            .expect("bake");
        assert_eq!(field.cell, 10.0);
        let mid = field.sample(0.0, 0.0).expect("inside");
        let edge = field.sample(0.0, -10.0).expect("inside");
        assert!(mid.depth < 0.0 && edge.depth > 0.0, "{mid:?} {edge:?}");
        assert!((mid.depth - (0.0 - map.sample_bilinear(0.0, 0.0))).abs() < 1.0e-5);
    }

    /// Spec 87 § 2.1: `bake_terrain` uses `max(map spacing, MIN_SHORE_CELL)`: a map sampled every
    /// 0.1 m still bakes at 0.25 m.
    #[test]
    fn terrain_bake_never_goes_below_the_minimum_cell() {
        // 11 × 11 samples over 1 m: spacing 0.1 m, a ridge along x = 0.
        let heights = (0..121).map(|i| if i % 11 == 5 { 1.0 } else { -1.0 }).collect();
        let map = TerrainMap::from_heights(11, 11, heights, 1.0, 1.0, 0.0).expect("map");
        let field = ShoreField::bake_terrain(&map, 0.0, [-0.5, -0.5], [0.5, 0.5], DEFAULT_SWELL_PERIOD)
            .expect("bake");
        assert_eq!(field.cell, MIN_SHORE_CELL);
        assert_eq!(field.size, [5, 5], "1 m at 0.25 m: 4 cells, 5 texels");
        assert!(field.sample(0.5, 0.5).is_some(), "the far corner is inside");
    }

    /// Shoaling: 1 in deep water, dips below 1 at intermediate depth and grows in the shallows,
    /// continuous at the deep-water cut; the scale never lets a wave exceed the breaking cap, is
    /// 0 on land and at most SHOAL_MAX.
    #[test]
    fn shoaling_and_breaking() {
        let k = std::f32::consts::TAU / 40.0;
        assert_eq!(shoal_coefficient(k, 100.0), 1.0);
        // Continuous at the deep-water cut (no visible step).
        let below = shoal_coefficient(k, DEEP_KH / k * 0.9999);
        assert!((below - 1.0).abs() < 1.0e-4, "{below}");
        let mid = shoal_coefficient(k, 1.2 / k);
        assert!(mid < 1.0 && mid > 0.9, "{mid}");
        assert!(shoal_coefficient(k, 0.5) > 1.2);
        let mut last = f32::INFINITY;
        for i in 1..400 {
            let h = i as f32 * 0.05;
            let ks = shoal_coefficient(k, h);
            assert!(ks.is_finite() && ks > 0.0);
            if k * h < 1.0 {
                assert!(ks < last, "falls with depth in the shallows");
            }
            last = ks;
            for a in [0.1f32, 0.5, 1.5, 4.0] {
                let (s, ratio) = shoal_scale(k, a, h);
                assert!(
                    s * a <= 0.5 * BREAKING_INDEX * h * (1.0 + 1.0e-5),
                    "h {h} a {a} s {s}"
                );
                assert!((0.0..=SHOAL_MAX).contains(&s));
                assert!(ratio >= 0.0);
            }
        }
        assert_eq!(shoal_scale(k, 1.0, 0.0).0, 0.0);
        assert_eq!(shoal_scale(k, 1.0, -3.0).0, 0.0);
        assert_eq!(shoal_scale(k, 1.0, f32::NAN).0, 0.0);
        assert_eq!(breaker_foam(0.5), 0.0);
        assert_eq!(breaker_foam(1.2), 1.0);
        assert_eq!(shore_foam(0.0, 3.0), 1.0);
        assert_eq!(shore_foam(3.0, 3.0), 0.0);
        assert_eq!(shore_foam(-1.0, 3.0), 0.0);
        assert_eq!(shore_foam(1.0, 0.0), 0.0);
    }

    /// A field with arrays longer than `size` is consistent; its stats count its own texels.
    #[test]
    fn stats_ignore_samples_past_the_field() {
        let long = ShoreField {
            format_version: SHORE_FORMAT_VERSION,
            origin: [0.0; 2],
            cell: 1.0,
            size: [2, 2],
            level: 0.0,
            distance: vec![0.0; 5],
            depth: vec![1.0, 1.0, 1.0, 1.0, 9.0],
            travel_time: vec![0.0; 5],
            travel_dir: vec![[0.0; 2]; 5],
        };
        assert!(long.is_consistent());
        let stats = long.stats();
        assert_eq!(stats.wet_fraction, 1.0);
        assert_eq!(stats.max_depth, 1.0);
    }

    #[test]
    fn inconsistent_fields_do_not_abort() {
        let bad = ShoreField {
            format_version: SHORE_FORMAT_VERSION,
            origin: [0.0; 2],
            cell: 1.0,
            size: [2, 2],
            level: 0.0,
            distance: Vec::new(),
            depth: Vec::new(),
            travel_time: Vec::new(),
            travel_dir: Vec::new(),
        };
        assert!(!bad.is_consistent());
        let stats = bad.stats();
        assert_eq!(stats.shoreline_texels, 0);
        assert_eq!(stats.wet_fraction, 0.0);
        let zero = ShoreField {
            size: [0, 2],
            depth: vec![0.0],
            distance: vec![0.0],
            ..bad.clone()
        };
        assert!(!zero.is_consistent());
        assert!(zero.sample(0.0, 0.0).is_none());
        assert!(edt(&[true], 2, 2).is_empty());
        assert!(edt(&[], 0, 0).is_empty());
    }

    /// The wave number solves the linear dispersion relation at every depth, the crest speed hits
    /// the shallow `√(g h)` and deep `g / ω` limits, and deeper water is faster.
    #[test]
    fn wave_number_solves_the_dispersion_relation() {
        let omega = std::f32::consts::TAU / 8.0;
        for h in [0.05f32, 0.5, 2.0, 10.0, 500.0] {
            let k = wave_number(omega, h);
            let lhs = 9.81 * k * (k * h).tanh();
            assert!(
                (lhs - omega * omega).abs() < 1.0e-3 * omega * omega,
                "h {h}: {lhs} vs {}",
                omega * omega
            );
        }
        let shallow = wave_speed(omega, 0.05);
        assert!((shallow - (9.81f32 * 0.05).sqrt()).abs() < 0.15, "{shallow}");
        let deep = wave_speed(omega, 500.0);
        assert!((deep - 9.81 / omega).abs() < 1.0e-2, "{deep}");
        assert!(wave_speed(omega, 10.0) > wave_speed(omega, 1.0));
    }

    /// A straight beach of a uniform slope bakes fronts parallel to the shoreline: the travel time
    /// is constant along the shore and grows monotonically offshore, and crests head shoreward.
    #[test]
    fn straight_beach_fronts_are_parallel_to_the_shore() {
        let desc = ShoreBakeDesc {
            level: 0.0,
            min: [0.0, 0.0],
            max: [200.0, 100.0],
            cell: 1.0,
            period: 10.0,
        };
        // Bed rising toward +x: depth (100 − x) / 20, the shoreline along x = 100.
        let field = ShoreField::bake(&desc, |x, _| (x - 100.0) / 20.0).expect("bake");
        // Fronts are lines of constant x: the travel time is the same all along the shore.
        let a = field.travel(60.0, 10.0).expect("inside");
        let b = field.travel(60.0, 90.0).expect("inside");
        assert!((a.time - b.time).abs() < 0.1, "{a:?} {b:?}");
        // It grows offshore (smaller x, further from the shore at x = 100).
        let near = field.travel(95.0, 50.0).expect("inside");
        let far = field.travel(20.0, 50.0).expect("inside");
        assert!(near.time >= 0.0 && far.time > near.time, "{near:?} {far:?}");
        // Crests head shoreward (+x).
        let mid = field.travel(50.0, 50.0).expect("inside");
        assert!(mid.dir[0] > 0.5, "{mid:?}");
        // On land there is no travel time or direction.
        let land = field.travel(120.0, 50.0).expect("inside");
        assert_eq!(land.time, 0.0);
        assert_eq!(land.dir, [0.0, 0.0]);
    }

    /// Around a circular island the fronts are circles, so waves wrap round to the lee side with a
    /// crest direction that points at the island everywhere.
    #[test]
    fn circular_island_fronts_wrap_round_to_the_lee_side() {
        let desc = ShoreBakeDesc {
            level: 0.0,
            min: [-200.0, -200.0],
            max: [200.0, 200.0],
            cell: 2.0,
            period: 10.0,
        };
        // A circular island of radius 100 (dry inside, water outside).
        let field = ShoreField::bake(&desc, |x, z| 5.0 - 0.05 * (x * x + z * z).sqrt()).expect("bake");
        let a = field.travel(140.0, 0.0).expect("inside"); // upwind side
        let b = field.travel(0.0, 140.0).expect("inside"); // across
        let c = field.travel(-140.0, 0.0).expect("inside"); // lee side
        assert!((a.time - b.time).abs() < 1.0, "{a:?} {b:?}");
        assert!((a.time - c.time).abs() < 1.0, "{a:?} {c:?}");
        // Waves reach the lee side: a non-zero travel time and a shoreward crest direction.
        assert!(c.time > 0.0);
        assert!(c.dir[0] > 0.5, "{c:?}"); // heads back toward the island (+x, toward the origin)
        let at = field.travel(0.0, 140.0).expect("inside");
        assert!(at.dir[1] < -0.5, "{at:?}"); // −z, toward the origin
    }

    /// Every travel time is finite and non-negative, dry texels hold none, and along a fixed line
    /// the time never rises toward the shore.
    #[test]
    fn travel_time_is_finite_monotonic_and_has_no_nan() {
        let desc = ShoreBakeDesc {
            level: 0.0,
            min: [0.0, 0.0],
            max: [100.0, 40.0],
            cell: 1.0,
            period: 8.0,
        };
        // Shore along x = 60, water for x < 60.
        let field = ShoreField::bake(&desc, |x, _| (x - 60.0) / 20.0).expect("bake");
        assert!(field.travel_time.iter().all(|t| t.is_finite() && *t >= 0.0));
        let (w, h) = (field.size[0] as usize, field.size[1] as usize);
        for j in 0..h {
            for i in 0..w {
                let idx = j * w + i;
                if field.depth[idx] <= 0.0 {
                    assert_eq!(field.travel_time[idx], 0.0, "dry texel ({i}, {j})");
                    assert_eq!(field.travel_dir[idx], [0.0, 0.0]);
                }
            }
        }
        // Monotone: along a fixed z the travel time never rises toward the shore (x = 60).
        let z = 20;
        let mut last = f32::INFINITY;
        for x in 0..60 {
            let s = field.travel(x as f32, z as f32).expect("inside");
            assert!(
                s.time <= last + 1.0e-3,
                "travel time rises toward the shore at x {x}: {} > {last}",
                s.time
            );
            last = s.time;
        }
        // No shoreline (all water) gives an empty field, not NaN.
        let all_wet = ShoreField::bake(&desc, |_, _| -500.0).expect("bake");
        assert!(all_wet.travel_time.iter().all(|t| *t == 0.0));
        assert!(all_wet.travel_dir.iter().all(|d| *d == [0.0, 0.0]));
    }

    /// The refraction blend weight is 1 at the shore, 0 at and beyond [`SHORE_REFRACT_BAND`] and
    /// 0 on land, and [`ShoreField::refract`] hands back the travel time and direction with the
    /// weight from the distance.
    #[test]
    fn refraction_weight_and_refract_sample_the_field() {
        assert_eq!(shore_refract_weight(0.0), 1.0);
        assert_eq!(shore_refract_weight(SHORE_REFRACT_BAND), 0.0);
        assert_eq!(shore_refract_weight(2.0 * SHORE_REFRACT_BAND), 0.0);
        assert_eq!(shore_refract_weight(-1.0), 0.0);
        assert_eq!(shore_refract_weight(f32::NAN), 0.0);
        let mid = shore_refract_weight(0.5 * SHORE_REFRACT_BAND);
        assert!((0.0..1.0).contains(&mid) && mid > 0.0 && mid < 1.0, "{mid}");

        let desc = ShoreBakeDesc {
            level: 0.0,
            min: [0.0, 0.0],
            max: [200.0, 40.0],
            cell: 1.0,
            period: 10.0,
        };
        // Shore along x = 100, water for x < 100.
        let field = ShoreField::bake(&desc, |x, _| (x - 100.0) / 20.0).expect("bake");
        let near = field.refract(95.0, 20.0).expect("inside");
        let far = field.refract(20.0, 20.0).expect("inside");
        // Nearer the shore the blend is stronger and the travel time smaller.
        assert!(near.weight > far.weight, "{near:?} {far:?}");
        assert!(far.time > near.time, "{near:?} {far:?}");
        // Crests head shoreward (+x).
        assert!(near.dir[0] > 0.5, "{near:?}");
        // On land there is no refraction (distance <= 0 -> weight 0).
        let land = field.refract(120.0, 20.0).expect("inside");
        assert_eq!(land.weight, 0.0);
    }
}
