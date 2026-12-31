// SPDX-License-Identifier: MPL-2.0
// ADR-14206. Mark: adapt. Ported: `greedy_hull` with its `Face`, `Hull` and `HullError` types and
// the vector helpers, and the module's five tests. Named issues, none of which moves a bit: `.sqrt()`
// is `DetMath::sqrt_f64`, which every provider shares: the same correctly rounded IEEE square root
// (its NaN fold never fires: every radicand is a sum of squares of finite values); the two `f64::max` folds are
// `crate::float::det_max_f64`, whose result differs from std's only for a zero or NaN result, and
// neither fold can produce one (the extent fold starts at `+0` over differences `hi - lo >= +0`, the
// error fold runs over distances above `eps > 0`); `max_vertices.max(4)` is `core::cmp::max` on the
// integer; the types and the function are `pub` so a host and the differential test reach them.

//! A greedy convex hull: Quickhull that always adds the point farthest outside the current hull and
//! stops at a vertex budget or when nothing lies farther out than a tolerance.
//!
//! Everything is `f64` `+ - * /` and the IEEE square root in a fixed order, and ties go to the
//! lowest point index, so the same points in the same order give the same hull on every machine.
//! [`crate::geom::model`] sorts and de-duplicates the points first, which makes its result
//! independent of input order; [`greedy_hull`] itself does neither.
//!
//! The algorithm is Quickhull (Barber, Dobkin and Huhdanpaa, "The Quickhull Algorithm for Convex
//! Hulls", ACM TOMS 22(4), 1996) with the budget and tolerance stop. `f64` is used because the
//! visibility and horizon tests compare distances near zero, where `f32` cancellation would make
//! the result depend on the order of the points beyond the stated tie rule.

use std::collections::BTreeMap;

use crate::float::det_max_f64;
use crate::{DetMath, PinnedLibm};

/// A point in `f64`.
pub type P3 = [f64; 3];

fn sub(a: P3, b: P3) -> P3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: P3, b: P3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: P3, b: P3) -> P3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// The IEEE square root every [`DetMath`] provider shares, so the hull does not depend on the mode.
fn sqrt_f64(x: f64) -> f64 {
    PinnedLibm.sqrt_f64(x)
}

fn norm(a: P3) -> f64 {
    sqrt_f64(dot(a, a))
}

/// Why no hull could be built.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HullError {
    /// Fewer than four points, or all on one line (or all equal).
    Degenerate,
    /// All points lie in one plane, with this unit normal.
    Flat(P3),
}

/// A built hull: the points it uses (in ascending input order) and its outward triangles.
#[derive(Clone, Debug, PartialEq)]
pub struct Hull {
    /// Hull vertices.
    pub vertices: Vec<P3>,
    /// Counter-clockwise seen from outside; indices into `vertices`.
    pub faces: Vec<[usize; 3]>,
}

struct Face {
    v: [usize; 3],
    n: P3,
    d: f64,
    alive: bool,
}

impl Face {
    fn new(points: &[P3], v: [usize; 3], fallback: P3) -> Face {
        let (a, b, c) = (points[v[0]], points[v[1]], points[v[2]]);
        let c = cross(sub(b, a), sub(c, a));
        let len = norm(c);
        let n = if len > 0.0 && len.is_finite() {
            [c[0] / len, c[1] / len, c[2] / len]
        } else {
            fallback
        };
        Face {
            v,
            n,
            d: dot(n, a),
            alive: true,
        }
    }

    fn dist(&self, p: P3) -> f64 {
        dot(self.n, p) - self.d
    }
}

/// The hull of `points` with at most `max_vertices` vertices (at least 4): starting from a
/// tetrahedron of extreme points, the point farthest outside any face is added until none lies
/// farther out than `tolerance` (metres) or the budget is spent. Also returns the reported error:
/// how far the farthest remaining input point lies outside the hull's faces (`0` when none does).
///
/// The internal thresholds scale with the largest axis extent `s` of the points: a point counts as
/// outside a face beyond `s * 1e-9`, and the set is degenerate or flat below `s * 1e-6`. Every
/// finite positive `s` is accepted.
///
/// # Errors
///
/// [`HullError::Degenerate`] for fewer than four points, a zero or non-finite extent, or points on
/// one line; [`HullError::Flat`] with the plane's unit normal when every point lies in one plane.
pub fn greedy_hull(points: &[P3], max_vertices: usize, tolerance: f64) -> Result<(Hull, f64), HullError> {
    let n = points.len();
    if n < 4 {
        return Err(HullError::Degenerate);
    }
    let (mut lo, mut hi) = ([f64::MAX; 3], [f64::MIN; 3]);
    let mut extreme = [0usize; 6];
    for (i, p) in points.iter().enumerate() {
        for k in 0..3 {
            if p[k] < lo[k] {
                lo[k] = p[k];
                extreme[2 * k] = i;
            }
            if p[k] > hi[k] {
                hi[k] = p[k];
                extreme[2 * k + 1] = i;
            }
        }
    }
    let scale = (0..3).map(|k| hi[k] - lo[k]).fold(0.0f64, det_max_f64);
    if !(scale > 0.0 && scale.is_finite()) {
        return Err(HullError::Degenerate);
    }
    // Products of three lengths must stay inside `f64`: outside this range the hull is built from
    // points scaled by a power of two, which is exact both ways.
    if !(1e-60..=1e60).contains(&scale) {
        let unit = f64::from_bits(det_max_f64(scale, f64::MIN_POSITIVE).to_bits() & 0x7ff0_0000_0000_0000);
        let inv = 1.0 / unit;
        let scaled: Vec<P3> = points.iter().map(|p| p.map(|x| x * inv)).collect();
        let (mut hull, error) = greedy_hull(&scaled, max_vertices, tolerance * inv)?;
        for vertex in &mut hull.vertices {
            *vertex = vertex.map(|x| x * unit);
        }
        return Ok((hull, error * unit));
    }
    let eps = scale * 1e-9;
    let thin = scale * 1e-6;

    // The initial tetrahedron: the farthest pair of extremes, the point farthest from their line,
    // the point farthest from their plane.
    let (mut i0, mut i1, mut best) = (0, 0, -1.0f64);
    for a in 0..6 {
        for b in a + 1..6 {
            let d = sub(points[extreme[a]], points[extreme[b]]);
            let d2 = dot(d, d);
            if d2 > best {
                (i0, i1, best) = (extreme[a], extreme[b], d2);
            }
        }
    }
    if sqrt_f64(best) <= thin {
        return Err(HullError::Degenerate);
    }
    let dir = sub(points[i1], points[i0]);
    let (mut i2, mut best) = (0, -1.0f64);
    for (i, p) in points.iter().enumerate() {
        let c = cross(sub(*p, points[i0]), dir);
        let d2 = dot(c, c);
        if d2 > best {
            (i2, best) = (i, d2);
        }
    }
    if sqrt_f64(best) / norm(dir) <= thin {
        return Err(HullError::Degenerate);
    }
    let c = cross(dir, sub(points[i2], points[i0]));
    let plane = [c[0] / norm(c), c[1] / norm(c), c[2] / norm(c)];
    let (mut i3, mut best) = (0, -1.0f64);
    for (i, p) in points.iter().enumerate() {
        let d = dot(plane, sub(*p, points[i0])).abs();
        if d > best {
            (i3, best) = (i, d);
        }
    }
    if best <= thin {
        return Err(HullError::Flat(plane));
    }

    let tet = [i0, i1, i2, i3];
    let centroid = {
        let mut c = [0.0; 3];
        for &i in &tet {
            for k in 0..3 {
                c[k] += points[i][k] * 0.25;
            }
        }
        c
    };
    let mut faces: Vec<Face> = Vec::new();
    for v in [[i0, i1, i2], [i0, i1, i3], [i0, i2, i3], [i1, i2, i3]] {
        let mut f = Face::new(points, v, plane);
        if f.dist(centroid) > 0.0 {
            f = Face::new(points, [v[0], v[2], v[1]], plane);
        }
        faces.push(f);
    }
    // Directed edge -> the face that has it. A BTreeMap so no lookup depends on hash order.
    let mut edges: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    for (fi, f) in faces.iter().enumerate() {
        for e in 0..3 {
            edges.insert((f.v[e], f.v[(e + 1) % 3]), fi);
        }
    }

    let mut on_hull = vec![false; n];
    for &i in &tet {
        on_hull[i] = true;
    }
    let mut vertex_count = 4;
    let budget = core::cmp::max(max_vertices, 4);
    // Candidates: (point, its farthest face, distance).
    let mut outside: Vec<(usize, usize, f64)> = Vec::new();
    for (i, p) in points.iter().enumerate() {
        if on_hull[i] {
            continue;
        }
        let mut far = (0usize, f64::MIN);
        for (fi, f) in faces.iter().enumerate() {
            let d = f.dist(*p);
            if d > far.1 {
                far = (fi, d);
            }
        }
        if far.1 > eps {
            outside.push((i, far.0, far.1));
        }
    }

    while let Some(pick) = (0..outside.len()).reduce(|a, b| if outside[b].2 > outside[a].2 { b } else { a }) {
        if vertex_count >= budget || outside[pick].2 <= tolerance {
            break;
        }
        let (apex_index, start, _) = outside.swap_remove(pick);
        let apex = points[apex_index];

        // Visible faces, by breadth-first search from the start face across edges.
        let mut visible = vec![start];
        let mut seen = vec![false; faces.len()];
        seen[start] = true;
        let mut at = 0;
        while at < visible.len() {
            let f = &faces[visible[at]];
            let v = f.v;
            for e in 0..3 {
                if let Some(&nb) = edges.get(&(v[(e + 1) % 3], v[e]))
                    && !seen[nb]
                {
                    seen[nb] = true;
                    if faces[nb].alive && faces[nb].dist(apex) > eps {
                        visible.push(nb);
                    }
                }
            }
            at += 1;
        }
        let mut is_visible = vec![false; faces.len()];
        for &f in &visible {
            is_visible[f] = true;
        }
        let mut horizon: Vec<(usize, usize, P3)> = Vec::new();
        for &fi in &visible {
            let v = faces[fi].v;
            for e in 0..3 {
                let (a, b) = (v[e], v[(e + 1) % 3]);
                let across = edges.get(&(b, a)).copied();
                if across.is_none_or(|nb| !is_visible[nb]) {
                    horizon.push((a, b, faces[fi].n));
                }
            }
        }
        for &fi in &visible {
            faces[fi].alive = false;
            let v = faces[fi].v;
            for e in 0..3 {
                edges.remove(&(v[e], v[(e + 1) % 3]));
            }
        }
        let first_new = faces.len();
        for (a, b, fallback) in horizon {
            let f = Face::new(points, [a, b, apex_index], fallback);
            for e in 0..3 {
                edges.insert((f.v[e], f.v[(e + 1) % 3]), faces.len());
            }
            faces.push(f);
        }
        on_hull[apex_index] = true;
        vertex_count += 1;

        // Re-score the candidates: a point whose face died is measured against every live face, the
        // others only against the new ones (the hull only grows).
        let mut kept = Vec::with_capacity(outside.len());
        for (i, fi, d) in outside {
            let p = points[i];
            let mut far = if faces[fi].alive {
                (fi, d)
            } else {
                (0usize, f64::MIN)
            };
            let range = if faces[fi].alive {
                first_new..faces.len()
            } else {
                0..faces.len()
            };
            for gi in range {
                if !faces[gi].alive {
                    continue;
                }
                let dg = faces[gi].dist(p);
                if dg > far.1 {
                    far = (gi, dg);
                }
            }
            if far.1 > eps {
                kept.push((i, far.0, far.1));
            }
        }
        outside = kept;
    }

    let error = outside.iter().map(|o| o.2).fold(0.0f64, det_max_f64);
    let mut remap = vec![usize::MAX; n];
    let mut vertices = Vec::new();
    for (i, &on) in on_hull.iter().enumerate() {
        if on {
            remap[i] = vertices.len();
            vertices.push(points[i]);
        }
    }
    let faces = faces
        .iter()
        .filter(|f| f.alive)
        .map(|f| f.v.map(|i| remap[i]))
        .collect();
    Ok((Hull { vertices, faces }, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube() -> Vec<P3> {
        let mut p = Vec::new();
        for x in [-1.0, 1.0] {
            for y in [-1.0, 1.0] {
                for z in [-1.0, 1.0] {
                    p.push([x, y, z]);
                }
            }
        }
        p.push([0.0, 0.0, 0.0]);
        p.push([0.5, 0.2, -0.3]);
        p
    }

    #[test]
    fn a_cube_has_eight_vertices_and_twelve_triangles() {
        let (h, err) = greedy_hull(&cube(), 64, 0.0).expect("hull");
        assert_eq!(h.vertices.len(), 8);
        assert_eq!(h.faces.len(), 12);
        assert_eq!(err, 0.0);
        // Closed: every directed edge has its reverse.
        let mut e = std::collections::BTreeSet::new();
        for f in &h.faces {
            for k in 0..3 {
                e.insert((f[k], f[(k + 1) % 3]));
            }
        }
        assert!(e.iter().all(|&(a, b)| e.contains(&(b, a))));
    }

    #[test]
    fn flat_and_degenerate_sets_are_reported() {
        let flat = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 1.0]];
        assert!(matches!(greedy_hull(&flat, 32, 0.0), Err(HullError::Flat(n)) if n[1].abs() > 0.99));
        let line = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0], [3.0, 0.0, 0.0]];
        assert_eq!(greedy_hull(&line, 32, 0.0), Err(HullError::Degenerate));
        assert_eq!(greedy_hull(&line[..3], 32, 0.0), Err(HullError::Degenerate));
    }

    /// A hull in an index-independent form: vertices sorted, face indices remapped, each face rotated
    /// to start at its smallest vertex, then the faces sorted. Two builds that picked different input
    /// indices for the same corner compare equal.
    fn canonical_hull(h: &Hull) -> (Vec<P3>, Vec<[usize; 3]>) {
        let lex = |a: &P3, b: &P3| {
            a[0].total_cmp(&b[0])
                .then(a[1].total_cmp(&b[1]))
                .then(a[2].total_cmp(&b[2]))
        };
        let mut order: Vec<usize> = (0..h.vertices.len()).collect();
        order.sort_by(|&a, &b| lex(&h.vertices[a], &h.vertices[b]));
        let mut at = vec![0usize; h.vertices.len()];
        for (pos, &i) in order.iter().enumerate() {
            at[i] = pos;
        }
        let vertices = order.iter().map(|&i| h.vertices[i]).collect();
        let mut faces: Vec<[usize; 3]> = h.faces.iter().map(|f| [at[f[0]], at[f[1]], at[f[2]]]).collect();
        for f in &mut faces {
            let mut m = 0;
            for k in 1..3 {
                if f[k] < f[m] {
                    m = k;
                }
            }
            *f = [f[m], f[(m + 1) % 3], f[(m + 2) % 3]];
        }
        faces.sort();
        (vertices, faces)
    }

    #[test]
    fn duplicate_points_do_not_change_the_hulls_geometry() {
        // `greedy_hull` does not de-duplicate (the model layer does), so repeats reach it: equal
        // candidate distances tie, the chosen entry leaves the candidate list by swap, and a repeat
        // can take a corner's place as a hull vertex *index*. The geometry (the vertex set and the
        // triangles up to each triangle's rotation) must not change.
        let mut doubled = cube();
        for p in cube() {
            doubled.push(p);
        }
        let (h, err) = greedy_hull(&doubled, 64, 0.0).expect("hull");
        let (base, base_err) = greedy_hull(&cube(), 64, 0.0).expect("hull");
        assert_eq!(err, base_err);
        assert_eq!(canonical_hull(&h), canonical_hull(&base));
    }

    #[test]
    fn a_triangle_needs_a_fourth_point_to_be_reported_flat() {
        let triangle = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        // Three points never reach the flatness check.
        assert_eq!(greedy_hull(&triangle, 32, 0.0), Err(HullError::Degenerate));
        // With a repeat of a corner there are four points but still only three distinct ones: the
        // plane is measurable now, so the set is reported flat (its normal here is ±z).
        let with_repeat = [triangle[0], triangle[1], triangle[2], triangle[1]];
        assert!(matches!(greedy_hull(&with_repeat, 32, 0.0), Err(HullError::Flat(n)) if n[2].abs() > 0.99));
        // Repeats of a single point are degenerate in every axis.
        assert_eq!(
            greedy_hull(&[[1.0, 1.0, 1.0]; 4], 32, 0.0),
            Err(HullError::Degenerate)
        );
    }

    #[test]
    fn the_budget_bounds_the_vertices_and_reports_the_error() {
        // 200 points on a sphere of radius 1.
        let mut pts = Vec::new();
        let mut s = 12345u64;
        while pts.len() < 200 {
            let mut c = [0.0; 3];
            for v in &mut c {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                *v = ((s >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0;
            }
            let l = norm(c);
            if l > 0.1 && l < 1.0 {
                pts.push([c[0] / l, c[1] / l, c[2] / l]);
            }
        }
        let (h, err) = greedy_hull(&pts, 16, 0.0).expect("hull");
        assert_eq!(h.vertices.len(), 16);
        assert!(err > 0.0 && err < 0.6, "{err}");
        let (full, e0) = greedy_hull(&pts, 1000, 0.0).expect("hull");
        assert_eq!(e0, 0.0);
        assert_eq!(full.vertices.len(), 200);
    }
}

#[cfg(test)]
mod hull_scale_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn greedy_hull_succeeds_at_huge_and_tiny_f64_scales() {
        for s in [1.0e80_f64, 1.0e-82_f64] {
            let mut pts = Vec::new();
            for x in [-s, s] {
                for y in [-s, s] {
                    for z in [-s, s] {
                        pts.push([x, y, z]);
                    }
                }
            }
            let (h, err) = greedy_hull(&pts, 64, 0.0).expect("non-degenerate cube must build");
            assert_eq!(h.vertices.len(), 8);
            assert_eq!(h.faces.len(), 12);
            assert_eq!(err, 0.0);
        }
    }
}
