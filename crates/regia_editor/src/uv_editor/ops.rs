// SPDX-License-Identifier: MPL-2.0
//! Pure, deterministic UV geometry and layout algorithms (ADR-14250):
//!
//! - UV island detection and per-channel inspection metrics.
//! - Seam canonicalization and island-boundary seam extraction.
//! - Automatic unwrapping: normal-cone segmentation (Sander et al. 2001) and seam-bounded Least
//!   Squares Conformal Maps (Lévy et al. 2002) solved via deterministic sparse Conjugate Gradient,
//!   oriented to minimum-area bounding rectangles (Andrew's monotone chain + Freeman & Shapira
//!   1975).
//! - Skyline Bottom-Left bin packing (Jylänki 2010) with binary-searched uniform scale and
//!   configurable gutter margins.
//! - Island alignment, even distribution, 2D affine transforms (using `regia_core::math::det`
//!   trigonometry) and 2D viewport hit testing.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use regia_asset_pipeline::atlas::AtlasBackend;
use regia_core::glam::{DVec2, DVec3, Vec2, Vec3};
use regia_core::math::det;
use regia_gen::MAX_VERTICES;
use regia_gen::edit::{self, Connectivity, EditMesh};

use super::{
    MAX_UV_MARGIN, ModelUvData, PackReport, UnwrapMethod, UnwrapReport, UvAlign, UvChannelSummary,
    UvDistribute, UvError, UvIsland, UvTransformParams, UvView2D,
};

/// UV coordinate match tolerance used when grouping triangles into UV islands.
const UV_WELD_EPS: f32 = 1e-5;

/// Cosine of 85°, used to eject triangles that fold nearly edge-on in planar chart settling.
const EJECT_COS: f32 = 0.087_155_74;

/// Integer resolution of the skyline packing grid (4096 discrete cells per UV unit).
const PACK_GRID: u32 = 4096;

/// Reference texture resolution for mean texel density reporting (pixels per UV unit).
const DENSITY_REF_TEXELS: f32 = 1024.0;

/// Bit-exact position weld key (`-0.0` welds with `+0.0`).
pub(super) fn pos_key(p: [f32; 3]) -> [u32; 3] {
    p.map(|v| if v == 0.0 { 0 } else { v.to_bits() })
}

pub(super) fn uv_near(a: [f32; 2], b: [f32; 2]) -> bool {
    (a[0] - b[0]).abs() <= UV_WELD_EPS && (a[1] - b[1]).abs() <= UV_WELD_EPS
}

pub(super) fn tri_signed_uv_area(a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> f64 {
    let abx = f64::from(b[0]) - f64::from(a[0]);
    let aby = f64::from(b[1]) - f64::from(a[1]);
    let acx = f64::from(c[0]) - f64::from(a[0]);
    let acy = f64::from(c[1]) - f64::from(a[1]);
    0.5 * (abx * acy - aby * acx)
}

pub(super) fn tri_area_3d(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> f64 {
    let p0 = Vec3::from_array(a).as_dvec3();
    let p1 = Vec3::from_array(b).as_dvec3();
    let p2 = Vec3::from_array(c).as_dvec3();
    0.5 * (p1 - p0).cross(p2 - p0).length()
}

/// Builds deterministic welded vertex ids (`0..welded_count`) in first-seen position order.
pub(super) fn weld_positions(positions: &[[f32; 3]]) -> Vec<u32> {
    let mut map: BTreeMap<[u32; 3], u32> = BTreeMap::new();
    let mut out = Vec::with_capacity(positions.len());
    for &p in positions {
        let next = map.len() as u32;
        let id = *map.entry(pos_key(p)).or_insert(next);
        out.push(id);
    }
    out
}

type EdgeUse = (usize, [f32; 2], [f32; 2]);
type EdgeUvPair = ([f32; 2], [f32; 2]);
type IsolatedIslands = (EditMesh, ModelUvData, Vec<Vec<u32>>);

/// Groups triangles into connected UV islands for `uvs` (one per vertex of `mesh`).
///
/// Two triangles belong to the same island when they share a 3D welded edge whose UV coordinates
/// match within `1e-5` at both endpoints. Islands are returned in ascending order of their lowest
/// triangle index.
#[must_use]
pub fn find_islands(mesh: &EditMesh, uvs: &[[f32; 2]]) -> Vec<UvIsland> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::find_islands").entered();
    if mesh.triangles.is_empty() || uvs.len() != mesh.positions.len() {
        return Vec::new();
    }
    let welded = weld_positions(&mesh.positions);
    // Welded edge (lo, hi) -> list of (triangle, uv_at_lo, uv_at_hi).
    let mut edge_uses: BTreeMap<(u32, u32), Vec<EdgeUse>> = BTreeMap::new();
    for (t, tri) in mesh.triangles.iter().enumerate() {
        for k in 0..3 {
            let va = tri[k] as usize;
            let vb = tri[(k + 1) % 3] as usize;
            let wa = welded[va];
            let wb = welded[vb];
            if wa == wb {
                continue;
            }
            let entry = if wa < wb {
                ((wa, wb), (t, uvs[va], uvs[vb]))
            } else {
                ((wb, wa), (t, uvs[vb], uvs[va]))
            };
            edge_uses.entry(entry.0).or_default().push(entry.1);
        }
    }
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); mesh.triangles.len()];
    for uses in edge_uses.values() {
        for i in 0..uses.len() {
            let (ti, ua, ub) = uses[i];
            for &(tj, va, vb) in &uses[(i + 1)..] {
                if ti != tj && uv_near(ua, va) && uv_near(ub, vb) {
                    adj[ti].push(tj);
                    adj[tj].push(ti);
                }
            }
        }
    }
    for list in &mut adj {
        list.sort_unstable();
        list.dedup();
    }

    let mut visited = vec![false; mesh.triangles.len()];
    let mut islands = Vec::new();
    for seed in 0..mesh.triangles.len() {
        if visited[seed] {
            continue;
        }
        visited[seed] = true;
        let mut queue = VecDeque::from([seed]);
        let mut tris = Vec::new();
        while let Some(t) = queue.pop_front() {
            tris.push(t as u32);
            for &nb in &adj[t] {
                if !visited[nb] {
                    visited[nb] = true;
                    queue.push_back(nb);
                }
            }
        }
        tris.sort_unstable();
        let mut verts = BTreeSet::new();
        let mut bmin = [f32::INFINITY; 2];
        let mut bmax = [f32::NEG_INFINITY; 2];
        let mut area_uv = 0.0f64;
        let mut signed_uv = 0.0f64;
        let mut area_3d = 0.0f64;
        for &t in &tris {
            let tri = mesh.triangles[t as usize];
            let [a, b, c] = tri.map(|i| uvs[i as usize]);
            let s = tri_signed_uv_area(a, b, c);
            signed_uv += s;
            area_uv += s.abs();
            area_3d += tri_area_3d(
                mesh.positions[tri[0] as usize],
                mesh.positions[tri[1] as usize],
                mesh.positions[tri[2] as usize],
            );
            for i in tri {
                verts.insert(i);
                let uv = uvs[i as usize];
                bmin[0] = bmin[0].min(uv[0]);
                bmin[1] = bmin[1].min(uv[1]);
                bmax[0] = bmax[0].max(uv[0]);
                bmax[1] = bmax[1].max(uv[1]);
            }
        }
        if !bmin[0].is_finite() {
            bmin = [0.0, 0.0];
            bmax = [0.0, 0.0];
        }
        islands.push(UvIsland {
            id: islands.len(),
            triangles: tris,
            vertices: verts.into_iter().collect(),
            bounds_min: bmin,
            bounds_max: bmax,
            area_uv: area_uv as f32,
            area_3d: area_3d as f32,
            flipped: signed_uv < -1e-9,
        });
    }
    islands
}

/// Computes summary inspection metrics for UV channel `index`.
#[must_use]
pub fn channel_summary(mesh: &EditMesh, uvs: &[[f32; 2]], index: usize) -> UvChannelSummary {
    let islands = find_islands(mesh, uvs);
    let mut bmin = [f32::INFINITY; 2];
    let mut bmax = [f32::NEG_INFINITY; 2];
    for &uv in uvs {
        bmin[0] = bmin[0].min(uv[0]);
        bmin[1] = bmin[1].min(uv[1]);
        bmax[0] = bmax[0].max(uv[0]);
        bmax[1] = bmax[1].max(uv[1]);
    }
    if uvs.is_empty() {
        bmin = [0.0, 0.0];
        bmax = [0.0, 0.0];
    }
    let mut total_uv = 0.0f64;
    let mut total_3d = 0.0f64;
    let mut flipped_triangles = 0usize;
    for tri in &mesh.triangles {
        if uvs.len() == mesh.positions.len() {
            let s = tri_signed_uv_area(uvs[tri[0] as usize], uvs[tri[1] as usize], uvs[tri[2] as usize]);
            if s < -1e-9 {
                flipped_triangles += 1;
            }
            total_uv += s.abs();
        }
        total_3d += tri_area_3d(
            mesh.positions[tri[0] as usize],
            mesh.positions[tri[1] as usize],
            mesh.positions[tri[2] as usize],
        );
    }
    let mean_texel_density = if total_3d > 1e-12 && total_uv > 0.0 {
        (f64::from(DENSITY_REF_TEXELS) * (total_uv / total_3d).sqrt()) as f32
    } else {
        0.0
    };
    UvChannelSummary {
        index,
        vertices: uvs.len(),
        islands: islands.len(),
        bounds_min: bmin,
        bounds_max: bmax,
        coverage: (total_uv as f32).clamp(0.0, 1.0),
        flipped_triangles,
        mean_texel_density,
    }
}

/// Maps welded edge pairs `(a, b)` to canonical vertex index representatives on `mesh`.
///
/// # Errors
///
/// [`super::codes::BAD_SELECTION`] when any pair is out of range or not an edge of `mesh`.
pub fn canonicalize_edges(
    mesh: &EditMesh,
    conn: &Connectivity,
    edges: &[(u32, u32)],
) -> Result<Vec<(u32, u32)>, UvError> {
    let reps = welded_edge_representatives(mesh, conn);
    let n = mesh.positions.len();
    let mut out = BTreeSet::new();
    for &(a, b) in edges {
        if a as usize >= n || b as usize >= n {
            return Err(UvError::bad_selection(format!(
                "edge [{a}, {b}] is out of range (0..{n})"
            )));
        }
        let (wa, wb) = (conn.welded[a as usize], conn.welded[b as usize]);
        let key = (wa.min(wb), wa.max(wb));
        let Some(&canon) = reps.get(&key) else {
            return Err(UvError::bad_selection(format!(
                "[{a}, {b}] is not an edge of the mesh"
            )));
        };
        out.insert(canon);
    }
    Ok(out.into_iter().collect())
}

pub(super) fn welded_edge_representatives(
    mesh: &EditMesh,
    conn: &Connectivity,
) -> BTreeMap<(u32, u32), (u32, u32)> {
    let mut reps = BTreeMap::new();
    for (a, b) in crate::modeling::edge_list(mesh, conn) {
        let (wa, wb) = (conn.welded[a as usize], conn.welded[b as usize]);
        let key = (wa.min(wb), wa.max(wb));
        reps.entry(key).or_insert((a.min(b), a.max(b)));
    }
    reps
}

/// Returns every interior welded edge where adjacent triangles have split UV coordinates in `uvs`.
#[must_use]
pub fn compute_seams_from_islands(
    mesh: &EditMesh,
    conn: &Connectivity,
    uvs: &[[f32; 2]],
) -> BTreeSet<(u32, u32)> {
    if uvs.len() != mesh.positions.len() {
        return BTreeSet::new();
    }
    let reps = welded_edge_representatives(mesh, conn);
    let mut edge_uses: BTreeMap<(u32, u32), Vec<EdgeUvPair>> = BTreeMap::new();
    for tri in &mesh.triangles {
        for k in 0..3 {
            let va = tri[k] as usize;
            let vb = tri[(k + 1) % 3] as usize;
            let wa = conn.welded[va];
            let wb = conn.welded[vb];
            if wa == wb {
                continue;
            }
            if wa < wb {
                edge_uses.entry((wa, wb)).or_default().push((uvs[va], uvs[vb]));
            } else {
                edge_uses.entry((wb, wa)).or_default().push((uvs[vb], uvs[va]));
            }
        }
    }
    let mut seams = BTreeSet::new();
    for (key, uses) in &edge_uses {
        if uses.len() < 2 {
            continue;
        }
        let (ua0, ub0) = uses[0];
        let split = uses[1..]
            .iter()
            .any(|&(ua, ub)| !uv_near(ua0, ua) || !uv_near(ub0, ub));
        if split && let Some(&canon) = reps.get(key) {
            seams.insert(canon);
        }
    }
    seams
}

// ---------------------------------------------------------------------------------------------
// Multi-channel vertex splitting and seam remapping

/// Remaps seam edges from `old_mesh` to canonical vertex pairs on `new_mesh` by welded 3D
/// position bits so user-marked seams survive vertex splits.
pub(super) fn remap_seams(
    old_mesh: &EditMesh,
    new_mesh: &EditMesh,
    old_seams: &BTreeSet<(u32, u32)>,
) -> BTreeSet<(u32, u32)> {
    if old_seams.is_empty() {
        return BTreeSet::new();
    }
    let Ok(conn) = edit::connectivity(new_mesh) else {
        return BTreeSet::new();
    };
    let reps = welded_edge_representatives(new_mesh, &conn);
    let mut new_by_pos: BTreeMap<[u32; 3], u32> = BTreeMap::new();
    for (i, &p) in new_mesh.positions.iter().enumerate() {
        new_by_pos.entry(pos_key(p)).or_insert(conn.welded[i]);
    }
    let mut out = BTreeSet::new();
    for &(a, b) in old_seams {
        let (Some(&pa), Some(&pb)) = (
            old_mesh.positions.get(a as usize),
            old_mesh.positions.get(b as usize),
        ) else {
            continue;
        };
        let (Some(&wa), Some(&wb)) = (new_by_pos.get(&pos_key(pa)), new_by_pos.get(&pos_key(pb))) else {
            continue;
        };
        if let Some(&canon) = reps.get(&(wa.min(wb), wa.max(wb))) {
            out.insert(canon);
        }
    }
    out
}

/// Duplicates vertices shared across distinct triangle groups (`group_of_tri.len() == triangles.len()`)
/// across `positions`, `uvs` and every extra UV channel, keeping untouched channels bit-identical
/// on duplicated vertices.
pub(super) fn split_mesh_by_triangle_groups(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    group_of_tri: &[usize],
) -> Result<(EditMesh, ModelUvData), UvError> {
    let mut out_mesh = EditMesh {
        positions: Vec::with_capacity(mesh.positions.len()),
        uvs: Vec::with_capacity(mesh.uvs.len()),
        triangles: Vec::with_capacity(mesh.triangles.len()),
        materials: mesh.materials.clone(),
    };
    let has_uv0 = !mesh.uvs.is_empty();
    let mut out_extra: Vec<Vec<[f32; 2]>> = uv_data
        .extra_channels
        .iter()
        .map(|c| Vec::with_capacity(c.len()))
        .collect();

    let mut remap: BTreeMap<(u32, usize), u32> = BTreeMap::new();
    for (t, &tri) in mesh.triangles.iter().enumerate() {
        let g = group_of_tri[t];
        let mut new_tri = [0u32; 3];
        for (k, &v) in tri.iter().enumerate() {
            if let Some(&existing) = remap.get(&(v, g)) {
                new_tri[k] = existing;
            } else {
                let idx = out_mesh.positions.len();
                if idx >= MAX_VERTICES {
                    return Err(UvError::limit_reached(format!(
                        "splitting UV seams would exceed {MAX_VERTICES} vertices"
                    )));
                }
                out_mesh.positions.push(mesh.positions[v as usize]);
                if has_uv0 {
                    out_mesh.uvs.push(mesh.uvs[v as usize]);
                }
                for (c, extra) in uv_data.extra_channels.iter().enumerate() {
                    out_extra[c].push(extra[v as usize]);
                }
                let id = idx as u32;
                remap.insert((v, g), id);
                new_tri[k] = id;
            }
        }
        out_mesh.triangles.push(new_tri);
    }
    let seams = remap_seams(mesh, &out_mesh, &uv_data.seams);
    Ok((
        out_mesh,
        ModelUvData {
            extra_channels: out_extra,
            seams,
        },
    ))
}

pub(super) fn channel_mut<'a>(
    mesh: &'a mut EditMesh,
    uv_data: &'a mut ModelUvData,
    channel: usize,
) -> Result<&'a mut Vec<[f32; 2]>, UvError> {
    let count = uv_data.channel_count(mesh);
    if channel >= count {
        return Err(UvError::invalid_channel(channel, count));
    }
    if channel == 0 {
        Ok(&mut mesh.uvs)
    } else {
        Ok(&mut uv_data.extra_channels[channel - 1])
    }
}

pub(super) fn channel_ref<'a>(
    mesh: &'a EditMesh,
    uv_data: &'a ModelUvData,
    channel: usize,
) -> Result<&'a [[f32; 2]], UvError> {
    uv_data
        .channel(mesh, channel)
        .ok_or_else(|| UvError::invalid_channel(channel, uv_data.channel_count(mesh)))
}

// ---------------------------------------------------------------------------------------------
// Box projection on an arbitrary channel

/// Projects `channel` using dominant face-normal tri-planar box projection (splitting vertices
/// shared between faces with different dominant axes across all UV channels).
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::LIMIT_REACHED`].
pub fn run_box_project_channel(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
) -> Result<(EditMesh, ModelUvData), UvError> {
    let _ = channel_ref(mesh, uv_data, channel)?;
    if mesh.triangles.is_empty() {
        return Ok((mesh.clone(), uv_data.clone()));
    }
    let mut axes = Vec::with_capacity(mesh.triangles.len());
    for tri in &mesh.triangles {
        let p0 = Vec3::from_array(mesh.positions[tri[0] as usize]);
        let p1 = Vec3::from_array(mesh.positions[tri[1] as usize]);
        let p2 = Vec3::from_array(mesh.positions[tri[2] as usize]);
        let n = (p1 - p0).cross(p2 - p0).abs();
        let axis = if n.x >= n.y && n.x >= n.z {
            0usize
        } else if n.y >= n.z {
            1usize
        } else {
            2usize
        };
        axes.push(axis);
    }
    let (mut next_mesh, mut next_uv) = split_mesh_by_triangle_groups(mesh, uv_data, &axes)?;
    let positions = next_mesh.positions.clone();
    let tris = next_mesh.triangles.clone();
    let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
    for (t, tri) in tris.iter().enumerate() {
        let axis = axes[t];
        for &v in tri {
            let p = positions[v as usize];
            target[v as usize] = match axis {
                0 => [p[2], p[1]],
                1 => [p[0], p[2]],
                _ => [p[0], p[1]],
            };
        }
    }
    Ok((next_mesh, next_uv))
}

// ---------------------------------------------------------------------------------------------
// Geometry helpers: convex hull, minimum-area bounding box, skyline packer

/// Andrew's monotone chain convex hull (CCW, no repeated endpoint).
fn convex_hull(points: &[DVec2]) -> Vec<DVec2> {
    let mut p: Vec<DVec2> = points.to_vec();
    p.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    p.dedup();
    if p.len() < 3 {
        return p;
    }
    let cross = |o: DVec2, a: DVec2, b: DVec2| (a - o).perp_dot(b - o);
    let build = |iter: &mut dyn Iterator<Item = DVec2>| {
        let mut out: Vec<DVec2> = Vec::new();
        for q in iter {
            while out.len() >= 2 && cross(out[out.len() - 2], out[out.len() - 1], q) <= 0.0 {
                out.pop();
            }
            out.push(q);
        }
        out.pop();
        out
    };
    let mut hull = build(&mut p.iter().copied());
    hull.extend(build(&mut p.iter().rev().copied()));
    hull
}

fn rotate_2d(p: DVec2, dir: DVec2) -> DVec2 {
    DVec2::new(p.dot(dir), dir.perp_dot(p))
}

fn rotated_bounds(points: &[DVec2], dir: DVec2) -> (DVec2, DVec2) {
    if points.is_empty() {
        return (DVec2::ZERO, DVec2::ZERO);
    }
    let mut lo = DVec2::splat(f64::INFINITY);
    let mut hi = DVec2::splat(f64::NEG_INFINITY);
    for &p in points {
        let r = rotate_2d(p, dir);
        lo = lo.min(r);
        hi = hi.max(r);
    }
    (lo, hi)
}

/// Rotates `points` in place to their minimum-area enclosing rectangle (Freeman & Shapira 1975),
/// shifts the minimum corner to `(0, 0)`, orients wider-than-tall and returns `[width, height]`.
pub(super) fn align_min_area_box(points: &mut [DVec2]) -> [f64; 2] {
    if points.is_empty() {
        return [0.0, 0.0];
    }
    let hull = convex_hull(points);
    let mut best_area = f64::INFINITY;
    let mut best_dir = DVec2::X;
    for k in 0..hull.len() {
        let e = hull[(k + 1) % hull.len()] - hull[k];
        if e.length_squared() <= 1e-24 {
            continue;
        }
        let dir = e.normalize();
        let (lo, hi) = rotated_bounds(&hull, dir);
        let area = (hi.x - lo.x) * (hi.y - lo.y);
        if area < best_area - 1e-12 {
            best_area = area;
            best_dir = dir;
        }
    }
    let (lo, hi) = rotated_bounds(points, best_dir);
    for p in points.iter_mut() {
        *p = rotate_2d(*p, best_dir) - lo;
    }
    let mut extent = hi - lo;
    if extent.y > extent.x {
        for p in points.iter_mut() {
            *p = DVec2::new(p.y, extent.x - p.x);
        }
        extent = DVec2::new(extent.y, extent.x);
    }
    [extent.x, extent.y]
}

#[derive(Clone, Copy, Debug)]
struct PackItem {
    w: u32,
    h: u32,
    id: usize,
}

/// Skyline Bottom-Left packer (Jylänki 2010) into a bin of size `width × height`.
/// Returns placements `[x, y]` in input index order when every item fits, or `None`.
fn skyline_pack_bin(items: &[PackItem], width: u32, height: u32) -> Option<Vec<[u32; 2]>> {
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        items[b]
            .h
            .cmp(&items[a].h)
            .then(items[b].w.cmp(&items[a].w))
            .then(items[a].id.cmp(&items[b].id))
    });
    let mut sky: Vec<(u32, u32, u32)> = vec![(0, 0, width)];
    let mut placed = vec![[0u32; 2]; items.len()];
    for k in order {
        let item = items[k];
        if item.w > width || item.h > height {
            return None;
        }
        let mut best: Option<(u32, u32, usize)> = None;
        for (i, &(x, _, _)) in sky.iter().enumerate() {
            if x + item.w > width {
                break;
            }
            let mut y = 0u32;
            let mut span = 0u32;
            for &(_, sy, sw) in &sky[i..] {
                y = y.max(sy);
                span += sw;
                if span >= item.w {
                    break;
                }
            }
            let top = y.saturating_add(item.h);
            if top <= height && best.is_none_or(|(bt, bx, _)| (top, x) < (bt, bx)) {
                best = Some((top, x, i));
            }
        }
        let (top, x, i) = best?;
        let y = top - item.h;
        placed[k] = [x, y];
        let end = x + item.w;
        let mut rebuilt: Vec<(u32, u32, u32)> = sky[..i].to_vec();
        rebuilt.push((x, top, item.w));
        for &(sx, sy, sw) in &sky[i..] {
            let s_end = sx + sw;
            if s_end <= end {
                continue;
            }
            let nx = sx.max(end);
            rebuilt.push((nx, sy, s_end - nx));
        }
        sky.clear();
        for seg in rebuilt {
            match sky.last_mut() {
                Some(last) if last.1 == seg.1 && last.0 + last.2 == seg.0 => last.2 += seg.2,
                _ => sky.push(seg),
            }
        }
    }
    Some(placed)
}

/// Packs normalized island extents `[w, h]` into `bounds = [u0, v0, u1, v1]` with gutter `margin`
/// on every side of every island, returning `(scale, origins_in_bounds, fill_ratio)`.
pub(super) fn pack_extents_into_bounds(
    extents: &[[f64; 2]],
    margin: f64,
    bounds: [f64; 4],
) -> Result<(f64, Vec<[f64; 2]>, f64), UvError> {
    if extents.is_empty() {
        return Ok((1.0, Vec::new(), 0.0));
    }
    let bw = bounds[2] - bounds[0];
    let bh = bounds[3] - bounds[1];
    if !(bw > 0.0 && bh > 0.0 && bw.is_finite() && bh.is_finite()) {
        return Err(UvError::invalid_input(
            "pack bounds must have positive finite size",
        ));
    }
    let pad_cells = ((margin / bw.min(bh)) * f64::from(PACK_GRID)).ceil().max(0.0) as u32;
    let bin_w = PACK_GRID;
    let bin_h = ((bh / bw) * f64::from(PACK_GRID))
        .round()
        .clamp(1.0, (PACK_GRID * 16) as f64) as u32;
    let max_cell_x = bin_w.saturating_sub(pad_cells.saturating_mul(2));
    let max_cell_y = bin_h.saturating_sub(pad_cells.saturating_mul(2));
    if max_cell_x == 0 || max_cell_y == 0 {
        return Err(UvError::invalid_input(
            "packing margin is too large for the target UV bounds",
        ));
    }

    let total_area: f64 = extents.iter().map(|e| e[0].max(1e-6) * e[1].max(1e-6)).sum();
    let max_w = extents.iter().map(|e| e[0]).fold(0.0f64, f64::max).max(1e-6);
    let max_h = extents.iter().map(|e| e[1]).fold(0.0f64, f64::max).max(1e-6);
    let area_upper = ((bw * bh) / total_area.max(1e-12)).sqrt();
    let dim_upper = ((bw - 2.0 * margin).max(1e-6) / max_w).min((bh - 2.0 * margin).max(1e-6) / max_h);
    let mut hi = area_upper.min(dim_upper).max(1e-6);
    let mut lo = 0.0f64;

    let try_scale = |scale: f64| -> Option<Vec<[u32; 2]>> {
        let mut items = Vec::with_capacity(extents.len());
        for (id, e) in extents.iter().enumerate() {
            let iw = ((e[0] * scale / bw) * f64::from(bin_w)).ceil().max(1.0) as u32;
            let ih = ((e[1] * scale / bh) * f64::from(bin_h)).ceil().max(1.0) as u32;
            let w = iw.saturating_add(pad_cells.saturating_mul(2));
            let h = ih.saturating_add(pad_cells.saturating_mul(2));
            if w > bin_w || h > bin_h {
                return None;
            }
            items.push(PackItem { w, h, id });
        }
        skyline_pack_bin(&items, bin_w, bin_h)
    };

    // Shrink upper bound until a feasible layout exists (handles very high island counts).
    let mut best_placed = None;
    let mut best_scale = 0.0;
    if let Some(p) = try_scale(hi) {
        best_placed = Some(p);
        best_scale = hi;
        lo = hi;
    } else {
        let mut probe = hi;
        for _ in 0..32 {
            probe *= 0.5;
            if let Some(p) = try_scale(probe) {
                lo = probe;
                hi = probe * 2.0;
                best_placed = Some(p);
                best_scale = probe;
                break;
            }
        }
    }
    if best_placed.is_none() {
        return Err(UvError::invalid_input(
            "could not pack UV islands with the requested margin",
        ));
    }

    // 22 binary search iterations refine uniform scale to ~2e-7 relative precision.
    for _ in 0..22 {
        let mid = 0.5 * (lo + hi);
        if let Some(p) = try_scale(mid) {
            lo = mid;
            best_scale = mid;
            best_placed = Some(p);
        } else {
            hi = mid;
        }
    }

    let placed = best_placed.ok_or_else(|| UvError::invalid_input("pack failed"))?;
    let mut origins = Vec::with_capacity(extents.len());
    let mut covered_area = 0.0f64;
    for (idx, &[px, py]) in placed.iter().enumerate() {
        let u = bounds[0] + (f64::from(px + pad_cells) / f64::from(bin_w)) * bw;
        let v = bounds[1] + (f64::from(py + pad_cells) / f64::from(bin_h)) * bh;
        origins.push([u, v]);
        covered_area += (extents[idx][0] * best_scale) * (extents[idx][1] * best_scale);
    }
    let fill_ratio = (covered_area / (bw * bh)).clamp(0.0, 1.0);
    Ok((best_scale, origins, fill_ratio))
}

// ---------------------------------------------------------------------------------------------
// Auto unwrap: angle-based normal cones + seam-guided LSCM

fn settle_chart(
    mut list: Vec<usize>,
    seed: usize,
    normals: &[Vec3],
    areas: &[f64],
    chart_of: &mut [Option<usize>],
) -> (Vec<usize>, Vec3) {
    let own = if normals[seed] != Vec3::ZERO {
        normals[seed]
    } else {
        Vec3::Y
    };
    let normal_of = |list: &[usize]| {
        let sum: Vec3 = list
            .iter()
            .map(|&t| normals[t] * areas[t].max(1e-12) as f32)
            .sum();
        if sum.length_squared() > 0.0 {
            sum.normalize()
        } else {
            own
        }
    };
    let passes = |t: usize, n: Vec3| normals[t] == Vec3::ZERO || normals[t].dot(n) >= EJECT_COS;
    let mut n = normal_of(&list);
    for _ in 0..8 {
        let before = list.len();
        list.retain(|&t| {
            let keep = t == seed || passes(t, n);
            if !keep {
                chart_of[t] = None;
            }
            keep
        });
        if list.len() == before {
            break;
        }
        n = normal_of(&list);
    }
    if list.iter().all(|&t| passes(t, n)) {
        return (list, n);
    }
    for &t in &list {
        if t != seed {
            chart_of[t] = None;
        }
    }
    (vec![seed], own)
}

fn segment_angle_based(
    subset: &[usize],
    adj: &[Vec<usize>],
    normals: &[Vec3],
    areas: &[f64],
    cos_max: f32,
) -> Vec<(Vec<usize>, Vec3)> {
    let in_subset: BTreeSet<usize> = subset.iter().copied().collect();
    let mut order = subset.to_vec();
    order.sort_by(|&a, &b| areas[b].total_cmp(&areas[a]).then(a.cmp(&b)));
    let mut chart_of: Vec<Option<usize>> = vec![None; normals.len()];
    let mut charts = Vec::new();
    loop {
        let mut progressed = false;
        for &seed in &order {
            if chart_of[seed].is_some() {
                continue;
            }
            progressed = true;
            let c = charts.len();
            chart_of[seed] = Some(c);
            let mut list = vec![seed];
            let mut sum = normals[seed] * areas[seed].max(1e-12) as f32;
            let mut queue = VecDeque::from([seed]);
            while let Some(t) = queue.pop_front() {
                for &o in &adj[t] {
                    if !in_subset.contains(&o) || chart_of[o].is_some() {
                        continue;
                    }
                    let n = normals[o];
                    let avg = sum.normalize_or_zero();
                    if n != Vec3::ZERO && n.dot(avg) < cos_max {
                        continue;
                    }
                    chart_of[o] = Some(c);
                    list.push(o);
                    sum += n * areas[o] as f32;
                    queue.push_back(o);
                }
            }
            let (mut settled, final_n) = settle_chart(list, seed, normals, areas, &mut chart_of);
            settled.sort_unstable();
            charts.push((settled, final_n));
        }
        if !progressed {
            break;
        }
    }
    charts
}

/// Projects `triangles` onto the orthonormal plane perpendicular to `n`.
pub(super) fn project_chart_planar(
    mesh: &EditMesh,
    triangles: &[usize],
    n: Vec3,
    welded: &[u32],
) -> BTreeMap<u32, DVec2> {
    let n = if n.length_squared() > 0.0 {
        n.normalize()
    } else {
        Vec3::Y
    };
    let helper = if n.x.abs() < 0.9 { Vec3::X } else { Vec3::Y };
    let u_axis = n.cross(helper).normalize().as_dvec3();
    let v_axis = n.as_dvec3().cross(u_axis);
    let mut out = BTreeMap::new();
    for &t in triangles {
        for &v in &mesh.triangles[t] {
            let w = welded[v as usize];
            out.entry(w).or_insert_with(|| {
                let p = Vec3::from_array(mesh.positions[v as usize]).as_dvec3();
                DVec2::new(p.dot(u_axis), p.dot(v_axis))
            });
        }
    }
    out
}

/// Least Squares Conformal Map (Lévy et al. 2002) for a single seam-bounded chart with open
/// boundary, solved via deterministic sparse Conjugate Gradient on normal equations `A^T A x = A^T b`.
/// Returns `None` if the chart has no boundary or collapses, signaling planar fallback.
pub(super) fn solve_chart_lscm(
    mesh: &EditMesh,
    triangles: &[usize],
    welded: &[u32],
) -> Option<BTreeMap<u32, DVec2>> {
    if triangles.len() < 2 {
        return None;
    }
    // Map global welded vertex ids in this chart to dense local ids 0..n_verts.
    let mut w_to_local: BTreeMap<u32, usize> = BTreeMap::new();
    let mut local_pos: Vec<DVec3> = Vec::new();
    let mut local_w: Vec<u32> = Vec::new();
    let mut local_tris: Vec<[usize; 3]> = Vec::with_capacity(triangles.len());
    let mut edge_count: BTreeMap<(usize, usize), usize> = BTreeMap::new();

    for &t in triangles {
        let tri = mesh.triangles[t];
        let mut lt = [0usize; 3];
        for k in 0..3 {
            let vi = tri[k] as usize;
            let w = welded[vi];
            let next = local_pos.len();
            let lid = *w_to_local.entry(w).or_insert_with(|| {
                local_pos.push(Vec3::from_array(mesh.positions[vi]).as_dvec3());
                local_w.push(w);
                next
            });
            lt[k] = lid;
        }
        if lt[0] == lt[1] || lt[1] == lt[2] || lt[2] == lt[0] {
            continue;
        }
        for k in 0..3 {
            let a = lt[k];
            let b = lt[(k + 1) % 3];
            *edge_count.entry((a.min(b), a.max(b))).or_insert(0) += 1;
        }
        local_tris.push(lt);
    }
    let n_verts = local_pos.len();
    if n_verts < 3 || local_tris.is_empty() {
        return None;
    }

    // Collect boundary vertices (incident to any edge used by exactly 1 triangle in this chart).
    let mut boundary_set = BTreeSet::new();
    for (&(a, b), &cnt) in &edge_count {
        if cnt == 1 {
            boundary_set.insert(a);
            boundary_set.insert(b);
        }
    }
    let boundary: Vec<usize> = boundary_set.into_iter().collect();
    if boundary.len() < 2 {
        return None;
    }

    // Pick the two farthest boundary vertices deterministically as pinned anchors.
    let mut pin_a = boundary[0];
    let mut pin_b = boundary[1];
    let mut best_d2 = -1.0f64;
    for i in 0..boundary.len() {
        let a = boundary[i];
        for &b in &boundary[(i + 1)..] {
            let d2 = (local_pos[a] - local_pos[b]).length_squared();
            if d2 > best_d2 {
                best_d2 = d2;
                pin_a = a;
                pin_b = b;
            }
        }
    }
    if best_d2 <= 1e-18 {
        return None;
    }

    // Free variables: each unpinned vertex `i` has two unknowns `(u_i, v_i)`.
    let mut free_of: Vec<Option<usize>> = vec![None; n_verts];
    let mut n_free_verts = 0usize;
    for (i, slot) in free_of.iter_mut().enumerate() {
        if i != pin_a && i != pin_b {
            *slot = Some(n_free_verts);
            n_free_verts += 1;
        }
    }
    let dim = n_free_verts * 2;
    if dim == 0 {
        let mut out = BTreeMap::new();
        out.insert(local_w[pin_a], DVec2::ZERO);
        out.insert(local_w[pin_b], DVec2::X);
        return Some(out);
    }

    // Assemble symmetric positive-definite normal matrix N = A^T A and rhs = A^T b.
    let mut normal_mat: Vec<BTreeMap<usize, f64>> = vec![BTreeMap::new(); dim];
    let mut rhs = vec![0.0f64; dim];
    let mut add_row = |entries: &[(usize, f64)], b_val: f64| {
        for &(i, vi) in entries {
            rhs[i] += vi * b_val;
            for &(j, vj) in entries {
                *normal_mat[i].entry(j).or_insert(0.0) += vi * vj;
            }
        }
    };

    let pin_uv = |v: usize| -> Option<[f64; 2]> {
        if v == pin_a {
            Some([0.0, 0.0])
        } else if v == pin_b {
            Some([1.0, 0.0])
        } else {
            None
        }
    };

    let mut valid_tris = 0usize;
    for &[i0, i1, i2] in &local_tris {
        let p0 = local_pos[i0];
        let e1 = local_pos[i1] - p0;
        let e2 = local_pos[i2] - p0;
        let l1 = e1.length();
        if l1 <= 1e-12 {
            continue;
        }
        let t1 = e1 / l1;
        let normal = e1.cross(e2);
        let twice_area = normal.length();
        if twice_area <= 1e-14 {
            continue;
        }
        let t2 = (normal / twice_area).cross(t1);
        let (x0, y0) = (0.0, 0.0);
        let (x1, y1) = (l1, 0.0);
        let (x2, y2) = (e2.dot(t1), e2.dot(t2));
        let inv = 1.0 / twice_area.sqrt();
        // Lévy et al. 2002 conformal coefficients: w_k = (dx_k, dy_k) / sqrt(2 * area).
        let coef = [
            ((x2 - x1) * inv, (y2 - y1) * inv),
            ((x0 - x2) * inv, (y0 - y2) * inv),
            ((x1 - x0) * inv, (y1 - y0) * inv),
        ];
        let verts = [i0, i1, i2];
        // Equation 1 (real): sum (dx_k * u_k - dy_k * v_k) = 0
        // Equation 2 (imag): sum (dy_k * u_k + dx_k * v_k) = 0
        let mut r1: Vec<(usize, f64)> = Vec::with_capacity(6);
        let mut b1 = 0.0f64;
        let mut r2: Vec<(usize, f64)> = Vec::with_capacity(6);
        let mut b2 = 0.0f64;
        for (v, &(dx, dy)) in verts.iter().zip(&coef) {
            if let Some([pu, pv]) = pin_uv(*v) {
                b1 -= dx * pu - dy * pv;
                b2 -= dy * pu + dx * pv;
            } else if let Some(fi) = free_of[*v] {
                let ui = fi * 2;
                let vi = ui + 1;
                if dx != 0.0 {
                    r1.push((ui, dx));
                    r2.push((vi, dx));
                }
                if dy != 0.0 {
                    r1.push((vi, -dy));
                    r2.push((ui, dy));
                }
            }
        }
        add_row(&r1, b1);
        add_row(&r2, b2);
        valid_tris += 1;
    }
    if valid_tris == 0 {
        return None;
    }

    // Small diagonal regularization prevents singular breakdown on disconnected vertices.
    for (i, row) in normal_mat.iter_mut().enumerate() {
        *row.entry(i).or_insert(0.0) += 1e-12;
    }

    // Deterministic Conjugate Gradient solver.
    let matvec = |x: &[f64], out: &mut [f64]| {
        for (i, row) in normal_mat.iter().enumerate() {
            let mut sum = 0.0;
            for (&j, &a) in row {
                sum += a * x[j];
            }
            out[i] = sum;
        }
    };
    let dot = |a: &[f64], b: &[f64]| -> f64 { a.iter().zip(b).map(|(x, y)| x * y).sum() };

    let mut x = vec![0.0f64; dim];
    let mut r = rhs.clone();
    let mut p = r.clone();
    let mut ap = vec![0.0f64; dim];
    let mut rs_old = dot(&r, &r);
    let max_iter = (dim * 4).clamp(128, 2048);
    if rs_old > 1e-24 {
        for _ in 0..max_iter {
            matvec(&p, &mut ap);
            let denom = dot(&p, &ap);
            if denom.abs() <= 1e-30 || !denom.is_finite() {
                break;
            }
            let alpha = rs_old / denom;
            for i in 0..dim {
                x[i] += alpha * p[i];
                r[i] -= alpha * ap[i];
            }
            let rs_new = dot(&r, &r);
            if !rs_new.is_finite() {
                return None;
            }
            if rs_new <= 1e-18 {
                break;
            }
            let beta = rs_new / rs_old;
            for i in 0..dim {
                p[i] = r[i] + beta * p[i];
            }
            rs_old = rs_new;
        }
    }

    let mut uv_local = vec![DVec2::ZERO; n_verts];
    uv_local[pin_a] = DVec2::ZERO;
    uv_local[pin_b] = DVec2::X;
    for (i, slot) in free_of.iter().enumerate() {
        if let Some(fi) = slot {
            let u = x[fi * 2];
            let v = x[fi * 2 + 1];
            if !(u.is_finite() && v.is_finite()) {
                return None;
            }
            uv_local[i] = DVec2::new(u, v);
        }
    }

    // Verify orientation and non-degeneracy.
    let mut signed_sum = 0.0f64;
    let mut abs_sum = 0.0f64;
    for &[i0, i1, i2] in &local_tris {
        let a = uv_local[i0];
        let b = uv_local[i1];
        let c = uv_local[i2];
        let s = 0.5 * (b - a).perp_dot(c - a);
        signed_sum += s;
        abs_sum += s.abs();
    }
    if abs_sum <= 1e-12 {
        return None;
    }
    if signed_sum < 0.0 {
        for uv in &mut uv_local {
            uv.y = -uv.y;
        }
    }
    // Check flipped triangle share after orientation fix.
    let flipped = local_tris
        .iter()
        .filter(|&&[i0, i1, i2]| {
            let s = 0.5 * (uv_local[i1] - uv_local[i0]).perp_dot(uv_local[i2] - uv_local[i0]);
            s < -1e-9
        })
        .count();
    if flipped * 4 > local_tris.len() {
        return None;
    }

    let mut out = BTreeMap::new();
    for (lid, &w) in local_w.iter().enumerate() {
        out.insert(w, uv_local[lid]);
    }
    Some(out)
}

/// Automatically unwraps `channel` respecting marked seams, splits vertices along chart seams
/// across all UV channels, and packs the resulting islands into `[0, 1]^2`.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::INVALID_INPUT`],
/// [`super::codes::LIMIT_REACHED`].
pub fn run_auto_unwrap(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    method: UnwrapMethod,
    angle_limit_deg: f32,
    margin: f32,
) -> Result<(EditMesh, ModelUvData, UnwrapReport), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::auto_unwrap").entered();
    let _ = channel_ref(mesh, uv_data, channel)?;
    if mesh.triangles.is_empty() {
        return Err(UvError::invalid_input("cannot unwrap a mesh with no triangles"));
    }
    if !(angle_limit_deg.is_finite() && (1.0..=180.0).contains(&angle_limit_deg)) {
        return Err(UvError::invalid_input(format!(
            "angle_limit_deg {angle_limit_deg} must be finite in 1..=180"
        )));
    }
    if !(margin.is_finite() && (0.0..=MAX_UV_MARGIN).contains(&margin)) {
        return Err(UvError::invalid_input(format!(
            "margin {margin} must be finite in 0..={MAX_UV_MARGIN}"
        )));
    }

    let welded = weld_positions(&mesh.positions);
    let mut seam_welded: BTreeSet<(u32, u32)> = BTreeSet::new();
    for &(a, b) in &uv_data.seams {
        if (a as usize) < welded.len() && (b as usize) < welded.len() {
            let wa = welded[a as usize];
            let wb = welded[b as usize];
            if wa != wb {
                seam_welded.insert((wa.min(wb), wa.max(wb)));
            }
        }
    }

    // Build non-seam triangle adjacency, per-triangle normals and 3D areas.
    let mut edge_tris: BTreeMap<(u32, u32), Vec<usize>> = BTreeMap::new();
    let mut normals = Vec::with_capacity(mesh.triangles.len());
    let mut areas = Vec::with_capacity(mesh.triangles.len());
    for (t, tri) in mesh.triangles.iter().enumerate() {
        let p0 = Vec3::from_array(mesh.positions[tri[0] as usize]);
        let p1 = Vec3::from_array(mesh.positions[tri[1] as usize]);
        let p2 = Vec3::from_array(mesh.positions[tri[2] as usize]);
        let cross = (p1 - p0).cross(p2 - p0);
        areas.push(0.5 * f64::from(cross.length()));
        normals.push(cross.normalize_or_zero());
        for k in 0..3 {
            let wa = welded[tri[k] as usize];
            let wb = welded[tri[(k + 1) % 3] as usize];
            if wa != wb {
                let key = (wa.min(wb), wa.max(wb));
                if !seam_welded.contains(&key) {
                    edge_tris.entry(key).or_default().push(t);
                }
            }
        }
    }
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); mesh.triangles.len()];
    for list in edge_tris.values() {
        for i in 0..list.len() {
            for &tj in &list[(i + 1)..] {
                let ti = list[i];
                adj[ti].push(tj);
                adj[tj].push(ti);
            }
        }
    }
    for list in &mut adj {
        list.sort_unstable();
        list.dedup();
    }

    let backend = match method {
        UnwrapMethod::Fast => Some(AtlasBackend::Xatlas),
        UnwrapMethod::Foil => Some(AtlasBackend::Foil),
        UnwrapMethod::AngleBased | UnwrapMethod::Conformal => None,
    };
    if let Some(backend) = backend {
        return super::tools::run_auto_unwrap_fast(mesh, uv_data, channel, margin, backend);
    }
    let cos_max = angle_limit_deg.to_radians().cos();
    let all_tris: Vec<usize> = (0..mesh.triangles.len()).collect();

    // Segment into charts.
    let charts: Vec<(Vec<usize>, Vec3)> = match method {
        UnwrapMethod::Fast | UnwrapMethod::Foil => unreachable!(),
        UnwrapMethod::AngleBased => segment_angle_based(&all_tris, &adj, &normals, &areas, cos_max),
        UnwrapMethod::Conformal => {
            // Find connected components separated solely by seams; closed components without
            // boundary fall back to angle segmentation so they can unfold.
            let mut visited = vec![false; mesh.triangles.len()];
            let mut out = Vec::new();
            for seed in 0..mesh.triangles.len() {
                if visited[seed] {
                    continue;
                }
                visited[seed] = true;
                let mut q = VecDeque::from([seed]);
                let mut comp = Vec::new();
                while let Some(t) = q.pop_front() {
                    comp.push(t);
                    for &nb in &adj[t] {
                        if !visited[nb] {
                            visited[nb] = true;
                            q.push_back(nb);
                        }
                    }
                }
                comp.sort_unstable();
                // Check if this component has at least one boundary edge.
                let mut comp_edges: BTreeMap<(u32, u32), usize> = BTreeMap::new();
                for &t in &comp {
                    let tri = mesh.triangles[t];
                    for k in 0..3 {
                        let wa = welded[tri[k] as usize];
                        let wb = welded[tri[(k + 1) % 3] as usize];
                        if wa != wb {
                            *comp_edges.entry((wa.min(wb), wa.max(wb))).or_insert(0) += 1;
                        }
                    }
                }
                let has_boundary = comp_edges.values().any(|&c| c == 1);
                if has_boundary {
                    let sum: Vec3 = comp
                        .iter()
                        .map(|&t| normals[t] * areas[t].max(1e-12) as f32)
                        .sum();
                    out.push((comp, sum.normalize_or_zero()));
                } else {
                    out.extend(segment_angle_based(&comp, &adj, &normals, &areas, cos_max));
                }
            }
            out
        }
    };

    // Parameterize each chart into local metric coordinates aligned to its min-area box.
    let mut group_of_tri = vec![0usize; mesh.triangles.len()];
    let mut chart_uvs: Vec<BTreeMap<u32, DVec2>> = Vec::with_capacity(charts.len());
    let mut chart_extents: Vec<[f64; 2]> = Vec::with_capacity(charts.len());

    for (cid, (tris, avg_n)) in charts.iter().enumerate() {
        for &t in tris {
            group_of_tri[t] = cid;
        }
        let mut local_map = match method {
            UnwrapMethod::Fast | UnwrapMethod::Foil => unreachable!(),
            UnwrapMethod::AngleBased => project_chart_planar(mesh, tris, *avg_n, &welded),
            UnwrapMethod::Conformal => solve_chart_lscm(mesh, tris, &welded)
                .unwrap_or_else(|| project_chart_planar(mesh, tris, *avg_n, &welded)),
        };
        // Equalize chart UV area to 3D surface area for uniform texel density.
        let area_3d: f64 = tris.iter().map(|&t| areas[t]).sum();
        let area_uv: f64 = tris
            .iter()
            .map(|&t| {
                let tri = mesh.triangles[t];
                let a = local_map[&welded[tri[0] as usize]];
                let b = local_map[&welded[tri[1] as usize]];
                let c = local_map[&welded[tri[2] as usize]];
                0.5 * (b - a).perp_dot(c - a).abs()
            })
            .sum();
        if area_3d > 1e-12 && area_uv > 1e-12 {
            let s = (area_3d / area_uv).sqrt();
            for p in local_map.values_mut() {
                *p *= s;
            }
        }
        let keys: Vec<u32> = local_map.keys().copied().collect();
        let mut pts: Vec<DVec2> = keys.iter().map(|k| local_map[k]).collect();
        let extent = align_min_area_box(&mut pts);
        for (k, p) in keys.into_iter().zip(pts) {
            local_map.insert(k, p);
        }
        chart_uvs.push(local_map);
        chart_extents.push(extent);
    }

    // Pack charts into [0, 1]^2 with `margin`.
    let (scale, origins, fill_ratio) =
        pack_extents_into_bounds(&chart_extents, f64::from(margin), [0.0, 0.0, 1.0, 1.0])?;

    // Split vertices along chart boundaries across ALL channels, preserving untouched channels.
    let old_vertex_count = mesh.positions.len();
    let (mut next_mesh, mut next_uv) = split_mesh_by_triangle_groups(mesh, uv_data, &group_of_tri)?;
    let split_vertices = next_mesh.positions.len().saturating_sub(old_vertex_count);

    // Map each split vertex to its chart's packed UV via old welded position key.
    let mut pos_to_old_w: BTreeMap<[u32; 3], u32> = BTreeMap::new();
    for (i, &p) in mesh.positions.iter().enumerate() {
        pos_to_old_w.entry(pos_key(p)).or_insert(welded[i]);
    }
    let next_positions = next_mesh.positions.clone();
    let next_tris = next_mesh.triangles.clone();
    let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
    for (t, tri) in next_tris.iter().enumerate() {
        let cid = group_of_tri[t];
        let origin = origins[cid];
        let local_map = &chart_uvs[cid];
        for &vi in tri {
            let old_w = pos_to_old_w[&pos_key(next_positions[vi as usize])];
            let p = local_map.get(&old_w).copied().unwrap_or(DVec2::ZERO);
            target[vi as usize] = [(origin[0] + p.x * scale) as f32, (origin[1] + p.y * scale) as f32];
        }
    }

    let report = UnwrapReport {
        islands: charts.len(),
        split_vertices,
        fill_ratio: fill_ratio as f32,
    };
    Ok((next_mesh, next_uv, report))
}

// ---------------------------------------------------------------------------------------------
// Island selection + packing, alignment, distribution, and transforms

/// Resolves target island indices (`None` -> all islands) and validates every index.
pub(super) fn select_target_islands(
    islands: &[UvIsland],
    requested: Option<&[usize]>,
) -> Result<Vec<usize>, UvError> {
    if islands.is_empty() {
        return Err(UvError::bad_selection("the UV channel has no islands"));
    }
    match requested {
        None => Ok((0..islands.len()).collect()),
        Some(list) => {
            if list.is_empty() {
                return Err(UvError::bad_selection("no UV islands specified"));
            }
            let mut set = BTreeSet::new();
            for &id in list {
                if id >= islands.len() {
                    return Err(UvError::bad_selection(format!(
                        "UV island {id} is out of range (0..{})",
                        islands.len()
                    )));
                }
                set.insert(id);
            }
            Ok(set.into_iter().collect())
        }
    }
}

/// Ensures vertices belonging to target islands are not shared with non-target triangles so
/// editing a subset of islands never drags untouched islands.
pub(super) fn isolate_islands(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    islands: &[UvIsland],
    target_ids: &[usize],
) -> Result<IsolatedIslands, UvError> {
    let mut group_of_tri = vec![0usize; mesh.triangles.len()];
    for (slot, &id) in target_ids.iter().enumerate() {
        for &t in &islands[id].triangles {
            group_of_tri[t as usize] = slot + 1;
        }
    }
    let (next_mesh, next_uv) = split_mesh_by_triangle_groups(mesh, uv_data, &group_of_tri)?;
    let mut verts_per_target: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); target_ids.len()];
    for (t, tri) in next_mesh.triangles.iter().enumerate() {
        let g = group_of_tri[t];
        if g > 0 {
            verts_per_target[g - 1].extend(tri.iter().copied());
        }
    }
    let out_verts: Vec<Vec<u32>> = verts_per_target
        .into_iter()
        .map(|s| s.into_iter().collect())
        .collect();
    Ok((next_mesh, next_uv, out_verts))
}

/// Options controlling [`run_pack_islands`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PackOptions {
    /// Gutter padding on every side of each island in UV units (`0..=MAX_UV_MARGIN`).
    pub margin: f32,
    /// Rotate each island to its minimum-area enclosing rectangle before packing.
    pub rotate: bool,
    /// Equalize texel density across islands by 3D surface area before packing.
    pub rescale: bool,
    /// Target UV rectangle `[u_min, v_min, u_max, v_max]`.
    pub bounds: [f32; 4],
}

impl Default for PackOptions {
    fn default() -> Self {
        Self {
            margin: super::DEFAULT_UV_MARGIN,
            rotate: true,
            rescale: true,
            bounds: [0.0, 0.0, 1.0, 1.0],
        }
    }
}

/// Packs selected (or all) UV islands into `options.bounds` using Skyline Bottom-Left bin packing.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::INVALID_INPUT`], [`super::codes::LIMIT_REACHED`].
pub fn run_pack_islands(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    requested_islands: Option<&[usize]>,
    options: PackOptions,
) -> Result<(EditMesh, ModelUvData, PackReport), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::pack_islands").entered();
    let PackOptions {
        margin,
        rotate,
        rescale,
        bounds,
    } = options;
    if !(margin.is_finite() && (0.0..=MAX_UV_MARGIN).contains(&margin)) {
        return Err(UvError::invalid_input(format!(
            "margin {margin} must be finite in 0..={MAX_UV_MARGIN}"
        )));
    }
    if bounds.iter().any(|v| !v.is_finite()) || bounds[2] <= bounds[0] || bounds[3] <= bounds[1] {
        return Err(UvError::invalid_input(
            "pack bounds must satisfy u_min < u_max and v_min < v_max",
        ));
    }
    let uvs = channel_ref(mesh, uv_data, channel)?;
    let islands = find_islands(mesh, uvs);
    let target_ids = select_target_islands(&islands, requested_islands)?;
    let (mut next_mesh, mut next_uv, verts_per_target) =
        isolate_islands(mesh, uv_data, &islands, &target_ids)?;

    let mut local_pts: Vec<Vec<DVec2>> = Vec::with_capacity(target_ids.len());
    let mut extents: Vec<[f64; 2]> = Vec::with_capacity(target_ids.len());
    {
        let cur_uvs = channel_ref(&next_mesh, &next_uv, channel)?;
        for (slot, &id) in target_ids.iter().enumerate() {
            let verts = &verts_per_target[slot];
            let mut pts: Vec<DVec2> = verts
                .iter()
                .map(|&vi| {
                    let uv = cur_uvs[vi as usize];
                    DVec2::new(f64::from(uv[0]), f64::from(uv[1]))
                })
                .collect();
            if rescale {
                let isl = &islands[id];
                if isl.area_3d > 1e-12 && isl.area_uv > 1e-12 {
                    let s = (f64::from(isl.area_3d) / f64::from(isl.area_uv)).sqrt();
                    for p in &mut pts {
                        *p *= s;
                    }
                }
            }
            let extent = if rotate {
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
            extents.push(extent);
        }
    }

    let bounds_f64 = bounds.map(f64::from);
    let (scale, origins, fill_ratio) = pack_extents_into_bounds(&extents, f64::from(margin), bounds_f64)?;
    let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
    for (slot, verts) in verts_per_target.iter().enumerate() {
        let origin = origins[slot];
        for (&vi, &p) in verts.iter().zip(&local_pts[slot]) {
            target[vi as usize] = [(origin[0] + p.x * scale) as f32, (origin[1] + p.y * scale) as f32];
        }
    }

    let report = PackReport {
        islands: target_ids.len(),
        scale: scale as f32,
        fill_ratio: fill_ratio as f32,
    };
    Ok((next_mesh, next_uv, report))
}

/// Aligns target UV islands relative to their combined bounding box, or relative to `[0, 1]^2`
/// when `to_bounds` is true or only one island is targeted.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::LIMIT_REACHED`].
pub fn run_align_islands(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    requested_islands: Option<&[usize]>,
    mode: UvAlign,
    to_bounds: bool,
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    let uvs = channel_ref(mesh, uv_data, channel)?;
    let islands = find_islands(mesh, uvs);
    let target_ids = select_target_islands(&islands, requested_islands)?;

    let (ref_min, ref_max) = if to_bounds || target_ids.len() == 1 {
        ([0.0f32, 0.0], [1.0f32, 1.0])
    } else {
        let mut rmin = [f32::INFINITY; 2];
        let mut rmax = [f32::NEG_INFINITY; 2];
        for &id in &target_ids {
            let isl = &islands[id];
            rmin[0] = rmin[0].min(isl.bounds_min[0]);
            rmin[1] = rmin[1].min(isl.bounds_min[1]);
            rmax[0] = rmax[0].max(isl.bounds_max[0]);
            rmax[1] = rmax[1].max(isl.bounds_max[1]);
        }
        (rmin, rmax)
    };
    let ref_center = [0.5 * (ref_min[0] + ref_max[0]), 0.5 * (ref_min[1] + ref_max[1])];

    let (mut next_mesh, mut next_uv, verts_per_target) =
        isolate_islands(mesh, uv_data, &islands, &target_ids)?;
    let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
    for (slot, &id) in target_ids.iter().enumerate() {
        let isl = &islands[id];
        let cx = 0.5 * (isl.bounds_min[0] + isl.bounds_max[0]);
        let cy = 0.5 * (isl.bounds_min[1] + isl.bounds_max[1]);
        let delta = match mode {
            UvAlign::Left => [ref_min[0] - isl.bounds_min[0], 0.0],
            UvAlign::Right => [ref_max[0] - isl.bounds_max[0], 0.0],
            UvAlign::CenterH => [ref_center[0] - cx, 0.0],
            UvAlign::Bottom => [0.0, ref_min[1] - isl.bounds_min[1]],
            UvAlign::Top => [0.0, ref_max[1] - isl.bounds_max[1]],
            UvAlign::CenterV => [0.0, ref_center[1] - cy],
        };
        for &vi in &verts_per_target[slot] {
            target[vi as usize][0] += delta[0];
            target[vi as usize][1] += delta[1];
        }
    }
    Ok((next_mesh, next_uv, target_ids.len()))
}

/// Evenly distributes at least 3 UV islands along U or V (by equal bounding-box gaps or equal
/// center spacing).
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`] when fewer than 3 islands
/// are targeted, [`super::codes::LIMIT_REACHED`].
pub fn run_distribute_islands(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    requested_islands: Option<&[usize]>,
    mode: UvDistribute,
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    let uvs = channel_ref(mesh, uv_data, channel)?;
    let islands = find_islands(mesh, uvs);
    let target_ids = select_target_islands(&islands, requested_islands)?;
    if target_ids.len() < 3 {
        return Err(UvError::bad_selection(format!(
            "distribute requires at least 3 UV islands (got {})",
            target_ids.len()
        )));
    }

    let axis = match mode {
        UvDistribute::Horizontal | UvDistribute::HorizontalCenters => 0usize,
        UvDistribute::Vertical | UvDistribute::VerticalCenters => 1usize,
    };
    let by_centers = matches!(
        mode,
        UvDistribute::HorizontalCenters | UvDistribute::VerticalCenters
    );

    // Sort target slots by island center along `axis` (tie-break by island id).
    let mut order: Vec<usize> = (0..target_ids.len()).collect();
    order.sort_by(|&a, &b| {
        let ia = &islands[target_ids[a]];
        let ib = &islands[target_ids[b]];
        let ca = 0.5 * (ia.bounds_min[axis] + ia.bounds_max[axis]);
        let cb = 0.5 * (ib.bounds_min[axis] + ib.bounds_max[axis]);
        ca.total_cmp(&cb).then(target_ids[a].cmp(&target_ids[b]))
    });

    let first = &islands[target_ids[order[0]]];
    let last = &islands[target_ids[*order.last().ok_or_else(|| UvError::bad_selection("empty"))?]];

    let mut deltas = vec![0.0f32; target_ids.len()];
    let count = order.len();
    if by_centers {
        let start_c = 0.5 * (first.bounds_min[axis] + first.bounds_max[axis]);
        let end_c = 0.5 * (last.bounds_min[axis] + last.bounds_max[axis]);
        let step = (end_c - start_c) / (count - 1) as f32;
        for (rank, &slot) in order.iter().enumerate() {
            let isl = &islands[target_ids[slot]];
            let cur_c = 0.5 * (isl.bounds_min[axis] + isl.bounds_max[axis]);
            let want_c = start_c + step * rank as f32;
            deltas[slot] = want_c - cur_c;
        }
    } else {
        let total_span = last.bounds_max[axis] - first.bounds_min[axis];
        let sum_sizes: f32 = order
            .iter()
            .map(|&slot| {
                let isl = &islands[target_ids[slot]];
                isl.bounds_max[axis] - isl.bounds_min[axis]
            })
            .sum();
        let gap = (total_span - sum_sizes) / (count - 1) as f32;
        let mut cursor = first.bounds_min[axis];
        for &slot in &order {
            let isl = &islands[target_ids[slot]];
            let size = isl.bounds_max[axis] - isl.bounds_min[axis];
            deltas[slot] = cursor - isl.bounds_min[axis];
            cursor += size + gap;
        }
    }

    let (mut next_mesh, mut next_uv, verts_per_target) =
        isolate_islands(mesh, uv_data, &islands, &target_ids)?;
    let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
    for (slot, verts) in verts_per_target.iter().enumerate() {
        let d = deltas[slot];
        for &vi in verts {
            target[vi as usize][axis] += d;
        }
    }
    Ok((next_mesh, next_uv, target_ids.len()))
}

fn validate_transform(params: UvTransformParams) -> Result<(), UvError> {
    let vals = [
        params.translate[0],
        params.translate[1],
        params.rotate_deg,
        params.scale[0],
        params.scale[1],
    ];
    if vals.iter().any(|v| !v.is_finite()) {
        return Err(UvError::invalid_input("transform parameters must be finite"));
    }
    if let Some(p) = params.pivot
        && p.iter().any(|v| !v.is_finite())
    {
        return Err(UvError::invalid_input("transform pivot must be finite"));
    }
    Ok(())
}

fn apply_transform_to_vertices(
    uvs: &mut [[f32; 2]],
    vertices: &[u32],
    params: UvTransformParams,
) -> Result<usize, UvError> {
    validate_transform(params)?;
    if vertices.is_empty() {
        return Err(UvError::bad_selection("no UV vertices to transform"));
    }
    let mut bmin = [f32::INFINITY; 2];
    let mut bmax = [f32::NEG_INFINITY; 2];
    for &vi in vertices {
        let Some(&uv) = uvs.get(vi as usize) else {
            return Err(UvError::bad_selection(format!(
                "vertex {vi} is out of range (0..{})",
                uvs.len()
            )));
        };
        bmin[0] = bmin[0].min(uv[0]);
        bmin[1] = bmin[1].min(uv[1]);
        bmax[0] = bmax[0].max(uv[0]);
        bmax[1] = bmax[1].max(uv[1]);
    }
    let pivot = params
        .pivot
        .unwrap_or([0.5 * (bmin[0] + bmax[0]), 0.5 * (bmin[1] + bmax[1])]);
    let (sin_a, cos_a) = det::sin_cos(params.rotate_deg.to_radians());
    for &vi in vertices {
        let uv = uvs[vi as usize];
        let lx = (uv[0] - pivot[0]) * params.scale[0];
        let ly = (uv[1] - pivot[1]) * params.scale[1];
        let rx = lx * cos_a - ly * sin_a;
        let ry = lx * sin_a + ly * cos_a;
        let nu = pivot[0] + rx + params.translate[0];
        let nv = pivot[1] + ry + params.translate[1];
        if !(nu.is_finite() && nv.is_finite()) {
            return Err(UvError::invalid_input("transform produced a non-finite UV"));
        }
        uvs[vi as usize] = [nu, nv];
    }
    Ok(vertices.len())
}

/// Applies `params` to `vertices` in `channel`.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::INVALID_INPUT`].
pub fn run_transform_uv_vertices(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    vertices: &[u32],
    params: UvTransformParams,
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    let mut next_mesh = mesh.clone();
    let mut next_uv = uv_data.clone();
    let unique: Vec<u32> = vertices
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
    let count = apply_transform_to_vertices(target, &unique, params)?;
    Ok((next_mesh, next_uv, count))
}

/// Applies `params` to `islands` in `channel` (isolating shared vertices first).
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::INVALID_INPUT`], [`super::codes::LIMIT_REACHED`].
pub fn run_transform_uv_islands(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    requested_islands: &[usize],
    params: UvTransformParams,
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    validate_transform(params)?;
    let uvs = channel_ref(mesh, uv_data, channel)?;
    let islands = find_islands(mesh, uvs);
    let target_ids = select_target_islands(&islands, Some(requested_islands))?;
    let (mut next_mesh, mut next_uv, verts_per_target) =
        isolate_islands(mesh, uv_data, &islands, &target_ids)?;
    let all_verts: Vec<u32> = verts_per_target
        .into_iter()
        .flatten()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
    let count = apply_transform_to_vertices(target, &all_verts, params)?;
    Ok((next_mesh, next_uv, count))
}

// ---------------------------------------------------------------------------------------------
// 2D UV view picking helpers (shared with the 2D UV canvas widget)

/// Picks the closest UV vertex within `radius_px` logical pixels of `pointer` in the 2D view.
#[must_use]
pub fn pick_uv_vertex(
    uvs: &[[f32; 2]],
    view: &UvView2D,
    rect_min: Vec2,
    rect_size: Vec2,
    pointer: Vec2,
    radius_px: f32,
) -> Option<u32> {
    let r2 = radius_px * radius_px;
    let mut best: Option<(f32, u32)> = None;
    for (i, &uv) in uvs.iter().enumerate() {
        let s = view.uv_to_screen(uv, rect_min, rect_size);
        let d2 = (s - pointer).length_squared();
        if d2 <= r2 && best.is_none_or(|(bd2, _)| d2 < bd2) {
            best = Some((d2, i as u32));
        }
    }
    best.map(|(_, idx)| idx)
}

pub(super) fn point_in_tri_2d(p: [f32; 2], a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> bool {
    let sign = |p1: [f32; 2], p2: [f32; 2], p3: [f32; 2]| {
        (p1[0] - p3[0]) * (p2[1] - p3[1]) - (p2[0] - p3[0]) * (p1[1] - p3[1])
    };
    let d1 = sign(p, a, b);
    let d2 = sign(p, b, c);
    let d3 = sign(p, c, a);
    let has_neg = (d1 < 0.0) || (d2 < 0.0) || (d3 < 0.0);
    let has_pos = (d1 > 0.0) || (d2 > 0.0) || (d3 > 0.0);
    !(has_neg && has_pos)
}

/// Picks the UV island under `pointer` in the 2D canvas (testing triangle interiors first).
#[must_use]
pub fn pick_uv_island(
    mesh: &EditMesh,
    uvs: &[[f32; 2]],
    islands: &[UvIsland],
    view: &UvView2D,
    rect_min: Vec2,
    rect_size: Vec2,
    pointer: Vec2,
) -> Option<usize> {
    if uvs.len() != mesh.positions.len() {
        return None;
    }
    let uv = view.screen_to_uv(pointer, rect_min, rect_size);
    for isl in islands {
        if uv[0] < isl.bounds_min[0]
            || uv[0] > isl.bounds_max[0]
            || uv[1] < isl.bounds_min[1]
            || uv[1] > isl.bounds_max[1]
        {
            continue;
        }
        for &t in &isl.triangles {
            let tri = mesh.triangles[t as usize];
            if point_in_tri_2d(
                uv,
                uvs[tri[0] as usize],
                uvs[tri[1] as usize],
                uvs[tri[2] as usize],
            ) {
                return Some(isl.id);
            }
        }
    }
    None
}

/// Returns every UV vertex whose screen position falls inside the screen rectangle `[min, max]`.
#[must_use]
pub fn box_select_uv_vertices(
    uvs: &[[f32; 2]],
    view: &UvView2D,
    rect_min: Vec2,
    rect_size: Vec2,
    box_min: Vec2,
    box_max: Vec2,
) -> Vec<u32> {
    let lo = box_min.min(box_max);
    let hi = box_min.max(box_max);
    let mut out = Vec::new();
    for (i, &uv) in uvs.iter().enumerate() {
        let s = view.uv_to_screen(uv, rect_min, rect_size);
        if s.x >= lo.x && s.x <= hi.x && s.y >= lo.y && s.y <= hi.y {
            out.push(i as u32);
        }
    }
    out
}
