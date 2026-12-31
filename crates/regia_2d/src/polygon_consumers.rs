// SPDX-License-Identifier: MPL-2.0
//! Runtime consumers for authored per-tile 2D polygons (`regia_2d::tile_data`, ADR-12836,
//! ADR-15808): 2D physics collision, walkable navigation, and light occlusion.
//!
//! Each tilemap entity's authored `regia.collision_polygons`, `regia.navigation_polygons` and
//! `regia.occlusion_polygons` are projected into world space (+Y up) through the map's
//! orientation, layer offsets, cell flip flags and entity `GlobalTransform`, normalized into
//! canonical winding (outer rings counter-clockwise, holes clockwise), partitioned into
//! deterministic 16×16-cell chunks, and published atomically to the built-in physics, navigation
//! and occlusion consumers as well as any registered [`PolygonConsumerAdapter`].

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};

use regia_core::glam::{DVec2, DVec3};
use regia_core::math::Affine3A;
use regia_ecs::prelude::*;
use regia_scene::GlobalTransform;

use crate::sprite::{SpriteAssets, TileMap};
use crate::tile_data::{MAX_SHAPE_COORD, TileDataError, TilePolygon, TileShapeKind, tile_polygons};
use crate::tilemap::{
    MapLayer, PropertyValue, TileCollision, TileFlags, TileMapAsset, TilesetDef, split_gid,
};

/// Cell span along each axis for one polygon consumer chunk (spec 86 §§ 16.3, 18.3).
pub const POLYGON_CHUNK_SIZE: u32 = 16;

/// Stable identifier of the built-in 2D physics polygon consumer adapter.
pub const PHYSICS_ADAPTER_ID: &str = "regia.2d.physics";
/// Stable identifier of the built-in 2D navigation polygon consumer adapter.
pub const NAVIGATION_ADAPTER_ID: &str = "regia.2d.navigation";
/// Stable identifier of the built-in 2D occlusion polygon consumer adapter.
pub const OCCLUSION_ADAPTER_ID: &str = "regia.2d.occlusion";
/// Tile-layer boolean property that disables shadow occlusion when set to `false` (spec 86 § 16.3).
pub const CASTS_SHADOWS_KEY: &str = "regia.casts_shadows";

/// Geometric epsilon for vertex coincidence and boundary tests.
const GEOM_EPS: f64 = 1e-6;
/// Minimum absolute polygon area accepted as non-degenerate.
const AREA_EPS: f64 = 1e-5;
/// Orientation tolerance for segment intersection and convexity checks.
const ORIENT_EPS: f64 = 1e-9;
/// Maximum vertices in one merged convex physics piece.
const MAX_CONVEX_VERTICES: usize = 16;

/// Why authored 2D polygon ingestion or adapter registration failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolygonConsumerError {
    /// Reserved tile polygon property failed to decode.
    #[error("tile ({x}, {y}) on layer {layer} has invalid {kind:?} polygon data: {source}")]
    TileData {
        /// Layer index.
        layer: usize,
        /// Cell column.
        x: u32,
        /// Cell row.
        y: u32,
        /// Shape kind.
        kind: TileShapeKind,
        /// Underlying tile-data error.
        #[source]
        source: TileDataError,
    },
    /// A polygon coordinate is not finite or exceeds the supported coordinate bound.
    #[error("polygon coordinate is non-finite or out of bounds")]
    BadCoordinate,
    /// A polygon has fewer than 3 non-collinear vertices or zero area.
    #[error("polygon is degenerate (fewer than 3 non-collinear vertices or zero area)")]
    DegeneratePolygon,
    /// A polygon ring intersects itself.
    #[error("polygon ring is self-intersecting")]
    SelfIntersectingPolygon,
    /// A hole is not strictly inside its outer shell or crosses the outer boundary.
    #[error("polygon hole lies outside or intersects its outer shell")]
    HoleOutsideOuter,
    /// Two holes intersect or overlap each other.
    #[error("polygon holes overlap or intersect each other")]
    IntersectingHoles,
    /// Ear-clipping failed to triangulate the polygon.
    #[error("polygon triangulation failed")]
    TriangulationFailed,
    /// An adapter with the same identifier is already registered.
    #[error("polygon consumer adapter `{0}` is already registered")]
    DuplicateAdapter(String),
    /// No adapter with that identifier is registered.
    #[error("polygon consumer adapter `{0}` is not registered")]
    UnknownAdapter(String),
}

/// Axis-aligned 2D bounding box in world units (+Y up).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb2d {
    /// Minimum corner `[min_x, min_y]`.
    pub min: [f32; 2],
    /// Maximum corner `[max_x, max_y]`.
    pub max: [f32; 2],
}

impl Aabb2d {
    /// Bounding box enclosing `points`, or `None` when empty or containing non-finite values.
    #[must_use]
    pub fn from_points(points: &[[f32; 2]]) -> Option<Self> {
        let &[first_x, first_y] = points.first()?;
        if !first_x.is_finite() || !first_y.is_finite() {
            return None;
        }
        let mut min = [first_x, first_y];
        let mut max = [first_x, first_y];
        for &[x, y] in &points[1..] {
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            min[0] = min[0].min(x);
            min[1] = min[1].min(y);
            max[0] = max[0].max(x);
            max[1] = max[1].max(y);
        }
        Some(Self { min, max })
    }

    /// True when `point` lies inside or on the boundary of this box.
    #[must_use]
    pub fn contains_point(&self, point: [f32; 2]) -> bool {
        point[0] >= self.min[0]
            && point[0] <= self.max[0]
            && point[1] >= self.min[1]
            && point[1] <= self.max[1]
    }

    /// True when this box intersects `other`.
    #[must_use]
    pub fn intersects(&self, other: &Self) -> bool {
        self.min[0] <= other.max[0]
            && self.max[0] >= other.min[0]
            && self.min[1] <= other.max[1]
            && self.max[1] >= other.min[1]
    }

    /// True when the ray `origin + t * dir` (`0 <= t <= max_dist`) intersects this box.
    fn intersects_ray(&self, origin: [f64; 2], dir: [f64; 2], max_dist: f64) -> bool {
        let mut t_min = 0.0f64;
        let mut t_max = max_dist;
        for axis in 0..2 {
            let b_min = f64::from(self.min[axis]) - GEOM_EPS;
            let b_max = f64::from(self.max[axis]) + GEOM_EPS;
            if dir[axis].abs() <= 1e-12 {
                if origin[axis] < b_min || origin[axis] > b_max {
                    return false;
                }
            } else {
                let inv = 1.0 / dir[axis];
                let mut t1 = (b_min - origin[axis]) * inv;
                let mut t2 = (b_max - origin[axis]) * inv;
                if t1 > t2 {
                    std::mem::swap(&mut t1, &mut t2);
                }
                t_min = t_min.max(t1);
                t_max = t_max.min(t2);
                if t_min > t_max {
                    return false;
                }
            }
        }
        true
    }
}

/// Signed area of a closed 2D ring via the shoelace formula (`> 0` CCW, `< 0` CW in +Y-up space).
#[must_use]
pub fn signed_area_2d(ring: &[[f32; 2]]) -> f64 {
    if ring.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    for i in 0..ring.len() {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        sum += f64::from(a[0]) * f64::from(b[1]) - f64::from(b[0]) * f64::from(a[1]);
    }
    0.5 * sum
}

fn signed_area_f64(ring: &[[f64; 2]]) -> f64 {
    if ring.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    for i in 0..ring.len() {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        sum += a[0] * b[1] - b[0] * a[1];
    }
    0.5 * sum
}

fn orient(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn dist_sq(a: [f64; 2], b: [f64; 2]) -> f64 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    dx * dx + dy * dy
}

fn point_on_segment(a: [f64; 2], b: [f64; 2], p: [f64; 2], eps: f64) -> bool {
    let ab_x = b[0] - a[0];
    let ab_y = b[1] - a[1];
    let len_sq = ab_x * ab_x + ab_y * ab_y;
    if len_sq <= eps * eps {
        return dist_sq(a, p) <= eps * eps;
    }
    let t = ((p[0] - a[0]) * ab_x + (p[1] - a[1]) * ab_y) / len_sq;
    if t < -eps || t > 1.0 + eps {
        return false;
    }
    let proj = [a[0] + t.clamp(0.0, 1.0) * ab_x, a[1] + t.clamp(0.0, 1.0) * ab_y];
    dist_sq(proj, p) <= eps * eps
}

fn segments_intersect_inclusive(a1: [f64; 2], a2: [f64; 2], b1: [f64; 2], b2: [f64; 2]) -> bool {
    let o1 = orient(a1, a2, b1);
    let o2 = orient(a1, a2, b2);
    let o3 = orient(b1, b2, a1);
    let o4 = orient(b1, b2, a2);

    if ((o1 > ORIENT_EPS && o2 < -ORIENT_EPS) || (o1 < -ORIENT_EPS && o2 > ORIENT_EPS))
        && ((o3 > ORIENT_EPS && o4 < -ORIENT_EPS) || (o3 < -ORIENT_EPS && o4 > ORIENT_EPS))
    {
        return true;
    }
    if o1.abs() <= ORIENT_EPS && point_on_segment(a1, a2, b1, GEOM_EPS) {
        return true;
    }
    if o2.abs() <= ORIENT_EPS && point_on_segment(a1, a2, b2, GEOM_EPS) {
        return true;
    }
    if o3.abs() <= ORIENT_EPS && point_on_segment(b1, b2, a1, GEOM_EPS) {
        return true;
    }
    if o4.abs() <= ORIENT_EPS && point_on_segment(b1, b2, a2, GEOM_EPS) {
        return true;
    }
    false
}

fn ring_self_intersects(ring: &[[f64; 2]]) -> bool {
    let n = ring.len();
    for i in 0..n {
        let a1 = ring[i];
        let a2 = ring[(i + 1) % n];
        for j in (i + 2)..n {
            if i == 0 && j + 1 == n {
                continue;
            }
            let b1 = ring[j];
            let b2 = ring[(j + 1) % n];
            if segments_intersect_inclusive(a1, a2, b1, b2) {
                return true;
            }
        }
    }
    false
}

fn rings_edges_intersect(a: &[[f64; 2]], b: &[[f64; 2]]) -> bool {
    for i in 0..a.len() {
        let a1 = a[i];
        let a2 = a[(i + 1) % a.len()];
        for j in 0..b.len() {
            let b1 = b[j];
            let b2 = b[(j + 1) % b.len()];
            if segments_intersect_inclusive(a1, a2, b1, b2) {
                return true;
            }
        }
    }
    false
}

fn point_on_ring_boundary(ring: &[[f64; 2]], p: [f64; 2], eps: f64) -> bool {
    for i in 0..ring.len() {
        if point_on_segment(ring[i], ring[(i + 1) % ring.len()], p, eps) {
            return true;
        }
    }
    false
}

fn point_in_ring_raycast(ring: &[[f64; 2]], p: [f64; 2]) -> bool {
    let mut inside = false;
    let n = ring.len();
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        let straddles = (a[1] > p[1]) != (b[1] > p[1]);
        if straddles {
            let x_cross = a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
            if p[0] < x_cross {
                inside = !inside;
            }
        }
    }
    inside
}

fn point_in_ring_strict(ring: &[[f64; 2]], p: [f64; 2]) -> bool {
    !point_on_ring_boundary(ring, p, GEOM_EPS) && point_in_ring_raycast(ring, p)
}

fn point_in_ring_inclusive(ring: &[[f64; 2]], p: [f64; 2]) -> bool {
    point_on_ring_boundary(ring, p, GEOM_EPS) || point_in_ring_raycast(ring, p)
}

fn clean_and_validate_ring(raw: &[[f32; 2]]) -> Result<Vec<[f64; 2]>, PolygonConsumerError> {
    let mut pts: Vec<[f64; 2]> = Vec::with_capacity(raw.len());
    for &[x, y] in raw {
        if !x.is_finite() || !y.is_finite() || x.abs() > MAX_SHAPE_COORD || y.abs() > MAX_SHAPE_COORD {
            return Err(PolygonConsumerError::BadCoordinate);
        }
        let p = [f64::from(x), f64::from(y)];
        if pts
            .last()
            .is_some_and(|&prev| dist_sq(prev, p) <= GEOM_EPS * GEOM_EPS)
        {
            continue;
        }
        pts.push(p);
    }
    while pts.len() >= 2 && dist_sq(pts[0], pts[pts.len() - 1]) <= GEOM_EPS * GEOM_EPS {
        pts.pop();
    }
    // Strip redundant interior collinear vertices on straight edges.
    loop {
        if pts.len() < 3 {
            return Err(PolygonConsumerError::DegeneratePolygon);
        }
        let mut removed = false;
        let n = pts.len();
        for i in 0..n {
            let prev = pts[(i + n - 1) % n];
            let curr = pts[i];
            let next = pts[(i + 1) % n];
            if orient(prev, curr, next).abs() <= ORIENT_EPS {
                let d1x = prev[0] - curr[0];
                let d1y = prev[1] - curr[1];
                let d2x = next[0] - curr[0];
                let d2y = next[1] - curr[1];
                if d1x * d2x + d1y * d2y <= 0.0 {
                    pts.remove(i);
                    removed = true;
                    break;
                }
            }
        }
        if !removed {
            break;
        }
    }
    if ring_self_intersects(&pts) {
        return Err(PolygonConsumerError::SelfIntersectingPolygon);
    }
    if signed_area_f64(&pts).abs() <= AREA_EPS {
        return Err(PolygonConsumerError::DegeneratePolygon);
    }
    Ok(pts)
}

fn ring_to_f32(ring: &[[f64; 2]]) -> Vec<[f32; 2]> {
    ring.iter().map(|&[x, y]| [x as f32, y as f32]).collect()
}

fn ring_to_f64(ring: &[[f32; 2]]) -> Vec<[f64; 2]> {
    ring.iter().map(|&[x, y]| [f64::from(x), f64::from(y)]).collect()
}

fn canonical_ring_signature(ring: &[[f64; 2]]) -> Vec<[i64; 2]> {
    let mut ccw = ring.to_vec();
    if signed_area_f64(&ccw) < 0.0 {
        ccw.reverse();
    }
    let quant: Vec<[i64; 2]> = ccw
        .iter()
        .map(|&[x, y]| [(x * 1e4).round() as i64, (y * 1e4).round() as i64])
        .collect();
    let min_idx = quant
        .iter()
        .enumerate()
        .min_by_key(|(_, q)| *q)
        .map_or(0, |(i, _)| i);
    let mut rotated = Vec::with_capacity(quant.len());
    rotated.extend_from_slice(&quant[min_idx..]);
    rotated.extend_from_slice(&quant[..min_idx]);
    rotated
}

/// Projects a tile-local polygon (+Y down, top-left origin) into world space (+Y up) applying
/// `flags`, map orientation, layer offset, and `global_transform`.
#[must_use]
pub fn tile_polygon_to_world(
    map: &TileMapAsset,
    set: &TilesetDef,
    cell: (u32, u32),
    flags: TileFlags,
    layer_offset: [f32; 2],
    global_transform: &Affine3A,
    polygon: &TilePolygon,
) -> Vec<[f32; 2]> {
    let (x, y) = cell;
    let ([left, bottom], _) = map.tile_world_rect(x, y);
    let offset = DVec2::new(f64::from(layer_offset[0]), -f64::from(layer_offset[1]));
    let sw = f64::from(set.tile_width.max(1));
    let sh = f64::from(set.tile_height.max(1));
    let affine = global_transform.as_daffine3();

    polygon
        .iter()
        .map(|&[px, py]| {
            let mut u = f64::from(px) / sw;
            let mut v = f64::from(py) / sh;
            if flags.diagonal {
                std::mem::swap(&mut u, &mut v);
            }
            if flags.flip_x {
                u = 1.0 - u;
            }
            if flags.flip_y {
                v = 1.0 - v;
            }
            let dx = u * sw;
            let dy = v * sh;
            let map_x = left + offset.x + dx;
            let map_y = bottom + offset.y + (sh - dy);
            let world = affine.transform_point3(DVec3::new(map_x, map_y, 0.0));
            [world.x as f32, world.y as f32]
        })
        .collect()
}

/// True when `target` lies inside the interior angular sector at vertex `p` of a CCW polygon
/// (`prev -> p -> next`).
fn in_interior_cone(prev: [f64; 2], p: [f64; 2], next: [f64; 2], target: [f64; 2]) -> bool {
    let corner = orient(prev, p, next);
    let left_in = orient(prev, p, target) >= -ORIENT_EPS;
    let left_out = orient(p, next, target) >= -ORIENT_EPS;
    if corner >= 0.0 {
        left_in && left_out
    } else {
        left_in || left_out
    }
}

/// True when `p` lies inside or on the boundary of triangle `(a, b, c)` (any winding).
fn point_in_triangle_inclusive(a: [f64; 2], b: [f64; 2], c: [f64; 2], p: [f64; 2]) -> bool {
    let area = orient(a, b, c);
    if area.abs() <= 1e-12 {
        return point_on_segment(a, b, p, GEOM_EPS)
            || point_on_segment(b, c, p, GEOM_EPS)
            || point_on_segment(c, a, p, GEOM_EPS);
    }
    let sign = if area > 0.0 { 1.0 } else { -1.0 };
    orient(a, b, p) * sign >= -ORIENT_EPS
        && orient(b, c, p) * sign >= -ORIENT_EPS
        && orient(c, a, p) * sign >= -ORIENT_EPS
}

/// Bridges a CW `hole` into a CCW `outer` ring using Eberly's mutually-visible vertex rule.
fn bridge_hole_into_outer(outer: &mut Vec<[f64; 2]>, hole: &[[f64; 2]]) -> Result<(), PolygonConsumerError> {
    let (m_idx, m) = hole
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a[0].total_cmp(&b[0]).then_with(|| b[1].total_cmp(&a[1])))
        .map(|(i, &p)| (i, p))
        .ok_or(PolygonConsumerError::TriangulationFailed)?;

    let n = outer.len();
    // Cast +X ray from M to find closest intersection with the current outer polygon.
    let mut best_x = f64::INFINITY;
    let mut hit_edge: Option<(usize, usize)> = None;
    let mut hit_vertex: Option<usize> = None;

    for i in 0..n {
        let j = (i + 1) % n;
        let u = outer[i];
        let v = outer[j];
        let min_y = u[1].min(v[1]);
        let max_y = u[1].max(v[1]);
        if m[1] < min_y - ORIENT_EPS || m[1] > max_y + ORIENT_EPS {
            continue;
        }
        if (v[1] - u[1]).abs() <= ORIENT_EPS {
            // Horizontal edge at y == M.y: check both endpoints with x >= M.x.
            for idx in [i, j] {
                let pt = outer[idx];
                if pt[0] >= m[0] - ORIENT_EPS && pt[0] < best_x - ORIENT_EPS {
                    let prev = outer[(idx + n - 1) % n];
                    let next = outer[(idx + 1) % n];
                    if in_interior_cone(prev, pt, next, m) {
                        best_x = pt[0];
                        hit_vertex = Some(idx);
                        hit_edge = None;
                    }
                }
            }
            continue;
        }
        // Only consider edges whose solid interior is to the left when facing from M -> +X:
        // for a CCW outer ring, upward edges (v.y > u.y) bound the right side of the interior.
        let t = ((m[1] - u[1]) / (v[1] - u[1])).clamp(0.0, 1.0);
        let ix = u[0] + t * (v[0] - u[0]);
        if ix < m[0] - ORIENT_EPS {
            continue;
        }
        if ix < best_x - ORIENT_EPS {
            if dist_sq([ix, m[1]], u) <= GEOM_EPS * GEOM_EPS {
                let prev = outer[(i + n - 1) % n];
                let next = outer[(i + 1) % n];
                if in_interior_cone(prev, u, next, m) {
                    best_x = ix;
                    hit_vertex = Some(i);
                    hit_edge = None;
                }
            } else if dist_sq([ix, m[1]], v) <= GEOM_EPS * GEOM_EPS {
                let prev = outer[(j + n - 1) % n];
                let next = outer[(j + 1) % n];
                if in_interior_cone(prev, v, next, m) {
                    best_x = ix;
                    hit_vertex = Some(j);
                    hit_edge = None;
                }
            } else if v[1] > u[1] {
                best_x = ix;
                hit_vertex = None;
                hit_edge = Some((i, j));
            }
        }
    }

    let mut p_idx = if let Some(v_idx) = hit_vertex {
        v_idx
    } else if let Some((u_idx, v_idx)) = hit_edge {
        let u = outer[u_idx];
        let v = outer[v_idx];
        let candidate_idx = if u[0] > v[0] {
            u_idx
        } else if v[0] > u[0] {
            v_idx
        } else if u[1] >= v[1] {
            u_idx
        } else {
            v_idx
        };
        let p = outer[candidate_idx];
        let intersection = [best_x, m[1]];

        // Search for any reflex/blocking vertex inside triangle (M, intersection, P).
        let mut chosen = candidate_idx;
        let mut best_slope = f64::INFINITY;
        let mut best_d2 = f64::INFINITY;
        for r_idx in 0..n {
            let r = outer[r_idx];
            if dist_sq(r, p) <= GEOM_EPS * GEOM_EPS || dist_sq(r, m) <= GEOM_EPS * GEOM_EPS {
                continue;
            }
            let prev = outer[(r_idx + n - 1) % n];
            let next = outer[(r_idx + 1) % n];
            // Check vertices inside triangle (M, I, P) whose interior cone sees M.
            if orient(prev, r, next) > ORIENT_EPS {
                continue;
            }
            if !point_in_triangle_inclusive(m, intersection, p, r) {
                continue;
            }
            if !in_interior_cone(prev, r, next, m) {
                continue;
            }
            let dx = (r[0] - m[0]).max(0.0);
            let dy = (r[1] - m[1]).abs();
            let slope = if dx <= 1e-12 { f64::INFINITY } else { dy / dx };
            let d2 = dist_sq(m, r);
            if slope < best_slope - 1e-12 || ((slope - best_slope).abs() <= 1e-12 && d2 < best_d2) {
                best_slope = slope;
                best_d2 = d2;
                chosen = r_idx;
            }
        }
        chosen
    } else {
        return Err(PolygonConsumerError::TriangulationFailed);
    };

    // If the chosen vertex position appears multiple times (from an earlier bridge), ensure we
    // splice at the occurrence whose interior cone contains M.
    let target_pos = outer[p_idx];
    let prev = outer[(p_idx + n - 1) % n];
    let next = outer[(p_idx + 1) % n];
    if !in_interior_cone(prev, target_pos, next, m)
        && let Some(alt_idx) = (0..n).find(|&idx| {
            dist_sq(outer[idx], target_pos) <= GEOM_EPS * GEOM_EPS
                && in_interior_cone(outer[(idx + n - 1) % n], outer[idx], outer[(idx + 1) % n], m)
        })
    {
        p_idx = alt_idx;
    }

    // Splice: outer[0..=p_idx] + hole[m_idx..m_idx] + hole[m_idx] + outer[p_idx] + outer[p_idx+1..]
    let mut merged = Vec::with_capacity(outer.len() + hole.len() + 2);
    merged.extend_from_slice(&outer[..=p_idx]);
    for step in 0..hole.len() {
        merged.push(hole[(m_idx + step) % hole.len()]);
    }
    merged.push(hole[m_idx]);
    merged.push(outer[p_idx]);
    merged.extend_from_slice(&outer[p_idx + 1..]);
    *outer = merged;
    Ok(())
}

/// Deterministic ear-clipping triangulation of a CCW weakly-simple polygon (already hole-bridged).
fn ear_clip_ccw(mut ring: Vec<[f64; 2]>) -> Result<Vec<[[f64; 2]; 3]>, PolygonConsumerError> {
    let mut triangles = Vec::new();
    let max_iters = ring.len().saturating_mul(ring.len()).saturating_add(64);
    let mut iters = 0usize;

    while ring.len() > 3 {
        iters += 1;
        if iters > max_iters {
            return Err(PolygonConsumerError::TriangulationFailed);
        }

        // Collapse immediate consecutive duplicates or zero-area back-and-forth bridge spikes.
        let mut collapsed = false;
        let n = ring.len();
        for i in 0..n {
            let next = (i + 1) % n;
            if dist_sq(ring[i], ring[next]) <= 1e-12 {
                ring.remove(next);
                collapsed = true;
                break;
            }
            let prev = (i + n - 1) % n;
            if dist_sq(ring[prev], ring[next]) <= 1e-12 {
                ring.remove(i);
                collapsed = true;
                break;
            }
        }
        if collapsed {
            continue;
        }

        let n = ring.len();
        let mut best_ear: Option<(usize, f64)> = None;
        for i in 0..n {
            let prev = ring[(i + n - 1) % n];
            let curr = ring[i];
            let next = ring[(i + 1) % n];
            let area2 = orient(prev, curr, next);
            if area2 <= ORIENT_EPS {
                continue;
            }
            let mut blocked = false;
            for (k, &v) in ring.iter().enumerate() {
                if k == i || k == (i + n - 1) % n || k == (i + 1) % n {
                    continue;
                }
                if dist_sq(v, prev) <= 1e-12 || dist_sq(v, curr) <= 1e-12 || dist_sq(v, next) <= 1e-12 {
                    continue;
                }
                if point_in_triangle_inclusive(prev, curr, next, v) {
                    blocked = true;
                    break;
                }
            }
            if !blocked {
                let perim =
                    dist_sq(prev, curr).sqrt() + dist_sq(curr, next).sqrt() + dist_sq(next, prev).sqrt();
                let quality = if perim > 1e-12 {
                    area2 / (perim * perim)
                } else {
                    0.0
                };
                if best_ear.is_none_or(|(_, q)| quality > q) {
                    best_ear = Some((i, quality));
                }
            }
        }

        if let Some((ear_idx, _)) = best_ear {
            let prev = ring[(ear_idx + n - 1) % n];
            let curr = ring[ear_idx];
            let next = ring[(ear_idx + 1) % n];
            triangles.push([prev, curr, next]);
            ring.remove(ear_idx);
            continue;
        }

        // Remove any collinear vertex left behind by a bridge so ear-clipping can proceed.
        let mut removed_collinear = false;
        for i in 0..n {
            let prev = ring[(i + n - 1) % n];
            let curr = ring[i];
            let next = ring[(i + 1) % n];
            if orient(prev, curr, next).abs() <= 1e-7 {
                ring.remove(i);
                removed_collinear = true;
                break;
            }
        }
        if !removed_collinear {
            return Err(PolygonConsumerError::TriangulationFailed);
        }
    }

    if ring.len() == 3 && orient(ring[0], ring[1], ring[2]) > ORIENT_EPS {
        triangles.push([ring[0], ring[1], ring[2]]);
    }
    if triangles.is_empty() {
        return Err(PolygonConsumerError::TriangulationFailed);
    }
    Ok(triangles)
}

/// Hertel-Mehlhorn greedy merging of adjacent CCW triangles into convex polygons.
fn merge_triangles_to_convex(triangles: &[[[f64; 2]; 3]]) -> Vec<Vec<[f64; 2]>> {
    let mut polys: Vec<Vec<[f64; 2]>> = triangles.iter().map(|t| t.to_vec()).collect();
    'outer: loop {
        for i in 0..polys.len() {
            for j in (i + 1)..polys.len() {
                if polys[i].len() + polys[j].len() - 2 > MAX_CONVEX_VERTICES {
                    continue;
                }
                if let Some(merged) = try_merge_convex(&polys[i], &polys[j]) {
                    polys[i] = merged;
                    polys.remove(j);
                    continue 'outer;
                }
            }
        }
        break;
    }
    polys
}

fn try_merge_convex(a: &[[f64; 2]], b: &[[f64; 2]]) -> Option<Vec<[f64; 2]>> {
    let na = a.len();
    let nb = b.len();
    for ia in 0..na {
        let a0 = a[ia];
        let a1 = a[(ia + 1) % na];
        for ib in 0..nb {
            let b0 = b[ib];
            let b1 = b[(ib + 1) % nb];
            // Shared opposite diagonal: a0 -> a1 matches b1 -> b0.
            if dist_sq(a0, b1) > 1e-8 || dist_sq(a1, b0) > 1e-8 {
                continue;
            }
            let a_prev = a[(ia + na - 1) % na];
            let a_next = a[(ia + 2) % na];
            let b_prev = b[(ib + nb - 1) % nb];
            let b_next = b[(ib + 2) % nb];
            // Junction at a0 (= b1): a_prev -> a0 -> b_next must remain CCW convex.
            if orient(a_prev, a0, b_next) < -1e-7 {
                continue;
            }
            // Junction at a1 (= b0): b_prev -> a1 -> a_next must remain CCW convex.
            if orient(b_prev, a1, a_next) < -1e-7 {
                continue;
            }
            let mut merged = Vec::with_capacity(na + nb - 2);
            // Walk A from (ia + 1) around to ia (inclusive), then B from (ib + 2) around to (ib - 1).
            for step in 1..=na {
                merged.push(a[(ia + step) % na]);
            }
            for step in 2..nb {
                merged.push(b[(ib + step) % nb]);
            }
            // Drop any strictly collinear merged vertices so convex hulls stay minimal.
            let mut clean = Vec::with_capacity(merged.len());
            let nm = merged.len();
            for k in 0..nm {
                let p = merged[(k + nm - 1) % nm];
                let c = merged[k];
                let nx = merged[(k + 1) % nm];
                if orient(p, c, nx).abs() <= 1e-7 {
                    continue;
                }
                clean.push(c);
            }
            if clean.len() < 3 || clean.len() > MAX_CONVEX_VERTICES {
                continue;
            }
            // Verify strict CCW convexity on every corner.
            let nc = clean.len();
            let all_convex =
                (0..nc).all(|k| orient(clean[(k + nc - 1) % nc], clean[k], clean[(k + 1) % nc]) > -1e-7);
            if all_convex && signed_area_f64(&clean) > AREA_EPS {
                return Some(clean);
            }
        }
    }
    None
}

/// A validated 2D polygon with canonical winding: outer ring counter-clockwise (`signed_area > 0`)
/// and every hole clockwise (`signed_area < 0`), strictly inside the outer ring and pairwise
/// disjoint.
#[derive(Clone, Debug, PartialEq)]
pub struct NormalizedPolygon {
    outer: Vec<[f32; 2]>,
    holes: Vec<Vec<[f32; 2]>>,
    area: f32,
    aabb: Aabb2d,
}

impl NormalizedPolygon {
    /// Validates and normalizes an outer ring and optional holes.
    ///
    /// Outer winding is normalized counter-clockwise (`signed_area > 0`); each hole is normalized
    /// clockwise (`signed_area < 0`). Rejects non-finite coordinates, degenerate or
    /// self-intersecting rings, holes outside or touching the outer shell, and intersecting holes.
    pub fn new(outer: Vec<[f32; 2]>, holes: Vec<Vec<[f32; 2]>>) -> Result<Self, PolygonConsumerError> {
        let mut outer_f64 = clean_and_validate_ring(&outer)?;
        if signed_area_f64(&outer_f64) < 0.0 {
            outer_f64.reverse();
        }
        let outer_area = signed_area_f64(&outer_f64);

        let mut holes_f64: Vec<Vec<[f64; 2]>> = Vec::with_capacity(holes.len());
        let mut hole_area_sum = 0.0f64;
        for hole in &holes {
            let mut h = clean_and_validate_ring(hole)?;
            if signed_area_f64(&h) > 0.0 {
                h.reverse();
            }
            let h_area = -signed_area_f64(&h);
            if h_area >= outer_area - AREA_EPS
                || rings_edges_intersect(&outer_f64, &h)
                || !h.iter().all(|&pt| point_in_ring_strict(&outer_f64, pt))
            {
                return Err(PolygonConsumerError::HoleOutsideOuter);
            }
            hole_area_sum += h_area;
            holes_f64.push(h);
        }

        // Pairwise hole disjointness check.
        for i in 0..holes_f64.len() {
            for j in (i + 1)..holes_f64.len() {
                if rings_edges_intersect(&holes_f64[i], &holes_f64[j])
                    || point_in_ring_inclusive(&holes_f64[i], holes_f64[j][0])
                    || point_in_ring_inclusive(&holes_f64[j], holes_f64[i][0])
                {
                    return Err(PolygonConsumerError::IntersectingHoles);
                }
            }
        }

        let net_area = outer_area - hole_area_sum;
        if net_area <= AREA_EPS {
            return Err(PolygonConsumerError::DegeneratePolygon);
        }

        // Canonical deterministic ordering of holes: rightmost X descending, then Y ascending.
        holes_f64.sort_by(|a, b| {
            let max_x = |ring: &[[f64; 2]]| {
                ring.iter()
                    .copied()
                    .max_by(|p, q| p[0].total_cmp(&q[0]).then_with(|| q[1].total_cmp(&p[1])))
                    .unwrap_or([0.0, 0.0])
            };
            let ma = max_x(a);
            let mb = max_x(b);
            mb[0]
                .total_cmp(&ma[0])
                .then_with(|| ma[1].total_cmp(&mb[1]))
                .then_with(|| a.len().cmp(&b.len()))
        });

        let outer_out = ring_to_f32(&outer_f64);
        let aabb = Aabb2d::from_points(&outer_out).ok_or(PolygonConsumerError::BadCoordinate)?;
        let holes_out = holes_f64.iter().map(|h| ring_to_f32(h)).collect();

        Ok(Self {
            outer: outer_out,
            holes: holes_out,
            area: net_area as f32,
            aabb,
        })
    }

    /// Classifies raw rings into normalized outer shells and nested holes using even-odd
    /// containment, collapsing duplicate rings and normalizing outer shells CCW and holes CW.
    pub fn from_rings(rings: &[Vec<[f32; 2]>]) -> Result<Vec<Self>, PolygonConsumerError> {
        if rings.is_empty() {
            return Ok(Vec::new());
        }
        let mut cleaned: Vec<Vec<[f64; 2]>> = Vec::with_capacity(rings.len());
        let mut seen_sigs: BTreeSet<Vec<[i64; 2]>> = BTreeSet::new();
        for ring in rings {
            let r = clean_and_validate_ring(ring)?;
            let sig = canonical_ring_signature(&r);
            if seen_sigs.insert(sig) {
                cleaned.push(r);
            }
        }

        let n = cleaned.len();
        let areas: Vec<f64> = cleaned.iter().map(|r| signed_area_f64(r).abs()).collect();

        // Determine strict containment hierarchy: ring i contains ring j iff |area_i| > |area_j|,
        // edges do not intersect, and every vertex of j lies strictly inside i.
        let mut parents: Vec<Vec<usize>> = vec![Vec::new(); n];
        for i in 0..n {
            for j in 0..n {
                if i == j || areas[i] <= areas[j] + AREA_EPS {
                    continue;
                }
                if !rings_edges_intersect(&cleaned[i], &cleaned[j])
                    && cleaned[j].iter().all(|&pt| point_in_ring_strict(&cleaned[i], pt))
                {
                    parents[j].push(i);
                }
            }
        }

        let depths: Vec<usize> = parents.iter().map(Vec::len).collect();
        let mut holes_by_shell: BTreeMap<usize, Vec<Vec<[f32; 2]>>> = BTreeMap::new();
        for (idx, &depth) in depths.iter().enumerate() {
            if depth.is_multiple_of(2) {
                holes_by_shell.entry(idx).or_default();
            } else {
                // Direct parent is the smallest-area containing ring (depth - 1).
                if let Some(&direct_parent) = parents[idx]
                    .iter()
                    .min_by(|&&a, &&b| areas[a].total_cmp(&areas[b]))
                {
                    holes_by_shell
                        .entry(direct_parent)
                        .or_default()
                        .push(ring_to_f32(&cleaned[idx]));
                }
            }
        }

        let mut out = Vec::with_capacity(holes_by_shell.len());
        for (shell_idx, hole_list) in holes_by_shell {
            out.push(Self::new(ring_to_f32(&cleaned[shell_idx]), hole_list)?);
        }
        out.sort_by(|a, b| {
            a.aabb.min[0]
                .total_cmp(&b.aabb.min[0])
                .then_with(|| a.aabb.min[1].total_cmp(&b.aabb.min[1]))
                .then_with(|| a.aabb.max[0].total_cmp(&b.aabb.max[0]))
                .then_with(|| a.aabb.max[1].total_cmp(&b.aabb.max[1]))
                .then_with(|| a.outer.len().cmp(&b.outer.len()))
        });
        Ok(out)
    }

    /// Outer ring vertices in counter-clockwise (+Y up) order.
    #[must_use]
    pub fn outer(&self) -> &[[f32; 2]] {
        &self.outer
    }

    /// Hole rings in clockwise (+Y up) order.
    #[must_use]
    pub fn holes(&self) -> &[Vec<[f32; 2]>] {
        &self.holes
    }

    /// Net positive area (`area(outer) - sum(area(holes))`).
    #[must_use]
    pub fn area(&self) -> f32 {
        self.area
    }

    /// Axis-aligned bounding box of the outer ring.
    #[must_use]
    pub fn aabb(&self) -> Aabb2d {
        self.aabb
    }

    /// True when `point` lies inside the outer ring and outside every hole.
    #[must_use]
    pub fn contains_point(&self, point: [f32; 2]) -> bool {
        if !point[0].is_finite() || !point[1].is_finite() || !self.aabb.contains_point(point) {
            return false;
        }
        let p = [f64::from(point[0]), f64::from(point[1])];
        let outer = ring_to_f64(&self.outer);
        if !point_in_ring_inclusive(&outer, p) {
            return false;
        }
        for hole in &self.holes {
            let h = ring_to_f64(hole);
            if point_in_ring_strict(&h, p) {
                return false;
            }
        }
        true
    }

    /// Deterministically triangulates this polygon (with any holes) into counter-clockwise triangles.
    pub fn triangulate(&self) -> Result<Vec<[[f32; 2]; 3]>, PolygonConsumerError> {
        let tris_f64 = self.triangulate_f64()?;
        Ok(tris_f64
            .into_iter()
            .map(|[a, b, c]| {
                [
                    [a[0] as f32, a[1] as f32],
                    [b[0] as f32, b[1] as f32],
                    [c[0] as f32, c[1] as f32],
                ]
            })
            .collect())
    }

    fn triangulate_f64(&self) -> Result<Vec<[[f64; 2]; 3]>, PolygonConsumerError> {
        let mut working = ring_to_f64(&self.outer);
        let holes_f64: Vec<Vec<[f64; 2]>> = self.holes.iter().map(|h| ring_to_f64(h)).collect();
        for hole in &holes_f64 {
            bridge_hole_into_outer(&mut working, hole)?;
        }
        ear_clip_ccw(working)
    }

    /// Deterministically decomposes this polygon into non-overlapping convex pieces.
    pub fn convex_decomposition(&self) -> Result<Vec<ConvexPolygon2d>, PolygonConsumerError> {
        let tris = self.triangulate_f64()?;
        let merged = merge_triangles_to_convex(&tris);
        let mut pieces = Vec::with_capacity(merged.len());
        for poly in merged {
            let verts = ring_to_f32(&poly);
            let aabb = Aabb2d::from_points(&verts).ok_or(PolygonConsumerError::TriangulationFailed)?;
            pieces.push(ConvexPolygon2d {
                vertices: verts,
                aabb,
            });
        }
        Ok(pieces)
    }

    /// Oriented boundary segments of the outer ring and all holes, with normals pointing out of the
    /// solid interior (right-hand normal of each CCW outer edge and CW hole edge).
    #[must_use]
    pub fn boundary_segments(&self) -> Vec<OccluderSegment2d> {
        let cap = self.outer.len() + self.holes.iter().map(Vec::len).sum::<usize>();
        let mut out = Vec::with_capacity(cap);
        push_ring_segments(&self.outer, &mut out);
        for hole in &self.holes {
            push_ring_segments(hole, &mut out);
        }
        out
    }
}

fn push_ring_segments(ring: &[[f32; 2]], out: &mut Vec<OccluderSegment2d>) {
    let n = ring.len();
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        let dx = f64::from(b[0]) - f64::from(a[0]);
        let dy = f64::from(b[1]) - f64::from(a[1]);
        let len = (dx * dx + dy * dy).sqrt();
        if len <= GEOM_EPS {
            continue;
        }
        // In +Y-up space, a CCW outer ring and CW hole both keep solid interior on the LEFT,
        // so the unit outward normal pointing into empty space is the right-hand normal (dy, -dx).
        out.push(OccluderSegment2d {
            a,
            b,
            normal: [(dy / len) as f32, (-dx / len) as f32],
        });
    }
}

/// One convex counter-clockwise 2D polygon produced for physics consumption.
#[derive(Clone, Debug, PartialEq)]
pub struct ConvexPolygon2d {
    /// Vertices in counter-clockwise order (+Y up).
    pub vertices: Vec<[f32; 2]>,
    /// Axis-aligned bounding box.
    pub aabb: Aabb2d,
}

impl ConvexPolygon2d {
    /// True when `point` lies inside or on the boundary of this convex polygon.
    #[must_use]
    pub fn contains_point(&self, point: [f32; 2]) -> bool {
        if !self.aabb.contains_point(point) || self.vertices.len() < 3 {
            return false;
        }
        let p = [f64::from(point[0]), f64::from(point[1])];
        let n = self.vertices.len();
        for i in 0..n {
            let a = [f64::from(self.vertices[i][0]), f64::from(self.vertices[i][1])];
            let b = [
                f64::from(self.vertices[(i + 1) % n][0]),
                f64::from(self.vertices[(i + 1) % n][1]),
            ];
            if orient(a, b, p) < -GEOM_EPS {
                return false;
            }
        }
        true
    }

    /// True when this convex polygon overlaps the axis-aligned box `min..=max` (2D SAT).
    #[must_use]
    pub fn overlaps_aabb(&self, min: [f32; 2], max: [f32; 2]) -> bool {
        let box_aabb = Aabb2d { min, max };
        if !self.aabb.intersects(&box_aabb) || self.vertices.len() < 3 {
            return false;
        }
        let box_corners = [
            [f64::from(min[0]), f64::from(min[1])],
            [f64::from(max[0]), f64::from(min[1])],
            [f64::from(max[0]), f64::from(max[1])],
            [f64::from(min[0]), f64::from(max[1])],
        ];
        let n = self.vertices.len();
        for i in 0..n {
            let a = [f64::from(self.vertices[i][0]), f64::from(self.vertices[i][1])];
            let b = [
                f64::from(self.vertices[(i + 1) % n][0]),
                f64::from(self.vertices[(i + 1) % n][1]),
            ];
            let axis = [b[1] - a[1], -(b[0] - a[0])];
            let (mut p_min, mut p_max) = (f64::INFINITY, f64::NEG_INFINITY);
            for v in &self.vertices {
                let proj = f64::from(v[0]) * axis[0] + f64::from(v[1]) * axis[1];
                p_min = p_min.min(proj);
                p_max = p_max.max(proj);
            }
            let (mut b_min, mut b_max) = (f64::INFINITY, f64::NEG_INFINITY);
            for c in &box_corners {
                let proj = c[0] * axis[0] + c[1] * axis[1];
                b_min = b_min.min(proj);
                b_max = b_max.max(proj);
            }
            if p_max < b_min - ORIENT_EPS || b_max < p_min - ORIENT_EPS {
                return false;
            }
        }
        true
    }
}

/// One oriented 2D occluder edge segment in world space (+Y up).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OccluderSegment2d {
    /// Segment start point.
    pub a: [f32; 2],
    /// Segment end point.
    pub b: [f32; 2],
    /// Unit outward normal pointing away from the solid interior.
    pub normal: [f32; 2],
}

/// Ray-segment intersection in `f64`, returning `(t, hit_point)` when `t in [min_t, max_dist]`.
fn ray_intersect_segment(
    origin: [f64; 2],
    dir: [f64; 2],
    min_t: f64,
    max_dist: f64,
    seg: &OccluderSegment2d,
) -> Option<(f64, [f32; 2])> {
    let a = [f64::from(seg.a[0]), f64::from(seg.a[1])];
    let b = [f64::from(seg.b[0]), f64::from(seg.b[1])];
    let e = [b[0] - a[0], b[1] - a[1]];
    let denom = dir[0] * e[1] - dir[1] * e[0];
    if denom.abs() <= 1e-12 {
        return None;
    }
    let ao = [a[0] - origin[0], a[1] - origin[1]];
    let t = (ao[0] * e[1] - ao[1] * e[0]) / denom;
    let u = (ao[0] * dir[1] - ao[1] * dir[0]) / denom;
    if t >= min_t && t <= max_dist && (-GEOM_EPS..=1.0 + GEOM_EPS).contains(&u) {
        let hit = [(origin[0] + dir[0] * t) as f32, (origin[1] + dir[1] * t) as f32];
        Some((t, hit))
    } else {
        None
    }
}

fn normalize_ray(origin: [f32; 2], dir: [f32; 2], max_dist: f32) -> Option<([f64; 2], [f64; 2], f64)> {
    if !origin[0].is_finite()
        || !origin[1].is_finite()
        || !dir[0].is_finite()
        || !dir[1].is_finite()
        || !max_dist.is_finite()
        || max_dist <= 0.0
    {
        return None;
    }
    let dx = f64::from(dir[0]);
    let dy = f64::from(dir[1]);
    let len = (dx * dx + dy * dy).sqrt();
    if len <= 1e-12 {
        return None;
    }
    Some((
        [f64::from(origin[0]), f64::from(origin[1])],
        [dx / len, dy / len],
        f64::from(max_dist),
    ))
}

/// Stable identity of one authored polygon source within a tilemap or standalone entity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PolygonSourceKey {
    /// Owning ECS entity (the `TileMap` entity or standalone polygon entity).
    pub entity: Entity,
    /// Layer index in the tilemap (0 for standalone polygons).
    pub layer: usize,
    /// Cell column (0 for standalone polygons).
    pub x: u32,
    /// Cell row (0 for standalone polygons).
    pub y: u32,
    /// Index of this normalized polygon among the cell's normalized polygons.
    pub shape_index: usize,
}

/// A world-space normalized polygon produced from authored data and handed to runtime consumers.
#[derive(Clone, Debug, PartialEq)]
pub struct AuthoredWorldPolygon {
    /// Stable source identity.
    pub source: PolygonSourceKey,
    /// Chunk coordinates `[cx, cy]` (`cell / POLYGON_CHUNK_SIZE`).
    pub chunk: [i32; 2],
    /// Effective tile collision kind (`Solid` or `OneWay`).
    pub collision: TileCollision,
    /// Normalized world-space polygon with holes.
    pub polygon: NormalizedPolygon,
}

/// One registered collision polygon entry in [`PhysicsPolygonConsumer`].
#[derive(Clone, Debug, PartialEq)]
pub struct CollisionPolygonEntry {
    /// Stable source identity.
    pub source: PolygonSourceKey,
    /// Chunk coordinates.
    pub chunk: [i32; 2],
    /// Effective collision kind.
    pub collision: TileCollision,
    /// Normalized polygon with holes.
    pub polygon: NormalizedPolygon,
    /// Convex pieces for narrow-phase / planar physics ingestion.
    pub convex_pieces: Vec<ConvexPolygon2d>,
    /// Bounding box.
    pub aabb: Aabb2d,
}

/// Hit result from [`PhysicsPolygonConsumer::raycast`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhysicsRayHit2d {
    /// Distance along the normalized ray direction.
    pub distance: f32,
    /// Hit point in world space.
    pub point: [f32; 2],
    /// Outward unit normal at the hit edge.
    pub normal: [f32; 2],
    /// Source identity of the hit polygon.
    pub source: PolygonSourceKey,
    /// Collision kind of the hit polygon.
    pub collision: TileCollision,
}

/// Runtime 2D physics consumer of authored `regia.collision_polygons`.
#[derive(Clone, Debug, Default)]
pub struct PhysicsPolygonConsumer {
    chunks: BTreeMap<(Entity, [i32; 2]), Vec<CollisionPolygonEntry>>,
}

impl PhysicsPolygonConsumer {
    fn build_chunks(
        entries: &[AuthoredWorldPolygon],
    ) -> Result<BTreeMap<[i32; 2], Vec<CollisionPolygonEntry>>, PolygonConsumerError> {
        let mut by_chunk: BTreeMap<[i32; 2], BTreeMap<PolygonSourceKey, CollisionPolygonEntry>> =
            BTreeMap::new();
        for item in entries {
            let convex_pieces = item.polygon.convex_decomposition()?;
            let entry = CollisionPolygonEntry {
                source: item.source,
                chunk: item.chunk,
                collision: item.collision,
                aabb: item.polygon.aabb(),
                polygon: item.polygon.clone(),
                convex_pieces,
            };
            by_chunk.entry(item.chunk).or_default().insert(item.source, entry);
        }
        Ok(by_chunk
            .into_iter()
            .map(|(chunk, map)| (chunk, map.into_values().collect()))
            .collect())
    }

    fn apply_chunks(&mut self, entity: Entity, built: BTreeMap<[i32; 2], Vec<CollisionPolygonEntry>>) {
        self.remove_map(entity);
        for (chunk, list) in built {
            if !list.is_empty() {
                self.chunks.insert((entity, chunk), list);
            }
        }
    }

    fn remove_map(&mut self, entity: Entity) {
        self.chunks.retain(|&(e, _), _| e != entity);
    }

    /// Total collision polygon entries currently registered.
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.chunks.values().map(Vec::len).sum()
    }

    /// Number of occupied chunks currently registered.
    #[must_use]
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// All collision entries owned by `entity`.
    #[must_use]
    pub fn entries_for_map(&self, entity: Entity) -> Vec<&CollisionPolygonEntry> {
        self.chunks
            .iter()
            .filter(|&(&(e, _), _)| e == entity)
            .flat_map(|(_, list)| list.iter())
            .collect()
    }

    /// Occupied chunk coordinates owned by `entity`, sorted deterministically.
    #[must_use]
    pub fn chunks_for_map(&self, entity: Entity) -> Vec<[i32; 2]> {
        self.chunks
            .keys()
            .filter(|&&(e, _)| e == entity)
            .map(|&(_, chunk)| chunk)
            .collect()
    }

    /// Returns the first collision entry containing `point` (respecting holes).
    #[must_use]
    pub fn contains_point(&self, point: [f32; 2]) -> Option<&CollisionPolygonEntry> {
        for list in self.chunks.values() {
            for entry in list {
                if entry.polygon.contains_point(point) {
                    return Some(entry);
                }
            }
        }
        None
    }

    /// Returns every collision entry overlapping the axis-aligned box `min..=max` (respecting holes).
    #[must_use]
    pub fn overlap_aabb(&self, min: [f32; 2], max: [f32; 2]) -> Vec<&CollisionPolygonEntry> {
        let query = Aabb2d { min, max };
        let mut out = Vec::new();
        for list in self.chunks.values() {
            for entry in list {
                if entry.aabb.intersects(&query)
                    && entry.convex_pieces.iter().any(|c| c.overlaps_aabb(min, max))
                {
                    out.push(entry);
                }
            }
        }
        out
    }

    /// Casts a 2D ray from `origin` along `dir` up to `max_dist`, returning the nearest hit.
    #[must_use]
    pub fn raycast(&self, origin: [f32; 2], dir: [f32; 2], max_dist: f32) -> Option<PhysicsRayHit2d> {
        let (orig, unit_dir, max_d) = normalize_ray(origin, dir, max_dist)?;
        let mut best: Option<(f64, PhysicsRayHit2d)> = None;
        for list in self.chunks.values() {
            for entry in list {
                let limit = best.map_or(max_d, |(d, _)| d);
                if !entry.aabb.intersects_ray(orig, unit_dir, limit) {
                    continue;
                }
                for seg in entry.polygon.boundary_segments() {
                    if let Some((t, point)) = ray_intersect_segment(orig, unit_dir, 1e-5, limit, &seg)
                        && best.is_none_or(|(prev_t, _)| t < prev_t)
                    {
                        best = Some((
                            t,
                            PhysicsRayHit2d {
                                distance: t as f32,
                                point,
                                normal: seg.normal,
                                source: entry.source,
                                collision: entry.collision,
                            },
                        ));
                    }
                }
            }
        }
        best.map(|(_, hit)| hit)
    }
}

/// One registered walkable navigation polygon entry in [`NavPolygonConsumer`].
#[derive(Clone, Debug, PartialEq)]
pub struct NavPolygonEntry {
    /// Stable source identity.
    pub source: PolygonSourceKey,
    /// Chunk coordinates.
    pub chunk: [i32; 2],
    /// Normalized walkable polygon with holes.
    pub polygon: NormalizedPolygon,
    /// Counter-clockwise walkable triangles covering `outer \ holes`.
    pub triangles: Vec<[[f32; 2]; 3]>,
    /// Bounding box.
    pub aabb: Aabb2d,
}

#[derive(Clone, Debug)]
struct NavTriangleNode {
    verts: [[f64; 2]; 3],
    aabb: Aabb2d,
    centroid: [f64; 2],
    neighbors: Vec<(usize, [f64; 2])>,
}

/// Shared collinear segment overlap between two edges, returning the portal midpoint when overlap
/// length exceeds `1e-3`.
fn shared_portal_midpoint(a1: [f64; 2], a2: [f64; 2], b1: [f64; 2], b2: [f64; 2]) -> Option<[f64; 2]> {
    let ab = [a2[0] - a1[0], a2[1] - a1[1]];
    let len_sq = ab[0] * ab[0] + ab[1] * ab[1];
    if len_sq <= 1e-10 {
        return None;
    }
    let len = len_sq.sqrt();
    // Both endpoints of B must lie on line A within 1e-3.
    let cross1 = (ab[0] * (b1[1] - a1[1]) - ab[1] * (b1[0] - a1[0])).abs() / len;
    let cross2 = (ab[0] * (b2[1] - a1[1]) - ab[1] * (b2[0] - a1[0])).abs() / len;
    if cross1 > 1e-3 || cross2 > 1e-3 {
        return None;
    }
    let t1 = ((b1[0] - a1[0]) * ab[0] + (b1[1] - a1[1]) * ab[1]) / len_sq;
    let t2 = ((b2[0] - a1[0]) * ab[0] + (b2[1] - a1[1]) * ab[1]) / len_sq;
    let lo = t1.min(t2).max(0.0);
    let hi = t1.max(t2).min(1.0);
    if (hi - lo) * len <= 1e-3 {
        return None;
    }
    let mid_t = 0.5 * (lo + hi);
    Some([a1[0] + mid_t * ab[0], a1[1] + mid_t * ab[1]])
}

fn closest_point_on_segment(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> [f64; 2] {
    let ab = [b[0] - a[0], b[1] - a[1]];
    let len_sq = ab[0] * ab[0] + ab[1] * ab[1];
    if len_sq <= 1e-12 {
        return a;
    }
    let t = (((p[0] - a[0]) * ab[0] + (p[1] - a[1]) * ab[1]) / len_sq).clamp(0.0, 1.0);
    [a[0] + t * ab[0], a[1] + t * ab[1]]
}

fn closest_point_on_triangle(tri: [[f64; 2]; 3], p: [f64; 2]) -> [f64; 2] {
    if point_in_triangle_inclusive(tri[0], tri[1], tri[2], p) {
        return p;
    }
    let candidates = [
        closest_point_on_segment(tri[0], tri[1], p),
        closest_point_on_segment(tri[1], tri[2], p),
        closest_point_on_segment(tri[2], tri[0], p),
    ];
    candidates
        .into_iter()
        .min_by(|&a, &b| dist_sq(a, p).total_cmp(&dist_sq(b, p)))
        .unwrap_or(tri[0])
}

#[derive(Clone, Copy)]
struct AStarState {
    f_cost: f64,
    g_cost: f64,
    node: usize,
}

impl PartialEq for AStarState {
    fn eq(&self, other: &Self) -> bool {
        self.node == other.node && self.f_cost.to_bits() == other.f_cost.to_bits()
    }
}

impl Eq for AStarState {}

impl Ord for AStarState {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .f_cost
            .total_cmp(&self.f_cost)
            .then_with(|| other.node.cmp(&self.node))
    }
}

impl PartialOrd for AStarState {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Runtime 2D navigation consumer of authored `regia.navigation_polygons`.
#[derive(Clone, Debug, Default)]
pub struct NavPolygonConsumer {
    chunks: BTreeMap<(Entity, [i32; 2]), Vec<NavPolygonEntry>>,
    graph: Vec<NavTriangleNode>,
}

impl NavPolygonConsumer {
    fn build_chunks(
        entries: &[AuthoredWorldPolygon],
    ) -> Result<BTreeMap<[i32; 2], Vec<NavPolygonEntry>>, PolygonConsumerError> {
        let mut by_chunk: BTreeMap<[i32; 2], BTreeMap<PolygonSourceKey, NavPolygonEntry>> = BTreeMap::new();
        for item in entries {
            let triangles = item.polygon.triangulate()?;
            let entry = NavPolygonEntry {
                source: item.source,
                chunk: item.chunk,
                aabb: item.polygon.aabb(),
                polygon: item.polygon.clone(),
                triangles,
            };
            by_chunk.entry(item.chunk).or_default().insert(item.source, entry);
        }
        Ok(by_chunk
            .into_iter()
            .map(|(chunk, map)| (chunk, map.into_values().collect()))
            .collect())
    }

    fn apply_chunks(&mut self, entity: Entity, built: BTreeMap<[i32; 2], Vec<NavPolygonEntry>>) {
        self.chunks.retain(|&(e, _), _| e != entity);
        for (chunk, list) in built {
            if !list.is_empty() {
                self.chunks.insert((entity, chunk), list);
            }
        }
        self.rebuild_graph();
    }

    fn remove_map(&mut self, entity: Entity) {
        let before = self.chunks.len();
        self.chunks.retain(|&(e, _), _| e != entity);
        if self.chunks.len() != before {
            self.rebuild_graph();
        }
    }

    fn rebuild_graph(&mut self) {
        let mut nodes = Vec::new();
        for list in self.chunks.values() {
            for entry in list {
                for &tri in &entry.triangles {
                    let Some(aabb) = Aabb2d::from_points(&tri) else {
                        continue;
                    };
                    let verts = [
                        [f64::from(tri[0][0]), f64::from(tri[0][1])],
                        [f64::from(tri[1][0]), f64::from(tri[1][1])],
                        [f64::from(tri[2][0]), f64::from(tri[2][1])],
                    ];
                    let centroid = [
                        (verts[0][0] + verts[1][0] + verts[2][0]) / 3.0,
                        (verts[0][1] + verts[1][1] + verts[2][1]) / 3.0,
                    ];
                    nodes.push(NavTriangleNode {
                        verts,
                        aabb,
                        centroid,
                        neighbors: Vec::new(),
                    });
                }
            }
        }

        let pad = 2e-3f32;
        for i in 0..nodes.len() {
            let expanded = Aabb2d {
                min: [nodes[i].aabb.min[0] - pad, nodes[i].aabb.min[1] - pad],
                max: [nodes[i].aabb.max[0] + pad, nodes[i].aabb.max[1] + pad],
            };
            for j in (i + 1)..nodes.len() {
                if !expanded.intersects(&nodes[j].aabb) {
                    continue;
                }
                let mut found_portal = None;
                'edges: for ea in 0..3 {
                    let a1 = nodes[i].verts[ea];
                    let a2 = nodes[i].verts[(ea + 1) % 3];
                    for eb in 0..3 {
                        let b1 = nodes[j].verts[eb];
                        let b2 = nodes[j].verts[(eb + 1) % 3];
                        if let Some(mid) = shared_portal_midpoint(a1, a2, b1, b2) {
                            found_portal = Some(mid);
                            break 'edges;
                        }
                    }
                }
                if let Some(mid) = found_portal {
                    nodes[i].neighbors.push((j, mid));
                    nodes[j].neighbors.push((i, mid));
                }
            }
        }
        self.graph = nodes;
    }

    fn triangle_containing(&self, point: [f64; 2]) -> Option<usize> {
        let pf = [point[0] as f32, point[1] as f32];
        for (idx, node) in self.graph.iter().enumerate() {
            if !node.aabb.contains_point(pf) {
                continue;
            }
            if point_in_triangle_inclusive(node.verts[0], node.verts[1], node.verts[2], point) {
                return Some(idx);
            }
        }
        None
    }

    /// Total navigation polygon entries currently registered.
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.chunks.values().map(Vec::len).sum()
    }

    /// Total walkable triangles across all registered entries.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.graph.len()
    }

    /// Number of occupied chunks currently registered.
    #[must_use]
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// All navigation entries owned by `entity`.
    #[must_use]
    pub fn entries_for_map(&self, entity: Entity) -> Vec<&NavPolygonEntry> {
        self.chunks
            .iter()
            .filter(|&(&(e, _), _)| e == entity)
            .flat_map(|(_, list)| list.iter())
            .collect()
    }

    /// True when `point` lies inside any walkable navigation polygon (excluding holes).
    #[must_use]
    pub fn is_walkable(&self, point: [f32; 2]) -> bool {
        if !point[0].is_finite() || !point[1].is_finite() {
            return false;
        }
        self.chunks
            .values()
            .flat_map(|list| list.iter())
            .any(|entry| entry.polygon.contains_point(point))
    }

    /// Closest point on the walkable navigation mesh to `point`, if any walkable triangle exists.
    #[must_use]
    pub fn nearest_walkable(&self, point: [f32; 2]) -> Option<[f32; 2]> {
        if !point[0].is_finite() || !point[1].is_finite() || self.graph.is_empty() {
            return None;
        }
        let p = [f64::from(point[0]), f64::from(point[1])];
        let mut best: Option<(f64, [f64; 2])> = None;
        for node in &self.graph {
            let closest = closest_point_on_triangle(node.verts, p);
            let d2 = dist_sq(closest, p);
            if best.is_none_or(|(prev, _)| d2 < prev) {
                best = Some((d2, closest));
            }
        }
        best.map(|(_, pt)| [pt[0] as f32, pt[1] as f32])
    }

    /// Finds a deterministic walkable path from `start` to `goal` over the walkable triangle graph.
    #[must_use]
    pub fn find_path(&self, start: [f32; 2], goal: [f32; 2]) -> Option<Vec<[f32; 2]>> {
        if !start[0].is_finite() || !start[1].is_finite() || !goal[0].is_finite() || !goal[1].is_finite() {
            return None;
        }
        let s = [f64::from(start[0]), f64::from(start[1])];
        let g = [f64::from(goal[0]), f64::from(goal[1])];
        let start_tri = self.triangle_containing(s)?;
        let goal_tri = self.triangle_containing(g)?;
        if start_tri == goal_tri {
            return Some(vec![start, goal]);
        }

        let n = self.graph.len();
        let mut g_score = vec![f64::INFINITY; n];
        let mut came_from: Vec<Option<(usize, [f64; 2])>> = vec![None; n];
        let mut open = BinaryHeap::new();

        g_score[start_tri] = 0.0;
        open.push(AStarState {
            f_cost: dist_sq(self.graph[start_tri].centroid, g).sqrt(),
            g_cost: 0.0,
            node: start_tri,
        });

        while let Some(current) = open.pop() {
            if current.node == goal_tri {
                let mut portals = Vec::new();
                let mut cursor = goal_tri;
                while let Some((prev, portal_mid)) = came_from[cursor] {
                    portals.push([portal_mid[0] as f32, portal_mid[1] as f32]);
                    cursor = prev;
                }
                portals.reverse();
                let mut path = Vec::with_capacity(portals.len() + 2);
                path.push(start);
                for pt in portals {
                    if path.last().is_none_or(|&prev| {
                        let dx = f64::from(prev[0]) - f64::from(pt[0]);
                        let dy = f64::from(prev[1]) - f64::from(pt[1]);
                        dx * dx + dy * dy > 1e-8
                    }) {
                        path.push(pt);
                    }
                }
                if path.last().is_none_or(|&prev| {
                    let dx = f64::from(prev[0]) - f64::from(goal[0]);
                    let dy = f64::from(prev[1]) - f64::from(goal[1]);
                    dx * dx + dy * dy > 1e-8
                }) {
                    path.push(goal);
                }
                return Some(path);
            }
            if current.g_cost > g_score[current.node] + 1e-12 {
                continue;
            }
            let cur_pos = if current.node == start_tri {
                s
            } else {
                came_from[current.node].map_or(self.graph[current.node].centroid, |(_, mid)| mid)
            };
            for &(next, portal_mid) in &self.graph[current.node].neighbors {
                let step = dist_sq(cur_pos, portal_mid).sqrt();
                let tentative_g = current.g_cost + step;
                if tentative_g + 1e-12 < g_score[next] {
                    g_score[next] = tentative_g;
                    came_from[next] = Some((current.node, portal_mid));
                    let h = dist_sq(portal_mid, g).sqrt();
                    open.push(AStarState {
                        f_cost: tentative_g + h,
                        g_cost: tentative_g,
                        node: next,
                    });
                }
            }
        }
        None
    }
}

/// One registered light occluder polygon entry in [`OcclusionPolygonConsumer`].
#[derive(Clone, Debug, PartialEq)]
pub struct OcclusionPolygonEntry {
    /// Stable source identity.
    pub source: PolygonSourceKey,
    /// Chunk coordinates.
    pub chunk: [i32; 2],
    /// Normalized occluder polygon with holes.
    pub polygon: NormalizedPolygon,
    /// Oriented world-space occluder edge segments.
    pub segments: Vec<OccluderSegment2d>,
    /// Bounding box.
    pub aabb: Aabb2d,
}

/// Hit result from [`OcclusionPolygonConsumer::cast_shadow_ray`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OcclusionRayHit2d {
    /// Distance along the normalized ray direction.
    pub distance: f32,
    /// Hit point in world space.
    pub point: [f32; 2],
    /// Outward unit normal at the occluder segment.
    pub normal: [f32; 2],
    /// Source identity of the occluder polygon.
    pub source: PolygonSourceKey,
}

/// Runtime 2D light-occlusion consumer of authored `regia.occlusion_polygons`.
#[derive(Clone, Debug, Default)]
pub struct OcclusionPolygonConsumer {
    chunks: BTreeMap<(Entity, [i32; 2]), Vec<OcclusionPolygonEntry>>,
}

impl OcclusionPolygonConsumer {
    fn build_chunks(entries: &[AuthoredWorldPolygon]) -> BTreeMap<[i32; 2], Vec<OcclusionPolygonEntry>> {
        let mut by_chunk: BTreeMap<[i32; 2], BTreeMap<PolygonSourceKey, OcclusionPolygonEntry>> =
            BTreeMap::new();
        for item in entries {
            let segments = item.polygon.boundary_segments();
            let entry = OcclusionPolygonEntry {
                source: item.source,
                chunk: item.chunk,
                aabb: item.polygon.aabb(),
                polygon: item.polygon.clone(),
                segments,
            };
            by_chunk.entry(item.chunk).or_default().insert(item.source, entry);
        }
        by_chunk
            .into_iter()
            .map(|(chunk, map)| (chunk, map.into_values().collect()))
            .collect()
    }

    fn apply_chunks(&mut self, entity: Entity, built: BTreeMap<[i32; 2], Vec<OcclusionPolygonEntry>>) {
        self.remove_map(entity);
        for (chunk, list) in built {
            if !list.is_empty() {
                self.chunks.insert((entity, chunk), list);
            }
        }
    }

    fn remove_map(&mut self, entity: Entity) {
        self.chunks.retain(|&(e, _), _| e != entity);
    }

    /// Total occlusion polygon entries currently registered.
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.chunks.values().map(Vec::len).sum()
    }

    /// Total occluder segments across all registered entries.
    #[must_use]
    pub fn segment_count(&self) -> usize {
        self.chunks
            .values()
            .flat_map(|list| list.iter())
            .map(|e| e.segments.len())
            .sum()
    }

    /// Number of occupied chunks currently registered.
    #[must_use]
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// All occlusion entries owned by `entity`.
    #[must_use]
    pub fn entries_for_map(&self, entity: Entity) -> Vec<&OcclusionPolygonEntry> {
        self.chunks
            .iter()
            .filter(|&(&(e, _), _)| e == entity)
            .flat_map(|(_, list)| list.iter())
            .collect()
    }

    /// True when any occluder segment blocks the line of sight from `light_pos` to `target_pos`.
    #[must_use]
    pub fn is_occluded(&self, light_pos: [f32; 2], target_pos: [f32; 2]) -> bool {
        let dx = f64::from(target_pos[0]) - f64::from(light_pos[0]);
        let dy = f64::from(target_pos[1]) - f64::from(light_pos[1]);
        let dist = (dx * dx + dy * dy).sqrt();
        if !dist.is_finite() || dist <= 1e-4 {
            return false;
        }
        let Some(hit) =
            self.cast_shadow_ray(light_pos, [(dx / dist) as f32, (dy / dist) as f32], dist as f32)
        else {
            return false;
        };
        f64::from(hit.distance) < dist - 1e-4
    }

    /// Casts a shadow ray from `origin` along `dir` up to `max_dist`, returning the nearest hit.
    #[must_use]
    pub fn cast_shadow_ray(
        &self,
        origin: [f32; 2],
        dir: [f32; 2],
        max_dist: f32,
    ) -> Option<OcclusionRayHit2d> {
        let (orig, unit_dir, max_d) = normalize_ray(origin, dir, max_dist)?;
        let mut best: Option<(f64, OcclusionRayHit2d)> = None;
        for list in self.chunks.values() {
            for entry in list {
                let limit = best.map_or(max_d, |(d, _)| d);
                if !entry.aabb.intersects_ray(orig, unit_dir, limit) {
                    continue;
                }
                for seg in &entry.segments {
                    if let Some((t, point)) = ray_intersect_segment(orig, unit_dir, 1e-5, limit, seg)
                        && best.is_none_or(|(prev_t, _)| t < prev_t)
                    {
                        best = Some((
                            t,
                            OcclusionRayHit2d {
                                distance: t as f32,
                                point,
                                normal: seg.normal,
                                source: entry.source,
                            },
                        ));
                    }
                }
            }
        }
        best.map(|(_, hit)| hit)
    }

    /// All occluder segments whose entry bounding box intersects `min..=max`.
    #[must_use]
    pub fn segments_in_rect(&self, min: [f32; 2], max: [f32; 2]) -> Vec<&OccluderSegment2d> {
        let query = Aabb2d { min, max };
        let mut out = Vec::new();
        for list in self.chunks.values() {
            for entry in list {
                if entry.aabb.intersects(&query) {
                    out.extend(entry.segments.iter());
                }
            }
        }
        out
    }
}

/// Consumer adapter interface for external or custom runtime polygon consumers.
pub trait PolygonConsumerAdapter: Send + Sync + 'static {
    /// Stable unique identifier for this adapter.
    fn id(&self) -> &str;
    /// Shape kinds this adapter consumes.
    fn kinds(&self) -> &[TileShapeKind];
    /// Atomically replaces all polygons of `kind` owned by `entity`.
    fn sync_map(
        &mut self,
        entity: Entity,
        kind: TileShapeKind,
        entries: &[AuthoredWorldPolygon],
    ) -> Result<(), PolygonConsumerError>;
    /// Removes all polygons owned by `entity`.
    fn remove_map(&mut self, entity: Entity);
}

/// Diagnostic recorded when a tilemap edit or load contains invalid polygon data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolygonSyncDiagnostic {
    /// Owning tilemap entity.
    pub entity: Entity,
    /// Shape kind that failed validation.
    pub kind: TileShapeKind,
    /// Validation or decode error.
    pub error: PolygonConsumerError,
}

fn is_builtin_adapter_id(id: &str) -> bool {
    matches!(
        id,
        PHYSICS_ADAPTER_ID | NAVIGATION_ADAPTER_ID | OCCLUSION_ADAPTER_ID
    )
}

/// ECS resource holding the connected runtime 2D polygon consumers (physics, navigation, occlusion)
/// and any custom [`PolygonConsumerAdapter`]s.
#[derive(Resource, Default)]
pub struct TilePolygonConsumers {
    physics: PhysicsPolygonConsumer,
    navigation: NavPolygonConsumer,
    occlusion: OcclusionPolygonConsumer,
    adapters: BTreeMap<String, Box<dyn PolygonConsumerAdapter>>,
    committed: HashMap<(Entity, TileShapeKind), Vec<AuthoredWorldPolygon>>,
    diagnostics: Vec<PolygonSyncDiagnostic>,
    sync_generation: u64,
    adapter_revision: u64,
}

impl TilePolygonConsumers {
    /// Registers a custom polygon consumer adapter. Refuses duplicate adapter identifiers
    /// (including the built-in physics, navigation and occlusion adapter identifiers).
    pub fn register_adapter(
        &mut self,
        adapter: Box<dyn PolygonConsumerAdapter>,
    ) -> Result<(), PolygonConsumerError> {
        let id = adapter.id().to_owned();
        if is_builtin_adapter_id(&id) || self.adapters.contains_key(&id) {
            return Err(PolygonConsumerError::DuplicateAdapter(id));
        }
        self.adapters.insert(id, adapter);
        self.adapter_revision = self.adapter_revision.wrapping_add(1).max(1);
        Ok(())
    }

    /// Removes a previously registered custom adapter by identifier.
    pub fn unregister_adapter(&mut self, id: &str) -> Result<(), PolygonConsumerError> {
        if self.adapters.remove(id).is_none() {
            return Err(PolygonConsumerError::UnknownAdapter(id.to_owned()));
        }
        self.adapter_revision = self.adapter_revision.wrapping_add(1).max(1);
        Ok(())
    }

    /// True when a built-in or custom adapter with `id` is registered.
    #[must_use]
    pub fn has_adapter(&self, id: &str) -> bool {
        is_builtin_adapter_id(id) || self.adapters.contains_key(id)
    }

    /// Sorted list of all registered adapter identifiers (built-in and custom).
    #[must_use]
    pub fn adapter_ids(&self) -> Vec<&str> {
        let mut ids = vec![NAVIGATION_ADAPTER_ID, OCCLUSION_ADAPTER_ID, PHYSICS_ADAPTER_ID];
        ids.extend(self.adapters.keys().map(String::as_str));
        ids.sort_unstable();
        ids
    }

    /// The built-in 2D physics polygon consumer.
    #[must_use]
    pub fn physics(&self) -> &PhysicsPolygonConsumer {
        &self.physics
    }

    /// The built-in 2D navigation polygon consumer.
    #[must_use]
    pub fn navigation(&self) -> &NavPolygonConsumer {
        &self.navigation
    }

    /// The built-in 2D occlusion polygon consumer.
    #[must_use]
    pub fn occlusion(&self) -> &OcclusionPolygonConsumer {
        &self.occlusion
    }

    /// Active validation/decode diagnostics from the most recent tilemap syncs.
    #[must_use]
    pub fn diagnostics(&self) -> &[PolygonSyncDiagnostic] {
        &self.diagnostics
    }

    /// Monotonic counter incremented when a sync commits changes.
    #[must_use]
    pub fn sync_generation(&self) -> u64 {
        self.sync_generation
    }

    /// Publishes one normalized polygon for `entity` into all listed shape `kinds` atomically.
    pub fn sync_authored_polygon(
        &mut self,
        entity: Entity,
        polygon: NormalizedPolygon,
        collision: TileCollision,
        kinds: &[TileShapeKind],
    ) -> Result<(), PolygonConsumerError> {
        let mut unique_kinds: Vec<TileShapeKind> = Vec::with_capacity(kinds.len());
        for &kind in kinds {
            if !unique_kinds.contains(&kind) {
                unique_kinds.push(kind);
            }
        }
        let authored = AuthoredWorldPolygon {
            source: PolygonSourceKey {
                entity,
                layer: 0,
                x: 0,
                y: 0,
                shape_index: 0,
            },
            chunk: [0, 0],
            collision,
            polygon,
        };
        let mut prev_snapshots: Vec<(TileShapeKind, Vec<AuthoredWorldPolygon>)> =
            Vec::with_capacity(unique_kinds.len());
        for &kind in &unique_kinds {
            let prev = self.committed.get(&(entity, kind)).cloned().unwrap_or_default();
            if let Err(err) = self.sync_map_entries(entity, kind, std::slice::from_ref(&authored)) {
                for (done_kind, old_entries) in prev_snapshots {
                    let _ = self.sync_map_entries(entity, done_kind, &old_entries);
                }
                return Err(err);
            }
            prev_snapshots.push((kind, prev));
        }
        Ok(())
    }

    /// Atomically replaces all polygons of `kind` owned by `entity` across built-in and custom
    /// adapters; rolls back without mutating state on error.
    pub fn sync_map_entries(
        &mut self,
        entity: Entity,
        kind: TileShapeKind,
        entries: &[AuthoredWorldPolygon],
    ) -> Result<(), PolygonConsumerError> {
        // Stage 1: prepare built-in consumer data before mutating anything.
        enum StagedBuiltIn {
            Physics(BTreeMap<[i32; 2], Vec<CollisionPolygonEntry>>),
            Navigation(BTreeMap<[i32; 2], Vec<NavPolygonEntry>>),
            Occlusion(BTreeMap<[i32; 2], Vec<OcclusionPolygonEntry>>),
        }
        let staged = match kind {
            TileShapeKind::Collision => {
                StagedBuiltIn::Physics(PhysicsPolygonConsumer::build_chunks(entries)?)
            }
            TileShapeKind::Navigation => {
                StagedBuiltIn::Navigation(NavPolygonConsumer::build_chunks(entries)?)
            }
            TileShapeKind::Occlusion => {
                StagedBuiltIn::Occlusion(OcclusionPolygonConsumer::build_chunks(entries))
            }
        };

        // Stage 2: sync subscribed custom adapters; roll back any already-updated adapter on error.
        let previous = self.committed.get(&(entity, kind)).cloned().unwrap_or_default();
        let mut updated_adapters: Vec<String> = Vec::new();
        for (id, adapter) in &mut self.adapters {
            if !adapter.kinds().contains(&kind) {
                continue;
            }
            if let Err(err) = adapter.sync_map(entity, kind, entries) {
                for rollback_id in updated_adapters {
                    if let Some(prev_adapter) = self.adapters.get_mut(&rollback_id) {
                        let _ = prev_adapter.sync_map(entity, kind, &previous);
                    }
                }
                return Err(err);
            }
            updated_adapters.push(id.clone());
        }

        // Stage 3: commit built-in consumer and snapshot.
        match staged {
            StagedBuiltIn::Physics(built) => self.physics.apply_chunks(entity, built),
            StagedBuiltIn::Navigation(built) => self.navigation.apply_chunks(entity, built),
            StagedBuiltIn::Occlusion(built) => self.occlusion.apply_chunks(entity, built),
        }
        if entries.is_empty() {
            self.committed.remove(&(entity, kind));
        } else {
            self.committed.insert((entity, kind), entries.to_vec());
        }
        self.sync_generation = self.sync_generation.wrapping_add(1).max(1);
        Ok(())
    }

    /// Removes all polygons owned by `entity` from every built-in and custom adapter.
    pub fn remove_map(&mut self, entity: Entity) {
        self.physics.remove_map(entity);
        self.navigation.remove_map(entity);
        self.occlusion.remove_map(entity);
        for adapter in self.adapters.values_mut() {
            adapter.remove_map(entity);
        }
        self.committed.retain(|&(e, _), _| e != entity);
        self.diagnostics.retain(|d| d.entity != entity);
        self.sync_generation = self.sync_generation.wrapping_add(1).max(1);
    }

    fn set_diagnostic(&mut self, entity: Entity, kind: TileShapeKind, error: PolygonConsumerError) {
        self.diagnostics
            .retain(|d| !(d.entity == entity && d.kind == kind));
        self.diagnostics
            .push(PolygonSyncDiagnostic { entity, kind, error });
    }

    fn clear_diagnostic(&mut self, entity: Entity, kind: TileShapeKind) {
        self.diagnostics
            .retain(|d| !(d.entity == entity && d.kind == kind));
    }
}

#[derive(Debug, Default)]
struct MapPolygonSyncEntry {
    map_path: String,
    visible: bool,
    assets_revision: u64,
    adapter_revision: u64,
    transform_bits: [u32; 12],
}

#[derive(Resource, Default, Debug)]
pub(crate) struct TilePolygonSyncState {
    maps: HashMap<Entity, MapPolygonSyncEntry>,
}

fn affine_bits(global: Option<GlobalTransform>) -> [u32; 12] {
    let tf = global.map_or(Affine3A::IDENTITY, |g| g.0);
    let cols = tf.matrix3.to_cols_array();
    let tr = tf.translation.to_array();
    [
        cols[0].to_bits(),
        cols[1].to_bits(),
        cols[2].to_bits(),
        cols[3].to_bits(),
        cols[4].to_bits(),
        cols[5].to_bits(),
        cols[6].to_bits(),
        cols[7].to_bits(),
        cols[8].to_bits(),
        tr[0].to_bits(),
        tr[1].to_bits(),
        tr[2].to_bits(),
    ]
}

fn map_has_polygons_for_kind(map: &TileMapAsset, kind: TileShapeKind) -> bool {
    let key = kind.key();
    map.tilesets
        .iter()
        .any(|set| set.tiles.iter().any(|def| def.properties.contains_key(key)))
}

fn extract_map_polygons(
    entity: Entity,
    map: &TileMapAsset,
    global_transform: &Affine3A,
    kind: TileShapeKind,
) -> Result<Vec<AuthoredWorldPolygon>, PolygonConsumerError> {
    if !map_has_polygons_for_kind(map, kind) {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (layer_idx, map_layer) in map.layers.iter().enumerate() {
        let MapLayer::Tiles(layer) = map_layer else {
            continue;
        };
        if !layer.visible {
            continue;
        }
        if kind == TileShapeKind::Occlusion
            && matches!(
                layer.properties.get(CASTS_SHADOWS_KEY),
                Some(PropertyValue::Bool(false))
            )
        {
            continue;
        }
        let width = u64::from(map.width.max(1));
        for (i, &raw) in layer.data.iter().enumerate() {
            let (gid, flags) = split_gid(raw);
            let Some((set_idx, local_id)) = map.tileset_for(gid) else {
                continue;
            };
            let set = &map.tilesets[set_idx];
            let Some(def) = set.tile(local_id) else {
                continue;
            };
            let x = (i as u64 % width) as u32;
            let y = (i as u64 / width) as u32;
            let raw_polys = tile_polygons(def, kind).map_err(|source| PolygonConsumerError::TileData {
                layer: layer_idx,
                x,
                y,
                kind,
                source,
            })?;
            if raw_polys.is_empty() {
                continue;
            }
            let world_rings: Vec<Vec<[f32; 2]>> = raw_polys
                .iter()
                .map(|poly| {
                    tile_polygon_to_world(map, set, (x, y), flags, layer.offset, global_transform, poly)
                })
                .collect();
            let normalized = NormalizedPolygon::from_rings(&world_rings)?;
            let chunk = [(x / POLYGON_CHUNK_SIZE) as i32, (y / POLYGON_CHUNK_SIZE) as i32];
            let effective_collision = if def.collision == TileCollision::OneWay {
                TileCollision::OneWay
            } else {
                TileCollision::Solid
            };
            for (shape_index, polygon) in normalized.into_iter().enumerate() {
                out.push(AuthoredWorldPolygon {
                    source: PolygonSourceKey {
                        entity,
                        layer: layer_idx,
                        x,
                        y,
                        shape_index,
                    },
                    chunk,
                    collision: effective_collision,
                    polygon,
                });
            }
        }
    }
    Ok(out)
}

/// `PostUpdate`: synchronizes authored tile polygons from live [`crate::TileMap`] entities into
/// [`TilePolygonConsumers`].
///
/// Runs in O(active tilemaps) when no map asset, visibility, transform or adapter registration
/// changed. Despawned or hidden tilemaps release their consumer entries; invalid polygon edits
/// record a diagnostic and preserve the previously committed consumer state.
#[tracing::instrument(skip_all)]
pub fn sync_tile_polygons(world: &mut World) {
    if !world.contains_resource::<TilePolygonConsumers>() {
        world.init_resource::<TilePolygonConsumers>();
    }
    let assets_revision = world
        .get_resource::<SpriteAssets>()
        .map_or(0, |assets| assets.revision);
    let adapter_revision = world.resource::<TilePolygonConsumers>().adapter_revision;

    // The skip cache is a resource, so take it out before the tilemap query. Paths are
    // cloned only for maps whose fingerprint changed: a steady frame does not allocate
    // one `String` per live map.
    let mut state = world
        .remove_resource::<TilePolygonSyncState>()
        .unwrap_or_default();

    type DirtyTileMap = (Entity, String, bool, Option<GlobalTransform>, [u32; 12]);

    let mut live_set: BTreeSet<Entity> = BTreeSet::new();
    let mut dirty: Vec<DirtyTileMap> = Vec::new();
    {
        let mut query = world.query::<(Entity, &TileMap, Option<&GlobalTransform>)>();
        for (entity, map, global) in query.iter(world) {
            live_set.insert(entity);
            let tf_bits = affine_bits(global.copied());
            let needs_sync = match state.maps.get(&entity) {
                None => true,
                Some(entry) => {
                    entry.map_path != map.map
                        || entry.visible != map.visible
                        || entry.assets_revision != assets_revision
                        || entry.adapter_revision != adapter_revision
                        || entry.transform_bits != tf_bits
                }
            };
            if needs_sync {
                dirty.push((entity, map.map.clone(), map.visible, global.copied(), tf_bits));
            }
        }
    }

    // `HashMap` key order changes between processes. Sort so custom adapters see despawns
    // in `Entity` order on every run.
    let mut stale_maps: Vec<Entity> = state
        .maps
        .keys()
        .copied()
        .filter(|entity| !live_set.contains(entity))
        .collect();
    stale_maps.sort_unstable();
    if !stale_maps.is_empty() {
        let mut consumers = world.resource_mut::<TilePolygonConsumers>();
        for entity in stale_maps {
            state.maps.remove(&entity);
            consumers.remove_map(entity);
        }
    }

    for (entity, map_path, visible, global, tf_bits) in dirty {
        let entry = state.maps.entry(entity).or_default();
        entry.map_path.clone_from(&map_path);
        entry.visible = visible;
        entry.assets_revision = assets_revision;
        entry.adapter_revision = adapter_revision;
        entry.transform_bits = tf_bits;

        let loaded = if visible && !map_path.is_empty() {
            world
                .get_resource::<SpriteAssets>()
                .and_then(|assets| assets.tilemap(&map_path))
                .cloned()
        } else {
            None
        };

        let Some(loaded) = loaded else {
            world.resource_mut::<TilePolygonConsumers>().remove_map(entity);
            continue;
        };

        let tf = global.map_or(Affine3A::IDENTITY, |g| g.0);
        for kind in TileShapeKind::ALL {
            match extract_map_polygons(entity, &loaded.map, &tf, kind) {
                Ok(entries) => {
                    let mut consumers = world.resource_mut::<TilePolygonConsumers>();
                    match consumers.sync_map_entries(entity, kind, &entries) {
                        Ok(()) => consumers.clear_diagnostic(entity, kind),
                        Err(err) => {
                            tracing::warn!(
                                target: "regia_2d",
                                map = %map_path,
                                kind = kind.name(),
                                error = %err,
                                "tile polygon consumer rejected update; preserving previous state"
                            );
                            consumers.set_diagnostic(entity, kind, err);
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        target: "regia_2d",
                        map = %map_path,
                        kind = kind.name(),
                        error = %err,
                        "tile polygon extraction failed; preserving previous consumer state"
                    );
                    world
                        .resource_mut::<TilePolygonConsumers>()
                        .set_diagnostic(entity, kind, err);
                }
            }
        }
    }

    world.insert_resource(state);
}

#[cfg(test)]
mod tests;
