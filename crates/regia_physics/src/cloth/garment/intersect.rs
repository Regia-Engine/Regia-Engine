// SPDX-License-Identifier: MPL-2.0
//! Counts places where cloth triangles cut through each other (spec 55 § 11.11).
//!
//! A diagnostic on the CPU: triangles are sorted along the longest axis of the garment, and two whose
//! boxes overlap intersect when an edge of one passes through the other (Möller and Trumbore, "Fast,
//! minimum storage ray/triangle intersection", 1997). Coplanar triangles are not reported.

use std::collections::BTreeSet;

use regia_core::math::Vec3;

/// Below this the edge is parallel to the triangle.
const PARALLEL: f32 = 1.0e-12;

/// Pairs of triangles that intersect, each `[lower, higher]`, in ascending order. Pairs that share a
/// vertex or have vertices joined by a stitch are left out, as is a triangle `visible` rejects and one
/// with a vertex that is not finite.
///
/// # Panics
/// If a triangle has an index outside `positions`.
#[must_use]
pub fn intersecting_pairs(
    positions: &[Vec3],
    triangles: &[[usize; 3]],
    stitches: impl Iterator<Item = [usize; 2]>,
    visible: impl Fn(usize) -> bool,
) -> Vec<[u32; 2]> {
    let _span = tracing::debug_span!("cloth_intersections", triangles = triangles.len()).entered();
    let stitched: BTreeSet<[usize; 2]> = stitches.flat_map(|[a, b]| [[a, b], [b, a]]).collect();
    struct Boxed {
        index: usize,
        corners: [Vec3; 3],
        min: Vec3,
        max: Vec3,
    }
    let mut boxes: Vec<Boxed> = triangles
        .iter()
        .enumerate()
        .filter(|(index, _)| visible(*index))
        .map(|(index, t)| {
            let corners = t.map(|i| positions[i]);
            Boxed {
                index,
                corners,
                min: corners[0].min(corners[1]).min(corners[2]),
                max: corners[0].max(corners[1]).max(corners[2]),
            }
        })
        .filter(|b| b.corners.iter().all(|c| c.is_finite()))
        .collect();
    let (low, high) = boxes
        .iter()
        .fold((Vec3::INFINITY, Vec3::NEG_INFINITY), |(low, high), b| {
            (low.min(b.min), high.max(b.max))
        });
    let size = high - low;
    let axis = if size.x >= size.y && size.x >= size.z {
        0
    } else if size.y >= size.z {
        1
    } else {
        2
    };
    boxes.sort_by(|a, b| a.min[axis].total_cmp(&b.min[axis]).then(a.index.cmp(&b.index)));
    let mut pairs = Vec::new();
    for (i, a) in boxes.iter().enumerate() {
        for b in boxes[i + 1..].iter().take_while(|b| b.min[axis] <= a.max[axis]) {
            if a.min.cmpgt(b.max).any() || b.min.cmpgt(a.max).any() {
                continue;
            }
            let (ta, tb) = (triangles[a.index], triangles[b.index]);
            let joined = ta
                .iter()
                .any(|&u| tb.iter().any(|&v| u == v || stitched.contains(&[u, v])));
            if !joined && cut(&a.corners, &b.corners) {
                let (low, high) = (a.index.min(b.index), a.index.max(b.index));
                pairs.push([low as u32, high as u32]);
            }
        }
    }
    pairs.sort_unstable();
    pairs
}

/// Whether an edge of either triangle passes through the other.
fn cut(a: &[Vec3; 3], b: &[Vec3; 3]) -> bool {
    let edges = |t: &[Vec3; 3]| [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])];
    edges(a).iter().any(|&(p, q)| segment_hits(p, q, b))
        || edges(b).iter().any(|&(p, q)| segment_hits(p, q, a))
}

fn segment_hits(from: Vec3, to: Vec3, [a, b, c]: &[Vec3; 3]) -> bool {
    let direction = to - from;
    let (ab, ac) = (*b - *a, *c - *a);
    let p = direction.cross(ac);
    let det = ab.dot(p);
    if det.abs() <= PARALLEL {
        return false;
    }
    let inverse = det.recip();
    let s = from - *a;
    let u = s.dot(p) * inverse;
    if !(0.0..=1.0).contains(&u) {
        return false;
    }
    let q = s.cross(ab);
    let v = direction.dot(q) * inverse;
    if v < 0.0 || u + v > 1.0 {
        return false;
    }
    (0.0..=1.0).contains(&(ac.dot(q) * inverse))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLAT: [Vec3; 3] = [Vec3::ZERO, Vec3::X, Vec3::Y];
    const THROUGH: [Vec3; 3] = [
        Vec3::new(0.2, 0.2, -0.5),
        Vec3::new(0.2, 0.2, 0.5),
        Vec3::new(2.0, 2.0, 0.5),
    ];

    fn pairs(second: [Vec3; 3], stitches: &[[usize; 2]]) -> Vec<[u32; 2]> {
        let positions = [FLAT, second].concat();
        intersecting_pairs(
            &positions,
            &[[0, 1, 2], [3, 4, 5]],
            stitches.iter().copied(),
            |_| true,
        )
    }

    #[test]
    fn crossing_triangles_are_a_pair_and_parallel_ones_are_not() {
        assert_eq!(pairs(THROUGH, &[]), [[0, 1]]);
        assert_eq!(pairs(FLAT.map(|p| p + Vec3::Z * 0.01), &[]), [[0; 2]; 0]);
        assert_eq!(pairs(THROUGH.map(|p| p + Vec3::X * 5.0), &[]), [[0; 2]; 0]);
    }

    #[test]
    fn stitched_shared_hidden_and_broken_triangles_are_left_out() {
        assert_eq!(pairs(THROUGH, &[[4, 1]]), [[0; 2]; 0]);
        let positions = [FLAT, THROUGH].concat();
        let shared = [[0, 1, 2], [0, 3, 4]];
        assert!(intersecting_pairs(&positions, &shared, std::iter::empty(), |_| true).is_empty());
        let both = [[0, 1, 2], [3, 4, 5]];
        assert!(intersecting_pairs(&positions, &both, std::iter::empty(), |i| i == 0).is_empty());
        let mut broken = positions.clone();
        broken[5] = Vec3::NAN;
        assert!(intersecting_pairs(&broken, &both, std::iter::empty(), |_| true).is_empty());
    }
}
