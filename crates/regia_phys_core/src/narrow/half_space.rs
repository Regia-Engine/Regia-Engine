// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/convex_manifold.c, MIT licence. The half-space pairs are not in the source; they follow its
// frame, normal and midpoint conventions.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! Narrowphase manifolds for a static half-space `dot(n, p) <= offset` against a sphere, a capsule
//! or a hull.
//!
//! The half-space is always shape A (it has the highest [`crate::ShapeKind`]), so every manifold is
//! in the half-space's body frame and its normal is the half-space normal, pointing from A to B. Each
//! point lies midway between the plane and B's surface. Half-space against half-space has no
//! manifold.

use super::convex::reduce_manifold_points;
use super::hull::{Capsule, Hull, MAX_HULL_VERTICES, Sphere};
use super::manifold::{FeatureOwner, FeaturePair, LocalManifold, LocalManifoldPoint, make_feature_pair};
use super::vec_math::{Plane, Transform, Vec3, transform_point};
use crate::constants::SPECULATIVE_DISTANCE;
use crate::linalg::mul_sub;

fn point(point: Vec3, separation: f32, pair: FeaturePair) -> LocalManifoldPoint {
    LocalManifoldPoint {
        point,
        separation,
        pair,
        ..LocalManifoldPoint::default()
    }
}

/// A half-space against a sphere: one point under the centre, midway between the plane and the
/// sphere's lowest point along the normal. Leaves `point_count` 0 beyond the speculative distance.
pub fn collide_half_space_and_sphere(
    manifold: &mut LocalManifold,
    plane: &Plane,
    sphere: &Sphere,
    transform_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let normal = plane.normal;
    let center = transform_point(transform_b_to_a, sphere.center);
    let height = normal.dot(center) - plane.offset;
    let separation = height - sphere.radius;
    if separation > SPECULATIVE_DISTANCE {
        return;
    }
    let on_plane = mul_sub(center, height, normal);
    let on_sphere = mul_sub(center, sphere.radius, normal);
    manifold.normal = normal;
    manifold.points[0] = point((on_plane + on_sphere).scale(0.5), separation, FeaturePair::SINGLE);
    manifold.point_count = 1;
}

/// A half-space against a capsule: one point per segment end within the speculative distance, each
/// with the end's feature pair so impulses persist as the capsule rocks.
pub fn collide_half_space_and_capsule(
    manifold: &mut LocalManifold,
    plane: &Plane,
    capsule: &Capsule,
    transform_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let normal = plane.normal;
    manifold.normal = normal;
    let ends = [
        transform_point(transform_b_to_a, capsule.center1),
        transform_point(transform_b_to_a, capsule.center2),
    ];
    for (k, c) in ends.into_iter().enumerate() {
        let height = normal.dot(c) - plane.offset;
        let separation = height - capsule.radius;
        if separation > SPECULATIVE_DISTANCE {
            continue;
        }
        let on_plane = mul_sub(c, height, normal);
        let on_capsule = mul_sub(c, capsule.radius, normal);
        let pair = make_feature_pair(FeatureOwner::ShapeA, k, FeatureOwner::ShapeA, k);
        manifold.points[manifold.point_count] = point((on_plane + on_capsule).scale(0.5), separation, pair);
        manifold.point_count += 1;
    }
}

/// A half-space against a hull: every hull vertex within the speculative distance of the plane is a
/// candidate, midway between the vertex and its projection on the plane, keyed by the vertex index.
/// More than four candidates (a face lying on the plane) reduce to four with the hull manifold's
/// point reduction, so a resting box keeps its four corners.
pub fn collide_half_space_and_hull(
    manifold: &mut LocalManifold,
    plane: &Plane,
    hull: &Hull,
    transform_b_to_a: Transform,
) {
    manifold.point_count = 0;
    let normal = plane.normal;
    manifold.normal = normal;
    let mut candidates = [LocalManifoldPoint::default(); MAX_HULL_VERTICES];
    let mut count = 0;
    for (index, &local) in hull.points.iter().enumerate().take(MAX_HULL_VERTICES) {
        let p = transform_point(transform_b_to_a, local);
        let height = normal.dot(p) - plane.offset;
        if height > SPECULATIVE_DISTANCE {
            continue;
        }
        let pair = make_feature_pair(FeatureOwner::ShapeB, index, FeatureOwner::ShapeB, index);
        candidates[count] = point(mul_sub(p, 0.5 * height, normal), height, pair);
        count += 1;
    }
    reduce_manifold_points(manifold, &mut candidates, count);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linalg::{Quaternion, clamp, mul_add};
    use crate::narrow::manifold::make_feature_id;
    use crate::narrow::vec_math::{point_to_segment_distance, segment_distance};

    fn translation(x: f32, y: f32, z: f32) -> Transform {
        Transform::new(Vec3::new(x, y, z), Quaternion::IDENTITY)
    }

    const GROUND: Plane = Plane {
        normal: Vec3::Y,
        offset: 0.0,
    };

    #[test]
    fn half_space_and_sphere_one_point_midway() {
        let mut m = LocalManifold::default();
        let sphere = Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        };
        collide_half_space_and_sphere(&mut m, &GROUND, &sphere, translation(1.0, 0.49, 0.0));
        assert_eq!(m.point_count, 1);
        assert_eq!(m.normal, Vec3::Y);
        assert!((m.points[0].separation + 0.01).abs() < 1e-6);
        assert!((m.points[0].point.y + 0.005).abs() < 1e-6);
        assert_eq!(make_feature_id(m.points[0].pair), 0);

        collide_half_space_and_sphere(
            &mut m,
            &GROUND,
            &sphere,
            translation(0.0, 0.5 + 2.0 * SPECULATIVE_DISTANCE, 0.0),
        );
        assert_eq!(m.point_count, 0);
    }

    #[test]
    fn half_space_and_lying_capsule_get_two_points_with_end_ids() {
        let mut m = LocalManifold::default();
        let capsule = Capsule {
            center1: Vec3::new(-0.5, 0.0, 0.0),
            center2: Vec3::new(0.5, 0.0, 0.0),
            radius: 0.25,
        };
        collide_half_space_and_capsule(&mut m, &GROUND, &capsule, translation(0.0, 0.24, 0.0));
        assert_eq!(m.point_count, 2);
        assert!((m.points[0].separation + 0.01).abs() < 1e-6);
        assert_eq!(m.normal, Vec3::Y);
        assert_eq!(make_feature_id(m.points[0].pair), 0);
        assert_eq!(make_feature_id(m.points[1].pair), (1 << 16) | 1);
    }

    #[test]
    fn half_space_and_resting_box_keep_four_corners() {
        let hull = Hull::make_box(0.5, 0.5, 0.5);
        let mut m = LocalManifold::default();
        collide_half_space_and_hull(&mut m, &GROUND, &hull, translation(0.0, 0.499, 0.0));
        assert_eq!(m.point_count, 4);
        for p in m.points() {
            assert!((p.separation + 0.001).abs() < 1e-6);
            assert!((p.point.y + 0.0005).abs() < 1e-6);
            assert_eq!(p.pair.owner1, FeatureOwner::ShapeB as u8);
        }
        let mut ids: Vec<u32> = m.points().iter().map(|p| make_feature_id(p.pair)).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 4);

        collide_half_space_and_hull(
            &mut m,
            &GROUND,
            &hull,
            translation(0.0, 0.5 + 2.0 * SPECULATIVE_DISTANCE, 0.0),
        );
        assert_eq!(m.point_count, 0);
    }

    #[test]
    fn half_space_and_tilted_box_touch_at_the_low_edge() {
        let hull = Hull::make_box(0.5, 0.5, 0.5);
        let q = Quaternion::from_axis_angle(Vec3::Z, 0.3, &crate::PortableTrig);
        let xf = Transform::new(Vec3::new(0.0, 0.6, 0.0), q);
        let mut m = LocalManifold::default();
        collide_half_space_and_hull(&mut m, &GROUND, &hull, xf);
        assert_eq!(m.point_count, 2);
        assert!((m.points[0].separation - m.points[1].separation).abs() < 1e-6);
    }

    /// The solver core's segment helpers, kept frozen here to prove the narrowphase versions that
    /// replaced them give the same bits.
    fn frozen_point_to_segment(a: Vec3, b: Vec3, q: Vec3) -> Vec3 {
        let ab = b - a;
        let aq = q - a;
        let alpha = ab.dot(aq);
        if alpha <= 0.0 {
            return a;
        }
        let denominator = ab.dot(ab);
        if alpha > denominator {
            return b;
        }
        mul_add(a, alpha / denominator, ab)
    }

    fn frozen_segment_distance(p1: Vec3, q1: Vec3, p2: Vec3, q2: Vec3) -> (Vec3, Vec3) {
        let d1 = q1 - p1;
        let d2 = q2 - p2;
        let r = p1 - p2;
        let dd1 = d1.dot(d1);
        let dd2 = d2.dot(d2);
        let rd1 = r.dot(d1);
        let rd2 = r.dot(d2);
        let eps_sqr = f32::EPSILON * f32::EPSILON;
        let (f1, f2);
        if dd1 < eps_sqr || dd2 < eps_sqr {
            if dd1 >= eps_sqr {
                f1 = clamp(-rd1 / dd1, 0.0, 1.0);
                f2 = 0.0;
            } else if dd2 >= eps_sqr {
                f1 = 0.0;
                f2 = clamp(rd2 / dd2, 0.0, 1.0);
            } else {
                f1 = 0.0;
                f2 = 0.0;
            }
        } else {
            let d12 = d1.dot(d2);
            let denominator = dd1 * dd2 - d12 * d12;
            let mut s1 = 0.0;
            if denominator != 0.0 {
                s1 = clamp((d12 * rd2 - rd1 * dd2) / denominator, 0.0, 1.0);
            }
            let mut s2 = (d12 * s1 + rd2) / dd2;
            if s2 < 0.0 {
                s2 = 0.0;
                s1 = clamp(-rd1 / dd1, 0.0, 1.0);
            } else if s2 > 1.0 {
                s2 = 1.0;
                s1 = clamp((d12 - rd1) / dd1, 0.0, 1.0);
            }
            f1 = s1;
            f2 = s2;
        }
        (mul_add(p1, f1, d1), mul_add(p2, f2, d2))
    }

    fn bits(v: Vec3) -> [u32; 3] {
        [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]
    }

    /// 100,000 random inputs. The point-to-segment helper matches the solver core's to the bit on
    /// every input, degenerate (zero-length and parallel) segments included. The segment-distance
    /// helpers match to the bit for segments in general position; on degenerate and parallel
    /// segments they differ by design (the narrowphase version treats a squared length under
    /// `100 * FLT_EPSILON` as a point and a denominator under `1000 * FLT_MIN` as parallel, where
    /// the solver core's used `EPSILON^2` and `!= 0`), and those inputs are counted, not compared.
    #[test]
    fn segment_helpers_match_the_frozen_solver_core_versions_bit_for_bit() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // 24 random bits to [-4, 4).
            ((state >> 40) as u32 as f32) * (8.0 / 16_777_216.0) - 4.0
        };
        let vec = |next: &mut dyn FnMut() -> f32| Vec3::new(next(), next(), next());
        let mut general = 0;
        let mut degenerate_differ = 0;
        for i in 0..100_000 {
            let p1 = vec(&mut next);
            let mut q1 = vec(&mut next);
            let p2 = vec(&mut next);
            let mut q2 = vec(&mut next);
            match i % 10 {
                0 => q1 = p1,
                1 => q2 = p2,
                2 => {
                    q1 = p1;
                    q2 = p2;
                }
                3 => q2 = p2 + (q1 - p1).scale(0.5),
                _ => {}
            }
            let q = vec(&mut next);
            assert_eq!(
                bits(frozen_point_to_segment(p1, q1, q)),
                bits(point_to_segment_distance(p1, q1, q)),
                "point_to_segment input {i}"
            );
            let (a, b) = frozen_segment_distance(p1, q1, p2, q2);
            let r = segment_distance(p1, q1, p2, q2);
            if i % 10 < 4 {
                if bits(a) != bits(r.point1) || bits(b) != bits(r.point2) {
                    degenerate_differ += 1;
                }
                continue;
            }
            general += 1;
            assert_eq!(bits(a), bits(r.point1), "segment_distance point1 input {i}");
            assert_eq!(bits(b), bits(r.point2), "segment_distance point2 input {i}");
        }
        assert_eq!(general, 60_000);
        println!("segment_distance: degenerate inputs that differ: {degenerate_differ} of 40000");
    }
}
