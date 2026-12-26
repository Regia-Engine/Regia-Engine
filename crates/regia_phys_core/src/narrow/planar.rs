// SPDX-License-Identifier: MPL-2.0
//! Planar (2D XY) narrowphase manifold functions (ADR-15433, Design 2).
//!
//! In a planar world (`WorldDef::planar.is_some()`), every convex, half-space, and static outline
//! contact dispatches here instead of the 3D narrowphase:
//! - Every emitted manifold normal has `z == 0.0` (canonical `+0.0`) by construction.
//! - Every emitted contact point / anchor has `z == 0.0` (canonical `+0.0`) by construction.
//! - Every emitted manifold has at most 2 contact points (`point_count <= 2`).
//! - Deep overlap at any penetration depth separates strictly in the XY plane through the nearest
//!   side feature (Z prism caps are never separating-axis candidates).
//! - Static [`Mesh`] outlines built with [`Mesh::from_planar_outline`] apply 2D Voronoi normal-cone
//!   filtering using the stored neighbor dihedral angles (including chunk-border ghost vertices),
//!   preventing seam snags at flat and concave joints.
//!
//! Every routine uses scalar `f32` arithmetic (`+ - * /`, IEEE comparisons, [`sqrt_f`],
//! [`det_min`], [`det_max`]) in deterministic order so [`crate::Mode::Strict`] and
//! [`crate::Mode::Fast`] produce bit-identical manifolds across targets.

use std::collections::BTreeMap;

use crate::body::Material;
use crate::constants::{FLT_MAX, FLT_MIN, MAX_MANIFOLDS, SPECULATIVE_DISTANCE};
use crate::contact::sim::{Manifold, ManifoldPoint};
use crate::float::{det_max, det_min};
use crate::geom::mesh::Mesh;
use crate::geom::planar::MAX_PLANAR_POLYGON_VERTICES;
use crate::geom::shape::Shape;
use crate::geom::tri_source::TriangleSource;
use crate::linalg::{Aabb, Transform, Vec3};
use crate::narrow::hull::{Capsule, Hull, Sphere, transform_aabb};
use crate::narrow::manifold::{
    FeatureOwner, FeaturePair, LocalManifold, LocalManifoldPoint, flip_pair, make_feature_pair,
};
use crate::narrow::mesh_contact::MeshMaterialMix;
use crate::narrow::vec_math::{
    Plane, abs_f, inv_mul_transforms, invert_transform, make_matrix_from_quat, max_f, rotate_vector, sqrt_f,
};

const EPS_LEN_SQ: f32 = 1000.0 * FLT_MIN;
const EPS_NORMAL: f32 = 1.0e-6;
/// Cosine threshold (~5 degrees) for merging coplanar static-outline contacts into one manifold.
const CLUSTER_COS_THRESHOLD: f32 = 0.9962;
/// Voronoi cone tolerance (~0.006 degrees) to avoid rounding rejection on exact flat/convex rays.
const VORONOI_EPS: f32 = 1.0e-4;

#[inline]
fn canon_zero(x: f32) -> f32 {
    if x == 0.0 { 0.0 } else { x }
}

#[inline]
fn v2(x: f32, y: f32) -> [f32; 2] {
    [canon_zero(x), canon_zero(y)]
}

#[inline]
fn v3_xy(p: [f32; 2]) -> Vec3 {
    Vec3::new(canon_zero(p[0]), canon_zero(p[1]), 0.0)
}

#[inline]
fn add2(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    [a[0] + b[0], a[1] + b[1]]
}

#[inline]
fn sub2(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    [a[0] - b[0], a[1] - b[1]]
}

#[inline]
fn scale2(a: [f32; 2], s: f32) -> [f32; 2] {
    [a[0] * s, a[1] * s]
}

#[inline]
fn dot2(a: [f32; 2], b: [f32; 2]) -> f32 {
    a[0] * b[0] + a[1] * b[1]
}

#[inline]
fn cross2(a: [f32; 2], b: [f32; 2]) -> f32 {
    a[0] * b[1] - a[1] * b[0]
}

#[inline]
fn len_sq2(a: [f32; 2]) -> f32 {
    a[0] * a[0] + a[1] * a[1]
}

#[inline]
fn clamp_f(x: f32, lo: f32, hi: f32) -> f32 {
    det_min(det_max(x, lo), hi)
}

/// 2D rigid transform extracted from a planar [`Transform`] (`R` columns `cx, cy`, translation `p`).
#[derive(Clone, Copy)]
struct Xf2 {
    px: f32,
    py: f32,
    r00: f32,
    r10: f32,
    r01: f32,
    r11: f32,
}

impl Xf2 {
    #[inline]
    fn from_transform(xf: Transform) -> Self {
        let m = make_matrix_from_quat(xf.q);
        Self {
            px: xf.p.x,
            py: xf.p.y,
            r00: m.cx.x,
            r10: m.cx.y,
            r01: m.cy.x,
            r11: m.cy.y,
        }
    }

    #[inline]
    fn point(self, p: [f32; 2]) -> [f32; 2] {
        [
            self.px + self.r00 * p[0] + self.r01 * p[1],
            self.py + self.r10 * p[0] + self.r11 * p[1],
        ]
    }

    #[inline]
    fn dir(self, d: [f32; 2]) -> [f32; 2] {
        [
            self.r00 * d[0] + self.r01 * d[1],
            self.r10 * d[0] + self.r11 * d[1],
        ]
    }
}

#[inline]
fn make_local_point(p: [f32; 2], separation: f32, pair: FeaturePair) -> LocalManifoldPoint {
    LocalManifoldPoint {
        point: v3_xy(p),
        separation,
        pair,
        ..LocalManifoldPoint::default()
    }
}

/// Closest point on 2D segment `(a, b)` to query point `q`, returning `(closest, param_t)`.
#[inline]
fn closest_point_on_segment_2d(a: [f32; 2], b: [f32; 2], q: [f32; 2]) -> ([f32; 2], f32) {
    let ab = sub2(b, a);
    let denom = len_sq2(ab);
    if denom <= EPS_LEN_SQ {
        return (a, 0.0);
    }
    let t = clamp_f(dot2(sub2(q, a), ab) / denom, 0.0, 1.0);
    ([a[0] + t * ab[0], a[1] + t * ab[1]], t)
}

/// Closest points between 2D segments `(p1, q1)` and `(p2, q2)` (Ericson, *Real-Time Collision
/// Detection*, § 5.1.9). Returns `(c1, c2, s, t, dist_sq)`.
fn segment_segment_closest_2d(
    p1: [f32; 2],
    q1: [f32; 2],
    p2: [f32; 2],
    q2: [f32; 2],
) -> ([f32; 2], [f32; 2], f32, f32, f32) {
    let d1 = sub2(q1, p1);
    let d2 = sub2(q2, p2);
    let r = sub2(p1, p2);
    let a = dot2(d1, d1);
    let e = dot2(d2, d2);
    let f = dot2(d2, r);

    let (s, t) = if a <= EPS_LEN_SQ && e <= EPS_LEN_SQ {
        (0.0, 0.0)
    } else if a <= EPS_LEN_SQ {
        (0.0, clamp_f(f / e, 0.0, 1.0))
    } else {
        let c = dot2(d1, r);
        if e <= EPS_LEN_SQ {
            (clamp_f(-c / a, 0.0, 1.0), 0.0)
        } else {
            let b = dot2(d1, d2);
            let denom = a * e - b * b;
            let mut s_val = if denom > EPS_LEN_SQ {
                clamp_f((b * f - c * e) / denom, 0.0, 1.0)
            } else {
                0.0
            };
            let mut t_val = (b * s_val + f) / e;
            if t_val < 0.0 {
                t_val = 0.0;
                s_val = clamp_f(-c / a, 0.0, 1.0);
            } else if t_val > 1.0 {
                t_val = 1.0;
                s_val = clamp_f((b - c) / a, 0.0, 1.0);
            }
            (s_val, t_val)
        }
    };

    let c1 = [p1[0] + s * d1[0], p1[1] + s * d1[1]];
    let c2 = [p2[0] + t * d2[0], p2[1] + t * d2[1]];
    let diff = sub2(c2, c1);
    (c1, c2, s, t, len_sq2(diff))
}

#[derive(Clone, Copy)]
struct ClipPoint2D {
    p: [f32; 2],
    pair: FeaturePair,
}

/// Clip a 2D line segment `[v0, v1]` against the half-plane `dot(normal, p) <= offset`, updating
/// the clipped endpoint's [`FeaturePair`] with `(clip_owner, clip_edge)` on the clipped side.
///
/// `clip_side_is_incoming`: `true` replaces `(owner1, index1)`, `false` replaces `(owner2, index2)`.
fn clip_segment_to_line(
    input: [ClipPoint2D; 2],
    normal: [f32; 2],
    offset: f32,
    clip_owner: FeatureOwner,
    clip_edge: usize,
    clip_side_is_incoming: bool,
) -> ([ClipPoint2D; 2], usize) {
    let mut out = input;
    let d0 = dot2(normal, input[0].p) - offset;
    let d1 = dot2(normal, input[1].p) - offset;
    let mut count = 0usize;

    if d0 <= 0.0 {
        out[count] = input[0];
        count += 1;
    }
    if d1 <= 0.0 {
        out[count] = input[1];
        count += 1;
    }

    if (d0 > 0.0 && d1 < 0.0) || (d0 < 0.0 && d1 > 0.0) {
        let interp = d0 / (d0 - d1);
        let p = [
            input[0].p[0] + interp * (input[1].p[0] - input[0].p[0]),
            input[0].p[1] + interp * (input[1].p[1] - input[0].p[1]),
        ];
        let mut pair = if d0 > 0.0 { input[0].pair } else { input[1].pair };
        if clip_side_is_incoming {
            pair.owner1 = clip_owner as u8;
            pair.index1 = clip_edge as u8;
        } else {
            pair.owner2 = clip_owner as u8;
            pair.index2 = clip_edge as u8;
        }
        if count < 2 {
            out[count] = ClipPoint2D { p, pair };
            count += 1;
        }
    }

    (out, count)
}

/// Clip a 2D segment against the interval `[bounds[0], bounds[1]]` along unit axis `axis`,
/// returning the surviving endpoints and how many (`0` or `2`).
fn clip_segment_interval(
    seg: [ClipPoint2D; 2],
    axis: [f32; 2],
    bounds: [f32; 2],
    clip_owner: FeatureOwner,
    clip_edges: [usize; 2],
) -> ([ClipPoint2D; 2], usize) {
    let (step1, c1) = clip_segment_to_line(
        seg,
        scale2(axis, -1.0),
        -bounds[0],
        clip_owner,
        clip_edges[0],
        true,
    );
    if c1 < 2 {
        return (step1, 0);
    }
    let (step2, c2) = clip_segment_to_line(step1, axis, bounds[1], clip_owner, clip_edges[1], false);
    if c2 < 2 { (step2, 0) } else { (step2, 2) }
}

// -------------------------------------------------------------------------------------------------
// Circle - Circle
// -------------------------------------------------------------------------------------------------

/// Planar circle-circle contact manifold (at most 1 point, exact `z == 0.0`).
pub fn collide_planar_circles(
    manifold: &mut LocalManifold,
    circle_a: &Sphere,
    circle_b: &Sphere,
    xf_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let xf = Xf2::from_transform(xf_b_to_a);
    let ca = [circle_a.center.x, circle_a.center.y];
    let cb = xf.point([circle_b.center.x, circle_b.center.y]);
    let radius_sum = circle_a.radius + circle_b.radius;
    let max_dist = radius_sum + SPECULATIVE_DISTANCE;

    let d = sub2(cb, ca);
    let dist_sq = len_sq2(d);
    if dist_sq > max_dist * max_dist {
        return;
    }

    let (normal, dist) = if dist_sq > EPS_LEN_SQ {
        let dist = sqrt_f(dist_sq);
        (v2(d[0] / dist, d[1] / dist), dist)
    } else {
        ([1.0, 0.0], 0.0)
    };
    let separation = dist - radius_sum;
    let pa = add2(ca, scale2(normal, circle_a.radius));
    let pb = sub2(cb, scale2(normal, circle_b.radius));
    let mid = scale2(add2(pa, pb), 0.5);

    manifold.normal = v3_xy(normal);
    manifold.points[0] = make_local_point(mid, separation, FeaturePair::SINGLE);
    manifold.point_count = 1;
}

// -------------------------------------------------------------------------------------------------
// Capsule - Circle
// -------------------------------------------------------------------------------------------------

/// Planar capsule-circle contact manifold (at most 1 point, exact `z == 0.0`).
pub fn collide_planar_capsule_and_circle(
    manifold: &mut LocalManifold,
    capsule_a: &Capsule,
    circle_b: &Sphere,
    xf_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let xf = Xf2::from_transform(xf_b_to_a);
    let a1 = [capsule_a.center1.x, capsule_a.center1.y];
    let a2 = [capsule_a.center2.x, capsule_a.center2.y];
    let cb = xf.point([circle_b.center.x, circle_b.center.y]);
    let radius_sum = capsule_a.radius + circle_b.radius;
    let max_dist = radius_sum + SPECULATIVE_DISTANCE;

    let (closest, _) = closest_point_on_segment_2d(a1, a2, cb);
    let d = sub2(cb, closest);
    let dist_sq = len_sq2(d);
    if dist_sq > max_dist * max_dist {
        return;
    }

    let (normal, dist) = if dist_sq > EPS_LEN_SQ {
        let dist = sqrt_f(dist_sq);
        (v2(d[0] / dist, d[1] / dist), dist)
    } else {
        // Circle center lies directly on the capsule axis: separate perpendicular to the segment.
        let seg = sub2(a2, a1);
        let seg_sq = len_sq2(seg);
        if seg_sq > EPS_LEN_SQ {
            let inv = 1.0 / sqrt_f(seg_sq);
            (v2(seg[1] * inv, -seg[0] * inv), 0.0)
        } else {
            ([0.0, 1.0], 0.0)
        }
    };

    let separation = dist - radius_sum;
    let pa = add2(closest, scale2(normal, capsule_a.radius));
    let pb = sub2(cb, scale2(normal, circle_b.radius));
    let mid = scale2(add2(pa, pb), 0.5);

    manifold.normal = v3_xy(normal);
    manifold.points[0] = make_local_point(mid, separation, FeaturePair::SINGLE);
    manifold.point_count = 1;
}

// -------------------------------------------------------------------------------------------------
// Capsule - Capsule
// -------------------------------------------------------------------------------------------------

/// Planar capsule-capsule contact manifold (at most 2 points, exact `z == 0.0`).
///
/// Handles shallow contact, parallel resting capsules (2 points), and crossing/overlapping
/// centerlines (2D perpendicular-axis SAT separation in XY).
pub fn collide_planar_capsules(
    manifold: &mut LocalManifold,
    cap_a: &Capsule,
    cap_b: &Capsule,
    xf_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let xf = Xf2::from_transform(xf_b_to_a);
    let a1 = [cap_a.center1.x, cap_a.center1.y];
    let a2 = [cap_a.center2.x, cap_a.center2.y];
    let b1 = xf.point([cap_b.center1.x, cap_b.center1.y]);
    let b2 = xf.point([cap_b.center2.x, cap_b.center2.y]);

    let radius_sum = cap_a.radius + cap_b.radius;
    let max_dist = radius_sum + SPECULATIVE_DISTANCE;

    let (c1, c2, _, _, dist_sq) = segment_segment_closest_2d(a1, a2, b1, b2);
    if dist_sq > max_dist * max_dist {
        return;
    }

    let da = sub2(a2, a1);
    let db = sub2(b2, b1);
    let len_a_sq = len_sq2(da);
    let len_b_sq = len_sq2(db);

    // Crossing or overlapping centerlines (`dist_sq <= EPS_LEN_SQ`): pick the minimum-penetration
    // in-plane axis perpendicular to either capsule segment.
    if dist_sq <= EPS_LEN_SQ {
        let mut candidates = [[0.0f32; 2]; 4];
        let mut cand_count = 0usize;
        if len_a_sq > EPS_LEN_SQ {
            let inv = 1.0 / sqrt_f(len_a_sq);
            let p = v2(da[1] * inv, -da[0] * inv);
            candidates[cand_count] = p;
            cand_count += 1;
            candidates[cand_count] = v2(-p[0], -p[1]);
            cand_count += 1;
        }
        if len_b_sq > EPS_LEN_SQ {
            let inv = 1.0 / sqrt_f(len_b_sq);
            let p = v2(db[1] * inv, -db[0] * inv);
            candidates[cand_count] = p;
            cand_count += 1;
            candidates[cand_count] = v2(-p[0], -p[1]);
            cand_count += 1;
        }
        if cand_count == 0 {
            candidates[0] = [1.0, 0.0];
            cand_count = 1;
        }

        let mut best_normal = candidates[0];
        let mut best_axis_sep = -FLT_MAX;
        for &n in &candidates[..cand_count] {
            let max_a = det_max(dot2(n, a1), dot2(n, a2));
            let min_b = det_min(dot2(n, b1), dot2(n, b2));
            let sep = min_b - max_a;
            if sep > best_axis_sep {
                best_axis_sep = sep;
                best_normal = n;
            }
        }
        let separation = best_axis_sep - radius_sum;
        let pa = add2(c1, scale2(best_normal, cap_a.radius));
        let pb = sub2(c2, scale2(best_normal, cap_b.radius));
        let mid = scale2(add2(pa, pb), 0.5);
        manifold.normal = v3_xy(best_normal);
        manifold.points[0] = make_local_point(mid, separation, FeaturePair::SINGLE);
        manifold.point_count = 1;
        return;
    }

    let dist = sqrt_f(dist_sq);
    let normal = v2((c2[0] - c1[0]) / dist, (c2[1] - c1[1]) / dist);
    manifold.normal = v3_xy(normal);

    // Nearly parallel capsules resting along each other: emit up to 2 clipped endpoints.
    if len_a_sq > EPS_LEN_SQ && len_b_sq > EPS_LEN_SQ {
        let len_a = sqrt_f(len_a_sq);
        let len_b = sqrt_f(len_b_sq);
        let ua = scale2(da, 1.0 / len_a);
        let ub = scale2(db, 1.0 / len_b);
        if abs_f(dot2(ua, ub)) > 0.995 && abs_f(dot2(ua, normal)) < 0.1 {
            let lo = dot2(ua, a1);
            let hi = dot2(ua, a2);
            let (clipped, count) = clip_segment_interval(
                [
                    ClipPoint2D {
                        p: b1,
                        pair: make_feature_pair(FeatureOwner::ShapeB, 0, FeatureOwner::ShapeB, 0),
                    },
                    ClipPoint2D {
                        p: b2,
                        pair: make_feature_pair(FeatureOwner::ShapeB, 1, FeatureOwner::ShapeB, 1),
                    },
                ],
                ua,
                [lo, hi],
                FeatureOwner::ShapeA,
                [0, 1],
            );
            if count == 2 {
                let ref_off = dot2(normal, a1);
                for cp in clipped.iter().take(2) {
                    let s = dot2(normal, cp.p) - ref_off - radius_sum;
                    if s <= SPECULATIVE_DISTANCE {
                        let pa_pt = sub2(cp.p, scale2(normal, s + cap_b.radius));
                        let pb_pt = sub2(cp.p, scale2(normal, cap_b.radius));
                        let mid = scale2(add2(pa_pt, pb_pt), 0.5);
                        manifold.points[manifold.point_count] = make_local_point(mid, s, cp.pair);
                        manifold.point_count += 1;
                    }
                }
                if manifold.point_count > 0 {
                    return;
                }
            }
        }
    }

    let separation = dist - radius_sum;
    let pa = add2(c1, scale2(normal, cap_a.radius));
    let pb = sub2(c2, scale2(normal, cap_b.radius));
    let mid = scale2(add2(pa, pb), 0.5);
    manifold.points[0] = make_local_point(mid, separation, FeaturePair::SINGLE);
    manifold.point_count = 1;
}

// -------------------------------------------------------------------------------------------------
// Polygon (planar Hull prism) - Circle
// -------------------------------------------------------------------------------------------------

/// Planar polygon-circle contact manifold (at most 1 point, exact `z == 0.0`).
///
/// Deep overlap (circle center inside the polygon) pushes straight out along the nearest side face
/// normal regardless of penetration depth; shallow overlap solves the exact O(n) closest point on
/// the polygon boundary.
pub fn collide_planar_polygon_and_circle(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    circle_b: &Sphere,
    xf_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let n = hull_a.points.len() / 2;
    if n < 3 || hull_a.planes.len() < n {
        return;
    }

    let xf = Xf2::from_transform(xf_b_to_a);
    let c = xf.point([circle_b.center.x, circle_b.center.y]);
    let radius = circle_b.radius;
    let max_sep = radius + SPECULATIVE_DISTANCE;

    let mut best_edge = 0usize;
    let mut best_plane_dist = -FLT_MAX;
    for i in 0..n {
        let pl = hull_a.planes[i];
        let d = pl.normal.x * c[0] + pl.normal.y * c[1] - pl.offset;
        if d > max_sep {
            return;
        }
        if d > best_plane_dist {
            best_plane_dist = d;
            best_edge = i;
        }
    }

    // Deep case: circle center lies inside or on the polygon boundary. Exit along the nearest side
    // face normal (never a Z cap).
    if best_plane_dist <= 0.0 {
        let pl = hull_a.planes[best_edge];
        let normal = v2(pl.normal.x, pl.normal.y);
        let separation = best_plane_dist - radius;
        let pa = sub2(c, scale2(normal, best_plane_dist));
        let pb = sub2(c, scale2(normal, radius));
        let mid = scale2(add2(pa, pb), 0.5);
        let pair = make_feature_pair(FeatureOwner::ShapeA, best_edge, FeatureOwner::ShapeB, 0);
        manifold.normal = v3_xy(normal);
        manifold.points[0] = make_local_point(mid, separation, pair);
        manifold.point_count = 1;
        return;
    }

    // Shallow case: circle center is strictly outside the convex polygon; find the exact closest
    // point on the boundary ring.
    let mut min_dist_sq = FLT_MAX;
    let mut closest = [0.0f32; 2];
    let mut best_pair = FeaturePair::SINGLE;
    for i in 0..n {
        let next_i = (i + 1) % n;
        let v1 = [hull_a.points[i].x, hull_a.points[i].y];
        let v2_pt = [hull_a.points[next_i].x, hull_a.points[next_i].y];
        let (pt, t) = closest_point_on_segment_2d(v1, v2_pt, c);
        let d_sq = len_sq2(sub2(c, pt));
        if d_sq < min_dist_sq {
            min_dist_sq = d_sq;
            closest = pt;
            best_pair = if t == 0.0 {
                make_feature_pair(FeatureOwner::ShapeA, i, FeatureOwner::ShapeA, i)
            } else if t == 1.0 {
                make_feature_pair(FeatureOwner::ShapeA, next_i, FeatureOwner::ShapeA, next_i)
            } else {
                make_feature_pair(FeatureOwner::ShapeA, i, FeatureOwner::ShapeB, 0)
            };
        }
    }

    if min_dist_sq > max_sep * max_sep {
        return;
    }
    let dist = sqrt_f(min_dist_sq);
    let normal = if dist > EPS_NORMAL {
        v2((c[0] - closest[0]) / dist, (c[1] - closest[1]) / dist)
    } else {
        let pl = hull_a.planes[best_edge];
        v2(pl.normal.x, pl.normal.y)
    };
    let separation = dist - radius;
    let pb = sub2(c, scale2(normal, radius));
    let mid = scale2(add2(closest, pb), 0.5);

    manifold.normal = v3_xy(normal);
    manifold.points[0] = make_local_point(mid, separation, best_pair);
    manifold.point_count = 1;
}

// -------------------------------------------------------------------------------------------------
// Polygon (planar Hull prism) - Capsule
// -------------------------------------------------------------------------------------------------

/// Planar polygon-capsule contact manifold (at most 2 points, exact `z == 0.0`).
///
/// Deep overlap pushes out in XY along the minimum-penetration polygon side face or capsule normal;
/// shallow overlap finds the exact segment-boundary closest points and emits 2 points when a
/// capsule rests parallel to a polygon edge.
pub fn collide_planar_polygon_and_capsule(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    capsule_b: &Capsule,
    xf_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let n = hull_a.points.len() / 2;
    if n < 3 || hull_a.planes.len() < n {
        return;
    }

    let xf = Xf2::from_transform(xf_b_to_a);
    let p1 = xf.point([capsule_b.center1.x, capsule_b.center1.y]);
    let p2 = xf.point([capsule_b.center2.x, capsule_b.center2.y]);
    let radius = capsule_b.radius;
    let seg = sub2(p2, p1);
    let seg_len_sq = len_sq2(seg);

    // Degenerate zero-length capsule: treat as a circle.
    if seg_len_sq <= EPS_LEN_SQ {
        let s = Sphere {
            center: capsule_b.center1,
            radius,
        };
        collide_planar_polygon_and_circle(manifold, hull_a, &s, xf_b_to_a);
        return;
    }

    // 1. Test polygon A's `n` outward edge normals against segment `(p1, p2)`.
    let mut best_poly_edge = 0usize;
    let mut best_poly_axis_sep = -FLT_MAX;
    for i in 0..n {
        let pl = hull_a.planes[i];
        let na = [pl.normal.x, pl.normal.y];
        let min_proj = det_min(dot2(na, p1), dot2(na, p2));
        let axis_sep = min_proj - pl.offset;
        if axis_sep - radius > SPECULATIVE_DISTANCE {
            return;
        }
        if axis_sep > best_poly_axis_sep {
            best_poly_axis_sep = axis_sep;
            best_poly_edge = i;
        }
    }

    // 2. Test the capsule's two perpendicular normals `+perp` and `-perp`.
    let seg_len = sqrt_f(seg_len_sq);
    let u = scale2(seg, 1.0 / seg_len);
    let perp_pos = v2(-u[1], u[0]);
    let perp_neg = v2(u[1], -u[0]);

    let mut best_cap_axis_sep = -FLT_MAX;
    let mut best_cap_normal = perp_pos;
    for cand_n in [perp_pos, perp_neg] {
        let cap_proj = dot2(cand_n, p1);
        let mut max_poly = -FLT_MAX;
        for i in 0..n {
            let pt = [hull_a.points[i].x, hull_a.points[i].y];
            max_poly = det_max(max_poly, dot2(cand_n, pt));
        }
        let axis_sep = cap_proj - max_poly;
        if axis_sep - radius > SPECULATIVE_DISTANCE {
            return;
        }
        if axis_sep > best_cap_axis_sep {
            best_cap_axis_sep = axis_sep;
            best_cap_normal = cand_n;
        }
    }

    // Helper: clip capsule segment `(p1, p2)` against polygon edge `edge_idx`.
    let emit_poly_face = |manifold: &mut LocalManifold, edge_idx: usize| {
        let next_i = (edge_idx + 1) % n;
        let prev_i = (edge_idx + n - 1) % n;
        let v1 = [hull_a.points[edge_idx].x, hull_a.points[edge_idx].y];
        let v2_pt = [hull_a.points[next_i].x, hull_a.points[next_i].y];
        let pl = hull_a.planes[edge_idx];
        let normal = v2(pl.normal.x, pl.normal.y);
        let tangent = v2(-normal[1], normal[0]);
        let lo = dot2(tangent, v1);
        let hi = dot2(tangent, v2_pt);

        let (clipped, count) = clip_segment_interval(
            [
                ClipPoint2D {
                    p: p1,
                    pair: make_feature_pair(FeatureOwner::ShapeB, 0, FeatureOwner::ShapeB, 0),
                },
                ClipPoint2D {
                    p: p2,
                    pair: make_feature_pair(FeatureOwner::ShapeB, 1, FeatureOwner::ShapeB, 1),
                },
            ],
            tangent,
            [lo, hi],
            FeatureOwner::ShapeA,
            [prev_i, next_i],
        );
        manifold.normal = v3_xy(normal);
        for cp in clipped.iter().take(count) {
            let dist = dot2(normal, cp.p) - pl.offset;
            let sep = dist - radius;
            if sep <= SPECULATIVE_DISTANCE {
                let pa = sub2(cp.p, scale2(normal, dist));
                let pb = sub2(cp.p, scale2(normal, radius));
                let mid = scale2(add2(pa, pb), 0.5);
                manifold.points[manifold.point_count] = make_local_point(mid, sep, cp.pair);
                manifold.point_count += 1;
            }
        }
        // Fallback for deep diagonal interior where clipping removed both endpoints: emit deepest
        // capsule endpoint along the exit normal.
        if manifold.point_count == 0 {
            let d1 = dot2(normal, p1) - pl.offset;
            let d2 = dot2(normal, p2) - pl.offset;
            let (pt, d, idx) = if d1 <= d2 { (p1, d1, 0) } else { (p2, d2, 1) };
            let sep = d - radius;
            if sep <= SPECULATIVE_DISTANCE {
                let pa = sub2(pt, scale2(normal, d));
                let pb = sub2(pt, scale2(normal, radius));
                let mid = scale2(add2(pa, pb), 0.5);
                let pair = make_feature_pair(FeatureOwner::ShapeA, edge_idx, FeatureOwner::ShapeB, idx);
                manifold.points[0] = make_local_point(mid, sep, pair);
                manifold.point_count = 1;
            }
        }
    };

    // Helper: clip polygon A's incident edge against capsule endcaps along `u` with normal `cap_n`.
    let emit_capsule_face = |manifold: &mut LocalManifold, cap_n: [f32; 2]| {
        // Find the polygon edge most aligned with `cap_n` (outward from A toward B).
        let mut inc_edge = 0usize;
        let mut best_dot = -FLT_MAX;
        for i in 0..n {
            let pl = hull_a.planes[i];
            let d = pl.normal.x * cap_n[0] + pl.normal.y * cap_n[1];
            if d > best_dot {
                best_dot = d;
                inc_edge = i;
            }
        }
        let next_i = (inc_edge + 1) % n;
        let prev_i = (inc_edge + n - 1) % n;
        let iv1 = [hull_a.points[inc_edge].x, hull_a.points[inc_edge].y];
        let iv2 = [hull_a.points[next_i].x, hull_a.points[next_i].y];
        let lo = dot2(u, p1);
        let hi = dot2(u, p2);
        let (clipped, count) = clip_segment_interval(
            [
                ClipPoint2D {
                    p: iv1,
                    pair: make_feature_pair(FeatureOwner::ShapeA, prev_i, FeatureOwner::ShapeA, inc_edge),
                },
                ClipPoint2D {
                    p: iv2,
                    pair: make_feature_pair(FeatureOwner::ShapeA, inc_edge, FeatureOwner::ShapeA, next_i),
                },
            ],
            u,
            [lo, hi],
            FeatureOwner::ShapeB,
            [0, 1],
        );
        let cap_plane_off = dot2(cap_n, p1);
        manifold.normal = v3_xy(cap_n);
        for cp in clipped.iter().take(count) {
            let dist = cap_plane_off - dot2(cap_n, cp.p);
            let sep = dist - radius;
            if sep <= SPECULATIVE_DISTANCE {
                let pa = cp.p;
                let pb = add2(cp.p, scale2(cap_n, dist - radius));
                let mid = scale2(add2(pa, pb), 0.5);
                manifold.points[manifold.point_count] = make_local_point(mid, sep, cp.pair);
                manifold.point_count += 1;
            }
        }
        if manifold.point_count == 0 {
            let mut best_v = 0usize;
            let mut max_proj = -FLT_MAX;
            for i in 0..n {
                let pt = [hull_a.points[i].x, hull_a.points[i].y];
                let proj = dot2(cap_n, pt);
                if proj > max_proj {
                    max_proj = proj;
                    best_v = i;
                }
            }
            let pt = [hull_a.points[best_v].x, hull_a.points[best_v].y];
            let dist = cap_plane_off - max_proj;
            let sep = dist - radius;
            if sep <= SPECULATIVE_DISTANCE {
                let pb = add2(pt, scale2(cap_n, dist - radius));
                let mid = scale2(add2(pt, pb), 0.5);
                let pair = make_feature_pair(FeatureOwner::ShapeA, best_v, FeatureOwner::ShapeB, 0);
                manifold.points[0] = make_local_point(mid, sep, pair);
                manifold.point_count = 1;
            }
        }
    };

    // 3. Shallow case (capsule centerline is strictly outside polygon A): solve exact closest
    // points between segment `(p1, p2)` and polygon boundary, preserving 2-point flat rests.
    if best_poly_axis_sep > 0.0 || best_cap_axis_sep > 0.0 {
        let mut min_dist_sq = FLT_MAX;
        let mut best_ca = [0.0f32; 2];
        let mut best_cb = [0.0f32; 2];
        let mut best_edge_hit = 0usize;
        let mut best_s = 0.0f32;
        let mut best_t = 0.0f32;

        for i in 0..n {
            let next_i = (i + 1) % n;
            let v1 = [hull_a.points[i].x, hull_a.points[i].y];
            let v2_pt = [hull_a.points[next_i].x, hull_a.points[next_i].y];
            let (ca, cb, s, t, d_sq) = segment_segment_closest_2d(v1, v2_pt, p1, p2);
            if d_sq < min_dist_sq {
                min_dist_sq = d_sq;
                best_ca = ca;
                best_cb = cb;
                best_edge_hit = i;
                best_s = s;
                best_t = t;
            }
        }

        let max_dist = radius + SPECULATIVE_DISTANCE;
        if min_dist_sq > max_dist * max_dist {
            return;
        }
        let dist = sqrt_f(min_dist_sq);
        let normal = if dist > EPS_NORMAL {
            v2((best_cb[0] - best_ca[0]) / dist, (best_cb[1] - best_ca[1]) / dist)
        } else {
            let pl = hull_a.planes[best_poly_edge];
            v2(pl.normal.x, pl.normal.y)
        };

        // Check if the capsule lies flat against a polygon edge (two-point resting manifold).
        let poly_n = [
            hull_a.planes[best_poly_edge].normal.x,
            hull_a.planes[best_poly_edge].normal.y,
        ];
        if dot2(normal, poly_n) > 0.995 && abs_f(dot2(u, poly_n)) < 0.05 {
            emit_poly_face(manifold, best_poly_edge);
            if manifold.point_count > 0 {
                return;
            }
        }
        // Check if a polygon edge lies flat against the capsule shaft.
        if dot2(normal, best_cap_normal) > 0.995 {
            let mut max_align = -FLT_MAX;
            for i in 0..n {
                let pl = hull_a.planes[i];
                max_align = det_max(
                    max_align,
                    pl.normal.x * best_cap_normal[0] + pl.normal.y * best_cap_normal[1],
                );
            }
            if max_align > 0.995 {
                emit_capsule_face(manifold, best_cap_normal);
                if manifold.point_count > 0 {
                    return;
                }
            }
        }

        let separation = dist - radius;
        let pb = sub2(best_cb, scale2(normal, radius));
        let mid = scale2(add2(best_ca, pb), 0.5);
        let cap_idx = usize::from(best_t >= 0.5);
        let poly_feat = if best_s == 0.0 {
            best_edge_hit
        } else if best_s == 1.0 {
            (best_edge_hit + 1) % n
        } else {
            best_edge_hit
        };
        let pair = make_feature_pair(FeatureOwner::ShapeA, poly_feat, FeatureOwner::ShapeB, cap_idx);
        manifold.normal = v3_xy(normal);
        manifold.points[0] = make_local_point(mid, separation, pair);
        manifold.point_count = 1;
        return;
    }

    // 4. Deep case (capsule centerline penetrates polygon A): pick the least-negative axis with
    // slight polygon-face bias for stability.
    let tol = 0.02 * abs_f(best_poly_axis_sep) + 0.001;
    if best_cap_axis_sep > best_poly_axis_sep + tol {
        emit_capsule_face(manifold, best_cap_normal);
    } else {
        emit_poly_face(manifold, best_poly_edge);
    }
}

// -------------------------------------------------------------------------------------------------
// Polygon - Polygon (2D SAT + Reference / Incident Edge Clipping)
// -------------------------------------------------------------------------------------------------

/// Planar polygon-polygon contact manifold (at most 2 points, exact `z == 0.0`).
///
/// Implements 2D SAT over both polygons' side edge normals (`planes[0..n]`) followed by
/// reference/incident edge clipping (Ericson, *Real-Time Collision Detection*, ch. 5 & 8) with
/// symmetric [`FeaturePair`] ids (`flip_pair`) for warm-start persistence.
pub fn collide_planar_polygons(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    hull_b: &Hull,
    xf_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let na = hull_a.points.len() / 2;
    let nb = hull_b.points.len() / 2;
    if !(3..=MAX_PLANAR_POLYGON_VERTICES).contains(&na)
        || !(3..=MAX_PLANAR_POLYGON_VERTICES).contains(&nb)
        || hull_a.planes.len() < na
        || hull_b.planes.len() < nb
    {
        return;
    }
    if nb <= 8 {
        collide_planar_polygons_buf::<8>(manifold, hull_a, na, hull_b, nb, xf_b_to_a);
    } else {
        collide_planar_polygons_buf::<MAX_PLANAR_POLYGON_VERTICES>(
            manifold, hull_a, na, hull_b, nb, xf_b_to_a,
        );
    }
}

fn collide_planar_polygons_buf<const CAP: usize>(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    na: usize,
    hull_b: &Hull,
    nb: usize,
    xf_b_to_a: Transform,
) {
    let xf = Xf2::from_transform(xf_b_to_a);
    let mut vb = [[0.0f32; 2]; CAP];
    let mut nb_vec = [[0.0f32; 2]; CAP];
    let mut db_off = [0.0f32; CAP];
    for j in 0..nb {
        vb[j] = xf.point([hull_b.points[j].x, hull_b.points[j].y]);
        nb_vec[j] = xf.dir([hull_b.planes[j].normal.x, hull_b.planes[j].normal.y]);
    }
    for j in 0..nb {
        let next_j = (j + 1) % nb;
        db_off[j] = 0.5 * (dot2(nb_vec[j], vb[j]) + dot2(nb_vec[j], vb[next_j]));
    }

    // Query A's side edge normals directly from `hull_a`.
    let mut best_edge_a = 0usize;
    let mut max_sep_a = -FLT_MAX;
    for i in 0..na {
        let pl = hull_a.planes[i];
        let n = [pl.normal.x, pl.normal.y];
        let mut min_proj = FLT_MAX;
        for &p in &vb[..nb] {
            min_proj = det_min(min_proj, dot2(n, p));
        }
        let sep = min_proj - pl.offset;
        if sep > SPECULATIVE_DISTANCE {
            return;
        }
        if sep > max_sep_a {
            max_sep_a = sep;
            best_edge_a = i;
        }
    }

    // Query B's side edge normals directly against `hull_a.points[..na]`.
    let mut best_edge_b = 0usize;
    let mut max_sep_b = -FLT_MAX;
    for j in 0..nb {
        let n = nb_vec[j];
        let mut min_proj = FLT_MAX;
        for pt in &hull_a.points[..na] {
            min_proj = det_min(min_proj, dot2(n, [pt.x, pt.y]));
        }
        let sep = min_proj - db_off[j];
        if sep > SPECULATIVE_DISTANCE {
            return;
        }
        if sep > max_sep_b {
            max_sep_b = sep;
            best_edge_b = j;
        }
    }

    // Hysteresis prevents reference-face flip-flopping on equal-depth contacts.
    let tol = 0.02 * abs_f(max_sep_a) + 0.001;
    let flip = max_sep_b > max_sep_a + tol;

    let (n_ref, off_ref, rv1, rv2, prev_ref, next_ref, iv1, iv2, inc_edge, prev_inc, next_inc) = if !flip {
        let ref_edge = best_edge_a;
        let pl = hull_a.planes[ref_edge];
        let n_ref = [pl.normal.x, pl.normal.y];
        let rv1 = [hull_a.points[ref_edge].x, hull_a.points[ref_edge].y];
        let next_ref = (ref_edge + 1) % na;
        let prev_ref = (ref_edge + na - 1) % na;
        let rv2 = [hull_a.points[next_ref].x, hull_a.points[next_ref].y];

        let mut inc_edge = 0usize;
        let mut min_dot = FLT_MAX;
        for (k, &nk) in nb_vec[..nb].iter().enumerate() {
            let d = dot2(nk, n_ref);
            if d < min_dot {
                min_dot = d;
                inc_edge = k;
            }
        }
        let next_inc = (inc_edge + 1) % nb;
        let prev_inc = (inc_edge + nb - 1) % nb;
        (
            n_ref,
            pl.offset,
            rv1,
            rv2,
            prev_ref,
            next_ref,
            vb[inc_edge],
            vb[next_inc],
            inc_edge,
            prev_inc,
            next_inc,
        )
    } else {
        let ref_edge = best_edge_b;
        let n_ref = nb_vec[ref_edge];
        let off_ref = db_off[ref_edge];
        let next_ref = (ref_edge + 1) % nb;
        let prev_ref = (ref_edge + nb - 1) % nb;
        let rv1 = vb[ref_edge];
        let rv2 = vb[next_ref];

        let mut inc_edge = 0usize;
        let mut min_dot = FLT_MAX;
        for (k, pl) in hull_a.planes[..na].iter().enumerate() {
            let d = dot2([pl.normal.x, pl.normal.y], n_ref);
            if d < min_dot {
                min_dot = d;
                inc_edge = k;
            }
        }
        let next_inc = (inc_edge + 1) % na;
        let prev_inc = (inc_edge + na - 1) % na;
        let iv1 = [hull_a.points[inc_edge].x, hull_a.points[inc_edge].y];
        let iv2 = [hull_a.points[next_inc].x, hull_a.points[next_inc].y];
        (
            n_ref, off_ref, rv1, rv2, prev_ref, next_ref, iv1, iv2, inc_edge, prev_inc, next_inc,
        )
    };

    // CCW edge tangent pointing from `rv1` toward `rv2` (`n_ref` is rotated -90 deg from tangent).
    let tangent = v2(-n_ref[1], n_ref[0]);

    let lo = dot2(tangent, rv1);
    let hi = dot2(tangent, rv2);
    let (clipped, count) = clip_segment_interval(
        [
            ClipPoint2D {
                p: iv1,
                pair: make_feature_pair(FeatureOwner::ShapeB, prev_inc, FeatureOwner::ShapeB, inc_edge),
            },
            ClipPoint2D {
                p: iv2,
                pair: make_feature_pair(FeatureOwner::ShapeB, inc_edge, FeatureOwner::ShapeB, next_inc),
            },
        ],
        tangent,
        [lo, hi],
        FeatureOwner::ShapeA,
        [prev_ref, next_ref],
    );
    if count < 2 {
        return;
    }

    let out_normal = if flip {
        v2(-n_ref[0], -n_ref[1])
    } else {
        v2(n_ref[0], n_ref[1])
    };
    manifold.normal = v3_xy(out_normal);

    for cp in clipped.iter().take(2) {
        let sep = dot2(n_ref, cp.p) - off_ref;
        if sep <= SPECULATIVE_DISTANCE {
            // Midpoint between the incident point and its projection on the reference edge.
            let mid = sub2(cp.p, scale2(n_ref, 0.5 * sep));
            let pair = if flip { flip_pair(cp.pair) } else { cp.pair };
            manifold.points[manifold.point_count] = make_local_point(mid, sep, pair);
            manifold.point_count += 1;
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Half-Space pairs (planar exact z == 0.0, max 2 points)
// -------------------------------------------------------------------------------------------------

/// Planar half-space vs circle contact manifold (at most 1 point, exact `z == 0.0`).
pub fn collide_planar_half_space_and_circle(
    manifold: &mut LocalManifold,
    plane: &Plane,
    circle: &Sphere,
    xf_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let xf = Xf2::from_transform(xf_b_to_a);
    let normal = v2(plane.normal.x, plane.normal.y);
    let c = xf.point([circle.center.x, circle.center.y]);
    let height = dot2(normal, c) - plane.offset;
    let separation = height - circle.radius;
    if separation > SPECULATIVE_DISTANCE {
        return;
    }
    let on_plane = sub2(c, scale2(normal, height));
    let on_circle = sub2(c, scale2(normal, circle.radius));
    let mid = scale2(add2(on_plane, on_circle), 0.5);
    manifold.normal = v3_xy(normal);
    manifold.points[0] = make_local_point(mid, separation, FeaturePair::SINGLE);
    manifold.point_count = 1;
}

/// Planar half-space vs capsule contact manifold (at most 2 points, exact `z == 0.0`).
pub fn collide_planar_half_space_and_capsule(
    manifold: &mut LocalManifold,
    plane: &Plane,
    capsule: &Capsule,
    xf_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let xf = Xf2::from_transform(xf_b_to_a);
    let normal = v2(plane.normal.x, plane.normal.y);
    manifold.normal = v3_xy(normal);
    let ends = [
        xf.point([capsule.center1.x, capsule.center1.y]),
        xf.point([capsule.center2.x, capsule.center2.y]),
    ];
    for (k, c) in ends.into_iter().enumerate() {
        let height = dot2(normal, c) - plane.offset;
        let separation = height - capsule.radius;
        if separation > SPECULATIVE_DISTANCE {
            continue;
        }
        let on_plane = sub2(c, scale2(normal, height));
        let on_cap = sub2(c, scale2(normal, capsule.radius));
        let mid = scale2(add2(on_plane, on_cap), 0.5);
        let pair = make_feature_pair(FeatureOwner::ShapeA, k, FeatureOwner::ShapeA, k);
        manifold.points[manifold.point_count] = make_local_point(mid, separation, pair);
        manifold.point_count += 1;
    }
}

/// Planar half-space vs polygon prism contact manifold (at most 2 points, exact `z == 0.0`).
///
/// Evaluates only the `n` 2D profile vertices (ignoring the duplicate bottom cap ring) and reduces
/// more than two candidates to the deepest contact plus the farthest partner along the plane
/// tangent.
pub fn collide_planar_half_space_and_polygon(
    manifold: &mut LocalManifold,
    plane: &Plane,
    hull: &Hull,
    xf_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let n = hull.points.len() / 2;
    if !(3..=MAX_PLANAR_POLYGON_VERTICES).contains(&n) {
        return;
    }

    let xf = Xf2::from_transform(xf_b_to_a);
    let normal = v2(plane.normal.x, plane.normal.y);
    let tangent = v2(-normal[1], normal[0]);
    manifold.normal = v3_xy(normal);

    let mut cands = [LocalManifoldPoint::default(); MAX_PLANAR_POLYGON_VERTICES];
    let mut tangents = [0.0f32; MAX_PLANAR_POLYGON_VERTICES];
    let mut count = 0usize;

    for i in 0..n {
        let p = xf.point([hull.points[i].x, hull.points[i].y]);
        let height = dot2(normal, p) - plane.offset;
        if height > SPECULATIVE_DISTANCE {
            continue;
        }
        let mid = sub2(p, scale2(normal, 0.5 * height));
        let pair = make_feature_pair(FeatureOwner::ShapeB, i, FeatureOwner::ShapeB, i);
        cands[count] = make_local_point(mid, height, pair);
        tangents[count] = dot2(tangent, p);
        count += 1;
    }

    if count == 0 {
        return;
    }
    if count <= 2 {
        for (dst, src) in manifold.points.iter_mut().zip(cands.iter().take(count)) {
            *dst = *src;
        }
        manifold.point_count = count;
        return;
    }

    // Keep the deepest vertex and the surviving vertex farthest from it along the plane tangent
    // (preserving a full supporting edge base for polygons with > 2 speculative vertices).
    let mut best0 = 0usize;
    for i in 1..count {
        if cands[i].separation < cands[best0].separation {
            best0 = i;
        }
    }
    let mut best1 = usize::MAX;
    let mut best_span = -1.0f32;
    for i in 0..count {
        if i == best0 {
            continue;
        }
        let span = abs_f(tangents[i] - tangents[best0]);
        if span > best_span {
            best_span = span;
            best1 = i;
        }
    }
    manifold.points[0] = cands[best0];
    manifold.point_count = 1;
    if best1 != usize::MAX && best_span > EPS_NORMAL {
        manifold.points[1] = cands[best1];
        manifold.point_count = 2;
    }
}

// -------------------------------------------------------------------------------------------------
// Part C: Static planar outline mesh with smooth 2D Voronoi filtering
// -------------------------------------------------------------------------------------------------

/// One reconstructed 2D directed outline segment from a planar outline [`Mesh`].
#[derive(Clone, Copy)]
struct PlanarSegment {
    /// Stable triangle id for warm-start feature encoding.
    id: u32,
    v1: [f32; 2],
    v2: [f32; 2],
    /// Outward normal of the previous segment across `v1`, if connected or ghost-patched.
    prev_n: Option<[f32; 2]>,
    /// Outward normal of the next segment across `v2`, if connected or ghost-patched.
    next_n: Option<[f32; 2]>,
}

/// True when unit candidate normal `cand` lies inside the admissible 2D Voronoi normal cone of
/// one-sided segment `(v1 -> v2)` with tangent `t`, face normal `n`, and optional neighbor normals
/// `prev_n` (at `v1`) and `next_n` (at `v2`).
///
/// At a flat or concave joint, any normal tilted toward that joint is rejected so sliding bodies
/// never snag on internal or chunk-border vertices.
#[inline]
fn is_normal_admissible(
    cand: [f32; 2],
    t: [f32; 2],
    n: [f32; 2],
    prev_n: Option<[f32; 2]>,
    next_n: Option<[f32; 2]>,
) -> bool {
    let c_t = dot2(cand, t);
    let c_n = dot2(cand, n);

    if c_t > 0.0 {
        // Leaning toward `v2`.
        match next_n {
            None => c_n >= -VORONOI_EPS,
            Some(nn) => {
                let next_t = dot2(nn, t);
                if next_t <= VORONOI_EPS {
                    // Flat or concave joint at `v2`: reject any non-zero tilt toward `v2`.
                    false
                } else {
                    // Strictly convex corner: admissible from `n` to `nn`.
                    cross2(cand, nn) >= -VORONOI_EPS && (c_n >= -VORONOI_EPS || dot2(nn, n) < 0.0)
                }
            }
        }
    } else if c_t < 0.0 {
        // Leaning toward `v1`.
        match prev_n {
            None => c_n >= -VORONOI_EPS,
            Some(pn) => {
                let prev_neg_t = -dot2(pn, t);
                if prev_neg_t <= VORONOI_EPS {
                    // Flat or concave joint at `v1`: reject any non-zero tilt toward `v1`.
                    false
                } else {
                    // Strictly convex corner: admissible from `pn` to `n`.
                    cross2(pn, cand) >= -VORONOI_EPS && (c_n >= -VORONOI_EPS || dot2(pn, n) < 0.0)
                }
            }
        }
    } else {
        c_n > 0.0
    }
}

/// One candidate contact emitted by a single planar outline segment in local mesh space.
#[derive(Clone, Copy)]
struct OutlineContact {
    normal: [f32; 2],
    point: [f32; 2],
    separation: f32,
    feature_id: u32,
    segment_id: i32,
}

#[inline]
fn make_outline_feature_id(seg_id: u32, sub_feature: u8) -> u32 {
    ((seg_id & 0x00FF_FFFF) << 8) | u32::from(sub_feature)
}

/// Collide one smooth planar outline segment `seg` against a circle in mesh local space.
fn collide_segment_circle(
    seg: &PlanarSegment,
    circle: &Sphere,
    xf_b_to_a: Xf2,
    out: &mut Vec<OutlineContact>,
) {
    let e = sub2(seg.v2, seg.v1);
    let e_len_sq = len_sq2(e);
    if e_len_sq <= EPS_LEN_SQ {
        return;
    }
    let e_len = sqrt_f(e_len_sq);
    let t = scale2(e, 1.0 / e_len);
    let n = v2(t[1], -t[0]);

    let c = xf_b_to_a.point([circle.center.x, circle.center.y]);
    let radius = circle.radius;
    let max_dist = radius + SPECULATIVE_DISTANCE;

    // One-sided segment: ignore circles completely on the back side.
    let rel = sub2(c, seg.v1);
    let s_n = dot2(rel, n);
    if s_n < -radius || s_n > max_dist {
        return;
    }

    let proj = dot2(rel, t);
    let (closest, sub_feat) = if proj <= 0.0 {
        (seg.v1, 1u8)
    } else if proj >= e_len {
        (seg.v2, 2u8)
    } else {
        ([seg.v1[0] + proj * t[0], seg.v1[1] + proj * t[1]], 0u8)
    };

    let d = sub2(c, closest);
    let dist_sq = len_sq2(d);
    if dist_sq > max_dist * max_dist {
        return;
    }

    let (normal, separation) = if sub_feat == 0 {
        // Interior hit: always uses the segment's exact front face normal (even if center crossed
        // slightly behind the segment line).
        (n, s_n - radius)
    } else {
        let dist = sqrt_f(dist_sq);
        let cand = if dist > EPS_NORMAL {
            v2(d[0] / dist, d[1] / dist)
        } else {
            n
        };
        if !is_normal_admissible(cand, t, n, seg.prev_n, seg.next_n) {
            return;
        }
        let sep = if s_n < 0.0 && dot2(cand, n) < 0.0 {
            -dist - radius
        } else {
            dist - radius
        };
        (cand, sep)
    };

    if separation > SPECULATIVE_DISTANCE {
        return;
    }
    let pb = sub2(c, scale2(normal, radius));
    let mid = if sub_feat == 0 {
        let pa = sub2(c, scale2(normal, s_n));
        scale2(add2(pa, pb), 0.5)
    } else {
        scale2(add2(closest, pb), 0.5)
    };

    out.push(OutlineContact {
        normal,
        point: mid,
        separation,
        feature_id: make_outline_feature_id(seg.id, sub_feat),
        segment_id: seg.id as i32,
    });
}

/// Collide one smooth planar outline segment `seg` against a capsule in mesh local space.
fn collide_segment_capsule(
    seg: &PlanarSegment,
    cap: &Capsule,
    xf_b_to_a: Xf2,
    out: &mut Vec<OutlineContact>,
) {
    let e = sub2(seg.v2, seg.v1);
    let e_len_sq = len_sq2(e);
    if e_len_sq <= EPS_LEN_SQ {
        return;
    }
    let e_len = sqrt_f(e_len_sq);
    let t = scale2(e, 1.0 / e_len);
    let n = v2(t[1], -t[0]);
    let seg_off = dot2(n, seg.v1);

    let p1 = xf_b_to_a.point([cap.center1.x, cap.center1.y]);
    let p2 = xf_b_to_a.point([cap.center2.x, cap.center2.y]);
    let radius = cap.radius;
    let max_dist = radius + SPECULATIVE_DISTANCE;

    let max_n = det_max(dot2(n, p1), dot2(n, p2)) - seg_off;
    let min_n = det_min(dot2(n, p1), dot2(n, p2)) - seg_off;
    if max_n < -radius || min_n > max_dist {
        return;
    }

    let lo = dot2(t, seg.v1);
    let hi = dot2(t, seg.v2);
    let p1_t = dot2(t, p1);
    let p2_t = dot2(t, p2);
    if det_max(p1_t, p2_t) < lo - max_dist || det_min(p1_t, p2_t) > hi + max_dist {
        return;
    }

    // Closest points between outline segment and capsule axis.
    let (ca, cb, s, _, dist_sq) = segment_segment_closest_2d(seg.v1, seg.v2, p1, p2);
    if dist_sq > max_dist * max_dist {
        return;
    }

    // Check if the capsule shaft overlaps the segment's face interior: clip to emit up to 2 points
    // along the exact face normal `n` when resting flat or penetrating from the front.
    let cap_dir = sub2(p2, p1);
    let cap_len_sq = len_sq2(cap_dir);
    let flat_on_face = if cap_len_sq > EPS_LEN_SQ {
        abs_f(dot2(cap_dir, n)) <= 0.05 * sqrt_f(cap_len_sq)
    } else {
        false
    };

    if dist_sq <= EPS_LEN_SQ || (s > 0.0 && s < 1.0) || flat_on_face {
        let (clipped, count) = clip_segment_interval(
            [
                ClipPoint2D {
                    p: p1,
                    pair: make_feature_pair(FeatureOwner::ShapeB, 0, FeatureOwner::ShapeB, 0),
                },
                ClipPoint2D {
                    p: p2,
                    pair: make_feature_pair(FeatureOwner::ShapeB, 1, FeatureOwner::ShapeB, 1),
                },
            ],
            t,
            [lo, hi],
            FeatureOwner::ShapeA,
            [0, 1],
        );
        let mut emitted = 0usize;
        for (idx, cp) in clipped.iter().take(count).enumerate() {
            let d_n = dot2(n, cp.p) - seg_off;
            let sep = d_n - radius;
            if sep <= SPECULATIVE_DISTANCE && d_n >= -radius {
                let pa = sub2(cp.p, scale2(n, d_n));
                let pb = sub2(cp.p, scale2(n, radius));
                let mid = scale2(add2(pa, pb), 0.5);
                out.push(OutlineContact {
                    normal: n,
                    point: mid,
                    separation: sep,
                    feature_id: make_outline_feature_id(seg.id, idx as u8),
                    segment_id: seg.id as i32,
                });
                emitted += 1;
            }
        }
        if emitted > 0 {
            return;
        }
    }

    // Endpoint / tilted single-point contact: enforce Voronoi admissibility!
    let dist = sqrt_f(dist_sq);
    let cand = if dist > EPS_NORMAL {
        v2((cb[0] - ca[0]) / dist, (cb[1] - ca[1]) / dist)
    } else {
        n
    };
    if !is_normal_admissible(cand, t, n, seg.prev_n, seg.next_n) {
        return;
    }
    let sep = dist - radius;
    if sep > SPECULATIVE_DISTANCE {
        return;
    }
    let pb = sub2(cb, scale2(cand, radius));
    let mid = scale2(add2(ca, pb), 0.5);
    let sub_feat = if s <= 0.0 {
        1
    } else if s >= 1.0 {
        2
    } else {
        0
    };
    out.push(OutlineContact {
        normal: cand,
        point: mid,
        separation: sep,
        feature_id: make_outline_feature_id(seg.id, sub_feat),
        segment_id: seg.id as i32,
    });
}

/// Collide one smooth planar outline segment `seg` against a convex planar polygon `hull` in mesh
/// local space using Voronoi-filtered 2D SAT + edge clipping.
fn collide_segment_polygon(seg: &PlanarSegment, hull: &Hull, xf_b_to_a: Xf2, out: &mut Vec<OutlineContact>) {
    let nb = hull.points.len() / 2;
    if !(3..=MAX_PLANAR_POLYGON_VERTICES).contains(&nb) || hull.planes.len() < nb {
        return;
    }

    let e = sub2(seg.v2, seg.v1);
    let e_len_sq = len_sq2(e);
    if e_len_sq <= EPS_LEN_SQ {
        return;
    }
    let e_len = sqrt_f(e_len_sq);
    let t = scale2(e, 1.0 / e_len);
    let n = v2(t[1], -t[0]);
    let seg_off = dot2(n, seg.v1);
    let lo = dot2(t, seg.v1);
    let hi = dot2(t, seg.v2);

    let mut vb = [[0.0f32; 2]; MAX_PLANAR_POLYGON_VERTICES];
    let mut nb_vec = [[0.0f32; 2]; MAX_PLANAR_POLYGON_VERTICES];
    let mut min_n = FLT_MAX;
    let mut max_n = -FLT_MAX;
    let mut min_t = FLT_MAX;
    let mut max_t = -FLT_MAX;

    for j in 0..nb {
        let p = xf_b_to_a.point([hull.points[j].x, hull.points[j].y]);
        vb[j] = p;
        nb_vec[j] = xf_b_to_a.dir([hull.planes[j].normal.x, hull.planes[j].normal.y]);
        let pn = dot2(n, p) - seg_off;
        let pt = dot2(t, p);
        min_n = det_min(min_n, pn);
        max_n = det_max(max_n, pn);
        min_t = det_min(min_t, pt);
        max_t = det_max(max_t, pt);
    }

    // One-sided & tangent-span rejection.
    if min_n > SPECULATIVE_DISTANCE || max_n <= 0.0 {
        return;
    }
    if max_t < lo - SPECULATIVE_DISTANCE || min_t > hi + SPECULATIVE_DISTANCE {
        return;
    }

    // 1. Test the polygon's edges as candidate separating axes (pointing from segment to polygon,
    // i.e. `cand = -nb_vec[j]`).
    //
    // Note: if ANY polygon edge separates the segment completely (`sep > SPECULATIVE_DISTANCE`),
    // the shapes are truly disjoint regardless of Voronoi admissibility! Only overlapping axes
    // (minimum-penetration normal selection) are filtered by the Voronoi cone so ghost edges never
    // steal the contact normal from the smooth floor normal `n`.
    let mut best_poly_sep = -FLT_MAX;
    let mut best_poly_edge = usize::MAX;
    let mut best_poly_normal = n;
    let mut best_poly_off = 0.0f32;

    for j in 0..nb {
        let next_j = (j + 1) % nb;
        let nj = nb_vec[j];
        let off_j = 0.5 * (dot2(nj, vb[j]) + dot2(nj, vb[next_j]));
        let min_seg = det_min(dot2(nj, seg.v1), dot2(nj, seg.v2));
        let sep = min_seg - off_j;
        if sep > SPECULATIVE_DISTANCE {
            return;
        }
        let cand = v2(-nj[0], -nj[1]);
        if is_normal_admissible(cand, t, n, seg.prev_n, seg.next_n) && sep > best_poly_sep {
            best_poly_sep = sep;
            best_poly_edge = j;
            best_poly_normal = cand;
            best_poly_off = off_j;
        }
    }

    // 2. Compare segment's own outward normal `n` (separation `min_n`) against the best admissible
    // polygon face normal. Prefer `n` on near-ties so sliding along flat floors stays exact.
    let tol = 0.02 * abs_f(min_n) + 0.001;
    let use_poly = best_poly_edge != usize::MAX && best_poly_sep > min_n + tol;

    if !use_poly {
        // Segment face `n` is the reference face. Find the polygon's incident edge most
        // anti-parallel to `n`, clip against `[lo, hi]`, and emit up to 2 points.
        let mut inc_edge = 0usize;
        let mut min_dot = FLT_MAX;
        for (j, &nj) in nb_vec[..nb].iter().enumerate() {
            let d = dot2(nj, n);
            if d < min_dot {
                min_dot = d;
                inc_edge = j;
            }
        }
        let iv1 = vb[inc_edge];
        let iv2 = vb[(inc_edge + 1) % nb];
        let (clipped, count) = clip_segment_interval(
            [
                ClipPoint2D {
                    p: iv1,
                    pair: make_feature_pair(FeatureOwner::ShapeB, inc_edge, FeatureOwner::ShapeB, inc_edge),
                },
                ClipPoint2D {
                    p: iv2,
                    pair: make_feature_pair(
                        FeatureOwner::ShapeB,
                        (inc_edge + 1) % nb,
                        FeatureOwner::ShapeB,
                        (inc_edge + 1) % nb,
                    ),
                },
            ],
            t,
            [lo, hi],
            FeatureOwner::ShapeA,
            [0, 1],
        );
        for (k, cp) in clipped.iter().take(count).enumerate() {
            let sep = dot2(n, cp.p) - seg_off;
            if sep <= SPECULATIVE_DISTANCE {
                let mid = sub2(cp.p, scale2(n, 0.5 * sep));
                let sub_feat = ((inc_edge as u8) & 0x3F) | ((k as u8) << 6);
                out.push(OutlineContact {
                    normal: n,
                    point: mid,
                    separation: sep,
                    feature_id: make_outline_feature_id(seg.id, sub_feat),
                    segment_id: seg.id as i32,
                });
            }
        }
    } else {
        // Admissible polygon face (e.g. a convex cliff corner hitting the side of a box): clip the
        // segment `[v1, v2]` against the polygon reference edge `best_poly_edge`.
        let j = best_poly_edge;
        let next_j = (j + 1) % nb;
        let nj = nb_vec[j];
        let poly_t = v2(-nj[1], nj[0]);
        let p_lo = dot2(poly_t, vb[j]);
        let p_hi = dot2(poly_t, vb[next_j]);
        let (clipped, count) = clip_segment_interval(
            [
                ClipPoint2D {
                    p: seg.v1,
                    pair: make_feature_pair(FeatureOwner::ShapeA, 0, FeatureOwner::ShapeA, 0),
                },
                ClipPoint2D {
                    p: seg.v2,
                    pair: make_feature_pair(FeatureOwner::ShapeA, 1, FeatureOwner::ShapeA, 1),
                },
            ],
            poly_t,
            [p_lo, p_hi],
            FeatureOwner::ShapeB,
            [j, next_j],
        );
        for (k, cp) in clipped.iter().take(count).enumerate() {
            let sep = dot2(nj, cp.p) - best_poly_off;
            if sep <= SPECULATIVE_DISTANCE {
                let mid = sub2(cp.p, scale2(nj, 0.5 * sep));
                let sub_feat = 0x80 | ((j as u8) & 0x3F) | ((k as u8) << 6);
                out.push(OutlineContact {
                    normal: best_poly_normal,
                    point: mid,
                    separation: sep,
                    feature_id: make_outline_feature_id(seg.id, sub_feat),
                    segment_id: seg.id as i32,
                });
            }
        }
    }
}

/// Extract the smooth 2D outline segments of `mesh` whose AABBs overlap `local_aabb` in
/// deterministic canonical order, pairing lower and upper ribbon triangles so every segment carries
/// both `prev_n` and `next_n`.
fn collect_overlapping_segments(mesh: &Mesh, local_aabb: Aabb) -> Vec<PlanarSegment> {
    let mut tri_ids = Vec::new();
    mesh.visit_overlap_ids(local_aabb, &mut |id| {
        tri_ids.push(id);
        true
    });
    if tri_ids.is_empty() {
        return Vec::new();
    }

    let mut by_edge: BTreeMap<(u32, u32, u32, u32), PlanarSegment> = BTreeMap::new();

    for tri_id in tri_ids {
        let Some(src) = mesh.triangle_by_id(tri_id) else {
            continue;
        };
        let p0 = src.vertices[0];
        let p1 = src.vertices[1];
        let p2 = src.vertices[2];

        let is_lower = p0.z < 0.0
            && p1.z < 0.0
            && p2.z > 0.0
            && p1.x.to_bits() == p2.x.to_bits()
            && p1.y.to_bits() == p2.y.to_bits();
        let is_upper = p0.z < 0.0
            && p1.z > 0.0
            && p2.z > 0.0
            && p0.x.to_bits() == p2.x.to_bits()
            && p0.y.to_bits() == p2.y.to_bits();

        if !is_lower && !is_upper {
            continue;
        }
        let v1 = v2(p0.x, p0.y);
        let v2_pt = v2(p1.x, p1.y);
        let key = (
            v1[0].to_bits(),
            v1[1].to_bits(),
            v2_pt[0].to_bits(),
            v2_pt[1].to_bits(),
        );
        let entry = by_edge.entry(key).or_insert(PlanarSegment {
            id: tri_id,
            v1,
            v2: v2_pt,
            prev_n: None,
            next_n: None,
        });
        if tri_id < entry.id {
            entry.id = tri_id;
        }
        if is_lower {
            entry.next_n = mesh
                .get_neighbor_normal(tri_id as usize, 1)
                .map(|nn| v2(nn.x, nn.y));
        } else {
            entry.prev_n = mesh
                .get_neighbor_normal(tri_id as usize, 2)
                .map(|pn| v2(pn.x, pn.y));
        }
    }

    by_edge.into_values().collect()
}

/// Compute planar contact manifolds between a static planar outline [`Mesh`] (shape A) and a
/// dynamic/kinematic circle, capsule, or planar prism hull (shape B).
///
/// Overlapping segments are reconstructed from the mesh BVH with both `prev_n` and `next_n`
/// neighbor normals, collided using Voronoi-filtered 2D narrowphase, clustered by normal
/// (`dot > 0.9962`), reduced to at most 2 extreme touching points per cluster, transformed to world
/// space with exact `z == 0.0`, and warm-started against `manifolds` by `feature_id`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_planar_mesh_manifolds(
    mesh: &Mesh,
    mat_a: Material,
    xf_a: Transform,
    shape_b: &Shape,
    mat_b: Material,
    xf_b: Transform,
    world_bounds_b: Aabb,
    manifolds: &mut Vec<Manifold>,
    mix: &mut MeshMaterialMix,
) -> bool {
    let inv_a = invert_transform(xf_a);
    let local_aabb = transform_aabb(inv_a, world_bounds_b);
    let segments = collect_overlapping_segments(mesh, local_aabb);
    if segments.is_empty() {
        manifolds.clear();
        return false;
    }

    let xf_b_to_a = Xf2::from_transform(inv_mul_transforms(xf_a, xf_b));
    let mut raw: Vec<OutlineContact> = Vec::new();

    match shape_b {
        Shape::Sphere(s) => {
            for seg in &segments {
                collide_segment_circle(seg, s, xf_b_to_a, &mut raw);
            }
        }
        Shape::Capsule(c) => {
            for seg in &segments {
                collide_segment_capsule(seg, c, xf_b_to_a, &mut raw);
            }
        }
        Shape::Hull(h) => {
            for seg in &segments {
                collide_segment_polygon(seg, h, xf_b_to_a, &mut raw);
            }
        }
        _ => {
            manifolds.clear();
            return false;
        }
    }

    if raw.is_empty() {
        manifolds.clear();
        return false;
    }

    // Cluster coplanar contacts (`dot(n1, n2) > CLUSTER_COS_THRESHOLD`), keeping at most
    // `MAX_MANIFOLDS` clusters ordered by deepest separation.
    struct Cluster {
        normal: [f32; 2],
        min_sep: f32,
        points: Vec<OutlineContact>,
    }
    let mut clusters: Vec<Cluster> = Vec::new();
    for c in raw {
        let mut placed = false;
        for cl in &mut clusters {
            if dot2(cl.normal, c.normal) > CLUSTER_COS_THRESHOLD {
                if c.separation < cl.min_sep {
                    cl.min_sep = c.separation;
                    cl.normal = c.normal;
                }
                cl.points.push(c);
                placed = true;
                break;
            }
        }
        if !placed {
            clusters.push(Cluster {
                normal: c.normal,
                min_sep: c.separation,
                points: vec![c],
            });
        }
    }

    clusters.sort_by(|a, b| a.min_sep.total_cmp(&b.min_sep));
    clusters.truncate(MAX_MANIFOLDS);

    let prev = core::mem::take(manifolds);
    let rot_a = Xf2::from_transform(Transform::new(Vec3::ZERO, xf_a.q));
    let offset_ab = Vec3::new(xf_a.p.x - xf_b.p.x, xf_a.p.y - xf_b.p.y, 0.0);

    // Track claimed previous points for 1:1 warm-start impulse matching.
    let mut claimed: Vec<[bool; 4]> = vec![[false; 4]; prev.len()];

    for cl in clusters {
        let normal_local = cl.normal;
        let tangent_local = v2(-normal_local[1], normal_local[0]);

        // Reduce cluster points to at most 2 extreme points along the cluster tangent (starting
        // from the deepest point, then its farthest partner along the tangent).
        let mut chosen: [OutlineContact; 2] = [cl.points[0], cl.points[0]];
        let mut chosen_count = 1usize;

        if cl.points.len() == 2 {
            // Avoid emitting duplicate coincident points at an internal shared vertex.
            let span = abs_f(dot2(tangent_local, sub2(cl.points[1].point, cl.points[0].point)));
            if span > EPS_NORMAL {
                chosen[1] = cl.points[1];
                chosen_count = 2;
            } else if cl.points[1].separation < cl.points[0].separation {
                chosen[0] = cl.points[1];
            }
        } else if cl.points.len() > 2 {
            // Find min and max along tangent among points within 2 mm of the cluster's deepest
            // separation (so a flat resting box spanning multiple segments keeps its exact outer
            // corners without weighting an internal seam vertex).
            let near_tol = cl.min_sep + 0.002;
            let mut min_t_val = FLT_MAX;
            let mut max_t_val = -FLT_MAX;
            let mut idx_min = 0usize;
            let mut idx_max = 0usize;
            let mut found_near = false;

            for (i, pt) in cl.points.iter().enumerate() {
                if pt.separation <= near_tol {
                    let tv = dot2(tangent_local, pt.point);
                    if !found_near || tv < min_t_val {
                        min_t_val = tv;
                        idx_min = i;
                    }
                    if !found_near || tv > max_t_val {
                        max_t_val = tv;
                        idx_max = i;
                    }
                    found_near = true;
                }
            }
            if found_near {
                chosen[0] = cl.points[idx_min];
                if idx_max != idx_min && max_t_val - min_t_val > EPS_NORMAL {
                    chosen[1] = cl.points[idx_max];
                    chosen_count = 2;
                }
            }
        }

        let world_normal = v3_xy(rot_a.dir(normal_local));
        let mut m = Manifold {
            normal: world_normal,
            point_count: chosen_count,
            ..Manifold::default()
        };

        for (k, &src) in chosen.iter().enumerate().take(chosen_count) {
            let anchor_a = v3_xy(rot_a.dir(src.point));
            let anchor_b = Vec3::new(
                canon_zero(anchor_a.x + offset_ab.x),
                canon_zero(anchor_a.y + offset_ab.y),
                0.0,
            );
            let mut mp = ManifoldPoint {
                anchor_a,
                anchor_b,
                separation: src.separation,
                base_separation: src.separation,
                feature_id: src.feature_id,
                triangle_index: src.segment_id,
                ..ManifoldPoint::default()
            };

            // Carry warm-start impulse from matching feature id (or closely matching world normal
            // + feature id) in previous step's manifolds.
            'warm: for (mi, pm) in prev.iter().enumerate() {
                if pm.normal.dot(world_normal) > CLUSTER_COS_THRESHOLD {
                    for (claim, prev_pt) in claimed[mi].iter_mut().zip(pm.points.iter()).take(pm.point_count)
                    {
                        if !*claim && prev_pt.feature_id == mp.feature_id {
                            mp.normal_impulse = prev_pt.normal_impulse;
                            mp.persisted = true;
                            *claim = true;
                            break 'warm;
                        }
                    }
                }
            }
            m.points[k] = mp;
        }

        // Carry manifold-level friction / rolling warm-start if a previous manifold matched normal.
        for pm in &prev {
            if pm.normal.dot(world_normal) > CLUSTER_COS_THRESHOLD {
                m.friction_impulse = Vec3::new(
                    canon_zero(pm.friction_impulse.x),
                    canon_zero(pm.friction_impulse.y),
                    0.0,
                );
                m.twist_impulse = 0.0;
                m.rolling_impulse = Vec3::new(0.0, 0.0, canon_zero(pm.rolling_impulse.z));
                break;
            }
        }

        manifolds.push(m);
    }

    if manifolds.is_empty() {
        return false;
    }

    // Mix materials (same convention as `contact/sim.rs`, with planar `tangent_velocity.z = 0`).
    mix.friction = sqrt_f(max_f(mat_a.friction * mat_b.friction, 0.0));
    mix.restitution = max_f(mat_a.restitution, mat_b.restitution);
    if mat_a.rolling_resistance > 0.0 || mat_b.rolling_resistance > 0.0 {
        let max_r = max_f(shape_b.rolling_radius(), 0.0);
        mix.rolling_resistance = max_f(mat_a.rolling_resistance, mat_b.rolling_resistance) * max_r;
    } else {
        mix.rolling_resistance = 0.0;
    }
    let tv_a = rotate_vector(xf_a.q, mat_a.tangent_velocity);
    let tv_b = rotate_vector(xf_b.q, mat_b.tangent_velocity);
    mix.tangent_velocity = Vec3::new(canon_zero(tv_a.x - tv_b.x), canon_zero(tv_a.y - tv_b.y), 0.0);
    true
}
