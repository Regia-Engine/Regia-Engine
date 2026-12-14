// SPDX-License-Identifier: MPL-2.0
//! Outline-shaped lakes (ADR-11579): validation, point-in-polygon queries, shoreline distance, and
//! deterministic ear-clipping triangulation with island holes in the XZ plane.
//!
//! Coordinates are evaluated in `f64` inside `(u, v) = (x, -z)` so standard 2D counter-clockwise
//! orientation maps directly to a `+Y` upward triangle normal in Regia's right-handed world space.
//!
//! Algorithms (recorded in `docs/provenance.md`):
//! - Shoelace signed area and ray-casting point-in-polygon (O'Rourke 1998, *Computational Geometry
//!   in C*, Ch. 1 and § 7.4).
//! - Ear-clipping triangulation with rightmost-vertex horizontal hole bridging (Eberly 2002,
//!   "Triangulation by Ear Clipping"; O'Rourke 1998, Ch. 1 in-cone diagonal test).

use super::WaterBodyError;

/// Most vertices allowed across an outline lake's outer ring and all of its island holes combined.
pub const MAX_OUTLINE_POINTS: usize = 4096;

/// Most island holes allowed in a single outline lake.
pub const MAX_OUTLINE_HOLES: usize = 256;

/// Minimum squared edge length (m²): 10⁻⁵ m (0.01 mm) per edge.
const EDGE_EPS_SQ: f64 = 1.0e-10;

/// Minimum unsigned area (m²) for an outer boundary or hole ring.
const AREA_EPS: f64 = 1.0e-6;

/// Orientation predicate tolerance (m²).
const ORIENT_EPS: f64 = 1.0e-10;

/// Position equality tolerance squared (m²) for identifying shared bridge vertices.
const COINCIDE_EPS_SQ: f64 = 1.0e-18;

/// Internal 2D point in `(u, v) = (x, -z)` so math CCW is 3D `+Y` up.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pt {
    u: f64,
    v: f64,
}

impl Pt {
    #[inline]
    fn from_xz(p: [f32; 2]) -> Self {
        Self {
            u: f64::from(p[0]),
            v: -f64::from(p[1]),
        }
    }

    #[inline]
    fn dist_sq(self, other: Self) -> f64 {
        let du = self.u - other.u;
        let dv = self.v - other.v;
        du * du + dv * dv
    }

    #[inline]
    fn coincides(self, other: Self) -> bool {
        self.dist_sq(other) <= COINCIDE_EPS_SQ
    }
}

/// 2D cross product `(b - a) × (c - a)`: positive for CCW in `(u, v)` (`+Y` normal in XZ).
#[inline]
fn orient(a: Pt, b: Pt, c: Pt) -> f64 {
    (b.u - a.u) * (c.v - a.v) - (b.v - a.v) * (c.u - a.u)
}

/// Signed area in `(u, v)` (`> 0` CCW / `+Y` normal, `< 0` CW).
fn signed_area_pts(ring: &[Pt]) -> f64 {
    if ring.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..ring.len() {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        sum += a.u * b.v - b.u * a.v;
    }
    0.5 * sum
}

/// Unsigned area of a closed XZ ring in square meters (0 when fewer than 3 finite points).
#[must_use]
pub fn ring_area(ring: &[[f32; 2]]) -> f64 {
    if ring.len() < 3 || !ring.iter().all(|p| p[0].is_finite() && p[1].is_finite()) {
        return 0.0;
    }
    let pts: Vec<Pt> = ring.iter().copied().map(Pt::from_xz).collect();
    signed_area_pts(&pts).abs()
}

/// Net wet area of an outline lake (outer ring minus holes) in square meters.
#[must_use]
pub fn outline_area(outline: &[[f32; 2]], holes: &[Vec<[f32; 2]>]) -> f64 {
    let outer = ring_area(outline);
    let inner: f64 = holes.iter().map(|h| ring_area(h)).sum();
    (outer - inner).max(0.0)
}

/// XZ axis-aligned bounding box `[min_x, min_z, max_x, max_z]` of an outline ring; `None` when
/// empty or non-finite.
#[must_use]
pub fn outline_bounds_xz(outline: &[[f32; 2]]) -> Option<[f32; 4]> {
    if outline.is_empty() {
        return None;
    }
    let mut min_x = f32::INFINITY;
    let mut min_z = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_z = f32::NEG_INFINITY;
    for &[x, z] in outline {
        if !(x.is_finite() && z.is_finite()) {
            return None;
        }
        min_x = min_x.min(x);
        min_z = min_z.min(z);
        max_x = max_x.max(x);
        max_z = max_z.max(z);
    }
    Some([min_x, min_z, max_x, max_z])
}

/// `true` when `p` lies on closed segment `(a, b)` within tolerance.
fn point_on_segment(p: Pt, a: Pt, b: Pt) -> bool {
    let ab_u = b.u - a.u;
    let ab_v = b.v - a.v;
    let len2 = ab_u * ab_u + ab_v * ab_v;
    if len2 <= COINCIDE_EPS_SQ {
        return p.coincides(a);
    }
    let ap_u = p.u - a.u;
    let ap_v = p.v - a.v;
    let cross = ab_u * ap_v - ab_v * ap_u;
    if cross * cross > 1.0e-16 * len2 {
        return false;
    }
    let dot = ap_u * ab_u + ap_v * ab_v;
    let tol = 1.0e-9 * len2.sqrt();
    dot >= -tol && dot <= len2 + tol
}

/// Ray-casting test against a closed ring; `on_edge_result` decides points on the boundary.
fn point_in_ring(ring: &[Pt], p: Pt, on_edge_result: bool) -> bool {
    point_in_ring_by(ring.len(), |i| ring[i], p, on_edge_result)
}

/// `point_in_ring` over a ring of `n` vertices read through `at`, so the world-space XZ slices
/// can be tested in place without building a `Pt` ring (no allocation per query).
fn point_in_ring_by(n: usize, at: impl Fn(usize) -> Pt, p: Pt, on_edge_result: bool) -> bool {
    if n < 3 {
        return false;
    }
    let mut inside = false;
    for i in 0..n {
        let a = at(i);
        let b = at((i + 1) % n);
        if point_on_segment(p, a, b) {
            return on_edge_result;
        }
        if (a.v > p.v) != (b.v > p.v) {
            let u_hit = a.u + (p.v - a.v) * (b.u - a.u) / (b.v - a.v);
            if p.u < u_hit {
                inside = !inside;
            }
        }
    }
    inside
}

/// `true` when world `(x, z)` lies inside the outline lake (outer ring inclusive, strictly outside
/// every island hole).
///
/// Allocation-free: the water probe, surface and raycast march call this once per sample.
#[must_use]
pub fn contains(outline: &[[f32; 2]], holes: &[Vec<[f32; 2]>], x: f32, z: f32) -> bool {
    if !(x.is_finite() && z.is_finite()) || outline.len() < 3 {
        return false;
    }
    let p = Pt::from_xz([x, z]);
    if !point_in_ring_by(outline.len(), |i| Pt::from_xz(outline[i]), p, true) {
        return false;
    }
    !holes
        .iter()
        .any(|hole| point_in_ring_by(hole.len(), |i| Pt::from_xz(hole[i]), p, false))
}

/// Squared Euclidean distance from `p` to closed segment `(a, b)`.
fn point_segment_dist_sq(p: Pt, a: Pt, b: Pt) -> f64 {
    let ab_u = b.u - a.u;
    let ab_v = b.v - a.v;
    let len2 = ab_u * ab_u + ab_v * ab_v;
    if len2 <= COINCIDE_EPS_SQ {
        return p.dist_sq(a);
    }
    let t = (((p.u - a.u) * ab_u + (p.v - a.v) * ab_v) / len2).clamp(0.0, 1.0);
    let proj = Pt {
        u: a.u + t * ab_u,
        v: a.v + t * ab_v,
    };
    p.dist_sq(proj)
}

/// Minimum horizontal distance (m) from `(x, z)` to the outline lake's shoreline (outer boundary
/// and any island hole boundaries).
#[must_use]
pub fn distance_to_boundary(outline: &[[f32; 2]], holes: &[Vec<[f32; 2]>], x: f32, z: f32) -> f32 {
    if !(x.is_finite() && z.is_finite()) || outline.len() < 3 {
        return 0.0;
    }
    let p = Pt::from_xz([x, z]);
    let mut best = f64::INFINITY;
    let mut scan = |ring: &[[f32; 2]]| {
        let n = ring.len();
        if n < 2 {
            return;
        }
        for i in 0..n {
            let a = Pt::from_xz(ring[i]);
            let b = Pt::from_xz(ring[(i + 1) % n]);
            best = best.min(point_segment_dist_sq(p, a, b));
        }
    };
    scan(outline);
    for hole in holes {
        scan(hole);
    }
    if best.is_finite() { best.sqrt() as f32 } else { 0.0 }
}

/// `true` when closed segments `(a, b)` and `(c, d)` intersect or touch.
fn segments_touch(a: Pt, b: Pt, c: Pt, d: Pt) -> bool {
    let min_u1 = a.u.min(b.u);
    let max_u1 = a.u.max(b.u);
    let min_v1 = a.v.min(b.v);
    let max_v1 = a.v.max(b.v);
    let min_u2 = c.u.min(d.u);
    let max_u2 = c.u.max(d.u);
    let min_v2 = c.v.min(d.v);
    let max_v2 = c.v.max(d.v);
    let pad = 1.0e-9;
    if max_u1 + pad < min_u2 || max_u2 + pad < min_u1 || max_v1 + pad < min_v2 || max_v2 + pad < min_v1 {
        return false;
    }
    let o1 = orient(a, b, c);
    let o2 = orient(a, b, d);
    let o3 = orient(c, d, a);
    let o4 = orient(c, d, b);
    if ((o1 > ORIENT_EPS && o2 < -ORIENT_EPS) || (o1 < -ORIENT_EPS && o2 > ORIENT_EPS))
        && ((o3 > ORIENT_EPS && o4 < -ORIENT_EPS) || (o3 < -ORIENT_EPS && o4 > ORIENT_EPS))
    {
        return true;
    }
    point_on_segment(c, a, b)
        || point_on_segment(d, a, b)
        || point_on_segment(a, c, d)
        || point_on_segment(b, c, d)
}

/// `true` when adjacent edges `(prev, mid)` and `(mid, next)` fold back 180° onto each other.
fn adjacent_edges_fold_back(prev: Pt, mid: Pt, next: Pt) -> bool {
    let o = orient(prev, mid, next);
    let d1 = prev.dist_sq(mid);
    let d2 = next.dist_sq(mid);
    if o * o > 1.0e-16 * d1 * d2 {
        return false;
    }
    let dot = (prev.u - mid.u) * (next.u - mid.u) + (prev.v - mid.v) * (next.v - mid.v);
    dot > 0.0
}

/// Validates a single closed ring (outer or hole).
fn validate_ring(
    ring: &[[f32; 2]],
    field: &'static str,
    hole: Option<usize>,
) -> Result<Vec<Pt>, WaterBodyError> {
    if ring.len() < 3 {
        return Err(match hole {
            None => WaterBodyError::OutlineTooFewPoints(ring.len()),
            Some(index) => WaterBodyError::OutlineInvalidHole {
                index,
                reason: "a hole needs at least 3 points",
            },
        });
    }
    let mut pts = Vec::with_capacity(ring.len());
    for p in ring {
        if !(p[0].is_finite() && p[1].is_finite()) {
            return Err(WaterBodyError::NotFinite(field));
        }
        pts.push(Pt::from_xz(*p));
    }
    let n = pts.len();
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        if a.dist_sq(b) < EDGE_EPS_SQ {
            return Err(match hole {
                None => WaterBodyError::OutlineDegenerate("consecutive outline points coincide"),
                Some(index) => WaterBodyError::OutlineInvalidHole {
                    index,
                    reason: "consecutive hole points coincide",
                },
            });
        }
    }
    // Crossing edges first: a crossed ring such as a bowtie can have zero net area.
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        for j in (i + 2)..n {
            if i == 0 && j + 1 == n {
                continue;
            }
            let c = pts[j];
            let d = pts[(j + 1) % n];
            if segments_touch(a, b, c, d) {
                return Err(match hole {
                    None => WaterBodyError::OutlineSelfIntersects,
                    Some(index) => WaterBodyError::OutlineInvalidHole {
                        index,
                        reason: "hole self-intersects",
                    },
                });
            }
        }
    }
    if signed_area_pts(&pts).abs() < AREA_EPS {
        return Err(match hole {
            None => WaterBodyError::OutlineDegenerate("outline area is zero"),
            Some(index) => WaterBodyError::OutlineInvalidHole {
                index,
                reason: "hole area is zero",
            },
        });
    }
    for i in 0..n {
        let prev = pts[(i + n - 1) % n];
        let mid = pts[i];
        let next = pts[(i + 1) % n];
        if adjacent_edges_fold_back(prev, mid, next) {
            return Err(match hole {
                None => WaterBodyError::OutlineSelfIntersects,
                Some(index) => WaterBodyError::OutlineInvalidHole {
                    index,
                    reason: "hole self-intersects",
                },
            });
        }
    }
    Ok(pts)
}

/// Validates an outline lake's outer boundary and optional island holes.
///
/// # Errors
///
/// Returns the first structural or geometric invalidity found: too few or too many points,
/// non-finite coordinates, degenerate zero-length edges or zero area, self-intersections, or a
/// hole that leaves, touches or overlaps the outer ring or another hole.
pub fn validate_outline(outline: &[[f32; 2]], holes: &[Vec<[f32; 2]>]) -> Result<(), WaterBodyError> {
    if holes.len() > MAX_OUTLINE_HOLES {
        return Err(WaterBodyError::OutlineTooManyHoles {
            got: holes.len(),
            max: MAX_OUTLINE_HOLES,
        });
    }
    let total_points: usize = outline
        .len()
        .saturating_add(holes.iter().map(Vec::len).sum::<usize>());
    if total_points > MAX_OUTLINE_POINTS {
        return Err(WaterBodyError::OutlineTooManyPoints {
            got: total_points,
            max: MAX_OUTLINE_POINTS,
        });
    }
    let outer = validate_ring(outline, "outline.points", None)?;
    let mut hole_rings: Vec<Vec<Pt>> = Vec::with_capacity(holes.len());
    for (index, hole) in holes.iter().enumerate() {
        let pts = validate_ring(hole, "outline.holes", Some(index))?;
        // Every hole vertex must lie strictly inside the outer ring.
        for &p in &pts {
            if !point_in_ring(&outer, p, false) {
                return Err(WaterBodyError::OutlineInvalidHole {
                    index,
                    reason: "hole must lie strictly inside the outer outline",
                });
            }
        }
        // No hole edge may intersect or touch the outer boundary.
        let hn = pts.len();
        let on = outer.len();
        for hi in 0..hn {
            let ha = pts[hi];
            let hb = pts[(hi + 1) % hn];
            for oi in 0..on {
                let oa = outer[oi];
                let ob = outer[(oi + 1) % on];
                if segments_touch(ha, hb, oa, ob) {
                    return Err(WaterBodyError::OutlineInvalidHole {
                        index,
                        reason: "hole crosses or touches the outer outline",
                    });
                }
            }
        }
        // No hole may intersect, touch or nest inside another hole.
        for prev in &hole_rings {
            let pn = prev.len();
            for hi in 0..hn {
                let ha = pts[hi];
                let hb = pts[(hi + 1) % hn];
                for pi in 0..pn {
                    let pa = prev[pi];
                    let pb = prev[(pi + 1) % pn];
                    if segments_touch(ha, hb, pa, pb) {
                        return Err(WaterBodyError::OutlineInvalidHole {
                            index,
                            reason: "holes must not touch or overlap each other",
                        });
                    }
                }
            }
            if point_in_ring(prev, pts[0], true) || point_in_ring(&pts, prev[0], true) {
                return Err(WaterBodyError::OutlineInvalidHole {
                    index,
                    reason: "holes must not be nested inside each other",
                });
            }
        }
        hole_rings.push(pts);
    }
    Ok(())
}

/// Triangulated horizontal surface of an outline lake: deduplicated XZ vertices and CCW (`+Y`
/// upward normal) triangle list indices.
#[derive(Debug, Clone, PartialEq)]
pub struct OutlineTriangulation {
    /// World `(x, z)` positions (outer ring vertices followed by hole vertices).
    pub vertices: Vec<[f32; 2]>,
    /// Triangle indices (`3 * triangles`), each triangle oriented with a `+Y` normal.
    pub indices: Vec<u32>,
}

/// A polygon node in the ear-clipping ring.
#[derive(Debug, Clone, Copy)]
struct PolyNode {
    pt: Pt,
    vert: u32,
}

/// `true` when `target` lies inside the local interior cone of `poly[idx]` (CCW polygon).
fn in_cone(poly: &[PolyNode], idx: usize, target: Pt, strict: bool) -> bool {
    let n = poly.len();
    let prev = poly[(idx + n - 1) % n].pt;
    let cur = poly[idx].pt;
    let next = poly[(idx + 1) % n].pt;
    let corner = orient(prev, cur, next);
    let o_in = orient(prev, cur, target);
    let o_out = orient(cur, next, target);
    if corner >= -ORIENT_EPS {
        if strict {
            o_in > ORIENT_EPS && o_out > ORIENT_EPS
        } else {
            o_in >= -ORIENT_EPS && o_out >= -ORIENT_EPS
        }
    } else if strict {
        o_in > ORIENT_EPS || o_out > ORIENT_EPS
    } else {
        o_in >= -ORIENT_EPS || o_out >= -ORIENT_EPS
    }
}

/// `true` when `p` lies inside or on the boundary of CCW triangle `(a, b, c)`.
fn point_in_ccw_triangle(p: Pt, a: Pt, b: Pt, c: Pt) -> bool {
    orient(a, b, p) >= -ORIENT_EPS && orient(b, c, p) >= -ORIENT_EPS && orient(c, a, p) >= -ORIENT_EPS
}

/// `true` when `p` lies inside or on the boundary of triangle `(a, b, c)` of either winding.
fn point_in_any_triangle(p: Pt, a: Pt, b: Pt, c: Pt) -> bool {
    let area2 = orient(a, b, c);
    if area2 > 0.0 {
        point_in_ccw_triangle(p, a, b, c)
    } else if area2 < 0.0 {
        point_in_ccw_triangle(p, a, c, b)
    } else {
        point_on_segment(p, a, b) || point_on_segment(p, b, c) || point_on_segment(p, c, a)
    }
}

/// Finds the vertex index in `poly` mutually visible from a hole's rightmost vertex `m`
/// (Eberly 2002 § 3).
fn find_bridge_vertex(poly: &[PolyNode], m: Pt) -> Option<usize> {
    let n = poly.len();
    if n < 3 {
        return None;
    }

    // 1. Find the closest intersection I of the +u ray from M with the outer polygon's edges.
    let mut best_u = f64::INFINITY;
    let mut hit_edge: Option<(usize, usize)> = None;
    let mut hit_vertex: Option<usize> = None;

    for i in 0..n {
        let j = (i + 1) % n;
        let a = poly[i].pt;
        let b = poly[j].pt;
        if a.u < m.u - 1.0e-12 && b.u < m.u - 1.0e-12 {
            continue;
        }
        let dv = b.v - a.v;
        if dv.abs() <= 1.0e-12 {
            // Horizontal edge: check if it lies on the ray line v == m.v.
            if (a.v - m.v).abs() <= 1.0e-12 {
                for &(idx, pt) in &[(i, a), (j, b)] {
                    if pt.u >= m.u - 1.0e-12 && pt.u < best_u - 1.0e-12 {
                        best_u = pt.u;
                        hit_vertex = Some(idx);
                        hit_edge = None;
                    }
                }
            }
            continue;
        }
        // Only upward edges (b.v > a.v) bound the CCW interior on the right of M, or check both
        // when hitting a vertex directly.
        if (a.v <= m.v && b.v >= m.v) || (b.v <= m.v && a.v >= m.v) {
            let t = (m.v - a.v) / dv;
            if !(-1.0e-12..=1.0 + 1.0e-12).contains(&t) {
                continue;
            }
            let u_hit = a.u + t * (b.u - a.u);
            if u_hit < m.u - 1.0e-12 {
                continue;
            }
            if u_hit < best_u - 1.0e-12 {
                best_u = u_hit;
                if t <= 1.0e-12 {
                    hit_vertex = Some(i);
                    hit_edge = None;
                } else if t >= 1.0 - 1.0e-12 {
                    hit_vertex = Some(j);
                    hit_edge = None;
                } else {
                    hit_vertex = None;
                    hit_edge = Some((i, j));
                }
            } else if (u_hit - best_u).abs() <= 1.0e-12 && hit_vertex.is_none() {
                if t <= 1.0e-12 {
                    hit_vertex = Some(i);
                    hit_edge = None;
                } else if t >= 1.0 - 1.0e-12 {
                    hit_vertex = Some(j);
                    hit_edge = None;
                }
            }
        }
    }

    // Choose the copy of a candidate vertex whose local interior cone faces M (matters when an
    // earlier hole bridge already duplicated that vertex in `poly`).
    let pick_copy = |pt: Pt, fallback: usize| -> usize {
        poly.iter()
            .enumerate()
            .find(|(idx, node)| node.pt.coincides(pt) && in_cone(poly, *idx, m, true))
            .or_else(|| {
                poly.iter()
                    .enumerate()
                    .find(|(idx, node)| node.pt.coincides(pt) && in_cone(poly, *idx, m, false))
            })
            .map_or(fallback, |(idx, _)| idx)
    };

    if let Some(v_idx) = hit_vertex {
        return Some(pick_copy(poly[v_idx].pt, v_idx));
    }

    let (ea, eb) = hit_edge?;
    let i_pt = Pt { u: best_u, v: m.v };
    let mut p_idx = if poly[ea].pt.u >= poly[eb].pt.u { ea } else { eb };
    let p_pt = poly[p_idx].pt;

    // 2. Check all reflex vertices inside triangle (M, I, P); if any exist, pick the one with
    //    smallest angle to the +u ray from M (ties: closest to M).
    let mut best_reflex: Option<(usize, f64, f64)> = None;
    for idx in 0..n {
        let r = poly[idx].pt;
        if r.coincides(m) || r.coincides(p_pt) {
            continue;
        }
        let prev = poly[(idx + n - 1) % n].pt;
        let next = poly[(idx + 1) % n].pt;
        // Reflex vertex (or coincident bridge vertex that may intrude).
        if orient(prev, r, next) > ORIENT_EPS {
            continue;
        }
        if !point_in_any_triangle(r, m, i_pt, p_pt) {
            continue;
        }
        let du = (r.u - m.u).max(0.0);
        let dv = (r.v - m.v).abs();
        let slope = if du > 1.0e-15 { dv / du } else { f64::INFINITY };
        let dist2 = m.dist_sq(r);
        let better = match best_reflex {
            None => true,
            Some((_, bs, bd)) => slope < bs - 1.0e-12 || ((slope - bs).abs() <= 1.0e-12 && dist2 < bd),
        };
        if better {
            best_reflex = Some((idx, slope, dist2));
        }
    }
    if let Some((r_idx, _, _)) = best_reflex {
        p_idx = r_idx;
    }
    Some(pick_copy(poly[p_idx].pt, p_idx))
}

/// Tests whether `poly[idx]` is a valid ear in the current CCW polygon.
fn is_ear(poly: &[PolyNode], idx: usize, min_orient: f64) -> bool {
    let n = poly.len();
    let prev = (idx + n - 1) % n;
    let next = (idx + 1) % n;
    let a = poly[prev].pt;
    let b = poly[idx].pt;
    let c = poly[next].pt;
    if orient(a, b, c) <= min_orient {
        return false;
    }
    if !in_cone(poly, prev, c, false) || !in_cone(poly, next, a, false) {
        return false;
    }
    for (k, node) in poly.iter().enumerate() {
        if k == prev || k == idx || k == next {
            continue;
        }
        let p = node.pt;
        if p.coincides(a) || p.coincides(b) || p.coincides(c) {
            continue;
        }
        if point_in_ccw_triangle(p, a, b, c) {
            return false;
        }
    }
    true
}

/// Quality metric for tie-breaking among valid ears (higher is better: avoids sliver triangles).
fn ear_quality(a: Pt, b: Pt, c: Pt) -> f64 {
    let area2 = orient(a, b, c).max(0.0);
    let perim2 = a.dist_sq(b) + b.dist_sq(c) + c.dist_sq(a);
    if perim2 <= COINCIDE_EPS_SQ {
        0.0
    } else {
        area2 / perim2
    }
}

/// Removes consecutive duplicate vertices and zero-width bridge spurs (`prev == next`) from the
/// active polygon ring.
fn prune_spurs(poly: &mut Vec<PolyNode>) -> bool {
    let mut changed = false;
    loop {
        let n = poly.len();
        if n < 3 {
            break;
        }
        let mut removed = false;
        for i in 0..n {
            let prev = (i + n - 1) % n;
            let next = (i + 1) % n;
            if poly[i].pt.coincides(poly[next].pt) || poly[prev].pt.coincides(poly[next].pt) {
                poly.remove(i);
                removed = true;
                changed = true;
                break;
            }
        }
        if !removed {
            break;
        }
    }
    changed
}

/// Triangulates a validated outline lake (outer ring plus optional island holes) into `+Y`-facing
/// triangles.
///
/// # Errors
///
/// Returns the first validation error from [`validate_outline`], or
/// [`WaterBodyError::OutlineDegenerate`] if the polygon cannot be triangulated.
pub fn triangulate_outline(
    outline: &[[f32; 2]],
    holes: &[Vec<[f32; 2]>],
) -> Result<OutlineTriangulation, WaterBodyError> {
    validate_outline(outline, holes)?;

    let mut vertices: Vec<[f32; 2]> =
        Vec::with_capacity(outline.len() + holes.iter().map(Vec::len).sum::<usize>());

    // Build outer ring normalized to CCW in (u, v) (+Y normal).
    let mut outer_nodes: Vec<PolyNode> = outline
        .iter()
        .map(|&p| {
            let vert = vertices.len() as u32;
            vertices.push(p);
            PolyNode {
                pt: Pt::from_xz(p),
                vert,
            }
        })
        .collect();
    let outer_pts: Vec<Pt> = outer_nodes.iter().map(|n| n.pt).collect();
    if signed_area_pts(&outer_pts) < 0.0 {
        outer_nodes.reverse();
    }

    // Build each hole normalized to CW in (u, v), keeping its rightmost vertex index.
    struct HoleRing {
        nodes: Vec<PolyNode>,
        rightmost: usize,
        max_u: f64,
        max_v: f64,
    }
    let mut hole_rings: Vec<HoleRing> = Vec::with_capacity(holes.len());
    for hole in holes {
        let mut nodes: Vec<PolyNode> = hole
            .iter()
            .map(|&p| {
                let vert = vertices.len() as u32;
                vertices.push(p);
                PolyNode {
                    pt: Pt::from_xz(p),
                    vert,
                }
            })
            .collect();
        let pts: Vec<Pt> = nodes.iter().map(|n| n.pt).collect();
        if signed_area_pts(&pts) > 0.0 {
            nodes.reverse();
        }
        let mut rightmost = 0usize;
        for (i, node) in nodes.iter().enumerate().skip(1) {
            let best = nodes[rightmost].pt;
            if node.pt.u > best.u || (node.pt.u == best.u && node.pt.v > best.v) {
                rightmost = i;
            }
        }
        let m = nodes[rightmost].pt;
        hole_rings.push(HoleRing {
            nodes,
            rightmost,
            max_u: m.u,
            max_v: m.v,
        });
    }

    // Bridge holes from rightmost to leftmost (Eberly 2002).
    hole_rings.sort_by(|a, b| {
        b.max_u
            .total_cmp(&a.max_u)
            .then_with(|| b.max_v.total_cmp(&a.max_v))
    });

    let mut poly = outer_nodes;
    for hole in hole_rings {
        let m_node = hole.nodes[hole.rightmost];
        let Some(p_idx) = find_bridge_vertex(&poly, m_node.pt) else {
            return Err(WaterBodyError::OutlineDegenerate(
                "could not connect island hole to outline",
            ));
        };
        let p_node = poly[p_idx];
        let h_len = hole.nodes.len();
        let mut splice = Vec::with_capacity(h_len + 2);
        for k in 0..h_len {
            splice.push(hole.nodes[(hole.rightmost + k) % h_len]);
        }
        splice.push(m_node);
        splice.push(p_node);
        poly.splice((p_idx + 1)..(p_idx + 1), splice);
    }

    // Ear clipping loop.
    let mut indices: Vec<u32> = Vec::with_capacity(poly.len().saturating_sub(2) * 3);
    let max_iters = poly.len().saturating_mul(poly.len()).max(16);
    let mut iters = 0usize;
    while poly.len() > 3 && iters < max_iters {
        iters += 1;
        if prune_spurs(&mut poly) {
            continue;
        }
        let n = poly.len();
        // Pick the best-quality strictly convex ear.
        let mut best: Option<(usize, f64)> = None;
        for i in 0..n {
            if is_ear(&poly, i, ORIENT_EPS) {
                let prev = (i + n - 1) % n;
                let next = (i + 1) % n;
                let q = ear_quality(poly[prev].pt, poly[i].pt, poly[next].pt);
                if best.is_none_or(|(_, bq)| q > bq) {
                    best = Some((i, q));
                }
            }
        }
        if let Some((ear, _)) = best {
            let prev = (ear + n - 1) % n;
            let next = (ear + 1) % n;
            indices.extend_from_slice(&[poly[prev].vert, poly[ear].vert, poly[next].vert]);
            poly.remove(ear);
            continue;
        }
        // Remove any collinear vertex along an edge (zero-area ear).
        let mut collinear = None;
        for i in 0..n {
            let prev = (i + n - 1) % n;
            let next = (i + 1) % n;
            if orient(poly[prev].pt, poly[i].pt, poly[next].pt).abs() <= ORIENT_EPS {
                collinear = Some(i);
                break;
            }
        }
        if let Some(i) = collinear {
            poly.remove(i);
            continue;
        }
        // Fallback: accept the highest-quality weakly convex ear.
        let mut fallback: Option<(usize, f64)> = None;
        for i in 0..n {
            if is_ear(&poly, i, -ORIENT_EPS) {
                let prev = (i + n - 1) % n;
                let next = (i + 1) % n;
                let q = ear_quality(poly[prev].pt, poly[i].pt, poly[next].pt);
                if fallback.is_none_or(|(_, bq)| q > bq) {
                    fallback = Some((i, q));
                }
            }
        }
        if let Some((ear, _)) = fallback {
            let prev = (ear + n - 1) % n;
            let next = (ear + 1) % n;
            if orient(poly[prev].pt, poly[ear].pt, poly[next].pt) > 0.0 {
                indices.extend_from_slice(&[poly[prev].vert, poly[ear].vert, poly[next].vert]);
            }
            poly.remove(ear);
            continue;
        }
        return Err(WaterBodyError::OutlineDegenerate(
            "outline triangulation stalled on degenerate geometry",
        ));
    }
    prune_spurs(&mut poly);
    if poly.len() == 3 && orient(poly[0].pt, poly[1].pt, poly[2].pt) > 0.0 {
        indices.extend_from_slice(&[poly[0].vert, poly[1].vert, poly[2].vert]);
    }
    if indices.is_empty() {
        return Err(WaterBodyError::OutlineDegenerate("outline produced no triangles"));
    }
    Ok(OutlineTriangulation { vertices, indices })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangle_area_sum(tri: &OutlineTriangulation) -> f64 {
        let mut total = 0.0;
        for chunk in tri.indices.as_chunks::<3>().0 {
            let a = Pt::from_xz(tri.vertices[chunk[0] as usize]);
            let b = Pt::from_xz(tri.vertices[chunk[1] as usize]);
            let c = Pt::from_xz(tri.vertices[chunk[2] as usize]);
            let o = orient(a, b, c);
            assert!(o > 0.0, "triangle {chunk:?} must face +Y (orient={o})");
            total += 0.5 * o;
        }
        total
    }

    #[test]
    fn concave_l_shape_triangulates_and_matches_queries() {
        // L-shape: 10x10 square with top-right 5x5 bay cut out (area = 75 m²).
        let outline = vec![
            [0.0, 0.0],
            [10.0, 0.0],
            [10.0, 5.0],
            [5.0, 5.0],
            [5.0, 10.0],
            [0.0, 10.0],
        ];
        let tri = triangulate_outline(&outline, &[]).expect("L-shape triangulates");
        assert_eq!(tri.indices.len(), 4 * 3);
        let area = triangle_area_sum(&tri);
        assert!((area - 75.0).abs() < 1.0e-5, "area {area} vs 75");
        // Wet interior in both arms.
        assert!(contains(&outline, &[], 2.5, 2.5));
        assert!(contains(&outline, &[], 7.5, 2.5));
        assert!(contains(&outline, &[], 2.5, 7.5));
        // Dry concave bay (inside AABB, outside outline).
        assert!(!contains(&outline, &[], 7.5, 7.5));
        assert!(!contains(&outline, &[], 5.1, 5.1));
        // Reversed winding gives identical net area and containment.
        let mut rev = outline.clone();
        rev.reverse();
        let tri_rev = triangulate_outline(&rev, &[]).expect("reversed L-shape triangulates");
        assert!((triangle_area_sum(&tri_rev) - 75.0).abs() < 1.0e-5);
        assert!(contains(&rev, &[], 2.5, 7.5));
        assert!(!contains(&rev, &[], 7.5, 7.5));
    }

    /// A triangle outline's water surface covers the polygon's cells on a fixed grid.
    #[test]
    fn outline_lake_covers_the_polygon() {
        // Right triangle (0, 0)-(8.5, 0)-(0, 8.5). Cell centers sit on a 1 m grid at half-integer
        // coordinates, so x + z is a whole number and no center lies on an edge.
        let outline = vec![[0.0, 0.0], [8.5, 0.0], [0.0, 8.5]];
        let mut wet = 0u32;
        let mut dry = 0u32;
        for i in -1..9 {
            for j in -1..9 {
                let x = i as f32 + 0.5;
                let z = j as f32 + 0.5;
                let inside = x >= 0.0 && z >= 0.0 && x + z <= 8.5;
                if contains(&outline, &[], x, z) {
                    assert!(inside, "cell ({x}, {z}) is wet outside the triangle");
                    wet += 1;
                } else {
                    assert!(!inside, "cell ({x}, {z}) is dry inside the triangle");
                    dry += 1;
                }
            }
        }
        assert!(wet > 0 && dry > 0, "wet {wet} dry {dry}");
    }

    #[test]
    fn concave_star_and_collinear_edges_triangulate() {
        // 5-pointed star (10 vertices, alternating outer r=10 and inner r=4).
        let mut star = Vec::with_capacity(10);
        for i in 0..10usize {
            let angle = (i as f32) * std::f32::consts::TAU / 10.0;
            let r = if i.is_multiple_of(2) { 10.0 } else { 4.0 };
            star.push([r * angle.cos(), r * angle.sin()]);
        }
        let tri = triangulate_outline(&star, &[]).expect("star triangulates");
        let want = ring_area(&star);
        let got = triangle_area_sum(&tri);
        assert!((got - want).abs() < 1.0e-3, "star area {got} vs {want}");
        assert!(contains(&star, &[], 0.0, 0.0));
        // Point between two star spikes (inside bounding box, outside star).
        let mid_angle = std::f32::consts::TAU / 10.0;
        assert!(!contains(
            &star,
            &[],
            7.0 * mid_angle.cos(),
            7.0 * mid_angle.sin()
        ));

        // Square with collinear midpoints on every side.
        let collinear = vec![
            [0.0, 0.0],
            [5.0, 0.0],
            [10.0, 0.0],
            [10.0, 5.0],
            [10.0, 10.0],
            [5.0, 10.0],
            [0.0, 10.0],
            [0.0, 5.0],
        ];
        let tri_c = triangulate_outline(&collinear, &[]).expect("collinear square triangulates");
        assert!((triangle_area_sum(&tri_c) - 100.0).abs() < 1.0e-5);
    }

    #[test]
    fn holes_single_and_multiple_islands_triangulate_and_exclude_dry_islands() {
        let outer = vec![[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]];
        let island_a = vec![[3.0, 3.0], [7.0, 3.0], [7.0, 7.0], [3.0, 7.0]];
        let island_b = vec![
            [12.0, 4.0],
            [17.0, 4.0],
            [17.0, 8.0],
            [14.0, 8.0],
            [14.0, 6.0],
            [12.0, 6.0],
        ];
        let holes = vec![island_a.clone(), island_b.clone()];
        let tri = triangulate_outline(&outer, &holes).expect("lake with 2 islands triangulates");
        let want = outline_area(&outer, &holes);
        let got = triangle_area_sum(&tri);
        assert!((got - want).abs() < 1.0e-4, "area {got} vs {want}");
        // Wet channel between islands.
        assert!(contains(&outer, &holes, 10.0, 5.0));
        // Dry inside both islands (including concave island_b).
        assert!(!contains(&outer, &holes, 5.0, 5.0));
        assert!(!contains(&outer, &holes, 15.0, 5.0));
        // Wet in the concave pocket of island_b.
        assert!(contains(&outer, &holes, 12.5, 7.5));
        // Distance to island shore is exact.
        let d = distance_to_boundary(&outer, &holes, 8.0, 5.0);
        assert!((d - 1.0).abs() < 1.0e-5, "distance to island_a edge: {d}");
    }

    #[test]
    fn concave_c_shape_with_hole_exercises_reflex_bridge_visibility() {
        // C-shape with a reflex peninsula directly to the right of a hole inside the lower arm,
        // forcing Eberly's reflex-vertex visibility selection.
        let outer = vec![
            [0.0, 0.0],
            [20.0, 0.0],
            [20.0, 20.0],
            [0.0, 20.0],
            [0.0, 14.0],
            [14.0, 14.0],
            [14.0, 6.0],
            [0.0, 6.0],
        ];
        // Island sits in the right-hand vertical bar and another in the bottom bar whose +x ray
        // hits the reflex corner at (14, 6) / right wall.
        let holes = vec![vec![[15.5, 8.0], [18.5, 8.0], [18.5, 12.0], [15.5, 12.0]]];
        let tri = triangulate_outline(&outer, &holes).expect("C-shape with hole triangulates");
        let want = outline_area(&outer, &holes);
        let got = triangle_area_sum(&tri);
        assert!((got - want).abs() < 1.0e-4, "area {got} vs {want}");
        assert!(contains(&outer, &holes, 19.0, 10.0));
        assert!(!contains(&outer, &holes, 17.0, 10.0));
        assert!(!contains(&outer, &holes, 5.0, 10.0));
    }

    #[test]
    fn validation_rejects_bad_outlines_and_holes() {
        // Too few points.
        assert!(matches!(
            validate_outline(&[[0.0, 0.0], [1.0, 0.0]], &[]),
            Err(WaterBodyError::OutlineTooFewPoints(2))
        ));
        // More points than MAX_OUTLINE_POINTS across the outer ring and its holes: a valid
        // circle one point over the cap, then a ring at the cap plus one triangle hole.
        let circle = |n: usize, r: f32| -> Vec<[f32; 2]> {
            (0..n)
                .map(|i| {
                    let a = i as f32 / n as f32 * std::f32::consts::TAU;
                    [100.0 + r * a.cos(), 100.0 + r * a.sin()]
                })
                .collect()
        };
        assert!(matches!(
            validate_outline(&circle(MAX_OUTLINE_POINTS + 1, 50.0), &[]),
            Err(WaterBodyError::OutlineTooManyPoints { got, max })
                if got == MAX_OUTLINE_POINTS + 1 && max == MAX_OUTLINE_POINTS
        ));
        let tri = vec![[99.0, 99.0], [101.0, 99.0], [100.0, 101.0]];
        assert!(matches!(
            validate_outline(&circle(MAX_OUTLINE_POINTS - 2, 50.0), std::slice::from_ref(&tri)),
            Err(WaterBodyError::OutlineTooManyPoints { got, .. }) if got == MAX_OUTLINE_POINTS + 1
        ));
        // The cap itself is allowed.
        assert!(validate_outline(&circle(MAX_OUTLINE_POINTS - 3, 50.0), &[tri]).is_ok());
        // More holes than MAX_OUTLINE_HOLES (counted before any ring is checked).
        let square = vec![[0.0, 0.0], [1000.0, 0.0], [1000.0, 1000.0], [0.0, 1000.0]];
        let many: Vec<Vec<[f32; 2]>> = (0..=MAX_OUTLINE_HOLES)
            .map(|i| {
                let (x, z) = (10.0 + (i % 16) as f32 * 50.0, 10.0 + (i / 16) as f32 * 50.0);
                vec![[x, z], [x + 5.0, z], [x + 5.0, z + 5.0]]
            })
            .collect();
        assert!(matches!(
            validate_outline(&square, &many),
            Err(WaterBodyError::OutlineTooManyHoles { got, max })
                if got == MAX_OUTLINE_HOLES + 1 && max == MAX_OUTLINE_HOLES
        ));
        assert!(
            validate_outline(&square, &many[..MAX_OUTLINE_HOLES]).is_ok(),
            "exactly MAX_OUTLINE_HOLES disjoint islands are allowed"
        );
        // Non-finite coordinates, in the outer ring and in a hole.
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let outer = vec![[0.0, 0.0], [10.0, 0.0], [10.0, bad], [0.0, 10.0]];
            assert!(matches!(
                validate_outline(&outer, &[]),
                Err(WaterBodyError::NotFinite("outline.points"))
            ));
            let square = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
            let hole = vec![[2.0, 2.0], [bad, 2.0], [4.0, 4.0]];
            assert!(matches!(
                validate_outline(&square, &[hole]),
                Err(WaterBodyError::NotFinite("outline.holes"))
            ));
        }
        // Self-intersecting bowtie.
        let bowtie = vec![[0.0, 0.0], [4.0, 4.0], [4.0, 0.0], [0.0, 4.0]];
        assert!(matches!(
            validate_outline(&bowtie, &[]),
            Err(WaterBodyError::OutlineSelfIntersects)
        ));
        // Zero-area collinear outline.
        let line = vec![[0.0, 0.0], [2.0, 0.0], [4.0, 0.0]];
        assert!(matches!(
            validate_outline(&line, &[]),
            Err(WaterBodyError::OutlineDegenerate(_))
        ));
        // Hole outside outer ring.
        let outer = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
        let outside_hole = vec![[12.0, 2.0], [14.0, 2.0], [14.0, 4.0]];
        assert!(matches!(
            validate_outline(&outer, &[outside_hole]),
            Err(WaterBodyError::OutlineInvalidHole { index: 0, .. })
        ));
        // Hole touching outer boundary.
        let touching_hole = vec![[0.0, 2.0], [3.0, 2.0], [3.0, 4.0]];
        assert!(matches!(
            validate_outline(&outer, &[touching_hole]),
            Err(WaterBodyError::OutlineInvalidHole { index: 0, .. })
        ));
        // Overlapping holes.
        let h1 = vec![[2.0, 2.0], [6.0, 2.0], [6.0, 6.0], [2.0, 6.0]];
        let h2 = vec![[5.0, 5.0], [8.0, 5.0], [8.0, 8.0], [5.0, 8.0]];
        assert!(matches!(
            validate_outline(&outer, &[h1, h2]),
            Err(WaterBodyError::OutlineInvalidHole { index: 1, .. })
        ));
        // Nested holes.
        let big = vec![[1.0, 1.0], [9.0, 1.0], [9.0, 9.0], [1.0, 9.0]];
        let small = vec![[3.0, 3.0], [7.0, 3.0], [7.0, 7.0], [3.0, 7.0]];
        assert!(matches!(
            validate_outline(&outer, &[big, small]),
            Err(WaterBodyError::OutlineInvalidHole { index: 1, .. })
        ));
    }

    #[test]
    fn two_holes_sharing_a_bridge_vertex_triangulate_cleanly() {
        // Two square islands stacked vertically with identical rightmost x = 14 so both holes
        // bridge to the outer polygon's right edge / shared vertex (20, 0) or (20, 20).
        let outer = vec![[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]];
        let hole_top = vec![[8.0, 2.0], [14.0, 2.0], [14.0, 8.0], [8.0, 8.0]];
        let hole_bot = vec![[8.0, 12.0], [14.0, 12.0], [14.0, 18.0], [8.0, 18.0]];
        let holes = vec![hole_top, hole_bot];
        let tri = triangulate_outline(&outer, &holes).expect("stacked holes triangulate");
        let want = outline_area(&outer, &holes);
        let got = triangle_area_sum(&tri);
        assert!((got - want).abs() < 1.0e-4, "area {got} vs {want}");
        assert!(
            contains(&outer, &holes, 11.0, 10.0),
            "channel between stacked holes is wet"
        );
        assert!(!contains(&outer, &holes, 11.0, 5.0), "top island is dry");
        assert!(!contains(&outer, &holes, 11.0, 15.0), "bottom island is dry");
    }

    #[test]
    fn narrow_fjord_and_spiral_concave_outline_triangulate() {
        // Spiral-like U-fjord with multiple deep reflex turns.
        let spiral = vec![
            [0.0, 0.0],
            [20.0, 0.0],
            [20.0, 20.0],
            [2.0, 20.0],
            [2.0, 4.0],
            [16.0, 4.0],
            [16.0, 16.0],
            [6.0, 16.0],
            [6.0, 8.0],
            [12.0, 8.0],
            [12.0, 12.0],
            [10.0, 12.0],
            [10.0, 10.0],
            [8.0, 10.0],
            [8.0, 14.0],
            [14.0, 14.0],
            [14.0, 6.0],
            [4.0, 6.0],
            [4.0, 18.0],
            [18.0, 18.0],
            [18.0, 2.0],
            [0.0, 2.0],
        ];
        let tri = triangulate_outline(&spiral, &[]).expect("spiral fjord triangulates");
        let want = ring_area(&spiral);
        let got = triangle_area_sum(&tri);
        assert!((got - want).abs() < 1.0e-3, "spiral area {got} vs {want}");
        assert!(contains(&spiral, &[], 10.0, 1.0));
        assert!(!contains(&spiral, &[], 10.0, 3.0));
        assert!(contains(&spiral, &[], 10.0, 5.0));
        assert!(!contains(&spiral, &[], 10.0, 7.0));
    }
}
