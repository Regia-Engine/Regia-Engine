// SPDX-License-Identifier: MPL-2.0
//! An open-pit mine: terraced benches (faces at a fixed angle, flat benches, a flat floor) carved
//! inside a closed outline, haul ramps spiralling down the walls at a grade limit, optional talus
//! slumps on the walls, and the geometry for gameplay: bench polygons, ramp centrelines and
//! gallery portal points at the foot of every face.
//!
//! Pit profile, by the inset distance `d` inward from the outline (the rim): face `k` (1..n) drops
//! `bench_height_m` over a run of `bench_height_m / tan(face_angle)` starting at
//! `d = (k − 1)(run + bench_width_m)`; bench `k < n` is flat at `rim − k · bench_height_m` for
//! `bench_width_m`; bench `n` is the floor. The pit only removes material, except for the fill
//! embankments of a haul ramp (at most [`FILL_SLOPE`]).

use serde::{Deserialize, Serialize};

use super::{
    OpGrid, PointIndex, SeedStream, TerrainOpError, dist, gaussian_1d, gradient_1d, require, sin_cos_deg,
    smoothstep, tan_deg, widen,
};

/// Embankment slope beside a ramp, rise over run.
pub const FILL_SLOPE: f64 = 1.0 / 1.5;

/// The most outline points.
const MAX_OUTLINE: usize = 16_384;

/// Settings of [`carve_open_pit`]. `outline` is a closed polygon in world metres (the closing
/// edge is implied).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct PitParams {
    /// The rim polygon `(x, z)`, at least 3 points.
    pub outline: Vec<[f64; 2]>,
    /// Drop of each face, metres (> 0).
    pub bench_height_m: f64,
    /// Width of each flat bench, metres (> 0).
    pub bench_width_m: f64,
    /// Face angle above horizontal, degrees, 20 to 85.
    pub face_angle_deg: f64,
    /// Benches including the floor, 1 to 64 (the pit is `benches · bench_height_m` deep).
    pub benches: u32,
    /// Haul ramp width, metres (> 0 when there are ramps).
    pub ramp_width_m: f64,
    /// Haul ramp grade limit, percent, 0.5 to 40.
    pub ramp_grade_pct: f64,
    /// Haul ramps, 0 to 8, spaced evenly round the rim.
    pub ramps: u32,
    /// Talus slumps on the walls, 0 to 32.
    pub slumps: u32,
    /// Slump radius, metres; `None` is twice the bench pitch (face run plus bench width).
    pub slump_radius_m: Option<f64>,
    /// Slump angle of repose, degrees, in `(0, 90)`.
    pub slump_repose_deg: f64,
    /// Gallery portals per bench face, 0 to 64.
    pub portals_per_bench: u32,
    /// Rim reference height, metres; `None` is the mean ground on a ring two cells wide just
    /// outside the outline.
    pub rim_level_m: Option<f64>,
    /// Ramp winding; `None` lets the seed choose.
    pub clockwise: Option<bool>,
    /// Seed of the ramp phase, the winding, the slumps and the portals.
    pub seed: u32,
}

impl Default for PitParams {
    fn default() -> Self {
        Self {
            outline: Vec::new(),
            bench_height_m: 12.0,
            bench_width_m: 20.0,
            face_angle_deg: 62.0,
            benches: 4,
            ramp_width_m: 14.0,
            ramp_grade_pct: 10.0,
            ramps: 1,
            slumps: 0,
            slump_radius_m: None,
            slump_repose_deg: 35.0,
            portals_per_bench: 2,
            rim_level_m: None,
            clockwise: None,
            seed: 0,
        }
    }
}

impl PitParams {
    /// A pit inside `outline`, other settings default.
    #[must_use]
    pub fn new(outline: Vec<[f64; 2]>) -> Self {
        Self {
            outline,
            ..Self::default()
        }
    }

    /// Horizontal run of one face, metres.
    #[must_use]
    pub fn face_run_m(&self) -> f64 {
        self.bench_height_m / tan_deg(self.face_angle_deg)
    }

    /// Depth of the floor below the rim, metres.
    #[must_use]
    pub fn total_depth_m(&self) -> f64 {
        f64::from(self.benches) * self.bench_height_m
    }

    /// Inset from the rim at which the floor begins, metres.
    #[must_use]
    pub fn floor_inset_m(&self) -> f64 {
        f64::from(self.benches.saturating_sub(1)) * (self.face_run_m() + self.bench_width_m)
            + self.face_run_m()
    }

    /// Checks the ranges.
    ///
    /// # Errors
    ///
    /// [`TerrainOpError::BadParam`] naming the first bad setting.
    pub fn validate(&self) -> Result<(), TerrainOpError> {
        let pos = |v: f64| v.is_finite() && v > 0.0;
        require(
            self.outline.len() >= 3 && self.outline.len() <= MAX_OUTLINE,
            "outline",
            "needs 3 to 16384 points",
        )?;
        require(
            self.outline.iter().all(|p| p[0].is_finite() && p[1].is_finite()),
            "outline",
            "must hold finite points",
        )?;
        require(
            pos(self.bench_height_m),
            "bench_height_m",
            "must be finite and positive",
        )?;
        require(
            pos(self.bench_width_m),
            "bench_width_m",
            "must be finite and positive",
        )?;
        require(
            self.face_angle_deg.is_finite() && (20.0..=85.0).contains(&self.face_angle_deg),
            "face_angle_deg",
            "must be 20 to 85",
        )?;
        require((1..=64).contains(&self.benches), "benches", "must be 1 to 64")?;
        require(self.ramps <= 8, "ramps", "must be at most 8")?;
        require(self.slumps <= 32, "slumps", "must be at most 32")?;
        require(
            self.portals_per_bench <= 64,
            "portals_per_bench",
            "must be at most 64",
        )?;
        if self.ramps > 0 {
            require(
                pos(self.ramp_width_m),
                "ramp_width_m",
                "must be finite and positive",
            )?;
            require(
                self.ramp_grade_pct.is_finite() && (0.5..=40.0).contains(&self.ramp_grade_pct),
                "ramp_grade_pct",
                "must be 0.5 to 40",
            )?;
        }
        require(
            self.slump_radius_m.is_none_or(pos),
            "slump_radius_m",
            "must be finite and positive",
        )?;
        require(
            self.slump_repose_deg.is_finite() && self.slump_repose_deg > 0.0 && self.slump_repose_deg < 90.0,
            "slump_repose_deg",
            "must be between 0 and 90",
        )?;
        require(
            self.rim_level_m.is_none_or(f64::is_finite),
            "rim_level_m",
            "must be finite",
        )
    }
}

/// One bench (the last one is the floor).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bench {
    /// 1..=n; n is the floor.
    pub index: u32,
    /// Height of the flat, metres.
    pub elevation_m: f64,
    /// Whether this is the floor.
    pub is_floor: bool,
    /// Inset of the flat's outer edge (the foot of the face above it), metres.
    pub inset_outer_m: f64,
    /// Inset of the flat's inner edge, metres; `None` for the floor.
    pub inset_inner_m: Option<f64>,
    /// Polygon at `inset_outer_m`, world `(x, z)`.
    pub outer: Vec<[f64; 2]>,
    /// Polygon at `inset_inner_m`; `None` for the floor.
    pub inner: Option<Vec<[f64; 2]>>,
    /// Flat width, metres; `None` for the floor.
    pub width_m: Option<f64>,
}

/// One haul ramp.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ramp {
    /// 0-based.
    pub index: u32,
    /// Width, metres.
    pub width_m: f64,
    /// Grade limit, rise over run.
    pub grade_limit: f64,
    /// Centreline `(x, z, elevation)` in world metres, from the entry outside the rim down to the
    /// floor.
    pub centerline: Vec<[f64; 3]>,
    /// Horizontal length, metres.
    pub length_m: f64,
    /// Steepest centreline segment, rise over run (never above `grade_limit`).
    pub max_grade: f64,
    /// Winding.
    pub clockwise: bool,
}

/// A gallery portal point at the foot of a face.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Portal {
    /// Bench whose level the portal sits on.
    pub bench_index: u32,
    /// World `(x, z)`.
    pub position: [f64; 2],
    /// Height, metres.
    pub elevation_m: f64,
    /// Unit vector out of the wall, into the pit.
    pub facing: [f64; 2],
    /// Unit vector a tunnel runs into the wall (`−facing`).
    pub tunnel_direction: [f64; 2],
}

/// A talus slump on a face.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Slump {
    /// World `(x, z)`.
    pub center: [f64; 2],
    /// Radius, metres.
    pub radius_m: f64,
    /// Face it collapsed.
    pub face_index: u32,
    /// Volume removed, m³.
    pub removed_m3: f64,
    /// Volume deposited, m³.
    pub deposited_m3: f64,
}

/// What [`carve_open_pit`] built.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PitResult {
    /// The carved heights, row-major.
    #[serde(skip)]
    pub heights: Vec<f32>,
    /// Rim reference height, metres.
    pub rim_level_m: f64,
    /// Floor height, metres.
    pub floor_level_m: f64,
    /// Benches, outermost first; the last is the floor.
    pub benches: Vec<Bench>,
    /// Haul ramps.
    pub ramps: Vec<Ramp>,
    /// Gallery portals.
    pub portals: Vec<Portal>,
    /// Talus slumps.
    pub slumps: Vec<Slump>,
    /// Design warnings (a tight ramp turn, ramps too close, a slump that found no room).
    pub warnings: Vec<String>,
}

/// A closed polygon with an exact signed distance (positive inside).
struct Outline {
    a: Vec<[f64; 2]>,
    b: Vec<[f64; 2]>,
    len: Vec<f64>,
    cum: Vec<f64>,
    perimeter: f64,
}

impl Outline {
    fn new(pts: &[[f64; 2]]) -> Result<Self, TerrainOpError> {
        let a = pts.to_vec();
        let b: Vec<[f64; 2]> = (0..pts.len()).map(|i| pts[(i + 1) % pts.len()]).collect();
        let len: Vec<f64> = a.iter().zip(&b).map(|(p, q)| dist(*p, *q)).collect();
        require(len.iter().all(|l| *l > 0.0), "outline", "has a zero-length edge")?;
        let mut cum = vec![0.0];
        for l in &len {
            let last = cum[cum.len() - 1];
            cum.push(last + l);
        }
        let perimeter = cum[cum.len() - 1];
        Ok(Self {
            a,
            b,
            len,
            cum,
            perimeter,
        })
    }

    fn sdf(&self, x: f64, z: f64) -> f64 {
        let mut best = f64::INFINITY;
        let mut inside = false;
        for (p, q) in self.a.iter().zip(&self.b) {
            let (dx, dz) = (q[0] - p[0], q[1] - p[1]);
            let t = (((x - p[0]) * dx + (z - p[1]) * dz) / (dx * dx + dz * dz)).clamp(0.0, 1.0);
            let (ex, ez) = (x - (p[0] + t * dx), z - (p[1] + t * dz));
            best = best.min(ex * ex + ez * ez);
            if dz != 0.0 && ((p[1] > z) != (q[1] > z)) {
                let xi = p[0] + (z - p[1]) * dx / dz;
                if x < xi {
                    inside = !inside;
                }
            }
        }
        let d = best.sqrt();
        if inside { d } else { -d }
    }

    /// The point at arc-length fraction `frac` and the unit normal pointing inward.
    fn boundary_point(&self, frac: f64) -> ([f64; 2], [f64; 2]) {
        let s = frac.rem_euclid(1.0) * self.perimeter;
        let i = (self.cum.partition_point(|c| *c <= s).saturating_sub(1)).min(self.a.len() - 1);
        let t = (s - self.cum[i]) / self.len[i];
        let (p, q) = (self.a[i], self.b[i]);
        let pt = [p[0] + t * (q[0] - p[0]), p[1] + t * (q[1] - p[1])];
        let (dx, dz) = ((q[0] - p[0]) / self.len[i], (q[1] - p[1]) / self.len[i]);
        let mut n = [-dz, dx];
        if self.sdf(pt[0] + 0.01 * n[0], pt[1] + 0.01 * n[1]) < 0.0 {
            n = [-n[0], -n[1]];
        }
        (pt, n)
    }

    /// The unit inward direction (gradient of the signed distance) at a point.
    fn gradient(&self, x: f64, z: f64) -> [f64; 2] {
        let eps = 0.25;
        let gx = self.sdf(x + eps, z) - self.sdf(x - eps, z);
        let gz = self.sdf(x, z + eps) - self.sdf(x, z - eps);
        let n = (gx * gx + gz * gz).sqrt();
        if n > 1e-12 { [gx / n, gz / n] } else { [0.0, 0.0] }
    }
}

/// Terrace depth below the rim at inset `d` (0 for `d <= 0`).
fn terrace_depth(d: f64, run: f64, width: f64, height: f64, n: u32) -> f64 {
    if d <= 0.0 {
        return 0.0;
    }
    let pitch = run + width;
    let k = (d / pitch).floor().clamp(0.0, f64::from(n - 1));
    let r = d - k * pitch;
    k * height + r.min(run) * (height / run)
}

/// The signed distance on the grid and its gradient, sampled bilinearly (edge clamped).
struct SdfField<'a> {
    grid: &'a OpGrid,
    sdf: Vec<f64>,
    gx: Vec<f64>,
    gz: Vec<f64>,
}

impl SdfField<'_> {
    fn at(&self, f: &[f64], x: f64, z: f64) -> f64 {
        self.grid.bilinear(f, x, z)
    }
}

/// One ramp trace: start point, insets, lengths, winding and step.
struct Trace {
    start: [f64; 2],
    inset_start: f64,
    inset_end: f64,
    descent_len: f64,
    tail_len: f64,
    hand: f64,
    step: f64,
}

/// A streamline that circles the pit while drifting from `inset_start` to `inset_end`.
fn trace_ramp(fld: &SdfField<'_>, t: &Trace) -> Vec<[f64; 2]> {
    let Trace {
        start,
        inset_start,
        inset_end,
        descent_len,
        tail_len,
        hand,
        step,
    } = *t;
    let mut pts = vec![start];
    let [mut x, mut z] = start;
    let mut s = 0.0;
    let total = descent_len * 1.04 + tail_len;
    for _ in 0..200_000 {
        if s >= total {
            break;
        }
        let (gx, gz) = (fld.at(&fld.gx, x, z), fld.at(&fld.gz, x, z));
        let norm = (gx * gx + gz * gz).sqrt();
        if norm < 1e-9 {
            break;
        }
        let (nx, nz) = (gx / norm, gz / norm);
        let d = fld.at(&fld.sdf, x, z);
        let target = inset_start + (inset_end - inset_start) * (s / descent_len).min(1.0);
        let corr = (target - d).clamp(-0.6 * step, 0.6 * step);
        let along = (step * step - corr * corr).sqrt();
        x += hand * (-nz) * along + nx * corr;
        z += hand * nx * along + nz * corr;
        s += step;
        pts.push([x, z]);
    }
    pts
}

/// What every ramp of a pit shares.
struct RampCtx<'a> {
    outline: &'a Outline,
    fld: &'a SdfField<'a>,
    p: &'a PitParams,
    hand: f64,
    inset_end: f64,
    rim: f64,
    cell: f64,
}

/// The centreline `(x, z, elevation)` of one ramp starting at rim fraction `frac`: an entry stub
/// outside the rim, the descent at the grade limit, then a flat tail on the floor.
fn build_ramp(ctx: &RampCtx<'_>, frac: f64) -> Vec<[f64; 3]> {
    let RampCtx {
        outline,
        fld,
        p,
        hand,
        inset_end,
        rim,
        cell,
    } = *ctx;
    let width = p.ramp_width_m;
    let grade = p.ramp_grade_pct / 100.0;
    let total_depth = p.total_depth_m();
    let inset0 = width / 2.0 + cell;
    let (b, n) = outline.boundary_point(frac);
    let start = [b[0] + n[0] * inset0, b[1] + n[1] * inset0];
    let step = cell * 0.5;
    let main = trace_ramp(
        fld,
        &Trace {
            start,
            inset_start: inset0,
            inset_end,
            descent_len: total_depth / grade,
            tail_len: 2.0 * width,
            hand,
            step,
        },
    );
    let n_entry = (((inset0 + 2.0 * width) / step).ceil() as usize).max(2);
    let e0 = [b[0] - n[0] * 2.0 * width, b[1] - n[1] * 2.0 * width];
    let mut xy: Vec<[f64; 2]> = (0..n_entry)
        .map(|i| {
            let t = i as f64 / n_entry as f64;
            [e0[0] + (start[0] - e0[0]) * t, e0[1] + (start[1] - e0[1]) * t]
        })
        .collect();
    xy.extend(main);
    let sigma = 2.0f64.max(width / (2.0 * step));
    let mut xs = gaussian_1d(&xy.iter().map(|q| q[0]).collect::<Vec<_>>(), sigma);
    let mut zs = gaussian_1d(&xy.iter().map(|q| q[1]).collect::<Vec<_>>(), sigma);
    xs[0] = xy[0][0];
    zs[0] = xy[0][1];
    let mut arc = vec![0.0];
    for i in 1..xs.len() {
        let last = arc[arc.len() - 1];
        arc.push(last + dist([xs[i], zs[i]], [xs[i - 1], zs[i - 1]]));
    }
    let s_start = arc[n_entry.min(arc.len() - 1)];
    (0..xs.len())
        .map(|i| {
            let depth = (grade * (arc[i] - s_start)).clamp(0.0, total_depth);
            [xs[i], zs[i], rim - depth]
        })
        .collect()
}

/// Resamples a centreline uniformly at about `spacing` metres (`numpy.linspace` over its arc).
fn densify3(c: &[[f64; 3]], spacing: f64) -> Vec<[f64; 3]> {
    let mut arc = vec![0.0];
    for w in c.windows(2) {
        let last = arc[arc.len() - 1];
        arc.push(last + dist([w[0][0], w[0][1]], [w[1][0], w[1][1]]));
    }
    let total = arc[arc.len() - 1];
    let n = ((total / spacing).ceil() as usize + 1).max(2);
    (0..n)
        .map(|i| {
            let u = total * i as f64 / (n - 1) as f64;
            [0, 1, 2].map(|k| super::interp(u, &arc, |j| c[j][k]))
        })
        .collect()
}

/// Carves a ramp corridor with cut and fill batters into `hf`.
fn apply_ramp(grid: &OpGrid, hf: &mut [f64], center: &[[f64; 3]], width: f64, cut_slope: f64, reach: f64) {
    let c = densify3(center, grid.min_cell() * 0.25);
    let xs: Vec<f64> = c.iter().map(|p| p[0]).collect();
    let zs: Vec<f64> = c.iter().map(|p| p[1]).collect();
    let (tx, tz) = (gradient_1d(&xs), gradient_1d(&zs));
    let tangent: Vec<[f64; 2]> = tx
        .iter()
        .zip(&tz)
        .map(|(x, z)| {
            let n = (x * x + z * z).sqrt().max(1e-12);
            [x / n, z / n]
        })
        .collect();
    let spacing = dist([xs[0], zs[0]], [xs[1], zs[1]]);
    let mut arc = vec![0.0];
    for i in 1..c.len() {
        let last = arc[arc.len() - 1];
        arc.push(last + dist([xs[i], zs[i]], [xs[i - 1], zs[i - 1]]));
    }
    let de = gradient_1d(&c.iter().map(|p| p[2]).collect::<Vec<_>>());
    let ds = gradient_1d(&arc);
    let dz: Vec<f64> = de.iter().zip(&ds).map(|(e, s)| e / s.max(1e-12)).collect();
    let dmax = width / 2.0 + reach;
    let lo = [
        xs.iter().copied().fold(f64::INFINITY, f64::min) - dmax,
        zs.iter().copied().fold(f64::INFINITY, f64::min) - dmax,
    ];
    let hi = [
        xs.iter().copied().fold(f64::NEG_INFINITY, f64::max) + dmax,
        zs.iter().copied().fold(f64::NEG_INFINITY, f64::max) + dmax,
    ];
    let Some([c0, r0, c1, r1]) = grid.window_box(lo[0], lo[1], hi[0], hi[1]) else {
        return;
    };
    let index = PointIndex::new(xs.iter().zip(&zs).map(|(x, z)| [*x, *z]).collect(), dmax.max(1.0));
    let cols = grid.cols as usize;
    for r in r0..=r1 {
        for col in c0..=c1 {
            let q = grid.position(col, r);
            let Some((d, i)) = index.nearest_within(q, dmax) else {
                continue;
            };
            let proj =
                ((q[0] - xs[i]) * tangent[i][0] + (q[1] - zs[i]) * tangent[i][1]).clamp(-spacing, spacing);
            let zr = c[i][2] + dz[i] * proj;
            let e = (d - width / 2.0).max(0.0);
            let k = r as usize * cols + col as usize;
            hf[k] = hf[k].min(zr + e * cut_slope).max(zr - e * FILL_SLOPE);
        }
    }
}

/// The signed-distance contour at `inset`, sampled on 96 rays from `centre`.
fn inset_polygon(outline: &Outline, centre: [f64; 2], inset: f64, cell: f64) -> Vec<[f64; 2]> {
    let n_rays = 96;
    let dr = cell * 0.25;
    let max_r = outline.perimeter / 2.0;
    let mut out = Vec::new();
    for a in 0..n_rays {
        let (s, c) = sin_cos_deg(360.0 * f64::from(a) / f64::from(n_rays));
        let mut prev: Option<(f64, f64)> = None;
        let mut j = 0u32;
        loop {
            let r = f64::from(j) * dr;
            if r >= max_r {
                break;
            }
            let v = outline.sdf(centre[0] + c * r, centre[1] + s * r);
            if v < inset {
                if let Some((pr, pv)) = prev {
                    let t = (pv - inset) / (pv - v);
                    let rr = pr + t * (r - pr);
                    out.push([centre[0] + c * rr, centre[1] + s * rr]);
                }
                break;
            }
            prev = Some((r, v));
            j += 1;
        }
    }
    out
}

fn ramp_warnings(index: usize, c: &[[f64; 3]], width: f64) -> Option<String> {
    let xs: Vec<f64> = c.iter().map(|p| p[0]).collect();
    let zs: Vec<f64> = c.iter().map(|p| p[1]).collect();
    let (hx, hz) = (gradient_1d(&xs), gradient_1d(&zs));
    let (h2x, h2z) = (gradient_1d(&hx), gradient_1d(&hz));
    let mut curv = 0.0f64;
    for (((x1, z1), x2), z2) in hx.iter().zip(&hz).zip(&h2x).zip(&h2z) {
        let speed = (x1 * x1 + z1 * z1).sqrt();
        let k = (x1 * z2 - z1 * x2).abs() / (speed * speed * speed).max(1e-12);
        curv = curv.max(k);
    }
    (curv > 1.0 / width.max(1e-9)).then(|| {
        format!(
            "ramp {index}: turning radius {:.1} m is below its width",
            1.0 / curv
        )
    })
}

/// Carves an open-pit mine into a copy of `heights` (see the module docs for the profile).
///
/// Haul ramps are traced along the signed distance of the outline, smoothed, given elevations
/// that fall at exactly the grade limit along the centreline (then flat on the floor), and carved
/// last with cut batters at the face angle and fill batters at [`FILL_SLOPE`], so they stay
/// passable through slumps. The seed draws, in order: the winding (when not given), the ramp phase,
/// the slumps, then the portals.
///
/// # Errors
///
/// A grid or height error, [`TerrainOpError::BadParam`],
/// [`TerrainOpError::OutlineLeavesGrid`], [`TerrainOpError::PitTooSmall`], or
/// [`TerrainOpError::BadGrid`] for a grid smaller than 4 × 4.
pub fn carve_open_pit(grid: &OpGrid, heights: &[f32], p: &PitParams) -> Result<PitResult, TerrainOpError> {
    grid.check_heights(heights)?;
    p.validate()?;
    if grid.cols < 4 || grid.rows < 4 {
        return Err(TerrainOpError::BadGrid(
            "an open pit needs at least 4 x 4 samples".into(),
        ));
    }
    let _span = tracing::info_span!(target: "regia_gen", "terrain_op.carve_open_pit").entered();
    let base = widen(heights);
    let cell = grid.min_cell();
    let (cols, rows) = (grid.cols as usize, grid.rows as usize);
    let p0 = grid.position(0, 0);
    let p1 = grid.position(grid.cols - 1, grid.rows - 1);
    let leaves = p
        .outline
        .iter()
        .any(|q| q[0] < p0[0] || q[1] < p0[1] || q[0] > p1[0] || q[1] > p1[1]);
    if leaves {
        return Err(TerrainOpError::OutlineLeavesGrid);
    }
    let outline = Outline::new(&p.outline)?;
    let mut rng = SeedStream::new(u64::from(p.seed));
    let run = p.face_run_m();
    let n = p.benches;
    let height = p.bench_height_m;
    let floor_inset = p.floor_inset_m();
    let margin = 3.0 * p.ramp_width_m + 6.0 * cell;

    // Signed distance over the outline's box plus a margin.
    let mut sdf = vec![-margin; base.len()];
    let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
    for q in &p.outline {
        lo = [lo[0].min(q[0]), lo[1].min(q[1])];
        hi = [hi[0].max(q[0]), hi[1].max(q[1])];
    }
    if let Some([c0, r0, c1, r1]) =
        grid.window_box(lo[0] - margin, lo[1] - margin, hi[0] + margin, hi[1] + margin)
    {
        for r in r0..=r1 {
            for c in c0..=c1 {
                let [x, z] = grid.position(c, r);
                sdf[r as usize * cols + c as usize] = outline.sdf(x, z).max(-margin);
            }
        }
    }
    let (mut max_inset, mut pole) = (f64::NEG_INFINITY, 0usize);
    for (i, v) in sdf.iter().enumerate() {
        if *v > max_inset {
            max_inset = *v;
            pole = i;
        }
    }
    if max_inset < floor_inset + 2.0 * cell {
        return Err(TerrainOpError::PitTooSmall {
            deepest_m: max_inset,
            needed_m: floor_inset,
        });
    }

    let rim = match p.rim_level_m {
        Some(r) => r,
        None => {
            let (mut sum, mut cnt) = (0.0, 0u64);
            for (s, b) in sdf.iter().zip(&base) {
                if *s <= 0.0 && *s > -2.0 * cell {
                    sum += b;
                    cnt += 1;
                }
            }
            if cnt > 0 { sum / cnt as f64 } else { base[pole] }
        }
    };
    let floor_level = rim - p.total_depth_m();

    // Terraces.
    let mut hf = base.clone();
    for (i, h) in hf.iter_mut().enumerate() {
        if sdf[i] > 0.0 {
            *h = h.min(rim - terrace_depth(sdf[i], run, p.bench_width_m, height, n));
        }
    }

    // Ramp centrelines (carved after the slumps).
    let clockwise = match p.clockwise {
        Some(c) => c,
        None => rng.range(0, 2) == 1,
    };
    let hand = if clockwise { -1.0 } else { 1.0 };
    let mut centerlines: Vec<Vec<[f64; 3]>> = Vec::new();
    if p.ramps > 0 {
        let (mut gx, mut gz) = (vec![0.0; sdf.len()], vec![0.0; sdf.len()]);
        for r in 0..rows {
            for c in 0..cols {
                let at = |cc: usize, rr: usize| sdf[rr * cols + cc];
                let (c0, c1) = (c.saturating_sub(1), (c + 1).min(cols - 1));
                let (r0, r1) = (r.saturating_sub(1), (r + 1).min(rows - 1));
                gx[r * cols + c] = (at(c1, r) - at(c0, r)) / ((c1 - c0) as f64 * grid.cell_m[0]);
                gz[r * cols + c] = (at(c, r1) - at(c, r0)) / ((r1 - r0) as f64 * grid.cell_m[1]);
            }
        }
        let fld = SdfField {
            grid,
            sdf: sdf.clone(),
            gx,
            gz,
        };
        let inset_end = (floor_inset + cell).max((floor_inset + p.ramp_width_m).min(0.85 * max_inset));
        let phase = rng.unit();
        let ctx = RampCtx {
            outline: &outline,
            fld: &fld,
            p,
            hand,
            inset_end,
            rim,
            cell,
        };
        for k in 0..p.ramps {
            centerlines.push(build_ramp(&ctx, phase + f64::from(k) / f64::from(p.ramps)));
        }
    }
    let ramp_index: Vec<PointIndex> = centerlines
        .iter()
        .map(|c| PointIndex::new(c.iter().map(|q| [q[0], q[1]]).collect(), p.ramp_width_m.max(cell)))
        .collect();
    let ramp_distance = |q: [f64; 2]| {
        ramp_index
            .iter()
            .map(|t| t.nearest_distance(q))
            .fold(f64::INFINITY, f64::min)
    };

    // Slumps.
    let mut warnings = Vec::new();
    let mut slumps: Vec<Slump> = Vec::new();
    let slump_r = p.slump_radius_m.unwrap_or(2.0 * (run + p.bench_width_m));
    let repose = tan_deg(p.slump_repose_deg);
    // The crest retreat is capped so the talus line still passes the old face foot.
    let retreat = 0.0f64.max((0.6 * p.bench_width_m).min(0.5 * (height / repose - run)));
    for _ in 0..p.slumps {
        let face = rng.range(1, n + 1);
        let d_top = f64::from(face - 1) * (run + p.bench_width_m);
        let mut placed = None;
        for _ in 0..30 {
            let (b, nv) = outline.boundary_point(rng.unit());
            let mid = d_top + run / 2.0;
            let cpt = [b[0] + nv[0] * mid, b[1] + nv[1] * mid];
            if ramp_distance(cpt) < slump_r + p.ramp_width_m {
                continue;
            }
            if slumps.iter().any(|s| dist(cpt, s.center) < s.radius_m + slump_r) {
                continue;
            }
            placed = Some(cpt);
            break;
        }
        let Some(cpt) = placed else {
            warnings.push("could not place a slump clear of ramps and other slumps".to_string());
            continue;
        };
        let z_top = rim - f64::from(face - 1) * height;
        let h_low = rim - f64::from(face) * height;
        let (mut removed, mut deposited) = (0.0, 0.0);
        if let Some([c0, r0, c1, r1]) = grid.window_box(
            cpt[0] - slump_r,
            cpt[1] - slump_r,
            cpt[0] + slump_r,
            cpt[1] + slump_r,
        ) {
            for r in r0..=r1 {
                for c in c0..=c1 {
                    let q = grid.position(c, r);
                    let weight = smoothstep(1.0 - dist(q, cpt) / slump_r);
                    let i = r as usize * cols + c as usize;
                    if weight == 0.0 || sdf[i] <= 0.0 {
                        continue;
                    }
                    let line = z_top - repose * (sdf[i] - (d_top - retreat));
                    if sdf[i] <= d_top - retreat || line <= h_low {
                        continue;
                    }
                    let delta = weight * (line - hf[i]);
                    hf[i] += delta;
                    if delta < 0.0 {
                        removed -= delta;
                    } else {
                        deposited += delta;
                    }
                }
            }
        }
        let area = grid.cell_m[0] * grid.cell_m[1];
        slumps.push(Slump {
            center: cpt,
            radius_m: slump_r,
            face_index: face,
            removed_m3: removed * area,
            deposited_m3: deposited * area,
        });
    }

    // Ramps carved last so they stay passable.
    let cut_slope = tan_deg(p.face_angle_deg);
    let reach = (p.total_depth_m() + height) / FILL_SLOPE;
    let mut ramps = Vec::new();
    for (i, c) in centerlines.iter().enumerate() {
        apply_ramp(grid, &mut hf, c, p.ramp_width_m, cut_slope, reach);
        let (mut length, mut max_grade) = (0.0, 0.0f64);
        for w in c.windows(2) {
            let seg = dist([w[0][0], w[0][1]], [w[1][0], w[1][1]]);
            length += seg;
            if seg > 0.0 {
                max_grade = max_grade.max((w[1][2] - w[0][2]).abs() / seg);
            }
        }
        ramps.push(Ramp {
            index: i as u32,
            width_m: p.ramp_width_m,
            grade_limit: p.ramp_grade_pct / 100.0,
            centerline: c.clone(),
            length_m: length,
            max_grade,
            clockwise,
        });
        warnings.extend(ramp_warnings(i, c, p.ramp_width_m));
    }
    for (i, line) in centerlines.iter().enumerate() {
        for (j, other) in ramp_index.iter().enumerate().skip(i + 1) {
            let closest = line
                .iter()
                .map(|q| other.nearest_distance([q[0], q[1]]))
                .fold(f64::INFINITY, f64::min);
            if closest < p.ramp_width_m {
                warnings.push(format!("ramps {i} and {j} run closer than one ramp width"));
            }
        }
    }

    // Bench polygons.
    let centre = grid.position((pole % cols) as u32, (pole / cols) as u32);
    let benches = (1..=n)
        .map(|k| {
            let is_floor = k == n;
            let outer_d = f64::from(k - 1) * (run + p.bench_width_m) + run;
            let inner_d = (!is_floor).then(|| f64::from(k) * (run + p.bench_width_m));
            Bench {
                index: k,
                elevation_m: rim - f64::from(k) * height,
                is_floor,
                inset_outer_m: outer_d,
                inset_inner_m: inner_d,
                outer: inset_polygon(&outline, centre, outer_d, cell),
                inner: inner_d.map(|d| inset_polygon(&outline, centre, d, cell)),
                width_m: (!is_floor).then_some(p.bench_width_m),
            }
        })
        .collect();

    // Gallery portals at the foot of every face.
    let mut portals = Vec::new();
    if p.portals_per_bench > 0 {
        for k in 1..=n {
            let foot = f64::from(k - 1) * (run + p.bench_width_m) + run;
            let offset = rng.unit();
            for j in 0..p.portals_per_bench {
                let frac = offset + (f64::from(j) + 0.5 * rng.unit()) / f64::from(p.portals_per_bench);
                let (b, nv) = outline.boundary_point(frac);
                let (mut x, mut z) = (b[0] + nv[0] * foot, b[1] + nv[1] * foot);
                for _ in 0..4 {
                    let g = outline.gradient(x, z);
                    let err = foot - outline.sdf(x, z);
                    x += g[0] * err;
                    z += g[1] * err;
                }
                let f = outline.gradient(x, z);
                if (outline.sdf(x, z) - foot).abs() > 0.5 {
                    continue;
                }
                if ramp_distance([x, z]) < p.ramp_width_m {
                    continue;
                }
                if slumps.iter().any(|s| dist([x, z], s.center) < s.radius_m) {
                    continue;
                }
                portals.push(Portal {
                    bench_index: k,
                    position: [x, z],
                    elevation_m: rim - f64::from(k) * height,
                    facing: f,
                    tunnel_direction: [-f[0], -f[1]],
                });
            }
        }
    }

    Ok(PitResult {
        heights: hf.into_iter().map(|v| v as f32).collect(),
        rim_level_m: rim,
        floor_level_m: floor_level,
        benches,
        ramps,
        portals,
        slumps,
        warnings,
    })
}

/// A polygon of `points` vertices approximating an ellipse centred at `(cx, cz)` with radii
/// `rx`, `rz`, turned `rotation_deg` from +X toward +Z.
///
/// # Errors
///
/// [`TerrainOpError::BadParam`] for non-positive radii or fewer than 8 points.
pub fn ellipse_outline(
    cx: f64,
    cz: f64,
    rx: f64,
    rz: f64,
    rotation_deg: f64,
    points: u32,
) -> Result<Vec<[f64; 2]>, TerrainOpError> {
    require(
        rx.is_finite() && rz.is_finite() && rx > 0.0 && rz > 0.0 && points >= 8,
        "ellipse",
        "needs positive radii and at least 8 points",
    )?;
    let (sr, cr) = sin_cos_deg(rotation_deg);
    Ok((0..points)
        .map(|i| {
            let (s, c) = sin_cos_deg(360.0 * f64::from(i) / f64::from(points));
            let (ex, ez) = (rx * c, rz * s);
            [cx + ex * cr - ez * sr, cz + ex * sr + ez * cr]
        })
        .collect())
}
