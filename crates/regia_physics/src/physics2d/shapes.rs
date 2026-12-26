// SPDX-License-Identifier: MPL-2.0
//! 2D collider shapes built on `regia_phys_core`'s planar geometry (ADR-15433, ADR-15739).
//!
//! Every convex and concave polygon, circle, capsule, segment, polyline, and oriented outline maps
//! deterministically onto planar `regia_phys_core::Shape` values with zero `rapier2d` usage.

use regia_core::math::Vec2;
use regia_ecs::prelude::*;
use regia_phys_core::float::{det_cmp, det_max, det_min};
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::planar::{
    MAX_PLANAR_COORD, MAX_PLANAR_POLYGON_VERTICES, PlanarChain, planar_polygon_area,
};
use regia_phys_core::linalg::Transform as CoreTransform;
use regia_phys_core::{BodyType, Shape};

/// Most points one 2D polyline collider may have.
pub const MAX_POLYLINE_POINTS: usize = 65_536;

/// Smallest positive half-extent or radius handed to the planar prism/circle builders (0.1 mm).
pub(crate) const MIN_SHAPE_EXTENT: f32 = 1.0e-4;

/// Half-thickness (radius, 1 mm) used for two-sided `Segment` and `Polyline` colliders so both
/// sides collide symmetrically without opposing zero-thickness normal fights.
const SEGMENT_CAPSULE_RADIUS: f32 = 1.0e-3;

/// Minimum squared length for a non-degenerate 2D segment.
const MIN_SEGMENT_LEN_SQ: f32 = 1.0e-12;

/// One oriented 2D chain for [`ColliderShape2d::PlanarOutline`].
///
/// Solid geometry lies to the **left** of each directed segment `points[i] -> points[i + 1]`, so
/// the outward contact normal is `(dy, -dx) / len`. Open chains may supply chunk-border ghost
/// continuations so sliding bodies cross chunk seams without snagging.
#[derive(Reflect, Clone, Debug, PartialEq)]
pub struct OutlineChain2d {
    /// Ordered 2D XY vertices along the boundary.
    pub points: Vec<Vec2>,
    /// When `true`, connects the last vertex back to the first as a closed loop.
    pub closed: bool,
    /// Optional continuing vertex before `points[0]` across a chunk boundary (open chains only).
    pub ghost_prev: Option<Vec2>,
    /// Optional continuing vertex after the last point across a chunk boundary (open chains only).
    pub ghost_next: Option<Vec2>,
}

impl OutlineChain2d {
    /// An open oriented chain with no chunk-border ghost continuations.
    #[must_use]
    pub fn open(points: Vec<Vec2>) -> Self {
        Self {
            points,
            closed: false,
            ghost_prev: None,
            ghost_next: None,
        }
    }

    /// A closed oriented loop (solid on the left of each directed edge).
    #[must_use]
    pub fn closed(points: Vec<Vec2>) -> Self {
        Self {
            points,
            closed: true,
            ghost_prev: None,
            ghost_next: None,
        }
    }

    /// Attaches optional chunk-border ghost continuations to an open chain.
    #[must_use]
    pub fn with_ghosts(mut self, ghost_prev: Option<Vec2>, ghost_next: Option<Vec2>) -> Self {
        self.ghost_prev = ghost_prev;
        self.ghost_next = ghost_next;
        self
    }
}

/// A 2D collider shape (local to the entity, before `Collider2d::offset`).
#[derive(Reflect, Clone, Debug, PartialEq)]
pub enum ColliderShape2d {
    /// Circle.
    Ball {
        /// Radius.
        radius: f32,
    },
    /// Box.
    Cuboid {
        /// Half width and half height.
        half_extents: Vec2,
    },
    /// Vertical capsule.
    Capsule {
        /// Half the distance between the cap centres.
        half_height: f32,
        /// Cap radius.
        radius: f32,
    },
    /// A two-sided line segment.
    Segment {
        /// First end.
        a: Vec2,
        /// Second end.
        b: Vec2,
    },
    /// The convex hull of the points (a degenerate set, such as collinear points, is skipped with a warning).
    ConvexPolygon {
        /// Points.
        points: Vec<Vec2>,
    },
    /// A simple concave (or convex) polygon ring, deterministically decomposed into convex pieces.
    ConcavePolygon {
        /// Ring vertices (either counter-clockwise or clockwise winding is accepted).
        points: Vec<Vec2>,
    },
    /// An open two-sided chain of segments (terrain outlines and walls).
    Polyline {
        /// Points.
        points: Vec<Vec2>,
    },
    /// Oriented one-sided static boundary chains with smooth Voronoi edge adjacency.
    PlanarOutline {
        /// Oriented boundary chains (static colliders only).
        chains: Vec<OutlineChain2d>,
    },
}

impl Default for ColliderShape2d {
    fn default() -> Self {
        Self::Cuboid {
            half_extents: Vec2::splat(0.5),
        }
    }
}

#[inline]
pub(crate) fn coord_ok(v: f32) -> bool {
    v.is_finite() && v.abs() <= MAX_PLANAR_COORD
}

#[inline]
pub(crate) fn point_ok(p: Vec2) -> bool {
    coord_ok(p.x) && coord_ok(p.y)
}

#[inline]
fn sanitize_extent(v: f32) -> f32 {
    if !v.is_finite() || v < MIN_SHAPE_EXTENT {
        MIN_SHAPE_EXTENT
    } else {
        det_min(v, MAX_PLANAR_COORD * 0.5)
    }
}

#[inline]
fn sanitize_half_height(v: f32) -> f32 {
    if !v.is_finite() || v <= 0.0 {
        0.0
    } else {
        det_min(v, MAX_PLANAR_COORD * 0.5)
    }
}

#[inline]
fn orient_2d_f64(a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> f64 {
    let ax = f64::from(a[0]);
    let ay = f64::from(a[1]);
    let bx = f64::from(b[0]);
    let by = f64::from(b[1]);
    let cx = f64::from(c[0]);
    let cy = f64::from(c[1]);
    (bx - ax) * (cy - ay) - (by - ay) * (cx - ax)
}

/// Computes the strict counter-clockwise 2D convex hull of `points` using Andrew's monotone chain.
///
/// Returns `None` when fewer than three points are given, any coordinate is non-finite or exceeds
/// `MAX_PLANAR_COORD`, or the resulting hull has fewer than three vertices or degenerate area.
pub(crate) fn convex_hull_2d(points: &[Vec2]) -> Option<Vec<[f32; 2]>> {
    if points.len() < 3 || !points.iter().all(|p| point_ok(*p)) {
        return None;
    }
    let mut pts: Vec<[f32; 2]> = points
        .iter()
        .map(|p| {
            [
                if p.x == 0.0 { 0.0 } else { p.x },
                if p.y == 0.0 { 0.0 } else { p.y },
            ]
        })
        .collect();
    pts.sort_by(|a, b| det_cmp(a[0], b[0]).then_with(|| det_cmp(a[1], b[1])));
    pts.dedup();
    if pts.len() < 3 {
        return None;
    }

    let mut lower: Vec<[f32; 2]> = Vec::with_capacity(pts.len());
    for &p in &pts {
        while lower.len() >= 2 && orient_2d_f64(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }

    let mut upper: Vec<[f32; 2]> = Vec::with_capacity(pts.len());
    for &p in pts.iter().rev() {
        while upper.len() >= 2 && orient_2d_f64(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }

    lower.pop();
    upper.pop();
    lower.extend(upper);

    if lower.len() < 3 {
        return None;
    }
    if planar_polygon_area(&lower) <= 1.0e-12 {
        return None;
    }
    Some(lower)
}

/// Builds a convex planar `Shape` from a verified CCW convex ring (fanning into a `Compound` if
/// the hull exceeds `MAX_PLANAR_POLYGON_VERTICES`).
fn build_convex_ring_shape(ring: &[[f32; 2]], slab: f32) -> Option<Shape> {
    if ring.len() < 3 {
        return None;
    }
    if ring.len() <= MAX_PLANAR_POLYGON_VERTICES {
        return Shape::planar_polygon(ring, slab).ok();
    }
    let mut children: Vec<CompoundChild> = Vec::new();
    let max_fan = MAX_PLANAR_POLYGON_VERTICES - 1;
    let mut idx = 1usize;
    while idx + 1 < ring.len() {
        let end = (idx + max_fan).min(ring.len());
        let mut piece = Vec::with_capacity(1 + (end - idx));
        piece.push(ring[0]);
        piece.extend_from_slice(&ring[idx..end]);
        if piece.len() >= 3
            && let Ok(sub) = Shape::planar_polygon(&piece, slab)
        {
            children.push(CompoundChild::new(sub, CoreTransform::IDENTITY));
        }
        if end == ring.len() {
            break;
        }
        idx = end - 1;
    }
    if children.is_empty() {
        return None;
    }
    if children.len() == 1 {
        return Some(children.swap_remove(0).shape);
    }
    Compound::new(children).ok().map(Shape::Compound)
}

/// Builds a two-sided thin-capsule chain for segments or polylines.
fn build_segment_capsule_chain(pts: &[[f32; 2]]) -> Option<Shape> {
    if pts.len() < 2 {
        return None;
    }
    if pts.len() == 2 {
        return Some(Shape::planar_capsule(pts[0], pts[1], SEGMENT_CAPSULE_RADIUS));
    }
    let mut children = Vec::with_capacity(pts.len() - 1);
    for pair in pts.windows(2) {
        children.push(CompoundChild::new(
            Shape::planar_capsule(pair[0], pair[1], SEGMENT_CAPSULE_RADIUS),
            CoreTransform::IDENTITY,
        ));
    }
    Compound::new(children).ok().map(Shape::Compound)
}

/// Deduplicates consecutive coincident points and merges forward-collinear consecutive runs.
fn clean_polyline_points(points: &[Vec2], offset: Vec2) -> Vec<[f32; 2]> {
    let mut out: Vec<[f32; 2]> = Vec::with_capacity(points.len());
    for &p in points {
        let shifted = [p.x + offset.x, p.y + offset.y];
        if let Some(&last) = out.last() {
            let dx = shifted[0] - last[0];
            let dy = shifted[1] - last[1];
            if dx * dx + dy * dy <= MIN_SEGMENT_LEN_SQ {
                continue;
            }
        }
        if out.len() >= 2 {
            let a = out[out.len() - 2];
            let b = out[out.len() - 1];
            let abx = b[0] - a[0];
            let aby = b[1] - a[1];
            let bcx = shifted[0] - b[0];
            let bcy = shifted[1] - b[1];
            let ab_sq = abx * abx + aby * aby;
            let bc_sq = bcx * bcx + bcy * bcy;
            let dot = abx * bcx + aby * bcy;
            let cross = abx * bcy - aby * bcx;
            if dot > 0.0 && cross * cross <= 1.0e-10 * ab_sq * bc_sq {
                if let Some(last) = out.last_mut() {
                    *last = shifted;
                }
                continue;
            }
        }
        out.push(shifted);
    }
    out
}

/// Converts a [`ColliderShape2d`] plus a body-local `offset` into a planar `regia_phys_core::Shape`.
///
/// `body_type` controls whether open segments/polylines produce static two-sided outline meshes
/// or dynamic thin-capsule shapes. Returns `None` when the authored shape is degenerate or invalid.
pub(crate) fn build_planar_shape(
    shape: &ColliderShape2d,
    offset: Vec2,
    slab: f32,
    body_type: BodyType,
) -> Option<Shape> {
    let offset = if point_ok(offset) { offset } else { Vec2::ZERO };
    match shape {
        ColliderShape2d::Ball { radius } => {
            let r = sanitize_extent(*radius);
            Some(Shape::planar_circle([offset.x, offset.y], r))
        }
        ColliderShape2d::Cuboid { half_extents } => {
            let hx = sanitize_extent(half_extents.x);
            let hy = sanitize_extent(half_extents.y);
            if offset == Vec2::ZERO {
                Shape::planar_box(hx, hy, slab).ok()
            } else {
                let verts = [
                    [offset.x - hx, offset.y - hy],
                    [offset.x + hx, offset.y - hy],
                    [offset.x + hx, offset.y + hy],
                    [offset.x - hx, offset.y + hy],
                ];
                Shape::planar_polygon(&verts, slab).ok()
            }
        }
        ColliderShape2d::Capsule { half_height, radius } => {
            let hh = sanitize_half_height(*half_height);
            let r = sanitize_extent(*radius);
            if hh == 0.0 {
                Some(Shape::planar_circle([offset.x, offset.y], r))
            } else {
                Some(Shape::planar_capsule(
                    [offset.x, offset.y - hh],
                    [offset.x, offset.y + hh],
                    r,
                ))
            }
        }
        ColliderShape2d::Segment { a, b } => {
            if !(point_ok(*a) && point_ok(*b)) {
                return None;
            }
            let pa = [a.x + offset.x, a.y + offset.y];
            let pb = [b.x + offset.x, b.y + offset.y];
            let dx = pb[0] - pa[0];
            let dy = pb[1] - pa[1];
            if dx * dx + dy * dy <= MIN_SEGMENT_LEN_SQ {
                return Some(Shape::planar_circle(pa, SEGMENT_CAPSULE_RADIUS));
            }
            Some(Shape::planar_capsule(pa, pb, SEGMENT_CAPSULE_RADIUS))
        }
        ColliderShape2d::ConvexPolygon { points } => {
            let hull = convex_hull_2d(points)?;
            let shifted: Vec<[f32; 2]> = hull
                .into_iter()
                .map(|p| [p[0] + offset.x, p[1] + offset.y])
                .collect();
            build_convex_ring_shape(&shifted, slab)
        }
        ColliderShape2d::ConcavePolygon { points } => {
            if points.len() < 3 || !points.iter().all(|p| point_ok(*p)) {
                return None;
            }
            let mut ring: Vec<[f32; 2]> = points.iter().map(|p| [p.x + offset.x, p.y + offset.y]).collect();
            let area = planar_polygon_area(&ring);
            if !area.is_finite() || area.abs() <= 1.0e-12 {
                return None;
            }
            if area < 0.0 {
                ring.reverse();
            }
            Shape::planar_concave_polygon(&ring, slab).ok()
        }
        ColliderShape2d::Polyline { points } => {
            if points.len() < 2 || points.len() > MAX_POLYLINE_POINTS || !points.iter().all(|p| point_ok(*p))
            {
                return None;
            }
            let cleaned = clean_polyline_points(points, offset);
            if cleaned.len() < 2 {
                return None;
            }
            build_segment_capsule_chain(&cleaned)
        }
        ColliderShape2d::PlanarOutline { chains } => {
            if body_type != BodyType::Static || chains.is_empty() {
                return None;
            }
            let mut core_chains = Vec::with_capacity(chains.len());
            for ch in chains {
                if !ch.points.iter().all(|p| point_ok(*p)) {
                    return None;
                }
                let pts: Vec<[f32; 2]> = ch
                    .points
                    .iter()
                    .map(|p| [p.x + offset.x, p.y + offset.y])
                    .collect();
                let ghost_prev = match ch.ghost_prev {
                    Some(g) if point_ok(g) => Some([g.x + offset.x, g.y + offset.y]),
                    Some(_) => return None,
                    None => None,
                };
                let ghost_next = match ch.ghost_next {
                    Some(g) if point_ok(g) => Some([g.x + offset.x, g.y + offset.y]),
                    Some(_) => return None,
                    None => None,
                };
                core_chains.push(PlanarChain {
                    points: pts,
                    closed: ch.closed,
                    ghost_prev,
                    ghost_next,
                });
            }
            Shape::planar_outline(&core_chains, slab).ok()
        }
    }
}

/// Sanitizes a query shape (for shape casts and shape overlaps): always builds a convex or
/// compound planar shape centered at local origin.
pub(crate) fn build_query_shape(shape: &ColliderShape2d, slab: f32) -> Option<Shape> {
    build_planar_shape(shape, Vec2::ZERO, slab, BodyType::Dynamic)
}

/// Ensures a valid positive length unit (turning NaN/non-positive values into `f32::MIN_POSITIVE`).
#[inline]
pub(crate) fn clamp_length_unit(unit: f32) -> f32 {
    if unit.is_finite() {
        det_max(unit, f32::MIN_POSITIVE)
    } else {
        f32::MIN_POSITIVE
    }
}
