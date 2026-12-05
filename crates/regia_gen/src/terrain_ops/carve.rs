// SPDX-License-Identifier: MPL-2.0
//! Carving along polylines and across the map: channels (a flat floor that never rises
//! downstream, banks at a fixed angle, optional teardrop islands left standing), fjords (a flat
//! floor, a rounded fillet and steep straight walls) and groove fields (parallel smoothstep
//! grooves, an optional crossing set). All three only cut: they never raise the ground.

use serde::{Deserialize, Serialize};

use super::{
    OpGrid, SeedStream, TerrainOpError, clean_polyline, densify_polyline, interp, polyline_field, require,
    sin_cos_deg, smoothstep, tan_deg, widen,
};

fn finite(v: f64) -> bool {
    v.is_finite()
}

fn positive(v: f64) -> bool {
    v.is_finite() && v > 0.0
}

/// Settings of [`carve_channel`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ChannelParams {
    /// Centreline `(x, z)` in world metres, in flow order (first to last vertex).
    pub polyline: Vec<[f64; 2]>,
    /// Floor width, metres (> 0).
    pub width_m: f64,
    /// Cut depth below the ground sampled along the centreline, metres (>= 0).
    pub depth_m: f64,
    /// Bank angle above horizontal, degrees, in `(0, 90)`.
    pub bank_slope_deg: f64,
    /// Keep the floor non-increasing along the flow.
    pub downhill_only: bool,
    /// Teardrop islands left standing at the original ground, at most 64.
    pub islands: u32,
    /// Island length along the flow, metres; `None` is `4 · width_m`.
    pub island_length_m: Option<f64>,
    /// Island maximum width, metres; `None` is `0.4 · width_m`.
    pub island_width_m: Option<f64>,
    /// Seed of the island placement.
    pub seed: u32,
}

impl Default for ChannelParams {
    fn default() -> Self {
        Self {
            polyline: Vec::new(),
            width_m: 20.0,
            depth_m: 5.0,
            bank_slope_deg: 30.0,
            downhill_only: true,
            islands: 0,
            island_length_m: None,
            island_width_m: None,
            seed: 0,
        }
    }
}

impl ChannelParams {
    /// A channel along `polyline`, other settings default.
    #[must_use]
    pub fn new(polyline: Vec<[f64; 2]>, width_m: f64, depth_m: f64) -> Self {
        Self {
            polyline,
            width_m,
            depth_m,
            ..Self::default()
        }
    }

    /// Checks the ranges.
    ///
    /// # Errors
    ///
    /// [`TerrainOpError::BadParam`] naming the first bad setting.
    pub fn validate(&self) -> Result<(), TerrainOpError> {
        clean_polyline(&self.polyline, "polyline")?;
        require(positive(self.width_m), "width_m", "must be finite and positive")?;
        require(
            finite(self.depth_m) && self.depth_m >= 0.0,
            "depth_m",
            "must be finite and at least 0",
        )?;
        require(
            finite(self.bank_slope_deg) && self.bank_slope_deg > 0.0 && self.bank_slope_deg < 90.0,
            "bank_slope_deg",
            "must be between 0 and 90",
        )?;
        require(self.islands <= 64, "islands", "must be at most 64")?;
        require(
            self.island_length_m.is_none_or(positive),
            "island_length_m",
            "must be finite and positive",
        )?;
        require(
            self.island_width_m.is_none_or(positive),
            "island_width_m",
            "must be finite and positive",
        )
    }
}

/// Carves a flat-floored channel along a polyline.
///
/// The floor lies `depth_m` below the ground sampled (bilinearly) every half cell along the line;
/// with `downhill_only` it is the running minimum, so it never rises toward the last vertex. Banks
/// rise from the floor edge (`width_m / 2` from the line) at `bank_slope_deg`. The channel only
/// cuts: each sample becomes `min(ground, floor + bank rise)`. Islands are left standing at the
/// original ground: blunt at the upstream nose, tapering to a point downstream.
///
/// # Errors
///
/// A grid or height error, or [`TerrainOpError::BadParam`].
pub fn carve_channel(grid: &OpGrid, heights: &[f32], p: &ChannelParams) -> Result<Vec<f32>, TerrainOpError> {
    grid.check_heights(heights)?;
    p.validate()?;
    let _span = tracing::info_span!(target: "regia_gen", "terrain_op.carve_channel").entered();
    let pts = clean_polyline(&p.polyline, "polyline")?;
    let src = widen(heights);
    let tan_b = tan_deg(p.bank_slope_deg);
    let half = p.width_m / 2.0;
    let reach = half + p.depth_m / tan_b + 2.0 * grid.max_cell();
    let fld = polyline_field(grid, &pts, reach);
    let (arc, px, pz) = densify_polyline(&pts, grid.min_cell() / 2.0);
    let mut floor_s: Vec<f64> = px
        .iter()
        .zip(&pz)
        .map(|(x, z)| grid.bilinear(&src, *x, *z) - p.depth_m)
        .collect();
    if p.downhill_only {
        for i in 1..floor_s.len() {
            floor_s[i] = floor_s[i].min(floor_s[i - 1]);
        }
    }
    let mut out = src.clone();
    for (i, o) in out.iter_mut().enumerate() {
        let d = fld.dist[i];
        if d.is_finite() {
            let floor = interp(fld.along[i], &arc, |k| floor_s[k]);
            let surface = floor + (d - half).max(0.0) * tan_b;
            *o = o.min(surface);
        }
    }
    if p.islands > 0 {
        let length = p.island_length_m.unwrap_or(4.0 * p.width_m);
        let max_w = p.island_width_m.unwrap_or(0.4 * p.width_m);
        let mut rng = SeedStream::new(u64::from(p.seed));
        let lo = 0.15 * fld.length;
        let hi = (0.85 * fld.length - length).max(lo);
        let n = p.islands as usize;
        let feather = grid.max_cell().max(0.15 * max_w);
        let mut keep = vec![0.0f64; out.len()];
        for k in 1..=n {
            // numpy linspace(lo, hi, n + 2)[1:-1].
            let slot = lo + (hi - lo) * k as f64 / (n + 1) as f64;
            let nose = slot + (rng.unit() - 0.5) * 0.3 * length;
            let lat0 = (rng.unit() - 0.5) * 0.2 * p.width_m;
            for (i, kv) in keep.iter_mut().enumerate() {
                if !fld.dist[i].is_finite() {
                    continue;
                }
                let tt = (fld.along[i] - nose) / length;
                if tt <= 0.0 || tt >= 1.0 {
                    continue;
                }
                // 2.598 = 3√3 / 2 makes the teardrop's widest point `max_w`.
                let hw = 0.5 * max_w * 2.598 * tt.sqrt() * (1.0 - tt);
                let m = smoothstep((hw - (fld.lateral[i] - lat0).abs()) / feather + 0.5);
                *kv = kv.max(m);
            }
        }
        for ((o, s), k) in out.iter_mut().zip(&src).zip(&keep) {
            *o += (s - *o) * k;
        }
    }
    Ok(out.into_iter().map(|v| v as f32).collect())
}

/// One set of parallel grooves.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct GrooveSet {
    /// Centre-to-centre spacing, metres (> 0).
    pub spacing_m: f64,
    /// Largest groove depth, metres.
    pub depth_m: f64,
    /// Direction the grooves run, degrees from +X toward +Z.
    pub angle_deg: f64,
    /// Groove width as a fraction of the spacing, `(0, 1]`.
    pub width_frac: f64,
}

impl Default for GrooveSet {
    fn default() -> Self {
        Self {
            spacing_m: 40.0,
            depth_m: 3.0,
            angle_deg: 0.0,
            width_frac: 0.3,
        }
    }
}

impl GrooveSet {
    /// A groove set.
    #[must_use]
    pub fn new(spacing_m: f64, depth_m: f64, angle_deg: f64, width_frac: f64) -> Self {
        Self {
            spacing_m,
            depth_m,
            angle_deg,
            width_frac,
        }
    }

    fn validate(&self) -> Result<(), TerrainOpError> {
        require(
            positive(self.spacing_m),
            "spacing_m",
            "must be finite and positive",
        )?;
        require(finite(self.depth_m), "depth_m", "must be finite")?;
        require(finite(self.angle_deg), "angle_deg", "must be finite")?;
        require(
            finite(self.width_frac) && self.width_frac > 0.0 && self.width_frac <= 1.0,
            "width_frac",
            "must be in (0, 1]",
        )
    }
}

/// Settings of [`groove_field`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct GrooveParams {
    /// Centre-to-centre spacing of the first set, metres (> 0).
    pub spacing_m: f64,
    /// Largest groove depth of the first set, metres.
    pub depth_m: f64,
    /// Direction the first set runs, degrees from +X toward +Z.
    pub angle_deg: f64,
    /// Groove width of the first set as a fraction of the spacing, `(0, 1]`.
    pub width_frac: f64,
    /// Sideways meander of the grooves, metres (>= 0).
    pub wobble_m: f64,
    /// 0 to 1: per-groove random depth scaling (0 is uniform).
    pub depth_variation: f64,
    /// A second set cut across the first; where they overlap, the deeper cut wins.
    pub cross: Option<GrooveSet>,
    /// Seed of the wobble and the depth variation.
    pub seed: u32,
}

impl Default for GrooveParams {
    fn default() -> Self {
        let set = GrooveSet::default();
        Self {
            spacing_m: set.spacing_m,
            depth_m: set.depth_m,
            angle_deg: set.angle_deg,
            width_frac: set.width_frac,
            wobble_m: 0.0,
            depth_variation: 0.2,
            cross: None,
            seed: 0,
        }
    }
}

impl GrooveParams {
    /// Grooves of `set`, no wobble, no depth variation, no cross set.
    #[must_use]
    pub fn new(set: GrooveSet) -> Self {
        Self {
            spacing_m: set.spacing_m,
            depth_m: set.depth_m,
            angle_deg: set.angle_deg,
            width_frac: set.width_frac,
            depth_variation: 0.0,
            ..Self::default()
        }
    }

    /// The first set.
    #[must_use]
    pub fn set(&self) -> GrooveSet {
        GrooveSet::new(self.spacing_m, self.depth_m, self.angle_deg, self.width_frac)
    }

    /// Checks the ranges.
    ///
    /// # Errors
    ///
    /// [`TerrainOpError::BadParam`] naming the first bad setting.
    pub fn validate(&self) -> Result<(), TerrainOpError> {
        self.set().validate()?;
        if let Some(c) = &self.cross {
            c.validate()?;
        }
        require(
            finite(self.wobble_m) && self.wobble_m >= 0.0,
            "wobble_m",
            "must be finite and at least 0",
        )?;
        require(
            finite(self.depth_variation) && (0.0..=1.0).contains(&self.depth_variation),
            "depth_variation",
            "must be 0 to 1",
        )
    }
}

/// Lattice hash of `(ix, iz)` to `[-1, 1]` (the hash C-18's noise uses).
fn hash_unit(ix: i64, iz: i64, seed: u32) -> f64 {
    let s = seed.wrapping_mul(2_246_822_519).wrapping_add(3_266_489_917);
    let a = (ix as u32).wrapping_mul(374_761_393);
    let b = (iz as u32).wrapping_mul(668_265_263);
    let mut h = a.wrapping_add(b).wrapping_add(s);
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    h ^= h >> 16;
    f64::from(h) / 4_294_967_295.0 * 2.0 - 1.0
}

/// Smooth value noise in `[-1, 1]` at lattice coordinates `(u, v)`.
fn value_noise(u: f64, v: f64, seed: u32) -> f64 {
    let (iu, iv) = (u.floor(), v.floor());
    let (fu, fv) = (smoothstep(u - iu), smoothstep(v - iv));
    let (i0, j0) = (iu as i64, iv as i64);
    let n00 = hash_unit(i0, j0, seed);
    let n10 = hash_unit(i0 + 1, j0, seed);
    let n01 = hash_unit(i0, j0 + 1, seed);
    let n11 = hash_unit(i0 + 1, j0 + 1, seed);
    let top = n00 + (n10 - n00) * fu;
    let bot = n01 + (n11 - n01) * fu;
    top + (bot - top) * fv
}

/// fBm in `[-1, 1]`: `octaves` of value noise, wavelength halving and amplitude halving per
/// octave, normalized by the amplitude sum.
fn fbm(x: f64, z: f64, seed: u32, wavelength: f64, octaves: u32) -> f64 {
    let (mut sum, mut norm, mut amp, mut freq) = (0.0, 0.0, 1.0, 1.0 / wavelength);
    for o in 0..octaves {
        sum += amp * value_noise(x * freq, z * freq, seed.wrapping_add(o.wrapping_mul(1013)));
        norm += amp;
        amp *= 0.5;
        freq *= 2.0;
    }
    sum / norm
}

fn groove_cut(grid: &OpGrid, gs: &GrooveSet, seed: u32, wobble_m: f64, variation: f64) -> Vec<f64> {
    let (s, c) = sin_cos_deg(gs.angle_deg);
    let wavelength = (gs.spacing_m * 8.0).max(8.0 * grid.max_cell());
    let width = gs.width_frac.max(1e-3);
    let mut cut = Vec::with_capacity(grid.len());
    for r in 0..grid.rows {
        for col in 0..grid.cols {
            let [x, z] = grid.position(col, r);
            let mut across = -x * s + z * c;
            if wobble_m > 0.0 {
                across += wobble_m * fbm(x, z, seed.wrapping_add(5), wavelength, 2);
            }
            let q = across / gs.spacing_m;
            let k = q.floor();
            let d = ((q - k) - 0.5).abs() * 2.0;
            let profile = smoothstep(1.0 - d / width);
            let vary = 1.0 + variation * hash_unit(k as i64, 0, seed);
            cut.push(profile * gs.depth_m * vary);
        }
    }
    cut
}

/// Cuts a field of parallel grooves (glacial or wind striations, plough lines), with an optional
/// crossing second set.
///
/// Groove `k` of a set is centred where `across = −x·sin a + z·cos a` equals
/// `(k + ½) · spacing_m`; its cross-section is a smoothstep `width_frac · spacing_m` wide and
/// `depth_m · (1 + depth_variation · hash(k))` deep. Where the two sets overlap, the deeper cut
/// wins.
///
/// # Errors
///
/// A grid or height error, or [`TerrainOpError::BadParam`].
pub fn groove_field(grid: &OpGrid, heights: &[f32], p: &GrooveParams) -> Result<Vec<f32>, TerrainOpError> {
    grid.check_heights(heights)?;
    p.validate()?;
    let _span = tracing::info_span!(target: "regia_gen", "terrain_op.groove_field").entered();
    let mut cut = groove_cut(grid, &p.set(), p.seed, p.wobble_m, p.depth_variation);
    if let Some(cross) = &p.cross {
        let second = groove_cut(
            grid,
            cross,
            p.seed.wrapping_add(101),
            p.wobble_m,
            p.depth_variation,
        );
        for (a, b) in cut.iter_mut().zip(second) {
            *a = a.max(b);
        }
    }
    Ok(heights
        .iter()
        .zip(cut)
        .map(|(h, c)| (f64::from(*h) - c) as f32)
        .collect())
}

/// Settings of [`carve_fjord`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct FjordParams {
    /// Valley centreline `(x, z)` in world metres.
    pub polyline: Vec<[f64; 2]>,
    /// Absolute floor height, metres (the heights' datum).
    pub floor_height_m: f64,
    /// Flat floor width, metres (> 0).
    pub floor_width_m: f64,
    /// Wall angle above horizontal, degrees, in `(0, 90)`.
    pub wall_slope_deg: f64,
    /// Horizontal length of the floor-to-wall rounding, metres; `None` is `floor_width_m / 4`.
    pub fillet_m: Option<f64>,
}

impl Default for FjordParams {
    fn default() -> Self {
        Self {
            polyline: Vec::new(),
            floor_height_m: 0.0,
            floor_width_m: 40.0,
            wall_slope_deg: 65.0,
            fillet_m: None,
        }
    }
}

impl FjordParams {
    /// A fjord along `polyline` with its floor at `floor_height_m`, `floor_width_m` wide.
    #[must_use]
    pub fn new(polyline: Vec<[f64; 2]>, floor_height_m: f64, floor_width_m: f64) -> Self {
        Self {
            polyline,
            floor_height_m,
            floor_width_m,
            ..Self::default()
        }
    }

    /// Checks the ranges.
    ///
    /// # Errors
    ///
    /// [`TerrainOpError::BadParam`] naming the first bad setting.
    pub fn validate(&self) -> Result<(), TerrainOpError> {
        clean_polyline(&self.polyline, "polyline")?;
        require(finite(self.floor_height_m), "floor_height_m", "must be finite")?;
        require(
            positive(self.floor_width_m),
            "floor_width_m",
            "must be finite and positive",
        )?;
        require(
            finite(self.wall_slope_deg) && self.wall_slope_deg > 0.0 && self.wall_slope_deg < 90.0,
            "wall_slope_deg",
            "must be between 0 and 90",
        )?;
        require(
            self.fillet_m.is_none_or(|f| f.is_finite() && f >= 0.0),
            "fillet_m",
            "must be finite and at least 0",
        )
    }
}

/// Carves a U-shaped valley along a polyline: a flat floor at `floor_height_m` across
/// `floor_width_m`, a parabolic fillet `fillet_m` long, then a straight wall at `wall_slope_deg`.
/// Ground already below that surface is left alone, so the valley only cuts.
///
/// # Errors
///
/// A grid or height error, or [`TerrainOpError::BadParam`].
pub fn carve_fjord(grid: &OpGrid, heights: &[f32], p: &FjordParams) -> Result<Vec<f32>, TerrainOpError> {
    grid.check_heights(heights)?;
    p.validate()?;
    let _span = tracing::info_span!(target: "regia_gen", "terrain_op.carve_fjord").entered();
    let pts = clean_polyline(&p.polyline, "polyline")?;
    let src = widen(heights);
    let tan_w = tan_deg(p.wall_slope_deg);
    let half = p.floor_width_m / 2.0;
    let f = p.fillet_m.unwrap_or(p.floor_width_m / 4.0).max(1e-6);
    let top = src.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let reach = half + (top - p.floor_height_m).max(0.0) / tan_w + f + 2.0 * grid.max_cell();
    let fld = polyline_field(grid, &pts, reach);
    Ok(src
        .iter()
        .zip(&fld.dist)
        .map(|(h, d)| {
            if !d.is_finite() {
                return *h as f32;
            }
            let x = (d - half).max(0.0);
            let rise = if x < f {
                tan_w * x * x / (2.0 * f)
            } else {
                tan_w * (x - f / 2.0)
            };
            h.min(p.floor_height_m + rise) as f32
        })
        .collect())
}
