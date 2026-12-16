// SPDX-License-Identifier: MPL-2.0
//! The visual-versus-simulation clamp: keeps a fine visual heightfield (what the renderer draws)
//! within a limit of a coarser simulation heightfield (what gameplay walks and drives on), so a
//! unit never floats above or sinks into the ground it is drawn on.
//!
//! 1. The simulation surface is sampled bilinearly (edge clamped) at every visual sample; its rise
//!    over run is the smaller of the lattice gradient and a central difference across one
//!    simulation cell. Samples with rise below `drive_max_rise` are driveable.
//! 2. Optionally the detail (visual minus simulation) is low-passed with a Gaussian of
//!    `sigma_texels` (separable, edge clamped).
//! 3. Every sample's detail is clamped to a cap: `drive_cap_m` on driveable ground, ramping up by
//!    `cap_ramp_m` per texel of Euclidean distance (an exact distance transform, Felzenszwalb and
//!    Huttenlocher, "Distance Transforms of Sampled Functions", Theory of Computing 8, 2012) beyond
//!    `cap_ramp_start_texels` from driveable ground, to at most `cliff_cap_m`.
//! 4. The drawn triangles of every quad that touches driveable ground (both diagonals, four
//!    triangles) are checked at their centroids against the simulation surface there; vertices of
//!    triangles off by more than `limit_m` move against the mean error of their failing triangles
//!    (staying inside their cap), for up to `passes` passes. With `quantum_m` set, heights are
//!    rounded to that step inside the loop, so the stored file is what passes.

use serde::{Deserialize, Serialize};

use super::{OpGrid, TerrainOpError, gaussian_1d, require, widen};

/// Settings of [`clamp_visual_to_sim`]. The defaults are a partner game's values.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct VisualClampParams {
    /// Largest centroid error of a driveable drawn triangle, metres.
    pub limit_m: f64,
    /// Detail cap on driveable ground, metres.
    pub drive_cap_m: f64,
    /// Detail cap far from driveable ground, metres.
    pub cliff_cap_m: f64,
    /// Cap growth per texel of distance from driveable ground, metres.
    pub cap_ramp_m: f64,
    /// Texels from driveable ground before the cap starts to grow.
    pub cap_ramp_start_texels: f64,
    /// Simulation rise over run below which ground is driveable.
    pub drive_max_rise: f64,
    /// Most centroid passes, 0 to 1000.
    pub passes: u32,
    /// Gaussian sigma of the detail low-pass, texels (0 = off).
    pub sigma_texels: f64,
    /// Height step of the stored heights, metres (for example 1/32); `None` stores floats.
    pub quantum_m: Option<f64>,
    /// Heights are quantized as `round((h + quantum_offset_m) / quantum_m)`.
    pub quantum_offset_m: f64,
}

impl Default for VisualClampParams {
    fn default() -> Self {
        Self {
            limit_m: 0.235,
            drive_cap_m: 0.18,
            cliff_cap_m: 1.95,
            cap_ramp_m: 0.10,
            cap_ramp_start_texels: 3.0,
            drive_max_rise: 4.0,
            passes: 80,
            sigma_texels: 0.0,
            quantum_m: None,
            quantum_offset_m: 0.0,
        }
    }
}

impl VisualClampParams {
    /// Checks the ranges.
    ///
    /// # Errors
    ///
    /// [`TerrainOpError::BadParam`] naming the first bad setting.
    pub fn validate(&self) -> Result<(), TerrainOpError> {
        let nonneg = |v: f64| v.is_finite() && v >= 0.0;
        require(
            self.limit_m.is_finite() && self.limit_m > 0.0,
            "limit_m",
            "must be finite and positive",
        )?;
        require(
            nonneg(self.drive_cap_m),
            "drive_cap_m",
            "must be finite and at least 0",
        )?;
        require(
            nonneg(self.cliff_cap_m) && self.cliff_cap_m >= self.drive_cap_m,
            "cliff_cap_m",
            "must be finite and at least drive_cap_m",
        )?;
        require(
            nonneg(self.cap_ramp_m),
            "cap_ramp_m",
            "must be finite and at least 0",
        )?;
        require(
            nonneg(self.cap_ramp_start_texels),
            "cap_ramp_start_texels",
            "must be finite and at least 0",
        )?;
        require(
            nonneg(self.drive_max_rise),
            "drive_max_rise",
            "must be finite and at least 0",
        )?;
        require(self.passes <= 1000, "passes", "must be at most 1000")?;
        require(
            nonneg(self.sigma_texels) && self.sigma_texels <= 64.0,
            "sigma_texels",
            "must be 0 to 64",
        )?;
        require(
            self.quantum_m.is_none_or(|q| q.is_finite() && q > 0.0),
            "quantum_m",
            "must be finite and positive",
        )?;
        require(
            self.quantum_offset_m.is_finite(),
            "quantum_offset_m",
            "must be finite",
        )
    }
}

/// What [`clamp_visual_to_sim`] did.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClampReport {
    /// Driveable visual samples.
    pub driveable_samples: u64,
    /// Largest `|visual − sim|` on driveable samples before, metres.
    pub drive_max_before_m: f64,
    /// Largest `|visual − sim|` on driveable samples after, metres.
    pub drive_max_after_m: f64,
    /// Largest `|visual − sim|` anywhere after, metres.
    pub max_after_m: f64,
    /// Largest centroid error of a driveable drawn triangle after, metres.
    pub worst_centroid_m: f64,
    /// Driveable triangles still over `limit_m` after.
    pub triangles_over: u64,
    /// Centroid passes run.
    pub passes_run: u32,
}

/// Squared Euclidean distance transform of one line (`f` = 0 at features, a large value
/// elsewhere): the lower envelope of parabolas (Felzenszwalb and Huttenlocher 2012).
fn edt_1d(f: &[f64]) -> Vec<f64> {
    let n = f.len();
    let mut out = vec![0.0; n];
    let mut v = vec![0usize; n];
    let mut z = vec![0.0f64; n + 1];
    let mut k = 0usize;
    z[0] = f64::NEG_INFINITY;
    z[1] = f64::INFINITY;
    let parabola = |q: usize, v: usize| {
        let (qf, vf) = (q as f64, v as f64);
        ((f[q] + qf * qf) - (f[v] + vf * vf)) / (2.0 * qf - 2.0 * vf)
    };
    for q in 1..n {
        let mut s = parabola(q, v[k]);
        // z[0] is -inf, so this stops at k = 0.
        while s <= z[k] {
            k -= 1;
            s = parabola(q, v[k]);
        }
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = f64::INFINITY;
    }
    k = 0;
    for (q, o) in out.iter_mut().enumerate() {
        let qf = q as f64;
        while z[k + 1] < qf {
            k += 1;
        }
        let d = qf - v[k] as f64;
        *o = d * d + f[v[k]];
    }
    out
}

/// Euclidean distance in texels from every sample to the nearest `feature` sample (infinite when
/// there is none).
fn distance_to(features: &[bool], cols: usize, rows: usize) -> Vec<f64> {
    const FAR: f64 = 1.0e20;
    if !features.iter().any(|f| *f) {
        return vec![f64::INFINITY; features.len()];
    }
    let mut g: Vec<f64> = features.iter().map(|f| if *f { 0.0 } else { FAR }).collect();
    for c in 0..cols {
        let col: Vec<f64> = (0..rows).map(|r| g[r * cols + c]).collect();
        for (r, v) in edt_1d(&col).into_iter().enumerate() {
            g[r * cols + c] = v;
        }
    }
    for r in 0..rows {
        let row = edt_1d(&g[r * cols..(r + 1) * cols]);
        g[r * cols..(r + 1) * cols].copy_from_slice(&row);
    }
    g.into_iter().map(f64::sqrt).collect()
}

/// A drawn triangle of a quad: its three vertex offsets `(dc, dr)` and its centroid offset in cells.
type Triangle = ([(usize, usize); 3], [f64; 2]);

/// The four drawn triangles of a quad (both diagonals).
const TRIANGLES: [Triangle; 4] = [
    ([(0, 0), (1, 1), (0, 1)], [1.0 / 3.0, 2.0 / 3.0]),
    ([(0, 0), (1, 1), (1, 0)], [2.0 / 3.0, 1.0 / 3.0]),
    ([(1, 0), (0, 1), (0, 0)], [1.0 / 3.0, 1.0 / 3.0]),
    ([(1, 0), (0, 1), (1, 1)], [2.0 / 3.0, 2.0 / 3.0]),
];

/// Clamps a visual heightfield to a simulation heightfield (see the module docs). Returns the new
/// visual heights and a report; the simulation grid is only read.
///
/// # Errors
///
/// A grid or height error for either grid, or [`TerrainOpError::BadParam`].
pub fn clamp_visual_to_sim(
    visual_grid: &OpGrid,
    visual: &[f32],
    sim_grid: &OpGrid,
    sim: &[f32],
    p: &VisualClampParams,
) -> Result<(Vec<f32>, ClampReport), TerrainOpError> {
    visual_grid.check_heights(visual)?;
    sim_grid.check_heights(sim)?;
    p.validate()?;
    let _span = tracing::info_span!(target: "regia_gen", "terrain_op.clamp_visual_to_sim").entered();
    let (cols, rows) = (visual_grid.cols as usize, visual_grid.rows as usize);
    let simh = widen(sim);
    let sim_at = |x: f64, z: f64| sim_grid.bilinear(&simh, x, z);
    let mut base = Vec::with_capacity(cols * rows);
    for r in 0..visual_grid.rows {
        for c in 0..visual_grid.cols {
            let [x, z] = visual_grid.position(c, r);
            base.push(sim_at(x, z));
        }
    }
    // Rise: the smaller of the lattice gradient and a difference across one simulation cell.
    let (hx, hz) = (sim_grid.cell_m[0] * 0.5, sim_grid.cell_m[1] * 0.5);
    let at = |c: usize, r: usize| base[r * cols + c];
    let mut rise = Vec::with_capacity(base.len());
    for r in 0..rows {
        for c in 0..cols {
            let (c0, c1) = (c.saturating_sub(1), (c + 1).min(cols - 1));
            let (r0, r1) = (r.saturating_sub(1), (r + 1).min(rows - 1));
            let gx = (at(c1, r) - at(c0, r)) / ((c1 - c0) as f64 * visual_grid.cell_m[0]);
            let gz = (at(c, r1) - at(c, r0)) / ((r1 - r0) as f64 * visual_grid.cell_m[1]);
            let [x, z] = visual_grid.position(c as u32, r as u32);
            let cx = (sim_at(x + hx, z) - sim_at(x - hx, z)) / sim_grid.cell_m[0];
            let cz = (sim_at(x, z + hz) - sim_at(x, z - hz)) / sim_grid.cell_m[1];
            rise.push((gx * gx + gz * gz).sqrt().min((cx * cx + cz * cz).sqrt()));
        }
    }
    let drive: Vec<bool> = rise.iter().map(|r| *r < p.drive_max_rise).collect();
    let vis = widen(visual);
    let drive_max_before_m = vis
        .iter()
        .zip(&base)
        .zip(&drive)
        .filter(|(_, d)| **d)
        .map(|((v, s), _)| (v - s).abs())
        .fold(0.0, f64::max);

    // Detail low-pass, then the distance-ramped cap.
    let mut detail: Vec<f64> = vis.iter().zip(&base).map(|(v, s)| v - s).collect();
    if p.sigma_texels > 0.0 {
        for r in 0..rows {
            let row = gaussian_1d(&detail[r * cols..(r + 1) * cols], p.sigma_texels);
            detail[r * cols..(r + 1) * cols].copy_from_slice(&row);
        }
        for c in 0..cols {
            let col: Vec<f64> = (0..rows).map(|r| detail[r * cols + c]).collect();
            for (r, v) in gaussian_1d(&col, p.sigma_texels).into_iter().enumerate() {
                detail[r * cols + c] = v;
            }
        }
    }
    let to_drive = distance_to(&drive, cols, rows);
    for (i, d) in detail.iter_mut().enumerate() {
        let cap = p
            .cliff_cap_m
            .min(p.drive_cap_m + p.cap_ramp_m * (to_drive[i] - p.cap_ramp_start_texels).max(0.0));
        *d = d.clamp(-cap, cap);
    }

    // Centroid passes.
    let qcols = cols - 1;
    let quads = qcols * (rows - 1);
    let mut sim_c = vec![[0.0f64; 4]; quads];
    let mut drive_q = vec![false; quads];
    for r in 0..rows - 1 {
        for c in 0..qcols {
            let [x, z] = visual_grid.position(c as u32, r as u32);
            for (t, (_, off)) in TRIANGLES.iter().enumerate() {
                sim_c[r * qcols + c][t] = sim_at(
                    x + off[0] * visual_grid.cell_m[0],
                    z + off[1] * visual_grid.cell_m[1],
                );
            }
            drive_q[r * qcols + c] = drive[r * cols + c]
                || drive[r * cols + c + 1]
                || drive[(r + 1) * cols + c]
                || drive[(r + 1) * cols + c + 1];
        }
    }
    let vcap: Vec<f64> = drive
        .iter()
        .map(|d| if *d { p.drive_cap_m } else { p.drive_cap_m + 0.05 })
        .collect();
    let quantize = |s: f64, d: f64| match p.quantum_m {
        Some(q) => ((s + d + p.quantum_offset_m) / q).round_ties_even() * q - p.quantum_offset_m,
        None => s + d,
    };
    let errors = |q: &[f64], f: &mut dyn FnMut(usize, usize, usize, f64)| {
        for r in 0..rows - 1 {
            for c in 0..qcols {
                let qi = r * qcols + c;
                if !drive_q[qi] {
                    continue;
                }
                for (t, (verts, _)) in TRIANGLES.iter().enumerate() {
                    let mean = verts
                        .iter()
                        .map(|(dc, dr)| q[(r + dr) * cols + c + dc])
                        .sum::<f64>()
                        / 3.0;
                    f(r, c, t, mean - sim_c[qi][t]);
                }
            }
        }
    };
    let mut passes_run = 0;
    let mut corr = vec![0.0f64; detail.len()];
    let mut cnt = vec![0u32; detail.len()];
    for _ in 0..p.passes {
        let q: Vec<f64> = base.iter().zip(&detail).map(|(s, d)| quantize(*s, *d)).collect();
        corr.iter_mut().for_each(|v| *v = 0.0);
        cnt.iter_mut().for_each(|v| *v = 0);
        let mut any = false;
        errors(&q, &mut |r, c, t, err| {
            if err.abs() > p.limit_m {
                any = true;
                for (dc, dr) in TRIANGLES[t].0 {
                    let i = (r + dr) * cols + c + dc;
                    corr[i] += err;
                    cnt[i] += 1;
                }
            }
        });
        if !any {
            break;
        }
        passes_run += 1;
        for (((d, c), n), cap) in detail.iter_mut().zip(&corr).zip(&cnt).zip(&vcap) {
            if *n > 0 {
                *d = (*d - 0.8 * c / f64::from(*n)).clamp(-cap, *cap);
            }
        }
    }
    let out: Vec<f64> = base.iter().zip(&detail).map(|(s, d)| quantize(*s, *d)).collect();
    let (mut worst, mut over) = (0.0f64, 0u64);
    errors(&out, &mut |_, _, _, err| {
        worst = worst.max(err.abs());
        if err.abs() > p.limit_m {
            over += 1;
        }
    });
    let mut drive_max_after_m = 0.0f64;
    let mut max_after_m = 0.0f64;
    for ((o, s), dr) in out.iter().zip(&base).zip(&drive) {
        let d = (o - s).abs();
        max_after_m = max_after_m.max(d);
        if *dr {
            drive_max_after_m = drive_max_after_m.max(d);
        }
    }
    let report = ClampReport {
        driveable_samples: drive.iter().filter(|d| **d).count() as u64,
        drive_max_before_m,
        drive_max_after_m,
        max_after_m,
        worst_centroid_m: worst,
        triangles_over: over,
        passes_run,
    };
    Ok((out.into_iter().map(|v| v as f32).collect(), report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_transform_is_exact_on_a_small_grid() {
        let (cols, rows) = (7, 5);
        let mut f = vec![false; cols * rows];
        f[2 * cols + 1] = true;
        f[4 * cols + 6] = true;
        let d = distance_to(&f, cols, rows);
        for r in 0..rows {
            for c in 0..cols {
                let (ax, az) = (c as f64 - 1.0, r as f64 - 2.0);
                let a = (ax * ax + az * az).sqrt();
                let (bx, bz) = (c as f64 - 6.0, r as f64 - 4.0);
                let b = (bx * bx + bz * bz).sqrt();
                assert!((d[r * cols + c] - a.min(b)).abs() < 1e-12, "({c}, {r})");
            }
        }
        assert!(distance_to(&[false; 4], 2, 2).iter().all(|v| v.is_infinite()));
    }
}
