// SPDX-License-Identifier: MPL-2.0
//! Extended deterministic UV tools, inspection metrics and layout modes (ADR-14893):
//!
//! - Tile numbering (`1001 + u_tile + 10 * v_tile`), per-triangle stretch, exact 2D overlap area
//!   and bowtie vertex detection.
//! - Seam cutting, island sewing (similarity-aligned, anchor untouched), triangle region splitting,
//!   bowtie splitting and shortest 3D edge path discovery.
//! - Fast automatic unwrap delegating to [`regia_asset_pipeline::atlas::generate`], keep-seams
//!   island unwrapping, planar/box/cylinder projections with selection fit.
//! - Extended packing (`Repack`, `Fit`, `Stack`, keep-tile, 90-degree turns, optional mirroring
//!   with tangent-flip warning), pivot-aware transforms, anchor-aware align and edge-loop
//!   straightening.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};

use regia_asset_pipeline::atlas::{self, AtlasBackend, AtlasMesh, AtlasOptions};
use regia_core::glam::{DVec2, Vec2, Vec3};
use regia_core::math::det;
use regia_gen::MAX_VERTICES;
use regia_gen::edit::{self, Connectivity, EditMesh};

use super::ops::{
    self, align_min_area_box, channel_mut, channel_ref, find_islands, isolate_islands,
    pack_extents_into_bounds, point_in_tri_2d, project_chart_planar, remap_seams, select_target_islands,
    solve_chart_lscm, split_mesh_by_triangle_groups, tri_area_3d, tri_signed_uv_area, uv_near,
    weld_positions, welded_edge_representatives,
};
use super::{
    MAX_UV_MARGIN, ModelUvData, PackReport, UnwrapMethod, UnwrapReport, UvAlign, UvError, UvTransformOptions,
    UvView2D,
};

/// Quantization grid for UV point keys (matches `1e-5` weld tolerance).
const UV_QUANT: f64 = 1e5;

/// Deterministic outward nudge applied when cutting an island into multiple components so the
/// cut boundary is immediately distinct in UV space and cleanly reversible by sew.
const CUT_SEPARATION_UV: f64 = 0.005;

/// Small inward offset toward a triangle centroid when splitting bowtie vertices so split corners
/// no longer coincide at one UV point.
const BOWTIE_INSET_UV: f64 = 2e-4;

/// Welded 3D edge key `(min_w, max_w)`.
type WeldedEdge = (u32, u32);
/// Quantized UV point key `(round(u * 1e5), round(v * 1e5))`.
type UvKey = (i64, i64);
/// Seam edge match connecting two islands: `(anchor_uv_a, anchor_uv_b, mover_uv_a, mover_uv_b, mover_v_a, mover_v_b)`.
type SewEdgeMatch = ([f32; 2], [f32; 2], [f32; 2], [f32; 2], u32, u32);
/// Per-edge triangle incidence entry: `(tri_index, vert_at_lo, vert_at_hi)`.
type WeldedEdgeTri = (usize, u32, u32);

fn uv_key(uv: [f32; 2]) -> UvKey {
    (
        (f64::from(uv[0]) * UV_QUANT).round() as i64,
        (f64::from(uv[1]) * UV_QUANT).round() as i64,
    )
}

// ---------------------------------------------------------------------------------------------
// Tile numbering, stretch, overlap, bowties and full channel stats

/// Computes the 1001-based UV tile index (`1001 + u_tile + 10 * v_tile`) for non-negative tile
/// coordinates (negative tiles clamp to 0 along their axis).
#[must_use]
pub fn tile_index(u_tile: i32, v_tile: i32) -> u32 {
    let u = u_tile.max(0) as u32;
    let v = v_tile.max(0) as u32;
    1001u32.saturating_add(u).saturating_add(v.saturating_mul(10))
}

/// Returns the `(u_tile, v_tile)` grid coordinates containing `uv`.
#[must_use]
pub fn uv_tile_coords(uv: [f32; 2]) -> (i32, i32) {
    // Points sitting on the upper boundary 1.0 of tile 0 belong to tile 0 unless strictly above.
    let tile_axis = |c: f32| -> i32 {
        if c <= 0.0 {
            c.floor() as i32
        } else {
            let f = c.floor();
            if (c - f).abs() <= 1e-6 && f >= 1.0 {
                (f as i32) - 1
            } else {
                f as i32
            }
        }
    };
    (tile_axis(uv[0]), tile_axis(uv[1]))
}

/// Returns the tile index (`1001..`) containing `uv`.
#[must_use]
pub fn uv_tile_of(uv: [f32; 2]) -> u32 {
    let (u, v) = uv_tile_coords(uv);
    tile_index(u, v)
}

/// Collects the sorted list of unique tile indices touched by non-degenerate triangles in `uvs`.
#[must_use]
pub fn tiles_used(mesh: &EditMesh, uvs: &[[f32; 2]]) -> Vec<u32> {
    if uvs.len() != mesh.positions.len() {
        return Vec::new();
    }
    let mut set = BTreeSet::new();
    for tri in &mesh.triangles {
        let mut cu = 0.0f32;
        let mut cv = 0.0f32;
        for &vi in tri {
            let uv = uvs[vi as usize];
            cu += uv[0];
            cv += uv[1];
        }
        set.insert(uv_tile_of([cu / 3.0, cv / 3.0]));
    }
    set.into_iter().collect()
}

/// Per-triangle and aggregate UV stretch diagnostics.
///
/// Each triangle's stretch is `sqrt(area_uv / area_3d) / mesh_mean_ratio - 1.0`: negative values
/// indicate squashing (less UV area than average), positive values indicate stretching, and `0.0`
/// is even. Degenerate triangles (zero 3D area) carry `0.0` and are excluded from mean and max.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UvStretchStats {
    /// Signed normalized stretch per triangle (`-1.0..`, `0.0` = even).
    pub per_triangle: Vec<f32>,
    /// Mean absolute stretch deviation across non-degenerate triangles.
    pub mean_deviation: f32,
    /// Maximum absolute stretch deviation across non-degenerate triangles.
    pub max_deviation: f32,
}

/// Computes stretch statistics for `uvs` on `mesh`.
#[must_use]
pub fn compute_stretch_stats(mesh: &EditMesh, uvs: &[[f32; 2]]) -> UvStretchStats {
    let _span = tracing::debug_span!("regia_editor::uv_editor::stretch_stats").entered();
    let n_tris = mesh.triangles.len();
    if n_tris == 0 || uvs.len() != mesh.positions.len() {
        return UvStretchStats::default();
    }
    let mut ratios = Vec::with_capacity(n_tris);
    let mut sum_uv = 0.0f64;
    let mut sum_3d = 0.0f64;
    for tri in &mesh.triangles {
        let a3 = tri_area_3d(
            mesh.positions[tri[0] as usize],
            mesh.positions[tri[1] as usize],
            mesh.positions[tri[2] as usize],
        );
        let auv = tri_signed_uv_area(uvs[tri[0] as usize], uvs[tri[1] as usize], uvs[tri[2] as usize]).abs();
        if a3 > 1e-12 {
            sum_uv += auv;
            sum_3d += a3;
            ratios.push(Some((auv / a3).sqrt()));
        } else {
            ratios.push(None);
        }
    }
    let mean_ratio = if sum_3d > 1e-12 && sum_uv > 1e-18 {
        (sum_uv / sum_3d).sqrt()
    } else {
        return UvStretchStats {
            per_triangle: vec![0.0; n_tris],
            mean_deviation: 0.0,
            max_deviation: 0.0,
        };
    };
    let mut per_triangle = Vec::with_capacity(n_tris);
    let mut sum_abs = 0.0f64;
    let mut max_abs = 0.0f64;
    let mut valid = 0usize;
    for r in ratios {
        if let Some(val) = r {
            let dev = (val / mean_ratio) - 1.0;
            let abs = dev.abs();
            sum_abs += abs;
            max_abs = max_abs.max(abs);
            valid += 1;
            per_triangle.push(dev as f32);
        } else {
            per_triangle.push(0.0);
        }
    }
    UvStretchStats {
        per_triangle,
        mean_deviation: if valid > 0 {
            (sum_abs / valid as f64) as f32
        } else {
            0.0
        },
        max_deviation: max_abs as f32,
    }
}

/// Clip a 2D convex polygon `poly` against the half-plane on the left side of directed edge `a -> b`.
fn clip_poly_halfplane(poly: &[DVec2], a: DVec2, b: DVec2) -> Vec<DVec2> {
    if poly.is_empty() {
        return Vec::new();
    }
    let edge = b - a;
    let inside = |p: DVec2| edge.perp_dot(p - a) >= -1e-12;
    let mut out = Vec::with_capacity(poly.len() + 1);
    let mut prev = *poly.last().unwrap_or(&DVec2::ZERO);
    let mut prev_in = inside(prev);
    for &curr in poly {
        let curr_in = inside(curr);
        if curr_in {
            if !prev_in && let Some(hit) = intersect_segment_line(prev, curr, a, b) {
                out.push(hit);
            }
            out.push(curr);
        } else if prev_in && let Some(hit) = intersect_segment_line(prev, curr, a, b) {
            out.push(hit);
        }
        prev = curr;
        prev_in = curr_in;
    }
    out
}

fn intersect_segment_line(p0: DVec2, p1: DVec2, a: DVec2, b: DVec2) -> Option<DVec2> {
    let d = p1 - p0;
    let e = b - a;
    let denom = d.perp_dot(e);
    if denom.abs() <= 1e-18 {
        return None;
    }
    let t = (a - p0).perp_dot(e) / denom;
    Some(p0 + d * t.clamp(0.0, 1.0))
}

fn tri_intersection_area(t1: [DVec2; 3], t2: [DVec2; 3]) -> f64 {
    let orient = |t: [DVec2; 3]| -> [DVec2; 3] {
        if (t[1] - t[0]).perp_dot(t[2] - t[0]) < 0.0 {
            [t[0], t[2], t[1]]
        } else {
            t
        }
    };
    let a = orient(t1);
    let b = orient(t2);
    let mut poly = vec![b[0], b[1], b[2]];
    for k in 0..3 {
        poly = clip_poly_halfplane(&poly, a[k], a[(k + 1) % 3]);
        if poly.len() < 3 {
            return 0.0;
        }
    }
    let mut area2 = 0.0f64;
    for k in 0..poly.len() {
        let p = poly[k];
        let q = poly[(k + 1) % poly.len()];
        area2 += p.perp_dot(q);
    }
    0.5 * area2.abs()
}

/// UV triangle overlap diagnostics.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UvOverlapStats {
    /// Total pairwise UV triangle intersection area.
    pub overlap_area: f32,
    /// Triangle indices participating in at least one non-trivial overlap.
    pub overlapping_triangles: BTreeSet<u32>,
}

/// Detects overlapping UV triangles using a deterministic uniform spatial grid and exact 2D
/// Sutherland-Hodgman triangle clipping.
#[must_use]
pub fn compute_overlap_stats(mesh: &EditMesh, uvs: &[[f32; 2]]) -> UvOverlapStats {
    let _span = tracing::debug_span!("regia_editor::uv_editor::overlap_stats").entered();
    let n = mesh.triangles.len();
    if n < 2 || uvs.len() != mesh.positions.len() {
        return UvOverlapStats::default();
    }
    let mut tris: Vec<([DVec2; 3], [f64; 4], usize)> = Vec::with_capacity(n);
    let mut g_min = DVec2::splat(f64::INFINITY);
    let mut g_max = DVec2::splat(f64::NEG_INFINITY);
    for (idx, tri) in mesh.triangles.iter().enumerate() {
        let p = tri.map(|vi| {
            let uv = uvs[vi as usize];
            DVec2::new(f64::from(uv[0]), f64::from(uv[1]))
        });
        let area = 0.5 * (p[1] - p[0]).perp_dot(p[2] - p[0]).abs();
        if area <= 1e-11 {
            continue;
        }
        let min_x = p[0].x.min(p[1].x).min(p[2].x);
        let min_y = p[0].y.min(p[1].y).min(p[2].y);
        let max_x = p[0].x.max(p[1].x).max(p[2].x);
        let max_y = p[0].y.max(p[1].y).max(p[2].y);
        g_min.x = g_min.x.min(min_x);
        g_min.y = g_min.y.min(min_y);
        g_max.x = g_max.x.max(max_x);
        g_max.y = g_max.y.max(max_y);
        tris.push((p, [min_x, min_y, max_x, max_y], idx));
    }
    if tris.len() < 2 {
        return UvOverlapStats::default();
    }
    let grid_dim = ((tris.len() as f64).sqrt().ceil() as i32).clamp(4, 64);
    let span_x = (g_max.x - g_min.x).max(1e-6);
    let span_y = (g_max.y - g_min.y).max(1e-6);
    let cell_of = |x: f64, y: f64| -> (i32, i32) {
        let cx = (((x - g_min.x) / span_x) * f64::from(grid_dim))
            .floor()
            .clamp(0.0, f64::from(grid_dim - 1)) as i32;
        let cy = (((y - g_min.y) / span_y) * f64::from(grid_dim))
            .floor()
            .clamp(0.0, f64::from(grid_dim - 1)) as i32;
        (cx, cy)
    };
    let mut cells: BTreeMap<(i32, i32), Vec<usize>> = BTreeMap::new();
    for (slot, &(_, bb, _)) in tris.iter().enumerate() {
        let (x0, y0) = cell_of(bb[0], bb[1]);
        let (x1, y1) = cell_of(bb[2], bb[3]);
        for cy in y0..=y1 {
            for cx in x0..=x1 {
                cells.entry((cx, cy)).or_default().push(slot);
            }
        }
    }
    let mut tested: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut overlap_area = 0.0f64;
    let mut overlapping = BTreeSet::new();
    for list in cells.values() {
        for i in 0..list.len() {
            let sa = list[i];
            let (pa, bba, ta) = tris[sa];
            for &sb in &list[(i + 1)..] {
                let pair = (sa.min(sb), sa.max(sb));
                if !tested.insert(pair) {
                    continue;
                }
                let (pb, bbb, tb) = tris[sb];
                if bba[2] <= bbb[0] + 1e-9
                    || bbb[2] <= bba[0] + 1e-9
                    || bba[3] <= bbb[1] + 1e-9
                    || bbb[3] <= bba[1] + 1e-9
                {
                    continue;
                }
                let area = tri_intersection_area(pa, pb);
                if area > 1e-8 {
                    overlap_area += area;
                    overlapping.insert(ta as u32);
                    overlapping.insert(tb as u32);
                }
            }
        }
    }
    UvOverlapStats {
        overlap_area: overlap_area as f32,
        overlapping_triangles: overlapping,
    }
}

/// Finds bowtie vertices in `uvs`: vertices whose incident triangles touching the same UV point
/// split into two or more UV-edge-disconnected fans. Returns sorted canonical vertex indices.
#[must_use]
pub fn find_bowtie_vertices(mesh: &EditMesh, uvs: &[[f32; 2]]) -> Vec<u32> {
    if mesh.triangles.is_empty() || uvs.len() != mesh.positions.len() {
        return Vec::new();
    }
    // Group all corners sharing a UV point key `(u_q, v_q)` (whether same or welded vertex index).
    let mut tris_at_uv: BTreeMap<UvKey, Vec<(usize, u32)>> = BTreeMap::new();
    for (t, tri) in mesh.triangles.iter().enumerate() {
        for &vi in tri {
            let key = uv_key(uvs[vi as usize]);
            tris_at_uv.entry(key).or_default().push((t, vi));
        }
    }
    // Build UV-edge adjacency between triangles (triangles sharing a UV edge of matching UV keys).
    let mut uv_edge_tris: BTreeMap<(UvKey, UvKey), Vec<usize>> = BTreeMap::new();
    for (t, tri) in mesh.triangles.iter().enumerate() {
        for k in 0..3 {
            let ka = uv_key(uvs[tri[k] as usize]);
            let kb = uv_key(uvs[tri[(k + 1) % 3] as usize]);
            if ka == kb {
                continue;
            }
            let ekey = if ka < kb { (ka, kb) } else { (kb, ka) };
            uv_edge_tris.entry(ekey).or_default().push(t);
        }
    }
    let mut tri_adj: Vec<Vec<usize>> = vec![Vec::new(); mesh.triangles.len()];
    for list in uv_edge_tris.values() {
        for i in 0..list.len() {
            for &tj in &list[(i + 1)..] {
                let ti = list[i];
                if ti != tj {
                    tri_adj[ti].push(tj);
                    tri_adj[tj].push(ti);
                }
            }
        }
    }
    let mut bowties = BTreeSet::new();
    for corners in tris_at_uv.values() {
        if corners.len() < 2 {
            continue;
        }
        let tri_set: BTreeSet<usize> = corners.iter().map(|&(t, _)| t).collect();
        if tri_set.len() < 2 {
            continue;
        }
        // Count UV-edge-connected triangle fans restricted to triangles touching this UV point.
        let mut visited: BTreeSet<usize> = BTreeSet::new();
        let mut fans = 0usize;
        for &seed in &tri_set {
            if !visited.insert(seed) {
                continue;
            }
            fans += 1;
            let mut q = VecDeque::from([seed]);
            while let Some(t) = q.pop_front() {
                for &nb in &tri_adj[t] {
                    if tri_set.contains(&nb) && visited.insert(nb) {
                        q.push_back(nb);
                    }
                }
            }
        }
        if fans >= 2
            && let Some(&(_, rep_v)) = corners.iter().min_by_key(|&&(_, v)| v)
        {
            bowties.insert(rep_v);
        }
    }
    bowties.into_iter().collect()
}

/// Complete channel diagnostics returned by `editor.uv_stats` and cached by the 2D panel.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UvChannelStats {
    /// Connected UV island count.
    pub island_count: usize,
    /// Total pairwise UV overlap area.
    pub overlap_area: f32,
    /// Number of triangles participating in a UV overlap.
    pub overlapping_triangles: usize,
    /// Mean absolute normalized stretch deviation across non-degenerate triangles.
    pub mean_stretch: f32,
    /// Maximum absolute normalized stretch deviation across non-degenerate triangles.
    pub max_stretch: f32,
    /// Unique 1001-based UV tiles touched by triangles.
    pub tiles_used: Vec<u32>,
    /// Number of bowtie vertices in the channel.
    pub bowtie_count: usize,
    /// Number of negatively-wound (flipped) triangles.
    pub flipped_triangles: usize,
    /// Mean texel density (1024 px reference).
    pub mean_texel_density: f32,
}

/// Computes full UV diagnostics for `uvs` on `mesh`.
#[must_use]
pub fn compute_channel_stats(mesh: &EditMesh, uvs: &[[f32; 2]]) -> UvChannelStats {
    let summary = ops::channel_summary(mesh, uvs, 0);
    let stretch = compute_stretch_stats(mesh, uvs);
    let overlap = compute_overlap_stats(mesh, uvs);
    let bowties = find_bowtie_vertices(mesh, uvs);
    UvChannelStats {
        island_count: summary.islands,
        overlap_area: overlap.overlap_area,
        overlapping_triangles: overlap.overlapping_triangles.len(),
        mean_stretch: stretch.mean_deviation,
        max_stretch: stretch.max_deviation,
        tiles_used: tiles_used(mesh, uvs),
        bowtie_count: bowties.len(),
        flipped_triangles: summary.flipped_triangles,
        mean_texel_density: summary.mean_texel_density,
    }
}

// ---------------------------------------------------------------------------------------------
// Shortest edge path (click-click seam selection)

#[derive(Clone, Copy, Debug)]
struct PathNode {
    cost: f64,
    welded: u32,
}

impl PartialEq for PathNode {
    fn eq(&self, other: &Self) -> bool {
        self.cost.to_bits() == other.cost.to_bits() && self.welded == other.welded
    }
}

impl Eq for PathNode {}

impl PartialOrd for PathNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PathNode {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .cost
            .total_cmp(&self.cost)
            .then_with(|| other.welded.cmp(&self.welded))
    }
}

/// Computes the deterministic shortest 3D edge path between vertices `start` and `end` (weighted
/// by Euclidean edge length, tie-broken by welded vertex id).
///
/// # Errors
///
/// [`super::codes::BAD_SELECTION`] when `start` or `end` is out of range or disconnected.
pub fn shortest_edge_path(
    mesh: &EditMesh,
    conn: &Connectivity,
    start: u32,
    end: u32,
) -> Result<Vec<(u32, u32)>, UvError> {
    let n = mesh.positions.len();
    if start as usize >= n || end as usize >= n {
        return Err(UvError::bad_selection(format!(
            "path endpoints ({start}, {end}) out of range (0..{n})"
        )));
    }
    let w_start = conn.welded[start as usize];
    let w_end = conn.welded[end as usize];
    if w_start == w_end {
        return Ok(Vec::new());
    }
    let reps = welded_edge_representatives(mesh, conn);
    let mut adj: BTreeMap<u32, Vec<(u32, f64)>> = BTreeMap::new();
    for (&(wa, wb), &(va, vb)) in &reps {
        let pa = Vec3::from_array(mesh.positions[va as usize]).as_dvec3();
        let pb = Vec3::from_array(mesh.positions[vb as usize]).as_dvec3();
        let len = (pb - pa).length().max(1e-9);
        adj.entry(wa).or_default().push((wb, len));
        adj.entry(wb).or_default().push((wa, len));
    }
    let mut dist: BTreeMap<u32, f64> = BTreeMap::new();
    let mut prev: BTreeMap<u32, u32> = BTreeMap::new();
    let mut heap = BinaryHeap::new();
    dist.insert(w_start, 0.0);
    heap.push(PathNode {
        cost: 0.0,
        welded: w_start,
    });
    while let Some(PathNode { cost, welded: u }) = heap.pop() {
        if u == w_end {
            break;
        }
        if cost > dist.get(&u).copied().unwrap_or(f64::INFINITY) + 1e-12 {
            continue;
        }
        if let Some(neighbors) = adj.get(&u) {
            for &(v, w) in neighbors {
                let nc = cost + w;
                if nc + 1e-12 < dist.get(&v).copied().unwrap_or(f64::INFINITY) {
                    dist.insert(v, nc);
                    prev.insert(v, u);
                    heap.push(PathNode { cost: nc, welded: v });
                }
            }
        }
    }
    if !prev.contains_key(&w_end) {
        return Err(UvError::bad_selection(format!(
            "no edge path connects vertices {start} and {end}"
        )));
    }
    let mut path_edges = Vec::new();
    let mut cur = w_end;
    while cur != w_start {
        let p = prev[&cur];
        let key = (p.min(cur), p.max(cur));
        if let Some(&canon) = reps.get(&key) {
            path_edges.push(canon);
        }
        cur = p;
    }
    path_edges.reverse();
    Ok(path_edges)
}

// ---------------------------------------------------------------------------------------------
// Cut seams, Sew seams, Split triangles and Split bowties

fn welded_edge_triangles(mesh: &EditMesh, welded: &[u32]) -> BTreeMap<WeldedEdge, Vec<WeldedEdgeTri>> {
    let mut map: BTreeMap<WeldedEdge, Vec<WeldedEdgeTri>> = BTreeMap::new();
    for (t, tri) in mesh.triangles.iter().enumerate() {
        for k in 0..3 {
            let va = tri[k];
            let vb = tri[(k + 1) % 3];
            let wa = welded[va as usize];
            let wb = welded[vb as usize];
            if wa == wb {
                continue;
            }
            if wa < wb {
                map.entry((wa, wb)).or_default().push((t, va, vb));
            } else {
                map.entry((wb, wa)).or_default().push((t, vb, va));
            }
        }
    }
    map
}

/// Cuts along `edges` in `channel`: records canonical seam edges, splits UV vertices across any
/// newly separated island components (keeping the largest component's UVs bit-identical and
/// shifting smaller separated components by a small deterministic offset), and returns the new
/// island count.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::LIMIT_REACHED`].
pub fn run_cut_seams(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    edges: &[(u32, u32)],
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::cut_seams").entered();
    if edges.is_empty() {
        return Err(UvError::bad_selection("no edges provided to cut"));
    }
    let uvs = channel_ref(mesh, uv_data, channel)?;
    let conn = edit::connectivity(mesh).map_err(|e| UvError::invalid_input(e.to_string()))?;
    let canonical = ops::canonicalize_edges(mesh, &conn, edges)?;
    let welded = weld_positions(&mesh.positions);
    let mut cut_welded: BTreeSet<WeldedEdge> = BTreeSet::new();
    for &(a, b) in &canonical {
        let wa = welded[a as usize];
        let wb = welded[b as usize];
        if wa != wb {
            cut_welded.insert((wa.min(wb), wa.max(wb)));
        }
    }

    // Build UV adjacency omitting every edge being cut.
    let edge_tris = welded_edge_triangles(mesh, &welded);
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); mesh.triangles.len()];
    for (wkey, uses) in &edge_tris {
        if cut_welded.contains(wkey) {
            continue;
        }
        for i in 0..uses.len() {
            let (ti, va, vb) = uses[i];
            let (ua, ub) = (uvs[va as usize], uvs[vb as usize]);
            for &(tj, vc, vd) in &uses[(i + 1)..] {
                if ti != tj && uv_near(ua, uvs[vc as usize]) && uv_near(ub, uvs[vd as usize]) {
                    adj[ti].push(tj);
                    adj[tj].push(ti);
                }
            }
        }
    }
    let old_islands = find_islands(mesh, uvs);
    let mut group_of_tri = vec![0usize; mesh.triangles.len()];
    // Track `(group_id, parent_island_id, sub_components_in_parent)` to shift only smaller cut pieces.
    let mut next_group = 0usize;
    let mut parent_subgroups: Vec<Vec<(usize, Vec<usize>)>> = Vec::with_capacity(old_islands.len());

    let mut visited = vec![false; mesh.triangles.len()];
    for isl in &old_islands {
        let mut subgroups = Vec::new();
        for &t_u32 in &isl.triangles {
            let seed = t_u32 as usize;
            if visited[seed] {
                continue;
            }
            visited[seed] = true;
            let gid = next_group;
            next_group += 1;
            let mut q = VecDeque::from([seed]);
            let mut tris = Vec::new();
            while let Some(t) = q.pop_front() {
                group_of_tri[t] = gid;
                tris.push(t);
                for &nb in &adj[t] {
                    if !visited[nb] {
                        visited[nb] = true;
                        q.push_back(nb);
                    }
                }
            }
            tris.sort_unstable();
            subgroups.push((gid, tris));
        }
        parent_subgroups.push(subgroups);
    }

    let mut uv_with_seams = uv_data.clone();
    uv_with_seams.seams.extend(canonical);
    let (mut next_mesh, mut next_uv) = split_mesh_by_triangle_groups(mesh, &uv_with_seams, &group_of_tri)?;

    // For every parent island that split into >= 2 components, keep the largest component's UVs
    // bit-identical and shift each smaller component slightly outward so `find_islands` sees it.
    {
        let next_tris = next_mesh.triangles.clone();
        let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
        for subgroups in &parent_subgroups {
            if subgroups.len() < 2 {
                continue;
            }
            // Pick largest subgroup (by UV area, then triangle count, then lowest tri index) as anchor.
            let mut metrics: Vec<(usize, f64, DVec2)> = Vec::with_capacity(subgroups.len());
            for (idx, (_, tris)) in subgroups.iter().enumerate() {
                let mut area = 0.0f64;
                let mut sum = DVec2::ZERO;
                let mut cnt = 0usize;
                for &t in tris {
                    let tri = next_tris[t];
                    let a = target[tri[0] as usize];
                    let b = target[tri[1] as usize];
                    let c = target[tri[2] as usize];
                    area += tri_signed_uv_area(a, b, c).abs();
                    for uv in [a, b, c] {
                        sum += DVec2::new(f64::from(uv[0]), f64::from(uv[1]));
                        cnt += 1;
                    }
                }
                let center = if cnt > 0 { sum / cnt as f64 } else { DVec2::ZERO };
                metrics.push((idx, area, center));
            }
            let anchor_pos = metrics
                .iter()
                .max_by(|a, b| {
                    a.1.total_cmp(&b.1)
                        .then_with(|| subgroups[a.0].1.len().cmp(&subgroups[b.0].1.len()))
                        .then_with(|| subgroups[b.0].1[0].cmp(&subgroups[a.0].1[0]))
                })
                .map_or(0, |m| m.0);
            let anchor_center = metrics[anchor_pos].2;
            for (slot, (_, tris)) in subgroups.iter().enumerate() {
                if slot == anchor_pos {
                    continue;
                }
                let dir = metrics[slot].2 - anchor_center;
                let shift = if dir.length_squared() > 1e-12 {
                    dir.normalize() * CUT_SEPARATION_UV
                } else {
                    DVec2::new(CUT_SEPARATION_UV * (slot as f64), 0.0)
                };
                let mut verts = BTreeSet::new();
                for &t in tris {
                    verts.extend(next_tris[t]);
                }
                for v in verts {
                    target[v as usize][0] = (f64::from(target[v as usize][0]) + shift.x) as f32;
                    target[v as usize][1] = (f64::from(target[v as usize][1]) + shift.y) as f32;
                }
            }
        }
    }

    let final_islands = find_islands(&next_mesh, channel_ref(&next_mesh, &next_uv, channel)?).len();
    Ok((next_mesh, next_uv, final_islands))
}

/// Report returned by [`run_sew_seams`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SewReport {
    /// Number of split UV seam edges sewn together.
    pub sewn_edges: usize,
    /// Island count before sewing.
    pub islands_before: usize,
    /// Island count after sewing.
    pub islands_after: usize,
    /// Warnings for border, non-manifold or already-joined edges.
    pub warnings: Vec<String>,
}

/// Fits a 2D similarity transform `(scale, cos, sin, tx, ty)` mapping `src` points to `dst` points
/// (uniform scale + rotation + translation), snapping near-identity scale/rotation to exact unity.
fn fit_similarity_2d(pairs: &[(DVec2, DVec2)]) -> (f64, f64, f64, f64, f64) {
    if pairs.is_empty() {
        return (1.0, 1.0, 0.0, 0.0, 0.0);
    }
    let n = pairs.len() as f64;
    let src_mean = pairs.iter().map(|&(s, _)| s).sum::<DVec2>() / n;
    let dst_mean = pairs.iter().map(|&(_, d)| d).sum::<DVec2>() / n;
    let mut num_c = 0.0f64;
    let mut num_s = 0.0f64;
    let mut denom = 0.0f64;
    for &(s, d) in pairs {
        let ps = s - src_mean;
        let pd = d - dst_mean;
        num_c += ps.x * pd.x + ps.y * pd.y;
        num_s += ps.x * pd.y - ps.y * pd.x;
        denom += ps.length_squared();
    }
    if denom <= 1e-18 {
        let t = dst_mean - src_mean;
        return (1.0, 1.0, 0.0, t.x, t.y);
    }
    let a = num_c / denom;
    let b = num_s / denom;
    let scale = (a * a + b * b).sqrt();
    if scale <= 1e-9 {
        let t = dst_mean - src_mean;
        return (1.0, 1.0, 0.0, t.x, t.y);
    }
    let mut cos_a = a / scale;
    let mut sin_a = b / scale;
    let mut final_scale = scale;
    if (final_scale - 1.0).abs() < 1e-5 && (cos_a - 1.0).abs() < 1e-5 && sin_a.abs() < 1e-5 {
        final_scale = 1.0;
        cos_a = 1.0;
        sin_a = 0.0;
    }
    let rot_src = DVec2::new(
        final_scale * (cos_a * src_mean.x - sin_a * src_mean.y),
        final_scale * (sin_a * src_mean.x + cos_a * src_mean.y),
    );
    let t = dst_mean - rot_src;
    (final_scale, cos_a, sin_a, t.x, t.y)
}

/// Sews split UV edges in `channel`.
///
/// When sewing joins two distinct islands, the smaller island is moved, rotated and uniformly
/// scaled to meet the larger anchor island, then the sewn edge's UV coordinates merge to the
/// anchor's exact coordinates (leaving the anchor island and every untouched island bit-identical).
/// Border, non-manifold and already-joined edges report a warning and leave the mesh untouched.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::LIMIT_REACHED`].
pub fn run_sew_seams(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    edges: &[(u32, u32)],
) -> Result<(EditMesh, ModelUvData, SewReport), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::sew_seams").entered();
    if edges.is_empty() {
        return Err(UvError::bad_selection("no edges provided to sew"));
    }
    let uvs_initial = channel_ref(mesh, uv_data, channel)?;
    let conn = edit::connectivity(mesh).map_err(|e| UvError::invalid_input(e.to_string()))?;
    let canonical = ops::canonicalize_edges(mesh, &conn, edges)?;
    let welded = weld_positions(&mesh.positions);
    let islands_before_list = find_islands(mesh, uvs_initial);
    let islands_before = islands_before_list.len();
    let mut tri_to_island = vec![0usize; mesh.triangles.len()];
    for isl in &islands_before_list {
        for &t in &isl.triangles {
            tri_to_island[t as usize] = isl.id;
        }
    }

    type SeamEdgeEntry = (WeldedEdge, (u32, u32), WeldedEdgeTri, WeldedEdgeTri);
    let edge_tris = welded_edge_triangles(mesh, &welded);
    let mut warnings = Vec::new();
    let mut cross_island: BTreeMap<(usize, usize), Vec<SeamEdgeEntry>> = BTreeMap::new();
    let mut same_island: Vec<SeamEdgeEntry> = Vec::new();

    for &(a, b) in &canonical {
        let wa = welded[a as usize];
        let wb = welded[b as usize];
        let wkey = (wa.min(wb), wa.max(wb));
        let Some(uses) = edge_tris.get(&wkey) else {
            warnings.push(format!("edge [{a}, {b}] has no incident triangles"));
            continue;
        };
        if uses.len() < 2 {
            warnings.push(format!("no edge to sew: [{a}, {b}] is a mesh border edge"));
            continue;
        }
        if uses.len() > 2 {
            warnings.push(format!("non-manifold edge [{a}, {b}] cannot be sewn"));
            continue;
        }
        let u0 = uses[0];
        let u1 = uses[1];
        if uv_near(uvs_initial[u0.1 as usize], uvs_initial[u1.1 as usize])
            && uv_near(uvs_initial[u0.2 as usize], uvs_initial[u1.2 as usize])
        {
            warnings.push(format!("no edge to sew: [{a}, {b}] is already joined"));
            continue;
        }
        let i0 = tri_to_island[u0.0];
        let i1 = tri_to_island[u1.0];
        if i0 == i1 {
            same_island.push((wkey, (a, b), u0, u1));
        } else {
            // Larger island is anchor (area_uv, then triangle count, then lower id).
            let i0_larger = islands_before_list[i0]
                .area_uv
                .total_cmp(&islands_before_list[i1].area_uv)
                .then_with(|| {
                    islands_before_list[i0]
                        .triangles
                        .len()
                        .cmp(&islands_before_list[i1].triangles.len())
                })
                .then_with(|| i1.cmp(&i0))
                .is_ge();
            let (anchor_id, mover_id, anchor_use, mover_use) = if i0_larger {
                (i0, i1, u0, u1)
            } else {
                (i1, i0, u1, u0)
            };
            cross_island.entry((anchor_id, mover_id)).or_default().push((
                wkey,
                (a, b),
                anchor_use,
                mover_use,
            ));
        }
    }

    let sewn_edges = same_island.len() + cross_island.values().map(Vec::len).sum::<usize>();
    if sewn_edges == 0 {
        return Ok((
            mesh.clone(),
            uv_data.clone(),
            SewReport {
                sewn_edges: 0,
                islands_before,
                islands_after: islands_before,
                warnings,
            },
        ));
    }

    let mut next_mesh = mesh.clone();
    let mut next_uv = uv_data.clone();
    let mut sewn_welded: BTreeSet<WeldedEdge> = BTreeSet::new();

    // Process cross-island sews: transform each mover island onto its anchor island.
    let mut moved_islands: BTreeSet<usize> = BTreeSet::new();
    for ((anchor_id, mover_id), edge_list) in &cross_island {
        if moved_islands.contains(mover_id) {
            // Secondary sew on an already-moved island merges directly at the seam vertices.
            let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
            for &(wkey, _, anchor_use, mover_use) in edge_list {
                target[mover_use.1 as usize] = target[anchor_use.1 as usize];
                target[mover_use.2 as usize] = target[anchor_use.2 as usize];
                sewn_welded.insert(wkey);
            }
            continue;
        }
        moved_islands.insert(*mover_id);
        let cur_uvs = channel_ref(&next_mesh, &next_uv, channel)?;
        let mut matches: Vec<SewEdgeMatch> = Vec::with_capacity(edge_list.len());
        let mut pairs: Vec<(DVec2, DVec2)> = Vec::with_capacity(edge_list.len() * 2);
        for &(wkey, _, anchor_use, mover_use) in edge_list {
            let aa = cur_uvs[anchor_use.1 as usize];
            let ab = cur_uvs[anchor_use.2 as usize];
            let ma = cur_uvs[mover_use.1 as usize];
            let mb = cur_uvs[mover_use.2 as usize];
            matches.push((aa, ab, ma, mb, mover_use.1, mover_use.2));
            pairs.push((
                DVec2::new(f64::from(ma[0]), f64::from(ma[1])),
                DVec2::new(f64::from(aa[0]), f64::from(aa[1])),
            ));
            pairs.push((
                DVec2::new(f64::from(mb[0]), f64::from(mb[1])),
                DVec2::new(f64::from(ab[0]), f64::from(ab[1])),
            ));
            sewn_welded.insert(wkey);
        }
        let (scale, cos_a, sin_a, tx, ty) = fit_similarity_2d(&pairs);
        // Only vertices exclusive to `mover_id` are moved; `anchor_id` and every other island stay untouched.
        let anchor_verts: BTreeSet<u32> = islands_before_list[*anchor_id].vertices.iter().copied().collect();
        let mover_verts: Vec<u32> = islands_before_list[*mover_id]
            .vertices
            .iter()
            .copied()
            .filter(|v| !anchor_verts.contains(v))
            .collect();
        let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
        for vi in mover_verts {
            let uv = target[vi as usize];
            let x = f64::from(uv[0]);
            let y = f64::from(uv[1]);
            let nx = scale * (cos_a * x - sin_a * y) + tx;
            let ny = scale * (sin_a * x + cos_a * y) + ty;
            target[vi as usize] = [nx as f32, ny as f32];
        }
        // Snap sewn seam vertices to the anchor's exact bits so the two islands merge cleanly.
        for &(aa, ab, _, _, mva, mvb) in &matches {
            target[mva as usize] = aa;
            target[mvb as usize] = ab;
        }
    }

    // Process within-island sews (closing an internal slit): merge each seam pair to its midpoint.
    if !same_island.is_empty() {
        let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
        for &(wkey, _, u0, u1) in &same_island {
            let mid_a = [
                0.5 * (target[u0.1 as usize][0] + target[u1.1 as usize][0]),
                0.5 * (target[u0.1 as usize][1] + target[u1.1 as usize][1]),
            ];
            let mid_b = [
                0.5 * (target[u0.2 as usize][0] + target[u1.2 as usize][0]),
                0.5 * (target[u0.2 as usize][1] + target[u1.2 as usize][1]),
            ];
            target[u0.1 as usize] = mid_a;
            target[u1.1 as usize] = mid_a;
            target[u0.2 as usize] = mid_b;
            target[u1.2 as usize] = mid_b;
            sewn_welded.insert(wkey);
        }
    }

    // Remove sewn edges from the document's marked seam set.
    next_uv.seams.retain(|&(a, b)| {
        let wa = welded[a as usize];
        let wb = welded[b as usize];
        !sewn_welded.contains(&(wa.min(wb), wa.max(wb)))
    });

    let islands_after = find_islands(&next_mesh, channel_ref(&next_mesh, &next_uv, channel)?).len();
    Ok((
        next_mesh,
        next_uv,
        SewReport {
            sewn_edges,
            islands_before,
            islands_after,
            warnings,
        },
    ))
}

/// Splits `triangles` out into their own island(s) by duplicating boundary vertices across all
/// channels and shifting the split-out region by a small deterministic offset.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::LIMIT_REACHED`].
pub fn run_split_triangles(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    triangles: &[u32],
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::split_triangles").entered();
    let _ = channel_ref(mesh, uv_data, channel)?;
    if triangles.is_empty() {
        return Err(UvError::bad_selection("no triangles provided to split"));
    }
    let n_tris = mesh.triangles.len();
    let mut group_of_tri = vec![0usize; n_tris];
    for &t in triangles {
        if t as usize >= n_tris {
            return Err(UvError::bad_selection(format!(
                "triangle {t} is out of range (0..{n_tris})"
            )));
        }
        group_of_tri[t as usize] = 1;
    }
    let (mut next_mesh, mut next_uv) = split_mesh_by_triangle_groups(mesh, uv_data, &group_of_tri)?;
    let mut split_verts = BTreeSet::new();
    for (t, tri) in next_mesh.triangles.iter().enumerate() {
        if group_of_tri[t] == 1 {
            split_verts.extend(tri.iter().copied());
        }
    }
    {
        let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
        for v in split_verts {
            target[v as usize][0] += CUT_SEPARATION_UV as f32;
        }
    }
    let conn = edit::connectivity(&next_mesh).map_err(|e| UvError::invalid_input(e.to_string()))?;
    let detected =
        ops::compute_seams_from_islands(&next_mesh, &conn, channel_ref(&next_mesh, &next_uv, channel)?);
    next_uv.seams.extend(detected);
    let islands = find_islands(&next_mesh, channel_ref(&next_mesh, &next_uv, channel)?).len();
    Ok((next_mesh, next_uv, islands))
}

/// Splits every bowtie vertex within `requested_islands` (all islands when `None`) by duplicating
/// each bowtie vertex once per UV-edge-connected triangle fan across every UV channel and
/// offsetting secondary fan corners slightly toward their triangle centroids. Returns the number
/// of bowtie vertices resolved.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::LIMIT_REACHED`].
pub fn run_split_bowties(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    requested_islands: Option<&[usize]>,
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::split_bowties").entered();
    let uvs = channel_ref(mesh, uv_data, channel)?;
    let islands = find_islands(mesh, uvs);
    let target_ids = select_target_islands(&islands, requested_islands)?;
    let target_tris: BTreeSet<usize> = target_ids
        .iter()
        .flat_map(|&id| islands[id].triangles.iter().map(|&t| t as usize))
        .collect();

    // Group target-triangle corners by quantized UV coordinate.
    let mut uv_corners: BTreeMap<UvKey, Vec<(usize, usize, u32)>> = BTreeMap::new();
    for &t in &target_tris {
        let tri = mesh.triangles[t];
        for (k, &vi) in tri.iter().enumerate() {
            uv_corners
                .entry(uv_key(uvs[vi as usize]))
                .or_default()
                .push((t, k, vi));
        }
    }
    // Build UV-edge adjacency inside `target_tris`.
    let mut uv_edge_tris: BTreeMap<(UvKey, UvKey), Vec<usize>> = BTreeMap::new();
    for &t in &target_tris {
        let tri = mesh.triangles[t];
        for k in 0..3 {
            let ka = uv_key(uvs[tri[k] as usize]);
            let kb = uv_key(uvs[tri[(k + 1) % 3] as usize]);
            if ka == kb {
                continue;
            }
            let ekey = if ka < kb { (ka, kb) } else { (kb, ka) };
            uv_edge_tris.entry(ekey).or_default().push(t);
        }
    }
    let mut tri_adj: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for list in uv_edge_tris.values() {
        for i in 0..list.len() {
            for &tj in &list[(i + 1)..] {
                let ti = list[i];
                if ti != tj {
                    tri_adj.entry(ti).or_default().push(tj);
                    tri_adj.entry(tj).or_default().push(ti);
                }
            }
        }
    }

    let mut next_mesh = mesh.clone();
    let mut next_uv = uv_data.clone();
    let has_uv0 = !next_mesh.uvs.is_empty();
    let mut resolved = 0usize;

    for corners in uv_corners.values() {
        let tri_set: BTreeSet<usize> = corners.iter().map(|&(t, _, _)| t).collect();
        if tri_set.len() < 2 {
            continue;
        }
        let mut visited: BTreeSet<usize> = BTreeSet::new();
        let mut fans: Vec<Vec<usize>> = Vec::new();
        for &seed in &tri_set {
            if !visited.insert(seed) {
                continue;
            }
            let mut fan = Vec::new();
            let mut q = VecDeque::from([seed]);
            while let Some(t) = q.pop_front() {
                fan.push(t);
                if let Some(nbs) = tri_adj.get(&t) {
                    for &nb in nbs {
                        if tri_set.contains(&nb) && visited.insert(nb) {
                            q.push_back(nb);
                        }
                    }
                }
            }
            fan.sort_unstable();
            fans.push(fan);
        }
        if fans.len() < 2 {
            continue;
        }
        resolved += 1;
        // Keep fan 0 on its original vertex; duplicate a dedicated vertex per secondary fan.
        for fan in &fans[1..] {
            // Compute average UV centroid of this fan so we offset slightly into the fan interior.
            let mut fan_center = DVec2::ZERO;
            let mut fan_cnt = 0usize;
            for &t in fan {
                let tri = next_mesh.triangles[t];
                for &vi in &tri {
                    let uv = channel_ref(&next_mesh, &next_uv, channel)?[vi as usize];
                    fan_center += DVec2::new(f64::from(uv[0]), f64::from(uv[1]));
                    fan_cnt += 1;
                }
            }
            if fan_cnt > 0 {
                fan_center /= fan_cnt as f64;
            }
            let mut per_source_dup: BTreeMap<u32, u32> = BTreeMap::new();
            for &(t, k, old_v) in corners {
                if !fan.contains(&t) {
                    continue;
                }
                let dup_v = if let Some(&existing) = per_source_dup.get(&old_v) {
                    existing
                } else {
                    let idx = next_mesh.positions.len();
                    if idx >= MAX_VERTICES {
                        return Err(UvError::limit_reached(format!(
                            "splitting bowtie vertices would exceed {MAX_VERTICES} vertices"
                        )));
                    }
                    let pos = next_mesh.positions[old_v as usize];
                    next_mesh.positions.push(pos);
                    if has_uv0 {
                        let uv0 = next_mesh.uvs[old_v as usize];
                        next_mesh.uvs.push(uv0);
                    }
                    for ch in &mut next_uv.extra_channels {
                        let uv = ch[old_v as usize];
                        ch.push(uv);
                    }
                    let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
                    let cur = DVec2::new(f64::from(target[idx][0]), f64::from(target[idx][1]));
                    let dir = fan_center - cur;
                    let delta = if dir.length_squared() > 1e-12 {
                        dir.normalize() * BOWTIE_INSET_UV
                    } else {
                        DVec2::new(BOWTIE_INSET_UV, BOWTIE_INSET_UV)
                    };
                    target[idx] = [(cur.x + delta.x) as f32, (cur.y + delta.y) as f32];
                    let id = idx as u32;
                    per_source_dup.insert(old_v, id);
                    id
                };
                next_mesh.triangles[t][k] = dup_v;
            }
        }
    }

    next_uv.seams = remap_seams(mesh, &next_mesh, &next_uv.seams);
    Ok((next_mesh, next_uv, resolved))
}

// ---------------------------------------------------------------------------------------------
// Fast auto unwrap (reusing `regia_asset_pipeline::atlas::generate`) & keep-seams unwrap

/// Automatic fast unwrap delegating directly to the engine's existing UV atlas generator
/// (`regia_asset_pipeline::atlas::generate`) with `backend`, preserving all untouched UV channels via `xref`
/// and mapping the target channel strictly inside tile 1001 (`[0, 1]^2`) with zero overlap.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::INVALID_INPUT`],
/// [`super::codes::LIMIT_REACHED`].
pub fn run_auto_unwrap_fast(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    margin: f32,
    backend: AtlasBackend,
) -> Result<(EditMesh, ModelUvData, UnwrapReport), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::auto_unwrap_fast").entered();
    let _ = channel_ref(mesh, uv_data, channel)?;
    if mesh.triangles.is_empty() {
        return Err(UvError::invalid_input("cannot unwrap a mesh with no triangles"));
    }
    if !(margin.is_finite() && (0.0..=MAX_UV_MARGIN).contains(&margin)) {
        return Err(UvError::invalid_input(format!(
            "margin {margin} must be finite in 0..={MAX_UV_MARGIN}"
        )));
    }
    let flat_indices: Vec<u32> = mesh.triangles.iter().flat_map(|t| t.iter().copied()).collect();
    let resolution = 1024u32;
    let padding = ((margin * resolution as f32).round() as u32).clamp(2, atlas::MAX_ATLAS_PADDING);
    let options = AtlasOptions {
        backend,
        resolution,
        padding,
        bilinear: true,
        rotate_charts: true,
        rotate_charts_to_axis: true,
        threads: 1,
        ..AtlasOptions::default()
    };
    let atlas_mesh = AtlasMesh::new(&mesh.positions, &flat_indices);
    let result = atlas::generate(&atlas_mesh, &options).map_err(|e| UvError::invalid_input(e.to_string()))?;

    if result.vertices.len() > MAX_VERTICES {
        return Err(UvError::limit_reached(format!(
            "fast unwrap produced {} vertices, exceeding {MAX_VERTICES}",
            result.vertices.len()
        )));
    }
    let has_uv0 = !mesh.uvs.is_empty();
    let mut out_positions = Vec::with_capacity(result.vertices.len());
    let mut out_uv0 = if has_uv0 {
        Vec::with_capacity(result.vertices.len())
    } else {
        Vec::new()
    };
    let mut out_extra: Vec<Vec<[f32; 2]>> = uv_data
        .extra_channels
        .iter()
        .map(|_| Vec::with_capacity(result.vertices.len()))
        .collect();

    for av in &result.vertices {
        let src = av.xref as usize;
        out_positions.push(mesh.positions[src]);
        if has_uv0 {
            let uv = if channel == 0 { av.uv } else { mesh.uvs[src] };
            out_uv0.push(uv);
        }
        for (idx, extra) in uv_data.extra_channels.iter().enumerate() {
            let uv = if channel == idx + 1 { av.uv } else { extra[src] };
            out_extra[idx].push(uv);
        }
    }
    let out_triangles: Vec<[u32; 3]> = result.indices.as_chunks::<3>().0.to_vec();
    let out_mesh = EditMesh {
        positions: out_positions,
        uvs: out_uv0,
        triangles: out_triangles,
        materials: mesh.materials.clone(),
    };
    let seams = remap_seams(mesh, &out_mesh, &uv_data.seams);
    let split_vertices = out_mesh.positions.len().saturating_sub(mesh.positions.len());
    let report = UnwrapReport {
        islands: result.charts.len(),
        split_vertices,
        fill_ratio: result.utilization.clamp(0.0, 1.0),
    };
    Ok((
        out_mesh,
        ModelUvData {
            extra_channels: out_extra,
            seams,
        },
        report,
    ))
}

/// Report returned by [`run_unwrap_islands`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnwrapIslandsReport {
    /// Number of islands re-flattened.
    pub islands: usize,
    /// Mean absolute stretch deviation before unwrapping.
    pub mean_stretch_before: f32,
    /// Mean absolute stretch deviation after unwrapping.
    pub mean_stretch_after: f32,
}

/// Re-flattens selected UV islands (or all islands when `requested_islands` is `None`) while
/// keeping the existing seam set intact: no new seams are cut, each island is rescaled to preserve
/// its previous UV area, and each island's UV centroid stays at its previous position.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::LIMIT_REACHED`].
pub fn run_unwrap_islands(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    requested_islands: Option<&[usize]>,
    method: UnwrapMethod,
) -> Result<(EditMesh, ModelUvData, UnwrapIslandsReport), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::unwrap_islands").entered();
    let uvs_before = channel_ref(mesh, uv_data, channel)?;
    let mean_stretch_before = compute_stretch_stats(mesh, uvs_before).mean_deviation;
    let islands = find_islands(mesh, uvs_before);
    let target_ids = select_target_islands(&islands, requested_islands)?;
    let (mut next_mesh, mut next_uv, verts_per_target) =
        isolate_islands(mesh, uv_data, &islands, &target_ids)?;

    let welded = weld_positions(&next_mesh.positions);
    let next_tris = next_mesh.triangles.clone();
    let next_positions = next_mesh.positions.clone();
    let mut normals = Vec::with_capacity(next_tris.len());
    let mut areas = Vec::with_capacity(next_tris.len());
    for tri in &next_tris {
        let p0 = Vec3::from_array(next_positions[tri[0] as usize]);
        let p1 = Vec3::from_array(next_positions[tri[1] as usize]);
        let p2 = Vec3::from_array(next_positions[tri[2] as usize]);
        let c = (p1 - p0).cross(p2 - p0);
        areas.push(0.5 * f64::from(c.length()));
        normals.push(c.normalize_or_zero());
    }

    for (slot, &id) in target_ids.iter().enumerate() {
        let isl = &islands[id];
        let tris: Vec<usize> = isl.triangles.iter().map(|&t| t as usize).collect();
        let verts = &verts_per_target[slot];
        let cur_uvs = channel_ref(&next_mesh, &next_uv, channel)?;

        // Measure previous UV area and centroid.
        let mut prev_area = 0.0f64;
        for &t in &tris {
            let tri = next_tris[t];
            prev_area += tri_signed_uv_area(
                cur_uvs[tri[0] as usize],
                cur_uvs[tri[1] as usize],
                cur_uvs[tri[2] as usize],
            )
            .abs();
        }
        let prev_center = verts
            .iter()
            .map(|&v| {
                DVec2::new(
                    f64::from(cur_uvs[v as usize][0]),
                    f64::from(cur_uvs[v as usize][1]),
                )
            })
            .sum::<DVec2>()
            / verts.len().max(1) as f64;

        let avg_n: Vec3 = tris
            .iter()
            .map(|&t| normals[t] * areas[t].max(1e-12) as f32)
            .sum::<Vec3>()
            .normalize_or_zero();

        let uv_welded = build_island_uv_welded(&welded, cur_uvs, verts);

        let local_map = match method {
            UnwrapMethod::Conformal => solve_chart_lscm(&next_mesh, &tris, &uv_welded)
                .unwrap_or_else(|| project_chart_planar(&next_mesh, &tris, avg_n, &uv_welded)),
            UnwrapMethod::AngleBased | UnwrapMethod::Fast | UnwrapMethod::Foil => {
                project_chart_planar(&next_mesh, &tris, avg_n, &uv_welded)
            }
        };

        // Measure newly flattened UV area and rescale to match `prev_area`.
        let mut new_area = 0.0f64;
        for &t in &tris {
            let tri = next_tris[t];
            let a = local_map[&uv_welded[tri[0] as usize]];
            let b = local_map[&uv_welded[tri[1] as usize]];
            let c = local_map[&uv_welded[tri[2] as usize]];
            new_area += 0.5 * (b - a).perp_dot(c - a).abs();
        }
        let scale = if prev_area > 1e-12 && new_area > 1e-12 {
            (prev_area / new_area).sqrt()
        } else {
            1.0
        };
        let new_center = verts
            .iter()
            .map(|&v| local_map[&uv_welded[v as usize]] * scale)
            .sum::<DVec2>()
            / verts.len().max(1) as f64;
        let shift = prev_center - new_center;

        let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
        for &v in verts {
            let p = local_map[&uv_welded[v as usize]] * scale + shift;
            target[v as usize] = [p.x as f32, p.y as f32];
        }
    }

    let mean_stretch_after =
        compute_stretch_stats(&next_mesh, channel_ref(&next_mesh, &next_uv, channel)?).mean_deviation;
    Ok((
        next_mesh,
        next_uv,
        UnwrapIslandsReport {
            islands: target_ids.len(),
            mean_stretch_before,
            mean_stretch_after,
        },
    ))
}

/// Groups vertices within an island by matching 3D welded position and current UV coordinates so
/// interior shared vertices stay welded for LSCM while existing UV seams remain open.
fn build_island_uv_welded(welded: &[u32], cur_uvs: &[[f32; 2]], verts: &[u32]) -> Vec<u32> {
    let mut out: Vec<u32> = (0..welded.len() as u32).collect();
    let mut buckets: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for &v in verts {
        let w = welded[v as usize];
        let uv = cur_uvs[v as usize];
        let reps = buckets.entry(w).or_default();
        if let Some(&rep) = reps.iter().find(|&&r| {
            let ruv = cur_uvs[r as usize];
            (ruv[0] - uv[0]).abs() <= 1e-5 && (ruv[1] - uv[1]).abs() <= 1e-5
        }) {
            out[v as usize] = rep;
        } else {
            reps.push(v);
            out[v as usize] = v;
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Projections: Planar, Box, Cylinder (with Fit to selection)

/// Projection mode for [`run_project`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UvProjectMode {
    /// Planar projection onto the dominant normal plane.
    Planar,
    /// Tri-planar dominant-axis box projection.
    #[default]
    Box,
    /// Cylindrical projection around the dominant extent axis with seam split.
    Cylinder,
}

impl UvProjectMode {
    /// Stable lowercase id (`planar`, `box`, `cylinder`).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Planar => "planar",
            Self::Box => "box",
            Self::Cylinder => "cylinder",
        }
    }

    /// Parses a projection id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "planar" => Some(Self::Planar),
            "box" => Some(Self::Box),
            "cylinder" => Some(Self::Cylinder),
            _ => None,
        }
    }
}

/// Projects `triangles` (all triangles when `None`) in `channel` using `mode`. When `fit` is true,
/// the projected UVs are normalized to fit `[0, 1]^2`.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::LIMIT_REACHED`].
pub fn run_project(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    triangles: Option<&[u32]>,
    mode: UvProjectMode,
    fit: bool,
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::project").entered();
    let _ = channel_ref(mesh, uv_data, channel)?;
    if mesh.triangles.is_empty() {
        return Err(UvError::bad_selection("the mesh has no triangles to project"));
    }
    let n_tris = mesh.triangles.len();
    let target_tris: Vec<usize> = match triangles {
        None => (0..n_tris).collect(),
        Some(list) => {
            if list.is_empty() {
                return Err(UvError::bad_selection("no triangles provided to project"));
            }
            let mut set = BTreeSet::new();
            for &t in list {
                if t as usize >= n_tris {
                    return Err(UvError::bad_selection(format!(
                        "triangle {t} is out of range (0..{n_tris})"
                    )));
                }
                set.insert(t as usize);
            }
            set.into_iter().collect()
        }
    };
    let target_set: BTreeSet<usize> = target_tris.iter().copied().collect();

    if mode == UvProjectMode::Box && target_tris.len() == n_tris {
        let (mut next_mesh, mut next_uv) = ops::run_box_project_channel(mesh, uv_data, channel)?;
        if fit {
            let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
            let all_verts: Vec<u32> = (0..target.len() as u32).collect();
            fit_uvs_to_unit_square(target, &all_verts);
        }
        return Ok((next_mesh, next_uv, n_tris));
    }

    // Isolate projected triangles from untouched triangles across all UV channels.
    let mut group_of_tri = vec![0usize; n_tris];
    let mut bmin = Vec3::splat(f32::INFINITY);
    let mut bmax = Vec3::splat(f32::NEG_INFINITY);
    let mut avg_n = Vec3::ZERO;
    for &t in &target_tris {
        let tri = mesh.triangles[t];
        let p0 = Vec3::from_array(mesh.positions[tri[0] as usize]);
        let p1 = Vec3::from_array(mesh.positions[tri[1] as usize]);
        let p2 = Vec3::from_array(mesh.positions[tri[2] as usize]);
        for p in [p0, p1, p2] {
            bmin = bmin.min(p);
            bmax = bmax.max(p);
        }
        let cross = (p1 - p0).cross(p2 - p0);
        avg_n += cross;
        group_of_tri[t] = match mode {
            UvProjectMode::Planar => 1,
            UvProjectMode::Box => {
                let n = cross.abs();
                if n.x >= n.y && n.x >= n.z {
                    1
                } else if n.y >= n.z {
                    2
                } else {
                    3
                }
            }
            UvProjectMode::Cylinder => 1,
        };
    }
    let center = 0.5 * (bmin + bmax);
    let extent = (bmax - bmin).max(Vec3::splat(1e-6));

    // For cylinder projection, split triangles straddling the ±pi seam into a second group so
    // vertices along the seam duplicate cleanly.
    let cyl_axis = if extent.z >= extent.x && extent.z >= extent.y {
        2usize
    } else if extent.y >= extent.x {
        1usize
    } else {
        0usize
    };
    if mode == UvProjectMode::Cylinder {
        let angle_of = |p: [f32; 3]| -> f32 {
            let d = Vec3::from_array(p) - center;
            let (rx, ry) = match cyl_axis {
                0 => (d.y, d.z),
                1 => (d.x, d.z),
                _ => (d.x, d.y),
            };
            det::atan2(ry, rx)
        };
        for &t in &target_tris {
            let tri = mesh.triangles[t];
            let a0 = angle_of(mesh.positions[tri[0] as usize]);
            let a1 = angle_of(mesh.positions[tri[1] as usize]);
            let a2 = angle_of(mesh.positions[tri[2] as usize]);
            let max_diff = (a0 - a1).abs().max((a1 - a2).abs()).max((a2 - a0).abs());
            if max_diff > std::f32::consts::PI {
                group_of_tri[t] = 2;
            }
        }
    }

    let (mut next_mesh, mut next_uv) = split_mesh_by_triangle_groups(mesh, uv_data, &group_of_tri)?;
    let positions = next_mesh.positions.clone();
    let tris = next_mesh.triangles.clone();
    let mut touched_verts = BTreeSet::new();

    {
        let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
        match mode {
            UvProjectMode::Planar => {
                let n = if avg_n.length_squared() > 1e-12 {
                    avg_n.normalize()
                } else {
                    Vec3::Y
                };
                let helper = if n.x.abs() < 0.9 { Vec3::X } else { Vec3::Y };
                let u_axis = n.cross(helper).normalize();
                let v_axis = n.cross(u_axis);
                for &t in &target_tris {
                    for &v in &tris[t] {
                        let p = Vec3::from_array(positions[v as usize]) - center;
                        target[v as usize] = [p.dot(u_axis), p.dot(v_axis)];
                        touched_verts.insert(v);
                    }
                }
            }
            UvProjectMode::Box => {
                for &t in &target_tris {
                    let g = group_of_tri[t];
                    for &v in &tris[t] {
                        let p = positions[v as usize];
                        target[v as usize] = match g {
                            1 => [p[2], p[1]],
                            2 => [p[0], p[2]],
                            _ => [p[0], p[1]],
                        };
                        touched_verts.insert(v);
                    }
                }
            }
            UvProjectMode::Cylinder => {
                let h_min = bmin[cyl_axis];
                let h_span = extent[cyl_axis].max(1e-6);
                let two_pi = std::f32::consts::TAU;
                for &t in &target_tris {
                    let wrap_fix = group_of_tri[t] == 2;
                    for &v in &tris[t] {
                        let p = Vec3::from_array(positions[v as usize]);
                        let d = p - center;
                        let (rx, ry) = match cyl_axis {
                            0 => (d.y, d.z),
                            1 => (d.x, d.z),
                            _ => (d.x, d.y),
                        };
                        let mut u = det::atan2(ry, rx) / two_pi + 0.5;
                        if wrap_fix && u < 0.5 {
                            u += 1.0;
                        }
                        let v_coord = (p[cyl_axis] - h_min) / h_span;
                        target[v as usize] = [u, v_coord];
                        touched_verts.insert(v);
                    }
                }
            }
        }
        if fit && !touched_verts.is_empty() {
            let list: Vec<u32> = touched_verts.into_iter().collect();
            fit_uvs_to_unit_square(target, &list);
        }
    }
    Ok((next_mesh, next_uv, target_set.len()))
}

pub(super) fn fit_uvs_to_unit_square(uvs: &mut [[f32; 2]], verts: &[u32]) {
    let mut lo = [f32::INFINITY; 2];
    let mut hi = [f32::NEG_INFINITY; 2];
    for &v in verts {
        let uv = uvs[v as usize];
        lo[0] = lo[0].min(uv[0]);
        lo[1] = lo[1].min(uv[1]);
        hi[0] = hi[0].max(uv[0]);
        hi[1] = hi[1].max(uv[1]);
    }
    let span = (hi[0] - lo[0]).max(hi[1] - lo[1]);
    if !span.is_finite() || span <= 1e-9 {
        return;
    }
    let inv = 1.0 / span;
    for &v in verts {
        let uv = uvs[v as usize];
        uvs[v as usize] = [(uv[0] - lo[0]) * inv, (uv[1] - lo[1]) * inv];
    }
}

// ---------------------------------------------------------------------------------------------
// Extended Pack Modes: Repack, Fit, Stack

/// Packing strategy for [`run_pack_mode`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PackMode {
    /// Arrange without overlap with uniform texel density across islands.
    #[default]
    Repack,
    /// Scale and move all selected islands together, keeping their relative layout, to fill the tile.
    Fit,
    /// Fit each selected island independently into the tile (overlap allowed, shared texture regions).
    Stack,
}

impl PackMode {
    /// Stable lowercase id (`repack`, `fit`, `stack`).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Repack => "repack",
            Self::Fit => "fit",
            Self::Stack => "stack",
        }
    }

    /// Parses a pack mode id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "repack" => Some(Self::Repack),
            "fit" => Some(Self::Fit),
            "stack" => Some(Self::Stack),
            _ => None,
        }
    }
}

/// Extended packing options supporting `Repack`, `Fit`, `Stack`, pixel-based margins, tile
/// preservation and mirroring warnings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PackExtendedOptions {
    /// Packing strategy (`Repack`, `Fit` or `Stack`).
    pub mode: PackMode,
    /// Gutter margin in UV units (`0..=MAX_UV_MARGIN`). When `margin_px` is `Some`, `margin_px / texture_size`
    /// takes precedence.
    pub margin: f32,
    /// Optional margin in pixels at `texture_size`.
    pub margin_px: Option<f32>,
    /// Reference texture size in pixels (default `1024`) when `margin_px` is set.
    pub texture_size: u32,
    /// Rotate islands (`Repack` only) to minimize bounding area / 90-degree orientation.
    pub rotate: bool,
    /// Equalize texel density across islands by 3D surface area (`Repack` only).
    pub rescale: bool,
    /// Mirror flipped/asymmetric islands when packing; sets `mirrored_warning` when used.
    pub allow_mirror: bool,
    /// Keep each island in its current UV tile (`[u_tile, v_tile, u_tile+1, v_tile+1]`).
    pub keep_tile: bool,
    /// If false and no islands are selected, refuse instead of packing all islands.
    pub all_if_none: bool,
    /// Target bounds when `keep_tile` is false (default `[0, 0, 1, 1]`, tile 1001).
    pub bounds: [f32; 4],
}

impl Default for PackExtendedOptions {
    fn default() -> Self {
        Self {
            mode: PackMode::Repack,
            margin: super::DEFAULT_UV_MARGIN,
            margin_px: None,
            texture_size: 1024,
            rotate: true,
            rescale: true,
            allow_mirror: false,
            keep_tile: false,
            all_if_none: true,
            bounds: [0.0, 0.0, 1.0, 1.0],
        }
    }
}

/// Result report of [`run_pack_mode`].
#[derive(Debug, Clone, PartialEq)]
pub struct PackExtendedReport {
    /// Standard pack metrics (`islands`, `scale`, `fill_ratio`).
    pub report: PackReport,
    /// Warning emitted when mirroring flipped island tangents.
    pub tangent_flip_warning: Option<String>,
}

/// Runs `Repack`, `Fit` or `Stack` packing on `channel`.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::INVALID_INPUT`], [`super::codes::LIMIT_REACHED`].
pub fn run_pack_mode(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    requested_islands: Option<&[usize]>,
    options: PackExtendedOptions,
) -> Result<(EditMesh, ModelUvData, PackExtendedReport), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::pack_mode").entered();
    let effective_margin = match options.margin_px {
        Some(px) => {
            if !px.is_finite() || px < 0.0 || options.texture_size == 0 {
                return Err(UvError::invalid_input(
                    "margin_px must be finite >= 0 and texture_size must be > 0",
                ));
            }
            px / options.texture_size as f32
        }
        None => options.margin,
    };
    if !(effective_margin.is_finite() && (0.0..=MAX_UV_MARGIN).contains(&effective_margin)) {
        return Err(UvError::invalid_input(format!(
            "effective margin {effective_margin} must be finite in 0..={MAX_UV_MARGIN}"
        )));
    }
    if requested_islands.is_none() && !options.all_if_none {
        return Err(UvError::bad_selection(
            "no UV islands selected and all_if_none is off",
        ));
    }
    let uvs = channel_ref(mesh, uv_data, channel)?;
    let islands = find_islands(mesh, uvs);
    let target_ids = select_target_islands(&islands, requested_islands)?;
    let (mut next_mesh, mut next_uv, verts_per_target) =
        isolate_islands(mesh, uv_data, &islands, &target_ids)?;

    let mut mirrored_any = false;
    if options.allow_mirror {
        let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
        for (slot, &id) in target_ids.iter().enumerate() {
            if islands[id].flipped {
                let cx = 0.5 * (islands[id].bounds_min[0] + islands[id].bounds_max[0]);
                for &v in &verts_per_target[slot] {
                    target[v as usize][0] = 2.0 * cx - target[v as usize][0];
                }
                mirrored_any = true;
            }
        }
    }
    let tangent_flip_warning =
        mirrored_any.then(|| "mirrored UV islands flip tangent frames; re-check normal maps".to_owned());

    let tile_bounds_of = |id: usize| -> [f64; 4] {
        if options.keep_tile {
            let isl = &islands[id];
            let c = [
                0.5 * (isl.bounds_min[0] + isl.bounds_max[0]),
                0.5 * (isl.bounds_min[1] + isl.bounds_max[1]),
            ];
            let (tu, tv) = uv_tile_coords(c);
            [f64::from(tu), f64::from(tv), f64::from(tu + 1), f64::from(tv + 1)]
        } else {
            options.bounds.map(f64::from)
        }
    };

    let m = f64::from(effective_margin);
    match options.mode {
        PackMode::Fit => {
            // Group by tile when `keep_tile` is enabled; otherwise pack all together into `options.bounds`.
            let mut groups: BTreeMap<(i32, i32), Vec<usize>> = BTreeMap::new();
            for (slot, &id) in target_ids.iter().enumerate() {
                let key = if options.keep_tile {
                    let isl = &islands[id];
                    uv_tile_coords([
                        0.5 * (isl.bounds_min[0] + isl.bounds_max[0]),
                        0.5 * (isl.bounds_min[1] + isl.bounds_max[1]),
                    ])
                } else {
                    (0, 0)
                };
                groups.entry(key).or_default().push(slot);
            }
            let mut last_scale = 1.0f64;
            let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
            for slots in groups.values() {
                let bounds = tile_bounds_of(target_ids[slots[0]]);
                let bw = (bounds[2] - bounds[0] - 2.0 * m).max(1e-6);
                let bh = (bounds[3] - bounds[1] - 2.0 * m).max(1e-6);
                let mut lo = DVec2::splat(f64::INFINITY);
                let mut hi = DVec2::splat(f64::NEG_INFINITY);
                for &slot in slots {
                    for &v in &verts_per_target[slot] {
                        let p =
                            DVec2::new(f64::from(target[v as usize][0]), f64::from(target[v as usize][1]));
                        lo = lo.min(p);
                        hi = hi.max(p);
                    }
                }
                let w = (hi.x - lo.x).max(1e-6);
                let h = (hi.y - lo.y).max(1e-6);
                let s = (bw / w).min(bh / h);
                last_scale = s;
                let ox = bounds[0] + m;
                let oy = bounds[1] + m;
                for &slot in slots {
                    for &v in &verts_per_target[slot] {
                        let p =
                            DVec2::new(f64::from(target[v as usize][0]), f64::from(target[v as usize][1]));
                        target[v as usize] = [(ox + (p.x - lo.x) * s) as f32, (oy + (p.y - lo.y) * s) as f32];
                    }
                }
            }
            let report = PackReport {
                islands: target_ids.len(),
                scale: last_scale as f32,
                fill_ratio: 1.0,
            };
            Ok((
                next_mesh,
                next_uv,
                PackExtendedReport {
                    report,
                    tangent_flip_warning,
                },
            ))
        }
        PackMode::Stack => {
            let mut last_scale = 1.0f64;
            let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
            for (slot, &id) in target_ids.iter().enumerate() {
                let bounds = tile_bounds_of(id);
                let bw = (bounds[2] - bounds[0] - 2.0 * m).max(1e-6);
                let bh = (bounds[3] - bounds[1] - 2.0 * m).max(1e-6);
                let mut lo = DVec2::splat(f64::INFINITY);
                let mut hi = DVec2::splat(f64::NEG_INFINITY);
                for &v in &verts_per_target[slot] {
                    let p = DVec2::new(f64::from(target[v as usize][0]), f64::from(target[v as usize][1]));
                    lo = lo.min(p);
                    hi = hi.max(p);
                }
                let w = (hi.x - lo.x).max(1e-6);
                let h = (hi.y - lo.y).max(1e-6);
                let s = (bw / w).min(bh / h);
                last_scale = s;
                let ox = bounds[0] + m;
                let oy = bounds[1] + m;
                for &v in &verts_per_target[slot] {
                    let p = DVec2::new(f64::from(target[v as usize][0]), f64::from(target[v as usize][1]));
                    target[v as usize] = [(ox + (p.x - lo.x) * s) as f32, (oy + (p.y - lo.y) * s) as f32];
                }
            }
            let report = PackReport {
                islands: target_ids.len(),
                scale: last_scale as f32,
                fill_ratio: 1.0,
            };
            Ok((
                next_mesh,
                next_uv,
                PackExtendedReport {
                    report,
                    tangent_flip_warning,
                },
            ))
        }
        PackMode::Repack => {
            // Group islands by tile when `keep_tile` is set; otherwise pack all target islands
            // into `options.bounds`.
            let mut tile_groups: BTreeMap<(i32, i32), Vec<usize>> = BTreeMap::new();
            for (slot, &id) in target_ids.iter().enumerate() {
                let tile = if options.keep_tile {
                    let isl = &islands[id];
                    uv_tile_coords([
                        0.5 * (isl.bounds_min[0] + isl.bounds_max[0]),
                        0.5 * (isl.bounds_min[1] + isl.bounds_max[1]),
                    ])
                } else {
                    (0, 0)
                };
                tile_groups.entry(tile).or_default().push(slot);
            }
            let mut total_fill = 0.0f64;
            let mut last_scale = 1.0f64;
            for (&(tu, tv), slots) in &tile_groups {
                let bounds = if options.keep_tile {
                    [f64::from(tu), f64::from(tv), f64::from(tu + 1), f64::from(tv + 1)]
                } else {
                    options.bounds.map(f64::from)
                };
                let mut local_pts: Vec<Vec<DVec2>> = Vec::with_capacity(slots.len());
                let mut extents: Vec<[f64; 2]> = Vec::with_capacity(slots.len());
                {
                    let cur_uvs = channel_ref(&next_mesh, &next_uv, channel)?;
                    for &slot in slots {
                        let id = target_ids[slot];
                        let verts = &verts_per_target[slot];
                        let mut pts: Vec<DVec2> = verts
                            .iter()
                            .map(|&v| {
                                DVec2::new(
                                    f64::from(cur_uvs[v as usize][0]),
                                    f64::from(cur_uvs[v as usize][1]),
                                )
                            })
                            .collect();
                        if options.rescale {
                            let isl = &islands[id];
                            if isl.area_3d > 1e-12 && isl.area_uv > 1e-12 {
                                let s = (f64::from(isl.area_3d) / f64::from(isl.area_uv)).sqrt();
                                for p in &mut pts {
                                    *p *= s;
                                }
                            }
                        }
                        let ext = if options.rotate {
                            align_min_area_box(&mut pts)
                        } else {
                            let mut lo = DVec2::splat(f64::INFINITY);
                            let mut hi = DVec2::splat(f64::NEG_INFINITY);
                            for &p in &pts {
                                lo = lo.min(p);
                                hi = hi.max(p);
                            }
                            for p in &mut pts {
                                *p -= lo;
                            }
                            [(hi.x - lo.x).max(0.0), (hi.y - lo.y).max(0.0)]
                        };
                        local_pts.push(pts);
                        extents.push(ext);
                    }
                }
                let (scale, origins, fill) = pack_extents_into_bounds(&extents, m, bounds)?;
                last_scale = scale;
                total_fill += fill;
                let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
                for (i, &slot) in slots.iter().enumerate() {
                    let origin = origins[i];
                    for (&vi, &p) in verts_per_target[slot].iter().zip(&local_pts[i]) {
                        target[vi as usize] =
                            [(origin[0] + p.x * scale) as f32, (origin[1] + p.y * scale) as f32];
                    }
                }
            }
            let report = PackReport {
                islands: target_ids.len(),
                scale: last_scale as f32,
                fill_ratio: (total_fill / tile_groups.len().max(1) as f64).clamp(0.0, 1.0) as f32,
            };
            Ok((
                next_mesh,
                next_uv,
                PackExtendedReport {
                    report,
                    tangent_flip_warning,
                },
            ))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Transform pivots, Align anchors and Edge-loop straightening

/// Pivot rule for numeric UV transforms.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum UvPivotMode {
    /// Combined bounding-box center of the selection.
    #[default]
    SelectionCenter,
    /// Each island transforms around its own bounding-box center.
    IslandCenters,
    /// UV origin `[0.0, 0.0]`.
    Origin,
    /// Explicit `[u, v]` point.
    Custom([f32; 2]),
}

/// Applies `options` using `options.pivot_mode` (when `options.absolute` is true,
/// `options.params.translate` sets the destination pivot position instead of adding a relative
/// delta).
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::INVALID_INPUT`], [`super::codes::LIMIT_REACHED`].
pub fn run_transform_with_pivot(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    requested_islands: Option<&[usize]>,
    vertices: Option<&[u32]>,
    options: UvTransformOptions,
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    let params = options.params;
    let pivot_mode = options.pivot_mode;
    let absolute = options.absolute;
    if pivot_mode == UvPivotMode::IslandCenters && vertices.is_none() {
        let uvs = channel_ref(mesh, uv_data, channel)?;
        let islands = find_islands(mesh, uvs);
        let target_ids = select_target_islands(&islands, requested_islands)?;
        let (mut next_mesh, mut next_uv, verts_per_target) =
            isolate_islands(mesh, uv_data, &islands, &target_ids)?;
        let mut total = 0usize;
        let (sin_a, cos_a) = det::sin_cos(params.rotate_deg.to_radians());
        let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
        for (slot, &id) in target_ids.iter().enumerate() {
            let isl = &islands[id];
            let pivot = [
                0.5 * (isl.bounds_min[0] + isl.bounds_max[0]),
                0.5 * (isl.bounds_min[1] + isl.bounds_max[1]),
            ];
            let delta = if absolute {
                [params.translate[0] - pivot[0], params.translate[1] - pivot[1]]
            } else {
                params.translate
            };
            for &vi in &verts_per_target[slot] {
                let uv = target[vi as usize];
                let lx = (uv[0] - pivot[0]) * params.scale[0];
                let ly = (uv[1] - pivot[1]) * params.scale[1];
                let rx = lx * cos_a - ly * sin_a;
                let ry = lx * sin_a + ly * cos_a;
                target[vi as usize] = [pivot[0] + rx + delta[0], pivot[1] + ry + delta[1]];
                total += 1;
            }
        }
        return Ok((next_mesh, next_uv, total));
    }

    let resolved_pivot = match pivot_mode {
        UvPivotMode::SelectionCenter | UvPivotMode::IslandCenters => params.pivot,
        UvPivotMode::Origin => Some([0.0, 0.0]),
        UvPivotMode::Custom(p) => Some(p),
    };
    let mut adjusted = params;
    adjusted.pivot = resolved_pivot;
    if absolute {
        // Compute current center so absolute translate moves center to `params.translate`.
        let uvs = channel_ref(mesh, uv_data, channel)?;
        let mut bmin = [f32::INFINITY; 2];
        let mut bmax = [f32::NEG_INFINITY; 2];
        if let Some(vs) = vertices {
            for &vi in vs {
                if let Some(&uv) = uvs.get(vi as usize) {
                    bmin[0] = bmin[0].min(uv[0]);
                    bmin[1] = bmin[1].min(uv[1]);
                    bmax[0] = bmax[0].max(uv[0]);
                    bmax[1] = bmax[1].max(uv[1]);
                }
            }
        } else {
            let islands = find_islands(mesh, uvs);
            let target_ids = select_target_islands(&islands, requested_islands)?;
            for &id in &target_ids {
                bmin[0] = bmin[0].min(islands[id].bounds_min[0]);
                bmin[1] = bmin[1].min(islands[id].bounds_min[1]);
                bmax[0] = bmax[0].max(islands[id].bounds_max[0]);
                bmax[1] = bmax[1].max(islands[id].bounds_max[1]);
            }
        }
        if bmin[0].is_finite() {
            let cur = [0.5 * (bmin[0] + bmax[0]), 0.5 * (bmin[1] + bmax[1])];
            adjusted.translate = [params.translate[0] - cur[0], params.translate[1] - cur[1]];
        }
    }
    if let Some(vs) = vertices {
        ops::run_transform_uv_vertices(mesh, uv_data, channel, vs, adjusted)
    } else {
        let islands = find_islands(mesh, channel_ref(mesh, uv_data, channel)?);
        let target_ids = select_target_islands(&islands, requested_islands)?;
        ops::run_transform_uv_islands(mesh, uv_data, channel, &target_ids, adjusted)
    }
}

/// Anchor reference for aligning UV vertices or islands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UvAlignAnchor {
    /// Align to the selection's combined bounding box.
    #[default]
    SelectionBounds,
    /// Align to the `[0, 1]^2` UV tile bounds.
    TileBounds,
    /// Align to the last element in the selection list.
    LastSelected,
}

/// Aligns vertices (when `vertices` is `Some`) or islands using `anchor`.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::LIMIT_REACHED`].
pub fn run_align_with_anchor(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    requested_islands: Option<&[usize]>,
    vertices: Option<&[u32]>,
    mode: UvAlign,
    anchor: UvAlignAnchor,
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    if let Some(vs) = vertices {
        if vs.is_empty() {
            return Err(UvError::bad_selection("no UV vertices provided to align"));
        }
        let mut next_mesh = mesh.clone();
        let mut next_uv = uv_data.clone();
        let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
        let n = target.len();
        let mut bmin = [f32::INFINITY; 2];
        let mut bmax = [f32::NEG_INFINITY; 2];
        for &vi in vs {
            if vi as usize >= n {
                return Err(UvError::bad_selection(format!(
                    "vertex {vi} out of range (0..{n})"
                )));
            }
            let uv = target[vi as usize];
            bmin[0] = bmin[0].min(uv[0]);
            bmin[1] = bmin[1].min(uv[1]);
            bmax[0] = bmax[0].max(uv[0]);
            bmax[1] = bmax[1].max(uv[1]);
        }
        let (rmin, rmax) = match anchor {
            UvAlignAnchor::SelectionBounds => (bmin, bmax),
            UvAlignAnchor::TileBounds => ([0.0, 0.0], [1.0, 1.0]),
            UvAlignAnchor::LastSelected => {
                let last = target[*vs.last().unwrap_or(&0) as usize];
                (last, last)
            }
        };
        let rcenter = [0.5 * (rmin[0] + rmax[0]), 0.5 * (rmin[1] + rmax[1])];
        for &vi in vs {
            let uv = &mut target[vi as usize];
            match mode {
                UvAlign::Left => uv[0] = rmin[0],
                UvAlign::Right => uv[0] = rmax[0],
                UvAlign::CenterH => uv[0] = rcenter[0],
                UvAlign::Bottom => uv[1] = rmin[1],
                UvAlign::Top => uv[1] = rmax[1],
                UvAlign::CenterV => uv[1] = rcenter[1],
            }
        }
        return Ok((next_mesh, next_uv, vs.len()));
    }
    if anchor != UvAlignAnchor::LastSelected {
        return ops::run_align_islands(
            mesh,
            uv_data,
            channel,
            requested_islands,
            mode,
            anchor == UvAlignAnchor::TileBounds,
        );
    }
    let uvs = channel_ref(mesh, uv_data, channel)?;
    let islands = find_islands(mesh, uvs);
    let raw_last = requested_islands
        .and_then(|l| l.last().copied())
        .or_else(|| islands.last().map(|i| i.id))
        .ok_or_else(|| UvError::bad_selection("no islands to align"))?;
    let target_ids = select_target_islands(&islands, requested_islands)?;
    let ref_isl = &islands[raw_last];
    let rmin = ref_isl.bounds_min;
    let rmax = ref_isl.bounds_max;
    let rcenter = [0.5 * (rmin[0] + rmax[0]), 0.5 * (rmin[1] + rmax[1])];
    let (mut next_mesh, mut next_uv, verts_per_target) =
        isolate_islands(mesh, uv_data, &islands, &target_ids)?;
    let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
    for (slot, &id) in target_ids.iter().enumerate() {
        let isl = &islands[id];
        let cx = 0.5 * (isl.bounds_min[0] + isl.bounds_max[0]);
        let cy = 0.5 * (isl.bounds_min[1] + isl.bounds_max[1]);
        let delta = match mode {
            UvAlign::Left => [rmin[0] - isl.bounds_min[0], 0.0],
            UvAlign::Right => [rmax[0] - isl.bounds_max[0], 0.0],
            UvAlign::CenterH => [rcenter[0] - cx, 0.0],
            UvAlign::Bottom => [0.0, rmin[1] - isl.bounds_min[1]],
            UvAlign::Top => [0.0, rmax[1] - isl.bounds_max[1]],
            UvAlign::CenterV => [0.0, rcenter[1] - cy],
        };
        for &vi in &verts_per_target[slot] {
            target[vi as usize][0] += delta[0];
            target[vi as usize][1] += delta[1];
        }
    }
    Ok((next_mesh, next_uv, target_ids.len()))
}

/// Straightens and evenly spaces an ordered sequence of at least 3 UV vertices along the straight
/// line connecting the first and last vertices.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`].
pub fn run_straighten_uv_vertices(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    vertices: &[u32],
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    if vertices.len() < 3 {
        return Err(UvError::bad_selection(
            "straightening an edge loop requires at least 3 vertices",
        ));
    }
    let mut next_mesh = mesh.clone();
    let mut next_uv = uv_data.clone();
    let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
    let n = target.len();
    for &v in vertices {
        if v as usize >= n {
            return Err(UvError::bad_selection(format!(
                "vertex {v} out of range (0..{n})"
            )));
        }
    }
    let start = target[vertices[0] as usize];
    let end = target[*vertices.last().unwrap_or(&0) as usize];
    let steps = (vertices.len() - 1) as f32;
    for (i, &v) in vertices.iter().enumerate() {
        let t = i as f32 / steps;
        target[v as usize] = [
            start[0] + (end[0] - start[0]) * t,
            start[1] + (end[1] - start[1]) * t,
        ];
    }
    Ok((next_mesh, next_uv, vertices.len()))
}

// ---------------------------------------------------------------------------------------------
// 2D viewport edge and triangle picking

fn dist_sq_point_segment(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let ab = b - a;
    let len2 = ab.length_squared();
    if len2 <= 1e-12 {
        return (p - a).length_squared();
    }
    let t = ((p - a).dot(ab) / len2).clamp(0.0, 1.0);
    (p - (a + ab * t)).length_squared()
}

/// Picks the closest UV edge within `radius_px` logical pixels of `pointer` in the 2D canvas.
#[must_use]
pub fn pick_uv_edge(
    mesh: &EditMesh,
    uvs: &[[f32; 2]],
    view: &UvView2D,
    rect_min: Vec2,
    rect_size: Vec2,
    pointer: Vec2,
    radius_px: f32,
) -> Option<(u32, u32)> {
    if uvs.len() != mesh.positions.len() {
        return None;
    }
    let r2 = radius_px * radius_px;
    let mut best: Option<(f32, (u32, u32))> = None;
    for tri in &mesh.triangles {
        for k in 0..3 {
            let va = tri[k];
            let vb = tri[(k + 1) % 3];
            let sa = view.uv_to_screen(uvs[va as usize], rect_min, rect_size);
            let sb = view.uv_to_screen(uvs[vb as usize], rect_min, rect_size);
            let d2 = dist_sq_point_segment(pointer, sa, sb);
            if d2 <= r2 && best.is_none_or(|(bd2, _)| d2 < bd2) {
                best = Some((d2, (va.min(vb), va.max(vb))));
            }
        }
    }
    best.map(|(_, e)| e)
}

/// Picks the UV triangle under `pointer` in the 2D canvas.
#[must_use]
pub fn pick_uv_triangle(
    mesh: &EditMesh,
    uvs: &[[f32; 2]],
    view: &UvView2D,
    rect_min: Vec2,
    rect_size: Vec2,
    pointer: Vec2,
) -> Option<u32> {
    if uvs.len() != mesh.positions.len() {
        return None;
    }
    let uv = view.screen_to_uv(pointer, rect_min, rect_size);
    for (t, tri) in mesh.triangles.iter().enumerate() {
        if point_in_tri_2d(
            uv,
            uvs[tri[0] as usize],
            uvs[tri[1] as usize],
            uvs[tri[2] as usize],
        ) {
            return Some(t as u32);
        }
    }
    None
}
