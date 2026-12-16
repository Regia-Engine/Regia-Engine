// SPDX-License-Identifier: MPL-2.0
//! Localized thermal (slope talus) and hydraulic (rain/sediment droplet) erosion brush solvers.
//!
//! Both solvers operate in `f64` over the padded bounding box of the stroke's touched samples,
//! reading pre-stroke heights and modulating every height transfer by the per-sample brush
//! weight (`falloff × mask × strength`). Samples with weight `0` (outside the brush or outside
//! an active [`super::mask::RegionMask`]) are never modified.
//!
//! Algorithms follow Musgrave, Kolb & Mace, "The Synthesis and Rendering of Eroded Fractal
//! Terrains" (SIGGRAPH 1989) for thermal talus creep and droplet-based hydraulic transport,
//! using [`regia_core::math::Rng`] and a fixed 16-direction decimal exit table for cross-platform
//! determinism.

use glam::{IVec2, UVec2};
use regia_core::math::Rng;

use crate::brush::IRect;

/// Maximum erosion iterations accepted per brush stroke.
pub const MAX_EROSION_ITERATIONS: u32 = 64;
/// Default thermal erosion talus threshold (metres of height difference per cell).
pub const DEFAULT_THERMAL_TALUS: f32 = 0.25;
/// Default iteration count for thermal and hydraulic erosion brushes.
pub const DEFAULT_EROSION_ITERATIONS: u32 = 8;
/// Default rain intensity multiplier for hydraulic erosion.
pub const DEFAULT_HYDRAULIC_RAIN: f32 = 1.0;
/// Default sediment capacity multiplier for hydraulic erosion.
pub const DEFAULT_HYDRAULIC_SEDIMENT: f32 = 1.0;
/// Maximum thermal talus threshold accepted by validation and UI.
pub const MAX_THERMAL_TALUS: f32 = 100.0;
/// Minimum hydraulic rain/sediment factor.
pub const MIN_HYDRAULIC_FACTOR: f32 = 0.01;
/// Maximum hydraulic rain/sediment factor.
pub const MAX_HYDRAULIC_FACTOR: f32 = 10.0;
/// Largest stroke bounding box, in samples, an erosion brush solves (512 × 512). The solvers
/// hold dense `f64` buffers over the box and re-run on every worker batch, so brush coverage that
/// would grow the box past this is ignored: memory and solve time stay bounded for any brush size
/// or drag length.
pub const MAX_EROSION_SOLVE_SAMPLES: u64 = 512 * 512;

/// Upper cap on droplets simulated in a single hydraulic brush solve so large brushes remain
/// responsive on the brush worker thread.
const MAX_BRUSH_DROPLETS: usize = 16_384;
/// Maximum steps a single brush droplet takes before depositing its carried sediment.
const MAX_DROPLET_STEPS: u32 = 32;

/// 16 fixed unit directions `(cos θ, sin θ)` for flat-cell droplet exits (exact decimal literals
/// avoid host libm `sin`/`cos` drift).
const EXIT_DIRS: [(f64, f64); 16] = [
    (1.0, 0.0),
    (0.923_879_532_511_286_7, 0.382_683_432_365_089_8),
    (std::f64::consts::FRAC_1_SQRT_2, std::f64::consts::FRAC_1_SQRT_2),
    (0.382_683_432_365_089_8, 0.923_879_532_511_286_7),
    (0.0, 1.0),
    (-0.382_683_432_365_089_8, 0.923_879_532_511_286_7),
    (-std::f64::consts::FRAC_1_SQRT_2, std::f64::consts::FRAC_1_SQRT_2),
    (-0.923_879_532_511_286_7, 0.382_683_432_365_089_8),
    (-1.0, 0.0),
    (-0.923_879_532_511_286_7, -0.382_683_432_365_089_8),
    (-std::f64::consts::FRAC_1_SQRT_2, -std::f64::consts::FRAC_1_SQRT_2),
    (-0.382_683_432_365_089_8, -0.923_879_532_511_286_7),
    (0.0, -1.0),
    (0.382_683_432_365_089_8, -0.923_879_532_511_286_7),
    (std::f64::consts::FRAC_1_SQRT_2, -std::f64::consts::FRAC_1_SQRT_2),
    (0.923_879_532_511_286_7, -0.382_683_432_365_089_8),
];

/// 8-connected neighbor offsets and their grid distances.
const NEIGHBORS_8: [(i32, i32, f64); 8] = [
    (1, 0, 1.0),
    (-1, 0, 1.0),
    (0, 1, 1.0),
    (0, -1, 1.0),
    (1, 1, std::f64::consts::SQRT_2),
    (-1, 1, std::f64::consts::SQRT_2),
    (1, -1, std::f64::consts::SQRT_2),
    (-1, -1, std::f64::consts::SQRT_2),
];

/// 3×3 erosion kernel weights (center 0.4, cardinal 0.1, corner 0.05; sum 1.0).
const ERODE_KERNEL: [[f64; 3]; 3] = [[0.05, 0.10, 0.05], [0.10, 0.40, 0.10], [0.05, 0.10, 0.05]];

/// Local padded working buffer for a brush erosion solve.
struct LocalPatch {
    origin: IVec2,
    w: usize,
    h: usize,
    heights: Vec<f64>,
    weights: Vec<f64>,
}

impl LocalPatch {
    fn build(
        grid_size: UVec2,
        bounds: IRect,
        mut read_height: impl FnMut(IVec2) -> Option<f64>,
        mut read_weight: impl FnMut(IVec2) -> f64,
    ) -> Option<Self> {
        if grid_size.x == 0 || grid_size.y == 0 || bounds.size.x <= 0 || bounds.size.y <= 0 {
            return None;
        }
        let max_x = grid_size.x as i32 - 1;
        let max_y = grid_size.y as i32 - 1;
        let min_x = (bounds.position.x - 1).clamp(0, max_x);
        let min_y = (bounds.position.y - 1).clamp(0, max_y);
        let end_x = (bounds.position.x + bounds.size.x + 1).clamp(0, grid_size.x as i32);
        let end_y = (bounds.position.y + bounds.size.y + 1).clamp(0, grid_size.y as i32);
        if end_x <= min_x || end_y <= min_y {
            return None;
        }
        let w = (end_x - min_x) as usize;
        let h = (end_y - min_y) as usize;
        let len = w.checked_mul(h)?;
        let mut heights = Vec::with_capacity(len);
        let mut weights = Vec::with_capacity(len);
        for ly in 0..h {
            for lx in 0..w {
                let p = IVec2::new(min_x + lx as i32, min_y + ly as i32);
                heights.push(read_height(p).unwrap_or(0.0));
                let wt = read_weight(p);
                weights.push(if wt.is_finite() { wt.clamp(0.0, 1.0) } else { 0.0 });
            }
        }
        Some(Self {
            origin: IVec2::new(min_x, min_y),
            w,
            h,
            heights,
            weights,
        })
    }

    #[inline]
    fn idx(&self, x: usize, y: usize) -> usize {
        y * self.w + x
    }

    fn collect_weighted(&self) -> Vec<(IVec2, f32)> {
        let mut out = Vec::new();
        for ly in 0..self.h {
            for lx in 0..self.w {
                let i = self.idx(lx, ly);
                if self.weights[i] > 0.0 {
                    out.push((
                        IVec2::new(self.origin.x + lx as i32, self.origin.y + ly as i32),
                        self.heights[i] as f32,
                    ));
                }
            }
        }
        out
    }
}

/// Runs localized thermal (talus) erosion over `bounds` and returns updated `(position, height)`
/// pairs for every weighted sample (`weight > 0`).
pub(crate) fn solve_thermal(
    grid_size: UVec2,
    bounds: IRect,
    talus: f32,
    iterations: u32,
    read_height: impl FnMut(IVec2) -> Option<f64>,
    read_weight: impl FnMut(IVec2) -> f64,
) -> Vec<(IVec2, f32)> {
    let _span = tracing::trace_span!(target: "regia_terrain", "brush.solve_thermal").entered();
    if iterations == 0 || !talus.is_finite() || talus < 0.0 {
        return Vec::new();
    }
    let Some(mut patch) = LocalPatch::build(grid_size, bounds, read_height, read_weight) else {
        return Vec::new();
    };
    if patch.w < 2 || patch.h < 2 {
        return patch.collect_weighted();
    }
    let talus_f64 = f64::from(talus);
    let iters = iterations.min(MAX_EROSION_ITERATIONS);
    let mut deltas = vec![0.0f64; patch.heights.len()];

    for _ in 0..iters {
        deltas.fill(0.0);
        let mut moved_any = false;
        for ly in 0..patch.h {
            for lx in 0..patch.w {
                let i = patch.idx(lx, ly);
                let wi = patch.weights[i];
                if wi <= 0.0 {
                    continue;
                }
                let hi = patch.heights[i];
                let mut max_excess = 0.0f64;
                let mut sum_excess = 0.0f64;
                let mut eligible = [(0usize, 0.0f64, 0.0f64); 8];
                let mut count = 0usize;
                for &(dx, dy, dist) in &NEIGHBORS_8 {
                    let nx = lx as i32 + dx;
                    let ny = ly as i32 + dy;
                    if nx < 0 || ny < 0 || nx >= patch.w as i32 || ny >= patch.h as i32 {
                        continue;
                    }
                    let ni = patch.idx(nx as usize, ny as usize);
                    let wn = patch.weights[ni];
                    if wn <= 0.0 {
                        continue;
                    }
                    let excess = (hi - patch.heights[ni]) - talus_f64 * dist;
                    if excess > 0.0 {
                        if excess > max_excess {
                            max_excess = excess;
                        }
                        sum_excess += excess;
                        eligible[count] = (ni, excess, wn);
                        count += 1;
                    }
                }
                if count == 0 || sum_excess <= 0.0 {
                    continue;
                }
                // 1/8 transfer ceiling guarantees non-oscillatory relaxation across 8 neighbors.
                let shed = 0.125 * max_excess * wi;
                for &(ni, excess, wn) in &eligible[..count] {
                    let transfer = shed * (excess / sum_excess) * wn;
                    if transfer > 0.0 {
                        deltas[i] -= transfer;
                        deltas[ni] += transfer;
                        moved_any = true;
                    }
                }
            }
        }
        if !moved_any {
            break;
        }
        for (h, &d) in patch.heights.iter_mut().zip(&deltas) {
            *h += d;
        }
    }

    patch.collect_weighted()
}

/// Parameters for a localized hydraulic brush erosion solve.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HydraulicConfig {
    pub iterations: u32,
    pub rain: f32,
    pub sediment: f32,
    pub seed: u32,
}

/// Runs localized hydraulic (rain/sediment droplet) erosion over `bounds` and returns updated
/// `(position, height)` pairs for every weighted sample (`weight > 0`).
pub(crate) fn solve_hydraulic(
    grid_size: UVec2,
    bounds: IRect,
    config: HydraulicConfig,
    read_height: impl FnMut(IVec2) -> Option<f64>,
    read_weight: impl FnMut(IVec2) -> f64,
) -> Vec<(IVec2, f32)> {
    let _span = tracing::trace_span!(target: "regia_terrain", "brush.solve_hydraulic").entered();
    let HydraulicConfig {
        iterations,
        rain,
        sediment: sediment_factor,
        seed,
    } = config;
    if iterations == 0
        || !rain.is_finite()
        || rain <= 0.0
        || !sediment_factor.is_finite()
        || sediment_factor <= 0.0
    {
        return Vec::new();
    }
    let Some(mut patch) = LocalPatch::build(grid_size, bounds, read_height, read_weight) else {
        return Vec::new();
    };
    if patch.w < 3 || patch.h < 3 {
        return patch.collect_weighted();
    }
    let mut active: Vec<(usize, usize)> = Vec::new();
    for ly in 0..patch.h - 1 {
        for lx in 0..patch.w - 1 {
            if patch.weights[patch.idx(lx, ly)] > 0.0 {
                active.push((lx, ly));
            }
        }
    }
    if active.is_empty() {
        return patch.collect_weighted();
    }

    let iters = iterations.min(MAX_EROSION_ITERATIONS) as usize;
    let droplets_per_iter = active.len().clamp(16, 1024);
    let droplets = (iters * droplets_per_iter).min(MAX_BRUSH_DROPLETS);
    let mut rng = Rng::new(u64::from(seed) ^ 0x9e37_79b9_7f4a_7c15);

    let inertia = 0.06f64;
    let min_slope = 0.01f64;
    let capacity_k = 4.0 * f64::from(sediment_factor);
    let erode_rate = 0.35f64;
    let deposit_rate = 0.25f64;
    let evaporate = 0.02f64;
    let gravity = 9.81f64;
    let max_x = (patch.w - 2) as f64;
    let max_y = (patch.h - 2) as f64;

    for _ in 0..droplets {
        let pick = (rng.next_u32() as usize) % active.len();
        let (sx, sy) = active[pick];
        let mut pos = [
            (sx as f64 + rng.range(0.0f64..0.999f64)).min(max_x),
            (sy as f64 + rng.range(0.0f64..0.999f64)).min(max_y),
        ];
        let mut dir = [0.0f64, 0.0f64];
        let mut speed = 1.0f64;
        let mut water = f64::from(rain);
        let mut sediment = 0.0f64;

        for _ in 0..MAX_DROPLET_STEPS {
            let cell = [pos[0].floor() as usize, pos[1].floor() as usize];
            let offset = [pos[0] - cell[0] as f64, pos[1] - cell[1] as f64];
            let (height, grad_x, grad_z) = sample_height_and_grad(&patch, cell, offset);

            dir[0] = dir[0] * inertia - grad_x * (1.0 - inertia);
            dir[1] = dir[1] * inertia - grad_z * (1.0 - inertia);
            let len = (dir[0] * dir[0] + dir[1] * dir[1]).sqrt();
            if len < 1e-9 {
                dir = EXIT_DIRS[(rng.next_u32() & 15) as usize].into();
            } else {
                dir[0] /= len;
                dir[1] /= len;
            }
            let new_pos = [pos[0] + dir[0], pos[1] + dir[1]];
            if new_pos[0] < 0.0 || new_pos[1] < 0.0 || new_pos[0] > max_x || new_pos[1] > max_y {
                break;
            }
            let new_cell = [new_pos[0].floor() as usize, new_pos[1].floor() as usize];
            if cell_weight_sum(&patch, new_cell) <= 0.0 {
                break;
            }
            let new_offset = [new_pos[0] - new_cell[0] as f64, new_pos[1] - new_cell[1] as f64];
            let (new_height, _, _) = sample_height_and_grad(&patch, new_cell, new_offset);
            let delta = new_height - height;

            let capacity = (-delta).max(min_slope) * speed * water * capacity_k;
            if sediment >= capacity || delta > 0.0 {
                let drop = if delta > 0.0 {
                    sediment.min(delta)
                } else {
                    (sediment - capacity) * deposit_rate
                };
                deposit_weighted(&mut patch, new_cell, new_offset, drop);
                sediment -= drop;
            } else {
                let erode = ((capacity - sediment) * erode_rate).min(-delta).min(0.5);
                let removed = erode_weighted(&mut patch, new_cell, erode);
                sediment += removed;
            }

            speed = (speed * speed + (-delta) * gravity).max(0.0).sqrt().min(30.0);
            water *= 1.0 - evaporate;
            pos = new_pos;
            if water < 0.02 {
                break;
            }
        }
        if sediment > 0.0 {
            let cell = [pos[0].floor() as usize, pos[1].floor() as usize];
            let offset = [pos[0] - cell[0] as f64, pos[1] - cell[1] as f64];
            deposit_weighted(&mut patch, cell, offset, sediment);
        }
    }

    patch.collect_weighted()
}

fn sample_height_and_grad(patch: &LocalPatch, cell: [usize; 2], offset: [f64; 2]) -> (f64, f64, f64) {
    let h00 = patch.heights[patch.idx(cell[0], cell[1])];
    let h10 = patch.heights[patch.idx(cell[0] + 1, cell[1])];
    let h01 = patch.heights[patch.idx(cell[0], cell[1] + 1)];
    let h11 = patch.heights[patch.idx(cell[0] + 1, cell[1] + 1)];
    let height = h00 * (1.0 - offset[0]) * (1.0 - offset[1])
        + h10 * offset[0] * (1.0 - offset[1])
        + h01 * (1.0 - offset[0]) * offset[1]
        + h11 * offset[0] * offset[1];
    let grad_x = (h10 - h00) * (1.0 - offset[1]) + (h11 - h01) * offset[1];
    let grad_z = (h01 - h00) * (1.0 - offset[0]) + (h11 - h10) * offset[0];
    (height, grad_x, grad_z)
}

fn cell_weight_sum(patch: &LocalPatch, cell: [usize; 2]) -> f64 {
    patch.weights[patch.idx(cell[0], cell[1])]
        + patch.weights[patch.idx(cell[0] + 1, cell[1])]
        + patch.weights[patch.idx(cell[0], cell[1] + 1)]
        + patch.weights[patch.idx(cell[0] + 1, cell[1] + 1)]
}

fn deposit_weighted(patch: &mut LocalPatch, cell: [usize; 2], offset: [f64; 2], amount: f64) {
    let corners = [
        (cell[0], cell[1], (1.0 - offset[0]) * (1.0 - offset[1])),
        (cell[0] + 1, cell[1], offset[0] * (1.0 - offset[1])),
        (cell[0], cell[1] + 1, (1.0 - offset[0]) * offset[1]),
        (cell[0] + 1, cell[1] + 1, offset[0] * offset[1]),
    ];
    for (cx, cy, w) in corners {
        let i = patch.idx(cx, cy);
        let mask_w = patch.weights[i];
        if mask_w > 0.0 {
            patch.heights[i] += amount * w * mask_w;
        }
    }
}

fn erode_weighted(patch: &mut LocalPatch, cell: [usize; 2], amount: f64) -> f64 {
    let mut removed = 0.0f64;
    for dz in -1i32..=1 {
        for dx in -1i32..=1 {
            let nx = cell[0] as i32 + dx;
            let nz = cell[1] as i32 + dz;
            if nx < 0 || nz < 0 || nx >= patch.w as i32 || nz >= patch.h as i32 {
                continue;
            }
            let i = patch.idx(nx as usize, nz as usize);
            let mask_w = patch.weights[i];
            if mask_w <= 0.0 {
                continue;
            }
            let w = ERODE_KERNEL[(dz + 1) as usize][(dx + 1) as usize] * mask_w;
            patch.heights[i] -= amount * w;
            removed += amount * w;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thermal_and_hydraulic_leave_flat_plane_unchanged() {
        let size = UVec2::new(17, 17);
        let bounds = IRect {
            position: IVec2::new(2, 2),
            size: IVec2::new(12, 12),
        };
        let thermal = solve_thermal(size, bounds, 0.2, 8, |_| Some(10.0), |_| 1.0);
        assert!(!thermal.is_empty());
        assert!(thermal.iter().all(|&(_, h)| h == 10.0));

        let hydraulic = solve_hydraulic(
            size,
            bounds,
            HydraulicConfig {
                iterations: 8,
                rain: 1.0,
                sediment: 1.0,
                seed: 42,
            },
            |_| Some(10.0),
            |_| 1.0,
        );
        assert!(!hydraulic.is_empty());
        assert!(hydraulic.iter().all(|&(_, h)| h == 10.0));
    }

    #[test]
    fn thermal_erodes_ridge_conserves_mass_and_respects_zero_weights() {
        let n = 17u32;
        let size = UVec2::new(n, n);
        let mut grid = vec![0.0f64; (n * n) as usize];
        for r in 0..n {
            for c in 0..n {
                let d = (c as f64 - 8.0).abs();
                grid[(r * n + c) as usize] = (10.0 - d * 2.0).max(0.0);
            }
        }
        let bounds = IRect {
            position: IVec2::new(3, 3),
            size: IVec2::new(11, 11),
        };
        // Weight 0 for c >= 10: those samples must never appear or change.
        let weight = |p: IVec2| {
            if p.x >= 3 && p.x < 10 && p.y >= 3 && p.y < 14 {
                1.0
            } else {
                0.0
            }
        };
        let grid_ref = &grid;
        let read = |p: IVec2| Some(grid_ref[(p.y as u32 * n + p.x as u32) as usize]);
        let before_mass: f64 = (3..14)
            .flat_map(|r| (3..10).map(move |c| grid_ref[(r * n + c) as usize]))
            .sum();
        let out = solve_thermal(size, bounds, 0.2, 10, read, weight);
        assert!(out.iter().all(|(p, _)| p.x < 10));
        let after_mass: f64 = out.iter().map(|&(_, h)| f64::from(h)).sum();
        assert!((after_mass - before_mass).abs() < 1e-3, "mass conserved");
        let crest = out
            .iter()
            .find(|&&(p, _)| p == IVec2::new(8, 8))
            .expect("crest")
            .1;
        assert!(crest < 10.0, "ridge crest lowered: {crest}");
    }

    #[test]
    fn hydraulic_erodes_slope_deterministically_and_scales_with_iterations() {
        let n = 25u32;
        let size = UVec2::new(n, n);
        let read = |p: IVec2| Some(20.0 - p.x as f64 * 0.75 + (p.y as f64 * 0.4).sin() * 1.2);
        let weight = |p: IVec2| {
            if p.x >= 4 && p.x < 20 && p.y >= 4 && p.y < 20 {
                1.0
            } else {
                0.0
            }
        };
        let bounds = IRect {
            position: IVec2::new(4, 4),
            size: IVec2::new(16, 16),
        };
        let cfg = |iterations| HydraulicConfig {
            iterations,
            rain: 1.0,
            sediment: 1.0,
            seed: 7,
        };
        let a = solve_hydraulic(size, bounds, cfg(4), read, weight);
        let b = solve_hydraulic(size, bounds, cfg(4), read, weight);
        assert_eq!(a, b, "same seed gives bit-identical output");
        let more = solve_hydraulic(size, bounds, cfg(16), read, weight);
        let diff_a: f64 = a
            .iter()
            .map(|&(p, h)| (f64::from(h) - read(p).expect("h")).abs())
            .sum();
        let diff_more: f64 = more
            .iter()
            .map(|&(p, h)| (f64::from(h) - read(p).expect("h")).abs())
            .sum();
        assert!(diff_a > 0.1, "hydraulic erosion moved material: {diff_a}");
        assert!(
            diff_more > diff_a,
            "more iterations erode more: {diff_more} vs {diff_a}"
        );
    }
}
