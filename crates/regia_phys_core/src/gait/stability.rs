// SPDX-License-Identifier: MPL-2.0
//! Deterministic static stability margin on XZ (McGhee and Frank 1968; ADR-15581).
//!
//! Computes the signed horizontal distance from the body center to the convex hull of the planted
//! feet: positive inside the support polygon (distance to the nearest hull edge), zero on the
//! boundary, negative outside (minus the distance to the hull). With one or two planted feet the
//! support set is a point or segment so the margin is never positive; with zero planted feet
//! [`support_margin`] returns `f32::NEG_INFINITY` and state reports [`NO_SUPPORT_MARGIN`].
//!
//! # Exact operation order
//!
//! 0. When the largest offset of a point or the center from the first point lies outside
//!    `1e-12..=1e15` meters, squares would leave the `f32` range: steps 1 to 4 run on the offsets
//!    divided by the power of two at or below it, and the result is multiplied back.
//! 1. Copy at most [`MAX_LEGS`] points and insertion-sort lexicographically by `(x, z)`.
//! 2. Build the counter-clockwise convex hull with Andrew's monotone chain (`cross <= 0.0` drops
//!    collinear and clockwise points).
//! 3. If fewer than 3 hull vertices remain, return `-segment_distance(hull[0], hull[last], center)`.
//! 4. Otherwise test `cross(a, b, center) >= 0.0` and accumulate `det_min` over edge distances;
//!    negate when outside. All square roots go through [`DetMath::sqrt`].

use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max, det_min};

use super::pattern::MAX_LEGS;

/// Finite sentinel stored in stability margin fields when no foot is planted.
pub const NO_SUPPORT_MARGIN: f32 = -f32::MAX;

/// Signed horizontal support margin of `center` relative to the convex hull of `points` (XZ
/// meters). Reads at most [`MAX_LEGS`] points, allocates nothing, and uses `math` for square roots.
#[must_use]
pub fn support_margin<M: DetMath + ?Sized>(math: &M, points: &[[f32; 2]], center: [f32; 2]) -> f32 {
    let n = points.len().min(MAX_LEGS);
    if n == 0 {
        return f32::NEG_INFINITY;
    }
    let o = points[0];
    let span = points[..n]
        .iter()
        .chain(core::iter::once(&center))
        .fold(0.0, |span, p| {
            det_max(span, det_max((p[0] - o[0]).abs(), (p[1] - o[1]).abs()))
        });
    if span.is_finite() && span > 0.0 && !(1.0e-12..=1.0e15).contains(&span) {
        // The exponent bits alone: scaling by it and back is exact.
        let unit = f32::from_bits(det_max(span, f32::MIN_POSITIVE).to_bits() & 0x7f80_0000);
        let inv = 1.0 / unit;
        let offset = |p: [f32; 2]| [(p[0] - o[0]) * inv, (p[1] - o[1]) * inv];
        let mut scaled = [[0.0_f32; 2]; MAX_LEGS];
        for (to, from) in scaled.iter_mut().zip(&points[..n]) {
            *to = offset(*from);
        }
        return scaled_margin(math, &scaled[..n], offset(center)) * unit;
    }
    scaled_margin(math, &points[..n], center)
}

/// [`support_margin`] for one to [`MAX_LEGS`] points whose squared offsets fit in `f32`.
fn scaled_margin<M: DetMath + ?Sized>(math: &M, points: &[[f32; 2]], center: [f32; 2]) -> f32 {
    let n = points.len();
    let mut sorted = [[0.0_f32; 2]; MAX_LEGS];
    sorted[..n].copy_from_slice(&points[..n]);
    for k in 1..n {
        let mut m = k;
        while m > 0 && before(sorted[m], sorted[m - 1]) {
            sorted.swap(m - 1, m);
            m -= 1;
        }
    }
    let mut hull = [[0.0_f32; 2]; 2 * MAX_LEGS];
    let mut h = 0;
    for &p in &sorted[..n] {
        while h >= 2 && cross(hull[h - 2], hull[h - 1], p) <= 0.0 {
            h -= 1;
        }
        hull[h] = p;
        h += 1;
    }
    let lower = h + 1;
    for &p in sorted[..n.saturating_sub(1)].iter().rev() {
        while h >= lower && cross(hull[h - 2], hull[h - 1], p) <= 0.0 {
            h -= 1;
        }
        hull[h] = p;
        h += 1;
    }
    if h > 1 {
        h -= 1;
    }
    let hull = &hull[..h];
    if hull.len() < 3 {
        let a = hull[0];
        let b = hull[hull.len() - 1];
        return -segment_distance(math, a, b, center);
    }
    let mut inside = true;
    let mut nearest = f32::INFINITY;
    for (k, &a) in hull.iter().enumerate() {
        let b = hull[(k + 1) % hull.len()];
        inside &= cross(a, b, center) >= 0.0;
        nearest = det_min(nearest, segment_distance(math, a, b, center));
    }
    if inside { nearest } else { -nearest }
}

fn before(a: [f32; 2], b: [f32; 2]) -> bool {
    a[0] < b[0] || (a[0] == b[0] && a[1] < b[1])
}

/// Twice the signed area of triangle `(o, a, b)`: positive when `b` lies left of `o -> a`.
fn cross(o: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
}

/// Euclidean distance from `p` to segment `a -> b`.
fn segment_distance<M: DetMath + ?Sized>(math: &M, a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    let dx = b[0] - a[0];
    let dz = b[1] - a[1];
    let length2 = dx * dx + dz * dz;
    let t = if length2 > 0.0 {
        det_clamp(((p[0] - a[0]) * dx + (p[1] - a[1]) * dz) / length2, 0.0, 1.0)
    } else {
        0.0
    };
    let ex = a[0] + dx * t - p[0];
    let ez = a[1] + dz * t - p[1];
    DetMath::sqrt(math, ex * ex + ez * ez)
}

#[cfg(test)]
mod margin_scale_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn support_margin_handles_huge_and_tiny_scales() {
        let tri = [[0.0, 0.0], [2.0e19, 0.0], [0.0, 2.0e19]];
        let m_huge = support_margin(&crate::PinnedLibm, &tri, [1.0e19, 1.0]);
        assert!((m_huge - 1.0).abs() < 1.0e-3, "got {m_huge}");

        let sq = [[0.0, 0.0], [1.0e-23, 0.0], [1.0e-23, 1.0e-23], [0.0, 1.0e-23]];
        let m_tiny = support_margin(&crate::PinnedLibm, &sq, [5.0e-24, 5.0e-24]);
        assert!(m_tiny > 0.0, "got {m_tiny}");
    }
}
