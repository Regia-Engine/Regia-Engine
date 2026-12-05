// SPDX-License-Identifier: MPL-2.0
//! Terrain shaping and analysis operators (DO27 absorb row C-19, ADR-8515,
//! `book/agents/terrain-ops.md`): channel and fjord carving along a polyline, groove fields, an
//! open-pit mine with benches and haul ramps, slope and curvature maps, passable components, a
//! shortest passable path, and a clamp that keeps a fine visual heightfield within a limit of a
//! coarser simulation heightfield.
//!
//! Conventions, shared with `regia_terrain::ops` (row C-18):
//!
//! * A grid is row-major heights in metres. Row `r`, column `c` sits at world
//!   `x = origin[0] + (first[0] + c) · cell_m[0]`, `z = origin[1] + (first[1] + r) · cell_m[1]`
//!   ([`OpGrid`]); row 0 is the −Z edge. [`OpGrid::of_heightfield`] gives a
//!   [`crate::Heightfield`]'s frame.
//! * Angles are degrees, counter-clockwise from +X toward +Z.
//! * Operators are pure: they never change their input and return new heights. Everything random
//!   derives from an integer seed through a SplitMix64 stream ([`SeedStream`]), drawn in a fixed
//!   order. Iteration orders are fixed and no hash map is iterated, so the same input gives the
//!   same bits on every platform. Arithmetic is `f64` `+ − × ÷ sqrt floor`; the few angles go
//!   through `regia_core::math::detmath`.
//!
//! Re-implemented in Rust from the behavior of DO27's terrain tools (requirements only, tag
//! `regia-absorb-4` = c9513623f): `tools/terrain/terrain_features.py`, `tools/terrain/open_pit.py`,
//! `tools/terrain/terrain_erosion.py` (`max_slope_degrees`) and `tools/terrain_visual_fix.py`; see
//! `docs/provenance.md`.

use serde::{Deserialize, Serialize};

mod analysis;
mod carve;
mod open_pit;
mod visual_clamp;

pub use analysis::{
    PassableComponents, PathParams, PathResult, curvature_map, find_path, max_slope_degrees,
    passable_components, slope_map,
};
pub use carve::{
    ChannelParams, FjordParams, GrooveParams, GrooveSet, carve_channel, carve_fjord, groove_field,
};
pub use open_pit::{
    Bench, FILL_SLOPE, PitParams, PitResult, Portal, Ramp, Slump, carve_open_pit, ellipse_outline,
};
pub use visual_clamp::{ClampReport, VisualClampParams, clamp_visual_to_sim};

/// The largest grid an operator accepts, in samples (an 8193 × 8193 map).
pub const MAX_OP_SAMPLES: u64 = 8193 * 8193;

/// The most vertices a polyline or an outline may have.
pub const MAX_POLYLINE_POINTS: usize = 65_536;

/// Why an operator refused its input. [`TerrainOpError::code`] is the agent error code (the same
/// codes `terrain.apply_operator` uses for the C-18 operators).
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum TerrainOpError {
    /// The grid frame is unusable or the heights do not match it.
    #[error("bad grid: {0}")]
    BadGrid(String),
    /// An input height is NaN or infinite.
    #[error("height sample {index} is not finite")]
    NonFinite {
        /// Row-major index of the first bad sample.
        index: usize,
    },
    /// A parameter is out of range.
    #[error("`{name}` {reason}")]
    BadParam {
        /// The parameter.
        name: &'static str,
        /// What it must be.
        reason: &'static str,
    },
    /// An open-pit outline leaves the grid.
    #[error("the pit outline leaves the heightfield")]
    OutlineLeavesGrid,
    /// An open-pit outline is too small for its benches.
    #[error(
        "outline too small: the deepest point is {deepest_m:.1} m from the rim but the benches need {needed_m:.1} m plus a floor"
    )]
    PitTooSmall {
        /// Largest inset distance inside the outline, metres.
        deepest_m: f64,
        /// Inset the benches need before the floor starts, metres.
        needed_m: f64,
    },
}

impl TerrainOpError {
    /// The agent error code: `op_bad_grid`, `op_non_finite`, `op_bad_param`,
    /// `op_outline_leaves_grid` or `op_pit_too_small`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadGrid(_) => "op_bad_grid",
            Self::NonFinite { .. } => "op_non_finite",
            Self::BadParam { .. } => "op_bad_param",
            Self::OutlineLeavesGrid => "op_outline_leaves_grid",
            Self::PitTooSmall { .. } => "op_pit_too_small",
        }
    }
}

impl From<TerrainOpError> for crate::GenError {
    fn from(e: TerrainOpError) -> Self {
        crate::GenError::InvalidInput(format!("{} ({})", e, e.code()))
    }
}

/// Where a row-major height grid sits in the world (the same fields as C-18's
/// `regia_terrain::ops::GridFrame`, so a frame converts field by field).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpGrid {
    /// Sample columns (along +X).
    pub cols: u32,
    /// Sample rows (along +Z).
    pub rows: u32,
    /// Distance between neighboring samples along X and Z, metres.
    pub cell_m: [f64; 2],
    /// World `(x, z)` of sample (0, 0) of the full map this grid is a window of, metres.
    pub origin: [f64; 2],
    /// Full-map `(col, row)` of this grid's sample (0, 0); `[0, 0]` for a whole map.
    #[serde(default)]
    pub first: [u32; 2],
}

impl OpGrid {
    /// A frame, checked: at least 2 × 2 samples, at most [`MAX_OP_SAMPLES`], finite positive
    /// cells and a finite origin.
    ///
    /// # Errors
    ///
    /// [`TerrainOpError::BadGrid`].
    pub fn new(cols: u32, rows: u32, cell_m: [f64; 2], origin: [f64; 2]) -> Result<Self, TerrainOpError> {
        let g = Self {
            cols,
            rows,
            cell_m,
            origin,
            first: [0, 0],
        };
        g.check()?;
        Ok(g)
    }

    /// Square `cell_m` cells with sample (0, 0) at the world origin (DO27's field coordinates).
    ///
    /// # Errors
    ///
    /// As [`OpGrid::new`].
    pub fn square(cols: u32, rows: u32, cell_m: f64) -> Result<Self, TerrainOpError> {
        Self::new(cols, rows, [cell_m, cell_m], [0.0, 0.0])
    }

    /// The frame of a [`crate::Heightfield`] (centered on the origin, `spacing` cells).
    #[must_use]
    pub fn of_heightfield(hf: &crate::Heightfield) -> Self {
        let s = f64::from(hf.spacing);
        Self {
            cols: hf.width,
            rows: hf.height,
            cell_m: [s, s],
            origin: [
                -f64::from(hf.width - 1) * s * 0.5,
                -f64::from(hf.height - 1) * s * 0.5,
            ],
            first: [0, 0],
        }
    }

    /// The same frame as a window starting at full-map sample `first`.
    ///
    /// # Errors
    ///
    /// [`TerrainOpError::BadGrid`] when the window's last index overflows.
    pub fn with_first(mut self, first: [u32; 2]) -> Result<Self, TerrainOpError> {
        if first[0].checked_add(self.cols).is_none() || first[1].checked_add(self.rows).is_none() {
            return Err(TerrainOpError::BadGrid("the window start overflows".into()));
        }
        self.first = first;
        Ok(self)
    }

    /// Samples in the grid.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cols as usize * self.rows as usize
    }

    /// Whether the grid holds no sample (never true for a checked frame).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// World `(x, z)` of sample `(col, row)`, metres.
    #[must_use]
    pub fn position(&self, col: u32, row: u32) -> [f64; 2] {
        [
            self.origin[0] + f64::from(self.first[0] + col) * self.cell_m[0],
            self.origin[1] + f64::from(self.first[1] + row) * self.cell_m[1],
        ]
    }

    /// Continuous `(col, row)` of a world point (not clamped).
    #[must_use]
    pub fn grid_of(&self, x: f64, z: f64) -> [f64; 2] {
        [
            (x - self.origin[0]) / self.cell_m[0] - f64::from(self.first[0]),
            (z - self.origin[1]) / self.cell_m[1] - f64::from(self.first[1]),
        ]
    }

    /// The smaller cell edge, metres.
    #[must_use]
    pub fn min_cell(&self) -> f64 {
        self.cell_m[0].min(self.cell_m[1])
    }

    /// The larger cell edge, metres.
    #[must_use]
    pub fn max_cell(&self) -> f64 {
        self.cell_m[0].max(self.cell_m[1])
    }

    /// The inclusive sample rectangle `[c0, r0, c1, r1]` holding every sample whose position
    /// lies in the world box `[x0, z0] .. [x1, z1]`, or `None` when the box misses the grid.
    #[must_use]
    pub fn window_box(&self, x0: f64, z0: f64, x1: f64, z1: f64) -> Option<[u32; 4]> {
        let lo = self.grid_of(x0, z0);
        let hi = self.grid_of(x1, z1);
        let max = [f64::from(self.cols - 1), f64::from(self.rows - 1)];
        let finite = lo.iter().chain(hi.iter()).all(|v| v.is_finite());
        if !finite || lo[0] > max[0] || lo[1] > max[1] || hi[0] < 0.0 || hi[1] < 0.0 {
            return None;
        }
        Some([
            lo[0].ceil().max(0.0) as u32,
            lo[1].ceil().max(0.0) as u32,
            hi[0].floor().min(max[0]) as u32,
            hi[1].floor().min(max[1]) as u32,
        ])
    }

    fn check(&self) -> Result<(), TerrainOpError> {
        if self.cols < 2 || self.rows < 2 {
            return Err(TerrainOpError::BadGrid(format!(
                "the grid must be at least 2 x 2 samples, got {} x {}",
                self.cols, self.rows
            )));
        }
        let samples = u64::from(self.cols) * u64::from(self.rows);
        if samples > MAX_OP_SAMPLES {
            return Err(TerrainOpError::BadGrid(format!(
                "the grid holds {samples} samples, more than {MAX_OP_SAMPLES}"
            )));
        }
        let cell_ok = self.cell_m.iter().all(|c| c.is_finite() && *c > 0.0);
        if !cell_ok || !self.origin.iter().all(|o| o.is_finite()) {
            return Err(TerrainOpError::BadGrid(format!(
                "the cell size {:?} must be finite and positive and the origin {:?} finite",
                self.cell_m, self.origin
            )));
        }
        Ok(())
    }

    /// Checks the frame and that `heights` holds exactly its samples, all finite.
    ///
    /// # Errors
    ///
    /// [`TerrainOpError::BadGrid`] or [`TerrainOpError::NonFinite`].
    pub fn check_heights(&self, heights: &[f32]) -> Result<(), TerrainOpError> {
        self.check()?;
        if heights.len() != self.len() {
            return Err(TerrainOpError::BadGrid(format!(
                "the grid needs {} heights, got {}",
                self.len(),
                heights.len()
            )));
        }
        if let Some(index) = heights.iter().position(|h| !h.is_finite()) {
            return Err(TerrainOpError::NonFinite { index });
        }
        Ok(())
    }

    /// Bilinear height at world `(x, z)`, positions clamped to the grid edge (`f64` heights).
    #[must_use]
    pub(crate) fn bilinear(&self, h: &[f64], x: f64, z: f64) -> f64 {
        let [u, v] = self.grid_of(x, z);
        bilinear_at(h, self.cols as usize, self.rows as usize, u, v)
    }
}

/// Bilinear sample of a row-major `cols × rows` grid at fractional `(col, row)`, clamped.
pub(crate) fn bilinear_at(h: &[f64], cols: usize, rows: usize, u: f64, v: f64) -> f64 {
    let u = if u.is_nan() {
        0.0
    } else {
        u.clamp(0.0, (cols - 1) as f64)
    };
    let v = if v.is_nan() {
        0.0
    } else {
        v.clamp(0.0, (rows - 1) as f64)
    };
    let c0 = (u.floor() as usize).min(cols - 2);
    let r0 = (v.floor() as usize).min(rows - 2);
    let (fc, fr) = (u - c0 as f64, v - r0 as f64);
    let at = |c: usize, r: usize| h[r * cols + c];
    let top = at(c0, r0) * (1.0 - fc) + at(c0 + 1, r0) * fc;
    let bot = at(c0, r0 + 1) * (1.0 - fc) + at(c0 + 1, r0 + 1) * fc;
    top * (1.0 - fr) + bot * fr
}

/// `3t² − 2t³` of `t` clamped to `[0, 1]`.
#[inline]
pub(crate) fn smoothstep(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// `(sin, cos)` of an angle in degrees, the same bits on every platform; exact at multiples of
/// 90°.
pub(crate) fn sin_cos_deg(deg: f64) -> (f64, f64) {
    let d = deg.rem_euclid(360.0);
    if d == 0.0 {
        (0.0, 1.0)
    } else if d == 90.0 {
        (1.0, 0.0)
    } else if d == 180.0 {
        (0.0, -1.0)
    } else if d == 270.0 {
        (-1.0, 0.0)
    } else {
        let (s, c) = regia_core::math::detmath::det_sin_cos(d.to_radians() as f32);
        (f64::from(s), f64::from(c))
    }
}

/// `tan` of an angle in degrees in `(0, 90)`, through [`sin_cos_deg`].
pub(crate) fn tan_deg(deg: f64) -> f64 {
    let (s, c) = sin_cos_deg(deg);
    s / c
}

/// `atan(rise)` in degrees, the same bits on every platform.
pub(crate) fn atan_deg(rise: f64) -> f64 {
    f64::from(regia_core::math::detmath::det_atan2(rise as f32, 1.0)).to_degrees()
}

/// A parameter check: `Err(BadParam)` unless `ok`.
pub(crate) fn require(ok: bool, name: &'static str, reason: &'static str) -> Result<(), TerrainOpError> {
    if ok {
        Ok(())
    } else {
        Err(TerrainOpError::BadParam { name, reason })
    }
}

/// Checks a polyline: finite, at most [`MAX_POLYLINE_POINTS`], and at least two distinct
/// points after dropping repeats; returns the cleaned points.
pub(crate) fn clean_polyline(
    points: &[[f64; 2]],
    name: &'static str,
) -> Result<Vec<[f64; 2]>, TerrainOpError> {
    require(
        points.len() <= MAX_POLYLINE_POINTS,
        name,
        "has more than 65536 points",
    )?;
    require(
        points.iter().all(|p| p[0].is_finite() && p[1].is_finite()),
        name,
        "must hold finite points",
    )?;
    let mut out: Vec<[f64; 2]> = Vec::with_capacity(points.len());
    for p in points {
        let keep = out.last().is_none_or(|q| dist(*p, *q) > 1e-9);
        if keep {
            out.push(*p);
        }
    }
    require(out.len() >= 2, name, "needs at least two distinct points")?;
    Ok(out)
}

/// Euclidean distance between two points.
#[inline]
pub(crate) fn dist(a: [f64; 2], b: [f64; 2]) -> f64 {
    let (dx, dz) = (a[0] - b[0], a[1] - b[1]);
    (dx * dx + dz * dz).sqrt()
}

/// Heights as `f64`.
pub(crate) fn widen(h: &[f32]) -> Vec<f64> {
    h.iter().map(|v| f64::from(*v)).collect()
}

/// A deterministic stream of uniform numbers from an integer seed (SplitMix64, Steele, Lea and
/// Flood, "Fast splittable pseudorandom number generators", OOPSLA 2014). Not DO27's numpy
/// stream: a Regia seed gives a Regia layout.
#[derive(Clone, Debug)]
pub struct SeedStream(u64);

impl SeedStream {
    /// A stream for `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed ^ 0x5EED_C19A_0000_0000)
    }

    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A uniform number in `[0, 1)` (53 bits).
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// A uniform integer in `lo..hi` (`hi > lo`).
    pub fn range(&mut self, lo: u32, hi: u32) -> u32 {
        let span = u64::from(hi - lo);
        lo + (self.next_u64() % span) as u32
    }
}

/// Nearest-point queries over a fixed point set: a uniform bucket grid, buckets scanned in a fixed
/// order, ties to the lowest index.
pub(crate) struct PointIndex {
    pts: Vec<[f64; 2]>,
    bucket: f64,
    lo: [f64; 2],
    dims: [usize; 2],
    cells: Vec<Vec<u32>>,
}

impl PointIndex {
    /// Indexes `pts` with buckets of `bucket` metres (> 0).
    pub(crate) fn new(pts: Vec<[f64; 2]>, bucket: f64) -> Self {
        let mut lo = [f64::INFINITY; 2];
        let mut hi = [f64::NEG_INFINITY; 2];
        for p in &pts {
            lo = [lo[0].min(p[0]), lo[1].min(p[1])];
            hi = [hi[0].max(p[0]), hi[1].max(p[1])];
        }
        if pts.is_empty() {
            lo = [0.0; 2];
            hi = [0.0; 2];
        }
        let bucket = bucket.max((hi[0] - lo[0]).max(hi[1] - lo[1]) / 4095.0);
        let dims = [0, 1].map(|k| (((hi[k] - lo[k]) / bucket).floor() as usize + 1).min(4096));
        let mut cells = vec![Vec::new(); dims[0] * dims[1]];
        for (i, p) in pts.iter().enumerate() {
            let c = Self::bucket_of(p, lo, bucket, dims);
            cells[c[1] * dims[0] + c[0]].push(i as u32);
        }
        Self {
            pts,
            bucket,
            lo,
            dims,
            cells,
        }
    }

    fn bucket_of(p: &[f64; 2], lo: [f64; 2], bucket: f64, dims: [usize; 2]) -> [usize; 2] {
        [0, 1].map(|k| {
            let v = ((p[k] - lo[k]) / bucket).floor();
            if v <= 0.0 {
                0
            } else {
                (v as usize).min(dims[k] - 1)
            }
        })
    }

    /// The nearest point within `max_d` of `q` (strictly closer), as `(distance, index)`.
    pub(crate) fn nearest_within(&self, q: [f64; 2], max_d: f64) -> Option<(f64, usize)> {
        if self.pts.is_empty() {
            return None;
        }
        let reach = (max_d / self.bucket).ceil().min(4096.0) as i64 + 1;
        let qb = [0, 1].map(|k| ((q[k] - self.lo[k]) / self.bucket).floor());
        let mut best: Option<(f64, usize)> = None;
        let b0 = [0, 1].map(|k| (qb[k] as i64 - reach).max(0));
        let b1 = [0, 1].map(|k| (qb[k] as i64 + reach).min(self.dims[k] as i64 - 1));
        if b0[0] > b1[0] || b0[1] > b1[1] {
            return None;
        }
        for by in b0[1]..=b1[1] {
            for bx in b0[0]..=b1[0] {
                for &i in &self.cells[by as usize * self.dims[0] + bx as usize] {
                    let d = dist(q, self.pts[i as usize]);
                    if d < max_d && best.is_none_or(|(bd, bi)| d < bd || (d == bd && (i as usize) < bi)) {
                        best = Some((d, i as usize));
                    }
                }
            }
        }
        best
    }

    /// The distance from `q` to the nearest point (any distance).
    pub(crate) fn nearest_distance(&self, q: [f64; 2]) -> f64 {
        let mut reach = self.bucket;
        loop {
            if let Some((d, _)) = self.nearest_within(q, reach) {
                // A point within `reach` was found; a closer one cannot be outside it.
                return d;
            }
            if reach > 1.0e12 || self.pts.is_empty() {
                return f64::INFINITY;
            }
            reach *= 4.0;
        }
    }
}

/// Per-sample relation of a grid to a polyline: distance, arc length of the nearest point and
/// signed lateral offset (positive left of travel), within `reach` of the line.
pub(crate) struct PolylineField {
    /// Distance to the line, `INFINITY` beyond `reach`.
    pub dist: Vec<f64>,
    /// Arc length from the first vertex to the nearest point.
    pub along: Vec<f64>,
    /// Signed perpendicular offset.
    pub lateral: Vec<f64>,
    /// Total length of the line.
    pub length: f64,
}

/// [`PolylineField`] of `pts` (cleaned) over `grid`: segments in order, the first strictly
/// nearest segment wins.
pub(crate) fn polyline_field(grid: &OpGrid, pts: &[[f64; 2]], reach: f64) -> PolylineField {
    let n = grid.len();
    let mut f = PolylineField {
        dist: vec![f64::INFINITY; n],
        along: vec![0.0; n],
        lateral: vec![0.0; n],
        length: 0.0,
    };
    let cols = grid.cols as usize;
    let mut s0 = 0.0;
    for w in pts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let (sx, sz) = (b[0] - a[0], b[1] - a[1]);
        let seg = (sx * sx + sz * sz).sqrt();
        let window = grid.window_box(
            a[0].min(b[0]) - reach,
            a[1].min(b[1]) - reach,
            a[0].max(b[0]) + reach,
            a[1].max(b[1]) + reach,
        );
        if let Some([c0, r0, c1, r1]) = window {
            for r in r0..=r1 {
                for c in c0..=c1 {
                    let [x, z] = grid.position(c, r);
                    let (px, pz) = (x - a[0], z - a[1]);
                    let t = ((px * sx + pz * sz) / (seg * seg)).clamp(0.0, 1.0);
                    let (qx, qz) = (px - t * sx, pz - t * sz);
                    let d = (qx * qx + qz * qz).sqrt();
                    let i = r as usize * cols + c as usize;
                    if d < f.dist[i] {
                        f.dist[i] = d;
                        f.along[i] = s0 + t * seg;
                        f.lateral[i] = (sx * pz - sz * px) / seg;
                    }
                }
            }
        }
        s0 += seg;
    }
    for d in &mut f.dist {
        if *d > reach {
            *d = f64::INFINITY;
        }
    }
    f.length = s0;
    f
}

/// Resamples a cleaned polyline every `step` metres: `(arc, x, z)`; the last sample is clamped to
/// the line's end.
pub(crate) fn densify_polyline(pts: &[[f64; 2]], step: f64) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let mut cum = vec![0.0];
    for w in pts.windows(2) {
        let last = cum[cum.len() - 1];
        cum.push(last + dist(w[0], w[1]));
    }
    let total = cum[cum.len() - 1];
    let mut arc = Vec::new();
    let mut k = 0u64;
    loop {
        let s = k as f64 * step;
        if s >= total + step * 0.5 {
            break;
        }
        arc.push(s.min(total));
        k += 1;
    }
    let xs = arc.iter().map(|s| interp(*s, &cum, |i| pts[i][0])).collect();
    let zs = arc.iter().map(|s| interp(*s, &cum, |i| pts[i][1])).collect();
    (arc, xs, zs)
}

/// Piecewise-linear interpolation of `y(i)` at `x` over increasing knots `xp`, clamped at the
/// ends (numpy `interp` semantics: the last knot that is `<= x` starts the segment).
pub(crate) fn interp(x: f64, xp: &[f64], y: impl Fn(usize) -> f64) -> f64 {
    let n = xp.len();
    if n == 0 {
        return 0.0;
    }
    if x <= xp[0] {
        return y(0);
    }
    if x >= xp[n - 1] {
        return y(n - 1);
    }
    let j = xp.partition_point(|v| *v <= x) - 1;
    let (x0, x1) = (xp[j], xp[j + 1]);
    if x1 == x0 {
        return y(j + 1);
    }
    let t = (x - x0) / (x1 - x0);
    y(j) + (y(j + 1) - y(j)) * t
}

/// `numpy.gradient` of a 1-D sequence with unit spacing: central differences inside, one-sided
/// at the ends.
pub(crate) fn gradient_1d(v: &[f64]) -> Vec<f64> {
    let n = v.len();
    if n < 2 {
        return vec![0.0; n];
    }
    (0..n)
        .map(|i| {
            if i == 0 {
                v[1] - v[0]
            } else if i == n - 1 {
                v[n - 1] - v[n - 2]
            } else {
                (v[i + 1] - v[i - 1]) * 0.5
            }
        })
        .collect()
}

/// A Gaussian smoothing of `v` (`scipy.ndimage.gaussian_filter1d`, `mode="nearest"`, truncated
/// at 4 σ).
pub(crate) fn gaussian_1d(v: &[f64], sigma: f64) -> Vec<f64> {
    let radius = (4.0 * sigma + 0.5).floor() as i64;
    let w: Vec<f64> = (-radius..=radius)
        .map(|k| {
            let x = k as f64 / sigma;
            f64::from(regia_core::math::det::exp((-0.5 * x * x) as f32))
        })
        .collect();
    let norm: f64 = w.iter().sum();
    let n = v.len() as i64;
    (0..n)
        .map(|i| {
            let mut s = 0.0;
            for (j, wk) in w.iter().enumerate() {
                let k = (i + j as i64 - radius).clamp(0, n - 1);
                s += wk * v[k as usize];
            }
            s / norm
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_index_matches_brute_force() {
        let mut rng = SeedStream::new(3);
        let pts: Vec<[f64; 2]> = (0..300)
            .map(|_| [rng.unit() * 200.0 - 50.0, rng.unit() * 90.0])
            .collect();
        let idx = PointIndex::new(pts.clone(), 7.0);
        for _ in 0..200 {
            let q = [rng.unit() * 300.0 - 100.0, rng.unit() * 200.0 - 50.0];
            let brute = pts.iter().enumerate().map(|(i, p)| (dist(q, *p), i)).fold(
                None::<(f64, usize)>,
                |b, (d, i)| match b {
                    Some((bd, _)) if bd <= d => b,
                    _ => Some((d, i)),
                },
            );
            let Some((bd, bi)) = brute else { continue };
            assert_eq!(idx.nearest_within(q, bd + 1.0), Some((bd, bi)));
            assert_eq!(idx.nearest_within(q, bd), None);
            assert_eq!(idx.nearest_distance(q), bd);
        }
    }

    #[test]
    fn interp_and_densify_follow_numpy() {
        let xp = [0.0, 1.0, 3.0];
        let y = |i: usize| [10.0, 20.0, 0.0][i];
        assert_eq!(interp(-1.0, &xp, y), 10.0);
        assert_eq!(interp(0.5, &xp, y), 15.0);
        assert_eq!(interp(2.0, &xp, y), 10.0);
        assert_eq!(interp(9.0, &xp, y), 0.0);
        let (arc, xs, _) = densify_polyline(&[[0.0, 0.0], [10.0, 0.0]], 2.5);
        assert_eq!(arc, vec![0.0, 2.5, 5.0, 7.5, 10.0]);
        assert_eq!(xs, arc);
    }
}
