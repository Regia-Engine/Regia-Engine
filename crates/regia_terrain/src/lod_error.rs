// SPDX-License-Identifier: MPL-2.0
//! The rendered CDLOD surface on the CPU, and how far it departs from the true heightfield.
//!
//! Coarse CDLOD levels draw a prefiltered, coarser triangle grid ([`crate::height_mips`]), so
//! away from the camera the visible ground sits a little above or below the bilinear
//! heightfield the simulation uses. Anything placed on the ground by the true height (scatter
//! rocks, decals, props) then floats or sinks by that difference. [`rendered_height`] is the
//! exact surface the GPU draws at a point (the same morph, pyramid level and triangle split as
//! `terrain.wgsl`), and [`lod_height_error`] measures the departure per level so a placement
//! system can bound it (sink a rock by the local error, or snap it to [`rendered_height`]).

use crate::cdlod::{CdlodConfig, NodeDraw, QuadNode, eval_node_vertex_filtered, vertex_morph_t};
use crate::height_mips::HeightMips;
use crate::sampler::TerrainMap;

/// Height of the drawn surface of `draw` at world `(x, z)`, with the camera at `camera_xz`.
///
/// Mirrors the vertex shader: grid vertices morph toward the parent grid by their distance to
/// the camera, read the height pyramid at their level, and the cell is split along the
/// `(gx, gz+1)`–`(gx+1, gz)` diagonal like the shared index buffer. The height is read on the
/// morphed triangle that covers the point, as the rasteriser draws it (ADR-10707): inside a
/// morph band a cell's odd vertices slide onto their even neighbours, so the point can lie in a
/// neighbouring cell's triangle. Points outside the node are clamped to its edge cells.
#[must_use]
#[allow(clippy::too_many_arguments)] // mirrors the shader's inputs one for one
pub fn rendered_height(
    map: &TerrainMap,
    mips: &HeightMips,
    config: &CdlodConfig,
    root_level: u32,
    draw: &NodeDraw,
    camera_xz: [f32; 2],
    x: f32,
    z: f32,
) -> f32 {
    let tri = rendered_triangle(map, config, root_level, draw, camera_xz, x, z);
    let ts = tri.morph_ts(map, config, root_level, draw, camera_xz);
    tri.height(map, mips, config, root_level, draw.node, ts, x, z)
}

/// The drawn grid triangle of a selected node that covers a point: its three grid vertices, in
/// the order [`rendered_height`] interpolates them.
///
/// It is the triangle of the point's own grid cell (split by `u + v <= 1`, the unmorphed grid)
/// whenever that triangle, morphed for the camera, still covers the point: always outside a
/// morph band. Otherwise (ADR-10707) the morphed triangle of the cell or its eight neighbours
/// that covers the point, as the terrain shader's virtual-texture walk finds it (`vt_geo`); a
/// point no triangle covers (it lies off the node's morphed border) takes the nearest one, its
/// barycentrics clamped ([`Self::covers`] false).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RenderedTriangle {
    pub(crate) verts: [(u32, u32); 3],
    /// Whether the morphed triangle covers the point; when false [`Self::height`] clamps the
    /// barycentrics and [`Self::morph_ts_slack`] gives no slack.
    pub(crate) covers: bool,
}

/// Barycentric tolerance for "covers": a point on a shared edge belongs to both triangles.
const COVER_EPS: f32 = 1e-5;

/// The XZ a grid vertex is drawn at (the morph of [`eval_node_vertex_filtered`]).
fn morphed_vertex_xz(
    map: &TerrainMap,
    config: &CdlodConfig,
    root_level: u32,
    draw: &NodeDraw,
    camera_xz: [f32; 2],
    (gx, gz): (u32, u32),
) -> [f32; 2] {
    let (min_x, min_z, size) = draw.node.draw_rect(map, root_level, config.grid_size);
    let step = size / config.grid_size.max(1) as f32;
    let (wx, wz) = (min_x + gx as f32 * step, min_z + gz as f32 * step);
    let d = ((wx - camera_xz[0]).powi(2) + (wz - camera_xz[1]).powi(2)).sqrt();
    let t = vertex_morph_t(draw.morph_start, draw.morph_end, d);
    let (cx, cz) = (gx.div_ceil(2) * 2, gz.div_ceil(2) * 2);
    let mx = gx as f32 + (cx as f32 - gx as f32) * t;
    let mz = gz as f32 + (cz as f32 - gz as f32) * t;
    map.clamp_to_rect(min_x + mx * step, min_z + mz * step)
}

/// Barycentric weights of `p` in the XZ triangle `(a, b, c)` (the expression of
/// `barycentric_height`), `None` for a degenerate triangle.
fn barycentrics(a: [f32; 2], b: [f32; 2], c: [f32; 2], p: [f32; 2]) -> Option<[f32; 3]> {
    let det = (b[1] - c[1]) * (a[0] - c[0]) + (c[0] - b[0]) * (a[1] - c[1]);
    if det.abs() < 1e-9 {
        return None;
    }
    let l1 = ((b[1] - c[1]) * (p[0] - c[0]) + (c[0] - b[0]) * (p[1] - c[1])) / det;
    let l2 = ((c[1] - a[1]) * (p[0] - c[0]) + (a[0] - c[0]) * (p[1] - c[1])) / det;
    Some([l1, l2, 1.0 - l1 - l2])
}

/// The two triangles of grid cell `(gx, gz)` (the shared index buffer's split).
fn cell_triangles(gx: u32, gz: u32) -> [[(u32, u32); 3]; 2] {
    [
        [(gx, gz), (gx, gz + 1), (gx + 1, gz)],
        [(gx + 1, gz + 1), (gx, gz + 1), (gx + 1, gz)],
    ]
}

/// The [`RenderedTriangle`] of `draw` under `(x, z)` for a camera at `camera_xz` (clamped to the
/// node's edge cells).
pub(crate) fn rendered_triangle(
    map: &TerrainMap,
    config: &CdlodConfig,
    root_level: u32,
    draw: &NodeDraw,
    camera_xz: [f32; 2],
    x: f32,
    z: f32,
) -> RenderedTriangle {
    let (min_x, min_z, size) = draw.node.draw_rect(map, root_level, config.grid_size);
    let grid = config.grid_size.max(1);
    let cell = size / grid as f32;
    let fx = ((x - min_x) / cell).clamp(0.0, grid as f32);
    let fz = ((z - min_z) / cell).clamp(0.0, grid as f32);
    let gx = (fx.floor() as u32).min(grid - 1);
    let gz = (fz.floor() as u32).min(grid - 1);
    let (u, v) = (fx - gx as f32, fz - gz as f32);
    let [lower, upper] = cell_triangles(gx, gz);
    let own = if u + v <= 1.0 { lower } else { upper };
    let point = [x, z];
    let min_weight = |verts: &[(u32, u32); 3]| {
        let [a, b, c] = verts.map(|g| morphed_vertex_xz(map, config, root_level, draw, camera_xz, g));
        barycentrics(a, b, c, point).map_or(f32::NEG_INFINITY, |l| l[0].min(l[1]).min(l[2]))
    };
    // Outside a morph band the cell's own triangle is drawn where the grid has it: the choice
    // (and every height) is the one this model always made.
    let own_weight = min_weight(&own);
    if own_weight >= -COVER_EPS {
        return RenderedTriangle {
            verts: own,
            covers: true,
        };
    }
    // The morph moves odd vertices one cell toward +X/+Z, so the covering triangle belongs to
    // the point's cell or a neighbour; the first best wins, the point's own cell first.
    let (mut best, mut best_weight) = (own, own_weight);
    for dz in [0i32, -1, 1] {
        for dx in [0i32, -1, 1] {
            let (cx, cz) = (gx as i32 + dx, gz as i32 + dz);
            if cx < 0 || cz < 0 || cx >= grid as i32 || cz >= grid as i32 {
                continue;
            }
            for verts in cell_triangles(cx as u32, cz as u32) {
                let weight = min_weight(&verts);
                if weight > best_weight {
                    (best, best_weight) = (verts, weight);
                }
            }
        }
    }
    RenderedTriangle {
        verts: best,
        covers: best_weight >= -COVER_EPS,
    }
}

impl RenderedTriangle {
    /// Morph factor of each vertex for a camera at `camera_xz` (the vertex shader's rule:
    /// unmorphed grid position's distance to the camera against the node's morph band).
    pub(crate) fn morph_ts(
        &self,
        map: &TerrainMap,
        config: &CdlodConfig,
        root_level: u32,
        draw: &NodeDraw,
        camera_xz: [f32; 2],
    ) -> [f32; 3] {
        self.morph_ts_slack(map, config, root_level, draw, camera_xz).0
    }

    /// [`Self::morph_ts`] plus the slack: how far the camera can move before any vertex leaves
    /// its clamped morph state (0 inside the band, infinite for an unmorphed root node). While
    /// the three vertices hold still the triangle keeps covering the point, so it stays the
    /// drawn one; a triangle that does not cover the point ([`Self::covers`] false) has none.
    pub(crate) fn morph_ts_slack(
        &self,
        map: &TerrainMap,
        config: &CdlodConfig,
        root_level: u32,
        draw: &NodeDraw,
        camera_xz: [f32; 2],
    ) -> ([f32; 3], f32) {
        let (min_x, min_z, size) = draw.node.draw_rect(map, root_level, config.grid_size);
        let cell = size / config.grid_size.max(1) as f32;
        let mut slack = if self.covers { f32::INFINITY } else { 0.0 };
        let ts = self.verts.map(|(vx, vz)| {
            let wx = min_x + vx as f32 * cell;
            let wz = min_z + vz as f32 * cell;
            let d = ((wx - camera_xz[0]).powi(2) + (wz - camera_xz[1]).powi(2)).sqrt();
            let t = vertex_morph_t(draw.morph_start, draw.morph_end, d);
            if draw.morph_end > draw.morph_start {
                let s = if t <= 0.0 {
                    draw.morph_start - d
                } else if t >= 1.0 {
                    d - draw.morph_end
                } else {
                    0.0
                };
                slack = slack.min(s.max(0.0));
            }
            t
        });
        (ts, slack)
    }

    /// Height of the drawn triangle at `(x, z)` with vertex morph factors `ts`.
    #[allow(clippy::too_many_arguments)] // the shader's inputs
    pub(crate) fn height(
        &self,
        map: &TerrainMap,
        mips: &HeightMips,
        config: &CdlodConfig,
        root_level: u32,
        node: QuadNode,
        ts: [f32; 3],
        x: f32,
        z: f32,
    ) -> f32 {
        let [a, b, c] = [0, 1, 2].map(|i| {
            let (vx, vz) = self.verts[i];
            eval_node_vertex_filtered(map, mips, config, node, root_level, vx, vz, ts[i])
        });
        if self.covers {
            return barycentric_height(a, b, c, x, z);
        }
        // Off every drawn triangle: the nearest one with its barycentrics clamped, never an
        // extrapolation of its plane (a sliver's plane leaves the ground by metres in a cell).
        match barycentrics([a[0], a[2]], [b[0], b[2]], [c[0], c[2]], [x, z]) {
            Some(l) => {
                let l = l.map(|w| w.max(0.0));
                let sum = (l[0] + l[1] + l[2]).max(1e-9);
                (a[1] * l[0] + b[1] * l[1] + c[1] * l[2]) / sum
            }
            None => (a[1] + b[1] + c[1]) / 3.0,
        }
    }
}

/// Height at `(x, z)` on the plane through three world points (barycentric in XZ).
fn barycentric_height(a: [f32; 3], b: [f32; 3], c: [f32; 3], x: f32, z: f32) -> f32 {
    let det = (b[2] - c[2]) * (a[0] - c[0]) + (c[0] - b[0]) * (a[2] - c[2]);
    if det.abs() < 1e-9 {
        return (a[1] + b[1] + c[1]) / 3.0;
    }
    let l1 = ((b[2] - c[2]) * (x - c[0]) + (c[0] - b[0]) * (z - c[2])) / det;
    let l2 = ((c[2] - a[2]) * (x - c[0]) + (a[0] - c[0]) * (z - c[2])) / det;
    let l3 = 1.0 - l1 - l2;
    a[1] * l1 + b[1] * l2 + c[1] * l3
}

/// Vertical departure of one CDLOD level's (unmorphed) surface from the bilinear heightfield.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LodError {
    /// Quadtree level (0 = finest).
    pub level: u32,
    /// Grid cell of the level, metres.
    pub cell_m: f32,
    /// Largest |rendered − true| over the samples, metres.
    pub max_m: f32,
    /// 99th percentile, metres.
    pub p99_m: f32,
    /// Root mean square, metres.
    pub rms_m: f32,
}

/// [`LodError`] for every level, sampled on a `samples_per_axis²` lattice over the map
/// (offset off the grid lines). `max_slope` (rise over run) restricts the statistics to ground
/// no steeper than that, e.g. the driveable ground scatter sits on; `f32::INFINITY` keeps all.
#[must_use]
pub fn lod_height_error(
    map: &TerrainMap,
    mips: &HeightMips,
    config: &CdlodConfig,
    root_level: u32,
    samples_per_axis: u32,
    max_slope: f32,
) -> Vec<LodError> {
    // Points over the map's rectangle; each point's node is the drawn node that holds it
    // (ADR-13211).
    let frame = crate::cdlod::QuadtreeFrame::draw(map, root_level, config.grid_size);
    // The map's rectangle is centred on its grid origin (ADR-8179).
    let [ox, oz] = map.grid_origin();
    let (half_x, half_z) = (map.world_width() * 0.5, map.world_depth() * 0.5);
    let n = samples_per_axis.max(2);
    let (step_x, step_z) = (map.world_width() / n as f32, map.world_depth() / n as f32);
    let mut points = Vec::with_capacity((n * n) as usize);
    for j in 0..n {
        for i in 0..n {
            let x = ox - half_x + (i as f32 + 0.37) * step_x;
            let z = oz - half_z + (j as f32 + 0.61) * step_z;
            let normal = map.normal_at(x, z);
            let slope = (1.0 - normal[1] * normal[1]).max(0.0).sqrt() / normal[1].max(1e-4);
            if slope <= max_slope {
                points.push((x, z));
            }
        }
    }
    (0..=root_level)
        .map(|level| {
            let size = frame.node_size(level);
            let mut errors: Vec<f32> = points
                .iter()
                .map(|&(x, z)| {
                    let node = frame.node_at(level, x, z);
                    let draw = NodeDraw {
                        node,
                        morph_start: 0.0,
                        morph_end: 0.0,
                    };
                    let rendered = rendered_height(map, mips, config, root_level, &draw, [x, z], x, z);
                    (rendered - map.sample_bilinear(x, z)).abs()
                })
                .collect();
            errors.sort_by(f32::total_cmp);
            let count = errors.len().max(1) as f32;
            let rms = (errors.iter().map(|e| e * e).sum::<f32>() / count).sqrt();
            let p99 = errors
                .get(((errors.len() as f32 * 0.99) as usize).min(errors.len().saturating_sub(1)))
                .copied()
                .unwrap_or(0.0);
            LodError {
                level,
                cell_m: size / config.grid_size.max(1) as f32,
                max_m: errors.last().copied().unwrap_or(0.0),
                p99_m: p99,
                rms_m: rms,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdlod::{MinMaxPyramid, select_nodes};

    /// 1025² over 320 m (0.31 m texels): rolling ground with decimetre crust, like the partner game
    /// plains scatter sits on.
    fn plain() -> TerrainMap {
        let n = 1025u32;
        let width = 320.0f32;
        let mut heights = Vec::with_capacity((n * n) as usize);
        for row in 0..n {
            for col in 0..n {
                let x = col as f32 / (n - 1) as f32 * width - width * 0.5;
                let z = row as f32 / (n - 1) as f32 * width - width * 0.5;
                heights.push(
                    6.0 * (x * 0.021).sin() * (z * 0.017).cos()
                        + 1.5 * crate::noise::fbm2(x / 9.0, z / 9.0, 3)
                        + 0.25 * crate::noise::fbm2(x / 1.7, z / 1.7, 4),
                );
            }
        }
        TerrainMap::from_heights(n, n, heights, width, 16.0, -8.0).expect("map")
    }

    #[test]
    fn rendered_height_at_the_leaf_is_the_heightfield() {
        let map = plain();
        let mips = HeightMips::build(&map);
        let config = CdlodConfig::with_grid_size(16);
        // 320 / 2^6 = 5 m leaves, 0.3125 m cells: level 0 of the pyramid at every vertex.
        let leaf = NodeDraw {
            node: QuadNode {
                level: 0,
                x: 30,
                z: 33,
            },
            morph_start: 0.0,
            morph_end: 0.0,
        };
        let (min_x, min_z, _) = leaf.node.world_rect(320.0, 6);
        for (dx, dz) in [(0.0, 0.0), (1.0, 2.5), (3.3, 4.9)] {
            let (x, z) = (min_x + dx, min_z + dz);
            let r = rendered_height(&map, &mips, &config, 6, &leaf, [x, z], x, z);
            let exact = crate::cdlod::terrain_surface_height(&map, 0.3125, x, z);
            assert!((r - exact).abs() < 2e-3, "{r} vs {exact}");
        }
    }

    /// Worst |drawn − true| within 200 m of a camera over the plain, for a grid size.
    fn worst_within_200_m(grid: u32) -> f32 {
        worst_within_200_m_by(grid, |_| 1.0)
    }

    /// The same error as pixels of a frame `render_height` rows tall with a 60° field of view: the
    /// angle the error subtends from the camera's ground distance (at least 1 m), times the
    /// frame's pixels per radian. An upper bound of what the view shows (the error is vertical).
    fn worst_px_within_200_m(grid: u32, render_height: u32) -> f32 {
        let px_per_radian = render_height as f32 / (2.0 * (30.0f32).to_radians().tan());
        worst_within_200_m_by(grid, |distance| px_per_radian / distance.max(1.0))
    }

    /// Worst `|drawn − true| * weight(distance)` within 200 m of a camera over the plain.
    fn worst_within_200_m_by(grid: u32, weight: impl Fn(f32) -> f32) -> f32 {
        let map = plain();
        let mips = HeightMips::build(&map);
        let config = CdlodConfig::with_grid_size(grid);
        let root = crate::gpu::full_detail_root_level(&map, &config);
        let pyramid = MinMaxPyramid::build(&map, root).expect("pyramid");
        let camera = [-150.0f32, -140.0];
        let selection = select_nodes(&map, &pyramid, &config, root, camera, None);
        let mut worst = 0.0f32;
        let mut checked = 0u32;
        for draw in &selection.nodes {
            let (min_x, min_z, size) = draw.node.world_rect(320.0, root);
            for j in 0..12 {
                for i in 0..12 {
                    let x = min_x + (i as f32 + 0.5) / 12.0 * size;
                    let z = min_z + (j as f32 + 0.5) / 12.0 * size;
                    let distance = ((x - camera[0]).powi(2) + (z - camera[1]).powi(2)).sqrt();
                    if distance > 200.0 {
                        continue;
                    }
                    checked += 1;
                    let r = rendered_height(&map, &mips, &config, root, draw, camera, x, z);
                    worst = worst.max((r - map.sample_bilinear(x, z)).abs() * weight(distance));
                }
            }
        }
        assert!(checked > 0, "no sample fell inside 200 m of the camera");
        worst
    }

    #[test]
    fn runtime_grid_keeps_the_far_surface_within_15_cm_inside_200_m() {
        // The runtime frame's grid (`SHARED_MIN_GRID_SIZE` = 32) and default ranges: the
        // 0.25 m crust the cells cannot resolve sets the error (0.131 m; 16 cells: 0.243 m).
        // Before ADR-10707 the model extrapolated morphed-away cells and read 0.224 m here.
        // Scatter that must touch the drawn ground reads `TerrainSharedDraw::rendered_heights`.
        let worst = worst_within_200_m(crate::gpu::SHARED_MIN_GRID_SIZE);
        eprintln!(
            "grid {}: worst drawn-vs-true error within 200 m {worst:.3} m",
            crate::gpu::SHARED_MIN_GRID_SIZE
        );
        assert!(
            worst < 0.15,
            "far LOD departs {worst:.3} m from the heightfield within 200 m"
        );
    }

    /// ADR-10126: what a low frame's coarser grid costs in drawn-versus-true height, measured on
    /// the plain within 200 m (the 32-cell runtime grid: 0.131 m, 2.52 px on its 1440-row design
    /// frame). The first claim made for this rule, pixel parity with the design frame at every
    /// height, did not hold when the test first ran; this states what does.
    ///
    /// - 16 cells (361 to 720 rows): 0.243 m. In pixels of its own frame that is under the design
    ///   frame's error up to 540 rows and 7 % over it at 720 rows (the worst pixel is near the
    ///   camera, outside every morph band).
    /// - 8 cells (up to 360 rows): at most 0.518 m, on the map's border row too (0.039 m there).
    ///
    /// ADR-10707: the 5.4 m border outlier this test pinned before, and part of the general error
    /// (0.357 m and 0.712 m before), was the model's, not the drawn surface's:
    ///   inside the level-0 morph band (the fixture's camera stands 20 m from the border, where the
    ///   8-cell grid's level-0 band ends) the point's own cell had morphed to a sliver beside it,
    ///   and the model extrapolated the sliver's plane. It now reads the morphed triangle that
    ///   covers the point, as the rasteriser does.
    #[test]
    fn a_low_frames_grid_error_is_bounded_on_the_border_row_too() {
        let design = worst_px_within_200_m(
            crate::gpu::SHARED_MIN_GRID_SIZE,
            crate::gpu::SHARED_GRID_DESIGN_HEIGHT,
        );
        for rows in [361u32, 540, 720] {
            let grid = crate::gpu::shared_grid_for_render_height(rows);
            assert_eq!(grid, 16, "{rows} rows");
            let px = worst_px_within_200_m(grid, rows);
            let metres = worst_within_200_m(grid);
            eprintln!(
                "{rows} rows: grid {grid}, worst {metres:.3} m = {px:.2} px (design frame {design:.2} px)"
            );
            assert!(metres < 0.3, "{rows} rows, grid {grid}: {metres:.3} m");
            assert!(
                px <= design * 1.1,
                "{rows} rows, grid {grid}: {px:.2} px against {design:.2} px"
            );
            if rows <= 540 {
                assert!(px <= design, "{rows} rows, grid {grid}: {px:.2} px");
            }
        }

        // 8 cells, every sample, the border row (level-0 nodes at `z == 0`) on its own.
        let map = plain();
        let mips = HeightMips::build(&map);
        let grid = crate::gpu::shared_grid_for_render_height(240);
        assert_eq!(grid, crate::gpu::SHARED_LOWEST_GRID_SIZE);
        assert_eq!(grid, crate::gpu::shared_grid_for_render_height(360));
        let config = CdlodConfig::with_grid_size(grid);
        let root = crate::gpu::full_detail_root_level(&map, &config);
        let pyramid = MinMaxPyramid::build(&map, root).expect("pyramid");
        let camera = [-150.0f32, -140.0];
        let selection = select_nodes(&map, &pyramid, &config, root, camera, None);
        let (mut worst_inside, mut worst_border, mut border_samples) = (0.0f32, 0.0f32, 0u32);
        for draw in &selection.nodes {
            let (min_x, min_z, size) = draw.node.world_rect(320.0, root);
            let border_row = draw.node.level == 0 && draw.node.z == 0;
            for j in 0..12 {
                for i in 0..12 {
                    let x = min_x + (i as f32 + 0.5) / 12.0 * size;
                    let z = min_z + (j as f32 + 0.5) / 12.0 * size;
                    let distance = ((x - camera[0]).powi(2) + (z - camera[1]).powi(2)).sqrt();
                    if distance > 200.0 {
                        continue;
                    }
                    let r = rendered_height(&map, &mips, &config, root, draw, camera, x, z);
                    let error = (r - map.sample_bilinear(x, z)).abs();
                    if border_row {
                        worst_border = worst_border.max(error);
                        border_samples += 1;
                    } else {
                        worst_inside = worst_inside.max(error);
                    }
                }
            }
        }
        eprintln!(
            "grid {grid}: worst {worst_inside:.3} m away from the border row, {worst_border:.3} m on it \
             ({border_samples} border samples)"
        );
        // The fixture's own outlier node must be in the selection, or the border bound proves nothing.
        assert!(border_samples > 0, "no level-0 border-row sample within 200 m");
        assert!(
            worst_inside < 0.6,
            "8 cells depart {worst_inside:.3} m from the heightfield away from the border row"
        );
        assert!(
            worst_border < 0.6,
            "8 cells depart {worst_border:.3} m from the heightfield on the border row"
        );
    }

    /// ADR-10707: inside a morph band [`rendered_height`] is the height of the morphed triangle
    /// that covers the point, found here by brute force over every triangle of the node, and
    /// never leaves the range of that triangle's three vertex heights. The fixture is the lane
    /// report's: `plain()`, camera (-150, -140), node level 0 x 2 z 0 of the 8-cell grid, whose
    /// samples at x -152.8..-152.6, z -159.7..-159.5 the old model drew 5.9 m against 0.5 m.
    #[test]
    fn rendered_height_reads_the_morphed_triangle_the_rasteriser_draws() {
        let map = plain();
        let mips = HeightMips::build(&map);
        let config = CdlodConfig::with_grid_size(8);
        let root = crate::gpu::full_detail_root_level(&map, &config);
        let pyramid = MinMaxPyramid::build(&map, root).expect("pyramid");
        let camera = [-150.0f32, -140.0];
        let selection = select_nodes(&map, &pyramid, &config, root, camera, None);
        let fixture = QuadNode { level: 0, x: 2, z: 0 };
        let draw = selection
            .nodes
            .iter()
            .find(|d| d.node == fixture)
            .copied()
            .expect("the fixture node is selected");
        assert!(draw.morph_end > draw.morph_start, "{draw:?}");
        let (min_x, min_z, size) = draw.node.world_rect(320.0, root);
        let (mut checked, mut moved) = (0u32, 0u32);
        for j in 0..40 {
            for i in 0..40 {
                let x = min_x + (i as f32 + 0.5) / 40.0 * size;
                let z = min_z + (j as f32 + 0.5) / 40.0 * size;
                let r = rendered_height(&map, &mips, &config, root, &draw, camera, x, z);
                // Every drawn triangle of the node that covers the point (brute force).
                let mut covering = Vec::new();
                for gz in 0..8 {
                    for gx in 0..8 {
                        for verts in cell_triangles(gx, gz) {
                            let tri = RenderedTriangle { verts, covers: true };
                            let ts = tri.morph_ts(&map, &config, root, &draw, camera);
                            let v = [0, 1, 2].map(|k| {
                                eval_node_vertex_filtered(
                                    &map, &mips, &config, draw.node, root, verts[k].0, verts[k].1, ts[k],
                                )
                            });
                            let inside = barycentrics(
                                [v[0][0], v[0][2]],
                                [v[1][0], v[1][2]],
                                [v[2][0], v[2][2]],
                                [x, z],
                            )
                            .is_some_and(|l| l.iter().all(|w| *w >= -COVER_EPS));
                            if inside {
                                covering.push((verts, v));
                            }
                        }
                    }
                }
                assert!(!covering.is_empty(), "no drawn triangle covers ({x}, {z})");
                checked += 1;
                let own = rendered_triangle(&map, &config, root, &draw, camera, x, z);
                assert!(own.covers, "({x}, {z}): {own:?}");
                // The point's own (unmorphed) cell draws none of the covering triangles.
                let own_cell = cell_triangles(
                    ((x - min_x) / (size / 8.0)).floor() as u32,
                    ((z - min_z) / (size / 8.0)).floor() as u32,
                );
                if !covering.iter().any(|(verts, _)| own_cell.contains(verts)) {
                    moved += 1;
                }
                let matches = covering.iter().any(|(_, v)| {
                    let h = barycentric_height(v[0], v[1], v[2], x, z);
                    let (lo, hi) = v.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), p| {
                        (lo.min(p[1]), hi.max(p[1]))
                    });
                    (h - r).abs() < 1e-4 && r >= lo - 1e-4 && r <= hi + 1e-4
                });
                assert!(matches, "({x}, {z}): drawn {r} on none of {covering:?}");
            }
        }
        eprintln!("{checked} points, {moved} covered by a neighbouring cell's morphed triangle");
        assert!(moved > 0, "the fixture exercises no morphed-away cell");
    }

    #[test]
    fn a_64_cell_grid_meets_6_cm_inside_200_m() {
        // 64 cells per node: 0.046 m (0.105 m before ADR-10707's morph fix). The round-2 target
        // (0.15 m, docs/evidence/terrain-look/round2/README.md) was read as needing 64 cells on
        // the old model; the 32-cell runtime grid meets it (0.131 m, the test above).
        let worst = worst_within_200_m(64);
        eprintln!("grid 64: worst drawn-vs-true error within 200 m {worst:.3} m");
        assert!(worst < 0.06, "64 cells: {worst:.3} m");
    }

    #[test]
    fn coarser_levels_depart_more_and_the_table_reports_it() {
        let map = plain();
        let mips = HeightMips::build(&map);
        let table = lod_height_error(&map, &mips, &CdlodConfig::default(), 6, 96, f32::INFINITY);
        for row in &table {
            eprintln!("{row:?}");
        }
        assert_eq!(table.len(), 7);
        assert!(table[0].max_m < 0.02, "leaf error {}", table[0].max_m);
        assert!(table[6].rms_m > table[2].rms_m);
        for row in &table {
            assert!(row.p99_m <= row.max_m && row.rms_m <= row.max_m);
        }
    }
}
