// SPDX-License-Identifier: MPL-2.0
//! Analysis of a height grid: slope and curvature maps, the steepest neighbor step, passable
//! components (8-connected regions where every link is at most a slope) and a shortest passable
//! path (A*, Hart, Nilsson and Raphael 1968, over 8-connected cells with no corner cutting).

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use serde::{Deserialize, Serialize};

use super::{OpGrid, TerrainOpError, atan_deg, require, widen};

/// The central-difference gradient `(dh/dx, dh/dz)` of every sample (`numpy.gradient`: central
/// inside, one-sided at the edges), per metre.
fn gradients(grid: &OpGrid, h: &[f64]) -> Vec<(f64, f64)> {
    let (cols, rows) = (grid.cols as usize, grid.rows as usize);
    let at = |c: usize, r: usize| h[r * cols + c];
    let diff = |a: f64, b: f64, steps: usize, cell: f64| (b - a) / (steps as f64 * cell);
    let mut out = Vec::with_capacity(h.len());
    for r in 0..rows {
        for c in 0..cols {
            let (c0, c1) = (c.saturating_sub(1), (c + 1).min(cols - 1));
            let (r0, r1) = (r.saturating_sub(1), (r + 1).min(rows - 1));
            out.push((
                diff(at(c0, r), at(c1, r), c1 - c0, grid.cell_m[0]),
                diff(at(c, r0), at(c, r1), r1 - r0, grid.cell_m[1]),
            ));
        }
    }
    out
}

/// Slope of every sample from central differences: degrees when `degrees`, else rise over run.
///
/// # Errors
///
/// A grid or height error.
pub fn slope_map(grid: &OpGrid, heights: &[f32], degrees: bool) -> Result<Vec<f32>, TerrainOpError> {
    grid.check_heights(heights)?;
    let _span = tracing::info_span!(target: "regia_gen", "terrain_op.slope_map").entered();
    let h = widen(heights);
    Ok(gradients(grid, &h)
        .into_iter()
        .map(|(gx, gz)| {
            let rise = (gx * gx + gz * gz).sqrt();
            (if degrees { atan_deg(rise) } else { rise }) as f32
        })
        .collect())
}

/// Convexity `−∇²h` per sample, in 1/m: positive on crests and convex shoulders, negative in
/// hollows and gullies, zero on planes. Edges replicate their neighbor.
///
/// # Errors
///
/// A grid or height error.
pub fn curvature_map(grid: &OpGrid, heights: &[f32]) -> Result<Vec<f32>, TerrainOpError> {
    grid.check_heights(heights)?;
    let _span = tracing::info_span!(target: "regia_gen", "terrain_op.curvature_map").entered();
    let h = widen(heights);
    let (cols, rows) = (grid.cols as usize, grid.rows as usize);
    let at = |c: usize, r: usize| h[r * cols + c];
    let (cx2, cz2) = (grid.cell_m[0] * grid.cell_m[0], grid.cell_m[1] * grid.cell_m[1]);
    let mut out = Vec::with_capacity(h.len());
    for r in 0..rows {
        for c in 0..cols {
            let v = at(c, r);
            let (c0, c1) = (c.saturating_sub(1), (c + 1).min(cols - 1));
            let (r0, r1) = (r.saturating_sub(1), (r + 1).min(rows - 1));
            let lap = (at(c0, r) + at(c1, r) - 2.0 * v) / cx2 + (at(c, r0) + at(c, r1) - 2.0 * v) / cz2;
            out.push(-lap as f32);
        }
    }
    Ok(out)
}

/// The four forward links `(dc, dr)` that cover all eight neighbor pairs once.
const LINKS: [(i64, i64); 4] = [(1, 0), (0, 1), (1, 1), (-1, 1)];

/// Visits every 8-neighbor pair once in a fixed order: `(a, b, rise over run)`.
fn for_each_link(grid: &OpGrid, h: &[f64], mut f: impl FnMut(usize, usize, f64)) {
    let (cols, rows) = (i64::from(grid.cols), i64::from(grid.rows));
    let runs = LINKS.map(|(dc, dr)| {
        let (x, z) = (dc as f64 * grid.cell_m[0], dr as f64 * grid.cell_m[1]);
        (x * x + z * z).sqrt()
    });
    for r in 0..rows {
        for c in 0..cols {
            let a = (r * cols + c) as usize;
            for (k, (dc, dr)) in LINKS.iter().enumerate() {
                let (nc, nr) = (c + dc, r + dr);
                if nc < 0 || nc >= cols || nr >= rows {
                    continue;
                }
                let b = (nr * cols + nc) as usize;
                f(a, b, (h[a] - h[b]).abs() / runs[k]);
            }
        }
    }
}

/// The steepest slope between any two 8-connected neighbors, degrees.
///
/// # Errors
///
/// A grid or height error.
pub fn max_slope_degrees(grid: &OpGrid, heights: &[f32]) -> Result<f64, TerrainOpError> {
    grid.check_heights(heights)?;
    let h = widen(heights);
    let mut best = 0.0f64;
    for_each_link(grid, &h, |_, _, s| best = best.max(s));
    Ok(atan_deg(best))
}

/// What [`passable_components`] found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassableComponents {
    /// Component of every sample, row-major. Components are numbered `0..count` in the order their
    /// first sample appears in row-major order.
    pub labels: Vec<u32>,
    /// Number of components.
    pub count: u32,
    /// Samples in each component.
    pub sizes: Vec<u64>,
}

impl PassableComponents {
    /// Whether samples `a` and `b` (row-major indices) are connected.
    #[must_use]
    pub fn connected(&self, a: usize, b: usize) -> bool {
        matches!((self.labels.get(a), self.labels.get(b)), (Some(x), Some(y)) if x == y)
    }
}

fn find(parent: &mut [u32], mut i: u32) -> u32 {
    while parent[i as usize] != i {
        let p = parent[i as usize];
        parent[i as usize] = parent[p as usize];
        i = p;
    }
    i
}

/// Labels the connected regions where every step between 8-connected neighbors is at most
/// `max_slope` (rise over horizontal distance).
///
/// # Errors
///
/// A grid or height error, or [`TerrainOpError::BadParam`] for a negative or non-finite
/// `max_slope`.
pub fn passable_components(
    grid: &OpGrid,
    heights: &[f32],
    max_slope: f64,
) -> Result<PassableComponents, TerrainOpError> {
    grid.check_heights(heights)?;
    require(
        max_slope.is_finite() && max_slope >= 0.0,
        "max_slope",
        "must be finite and at least 0",
    )?;
    let _span = tracing::info_span!(target: "regia_gen", "terrain_op.passable_components").entered();
    let h = widen(heights);
    let n = h.len();
    let mut parent: Vec<u32> = (0..n as u32).collect();
    for_each_link(grid, &h, |a, b, s| {
        if s <= max_slope {
            let (ra, rb) = (find(&mut parent, a as u32), find(&mut parent, b as u32));
            if ra != rb {
                // The smaller root wins, so the forest does not depend on visiting order.
                let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
                parent[hi as usize] = lo;
            }
        }
    });
    let mut label_of_root = vec![u32::MAX; n];
    let mut labels = Vec::with_capacity(n);
    let mut sizes: Vec<u64> = Vec::new();
    for i in 0..n as u32 {
        let root = find(&mut parent, i) as usize;
        if label_of_root[root] == u32::MAX {
            label_of_root[root] = sizes.len() as u32;
            sizes.push(0);
        }
        let l = label_of_root[root];
        sizes[l as usize] += 1;
        labels.push(l);
    }
    Ok(PassableComponents {
        count: sizes.len() as u32,
        labels,
        sizes,
    })
}

/// Settings of [`find_path`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct PathParams {
    /// Steepest passable slope (of [`slope_map`]), degrees.
    pub max_slope_deg: f64,
    /// Extra impassable samples, row-major, the grid's size; empty for none.
    pub blocked: Vec<bool>,
}

impl Default for PathParams {
    fn default() -> Self {
        Self {
            max_slope_deg: 30.0,
            blocked: Vec::new(),
        }
    }
}

impl PathParams {
    /// Paths over slopes up to `max_slope_deg`.
    #[must_use]
    pub fn new(max_slope_deg: f64) -> Self {
        Self {
            max_slope_deg,
            ..Self::default()
        }
    }
}

/// The result of [`find_path`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PathResult {
    /// The goal is reachable over passable samples.
    pub connected: bool,
    /// Sample positions `(x, z)` from start to goal; empty when not connected.
    pub path: Vec<[f64; 2]>,
    /// Path length in metres; infinite when not connected (JSON: `null`).
    pub length_m: f64,
    /// Empty when connected; otherwise why not.
    pub reason: String,
}

impl PathResult {
    fn none(reason: impl Into<String>) -> Self {
        Self {
            connected: false,
            path: Vec::new(),
            length_m: f64::INFINITY,
            reason: reason.into(),
        }
    }
}

/// A heap entry: `(f, g, row, col)`, smallest first; ties go to the smaller `g`, then the smaller
/// `(row, col)`.
#[derive(PartialEq)]
struct Open(f64, f64, u32, u32);

impl Eq for Open {}

impl Ord for Open {
    fn cmp(&self, o: &Self) -> Ordering {
        o.0.total_cmp(&self.0)
            .then(o.1.total_cmp(&self.1))
            .then(o.2.cmp(&self.2))
            .then(o.3.cmp(&self.3))
    }
}

impl PartialOrd for Open {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// Whether two points connect over passable samples, and the shortest path between them.
///
/// A sample is passable when its [`slope_map`] slope is at most `max_slope_deg` and it is not
/// `blocked`. Start and goal snap to the nearest sample (ties to even). Movement is 8-connected
/// with Euclidean step costs; a diagonal step needs both side samples passable, so a path never
/// squeezes through a corner.
///
/// # Errors
///
/// A grid or height error, or [`TerrainOpError::BadParam`] for a bad slope, a `blocked` mask of
/// the wrong size or a non-finite point.
pub fn find_path(
    grid: &OpGrid,
    heights: &[f32],
    start: [f64; 2],
    goal: [f64; 2],
    p: &PathParams,
) -> Result<PathResult, TerrainOpError> {
    grid.check_heights(heights)?;
    require(
        p.max_slope_deg.is_finite() && p.max_slope_deg >= 0.0,
        "max_slope_deg",
        "must be finite and at least 0",
    )?;
    require(
        p.blocked.is_empty() || p.blocked.len() == grid.len(),
        "blocked",
        "must be empty or hold one flag per sample",
    )?;
    require(
        start.iter().chain(goal.iter()).all(|v| v.is_finite()),
        "start",
        "start and goal must be finite",
    )?;
    let _span = tracing::info_span!(target: "regia_gen", "terrain_op.find_path").entered();
    let slope = slope_map(grid, heights, true)?;
    let ok: Vec<bool> = slope
        .iter()
        .enumerate()
        .map(|(i, s)| f64::from(*s) <= p.max_slope_deg && !p.blocked.get(i).copied().unwrap_or(false))
        .collect();
    let (cols, rows) = (grid.cols as i64, grid.rows as i64);
    let snap = |q: [f64; 2]| {
        let g = grid.grid_of(q[0], q[1]);
        (g[1].round_ties_even() as i64, g[0].round_ties_even() as i64)
    };
    let (s, g) = (snap(start), snap(goal));
    for (name, (r, c)) in [("start", s), ("goal", g)] {
        if !(0..rows).contains(&r) || !(0..cols).contains(&c) {
            return Ok(PathResult::none(format!("{name} is outside the map")));
        }
        if !ok[(r * cols + c) as usize] {
            return Ok(PathResult::none(format!("{name} sample is not passable")));
        }
    }
    let (cx, cz) = (grid.cell_m[0], grid.cell_m[1]);
    let step_len = |dr: i64, dc: i64| {
        let (x, z) = (dc as f64 * cx, dr as f64 * cz);
        (x * x + z * z).sqrt()
    };
    let idx = |r: i64, c: i64| (r * cols + c) as usize;
    let n = grid.len();
    let mut best = vec![f64::INFINITY; n];
    let mut prev = vec![u32::MAX; n];
    let mut heap = BinaryHeap::new();
    best[idx(s.0, s.1)] = 0.0;
    heap.push(Open(0.0, 0.0, s.0 as u32, s.1 as u32));
    while let Some(Open(_, d, r, c)) = heap.pop() {
        let (r, c) = (i64::from(r), i64::from(c));
        if (r, c) == g {
            break;
        }
        if d > best[idx(r, c)] {
            continue;
        }
        for dr in -1..=1i64 {
            for dc in -1..=1i64 {
                if dr == 0 && dc == 0 {
                    continue;
                }
                let (nr, nc) = (r + dr, c + dc);
                if !(0..rows).contains(&nr) || !(0..cols).contains(&nc) || !ok[idx(nr, nc)] {
                    continue;
                }
                if dr != 0 && dc != 0 && !(ok[idx(r + dr, c)] && ok[idx(r, c + dc)]) {
                    continue;
                }
                let nd = d + step_len(dr, dc);
                if nd < best[idx(nr, nc)] {
                    best[idx(nr, nc)] = nd;
                    prev[idx(nr, nc)] = idx(r, c) as u32;
                    let heur = step_len(g.0 - nr, g.1 - nc);
                    heap.push(Open(nd + heur, nd, nr as u32, nc as u32));
                }
            }
        }
    }
    let gi = idx(g.0, g.1);
    if !best[gi].is_finite() {
        return Ok(PathResult::none("no passable route between the points"));
    }
    let si = idx(s.0, s.1);
    let mut cells = vec![gi];
    while cells[cells.len() - 1] != si {
        cells.push(prev[cells[cells.len() - 1]] as usize);
    }
    cells.reverse();
    let path = cells
        .iter()
        .map(|i| grid.position((*i % grid.cols as usize) as u32, (*i / grid.cols as usize) as u32))
        .collect();
    Ok(PathResult {
        connected: true,
        path,
        length_m: best[gi],
        reason: String::new(),
    })
}
