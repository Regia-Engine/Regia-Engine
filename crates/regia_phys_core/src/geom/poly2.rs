// SPDX-License-Identifier: MPL-2.0
//! Two-dimensional XZ polygon, slab-clipping and segment-distance helpers (spec 142 § 4.3).
//!
//! All arithmetic stays within Strict rules (`+ - * /`, IEEE comparisons, portable `det_min` /
//! `det_max`, and square roots through [`PortableTrig`]).

use core::ops::Deref;

use crate::det_math::{DetMath, PortableTrig};
use crate::float::det_min;

/// `x` clamped to `[lo, hi]` with two IEEE comparisons, preserving `-0.0` inside bounds.
#[inline]
const fn clamp_keep_sign(x: f32, lo: f32, hi: f32) -> f32 {
    let mut r = x;
    if r < lo {
        r = lo;
    }
    if r > hi {
        r = hi;
    }
    r
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

/// Stack-allocated polygon holding the result of clipping a triangle to a horizontal height slab.
///
/// Clipping a 3-vertex triangle against two parallel planes produces at most 5 vertices (stored in
/// an 8-vertex inline buffer with no heap allocation).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SlabPolygon {
    points: [[f32; 3]; 8],
    len: usize,
}

impl SlabPolygon {
    /// Push a vertex into the polygon buffer.
    #[inline]
    fn push(&mut self, point: [f32; 3]) {
        if self.len < self.points.len() {
            self.points[self.len] = point;
            self.len += 1;
        }
    }

    /// Number of vertices in the clipped polygon.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the clipped polygon has no vertices.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Clipped vertices as a slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[[f32; 3]] {
        &self.points[..self.len]
    }
}

impl Deref for SlabPolygon {
    type Target = [[f32; 3]];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.points[..self.len]
    }
}

/// Clip triangle `poly` to the horizontal slab `y0 <= y <= y1`, preserving vertex order.
#[must_use]
pub fn clip_slab(poly: &[[f32; 3]; 3], y0: f32, y1: f32) -> SlabPolygon {
    fn clip(pts: &[[f32; 3]], keep: impl Fn(f32) -> f32) -> SlabPolygon {
        let mut out = SlabPolygon::default();
        for i in 0..pts.len() {
            let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
            let (da, db) = (keep(a[1]), keep(b[1]));
            if da >= 0.0 {
                out.push(a);
            }
            if (da >= 0.0) != (db >= 0.0) {
                let t = da / (da - db);
                out.push(add3(a, scale3(sub3(b, a), t)));
            }
        }
        out
    }
    let lower = clip(poly, |y| y - y0);
    if lower.is_empty() {
        return lower;
    }
    clip(&lower, |y| y1 - y)
}

/// Whether `(x, z)` lies inside the 2-D polygon `pts` under the even-odd ray-casting rule.
///
/// Returns `false` if `pts` is empty.
#[must_use]
pub fn polygon_contains(pts: &[[f32; 2]], x: f32, z: f32) -> bool {
    if pts.is_empty() {
        return false;
    }
    let mut inside = false;
    let mut j = pts.len() - 1;
    for (i, &pi) in pts.iter().enumerate() {
        let pj = pts[j];
        if (pi[1] > z) != (pj[1] > z) {
            let cross_x = pi[0] + (pj[0] - pi[0]) * (z - pi[1]) / (pj[1] - pi[1]);
            if x < cross_x {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/// Whether `(x, z)` lies inside the XZ projection of 3-D polygon `pts` under the even-odd rule.
///
/// Returns `false` if `pts` is empty.
#[must_use]
pub fn polygon_contains_xz(pts: &[[f32; 3]], x: f32, z: f32) -> bool {
    if pts.is_empty() {
        return false;
    }
    let mut inside = false;
    let mut j = pts.len() - 1;
    for (i, &pi) in pts.iter().enumerate() {
        let pj = pts[j];
        if (pi[2] > z) != (pj[2] > z) {
            let cross_x = pi[0] + (pj[0] - pi[0]) * (z - pi[2]) / (pj[2] - pi[2]);
            if x < cross_x {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/// Distance on the ground plane from `(x, z)` to `poly` (`0.0` when inside) and the closest point.
///
/// Returns `(f32::MAX, (x, z))` when `poly` is empty.
#[must_use]
pub fn closest_xz(poly: &[[f32; 3]], x: f32, z: f32) -> (f32, (f32, f32)) {
    // Relative to the first corner: far from the origin the products would cancel to nothing.
    let mut area = 0.0;
    let o = poly.first().copied().unwrap_or_default();
    for i in 0..poly.len() {
        let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
        area += (a[0] - o[0]) * (b[2] - o[2]) - (b[0] - o[0]) * (a[2] - o[2]);
    }
    if area.abs() > 1e-6 && polygon_contains_xz(poly, x, z) {
        return (0.0, (x, z));
    }
    let mut best = (f32::MAX, (x, z));
    for i in 0..poly.len() {
        let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
        let (ex, ez) = (b[0] - a[0], b[2] - a[2]);
        let l2 = ex * ex + ez * ez;
        let t = if l2 > 0.0 {
            clamp_keep_sign(((x - a[0]) * ex + (z - a[2]) * ez) / l2, 0.0, 1.0)
        } else {
            0.0
        };
        let (qx, qz) = (a[0] + ex * t, a[2] + ez * t);
        let d = DetMath::sqrt(&PortableTrig, (x - qx) * (x - qx) + (z - qz) * (z - qz));
        if d < best.0 {
            best = (d, (qx, qz));
        }
    }
    best
}

/// Compute one axis of a kink-aware ride slope from three samples (`h0` at center, `hp` at
/// `+ride_base`, `hm` at `-ride_base`) relative to reference height `y`.
///
/// Any sample that is non-finite or more than `ride_fall` below `y` is treated as a drop-off and
/// ignored. When both sides are live and agree within `ride_kink`, returns the central difference;
/// otherwise returns the gentler one-sided slope.
#[must_use]
pub fn ride_axis(h0: f32, hp: f32, hm: f32, y: f32, ride_base: f32, ride_kink: f32, ride_fall: f32) -> f32 {
    let live = |h: f32| h.is_finite() && h >= y - ride_fall;
    let sp = live(hp).then_some((hp - h0) / ride_base);
    let sm = live(hm).then_some((h0 - hm) / ride_base);
    match (sp, sm) {
        (Some(sp), Some(sm)) if (sp - sm).abs() <= ride_kink => (hp - hm) / (2.0 * ride_base),
        (Some(sp), Some(sm)) if sp.abs() <= sm.abs() => sp,
        (Some(_), Some(sm)) => sm,
        (Some(sp), None) => sp,
        (None, Some(sm)) => sm,
        (None, None) => 0.0,
    }
}

/// Twice the signed area of the 2-D triangle `(a, b, c)` on the ground plane.
#[inline]
#[must_use]
pub fn orient(a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

/// Distance from point `p` to segment `a..b` on the ground plane.
#[must_use]
pub fn point_segment_distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (ex, ez) = (b.0 - a.0, b.1 - a.1);
    let l2 = ex * ex + ez * ez;
    let t = if l2 > 0.0 {
        clamp_keep_sign(((p.0 - a.0) * ex + (p.1 - a.1) * ez) / l2, 0.0, 1.0)
    } else {
        0.0
    };
    let (qx, qz) = (a.0 + ex * t, a.1 + ez * t);
    DetMath::sqrt(&PortableTrig, (p.0 - qx) * (p.0 - qx) + (p.1 - qz) * (p.1 - qz))
}

/// Distance between segments `a..b` and `c..d` on the ground plane (`0.0` when they cross).
#[must_use]
pub fn segment_distance(a: (f32, f32), b: (f32, f32), c: (f32, f32), d: (f32, f32)) -> f32 {
    let (d1, d2) = (orient(c, d, a), orient(c, d, b));
    let (d3, d4) = (orient(a, b, c), orient(a, b, d));
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return 0.0;
    }
    let m1 = det_min(point_segment_distance(a, c, d), point_segment_distance(b, c, d));
    let m2 = det_min(point_segment_distance(c, a, b), point_segment_distance(d, a, b));
    det_min(m1, m2)
}

/// Distance on the ground plane from segment `a..b` to polygon `poly` (`0.0` when it touches the
/// interior).
#[must_use]
pub fn segment_polygon_distance(poly: &[[f32; 3]], a: (f32, f32), b: (f32, f32)) -> f32 {
    let mut best = closest_xz(poly, a.0, a.1).0;
    for i in 0..poly.len() {
        let (p, q) = (poly[i], poly[(i + 1) % poly.len()]);
        best = det_min(best, segment_distance(a, b, (p[0], p[2]), (q[0], q[2])));
        if best <= 0.0 {
            break;
        }
    }
    best
}

#[cfg(test)]
mod far_polygon_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn closest_xz_detects_interior_point_away_from_origin() {
        let poly = [
            [10_000.0, 0.0, 10_000.0],
            [10_001.0, 0.0, 10_000.0],
            [10_000.0, 0.0, 10_001.0],
        ];
        let (dist, pt) = closest_xz(&poly, 10_000.25, 10_000.25);
        assert_eq!(dist, 0.0, "interior point reported distance {dist} at {pt:?}");
        assert_eq!(pt, (10_000.25, 10_000.25));
    }
}
