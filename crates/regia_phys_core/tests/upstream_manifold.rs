// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// test/test_manifold.c, MIT licence.
//! Box3D's manifold battery (hull edge pairs, the edge cache, parallel edges, ridge crossings, the
//! cross product oracles, capsule edge and face contacts, the GJK/SAT seam and the speculative
//! margin), with upstream's inputs and tolerances.
//!
//! The triangle subtests and `MaxPointCountTest` need functions the narrowphase does not expose,
//! so they are ignored stubs that name the missing function.

use std::f32::consts::{FRAC_1_SQRT_2, SQRT_2};

use regia_phys_core::narrow::convex::{
    collide_capsule_and_sphere, collide_capsules, collide_hull_and_capsule, collide_hull_and_sphere,
    collide_hulls, collide_spheres,
};
use regia_phys_core::narrow::distance::SimplexCache;
use regia_phys_core::narrow::hull::{Capsule, Hull, Sphere};
use regia_phys_core::narrow::manifold::{LocalManifold, SatCache, SeparatingFeature};
use regia_phys_core::narrow::vec_math::{
    FLT_MAX, MAX_MANIFOLD_POINTS, PI, Quaternion, SPECULATIVE_DISTANCE, Transform, Vec3, cross, dot, length,
    line_distance, min_f, mul_add, mul_sub, normalize, transform_point,
};

/// `kRoot2`: `1.41421356f` rounds to the same `f32` as `SQRT_2`.
const ROOT_2: f32 = SQRT_2;
/// `kHalfRoot2`: `0.70710678f` rounds to the same `f32` as `FRAC_1_SQRT_2`.
const HALF_ROOT_2: f32 = FRAC_1_SQRT_2;

const AXIS_X: Vec3 = Vec3::new(1.0, 0.0, 0.0);
const AXIS_Y: Vec3 = Vec3::new(0.0, 1.0, 0.0);
const AXIS_Z: Vec3 = Vec3::new(0.0, 0.0, 1.0);

/// `ENSURE_SMALL(a, tol)`: `|a| <= tol`.
#[track_caller]
fn ensure_small(a: f32, tol: f32) {
    assert!(a.abs() <= tol, "|{a}| > {tol}");
}

/// `ENSURE_FACE_POINTS(count)`: a face contact keeps at least four points and at most the
/// manifold's point limit.
#[track_caller]
fn ensure_face_points(count: usize) {
    assert!(
        (4..=MAX_MANIFOLD_POINTS).contains(&count),
        "face point count {count} outside 4..={MAX_MANIFOLD_POINTS}"
    );
}

/// The cached axis kind.
fn kind(cache: &SatCache) -> SeparatingFeature {
    SeparatingFeature::from_u8(cache.kind)
}

/// A cache that forces the edge pair query.
fn manual_edge_cache() -> SatCache {
    SatCache {
        kind: SeparatingFeature::ManualEdgePairAxis as u8,
        ..SatCache::default()
    }
}

/// `ExactQuat`: the axis-angle quaternion from libm's sine and cosine, so fixture edges sit where the
/// analytic expectations put them.
fn exact_quat(axis: Vec3, radians: f32) -> Quaternion {
    let half = 0.5 * radians;
    let s = libm::sinf(half);
    Quaternion::new(Vec3::new(s * axis.x, s * axis.y, s * axis.z), libm::cosf(half))
}

/// `ExactRotation`: a pure rotation through [`exact_quat`].
fn exact_rotation(axis: Vec3, radians: f32) -> Transform {
    Transform::new(Vec3::ZERO, exact_quat(axis, radians))
}

/// `MakeCrossedEdgeHulls`: A yawed 45 degrees presents an edge along y at x = +h*root2, B rolled
/// 45 degrees presents an edge along z at x = -h*root2.
fn make_crossed_edge_hulls(half_width: f32) -> (Hull, Hull) {
    let a = Hull::make_transformed_box(
        half_width,
        half_width,
        half_width,
        exact_rotation(AXIS_Y, 0.25 * PI),
    );
    let b = Hull::make_transformed_box(
        half_width,
        half_width,
        half_width,
        exact_rotation(AXIS_Z, 0.25 * PI),
    );
    (a, b)
}

fn slide_x(x: f32) -> Transform {
    Transform::from_translation(Vec3::new(x, 0.0, 0.0))
}

fn slide_y(y: f32) -> Transform {
    Transform::from_translation(Vec3::new(0.0, y, 0.0))
}

fn min_separation(manifold: &LocalManifold) -> f32 {
    let mut min = FLT_MAX;
    for p in &manifold.points[..manifold.point_count] {
        min = min_f(min, p.separation);
    }
    min
}

/// `b3CollideHulls` into a fresh manifold.
fn collide(hull_a: &Hull, hull_b: &Hull, transform: Transform, cache: &mut SatCache) -> LocalManifold {
    let mut manifold = LocalManifold::default();
    collide_hulls(&mut manifold, hull_a, hull_b, transform, cache);
    manifold
}

#[test]
fn crossed_edge_test() {
    let (hull_a, hull_b) = make_crossed_edge_hulls(0.5);

    for d in [1.42, ROOT_2, 1.41, 1.3] {
        let expected = d - ROOT_2;

        let mut cache = SatCache::default();
        let manifold = collide(&hull_a, &hull_b, slide_x(d), &mut cache);

        assert_eq!(manifold.point_count, 1);
        assert_eq!(kind(&cache), SeparatingFeature::EdgePairAxis);
        ensure_small(manifold.normal.x - 1.0, 1e-6);
        ensure_small(manifold.normal.y, 1e-6);
        ensure_small(manifold.normal.z, 1e-6);
        ensure_small(manifold.points[0].separation - expected, 1e-5);
        ensure_small(manifold.points[0].point.x - 0.5 * d, 1e-5);
        ensure_small(manifold.points[0].point.y, 1e-5);
        ensure_small(manifold.points[0].point.z, 1e-5);

        // The forced edge query agrees with what the full query chose.
        let mut manual_cache = manual_edge_cache();
        let manual = collide(&hull_a, &hull_b, slide_x(d), &mut manual_cache);

        assert_eq!(manual.point_count, 1);
        ensure_small(manual.points[0].separation - expected, 1e-5);
    }

    // Beyond the speculative distance the query reports the axis without building a contact.
    let mut cache = SatCache::default();
    let manifold = collide(&hull_a, &hull_b, slide_x(1.5), &mut cache);

    assert_eq!(manifold.point_count, 0);
    assert_eq!(kind(&cache), SeparatingFeature::EdgePairAxis);
    ensure_small(cache.separation - (1.5 - ROOT_2), 1e-5);
}

/// The parallel edge rejection is a sine threshold, so it holds at any size.
#[test]
fn edge_axis_scale_test() {
    for s in [100.0f32, 1.0, 0.2] {
        let (hull_a, hull_b) = make_crossed_edge_hulls(0.5 * s);

        let expected = -0.002;
        let d = s * ROOT_2 + expected;

        let mut cache = SatCache::default();
        let manifold = collide(&hull_a, &hull_b, slide_x(d), &mut cache);

        // Differencing coordinates of magnitude d costs precision proportional to the scale.
        let tolerance = 1e-5 * s + 1e-6;

        assert_eq!(manifold.point_count, 1);
        assert_eq!(kind(&cache), SeparatingFeature::EdgePairAxis);
        ensure_small(manifold.normal.x - 1.0, 1e-6);
        ensure_small(manifold.points[0].separation - expected, tolerance);
        ensure_small(manifold.points[0].point.x - 0.5 * d, tolerance);
        ensure_small(manifold.points[0].point.y, tolerance);
        ensure_small(manifold.points[0].point.z, tolerance);
    }
}

/// The cached edge pair rebuilds the axis without a fresh query; an untouched cache separation shows
/// the cached branch answered.
#[test]
fn edge_cache_test() {
    let (hull_a, hull_b) = make_crossed_edge_hulls(0.5);

    let mut cache = SatCache::default();
    let mut manifold = collide(&hull_a, &hull_b, slide_x(1.41), &mut cache);
    assert_eq!(manifold.point_count, 1);
    assert_eq!(kind(&cache), SeparatingFeature::EdgePairAxis);
    // Cached edges are the even half of each twin pair.
    assert!(
        cache.index_a & 1 == 0 && usize::from(cache.index_a) < hull_a.edge_count(),
        "index_a {}",
        cache.index_a
    );
    assert!(
        cache.index_b & 1 == 0 && usize::from(cache.index_b) < hull_b.edge_count(),
        "index_b {}",
        cache.index_b
    );

    let seeded_separation = cache.separation;
    ensure_small(seeded_separation - (1.41 - ROOT_2), 1e-5);

    // Small motion: the cached features still describe the contact.
    collide_hulls(&mut manifold, &hull_a, &hull_b, slide_x(1.4105), &mut cache);
    assert_eq!(manifold.point_count, 1);
    assert_eq!(cache.separation.to_bits(), seeded_separation.to_bits());
    ensure_small(manifold.points[0].separation - (1.4105 - ROOT_2), 1e-5);
    ensure_small(manifold.normal.x - 1.0, 1e-6);

    // Past the speculative distance the cached axis alone reports the separation.
    collide_hulls(&mut manifold, &hull_a, &hull_b, slide_x(1.5), &mut cache);
    assert_eq!(manifold.point_count, 0);
    assert_eq!(cache.separation.to_bits(), seeded_separation.to_bits());
}

/// Sliding B along edge A walks the closest point off the end of the segment.
#[test]
fn edge_endpoint_test() {
    let (hull_a, hull_b) = make_crossed_edge_hulls(0.5);

    let d = 1.41;
    let expected = d - ROOT_2;

    // Just inside the end of edge A.
    {
        let transform = Transform::from_translation(Vec3::new(d, 0.49, 0.0));
        let mut cache = manual_edge_cache();
        let manifold = collide(&hull_a, &hull_b, transform, &mut cache);

        assert_eq!(manifold.point_count, 1);
        ensure_small(manifold.points[0].separation - expected, 1e-5);
        ensure_small(manifold.points[0].point.y - 0.49, 1e-5);
    }

    // Off the end: the builder rejects the pair and clears the cache.
    {
        let transform = Transform::from_translation(Vec3::new(d, 0.55, 0.0));
        let mut cache = manual_edge_cache();
        let mut manifold = collide(&hull_a, &hull_b, transform, &mut cache);

        assert_eq!(manifold.point_count, 0);
        assert_eq!(kind(&cache), SeparatingFeature::Invalid);

        // The true gap is a vertex to edge distance well past the speculative distance.
        let mut fresh_cache = SatCache::default();
        collide_hulls(&mut manifold, &hull_a, &hull_b, transform, &mut fresh_cache);
        assert_eq!(manifold.point_count, 0);
        assert!(
            fresh_cache.separation > 0.0,
            "fresh separation {}",
            fresh_cache.separation
        );
    }
}

/// `kTiltAxes`. Upstream's `0.53452248f` and `0.72760688f` are written as the shortest literals that
/// round to the same `f32`.
const TILT_AXES: [Vec3; 4] = [
    Vec3::new(0.577_350_27, 0.577_350_27, 0.577_350_27),
    Vec3::new(HALF_ROOT_2, 0.0, HALF_ROOT_2),
    Vec3::new(0.267_261_24, 0.534_522_5, 0.801_783_73),
    Vec3::new(-0.485_071_25, 0.727_606_9, -0.485_071_25),
];

/// `kTiltAngles`: angles that straddle the 0.005 rejection threshold.
const TILT_ANGLES: [f32; 11] = [0.0, 1e-7, 1e-6, 1e-5, 1e-4, 1e-3, 0.004, 0.005, 0.006, 0.01, 0.05];

/// `kHalfDiagonal`: a cube corner is root3/2 from the center of rotation.
const HALF_DIAGONAL: f32 = 0.87;

/// Cubes stacked face to face and tipped by a hair: the face contact survives the nearly parallel
/// edge pairs.
#[test]
fn parallel_edge_test() {
    let hull_a = Hull::make_box(0.5, 0.5, 0.5);
    let hull_b = Hull::make_box(0.5, 0.5, 0.5);

    let overlap = 0.01;

    for axis in TILT_AXES {
        for angle in TILT_ANGLES {
            let transform = Transform::new(Vec3::new(0.0, 1.0 - overlap, 0.0), exact_quat(axis, angle));

            let mut cache = SatCache::default();
            let manifold = collide(&hull_a, &hull_b, transform, &mut cache);

            ensure_face_points(manifold.point_count);
            assert!(
                matches!(
                    kind(&cache),
                    SeparatingFeature::FaceAxisA | SeparatingFeature::FaceAxisB
                ),
                "axis {axis:?} angle {angle}: kind {:?}",
                kind(&cache)
            );
            assert!(
                dot(manifold.normal, AXIS_Y) > 0.998,
                "normal {:?}",
                manifold.normal
            );

            // The tilt can only lift or sink a face point by the length of the arc it sweeps.
            let bound = HALF_DIAGONAL * angle + 1e-5;
            for p in &manifold.points[..manifold.point_count] {
                ensure_small(p.separation + overlap, bound);
            }
        }
    }
}

/// The same stack with the edge query forced: exactly parallel edges form no pair, and a pair that
/// forms never separates because the hulls overlap.
#[test]
fn parallel_edge_manual_test() {
    let hull_a = Hull::make_box(0.5, 0.5, 0.5);
    let hull_b = Hull::make_box(0.5, 0.5, 0.5);

    let overlap = 0.01;

    for axis in TILT_AXES {
        for angle in TILT_ANGLES {
            let transform = Transform::new(Vec3::new(0.0, 1.0 - overlap, 0.0), exact_quat(axis, angle));

            let mut cache = manual_edge_cache();
            let manifold = collide(&hull_a, &hull_b, transform, &mut cache);

            if angle == 0.0 {
                // Every pair is parallel, so the query finds nothing and leaves the cache alone.
                assert_eq!(manifold.point_count, 0);
                assert_eq!(kind(&cache), SeparatingFeature::ManualEdgePairAxis);
                continue;
            }

            // The closest points can fall off the ends of the segments.
            if manifold.point_count == 0 {
                continue;
            }

            assert_eq!(manifold.point_count, 1);
            assert!(
                dot(manifold.normal, AXIS_Y) > 0.99,
                "normal {:?}",
                manifold.normal
            );

            let separation = manifold.points[0].separation;
            assert!(separation <= 0.0, "separation {separation}");
            assert!(
                separation >= -overlap - HALF_DIAGONAL * angle - 1e-4,
                "axis {axis:?} angle {angle}: separation {separation}"
            );
        }
    }
}

/// Upstream's linear congruential generator (`g_seed`, `NextFloat`, `NextDirection`).
struct Lcg {
    seed: u32,
}

impl Lcg {
    fn next_float(&mut self, lower: f32, upper: f32) -> f32 {
        self.seed = 1_664_525u32.wrapping_mul(self.seed).wrapping_add(1_013_904_223);
        let t = (self.seed >> 8) as f32 / (1u32 << 24) as f32;
        lower + t * (upper - lower)
    }

    fn next_direction(&mut self) -> Vec3 {
        let x = self.next_float(-1.0, 1.0);
        let y = self.next_float(-1.0, 1.0);
        let z = self.next_float(-1.0, 1.0);
        normalize(Vec3::new(x, y, z))
    }
}

/// Overlapping hulls admit no separating axis, so a manifold with no points is always noise.
#[test]
fn overlap_never_empty_test() {
    // Upstream's static seed; no subtest before this one draws from it.
    let mut rng = Lcg { seed: 12345 };

    let hull_a = Hull::make_box(0.5, 0.5, 0.5);
    let hull_b = Hull::make_box(0.4, 0.6, 0.5);

    for i in 0..2000 {
        let axis = rng.next_direction();

        // Half the samples are nearly aligned, where the edge cross products are smallest.
        let angle = if i & 1 != 0 {
            rng.next_float(-0.01, 0.01)
        } else {
            rng.next_float(-PI, PI)
        };

        // Shorter than the smallest half width, so the center of B is inside A.
        let offset = 0.4 * rng.next_direction();

        let transform = Transform::new(offset, exact_quat(axis, angle));

        let mut cache = SatCache::default();
        let manifold = collide(&hull_a, &hull_b, transform, &mut cache);

        assert!(manifold.point_count > 0, "sample {i}: no points");
        ensure_small(length(manifold.normal) - 1.0, 1e-5);

        // Clipping keeps separated points, but the deepest one must penetrate.
        let min = min_separation(&manifold);
        assert!(min < 0.0, "sample {i}: min separation {min}");
    }
}

#[test]
#[ignore = "needs b3CollideTriangleAndHull (narrow::convex::collide_triangle_and_hull), not public in the narrowphase"]
fn triangle_edge_test() {
    panic!("collide_triangle_and_hull is not exposed");
}

#[test]
#[ignore = "needs b3CollideTriangleAndHull (narrow::convex::collide_triangle_and_hull), not public in the narrowphase"]
fn triangle_parallel_edge_test() {
    panic!("collide_triangle_and_hull is not exposed");
}

/// `CheckRoofFaceContact`: a crossed ridge pair lands on a roof face contact no deeper than root2
/// times the vertical overlap.
#[track_caller]
fn check_roof_face_contact(manifold: &LocalManifold, cache: &SatCache, overlap: f32) {
    ensure_face_points(manifold.point_count);
    assert!(
        matches!(
            kind(cache),
            SeparatingFeature::FaceAxisA | SeparatingFeature::FaceAxisB
        ),
        "kind {:?}",
        kind(cache)
    );

    // A roof face of one hull, 45 degrees off the vertical.
    ensure_small(manifold.normal.y - HALF_ROOT_2, 1e-4);

    let min = min_separation(manifold);
    assert!(min < -HALF_ROOT_2 * overlap + 1e-4, "min separation {min}");
    assert!(min > -ROOT_2 * overlap - 1e-4, "min separation {min}");
}

/// Two long roof ridges laid across each other: the face contact holds unless the edge axis beats it
/// by more than the slop, and near parallel the roof faces keep the contact.
#[test]
fn ridge_crossing_test() {
    let hull_a = Hull::make_transformed_box(1.5, 0.1, 0.1, exact_rotation(AXIS_X, 0.25 * PI));
    let hull_b = Hull::make_transformed_box(1.5, 0.1, 0.1, exact_rotation(AXIS_X, 0.25 * PI));

    let ridge_y = 0.1 * ROOT_2;

    // Shallow overlap: the edge axis wins by only (root2 - 1) * overlap, inside the slop.
    {
        let overlap = 0.01;
        let lift = 2.0 * ridge_y - overlap;
        for angle in [0.0, 1e-3, 0.02, 0.1, 0.5] {
            let transform = Transform::new(Vec3::new(0.0, lift, 0.0), exact_quat(AXIS_Y, angle));
            let mut cache = SatCache::default();
            let manifold = collide(&hull_a, &hull_b, transform, &mut cache);
            check_roof_face_contact(&manifold, &cache, overlap);
        }
    }

    // Deep overlap at a clear crossing: the edge contact replaces the face contact.
    {
        let overlap = 0.05;
        let lift = 2.0 * ridge_y - overlap;
        for angle in [0.05, 0.1, 0.2, 0.5] {
            let transform = Transform::new(Vec3::new(0.0, lift, 0.0), exact_quat(AXIS_Y, angle));
            let mut cache = SatCache::default();
            let manifold = collide(&hull_a, &hull_b, transform, &mut cache);

            assert_eq!(manifold.point_count, 1, "angle {angle}");
            assert_eq!(kind(&cache), SeparatingFeature::EdgePairAxis);
            ensure_small(manifold.normal.x, 1e-4);
            ensure_small(manifold.normal.y - 1.0, 1e-4);
            ensure_small(manifold.normal.z, 1e-4);
            ensure_small(manifold.points[0].separation + overlap, 1e-4);
            ensure_small(manifold.points[0].point.y - (ridge_y - 0.5 * overlap), 1e-4);

            // Near the crossing, not at the end of a three meter beam.
            ensure_small(manifold.points[0].point.x, 0.01);
            ensure_small(manifold.points[0].point.z, 0.01);
        }
    }

    // Deep overlap near parallel: an edge contact off a parallel pair would carry a noise normal.
    {
        let overlap = 0.05;
        let lift = 2.0 * ridge_y - overlap;
        for angle in [0.0, 1e-4, 1e-3, 0.003] {
            let transform = Transform::new(Vec3::new(0.0, lift, 0.0), exact_quat(AXIS_Y, angle));
            let mut cache = SatCache::default();
            let manifold = collide(&hull_a, &hull_b, transform, &mut cache);
            check_roof_face_contact(&manifold, &cache, overlap);
        }
    }
}

/// `CheckEdgeContact`: rebuild the edge pair axis, separation and point from the two edges and the
/// radius (pulled from the first edge's side) and compare against the manifold.
#[allow(clippy::too_many_arguments)]
#[track_caller]
fn check_edge_contact(
    manifold: &LocalManifold,
    p1: Vec3,
    e1: Vec3,
    p2: Vec3,
    e2: Vec3,
    orient_ref: Vec3,
    radius: f32,
    normal_tol: f32,
    sep_tol: f32,
    point_tol: f32,
) {
    let mut axis = normalize(cross(e1, e2));
    if dot(axis, orient_ref) < 0.0 {
        axis = -axis;
    }

    // The normal matches the cross product and is perpendicular to both edges.
    ensure_small(manifold.normal.x - axis.x, normal_tol);
    ensure_small(manifold.normal.y - axis.y, normal_tol);
    ensure_small(manifold.normal.z - axis.z, normal_tol);
    ensure_small(dot(manifold.normal, normalize(e1)), normal_tol);
    ensure_small(dot(manifold.normal, normalize(e2)), normal_tol);

    let closest = line_distance(p1, e1, p2, e2);

    // Signed gap between the edge lines along the axis, less the radius.
    let expected_separation = dot(axis, closest.point2 - closest.point1) - radius;
    ensure_small(manifold.points[0].separation - expected_separation, sep_tol);

    // Midpoint of the closest approach, with the first point pulled in by the radius.
    let expected_point = 0.5 * (mul_sub(closest.point1, radius, axis) + closest.point2);
    ensure_small(manifold.points[0].point.x - expected_point.x, point_tol);
    ensure_small(manifold.points[0].point.y - expected_point.y, point_tol);
    ensure_small(manifold.points[0].point.z - expected_point.z, point_tol);
}

/// `HullEdgeSegment`: the tail and direction of a half edge in the given frame.
fn hull_edge_segment(hull: &Hull, edge_index: usize, transform: Transform) -> (Vec3, Vec3) {
    let e = hull.edges[edge_index];
    let tail = transform_point(transform, hull.points[usize::from(e.origin)]);
    let head = transform_point(
        transform,
        hull.points[usize::from(hull.edges[usize::from(e.twin)].origin)],
    );
    (tail, head - tail)
}

/// Two boxes crossing edge to edge over rolls, yaws and distances: every edge pair result matches
/// the cross product oracle built from the edges the query latched onto.
#[test]
fn edge_axis_oracle_test() {
    let hull_a = Hull::make_transformed_box(0.5, 0.5, 0.5, exact_rotation(AXIS_Y, 0.25 * PI));

    let rolls = [0.18 * PI, 0.25 * PI, 0.32 * PI];
    let yaws = [-0.35, -0.15, 0.0, 0.15, 0.35];
    let distances = [1.38, 1.40, ROOT_2, 1.44];

    let mut edge_contacts = 0;

    for roll in rolls {
        let hull_b = Hull::make_transformed_box(0.5, 0.5, 0.5, exact_rotation(AXIS_Z, roll));

        for yaw in yaws {
            for d in distances {
                let transform = Transform::new(Vec3::new(d, 0.0, 0.0), exact_quat(AXIS_Y, yaw));

                let mut cache = SatCache::default();
                let manifold = collide(&hull_a, &hull_b, transform, &mut cache);

                if kind(&cache) != SeparatingFeature::EdgePairAxis || manifold.point_count != 1 {
                    continue;
                }

                let (p1, e1) = hull_edge_segment(&hull_a, usize::from(cache.index_a), Transform::IDENTITY);
                let (p2, e2) = hull_edge_segment(&hull_b, usize::from(cache.index_b), transform);

                let center_a = hull_a.center;
                let center_b = transform_point(transform, hull_b.center);
                let orient_ref = center_b - center_a;

                check_edge_contact(&manifold, p1, e1, p2, e2, orient_ref, 0.0, 2e-4, 2e-4, 2e-3);

                edge_contacts += 1;
            }
        }
    }

    // The sweep is only meaningful if it drove the edge path.
    assert!(edge_contacts >= 15, "edge contacts {edge_contacts}");
}

/// The same oracle over randomly oriented box pairs.
#[test]
fn edge_axis_random_oracle_test() {
    let mut rng = Lcg { seed: 246_813_579 };

    let mut edge_contacts = 0;

    for _ in 0..2000 {
        let angle_a = rng.next_float(0.2, 0.5) * PI;
        let angle_b = rng.next_float(0.2, 0.5) * PI;
        let axis_a = rng.next_direction();
        let hull_a = Hull::make_transformed_box(0.5, 0.5, 0.5, exact_rotation(axis_a, angle_a));
        let hull_b = Hull::make_box(0.5, 0.5, 0.5);

        let d = rng.next_float(1.2, 1.55);
        let offset = d * rng.next_direction();
        let axis_b = rng.next_direction();
        let transform = Transform::new(offset, exact_quat(axis_b, angle_b));

        let mut cache = SatCache::default();
        let manifold = collide(&hull_a, &hull_b, transform, &mut cache);

        if kind(&cache) != SeparatingFeature::EdgePairAxis || manifold.point_count != 1 {
            continue;
        }

        let (p1, e1) = hull_edge_segment(&hull_a, usize::from(cache.index_a), Transform::IDENTITY);
        let (p2, e2) = hull_edge_segment(&hull_b, usize::from(cache.index_b), transform);

        // Near parallel crossings make the closest point solve ill conditioned.
        let sine = length(cross(normalize(e1), normalize(e2)));
        if sine < 0.1 {
            continue;
        }

        let orient_ref = transform_point(transform, hull_b.center) - hull_a.center;

        check_edge_contact(&manifold, p1, e1, p2, e2, orient_ref, 0.0, 1e-3, 1e-3, 5e-3);

        edge_contacts += 1;
    }

    assert!(edge_contacts >= 100, "edge contacts {edge_contacts}");
}

/// A thin capsule stabbed through the +x +y edge of a box, so the hull edge and capsule axis pair
/// is the axis of minimum penetration.
#[test]
fn hull_capsule_edge_deep_test() {
    let hull = Hull::make_box(0.5, 0.5, 0.5);

    // The +x +y edge runs along z between the +x and +y faces.
    let edge_point = Vec3::new(0.5, 0.5, 0.0);
    let edge_dir = Vec3::new(0.0, 0.0, 1.0);
    let outward = normalize(Vec3::new(1.0, 1.0, 0.0));

    let depths = [0.12, 0.18, 0.25];
    let radii = [0.05, 0.1, 0.2];
    let tilts = [0.0, 0.25, -0.25];

    let mut count = 0;

    for depth in depths {
        for radius in radii {
            for tilt in tilts {
                let capsule_dir = normalize(Vec3::new(1.0, -1.0, tilt));
                let mid = mul_add(edge_point, -depth, outward);
                let c1 = mul_add(mid, -0.5, capsule_dir);
                let c2 = mul_add(mid, 0.5, capsule_dir);
                let capsule = Capsule {
                    center1: c1,
                    center2: c2,
                    radius,
                };

                let mut manifold = LocalManifold::default();
                let mut cache = SimplexCache::default();
                collide_hull_and_capsule(&mut manifold, &hull, &capsule, Transform::IDENTITY, &mut cache);

                assert_eq!(
                    manifold.point_count, 1,
                    "depth {depth} radius {radius} tilt {tilt}"
                );
                assert!(
                    manifold.points[0].separation < 0.0,
                    "separation {}",
                    manifold.points[0].separation
                );

                // The hull edge is e1, the capsule axis e2; the normal points out of the hull.
                check_edge_contact(
                    &manifold,
                    edge_point,
                    edge_dir,
                    c1,
                    c2 - c1,
                    outward,
                    radius,
                    1e-4,
                    1e-4,
                    1e-4,
                );

                count += 1;
            }
        }
    }

    assert_eq!(count, depths.len() * radii.len() * tilts.len());
}

#[test]
#[ignore = "needs b3CollideTriangleAndHull (narrow::convex::collide_triangle_and_hull), not public in the narrowphase"]
fn triangle_hull_edge_sweep_test() {
    panic!("collide_triangle_and_hull is not exposed");
}

#[test]
#[ignore = "needs b3CollideTriangleAndCapsule (narrow::convex::collide_triangle_and_capsule) and the b3_featureEdge1..3 triangle features, not public in the narrowphase"]
fn capsule_triangle_edge_deep_test() {
    panic!("collide_triangle_and_capsule is not exposed");
}

#[test]
#[ignore = "needs b3CollideTriangleAndCapsule (narrow::convex::collide_triangle_and_capsule) and b3_featureTriangleFace, not public in the narrowphase"]
fn capsule_triangle_face_deep_test() {
    panic!("collide_triangle_and_capsule is not exposed");
}

/// A capsule laid flat with its core below a box top face: the face clip returns two points at the
/// analytic gap.
#[test]
fn hull_capsule_face_deep_test() {
    let hull = Hull::make_box(0.5, 0.5, 0.5);

    let depths = [0.1, 0.2, 0.3, 0.4, 0.45];
    let yaws = [0.0, 0.4, 0.8, 1.2];
    let radii = [0.1, 0.15, 0.2];
    let offsets = [-0.1, 0.0, 0.1];
    let half_length = 0.3;

    let mut face_contacts = 0;

    for y in depths {
        for yaw in yaws {
            for radius in radii {
                for offset in offsets {
                    let dir = Vec3::new(libm::cosf(yaw), 0.0, libm::sinf(yaw));
                    let center = Vec3::new(offset, y, 0.0);
                    let capsule = Capsule {
                        center1: mul_add(center, -half_length, dir),
                        center2: mul_add(center, half_length, dir),
                        radius,
                    };

                    let mut manifold = LocalManifold::default();
                    let mut cache = SimplexCache::default();
                    collide_hull_and_capsule(&mut manifold, &hull, &capsule, Transform::IDENTITY, &mut cache);

                    // Two points on the top face, identified by the normal and the count.
                    assert_eq!(
                        manifold.point_count, 2,
                        "depth {y} yaw {yaw} radius {radius} offset {offset}"
                    );
                    ensure_small(manifold.normal.x, 1e-5);
                    ensure_small(manifold.normal.y - 1.0, 1e-5);
                    ensure_small(manifold.normal.z, 1e-5);

                    // A flat capsule puts both points at the same analytic gap.
                    let expected = (y - 0.5) - radius;
                    ensure_small(manifold.points[0].separation - expected, 1e-5);
                    ensure_small(manifold.points[1].separation - expected, 1e-5);
                    assert!(expected < 0.0, "expected {expected}");

                    face_contacts += 1;
                }
            }
        }
    }

    assert_eq!(
        face_contacts,
        depths.len() * yaws.len() * radii.len() * offsets.len()
    );
}

/// A sphere driven through a box face from separated, across the GJK/SAT seam, into deep overlap:
/// the separation stays the analytic gap and the normal never flips.
#[test]
fn sphere_hull_seam_test() {
    let hull = Hull::make_box(0.5, 0.5, 0.5);
    let radius = 0.15;

    let y_start = 0.5 + radius + 0.4 * SPECULATIVE_DISTANCE;
    let y_end = 0.1;
    let steps = 400;
    let dy = (y_start - y_end) / steps as f32;

    let mut previous = 0.0;
    let mut shallow_samples = 0;
    let mut deep_samples = 0;

    for i in 0..=steps {
        let y = y_start - i as f32 * dy;
        let sphere = Sphere {
            center: Vec3::new(0.0, y, 0.0),
            radius,
        };

        let mut manifold = LocalManifold::default();
        let mut cache = SimplexCache::default();
        collide_hull_and_sphere(&mut manifold, &hull, &sphere, Transform::IDENTITY, &mut cache);

        assert_eq!(manifold.point_count, 1, "step {i} y {y}");

        let separation = manifold.points[0].separation;
        let expected = (y - 0.5) - radius;

        ensure_small(separation - expected, 1e-5);

        ensure_small(manifold.normal.x, 1e-5);
        ensure_small(manifold.normal.y - 1.0, 1e-5);
        ensure_small(manifold.normal.z, 1e-5);

        // No jump across the seam: consecutive separations track the step.
        if i > 0 {
            ensure_small((previous - separation) - dy, 1e-5);
        }
        previous = separation;

        if y > 0.5 {
            shallow_samples += 1;
        } else {
            deep_samples += 1;
        }
    }

    // The sweep straddles the surface so both the GJK and the SAT branch run.
    assert!(
        shallow_samples > 0 && deep_samples > 0,
        "shallow {shallow_samples} deep {deep_samples}"
    );
}

/// The same seam for a capsule parallel to the face: every point sits at the analytic gap with the
/// normal fixed on the face.
#[test]
fn capsule_hull_seam_test() {
    let hull = Hull::make_box(0.5, 0.5, 0.5);
    let radius = 0.15;
    let half_length = 0.3;

    let y_start = 0.5 + radius + 0.4 * SPECULATIVE_DISTANCE;
    let y_end = 0.1;
    let steps = 400;
    let dy = (y_start - y_end) / steps as f32;

    let mut previous = 0.0;
    let mut shallow_samples = 0;
    let mut deep_samples = 0;

    for i in 0..=steps {
        let y = y_start - i as f32 * dy;
        let capsule = Capsule {
            center1: Vec3::new(-half_length, y, 0.0),
            center2: Vec3::new(half_length, y, 0.0),
            radius,
        };

        let mut manifold = LocalManifold::default();
        let mut cache = SimplexCache::default();
        collide_hull_and_capsule(&mut manifold, &hull, &capsule, Transform::IDENTITY, &mut cache);

        assert!(manifold.point_count >= 1, "step {i} y {y}: no points");

        let expected = (y - 0.5) - radius;

        for p in &manifold.points[..manifold.point_count] {
            ensure_small(p.separation - expected, 1e-5);
        }

        ensure_small(manifold.normal.x, 1e-5);
        ensure_small(manifold.normal.y - 1.0, 1e-5);
        ensure_small(manifold.normal.z, 1e-5);

        let min = min_separation(&manifold);
        if i > 0 {
            ensure_small((previous - min) - dy, 1e-5);
        }
        previous = min;

        if y > 0.5 {
            shallow_samples += 1;
        } else {
            deep_samples += 1;
        }
    }

    assert!(
        shallow_samples > 0 && deep_samples > 0,
        "shallow {shallow_samples} deep {deep_samples}"
    );
}

/// `CheckSpeculativePoints`.
#[track_caller]
fn check_speculative_points(manifold: &LocalManifold, gap: f32) {
    assert!(manifold.point_count > 0, "gap {gap}: no points");
    ensure_small(min_separation(manifold) - gap, 1e-4);
}

/// `SpeculativeMarginTest`, the routines the narrowphase exposes: every manifold routine reports a
/// pair inside the speculative distance, and the closed form routines report nothing beyond it.
/// The three triangle routines are in [`speculative_margin_triangle_test`].
#[test]
fn speculative_margin_test() {
    let gaps = [0.0, 0.25 * SPECULATIVE_DISTANCE, 0.75 * SPECULATIVE_DISTANCE];

    let sphere = Sphere {
        center: Vec3::ZERO,
        radius: 0.25,
    };
    let big_sphere = Sphere {
        center: Vec3::ZERO,
        radius: 0.5,
    };
    let capsule_x = Capsule {
        center1: Vec3::new(-0.5, 0.0, 0.0),
        center2: Vec3::new(0.5, 0.0, 0.0),
        radius: 0.25,
    };
    let capsule_z = Capsule {
        center1: Vec3::new(0.0, 0.0, -0.5),
        center2: Vec3::new(0.0, 0.0, 0.5),
        radius: 0.25,
    };
    let hull_box = Hull::make_box(0.5, 0.5, 0.5);

    let mut manifold = LocalManifold::default();

    for gap in gaps {
        manifold.point_count = 0;
        collide_spheres(&mut manifold, &big_sphere, &sphere, slide_y(0.75 + gap));
        check_speculative_points(&manifold, gap);

        manifold.point_count = 0;
        collide_capsule_and_sphere(&mut manifold, &capsule_x, &sphere, slide_y(0.5 + gap));
        check_speculative_points(&manifold, gap);

        manifold.point_count = 0;
        collide_capsules(&mut manifold, &capsule_x, &capsule_z, slide_y(0.5 + gap));
        check_speculative_points(&manifold, gap);

        {
            manifold.point_count = 0;
            let mut cache = SimplexCache::default();
            collide_hull_and_sphere(&mut manifold, &hull_box, &sphere, slide_y(0.75 + gap), &mut cache);
            check_speculative_points(&manifold, gap);
        }

        {
            manifold.point_count = 0;
            let mut cache = SimplexCache::default();
            collide_hull_and_capsule(
                &mut manifold,
                &hull_box,
                &capsule_x,
                slide_y(0.75 + gap),
                &mut cache,
            );
            check_speculative_points(&manifold, gap);
        }

        {
            manifold.point_count = 0;
            let mut cache = SatCache::default();
            collide_hulls(
                &mut manifold,
                &hull_box,
                &hull_box,
                slide_y(1.0 + gap),
                &mut cache,
            );
            check_speculative_points(&manifold, gap);
        }
    }

    // Beyond the speculative distance the closed form routines report nothing.
    let far_gap = 1.5 * SPECULATIVE_DISTANCE;

    manifold.point_count = 0;
    collide_spheres(&mut manifold, &big_sphere, &sphere, slide_y(0.75 + far_gap));
    assert_eq!(manifold.point_count, 0);

    manifold.point_count = 0;
    collide_capsule_and_sphere(&mut manifold, &capsule_x, &sphere, slide_y(0.5 + far_gap));
    assert_eq!(manifold.point_count, 0);
}

/// `SpeculativeMarginTest`, the triangle routines: a sphere, a capsule and a box raised `gap` above
/// the triangle {(-2,0,-2), (0,0,2), (2,0,-2)} each report a point at that gap.
#[test]
#[ignore = "needs b3CollideTriangleAndSphere, b3CollideTriangleAndCapsule and b3CollideTriangleAndHull (narrow::convex::collide_triangle_and_*), not public in the narrowphase"]
fn speculative_margin_triangle_test() {
    panic!("the triangle collide functions are not exposed");
}

#[test]
#[ignore = "needs b3GetMaxManifoldPoints and b3Manifold (the solver manifold with its point array), not in the narrowphase"]
fn max_point_count_test() {
    panic!("get_max_manifold_points and Manifold are not exposed");
}
