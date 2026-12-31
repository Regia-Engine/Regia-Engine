// SPDX-License-Identifier: MIT
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit
// c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3), src/triangle_manifold.c, b3ClosestPointOnTriangle
// from src/math_functions.c, and b3TriangleFeature / b3MeshContactFlags from include/box3d/types.h.
// SPDX-FileCopyrightText: 2025-2026 Erin Catto. SPDX-License-Identifier: MIT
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
//
// ADR-14294. Mark: adapt. Ported: b3ClosestPointOnTriangle, b3CollideTriangleAndSphere,
// b3BuildTriangleAndCapsuleFaceContact, b3CollideTriangleAndCapsule,
// b3BuildTriangleAndHullFaceContact and b3CollideTriangleAndHull, together with their helper
// queries and clipping functions. Scalar f32 with identical operation order and no fused
// multiply-add; the diagnostic atomic counters are omitted so narrowphase stays pure.

//! Narrowphase collision between a single triangle and a sphere, capsule, or convex hull.
//!
//! All functions operate in the local space of the convex shape (the caller transforms the
//! triangle vertices into shape B's frame before calling) and produce a [`LocalManifold`] with
//! the normal pointing from the triangle toward the convex shape.

use super::distance::{DistanceInput, ShapeProxy, SimplexCache, shape_distance};
use super::hull::{Capsule, Hull, MAX_HULL_FACES, MAX_HULL_HALF_EDGES, MAX_HULL_VERTICES, Sphere};
use super::manifold::{
    ClipVertex, FeatureOwner, FeaturePair, LocalManifold, MAX_CLIP_POINTS, MAX_LOCAL_POINTS, SatCache,
    SeparatingAxis, SeparatingFeature, clip_polygon, find_incident_face, flip_pair, make_feature_pair,
};
use super::vec_math::{
    FLT_EPSILON, FLT_MAX, FLT_MIN, LINEAR_SLOP, MESH_REST_OFFSET, Plane, SPECULATIVE_DISTANCE, Transform,
    Vec3, abs_f, cross, distance_squared, dot, length_squared, lerp, line_distance,
    make_plane_from_normal_and_point, max_f, min_f, mul_add, mul_sub, normalize, plane_separation, sqrt_f,
};
use crate::solver::wide::lanes::{MAX_SIMD_WIDTH, SimdWide, Vec3W};

/// Cosine tolerance for hull face normal versus triangle edge axis (`B3_CROSSING_TOLERANCE`).
const CROSSING_TOLERANCE: f32 = 0.1;

/// Sentinel index meaning no feature selected (`B3_NULL_INDEX`).
const NULL_INDEX: i32 = -1;

/// Which feature of a triangle produced a contact (`b3TriangleFeature`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum TriangleFeature {
    /// No feature.
    #[default]
    None = 0,
    /// Triangle face interior.
    TriangleFace = 1,
    /// Incident convex hull face.
    HullFace = 2,
    /// Edge `v1 -> v2`.
    Edge1 = 3,
    /// Edge `v2 -> v3`.
    Edge2 = 4,
    /// Edge `v3 -> v1`.
    Edge3 = 5,
    /// Vertex `v1`.
    Vertex1 = 6,
    /// Vertex `v2`.
    Vertex2 = 7,
    /// Vertex `v3`.
    Vertex3 = 8,
}

impl TriangleFeature {
    /// Converts a raw byte into a [`TriangleFeature`], returning [`Self::None`] for unknown values.
    #[inline]
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::TriangleFace,
            2 => Self::HullFace,
            3 => Self::Edge1,
            4 => Self::Edge2,
            5 => Self::Edge3,
            6 => Self::Vertex1,
            7 => Self::Vertex2,
            8 => Self::Vertex3,
            _ => Self::None,
        }
    }
}

/// Mesh contact flag: normal comes from a hull face (`b3_meshContactHullFace`).
pub const MESH_CONTACT_HULL_FACE: u8 = 0x01;
/// Mesh contact flag: normal was snapped to the triangle face normal (`b3_meshContactSnapped`).
pub const MESH_CONTACT_SNAPPED: u8 = 0x02;
/// Mesh contact flag: contact penetration exceeds `2 * LINEAR_SLOP` (`b3_meshContactDeep`).
pub const MESH_CONTACT_DEEP: u8 = 0x04;

/// Closest point on a triangle and the feature that achieved it (`b3TrianglePoint`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TrianglePoint {
    /// Closest point on the triangle.
    pub point: Vec3,
    /// Triangle feature containing `point`.
    pub feature: TriangleFeature,
}

/// Triangle vertices, edge vectors, and plane (`b3TriangleData`).
#[derive(Clone, Copy, Debug)]
struct TriangleData {
    v1: Vec3,
    v2: Vec3,
    v3: Vec3,
    e1: Vec3,
    e2: Vec3,
    e3: Vec3,
    plane: Plane,
}

/// Maps a 3-bit triangle vertex mask (`bit i => vertex i`) to its [`TriangleFeature`].
const TRIANGLE_FEATURES: [TriangleFeature; 8] = [
    TriangleFeature::None,         // 000
    TriangleFeature::Vertex1,      // 001
    TriangleFeature::Vertex2,      // 010
    TriangleFeature::Edge1,        // 011 v1, v2
    TriangleFeature::Vertex3,      // 100
    TriangleFeature::Edge3,        // 101 v1, v3
    TriangleFeature::Edge2,        // 110 v2, v3
    TriangleFeature::TriangleFace, // 111
];

/// Plane from three counter-clockwise triangle vertices (`b3MakePlaneFromPoints`).
#[inline]
pub fn make_plane_from_points(p1: Vec3, p2: Vec3, p3: Vec3) -> Plane {
    let normal = normalize(cross(p2 - p1, p3 - p1));
    Plane {
        normal,
        offset: dot(normal, p1),
    }
}

/// Unit normal from three counter-clockwise triangle vertices (`b3MakeNormalFromPoints`).
#[inline]
pub fn make_normal_from_points(p1: Vec3, p2: Vec3, p3: Vec3) -> Vec3 {
    normalize(cross(p2 - p1, p3 - p1))
}

/// Closest point to `p` on a triangle without area: the closest one on its edges.
#[cold]
fn closest_point_on_collapsed_triangle(v: [Vec3; 3], p: Vec3) -> TrianglePoint {
    let edges = [
        (0, 1, TriangleFeature::Edge1),
        (1, 2, TriangleFeature::Edge2),
        (0, 2, TriangleFeature::Edge3),
    ];
    let vertices = [
        TriangleFeature::Vertex1,
        TriangleFeature::Vertex2,
        TriangleFeature::Vertex3,
    ];
    let mut best = TrianglePoint {
        point: v[0],
        feature: TriangleFeature::Vertex1,
    };
    let mut best_sq = distance_squared(v[0], p);
    for (from, to, feature) in edges {
        let edge = v[to] - v[from];
        let along = dot(p - v[from], edge);
        let len_sq = dot(edge, edge);
        let near = if along <= 0.0 || len_sq <= 0.0 {
            TrianglePoint {
                point: v[from],
                feature: vertices[from],
            }
        } else if along >= len_sq {
            TrianglePoint {
                point: v[to],
                feature: vertices[to],
            }
        } else {
            TrianglePoint {
                point: mul_add(v[from], along / len_sq, edge),
                feature,
            }
        };
        let near_sq = distance_squared(near.point, p);
        if near_sq < best_sq {
            best = near;
            best_sq = near_sq;
        }
    }
    best
}

/// Closest point on triangle `(a, b, c)` to `p` (`b3ClosestPointOnTriangle`, Ericson RTCD p. 141).
pub fn closest_point_on_triangle(a: Vec3, b: Vec3, c: Vec3, p: Vec3) -> TrianglePoint {
    let ab = b - a;
    let ac = c - a;
    let ap = p - a;

    let n = cross(ab, ac);
    if dot(n, n) <= 0.0 {
        return closest_point_on_collapsed_triangle([a, b, c], p);
    }

    let d1 = dot(ab, ap);
    let d2 = dot(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return TrianglePoint {
            point: a,
            feature: TriangleFeature::Vertex1,
        };
    }

    let bp = p - b;
    let d3 = dot(ab, bp);
    let d4 = dot(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return TrianglePoint {
            point: b,
            feature: TriangleFeature::Vertex2,
        };
    }

    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let t = d1 / (d1 - d3);
        return TrianglePoint {
            point: mul_add(a, t, ab),
            feature: TriangleFeature::Edge1,
        };
    }

    let cp = p - c;
    let d5 = dot(ab, cp);
    let d6 = dot(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return TrianglePoint {
            point: c,
            feature: TriangleFeature::Vertex3,
        };
    }

    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let t = d2 / (d2 - d6);
        return TrianglePoint {
            point: mul_add(a, t, ac),
            feature: TriangleFeature::Edge3,
        };
    }

    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && d4 >= d3 && d5 >= d6 {
        let bc = c - b;
        let t = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return TrianglePoint {
            point: mul_add(b, t, bc),
            feature: TriangleFeature::Edge2,
        };
    }

    let t1 = vb / (va + vb + vc);
    let t2 = vc / (va + vb + vc);
    let q = mul_add(a, t1, ab);
    let q = mul_add(q, t2, ac);
    TrianglePoint {
        point: q,
        feature: TriangleFeature::TriangleFace,
    }
}

/// Triangle feature participating in a GJK simplex cache (`b3GetTriangleFeature`).
fn get_triangle_feature(cache: &SimplexCache) -> TriangleFeature {
    let count = cache.count as usize;
    debug_assert!(count > 0 && count < 4);

    let mut mask = 0usize;
    for i in 0..count {
        debug_assert!(cache.index_a[i] < 3);
        mask |= 1usize << (cache.index_a[i] as usize);
    }
    TRIANGLE_FEATURES[mask]
}

/// Collides a triangle against a sphere (`b3CollideTriangleAndSphere`).
pub fn collide_triangle_and_sphere(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle_a: &[Vec3; 3],
    sphere_b: &Sphere,
) {
    manifold.point_count = 0;
    if capacity == 0 {
        return;
    }

    let center = sphere_b.center;
    let (v1, v2, v3) = (triangle_a[0], triangle_a[1], triangle_a[2]);
    let plane = make_plane_from_points(v1, v2, v3);

    let offset = plane_separation(plane, center);
    if offset < 0.0 {
        // Cull back side collision.
        return;
    }
    if plane.normal == Vec3::ZERO {
        // A collapsed triangle has no side to push to.
        return;
    }

    let radius = sphere_b.radius;
    let closest = closest_point_on_triangle(v1, v2, v3, center);

    let squared_distance = distance_squared(closest.point, center);
    let max_distance = radius + SPECULATIVE_DISTANCE;
    if squared_distance > max_distance * max_distance {
        return;
    }

    let distance = sqrt_f(squared_distance);

    let normal = if distance * distance > 1000.0 * FLT_MIN {
        (1.0 / distance) * (center - closest.point)
    } else {
        normalize(cross(v2 - v1, v3 - v1))
    };

    let contact_point = 0.5 * ((center - radius * normal) + closest.point);

    manifold.normal = normal;
    manifold.point_count = 1;
    manifold.feature = closest.feature as u8;

    let mp = &mut manifold.points[0];
    mp.point = contact_point;
    mp.separation = distance - radius;
    mp.pair = FeaturePair::SINGLE;
}

/// Clips a 2-point segment against the 3 side planes of a triangle (`b3ClipSegmentToTriangleFace`).
fn clip_segment_to_triangle_face(segment: &mut [ClipVertex; 2], points: &[Vec3; 3], plane: Plane) -> bool {
    let mut vertex1 = points[2];
    for &vertex2 in points {
        let tangent = normalize(vertex2 - vertex1);
        let binormal = cross(tangent, plane.normal);
        let clip_plane = make_plane_from_normal_and_point(binormal, vertex1);

        let mut vertex_count = 0usize;
        let p1 = segment[0];
        let p2 = segment[1];

        let distance1 = plane_separation(clip_plane, p1.position);
        let distance2 = plane_separation(clip_plane, p2.position);

        if distance1 <= 0.0 {
            segment[vertex_count] = p1;
            vertex_count += 1;
        }
        if distance2 <= 0.0 {
            segment[vertex_count] = p2;
            vertex_count += 1;
        }

        if (distance1 > 0.0) != (distance2 > 0.0) {
            let t = distance1 / (distance1 - distance2);
            segment[vertex_count].position = lerp(p1.position, p2.position, t);
            segment[vertex_count].pair = if distance1 > 0.0 { p1.pair } else { p2.pair };
            vertex_count += 1;
        }

        if vertex_count != 2 {
            return false;
        }

        vertex1 = vertex2;
    }

    true
}

/// Triangle face query against a capsule (`b3QueryTriangleFaceAndCapsule`).
fn query_triangle_face_and_capsule(plane: Plane, capsule: &Capsule) -> SeparatingAxis {
    let separation1 = plane_separation(plane, capsule.center1);
    let separation2 = plane_separation(plane, capsule.center2);

    if separation1 < separation2 {
        SeparatingAxis {
            normal: plane.normal,
            separation: separation1,
            index_a: 0,
            index_b: 0,
            kind: SeparatingFeature::Invalid,
        }
    } else {
        SeparatingAxis {
            normal: plane.normal,
            separation: separation2,
            index_a: 0,
            index_b: 1,
            kind: SeparatingFeature::Invalid,
        }
    }
}

/// Edge-edge query between a triangle and a capsule (`b3QueryTriangleAndCapsuleEdges`).
fn query_triangle_and_capsule_edges(vertices: &[Vec3; 3], plane: Plane, capsule: &Capsule) -> SeparatingAxis {
    let p1 = capsule.center1;
    let p2 = capsule.center2;
    let capsule_edge = p2 - p1;

    let mut max_normal = Vec3::ZERO;
    let mut max_separation = -FLT_MAX;
    let mut max_index1 = NULL_INDEX;
    let mut max_index2 = NULL_INDEX;
    let squared_tolerance = 0.005 * 0.005;

    let mut edge_index = 2i32;
    let a = dot(capsule_edge, plane.normal);
    let mut v1 = vertices[2];
    for (index, &v2) in vertices.iter().enumerate() {
        let triangle_edge = v2 - v1;
        let side_normal = normalize(cross(triangle_edge, plane.normal));

        let b = dot(capsule_edge, side_normal);
        if a * a + b * b < squared_tolerance * length_squared(capsule_edge) {
            v1 = v2;
            edge_index = index as i32;
            continue;
        }

        let axis = if a * b <= 0.0 {
            let t = b / (b - a);
            lerp(side_normal, plane.normal, t)
        } else {
            let t = b / (a + b);
            lerp(side_normal, -plane.normal, t)
        };

        debug_assert!(length_squared(axis) > 1000.0 * FLT_MIN);
        let axis = normalize(axis);
        let separation = dot(axis, p1 - v1);

        if separation > max_separation {
            max_normal = axis;
            max_separation = separation;
            max_index1 = edge_index;
            max_index2 = 0;
        }

        v1 = v2;
        edge_index = index as i32;
    }

    SeparatingAxis {
        normal: max_normal,
        separation: max_separation,
        index_a: max_index1,
        index_b: max_index2,
        kind: SeparatingFeature::Invalid,
    }
}

/// Builds a triangle-face contact against a capsule (`b3BuildTriangleAndCapsuleFaceContact`).
pub fn build_triangle_and_capsule_face_contact(
    manifold: &mut LocalManifold,
    triangle: &[Vec3; 3],
    plane: Plane,
    capsule: &Capsule,
) {
    debug_assert_eq!(manifold.point_count, 0);

    let mut segment = [
        ClipVertex {
            position: capsule.center1,
            separation: 0.0,
            pair: make_feature_pair(FeatureOwner::ShapeA, 0, FeatureOwner::ShapeA, 0),
        },
        ClipVertex {
            position: capsule.center2,
            separation: 0.0,
            pair: make_feature_pair(FeatureOwner::ShapeA, 1, FeatureOwner::ShapeA, 1),
        },
    ];

    if !clip_segment_to_triangle_face(&mut segment, triangle, plane) {
        return;
    }

    let radius = capsule.radius;
    let distance1 = plane_separation(plane, segment[0].position);
    let distance2 = plane_separation(plane, segment[1].position);

    if distance1 > SPECULATIVE_DISTANCE + radius && distance2 > SPECULATIVE_DISTANCE + radius {
        return;
    }

    let point1 = mul_sub(segment[0].position, 0.5 * (distance1 + radius), plane.normal);
    let point2 = mul_sub(segment[1].position, 0.5 * (distance2 + radius), plane.normal);

    manifold.normal = plane.normal;
    manifold.feature = TriangleFeature::TriangleFace as u8;
    manifold.point_count = 2;

    manifold.points[0].point = point1;
    manifold.points[0].separation = distance1 - radius;
    manifold.points[0].pair = segment[0].pair;

    manifold.points[1].point = point2;
    manifold.points[1].separation = distance2 - radius;
    manifold.points[1].pair = segment[1].pair;
}

/// Builds a triangle-edge contact against a capsule (`b3BuildTriangleAndCapsuleEdgeContact`).
fn build_triangle_and_capsule_edge_contact(
    manifold: &mut LocalManifold,
    triangle: &[Vec3; 3],
    plane: Plane,
    capsule: &Capsule,
    query: SeparatingAxis,
) {
    debug_assert!(0 <= query.index_a && query.index_a < 3);

    let p1 = capsule.center1;
    let p2 = capsule.center2;
    let capsule_edge = p2 - p1;

    let idx_a = query.index_a as usize;
    let v1 = triangle[idx_a];
    let v2 = triangle[(idx_a + 1) % 3];
    let triangle_edge = v2 - v1;

    let side_normal = normalize(cross(triangle_edge, plane.normal));
    let a = dot(capsule_edge, plane.normal);
    let b = dot(capsule_edge, side_normal);

    let squared_tolerance = 0.005 * 0.005;
    if a * a + b * b < squared_tolerance * length_squared(capsule_edge) {
        return;
    }

    let normal = query.normal;
    let result = line_distance(v1, triangle_edge, p1, capsule_edge);

    if result.fraction1 < 0.0 || 1.0 < result.fraction1 || result.fraction2 < 0.0 || 1.0 < result.fraction2 {
        return;
    }

    let point = lerp(result.point1, mul_sub(result.point2, capsule.radius, normal), 0.5);
    let separation = dot(normal, p1 - v1);

    manifold.normal = normal;
    manifold.point_count = 1;

    let edge_features = [
        TriangleFeature::Edge1,
        TriangleFeature::Edge2,
        TriangleFeature::Edge3,
    ];
    manifold.feature = edge_features[idx_a] as u8;

    let pt = &mut manifold.points[0];
    pt.point = point;
    pt.separation = separation - capsule.radius;
    pt.pair = make_feature_pair(
        FeatureOwner::ShapeA,
        idx_a,
        FeatureOwner::ShapeB,
        query.index_b as usize,
    );
}

/// Collides a triangle against a capsule (`b3CollideTriangleAndCapsule`).
pub fn collide_triangle_and_capsule(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle_a: &[Vec3; 3],
    capsule_b: &Capsule,
    cache: &mut SimplexCache,
) {
    manifold.point_count = 0;
    if capacity < 2 {
        return;
    }

    let (v1, v2, v3) = (triangle_a[0], triangle_a[1], triangle_a[2]);
    let plane = make_plane_from_points(v1, v2, v3);
    let capsule_center = lerp(capsule_b.center1, capsule_b.center2, 0.5);

    let offset = plane_separation(plane, capsule_center);
    if offset < 0.0 {
        // Cull back side collision.
        return;
    }

    let capsule_pts = [capsule_b.center1, capsule_b.center2];
    let distance_input = DistanceInput {
        proxy_a: ShapeProxy::new(triangle_a, 0.0),
        proxy_b: ShapeProxy::new(&capsule_pts, 0.0),
        transform: Transform::IDENTITY,
        use_radii: false,
    };

    let distance_output = shape_distance(&distance_input, cache, None);
    let radius = capsule_b.radius;
    if distance_output.distance > radius + SPECULATIVE_DISTANCE {
        return;
    }

    if distance_output.distance > 100.0 * FLT_EPSILON {
        // Shallow penetration.
        let delta = normalize(distance_output.point_b - distance_output.point_a);

        const TOLERANCE: f32 = 0.2;
        let cos_angle = abs_f(dot(plane.normal, delta));
        if cos_angle > TOLERANCE {
            let mut segment = [
                ClipVertex {
                    position: capsule_b.center1,
                    separation: 0.0,
                    pair: make_feature_pair(FeatureOwner::ShapeA, 0, FeatureOwner::ShapeA, 0),
                },
                ClipVertex {
                    position: capsule_b.center2,
                    separation: 0.0,
                    pair: make_feature_pair(FeatureOwner::ShapeA, 1, FeatureOwner::ShapeA, 1),
                },
            ];

            if clip_segment_to_triangle_face(&mut segment, triangle_a, plane) {
                let distance1 = plane_separation(plane, segment[0].position);
                let distance2 = plane_separation(plane, segment[1].position);

                let normal = plane.normal;
                let point1 = mul_sub(segment[0].position, 0.5 * (radius + distance1), normal);
                let point2 = mul_sub(segment[1].position, 0.5 * (radius + distance2), normal);

                manifold.normal = normal;
                manifold.feature = TriangleFeature::TriangleFace as u8;
                manifold.point_count = 2;

                manifold.points[0].point = point1;
                manifold.points[0].separation = distance1 - radius;
                manifold.points[0].pair = segment[0].pair;

                manifold.points[1].point = point2;
                manifold.points[1].separation = distance2 - radius;
                manifold.points[1].pair = segment[1].pair;
                return;
            }
        }

        let point = lerp(
            distance_output.point_a,
            mul_sub(distance_output.point_b, radius, delta),
            0.5,
        );

        manifold.normal = delta;
        manifold.point_count = 1;
        manifold.feature = get_triangle_feature(cache) as u8;

        manifold.points[0].point = point;
        manifold.points[0].separation = distance_output.distance - radius;
        manifold.points[0].pair = FeaturePair::SINGLE;
        return;
    }

    // Deep penetration.
    let face_query = query_triangle_face_and_capsule(plane, capsule_b);
    if face_query.separation > radius {
        return;
    }

    let edge_query = query_triangle_and_capsule_edges(triangle_a, plane, capsule_b);
    if edge_query.separation > radius {
        return;
    }

    let mut face_separation = face_query.separation - radius;
    build_triangle_and_capsule_face_contact(manifold, triangle_a, plane, capsule_b);
    debug_assert!(manifold.point_count == 0 || manifold.point_count == 2);
    if manifold.point_count == 2 {
        face_separation = min_f(manifold.points[0].separation, manifold.points[1].separation);
    }

    if edge_query.index_a == NULL_INDEX {
        return;
    }

    let edge_separation = edge_query.separation - radius;
    if manifold.point_count == 0 || edge_separation > face_separation + LINEAR_SLOP {
        build_triangle_and_capsule_edge_contact(manifold, triangle_a, plane, capsule_b, edge_query);
    }
}

/// Triangle vertex farthest along `direction` (`b3GetTriangleSupport`).
#[inline]
fn get_triangle_support(points: &[Vec3; 3], direction: Vec3) -> usize {
    let mut index = 0usize;
    let mut best = dot(points[0], direction);

    let d1 = dot(points[1], direction);
    if d1 > best {
        best = d1;
        index = 1;
    }

    let d2 = dot(points[2], direction);
    if d2 > best {
        return 2;
    }

    index
}

/// Hull vertex farthest along `direction` (`b3FindHullSupportVertex`).
#[inline]
fn find_hull_support_vertex(hull: &Hull, direction: Vec3) -> usize {
    let mut best_index = 0usize;
    let mut best_dot = -FLT_MAX;
    for (index, &point) in hull.points.iter().enumerate() {
        let d = direction.x * point.x + direction.y * point.y + direction.z * point.z;
        if d > best_dot {
            best_dot = d;
            best_index = index;
        }
    }
    best_index
}

/// SAT query along the triangle face normal (`b3QueryTriangleFace`).
fn query_triangle_face(triangle: &TriangleData, hull: &Hull) -> SeparatingAxis {
    let plane = triangle.plane;
    let vertex_index = find_hull_support_vertex(hull, -plane.normal);
    let support = hull.points[vertex_index];
    let separation = plane_separation(plane, support);

    SeparatingAxis {
        normal: plane.normal,
        separation,
        index_a: 0,
        index_b: vertex_index as i32,
        kind: SeparatingFeature::FaceAxisA,
    }
}

/// SAT query across all hull face normals (`b3QueryHullFace`).
fn query_hull_face(triangle: &TriangleData, hull: &Hull) -> SeparatingAxis {
    let triangle_points = [triangle.v1, triangle.v2, triangle.v3];

    let mut max_normal = Vec3::ZERO;
    let mut max_face_separation = f32::NEG_INFINITY;
    let mut max_face_index = NULL_INDEX;
    let mut max_vertex_index = NULL_INDEX;

    for (face_index, &plane) in hull.planes.iter().enumerate() {
        let vertex_index = get_triangle_support(&triangle_points, -plane.normal);
        let support = triangle_points[vertex_index];
        let separation = plane_separation(plane, support);
        if separation > max_face_separation {
            max_normal = plane.normal;
            max_face_separation = separation;
            max_face_index = face_index as i32;
            max_vertex_index = vertex_index as i32;
        }
    }

    SeparatingAxis {
        normal: -max_normal,
        separation: max_face_separation,
        index_a: max_vertex_index,
        index_b: max_face_index,
        kind: SeparatingFeature::FaceAxisB,
    }
}

/// SAT query across triangle edge vs hull edge pairs (`b3QueryTriangleAndHullEdges`).
fn query_triangle_and_hull_edges(triangle: &TriangleData, hull: &Hull) -> SeparatingAxis {
    let mut result = SeparatingAxis {
        normal: Vec3::ZERO,
        separation: f32::NEG_INFINITY,
        index_a: NULL_INDEX,
        index_b: NULL_INDEX,
        kind: SeparatingFeature::EdgePairAxis,
    };

    let triangle_points = [triangle.v1, triangle.v2, triangle.v3];
    let triangle_edges = [triangle.e1, triangle.e2, triangle.e3];
    let tri_normal = triangle.plane.normal;

    let hull_edges = &hull.edges;
    let hull_points = &hull.points;
    let hull_planes = &hull.planes;
    let edge_count = hull_edges.len();
    let squared_tolerance = 0.005 * 0.005;

    let mut i = 0usize;
    let tri_edge_tols = [
        squared_tolerance * length_squared(triangle_edges[0]),
        squared_tolerance * length_squared(triangle_edges[1]),
        squared_tolerance * length_squared(triangle_edges[2]),
    ];
    while i < edge_count {
        let edge = hull_edges[i];
        let twin = hull_edges[i + 1];
        debug_assert_eq!(edge.twin as usize, i + 1);
        debug_assert_eq!(twin.twin as usize, i);

        let hull_point = hull_points[edge.origin as usize];
        let hull_edge = hull_points[twin.origin as usize] - hull_point;

        let hull_normal1 = hull_planes[edge.face as usize].normal;
        let hull_normal2 = hull_planes[twin.face as usize].normal;

        let bcd = dot(tri_normal, hull_edge);

        for j in 0..3 {
            let tri_edge = triangle_edges[j];

            let cab = dot(hull_normal1, tri_edge);
            let dab = dot(hull_normal2, tri_edge);
            if cab * dab >= 0.0 || cab * bcd <= 0.0 {
                continue;
            }

            if max_f(cab * cab, dab * dab) < tri_edge_tols[j] {
                continue;
            }

            let t = cab / (cab - dab);
            let axis = lerp(hull_normal1, hull_normal2, t);
            debug_assert!(length_squared(axis) > 1000.0 * FLT_MIN);
            let axis = normalize(axis);
            let separation = dot(axis, triangle_points[j] - hull_point);

            if separation > result.separation {
                result.normal = -axis;
                result.separation = separation;
                result.index_a = j as i32;
                result.index_b = i as i32;
            }
        }

        i += 2;
    }

    result
}

/// Maximum full edges on a convex hull (`MAX_HULL_HALF_EDGES / 2`).
const MAX_HULL_FULL_EDGES: usize = MAX_HULL_HALF_EDGES / 2;
/// Padded vertex SoA length for wide SIMD loads.
const HULL_NV: usize = MAX_HULL_VERTICES + MAX_SIMD_WIDTH;
/// Padded face SoA length for wide SIMD loads.
const HULL_NF: usize = MAX_HULL_FACES + MAX_SIMD_WIDTH;
/// Padded full-edge SoA length for wide SIMD loads.
const HULL_NE: usize = MAX_HULL_FULL_EDGES + MAX_SIMD_WIDTH;

#[inline(always)]
fn splat_v3<W: SimdWide>(v: Vec3) -> Vec3W<W> {
    Vec3W {
        x: W::splat(v.x),
        y: W::splat(v.y),
        z: W::splat(v.z),
    }
}

#[inline(always)]
fn load_v3<W: SimdWide>(x: &[f32], y: &[f32], z: &[f32], offset: usize) -> Vec3W<W> {
    Vec3W {
        x: W::load(&x[offset..]),
        y: W::load(&y[offset..]),
        z: W::load(&z[offset..]),
    }
}

/// Reusable per-hull SoA geometry and lazy clip-plane / incident-edge caches for colliding one
/// convex hull against a batch of mesh or height-field triangles.
///
/// Built once per hull-mesh contact inside thread-local scratch so repeated triangles do not
/// recompute hull face side clip planes or normalized vertex-fan edges, and SAT queries run on
/// bit-exact wide SIMD lanes.
pub(crate) struct HullTriCache {
    wide_verts: usize,
    face_count: usize,
    wide_faces: usize,
    full_edge_count: usize,
    wide_edges: usize,
    edges_ready: bool,
    face_clip_valid: u128,
    vertex_inc_valid: u128,
    vx: [f32; HULL_NV],
    vy: [f32; HULL_NV],
    vz: [f32; HULL_NV],
    nx: [f32; HULL_NF],
    ny: [f32; HULL_NF],
    nz: [f32; HULL_NF],
    offset: [f32; HULL_NF],
    e_n1_x: [f32; HULL_NE],
    e_n1_y: [f32; HULL_NE],
    e_n1_z: [f32; HULL_NE],
    e_n2_x: [f32; HULL_NE],
    e_n2_y: [f32; HULL_NE],
    e_n2_z: [f32; HULL_NE],
    e_dx: [f32; HULL_NE],
    e_dy: [f32; HULL_NE],
    e_dz: [f32; HULL_NE],
    edge_clip_planes: [Plane; MAX_HULL_HALF_EDGES],
    edge_unit_dirs: [Vec3; MAX_HULL_HALF_EDGES],
}

impl Default for HullTriCache {
    fn default() -> Self {
        Self {
            wide_verts: 0,
            face_count: 0,
            wide_faces: 0,
            full_edge_count: 0,
            wide_edges: 0,
            edges_ready: false,
            face_clip_valid: 0,
            vertex_inc_valid: 0,
            vx: [0.0; HULL_NV],
            vy: [0.0; HULL_NV],
            vz: [0.0; HULL_NV],
            nx: [0.0; HULL_NF],
            ny: [0.0; HULL_NF],
            nz: [0.0; HULL_NF],
            offset: [0.0; HULL_NF],
            e_n1_x: [0.0; HULL_NE],
            e_n1_y: [0.0; HULL_NE],
            e_n1_z: [0.0; HULL_NE],
            e_n2_x: [0.0; HULL_NE],
            e_n2_y: [0.0; HULL_NE],
            e_n2_z: [0.0; HULL_NE],
            e_dx: [0.0; HULL_NE],
            e_dy: [0.0; HULL_NE],
            e_dz: [0.0; HULL_NE],
            edge_clip_planes: [Plane {
                normal: Vec3::ZERO,
                offset: 0.0,
            }; MAX_HULL_HALF_EDGES],
            edge_unit_dirs: [Vec3::ZERO; MAX_HULL_HALF_EDGES],
        }
    }
}

impl HullTriCache {
    /// Packs `hull`'s vertices and face planes for `lanes`-wide SIMD queries and clears lazy
    /// face/vertex/edge caches. Returns `false` if `hull` exceeds the fixed hull bounds.
    pub(crate) fn prepare(&mut self, hull: &Hull, lanes: usize) -> bool {
        let vc = hull.points.len();
        let fc = hull.planes.len();
        let hec = hull.edges.len();
        if vc == 0
            || fc == 0
            || vc > MAX_HULL_VERTICES
            || fc > MAX_HULL_FACES
            || hec > MAX_HULL_HALF_EDGES
            || (hec & 1) != 0
        {
            return false;
        }
        let wide_verts = (vc + lanes - 1) & !(lanes - 1);
        let wide_faces = (fc + lanes - 1) & !(lanes - 1);
        let ec = hec >> 1;
        let wide_edges = (ec + lanes - 1) & !(lanes - 1);

        for (i, &p) in hull.points.iter().enumerate() {
            self.vx[i] = p.x;
            self.vy[i] = p.y;
            self.vz[i] = p.z;
        }
        let p0 = hull.points[0];
        for i in vc..wide_verts {
            self.vx[i] = p0.x;
            self.vy[i] = p0.y;
            self.vz[i] = p0.z;
        }

        for (i, &pl) in hull.planes.iter().enumerate() {
            self.nx[i] = pl.normal.x;
            self.ny[i] = pl.normal.y;
            self.nz[i] = pl.normal.z;
            self.offset[i] = pl.offset;
        }
        let pl0 = hull.planes[0];
        for i in fc..wide_faces {
            self.nx[i] = pl0.normal.x;
            self.ny[i] = pl0.normal.y;
            self.nz[i] = pl0.normal.z;
            self.offset[i] = pl0.offset;
        }

        self.wide_verts = wide_verts;
        self.face_count = fc;
        self.wide_faces = wide_faces;
        self.full_edge_count = ec;
        self.wide_edges = wide_edges;
        self.edges_ready = false;
        self.face_clip_valid = 0;
        self.vertex_inc_valid = 0;
        true
    }

    fn ensure_edges(&mut self, hull: &Hull) {
        if self.edges_ready {
            return;
        }
        let hull_edges = &hull.edges;
        let hull_points = &hull.points;
        let hull_planes = &hull.planes;
        for k in 0..self.full_edge_count {
            let i = k << 1;
            let edge = hull_edges[i];
            let twin = hull_edges[i + 1];
            let p = hull_points[edge.origin as usize];
            let d = hull_points[twin.origin as usize] - p;
            let n1 = hull_planes[edge.face as usize].normal;
            let n2 = hull_planes[twin.face as usize].normal;
            self.e_n1_x[k] = n1.x;
            self.e_n1_y[k] = n1.y;
            self.e_n1_z[k] = n1.z;
            self.e_n2_x[k] = n2.x;
            self.e_n2_y[k] = n2.y;
            self.e_n2_z[k] = n2.z;
            self.e_dx[k] = d.x;
            self.e_dy[k] = d.y;
            self.e_dz[k] = d.z;
        }
        for k in self.full_edge_count..self.wide_edges {
            self.e_n1_x[k] = 0.0;
            self.e_n1_y[k] = 0.0;
            self.e_n1_z[k] = 0.0;
            self.e_n2_x[k] = 0.0;
            self.e_n2_y[k] = 0.0;
            self.e_n2_z[k] = 0.0;
            self.e_dx[k] = 0.0;
            self.e_dy[k] = 0.0;
            self.e_dz[k] = 0.0;
        }
        self.edges_ready = true;
    }

    fn ensure_face_clip_planes(&mut self, hull: &Hull, face_index: usize) {
        let bit = 1u128 << face_index;
        if self.face_clip_valid & bit != 0 {
            return;
        }
        let ref_plane = hull.planes[face_index];
        let first = hull.faces[face_index].edge as usize;
        let mut edge_index = first;
        loop {
            let edge = hull.edges[edge_index];
            let next_edge_index = edge.next as usize;
            let next = hull.edges[next_edge_index];
            let vertex1 = hull.points[edge.origin as usize];
            let vertex2 = hull.points[next.origin as usize];
            let tangent = normalize(vertex2 - vertex1);
            let binormal = cross(tangent, ref_plane.normal);
            self.edge_clip_planes[edge_index] = make_plane_from_normal_and_point(binormal, vertex1);
            edge_index = next_edge_index;
            if edge_index == first {
                break;
            }
        }
        self.face_clip_valid |= bit;
    }

    fn find_incident_face_cached(&mut self, hull: &Hull, ref_normal: Vec3, vertex_index: usize) -> usize {
        debug_assert!(vertex_index < hull.vertex_count());
        let edges = &hull.edges;
        let planes = &hull.planes;
        let first = hull.vertices[vertex_index].edge as usize;

        let bit = 1u128 << vertex_index;
        if self.vertex_inc_valid & bit == 0 {
            let points = &hull.points;
            let edge_origin = points[edges[first].origin as usize];
            let mut edge_index = first;
            loop {
                let twin = edges[edges[edge_index].twin as usize];
                let twin_origin = points[twin.origin as usize];
                self.edge_unit_dirs[edge_index] = normalize(twin_origin - edge_origin);
                edge_index = twin.next as usize;
                if edge_index == first {
                    break;
                }
            }
            self.vertex_inc_valid |= bit;
        }

        let mut min_edge_index = usize::MAX;
        let mut min_edge_projection = FLT_MAX;
        let mut edge_index = first;
        loop {
            let axis = self.edge_unit_dirs[edge_index];
            let edge_projection = abs_f(dot(axis, ref_normal));
            if edge_projection < min_edge_projection {
                min_edge_index = edge_index;
                min_edge_projection = edge_projection;
            }
            let twin = edges[edges[edge_index].twin as usize];
            edge_index = twin.next as usize;
            if edge_index == first {
                break;
            }
        }

        let min_edge = edges[min_edge_index];
        let min_face_index1 = min_edge.face as usize;
        let min_plane1 = planes[min_face_index1];
        let min_face_index2 = edges[min_edge.twin as usize].face as usize;
        let min_plane2 = planes[min_face_index2];
        if dot(min_plane1.normal, ref_normal) < dot(min_plane2.normal, ref_normal) {
            min_face_index1
        } else {
            min_face_index2
        }
    }

    /// Bit-exact wide SIMD support vertex search, matching [`find_hull_support_vertex`] including
    /// full 23-bit mantissa precision and lowest-index tie-breaking.
    #[inline(always)]
    fn find_support_vertex_wide<W: SimdWide>(&self, direction: Vec3) -> usize {
        let dir_w = splat_v3::<W>(direction);
        let lanes = W::LANES;

        if self.wide_verts == lanes {
            let d = dir_w.dot(load_v3::<W>(&self.vx, &self.vy, &self.vz, 0));
            let best = W::hmax(d);
            if best > -FLT_MAX {
                let bits = W::mask_bits(W::eq(d, W::splat(best)));
                if bits != 0 {
                    return bits.trailing_zeros() as usize;
                }
            }
            return 0;
        }

        if self.wide_verts == 2 * lanes {
            let d0 = dir_w.dot(load_v3::<W>(&self.vx, &self.vy, &self.vz, 0));
            let d1 = dir_w.dot(load_v3::<W>(&self.vx, &self.vy, &self.vz, lanes));
            let best = W::hmax(W::max(d0, d1));
            if best > -FLT_MAX {
                let best_w = W::splat(best);
                let b0 = W::mask_bits(W::eq(d0, best_w));
                if b0 != 0 {
                    return b0.trailing_zeros() as usize;
                }
                let b1 = W::mask_bits(W::eq(d1, best_w));
                if b1 != 0 {
                    return lanes + b1.trailing_zeros() as usize;
                }
            }
            return 0;
        }

        let mut best_dot = -FLT_MAX;
        let mut best_index = 0usize;
        let mut i = 0;
        while i < self.wide_verts {
            let d = dir_w.dot(load_v3::<W>(&self.vx, &self.vy, &self.vz, i));
            let chunk_max = W::hmax(d);
            if chunk_max > best_dot {
                let bits = W::mask_bits(W::eq(d, W::splat(chunk_max)));
                if bits != 0 {
                    best_dot = chunk_max;
                    best_index = i + bits.trailing_zeros() as usize;
                }
            }
            i += lanes;
        }
        best_index
    }

    #[inline(always)]
    fn query_triangle_face_wide<W: SimdWide>(&self, triangle: &TriangleData, hull: &Hull) -> SeparatingAxis {
        let plane = triangle.plane;
        let vertex_index = self.find_support_vertex_wide::<W>(-plane.normal);
        let support = hull.points[vertex_index];
        let separation = plane_separation(plane, support);

        SeparatingAxis {
            normal: plane.normal,
            separation,
            index_a: 0,
            index_b: vertex_index as i32,
            kind: SeparatingFeature::FaceAxisA,
        }
    }

    /// Bit-exact wide SIMD hull-face SAT query, matching [`query_hull_face`] including tie-breaking
    /// and signed-zero bits on the winning separation.
    #[inline(always)]
    fn query_hull_face_wide<W: SimdWide>(&self, triangle: &TriangleData, hull: &Hull) -> SeparatingAxis {
        let triangle_points = [triangle.v1, triangle.v2, triangle.v3];
        let v1_w = splat_v3::<W>(triangle.v1);
        let v2_w = splat_v3::<W>(triangle.v2);
        let v3_w = splat_v3::<W>(triangle.v3);

        let mut max_normal = Vec3::ZERO;
        let mut max_face_separation = f32::NEG_INFINITY;
        let mut max_face_index = NULL_INDEX;
        let mut max_vertex_index = NULL_INDEX;

        let mut i = 0;
        while i < self.wide_faces {
            let n = load_v3::<W>(&self.nx, &self.ny, &self.nz, i);
            let off = W::load(&self.offset[i..]);
            let neg_n = Vec3W {
                x: W::neg(n.x),
                y: W::neg(n.y),
                z: W::neg(n.z),
            };

            let d0 = v1_w.dot(neg_n);
            let d1 = v2_w.dot(neg_n);
            let d2 = v3_w.dot(neg_n);

            let m1 = W::gt(d1, d0);
            let best_d = W::blend(d0, d1, m1);
            let mut sx = W::blend(v1_w.x, v2_w.x, m1);
            let mut sy = W::blend(v1_w.y, v2_w.y, m1);
            let mut sz = W::blend(v1_w.z, v2_w.z, m1);

            let m2 = W::gt(d2, best_d);
            sx = W::blend(sx, v3_w.x, m2);
            sy = W::blend(sy, v3_w.y, m2);
            sz = W::blend(sz, v3_w.z, m2);

            let sep = W::sub(n.dot(Vec3W { x: sx, y: sy, z: sz }), off);
            let chunk_max = W::hmax(sep);
            if chunk_max > max_face_separation {
                let bits = W::mask_bits(W::eq(sep, W::splat(chunk_max)));
                if bits != 0 {
                    let lane = bits.trailing_zeros() as usize;
                    let face_idx = i + lane;
                    debug_assert!(face_idx < self.face_count);
                    let m2_bits = W::mask_bits(m2);
                    let m1_bits = W::mask_bits(m1);
                    let vert_idx = if (m2_bits >> lane) & 1 != 0 {
                        2
                    } else if (m1_bits >> lane) & 1 != 0 {
                        1
                    } else {
                        0
                    };
                    let plane = hull.planes[face_idx];
                    // Recompute exact scalar separation on the single winning face so signed-zero
                    // bits match `query_hull_face`.
                    max_face_separation = plane_separation(plane, triangle_points[vert_idx]);
                    max_normal = plane.normal;
                    max_face_index = face_idx as i32;
                    max_vertex_index = vert_idx as i32;
                }
            }
            i += W::LANES;
        }

        SeparatingAxis {
            normal: -max_normal,
            separation: max_face_separation,
            index_a: max_vertex_index,
            index_b: max_face_index,
            kind: SeparatingFeature::FaceAxisB,
        }
    }

    /// Bit-exact wide SIMD triangle-edge vs hull-edge SAT query, matching
    /// [`query_triangle_and_hull_edges`] in exact `(i, j)` evaluation order.
    #[inline(always)]
    fn query_triangle_and_hull_edges_wide<W: SimdWide>(
        &mut self,
        triangle: &TriangleData,
        hull: &Hull,
    ) -> SeparatingAxis {
        self.ensure_edges(hull);

        let mut result = SeparatingAxis {
            normal: Vec3::ZERO,
            separation: f32::NEG_INFINITY,
            index_a: NULL_INDEX,
            index_b: NULL_INDEX,
            kind: SeparatingFeature::EdgePairAxis,
        };

        let triangle_points = [triangle.v1, triangle.v2, triangle.v3];
        let squared_tolerance = 0.005 * 0.005;
        let tri_edge_tols = [
            squared_tolerance * length_squared(triangle.e1),
            squared_tolerance * length_squared(triangle.e2),
            squared_tolerance * length_squared(triangle.e3),
        ];

        let tri_normal_w = splat_v3::<W>(triangle.plane.normal);
        let e0_w = splat_v3::<W>(triangle.e1);
        let e1_w = splat_v3::<W>(triangle.e2);
        let e2_w = splat_v3::<W>(triangle.e3);
        let zero = W::zero();
        let hull_edges = &hull.edges;
        let hull_points = &hull.points;
        let hull_planes = &hull.planes;

        let mut k = 0;
        while k < self.wide_edges {
            let n1 = load_v3::<W>(&self.e_n1_x, &self.e_n1_y, &self.e_n1_z, k);
            let n2 = load_v3::<W>(&self.e_n2_x, &self.e_n2_y, &self.e_n2_z, k);
            let d = load_v3::<W>(&self.e_dx, &self.e_dy, &self.e_dz, k);

            let bcd = tri_normal_w.dot(d);

            let cab0 = n1.dot(e0_w);
            let dab0 = n2.dot(e0_w);
            let m0 = W::and(W::lt(W::mul(cab0, dab0), zero), W::gt(W::mul(cab0, bcd), zero));

            let cab1 = n1.dot(e1_w);
            let dab1 = n2.dot(e1_w);
            let m1 = W::and(W::lt(W::mul(cab1, dab1), zero), W::gt(W::mul(cab1, bcd), zero));

            let cab2 = n1.dot(e2_w);
            let dab2 = n2.dot(e2_w);
            let m2 = W::and(W::lt(W::mul(cab2, dab2), zero), W::gt(W::mul(cab2, bcd), zero));

            let any_bits = W::mask_bits(W::or(m0, W::or(m1, m2)));
            if any_bits == 0 {
                k += W::LANES;
                continue;
            }

            let b = [W::mask_bits(m0), W::mask_bits(m1), W::mask_bits(m2)];
            let mut cab_arr = [[0.0f32; MAX_SIMD_WIDTH]; 3];
            let mut dab_arr = [[0.0f32; MAX_SIMD_WIDTH]; 3];
            if b[0] != 0 {
                W::store(&mut cab_arr[0], cab0);
                W::store(&mut dab_arr[0], dab0);
            }
            if b[1] != 0 {
                W::store(&mut cab_arr[1], cab1);
                W::store(&mut dab_arr[1], dab1);
            }
            if b[2] != 0 {
                W::store(&mut cab_arr[2], cab2);
                W::store(&mut dab_arr[2], dab2);
            }

            let mut bits = any_bits;
            while bits != 0 {
                let lane = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let full_edge = k + lane;
                if full_edge >= self.full_edge_count {
                    break;
                }
                let i = full_edge << 1;
                let edge = hull_edges[i];
                let twin = hull_edges[i + 1];
                let hull_point = hull_points[edge.origin as usize];
                let hull_normal1 = hull_planes[edge.face as usize].normal;
                let hull_normal2 = hull_planes[twin.face as usize].normal;

                for j in 0..3 {
                    if (b[j] >> lane) & 1 == 0 {
                        continue;
                    }
                    let cab = cab_arr[j][lane];
                    let dab = dab_arr[j][lane];
                    if max_f(cab * cab, dab * dab) < tri_edge_tols[j] {
                        continue;
                    }
                    let t = cab / (cab - dab);
                    let axis = lerp(hull_normal1, hull_normal2, t);
                    debug_assert!(length_squared(axis) > 1000.0 * FLT_MIN);
                    let axis = normalize(axis);
                    let separation = dot(axis, triangle_points[j] - hull_point);

                    if separation > result.separation {
                        result.normal = -axis;
                        result.separation = separation;
                        result.index_a = j as i32;
                        result.index_b = i as i32;
                    }
                }
            }

            k += W::LANES;
        }

        result
    }
}

/// The two clip polygons of a face contact. They are large and only the written prefix is read, so
/// a caller that tests many triangles keeps one pair instead of clearing a new pair each time.
pub(crate) struct ClipBuffers {
    front: [ClipVertex; 2 * MAX_CLIP_POINTS],
    back: [ClipVertex; 2 * MAX_CLIP_POINTS],
}

impl Default for ClipBuffers {
    fn default() -> Self {
        Self {
            front: [ClipVertex::default(); 2 * MAX_CLIP_POINTS],
            back: [ClipVertex::default(); 2 * MAX_CLIP_POINTS],
        }
    }
}

/// Clips the triangle against a reference hull face (`b3CollideHullFace`).
#[allow(clippy::too_many_arguments)]
fn collide_hull_face(
    manifold: &mut LocalManifold,
    point_capacity: usize,
    triangle: &TriangleData,
    hull: &Hull,
    query: SeparatingAxis,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) -> f32 {
    debug_assert_eq!(query.kind, SeparatingFeature::FaceAxisB);
    debug_assert!(0 <= query.index_a && query.index_a < 3);
    debug_assert!(0 <= query.index_b && (query.index_b as usize) < hull.faces.len());

    manifold.point_count = 0;

    let ref_face_index = query.index_b as usize;
    let ref_plane = hull.planes[ref_face_index];

    // Each edge of the hull face can add a point to the triangle's three.
    let ClipBuffers {
        front: buffer1,
        back: buffer2,
    } = clip;

    buffer1[0] = ClipVertex {
        position: triangle.v1,
        separation: plane_separation(ref_plane, triangle.v1),
        pair: make_feature_pair(FeatureOwner::ShapeB, 2, FeatureOwner::ShapeB, 0),
    };
    buffer1[1] = ClipVertex {
        position: triangle.v2,
        separation: plane_separation(ref_plane, triangle.v2),
        pair: make_feature_pair(FeatureOwner::ShapeB, 0, FeatureOwner::ShapeB, 1),
    };
    buffer1[2] = ClipVertex {
        position: triangle.v3,
        separation: plane_separation(ref_plane, triangle.v3),
        pair: make_feature_pair(FeatureOwner::ShapeB, 1, FeatureOwner::ShapeB, 2),
    };
    let mut point_count = 3usize;
    let mut input_is_buf1 = true;

    let face_first_edge = hull.faces[ref_face_index].edge as usize;
    let mut edge_index = face_first_edge;

    loop {
        let edge = hull.edges[edge_index];
        let next_edge_index = edge.next as usize;
        let next = hull.edges[next_edge_index];
        let vertex1 = hull.points[edge.origin as usize];
        let vertex2 = hull.points[next.origin as usize];
        let tangent = normalize(vertex2 - vertex1);
        let binormal = cross(tangent, ref_plane.normal);
        let clip_plane = make_plane_from_normal_and_point(binormal, vertex1);

        point_count = if input_is_buf1 {
            clip_polygon(
                buffer2,
                &buffer1[..point_count],
                clip_plane,
                edge_index,
                ref_plane,
            )
        } else {
            clip_polygon(
                buffer1,
                &buffer2[..point_count],
                clip_plane,
                edge_index,
                ref_plane,
            )
        };
        debug_assert!(point_count <= 2 * MAX_CLIP_POINTS);

        if point_count < 3 {
            *cache = SatCache::default();
            return query.separation;
        }

        input_is_buf1 = !input_is_buf1;
        edge_index = next_edge_index;
        if edge_index == face_first_edge {
            break;
        }
    }

    let input = if input_is_buf1 { &*buffer1 } else { &*buffer2 };
    let cap = point_capacity.min(MAX_LOCAL_POINTS);
    let point_count = point_count.min(cap);
    let mut min_separation = FLT_MAX;
    let mut final_point_count = 0usize;

    for clip_point in &input[..point_count] {
        min_separation = min_f(min_separation, clip_point.separation);

        if !enable_speculative && clip_point.separation > MESH_REST_OFFSET {
            continue;
        }

        let point = mul_sub(clip_point.position, clip_point.separation, ref_plane.normal);
        let pt = &mut manifold.points[final_point_count];
        pt.point = point;
        pt.separation = clip_point.separation;
        pt.pair = flip_pair(clip_point.pair);
        final_point_count += 1;
    }

    let speculative_distance = if enable_speculative {
        SPECULATIVE_DISTANCE
    } else {
        MESH_REST_OFFSET
    };
    if min_separation > speculative_distance {
        manifold.point_count = 0;
        *cache = SatCache::default();
        return min_separation;
    }

    manifold.point_count = final_point_count;
    manifold.normal = -ref_plane.normal;
    manifold.feature = TriangleFeature::HullFace as u8;

    cache.separation = min_separation;
    cache.kind = SeparatingFeature::FaceAxisB as u8;
    cache.index_a = query.index_a as u8;
    cache.index_b = query.index_b as u8;
    min_separation
}

/// Clips the incident hull face against the reference triangle (`b3CollideTriangleFace`).
#[allow(clippy::too_many_arguments)]
fn collide_triangle_face(
    manifold: &mut LocalManifold,
    point_capacity: usize,
    triangle: &TriangleData,
    hull: &Hull,
    query: SeparatingAxis,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) -> f32 {
    debug_assert_eq!(query.kind, SeparatingFeature::FaceAxisA);
    debug_assert_eq!(query.index_a, 0);
    debug_assert!(0 <= query.index_b && (query.index_b as usize) < hull.vertices.len());
    debug_assert_eq!(manifold.point_count, 0);

    let ref_plane = triangle.plane;
    let inc_face = find_incident_face(hull, ref_plane.normal, query.index_b as usize);

    let ClipBuffers {
        front: buffer1,
        back: buffer2,
    } = clip;
    let mut point_count = 0usize;

    let face_first_edge = hull.faces[inc_face].edge as usize;
    let mut hull_edge_index = face_first_edge;

    loop {
        let edge = hull.edges[hull_edge_index];
        let next_edge_index = edge.next as usize;
        let next = hull.edges[next_edge_index];

        let hull_point = hull.points[next.origin as usize];
        buffer1[point_count] = ClipVertex {
            position: hull_point,
            separation: plane_separation(ref_plane, hull_point),
            pair: make_feature_pair(
                FeatureOwner::ShapeB,
                hull_edge_index,
                FeatureOwner::ShapeB,
                next_edge_index,
            ),
        };
        point_count += 1;
        hull_edge_index = next_edge_index;
        if hull_edge_index == face_first_edge || point_count >= 2 * MAX_CLIP_POINTS {
            break;
        }
    }

    debug_assert!(point_count >= 3);

    let triangle_points = [triangle.v1, triangle.v2, triangle.v3];
    let triangle_edges = [triangle.e1, triangle.e2, triangle.e3];
    let mut input_is_buf1 = true;

    for i in 0..3 {
        if point_count < 3 {
            break;
        }
        let side_normal = normalize(cross(triangle_edges[i], ref_plane.normal));
        let clip_plane = make_plane_from_normal_and_point(side_normal, triangle_points[i]);

        point_count = if input_is_buf1 {
            clip_polygon(buffer2, &buffer1[..point_count], clip_plane, i, ref_plane)
        } else {
            clip_polygon(buffer1, &buffer2[..point_count], clip_plane, i, ref_plane)
        };
        debug_assert!(point_count <= 2 * MAX_CLIP_POINTS);
        input_is_buf1 = !input_is_buf1;
    }

    if point_count == 0 {
        *cache = SatCache::default();
        return FLT_MAX;
    }

    let input = if input_is_buf1 { &*buffer1 } else { &*buffer2 };
    let cap = point_capacity.min(MAX_LOCAL_POINTS);
    let point_count = point_count.min(cap);

    let mut min_separation = FLT_MAX;
    let mut final_point_count = 0usize;

    for clip_point in &input[..point_count] {
        min_separation = min_f(min_separation, clip_point.separation);

        if !enable_speculative && clip_point.separation > MESH_REST_OFFSET {
            continue;
        }

        let pt = &mut manifold.points[final_point_count];
        pt.point = clip_point.position;
        pt.separation = clip_point.separation;
        pt.pair = clip_point.pair;
        final_point_count += 1;
    }

    let speculative_distance = if enable_speculative {
        SPECULATIVE_DISTANCE
    } else {
        MESH_REST_OFFSET
    };
    if min_separation >= speculative_distance {
        *cache = SatCache::default();
        return min_separation;
    }

    manifold.point_count = final_point_count;
    manifold.normal = ref_plane.normal;
    manifold.feature = TriangleFeature::TriangleFace as u8;

    cache.separation = min_separation;
    cache.kind = SeparatingFeature::FaceAxisA as u8;
    cache.index_a = query.index_a as u8;
    cache.index_b = query.index_b as u8;
    min_separation
}

/// Generates a single-point edge-edge contact between a triangle edge and a hull edge
/// (`b3CollideTriangleAndHullEdges`).
fn collide_triangle_and_hull_edges(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle_point: Vec3,
    triangle_edge: Vec3,
    hull: &Hull,
    query: SeparatingAxis,
    cache: &mut SatCache,
) {
    debug_assert_eq!(query.kind, SeparatingFeature::EdgePairAxis);
    debug_assert!(0 <= query.index_a && query.index_a < 3);
    debug_assert!(0 <= query.index_b && (query.index_b as usize) < hull.edges.len());

    let edge_b = hull.edges[query.index_b as usize];
    let twin_b = hull.edges[edge_b.twin as usize];
    let p_b = hull.points[edge_b.origin as usize];
    let q_b = hull.points[twin_b.origin as usize];
    let e_b = q_b - p_b;

    let result = line_distance(triangle_point, triangle_edge, p_b, e_b);

    if capacity == 0
        || result.fraction1 < 0.0
        || 1.0 < result.fraction1
        || result.fraction2 < 0.0
        || 1.0 < result.fraction2
    {
        debug_assert_eq!(manifold.point_count, 0);
        *cache = SatCache::default();
        return;
    }

    let separation = dot(query.normal, p_b - triangle_point);
    let point = 0.5 * (result.point1 + result.point2);

    let pt = &mut manifold.points[0];
    pt.point = point;
    pt.separation = separation;
    pt.pair = make_feature_pair(
        FeatureOwner::ShapeA,
        query.index_a as usize,
        FeatureOwner::ShapeB,
        query.index_b as usize,
    );

    cache.separation = separation;
    cache.kind = SeparatingFeature::EdgePairAxis as u8;
    cache.index_a = query.index_a as u8;
    cache.index_b = query.index_b as u8;

    manifold.normal = query.normal;
    manifold.point_count = 1;

    let edge_features = [
        TriangleFeature::Edge1,
        TriangleFeature::Edge2,
        TriangleFeature::Edge3,
    ];
    manifold.feature = edge_features[query.index_a as usize] as u8;
}

/// Rebuilds a triangle-face contact against a hull (`b3BuildTriangleAndHullFaceContact`).
pub fn build_triangle_and_hull_face_contact(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle: &[Vec3; 3],
    hull: &Hull,
    cache: &mut SatCache,
    enable_speculative: bool,
) {
    let mut clip = ClipBuffers::default();
    build_triangle_and_hull_face_contact_with(
        manifold,
        capacity,
        triangle,
        hull,
        cache,
        enable_speculative,
        &mut clip,
    );
}

/// [`build_triangle_and_hull_face_contact`] with the caller's clip buffers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_triangle_and_hull_face_contact_with(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle: &[Vec3; 3],
    hull: &Hull,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    let plane = make_plane_from_points(triangle[0], triangle[1], triangle[2]);
    build_triangle_and_hull_face_contact_with_plane(
        manifold,
        capacity,
        triangle,
        plane,
        hull,
        cache,
        enable_speculative,
        clip,
    );
}

/// [`build_triangle_and_hull_face_contact_with`] using a precomputed triangle plane.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_triangle_and_hull_face_contact_with_plane(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle: &[Vec3; 3],
    plane: Plane,
    hull: &Hull,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    manifold.point_count = 0;

    let triangle_data = TriangleData {
        v1: triangle[0],
        v2: triangle[1],
        v3: triangle[2],
        e1: triangle[1] - triangle[0],
        e2: triangle[2] - triangle[1],
        e3: triangle[0] - triangle[2],
        plane,
    };

    let query = query_triangle_face(&triangle_data, hull);
    let mut face_cache = SatCache::default();
    collide_triangle_face(
        manifold,
        capacity,
        &triangle_data,
        hull,
        query,
        &mut face_cache,
        enable_speculative,
        clip,
    );

    if manifold.point_count > 0 {
        *cache = face_cache;
    }
}

/// Collides a triangle (in the hull's local space) against a convex hull
/// (`b3CollideTriangleAndHull`).
#[allow(clippy::too_many_arguments)]
pub fn collide_triangle_and_hull(
    manifold: &mut LocalManifold,
    capacity: usize,
    v1: Vec3,
    v2: Vec3,
    v3: Vec3,
    hull_b: &Hull,
    cache: &mut SatCache,
    enable_speculative: bool,
) {
    let mut clip = ClipBuffers::default();
    collide_triangle_and_hull_with(
        manifold,
        capacity,
        v1,
        v2,
        v3,
        hull_b,
        cache,
        enable_speculative,
        &mut clip,
    );
}

/// [`collide_triangle_and_hull`] with the caller's clip buffers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn collide_triangle_and_hull_with(
    manifold: &mut LocalManifold,
    capacity: usize,
    v1: Vec3,
    v2: Vec3,
    v3: Vec3,
    hull_b: &Hull,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    let triangle_plane = make_plane_from_points(v1, v2, v3);
    collide_triangle_and_hull_with_plane(
        manifold,
        capacity,
        v1,
        v2,
        v3,
        triangle_plane,
        hull_b,
        cache,
        enable_speculative,
        clip,
    );
}

/// [`collide_triangle_and_hull_with`] using a precomputed triangle plane.
#[allow(clippy::too_many_arguments)]
pub(crate) fn collide_triangle_and_hull_with_plane(
    manifold: &mut LocalManifold,
    capacity: usize,
    v1: Vec3,
    v2: Vec3,
    v3: Vec3,
    triangle_plane: Plane,
    hull_b: &Hull,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    manifold.point_count = 0;
    manifold.feature = TriangleFeature::None as u8;

    if capacity < 4 {
        return;
    }

    let offset = plane_separation(triangle_plane, hull_b.center);
    if SeparatingFeature::from_u8(cache.kind) == SeparatingFeature::Backside {
        if abs_f(cache.separation - offset) < LINEAR_SLOP {
            return;
        }
        cache.kind = SeparatingFeature::Invalid as u8;
    }

    if offset < -LINEAR_SLOP {
        cache.kind = SeparatingFeature::Backside as u8;
        cache.separation = offset;
        return;
    }

    let triangle_points = [v1, v2, v3];
    let triangle_edges = [v2 - v1, v3 - v2, v1 - v3];

    let triangle = TriangleData {
        v1,
        v2,
        v3,
        e1: triangle_edges[0],
        e2: triangle_edges[1],
        e3: triangle_edges[2],
        plane: triangle_plane,
    };

    let speculative_distance = if enable_speculative {
        SPECULATIVE_DISTANCE
    } else {
        MESH_REST_OFFSET
    };
    cache.hit = 1;
    let mut cached_face_query_a: Option<SeparatingAxis> = None;

    match SeparatingFeature::from_u8(cache.kind) {
        SeparatingFeature::FaceAxisA => {
            debug_assert_eq!(cache.index_a, 0);

            let vertex_index = find_hull_support_vertex(hull_b, -triangle_plane.normal);
            let support = hull_b.points[vertex_index];
            let separation = plane_separation(triangle_plane, support);
            if separation > speculative_distance {
                return;
            }

            let face_query = SeparatingAxis {
                normal: triangle_plane.normal,
                separation,
                index_a: cache.index_a as i32,
                index_b: vertex_index as i32,
                kind: SeparatingFeature::FaceAxisA,
            };

            let mut local_cache = *cache;
            let clipped_separation = collide_triangle_face(
                manifold,
                capacity,
                &triangle,
                hull_b,
                face_query,
                &mut local_cache,
                enable_speculative,
                clip,
            );

            if manifold.point_count > 0 && abs_f(cache.separation - clipped_separation) < LINEAR_SLOP {
                return;
            }

            cached_face_query_a = Some(SeparatingAxis {
                index_a: 0,
                ..face_query
            });
            manifold.point_count = 0;
            *cache = SatCache::default();
        }

        SeparatingFeature::FaceAxisB => {
            debug_assert!((cache.index_b as usize) < hull_b.faces.len());
            let plane = hull_b.planes[cache.index_b as usize];

            let mut vertex_index = 0usize;
            let mut best = -dot(v1, plane.normal);
            for (i, &tp) in triangle_points.iter().enumerate().skip(1) {
                let d = -dot(tp, plane.normal);
                if d > best {
                    best = d;
                    vertex_index = i;
                }
            }

            let support = triangle_points[vertex_index];
            let separation = plane_separation(plane, support);
            if separation > speculative_distance {
                return;
            }

            let is_deep = separation < -2.0 * LINEAR_SLOP;
            if !is_deep {
                let face_query = SeparatingAxis {
                    normal: -plane.normal,
                    separation,
                    index_a: vertex_index as i32,
                    index_b: cache.index_b as i32,
                    kind: SeparatingFeature::FaceAxisB,
                };

                let mut local_cache = *cache;
                let clipped_separation = collide_hull_face(
                    manifold,
                    capacity,
                    &triangle,
                    hull_b,
                    face_query,
                    &mut local_cache,
                    enable_speculative,
                    clip,
                );

                if manifold.point_count > 0 && abs_f(cache.separation - clipped_separation) < LINEAR_SLOP {
                    return;
                }
            }

            manifold.point_count = 0;
            *cache = SatCache::default();
        }

        SeparatingFeature::EdgePairAxis => {
            debug_assert!(cache.index_a < 3);
            let index_a = cache.index_a as usize;
            let tri_point = triangle_points[index_a];
            let tri_edge = triangle_edges[index_a];

            let index_b = cache.index_b as usize;
            debug_assert!(index_b + 1 < hull_b.edges.len());

            let edge2 = hull_b.edges[index_b];
            let twin2 = hull_b.edges[index_b + 1];
            debug_assert_eq!(edge2.twin as usize, index_b + 1);
            debug_assert_eq!(twin2.twin as usize, index_b);

            let hull_point = hull_b.points[edge2.origin as usize];
            let hull_edge = hull_b.points[twin2.origin as usize] - hull_point;
            let hull_normal1 = hull_b.planes[edge2.face as usize].normal;
            let hull_normal2 = hull_b.planes[twin2.face as usize].normal;

            let cab = dot(hull_normal1, tri_edge);
            let dab = dot(hull_normal2, tri_edge);
            let bcd = dot(triangle_plane.normal, hull_edge);

            if cab * dab < 0.0 && cab * bcd > 0.0 {
                let squared_tolerance = 0.005 * 0.005;
                if max_f(cab * cab, dab * dab) >= squared_tolerance * length_squared(tri_edge) {
                    let t = cab / (cab - dab);
                    let axis = lerp(hull_normal1, hull_normal2, t);
                    debug_assert!(length_squared(axis) > 1000.0 * FLT_MIN);
                    let axis = normalize(axis);
                    let separation = dot(axis, tri_point - hull_point);
                    if separation > speculative_distance {
                        return;
                    }

                    if abs_f(cache.separation - separation) < LINEAR_SLOP {
                        let edge_query = SeparatingAxis {
                            normal: -axis,
                            index_a: index_a as i32,
                            index_b: index_b as i32,
                            separation,
                            kind: SeparatingFeature::EdgePairAxis,
                        };

                        let mut local_cache = *cache;
                        collide_triangle_and_hull_edges(
                            manifold,
                            capacity,
                            tri_point,
                            tri_edge,
                            hull_b,
                            edge_query,
                            &mut local_cache,
                        );

                        if manifold.point_count > 0 {
                            return;
                        }
                    }
                }
            }

            *cache = SatCache::default();
        }

        SeparatingFeature::ManualFaceAxisA => {
            let query = query_triangle_face(&triangle, hull_b);
            collide_triangle_face(
                manifold,
                capacity,
                &triangle,
                hull_b,
                query,
                cache,
                enable_speculative,
                clip,
            );
            return;
        }

        SeparatingFeature::ManualFaceAxisB => {
            let query = query_hull_face(&triangle, hull_b);
            collide_hull_face(
                manifold,
                capacity,
                &triangle,
                hull_b,
                query,
                cache,
                enable_speculative,
                clip,
            );
            return;
        }

        SeparatingFeature::ManualEdgePairAxis => {
            let query = query_triangle_and_hull_edges(&triangle, hull_b);
            if query.index_a != NULL_INDEX {
                let idx_a = query.index_a as usize;
                collide_triangle_and_hull_edges(
                    manifold,
                    capacity,
                    triangle_points[idx_a],
                    triangle_edges[idx_a],
                    hull_b,
                    query,
                    cache,
                );
            }
            return;
        }

        SeparatingFeature::Invalid | SeparatingFeature::Backside | SeparatingFeature::ClosestPointsAxis => {}
    }

    // Cache miss: full SAT.
    cache.hit = 0;

    let face_query_a = cached_face_query_a.unwrap_or_else(|| query_triangle_face(&triangle, hull_b));
    if face_query_a.separation > speculative_distance {
        cache.separation = face_query_a.separation;
        cache.kind = SeparatingFeature::FaceAxisA as u8;
        cache.index_a = face_query_a.index_a as u8;
        cache.index_b = face_query_a.index_b as u8;
        return;
    }

    let face_query_b = query_hull_face(&triangle, hull_b);
    if face_query_b.separation > speculative_distance {
        cache.separation = face_query_b.separation;
        cache.kind = SeparatingFeature::FaceAxisB as u8;
        cache.index_a = face_query_b.index_a as u8;
        cache.index_b = face_query_b.index_b as u8;
        return;
    }

    let edge_query = query_triangle_and_hull_edges(&triangle, hull_b);
    if edge_query.separation > speculative_distance {
        cache.separation = edge_query.separation;
        cache.kind = SeparatingFeature::EdgePairAxis as u8;
        cache.index_a = edge_query.index_a as u8;
        cache.index_b = edge_query.index_b as u8;
        return;
    }

    let pushing_down = dot(face_query_b.normal, triangle_plane.normal) < -0.25;
    let clip_separation = if face_query_b.separation >= face_query_a.separation && !pushing_down {
        collide_hull_face(
            manifold,
            capacity,
            &triangle,
            hull_b,
            face_query_b,
            cache,
            enable_speculative,
            clip,
        )
    } else {
        collide_triangle_face(
            manifold,
            capacity,
            &triangle,
            hull_b,
            face_query_a,
            cache,
            enable_speculative,
            clip,
        )
    };

    if edge_query.index_a != NULL_INDEX {
        let max_face_separation = max_f(face_query_a.separation, face_query_b.separation);

        let mut crosses_edge = false;
        if manifold.point_count >= 1
            && manifold.feature == TriangleFeature::HullFace as u8
            && edge_query.separation > clip_separation
        {
            let edge_axis = normalize(triangle_edges[edge_query.index_a as usize]);
            crosses_edge = abs_f(dot(face_query_b.normal, edge_axis)) > CROSSING_TOLERANCE;
        }

        if (manifold.point_count == 0 && edge_query.separation > max_face_separation)
            || (manifold.point_count == 1 && edge_query.separation > clip_separation + LINEAR_SLOP)
            || crosses_edge
        {
            let idx_a = edge_query.index_a as usize;
            manifold.point_count = 0;
            collide_triangle_and_hull_edges(
                manifold,
                capacity,
                triangle_points[idx_a],
                triangle_edges[idx_a],
                hull_b,
                edge_query,
                cache,
            );

            if crosses_edge && manifold.point_count == 0 {
                collide_hull_face(
                    manifold,
                    capacity,
                    &triangle,
                    hull_b,
                    face_query_b,
                    cache,
                    enable_speculative,
                    clip,
                );
            }
        }
    }

    // Speculative GJK fallback when SAT produces no clipped points.
    if manifold.point_count == 0 {
        let input = DistanceInput {
            proxy_a: ShapeProxy::new(&triangle_points, 0.0),
            proxy_b: ShapeProxy::new(&hull_b.points, 0.0),
            transform: Transform::IDENTITY,
            use_radii: false,
        };
        let mut simplex_cache = SimplexCache::default();
        let output = shape_distance(&input, &mut simplex_cache, None);

        if 0.0 < output.distance && output.distance <= speculative_distance {
            debug_assert!(simplex_cache.count > 0 && simplex_cache.count <= 3);
            manifold.point_count = 1;
            manifold.feature = get_triangle_feature(&simplex_cache) as u8;
            manifold.normal = output.normal;
            manifold.points[0].point = output.point_b;
            manifold.points[0].separation = output.distance;
            manifold.points[0].pair = FeaturePair::SINGLE;
        }

        *cache = SatCache::default();
    }
}

/// Clips the triangle against a reference hull face using cached face clip planes in `hull_cache`.
#[allow(clippy::too_many_arguments)]
fn collide_hull_face_cached(
    manifold: &mut LocalManifold,
    point_capacity: usize,
    triangle: &TriangleData,
    hull: &Hull,
    hull_cache: &mut HullTriCache,
    query: SeparatingAxis,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) -> f32 {
    debug_assert_eq!(query.kind, SeparatingFeature::FaceAxisB);
    debug_assert!(0 <= query.index_a && query.index_a < 3);
    debug_assert!(0 <= query.index_b && (query.index_b as usize) < hull.faces.len());

    manifold.point_count = 0;

    let ref_face_index = query.index_b as usize;
    let ref_plane = hull.planes[ref_face_index];
    hull_cache.ensure_face_clip_planes(hull, ref_face_index);

    // Each edge of the hull face can add a point to the triangle's three.
    let ClipBuffers {
        front: buffer1,
        back: buffer2,
    } = clip;

    buffer1[0] = ClipVertex {
        position: triangle.v1,
        separation: plane_separation(ref_plane, triangle.v1),
        pair: make_feature_pair(FeatureOwner::ShapeB, 2, FeatureOwner::ShapeB, 0),
    };
    buffer1[1] = ClipVertex {
        position: triangle.v2,
        separation: plane_separation(ref_plane, triangle.v2),
        pair: make_feature_pair(FeatureOwner::ShapeB, 0, FeatureOwner::ShapeB, 1),
    };
    buffer1[2] = ClipVertex {
        position: triangle.v3,
        separation: plane_separation(ref_plane, triangle.v3),
        pair: make_feature_pair(FeatureOwner::ShapeB, 1, FeatureOwner::ShapeB, 2),
    };
    let mut point_count = 3usize;
    let mut input_is_buf1 = true;

    let face_first_edge = hull.faces[ref_face_index].edge as usize;
    let mut edge_index = face_first_edge;

    loop {
        let next_edge_index = hull.edges[edge_index].next as usize;
        let clip_plane = hull_cache.edge_clip_planes[edge_index];

        point_count = if input_is_buf1 {
            clip_polygon(
                buffer2,
                &buffer1[..point_count],
                clip_plane,
                edge_index,
                ref_plane,
            )
        } else {
            clip_polygon(
                buffer1,
                &buffer2[..point_count],
                clip_plane,
                edge_index,
                ref_plane,
            )
        };
        debug_assert!(point_count <= 2 * MAX_CLIP_POINTS);

        if point_count < 3 {
            *cache = SatCache::default();
            return query.separation;
        }

        input_is_buf1 = !input_is_buf1;
        edge_index = next_edge_index;
        if edge_index == face_first_edge {
            break;
        }
    }

    let input = if input_is_buf1 { &*buffer1 } else { &*buffer2 };
    let cap = point_capacity.min(MAX_LOCAL_POINTS);
    let point_count = point_count.min(cap);
    let mut min_separation = FLT_MAX;
    let mut final_point_count = 0usize;

    for clip_point in &input[..point_count] {
        min_separation = min_f(min_separation, clip_point.separation);

        if !enable_speculative && clip_point.separation > MESH_REST_OFFSET {
            continue;
        }

        let point = mul_sub(clip_point.position, clip_point.separation, ref_plane.normal);
        let pt = &mut manifold.points[final_point_count];
        pt.point = point;
        pt.separation = clip_point.separation;
        pt.pair = flip_pair(clip_point.pair);
        final_point_count += 1;
    }

    let speculative_distance = if enable_speculative {
        SPECULATIVE_DISTANCE
    } else {
        MESH_REST_OFFSET
    };
    if min_separation > speculative_distance {
        manifold.point_count = 0;
        *cache = SatCache::default();
        return min_separation;
    }

    manifold.point_count = final_point_count;
    manifold.normal = -ref_plane.normal;
    manifold.feature = TriangleFeature::HullFace as u8;

    cache.separation = min_separation;
    cache.kind = SeparatingFeature::FaceAxisB as u8;
    cache.index_a = query.index_a as u8;
    cache.index_b = query.index_b as u8;
    min_separation
}

/// Clips the incident hull face against the reference triangle using cached vertex incident edge
/// directions in `hull_cache`.
#[allow(clippy::too_many_arguments)]
fn collide_triangle_face_cached(
    manifold: &mut LocalManifold,
    point_capacity: usize,
    triangle: &TriangleData,
    hull: &Hull,
    hull_cache: &mut HullTriCache,
    query: SeparatingAxis,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) -> f32 {
    debug_assert_eq!(query.kind, SeparatingFeature::FaceAxisA);
    debug_assert_eq!(query.index_a, 0);
    debug_assert!(0 <= query.index_b && (query.index_b as usize) < hull.vertices.len());
    debug_assert_eq!(manifold.point_count, 0);

    let ref_plane = triangle.plane;
    let inc_face = hull_cache.find_incident_face_cached(hull, ref_plane.normal, query.index_b as usize);

    let ClipBuffers {
        front: buffer1,
        back: buffer2,
    } = clip;
    let mut point_count = 0usize;

    let face_first_edge = hull.faces[inc_face].edge as usize;
    let mut hull_edge_index = face_first_edge;

    loop {
        let edge = hull.edges[hull_edge_index];
        let next_edge_index = edge.next as usize;
        let next = hull.edges[next_edge_index];

        let hull_point = hull.points[next.origin as usize];
        buffer1[point_count] = ClipVertex {
            position: hull_point,
            separation: plane_separation(ref_plane, hull_point),
            pair: make_feature_pair(
                FeatureOwner::ShapeB,
                hull_edge_index,
                FeatureOwner::ShapeB,
                next_edge_index,
            ),
        };
        point_count += 1;
        hull_edge_index = next_edge_index;
        if hull_edge_index == face_first_edge || point_count >= 2 * MAX_CLIP_POINTS {
            break;
        }
    }

    debug_assert!(point_count >= 3);

    let triangle_points = [triangle.v1, triangle.v2, triangle.v3];
    let triangle_edges = [triangle.e1, triangle.e2, triangle.e3];
    let mut input_is_buf1 = true;

    for i in 0..3 {
        if point_count < 3 {
            break;
        }
        let side_normal = normalize(cross(triangle_edges[i], ref_plane.normal));
        let clip_plane = make_plane_from_normal_and_point(side_normal, triangle_points[i]);

        point_count = if input_is_buf1 {
            clip_polygon(buffer2, &buffer1[..point_count], clip_plane, i, ref_plane)
        } else {
            clip_polygon(buffer1, &buffer2[..point_count], clip_plane, i, ref_plane)
        };
        debug_assert!(point_count <= 2 * MAX_CLIP_POINTS);
        input_is_buf1 = !input_is_buf1;
    }

    if point_count == 0 {
        *cache = SatCache::default();
        return FLT_MAX;
    }

    let input = if input_is_buf1 { &*buffer1 } else { &*buffer2 };
    let cap = point_capacity.min(MAX_LOCAL_POINTS);
    let point_count = point_count.min(cap);

    let mut min_separation = FLT_MAX;
    let mut final_point_count = 0usize;

    for clip_point in &input[..point_count] {
        min_separation = min_f(min_separation, clip_point.separation);

        if !enable_speculative && clip_point.separation > MESH_REST_OFFSET {
            continue;
        }

        let pt = &mut manifold.points[final_point_count];
        pt.point = clip_point.position;
        pt.separation = clip_point.separation;
        pt.pair = clip_point.pair;
        final_point_count += 1;
    }

    let speculative_distance = if enable_speculative {
        SPECULATIVE_DISTANCE
    } else {
        MESH_REST_OFFSET
    };
    if min_separation >= speculative_distance {
        *cache = SatCache::default();
        return min_separation;
    }

    manifold.point_count = final_point_count;
    manifold.normal = ref_plane.normal;
    manifold.feature = TriangleFeature::TriangleFace as u8;

    cache.separation = min_separation;
    cache.kind = SeparatingFeature::FaceAxisA as u8;
    cache.index_a = query.index_a as u8;
    cache.index_b = query.index_b as u8;
    min_separation
}

/// [`build_triangle_and_hull_face_contact_with_plane`] using [`HullTriCache`] and wide SIMD
/// support search, bit-identical to the scalar path.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_triangle_and_hull_face_contact_cached_wide<W: SimdWide>(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle: &[Vec3; 3],
    plane: Plane,
    hull: &Hull,
    hull_cache: &mut HullTriCache,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    manifold.point_count = 0;

    let triangle_data = TriangleData {
        v1: triangle[0],
        v2: triangle[1],
        v3: triangle[2],
        e1: triangle[1] - triangle[0],
        e2: triangle[2] - triangle[1],
        e3: triangle[0] - triangle[2],
        plane,
    };

    let query = hull_cache.query_triangle_face_wide::<W>(&triangle_data, hull);
    let mut face_cache = SatCache::default();
    collide_triangle_face_cached(
        manifold,
        capacity,
        &triangle_data,
        hull,
        hull_cache,
        query,
        &mut face_cache,
        enable_speculative,
        clip,
    );

    if manifold.point_count > 0 {
        *cache = face_cache;
    }
}

/// [`collide_triangle_and_hull_with_plane`] using [`HullTriCache`] and wide SIMD SAT queries,
/// bit-identical to [`collide_triangle_and_hull`].
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn collide_triangle_and_hull_cached_wide<W: SimdWide>(
    manifold: &mut LocalManifold,
    capacity: usize,
    v1: Vec3,
    v2: Vec3,
    v3: Vec3,
    triangle_plane: Plane,
    hull_b: &Hull,
    hull_cache: &mut HullTriCache,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    manifold.point_count = 0;
    manifold.feature = TriangleFeature::None as u8;

    if capacity < 4 {
        return;
    }

    let offset = plane_separation(triangle_plane, hull_b.center);
    if SeparatingFeature::from_u8(cache.kind) == SeparatingFeature::Backside {
        if abs_f(cache.separation - offset) < LINEAR_SLOP {
            return;
        }
        cache.kind = SeparatingFeature::Invalid as u8;
    }

    if offset < -LINEAR_SLOP {
        cache.kind = SeparatingFeature::Backside as u8;
        cache.separation = offset;
        return;
    }

    let triangle_points = [v1, v2, v3];
    let triangle_edges = [v2 - v1, v3 - v2, v1 - v3];

    let triangle = TriangleData {
        v1,
        v2,
        v3,
        e1: triangle_edges[0],
        e2: triangle_edges[1],
        e3: triangle_edges[2],
        plane: triangle_plane,
    };

    let speculative_distance = if enable_speculative {
        SPECULATIVE_DISTANCE
    } else {
        MESH_REST_OFFSET
    };
    cache.hit = 1;
    let mut cached_face_query_a: Option<SeparatingAxis> = None;

    match SeparatingFeature::from_u8(cache.kind) {
        SeparatingFeature::FaceAxisA => {
            debug_assert_eq!(cache.index_a, 0);

            let vertex_index = hull_cache.find_support_vertex_wide::<W>(-triangle_plane.normal);
            let support = hull_b.points[vertex_index];
            let separation = plane_separation(triangle_plane, support);
            if separation > speculative_distance {
                return;
            }

            let face_query = SeparatingAxis {
                normal: triangle_plane.normal,
                separation,
                index_a: cache.index_a as i32,
                index_b: vertex_index as i32,
                kind: SeparatingFeature::FaceAxisA,
            };

            let mut local_cache = *cache;
            let clipped_separation = collide_triangle_face_cached(
                manifold,
                capacity,
                &triangle,
                hull_b,
                hull_cache,
                face_query,
                &mut local_cache,
                enable_speculative,
                clip,
            );

            if manifold.point_count > 0 && abs_f(cache.separation - clipped_separation) < LINEAR_SLOP {
                return;
            }

            cached_face_query_a = Some(SeparatingAxis {
                index_a: 0,
                ..face_query
            });
            manifold.point_count = 0;
            *cache = SatCache::default();
        }

        SeparatingFeature::FaceAxisB => {
            debug_assert!((cache.index_b as usize) < hull_b.faces.len());
            let plane = hull_b.planes[cache.index_b as usize];

            let mut vertex_index = 0usize;
            let mut best = -dot(v1, plane.normal);
            for (i, &tp) in triangle_points.iter().enumerate().skip(1) {
                let d = -dot(tp, plane.normal);
                if d > best {
                    best = d;
                    vertex_index = i;
                }
            }

            let support = triangle_points[vertex_index];
            let separation = plane_separation(plane, support);
            if separation > speculative_distance {
                return;
            }

            let is_deep = separation < -2.0 * LINEAR_SLOP;
            if !is_deep {
                let face_query = SeparatingAxis {
                    normal: -plane.normal,
                    separation,
                    index_a: vertex_index as i32,
                    index_b: cache.index_b as i32,
                    kind: SeparatingFeature::FaceAxisB,
                };

                let mut local_cache = *cache;
                let clipped_separation = collide_hull_face_cached(
                    manifold,
                    capacity,
                    &triangle,
                    hull_b,
                    hull_cache,
                    face_query,
                    &mut local_cache,
                    enable_speculative,
                    clip,
                );

                if manifold.point_count > 0 && abs_f(cache.separation - clipped_separation) < LINEAR_SLOP {
                    return;
                }
            }

            manifold.point_count = 0;
            *cache = SatCache::default();
        }

        SeparatingFeature::EdgePairAxis => {
            debug_assert!(cache.index_a < 3);
            let index_a = cache.index_a as usize;
            let tri_point = triangle_points[index_a];
            let tri_edge = triangle_edges[index_a];

            let index_b = cache.index_b as usize;
            debug_assert!(index_b + 1 < hull_b.edges.len());

            let edge2 = hull_b.edges[index_b];
            let twin2 = hull_b.edges[index_b + 1];
            debug_assert_eq!(edge2.twin as usize, index_b + 1);
            debug_assert_eq!(twin2.twin as usize, index_b);

            let hull_point = hull_b.points[edge2.origin as usize];
            let hull_edge = hull_b.points[twin2.origin as usize] - hull_point;
            let hull_normal1 = hull_b.planes[edge2.face as usize].normal;
            let hull_normal2 = hull_b.planes[twin2.face as usize].normal;

            let cab = dot(hull_normal1, tri_edge);
            let dab = dot(hull_normal2, tri_edge);
            let bcd = dot(triangle_plane.normal, hull_edge);

            if cab * dab < 0.0 && cab * bcd > 0.0 {
                let squared_tolerance = 0.005 * 0.005;
                if max_f(cab * cab, dab * dab) >= squared_tolerance * length_squared(tri_edge) {
                    let t = cab / (cab - dab);
                    let axis = lerp(hull_normal1, hull_normal2, t);
                    debug_assert!(length_squared(axis) > 1000.0 * FLT_MIN);
                    let axis = normalize(axis);
                    let separation = dot(axis, tri_point - hull_point);
                    if separation > speculative_distance {
                        return;
                    }

                    if abs_f(cache.separation - separation) < LINEAR_SLOP {
                        let edge_query = SeparatingAxis {
                            normal: -axis,
                            index_a: index_a as i32,
                            index_b: index_b as i32,
                            separation,
                            kind: SeparatingFeature::EdgePairAxis,
                        };

                        let mut local_cache = *cache;
                        collide_triangle_and_hull_edges(
                            manifold,
                            capacity,
                            tri_point,
                            tri_edge,
                            hull_b,
                            edge_query,
                            &mut local_cache,
                        );

                        if manifold.point_count > 0 {
                            return;
                        }
                    }
                }
            }

            *cache = SatCache::default();
        }

        SeparatingFeature::ManualFaceAxisA => {
            let query = hull_cache.query_triangle_face_wide::<W>(&triangle, hull_b);
            collide_triangle_face_cached(
                manifold,
                capacity,
                &triangle,
                hull_b,
                hull_cache,
                query,
                cache,
                enable_speculative,
                clip,
            );
            return;
        }

        SeparatingFeature::ManualFaceAxisB => {
            let query = hull_cache.query_hull_face_wide::<W>(&triangle, hull_b);
            collide_hull_face_cached(
                manifold,
                capacity,
                &triangle,
                hull_b,
                hull_cache,
                query,
                cache,
                enable_speculative,
                clip,
            );
            return;
        }

        SeparatingFeature::ManualEdgePairAxis => {
            let query = hull_cache.query_triangle_and_hull_edges_wide::<W>(&triangle, hull_b);
            if query.index_a != NULL_INDEX {
                let idx_a = query.index_a as usize;
                collide_triangle_and_hull_edges(
                    manifold,
                    capacity,
                    triangle_points[idx_a],
                    triangle_edges[idx_a],
                    hull_b,
                    query,
                    cache,
                );
            }
            return;
        }

        SeparatingFeature::Invalid | SeparatingFeature::Backside | SeparatingFeature::ClosestPointsAxis => {}
    }

    // Cache miss: full SAT.
    cache.hit = 0;

    let face_query_a =
        cached_face_query_a.unwrap_or_else(|| hull_cache.query_triangle_face_wide::<W>(&triangle, hull_b));
    if face_query_a.separation > speculative_distance {
        cache.separation = face_query_a.separation;
        cache.kind = SeparatingFeature::FaceAxisA as u8;
        cache.index_a = face_query_a.index_a as u8;
        cache.index_b = face_query_a.index_b as u8;
        return;
    }

    let face_query_b = hull_cache.query_hull_face_wide::<W>(&triangle, hull_b);
    if face_query_b.separation > speculative_distance {
        cache.separation = face_query_b.separation;
        cache.kind = SeparatingFeature::FaceAxisB as u8;
        cache.index_a = face_query_b.index_a as u8;
        cache.index_b = face_query_b.index_b as u8;
        return;
    }

    let edge_query = hull_cache.query_triangle_and_hull_edges_wide::<W>(&triangle, hull_b);
    if edge_query.separation > speculative_distance {
        cache.separation = edge_query.separation;
        cache.kind = SeparatingFeature::EdgePairAxis as u8;
        cache.index_a = edge_query.index_a as u8;
        cache.index_b = edge_query.index_b as u8;
        return;
    }

    let pushing_down = dot(face_query_b.normal, triangle_plane.normal) < -0.25;
    let clip_separation = if face_query_b.separation >= face_query_a.separation && !pushing_down {
        collide_hull_face_cached(
            manifold,
            capacity,
            &triangle,
            hull_b,
            hull_cache,
            face_query_b,
            cache,
            enable_speculative,
            clip,
        )
    } else {
        collide_triangle_face_cached(
            manifold,
            capacity,
            &triangle,
            hull_b,
            hull_cache,
            face_query_a,
            cache,
            enable_speculative,
            clip,
        )
    };

    if edge_query.index_a != NULL_INDEX {
        let max_face_separation = max_f(face_query_a.separation, face_query_b.separation);

        let mut crosses_edge = false;
        if manifold.point_count >= 1
            && manifold.feature == TriangleFeature::HullFace as u8
            && edge_query.separation > clip_separation
        {
            let edge_axis = normalize(triangle_edges[edge_query.index_a as usize]);
            crosses_edge = abs_f(dot(face_query_b.normal, edge_axis)) > CROSSING_TOLERANCE;
        }

        if (manifold.point_count == 0 && edge_query.separation > max_face_separation)
            || (manifold.point_count == 1 && edge_query.separation > clip_separation + LINEAR_SLOP)
            || crosses_edge
        {
            let idx_a = edge_query.index_a as usize;
            manifold.point_count = 0;
            collide_triangle_and_hull_edges(
                manifold,
                capacity,
                triangle_points[idx_a],
                triangle_edges[idx_a],
                hull_b,
                edge_query,
                cache,
            );

            if crosses_edge && manifold.point_count == 0 {
                collide_hull_face_cached(
                    manifold,
                    capacity,
                    &triangle,
                    hull_b,
                    hull_cache,
                    face_query_b,
                    cache,
                    enable_speculative,
                    clip,
                );
            }
        }
    }

    // Speculative GJK fallback when SAT produces no clipped points.
    if manifold.point_count == 0 {
        let input = DistanceInput {
            proxy_a: ShapeProxy::new(&triangle_points, 0.0),
            proxy_b: ShapeProxy::new(&hull_b.points, 0.0),
            transform: Transform::IDENTITY,
            use_radii: false,
        };
        let mut simplex_cache = SimplexCache::default();
        let output = shape_distance(&input, &mut simplex_cache, None);

        if 0.0 < output.distance && output.distance <= speculative_distance {
            debug_assert!(simplex_cache.count > 0 && simplex_cache.count <= 3);
            manifold.point_count = 1;
            manifold.feature = get_triangle_feature(&simplex_cache) as u8;
            manifold.normal = output.normal;
            manifold.points[0].point = output.point_b;
            manifold.points[0].separation = output.distance;
            manifold.points[0].pair = FeaturePair::SINGLE;
        }

        *cache = SatCache::default();
    }
}

// det-scan: allow(arch_cfg): concrete AVX2 triangle-hull entry point on x86_64
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code, clippy::too_many_arguments)]
#[target_feature(enable = "avx2")]
// SAFETY: caller must verify `is_avx2_available()` before calling.
pub(crate) unsafe fn collide_triangle_and_hull_avx2(
    manifold: &mut LocalManifold,
    capacity: usize,
    v1: Vec3,
    v2: Vec3,
    v3: Vec3,
    triangle_plane: Plane,
    hull_b: &Hull,
    hull_cache: &mut HullTriCache,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    use crate::solver::wide::lanes::avx2::Avx2W8;
    collide_triangle_and_hull_cached_wide::<Avx2W8>(
        manifold,
        capacity,
        v1,
        v2,
        v3,
        triangle_plane,
        hull_b,
        hull_cache,
        cache,
        enable_speculative,
        clip,
    );
}

// det-scan: allow(arch_cfg): concrete AVX2 triangle-hull snap entry point on x86_64
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code, clippy::too_many_arguments)]
#[target_feature(enable = "avx2")]
// SAFETY: caller must verify `is_avx2_available()` before calling.
pub(crate) unsafe fn build_triangle_and_hull_face_contact_avx2(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle: &[Vec3; 3],
    plane: Plane,
    hull: &Hull,
    hull_cache: &mut HullTriCache,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    use crate::solver::wide::lanes::avx2::Avx2W8;
    build_triangle_and_hull_face_contact_cached_wide::<Avx2W8>(
        manifold,
        capacity,
        triangle,
        plane,
        hull,
        hull_cache,
        cache,
        enable_speculative,
        clip,
    );
}

// det-scan: allow(arch_cfg): concrete SSE2 triangle-hull entry point on x86_64
#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn collide_triangle_and_hull_sse2(
    manifold: &mut LocalManifold,
    capacity: usize,
    v1: Vec3,
    v2: Vec3,
    v3: Vec3,
    triangle_plane: Plane,
    hull_b: &Hull,
    hull_cache: &mut HullTriCache,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    use crate::solver::wide::lanes::sse2::Sse2W4;
    collide_triangle_and_hull_cached_wide::<Sse2W4>(
        manifold,
        capacity,
        v1,
        v2,
        v3,
        triangle_plane,
        hull_b,
        hull_cache,
        cache,
        enable_speculative,
        clip,
    );
}

// det-scan: allow(arch_cfg): concrete SSE2 triangle-hull snap entry point on x86_64
#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_triangle_and_hull_face_contact_sse2(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle: &[Vec3; 3],
    plane: Plane,
    hull: &Hull,
    hull_cache: &mut HullTriCache,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    use crate::solver::wide::lanes::sse2::Sse2W4;
    build_triangle_and_hull_face_contact_cached_wide::<Sse2W4>(
        manifold,
        capacity,
        triangle,
        plane,
        hull,
        hull_cache,
        cache,
        enable_speculative,
        clip,
    );
}

// det-scan: allow(arch_cfg): concrete NEON triangle-hull entry point on aarch64
#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn collide_triangle_and_hull_neon(
    manifold: &mut LocalManifold,
    capacity: usize,
    v1: Vec3,
    v2: Vec3,
    v3: Vec3,
    triangle_plane: Plane,
    hull_b: &Hull,
    hull_cache: &mut HullTriCache,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    use crate::solver::wide::lanes::neon::NeonW4;
    collide_triangle_and_hull_cached_wide::<NeonW4>(
        manifold,
        capacity,
        v1,
        v2,
        v3,
        triangle_plane,
        hull_b,
        hull_cache,
        cache,
        enable_speculative,
        clip,
    );
}

// det-scan: allow(arch_cfg): concrete NEON triangle-hull snap entry point on aarch64
#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_triangle_and_hull_face_contact_neon(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle: &[Vec3; 3],
    plane: Plane,
    hull: &Hull,
    hull_cache: &mut HullTriCache,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    use crate::solver::wide::lanes::neon::NeonW4;
    build_triangle_and_hull_face_contact_cached_wide::<NeonW4>(
        manifold,
        capacity,
        triangle,
        plane,
        hull,
        hull_cache,
        cache,
        enable_speculative,
        clip,
    );
}

// det-scan: allow(arch_cfg): scalar fallback triangle-hull entry point for non-x86_64/aarch64
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn collide_triangle_and_hull_scalar4(
    manifold: &mut LocalManifold,
    capacity: usize,
    v1: Vec3,
    v2: Vec3,
    v3: Vec3,
    triangle_plane: Plane,
    hull_b: &Hull,
    hull_cache: &mut HullTriCache,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    use crate::solver::wide::lanes::ScalarW4;
    collide_triangle_and_hull_cached_wide::<ScalarW4>(
        manifold,
        capacity,
        v1,
        v2,
        v3,
        triangle_plane,
        hull_b,
        hull_cache,
        cache,
        enable_speculative,
        clip,
    );
}

// det-scan: allow(arch_cfg): scalar fallback triangle-hull snap entry point for non-x86_64/aarch64
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_triangle_and_hull_face_contact_scalar4(
    manifold: &mut LocalManifold,
    capacity: usize,
    triangle: &[Vec3; 3],
    plane: Plane,
    hull: &Hull,
    hull_cache: &mut HullTriCache,
    cache: &mut SatCache,
    enable_speculative: bool,
    clip: &mut ClipBuffers,
) {
    use crate::solver::wide::lanes::ScalarW4;
    build_triangle_and_hull_face_contact_cached_wide::<ScalarW4>(
        manifold,
        capacity,
        triangle,
        plane,
        hull,
        hull_cache,
        cache,
        enable_speculative,
        clip,
    );
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn closest_point_on_triangle_hits_every_feature() {
        let a = Vec3::new(0.0, 0.0, 0.0);
        let b = Vec3::new(2.0, 0.0, 0.0);
        let c = Vec3::new(0.0, 0.0, 2.0);

        assert_eq!(
            closest_point_on_triangle(a, b, c, Vec3::new(-1.0, 0.0, -1.0)).feature,
            TriangleFeature::Vertex1
        );
        assert_eq!(
            closest_point_on_triangle(a, b, c, Vec3::new(3.0, 0.0, -0.5)).feature,
            TriangleFeature::Vertex2
        );
        assert_eq!(
            closest_point_on_triangle(a, b, c, Vec3::new(-0.5, 0.0, 3.0)).feature,
            TriangleFeature::Vertex3
        );
        assert_eq!(
            closest_point_on_triangle(a, b, c, Vec3::new(1.0, 0.0, -1.0)).feature,
            TriangleFeature::Edge1
        );
        assert_eq!(
            closest_point_on_triangle(a, b, c, Vec3::new(2.0, 0.0, 2.0)).feature,
            TriangleFeature::Edge2
        );
        assert_eq!(
            closest_point_on_triangle(a, b, c, Vec3::new(-1.0, 0.0, 1.0)).feature,
            TriangleFeature::Edge3
        );
        let face = closest_point_on_triangle(a, b, c, Vec3::new(0.5, 1.0, 0.5));
        assert_eq!(face.feature, TriangleFeature::TriangleFace);
        assert!(abs_f(face.point.x - 0.5) < 1e-6);
        assert!(abs_f(face.point.y) < 1e-6);
        assert!(abs_f(face.point.z - 0.5) < 1e-6);
    }

    #[test]
    fn sphere_capsule_and_box_collide_flat_triangle() {
        // CCW triangle with +Y normal.
        let tri = [
            Vec3::new(-2.0, 0.0, -2.0),
            Vec3::new(-2.0, 0.0, 2.0),
            Vec3::new(2.0, 0.0, 2.0),
        ];

        let mut m = LocalManifold::default();
        let sphere = Sphere {
            center: Vec3::new(-0.5, 0.4, 0.5),
            radius: 0.5,
        };
        collide_triangle_and_sphere(&mut m, 4, &tri, &sphere);
        assert_eq!(m.point_count, 1);
        assert!(abs_f(m.normal.y - 1.0) < 1e-5);
        assert!(abs_f(m.points[0].separation - (-0.1)) < 1e-5);

        let capsule = Capsule {
            center1: Vec3::new(-1.0, 0.45, 0.5),
            center2: Vec3::new(0.0, 0.45, 1.5),
            radius: 0.5,
        };
        let mut scache = SimplexCache::default();
        collide_triangle_and_capsule(&mut m, 4, &tri, &capsule, &mut scache);
        assert_eq!(m.point_count, 2);
        assert!(abs_f(m.normal.y - 1.0) < 1e-5);

        let box_hull = Hull::make_box(0.5, 0.5, 0.5);
        // Triangle in box local frame: box rests at y = 0.48 above y = 0.
        let tri_in_box = [
            Vec3::new(-2.0, -0.48, -2.0),
            Vec3::new(-2.0, -0.48, 2.0),
            Vec3::new(2.0, -0.48, 2.0),
        ];
        let mut sat = SatCache::default();
        collide_triangle_and_hull(
            &mut m,
            MAX_LOCAL_POINTS,
            tri_in_box[0],
            tri_in_box[1],
            tri_in_box[2],
            &box_hull,
            &mut sat,
            true,
        );
        assert!(m.point_count >= 3);
        assert!(abs_f(m.normal.y - 1.0) < 1e-5);
        assert!(abs_f(m.points[0].separation - (-0.02)) < 1e-5);
    }

    fn assert_tri_manifold_eq(label: &str, a: &LocalManifold, b: &LocalManifold) {
        assert_eq!(a.point_count, b.point_count, "{label}: point_count");
        assert_eq!(a.feature, b.feature, "{label}: feature");
        if a.point_count > 0 {
            assert_eq!(a.normal.x.to_bits(), b.normal.x.to_bits(), "{label}: normal.x");
            assert_eq!(a.normal.y.to_bits(), b.normal.y.to_bits(), "{label}: normal.y");
            assert_eq!(a.normal.z.to_bits(), b.normal.z.to_bits(), "{label}: normal.z");
        }
        for j in 0..a.point_count {
            let pa = a.points[j];
            let pb = b.points[j];
            assert_eq!(pa.pair, pb.pair, "{label}: pt {j} pair");
            assert_eq!(
                pa.separation.to_bits(),
                pb.separation.to_bits(),
                "{label}: pt {j} sep"
            );
            assert_eq!(pa.point.x.to_bits(), pb.point.x.to_bits(), "{label}: pt {j} x");
            assert_eq!(pa.point.y.to_bits(), pb.point.y.to_bits(), "{label}: pt {j} y");
            assert_eq!(pa.point.z.to_bits(), pb.point.z.to_bits(), "{label}: pt {j} z");
        }
    }

    fn assert_sat_cache_eq(label: &str, a: SatCache, b: SatCache) {
        assert_eq!(a.kind, b.kind, "{label}: kind");
        assert_eq!(a.index_a, b.index_a, "{label}: index_a");
        assert_eq!(a.index_b, b.index_b, "{label}: index_b");
        assert_eq!(a.hit, b.hit, "{label}: hit");
        assert_eq!(
            a.separation.to_bits(),
            b.separation.to_bits(),
            "{label}: separation"
        );
    }

    fn octahedron(r: f32) -> Hull {
        let pts = [
            Vec3::new(r, 0.0, 0.0),
            Vec3::new(-r, 0.0, 0.0),
            Vec3::new(0.0, r, 0.0),
            Vec3::new(0.0, -r, 0.0),
            Vec3::new(0.0, 0.0, r),
            Vec3::new(0.0, 0.0, -r),
        ];
        let tris = [
            [0, 2, 4],
            [2, 1, 4],
            [1, 3, 4],
            [3, 0, 4],
            [2, 0, 5],
            [1, 2, 5],
            [3, 1, 5],
            [0, 3, 5],
        ];
        Hull::from_triangles(&pts, &tris).expect("valid octahedron")
    }

    fn run_wide_tri_hull_parity<W: SimdWide>(label: &str, hulls: &[Hull], tris: &[([Vec3; 3], bool)]) {
        let mut clip_ref = ClipBuffers::default();
        let mut clip_wide = ClipBuffers::default();
        let mut hcache = HullTriCache::default();

        for (hi, hull) in hulls.iter().enumerate() {
            assert!(hcache.prepare(hull, W::LANES));
            for (ti, &(tri, enable_spec)) in tris.iter().enumerate() {
                let plane = make_plane_from_points(tri[0], tri[1], tri[2]);
                let mut m_ref = LocalManifold::default();
                let mut m_wide = LocalManifold::default();
                let mut c_ref = SatCache::default();
                let mut c_wide = SatCache::default();

                collide_triangle_and_hull_with_plane(
                    &mut m_ref,
                    MAX_LOCAL_POINTS,
                    tri[0],
                    tri[1],
                    tri[2],
                    plane,
                    hull,
                    &mut c_ref,
                    enable_spec,
                    &mut clip_ref,
                );
                collide_triangle_and_hull_cached_wide::<W>(
                    &mut m_wide,
                    MAX_LOCAL_POINTS,
                    tri[0],
                    tri[1],
                    tri[2],
                    plane,
                    hull,
                    &mut hcache,
                    &mut c_wide,
                    enable_spec,
                    &mut clip_wide,
                );
                assert_tri_manifold_eq(&format!("{label} h={hi} t={ti} cold"), &m_ref, &m_wide);
                assert_sat_cache_eq(&format!("{label} h={hi} t={ti} cold"), c_ref, c_wide);

                // Second call with a slight shift exercises cached FaceA/FaceB/Edge/Backside paths.
                let shift = Vec3::new(0.002, -0.001, 0.0015);
                let tri2 = [tri[0] + shift, tri[1] + shift, tri[2] + shift];
                let plane2 = make_plane_from_points(tri2[0], tri2[1], tri2[2]);
                collide_triangle_and_hull_with_plane(
                    &mut m_ref,
                    MAX_LOCAL_POINTS,
                    tri2[0],
                    tri2[1],
                    tri2[2],
                    plane2,
                    hull,
                    &mut c_ref,
                    enable_spec,
                    &mut clip_ref,
                );
                collide_triangle_and_hull_cached_wide::<W>(
                    &mut m_wide,
                    MAX_LOCAL_POINTS,
                    tri2[0],
                    tri2[1],
                    tri2[2],
                    plane2,
                    hull,
                    &mut hcache,
                    &mut c_wide,
                    enable_spec,
                    &mut clip_wide,
                );
                assert_tri_manifold_eq(&format!("{label} h={hi} t={ti} warm"), &m_ref, &m_wide);
                assert_sat_cache_eq(&format!("{label} h={hi} t={ti} warm"), c_ref, c_wide);

                // Also verify build_triangle_and_hull_face_contact_cached_wide.
                build_triangle_and_hull_face_contact_with_plane(
                    &mut m_ref,
                    MAX_LOCAL_POINTS,
                    &tri,
                    plane,
                    hull,
                    &mut c_ref,
                    enable_spec,
                    &mut clip_ref,
                );
                build_triangle_and_hull_face_contact_cached_wide::<W>(
                    &mut m_wide,
                    MAX_LOCAL_POINTS,
                    &tri,
                    plane,
                    hull,
                    &mut hcache,
                    &mut c_wide,
                    enable_spec,
                    &mut clip_wide,
                );
                assert_tri_manifold_eq(&format!("{label} h={hi} t={ti} snap"), &m_ref, &m_wide);
                assert_sat_cache_eq(&format!("{label} h={hi} t={ti} snap"), c_ref, c_wide);
            }
        }
    }

    #[test]
    fn wide_triangle_hull_matches_scalar_bit_for_bit() {
        use crate::solver::wide::lanes::{ScalarW4, ScalarW8};

        struct Lcg(u64);
        impl Lcg {
            fn next_u32(&mut self) -> u32 {
                self.0 = self
                    .0
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (self.0 >> 32) as u32
            }
            fn range(&mut self, lo: f32, hi: f32) -> f32 {
                let u = (self.next_u32() >> 8) as f32 / ((1u32 << 24) as f32);
                lo + (hi - lo) * u
            }
            fn vec3(&mut self, lo: f32, hi: f32) -> Vec3 {
                Vec3::new(self.range(lo, hi), self.range(lo, hi), self.range(lo, hi))
            }
        }

        fn hex_prism(radius: f32, half_h: f32) -> Hull {
            // 12 vertices, 8 faces, 18 full edges: exercises multi-chunk W4 and W8 loops.
            let c60 = 0.5f32;
            let s60 = 0.866_025_4f32;
            let ring = [
                (radius, 0.0),
                (radius * c60, radius * s60),
                (-radius * c60, radius * s60),
                (-radius, 0.0),
                (-radius * c60, -radius * s60),
                (radius * c60, -radius * s60),
            ];
            let mut pts = Vec::with_capacity(12);
            for &(x, z) in &ring {
                pts.push(Vec3::new(x, -half_h, z));
            }
            for &(x, z) in &ring {
                pts.push(Vec3::new(x, half_h, z));
            }
            let mut tris = Vec::new();
            for i in 1..5u32 {
                tris.push([0, i, i + 1]);
                tris.push([6, 6 + i + 1, 6 + i]);
            }
            for i in 0..6u32 {
                let n = (i + 1) % 6;
                tris.push([i, 6 + i, 6 + n]);
                tris.push([i, 6 + n, n]);
            }
            Hull::from_triangles(&pts, &tris).expect("valid hex prism")
        }

        let hulls = [
            Hull::make_box(0.5, 0.5, 0.5),
            Hull::make_box(0.8, 0.3, 0.4),
            octahedron(0.6),
            hex_prism(0.4, 0.5),
        ];

        let mut rng = Lcg(0x7A1E_5A70_C0DE_BEEF);
        let mut tris = Vec::with_capacity(420);
        // Include exact-zero / negative-zero resting triangles to stress tie-breaking & sign bits.
        tris.push((
            [
                Vec3::new(-2.0, -0.5, -2.0),
                Vec3::new(-2.0, -0.5, 2.0),
                Vec3::new(2.0, -0.5, 2.0),
            ],
            true,
        ));
        tris.push((
            [
                Vec3::new(-0.0, -0.5, -0.0),
                Vec3::new(-0.0, -0.5, 1.0),
                Vec3::new(1.0, -0.5, 0.0),
            ],
            false,
        ));
        for i in 0..400 {
            let c = rng.vec3(-0.9, 0.9);
            let e1 = rng.vec3(-1.2, 1.2);
            let e2 = rng.vec3(-1.2, 1.2);
            if length_squared(cross(e1, e2)) < 1e-4 {
                continue;
            }
            tris.push(([c, c + e1, c + e2], i % 3 != 0));
        }

        run_wide_tri_hull_parity::<ScalarW4>("ScalarW4", &hulls, &tris);
        run_wide_tri_hull_parity::<ScalarW8>("ScalarW8", &hulls, &tris);

        // det-scan: allow(arch_cfg): test SSE2 and AVX2 triangle-hull parity on x86_64
        #[cfg(target_arch = "x86_64")]
        {
            use crate::solver::wide::lanes::is_avx2_available;
            use crate::solver::wide::lanes::sse2::Sse2W4;
            run_wide_tri_hull_parity::<Sse2W4>("Sse2W4", &hulls, &tris);
            if is_avx2_available() {
                #[target_feature(enable = "avx2")]
                #[allow(unsafe_code)]
                // SAFETY: called only after `is_avx2_available()` returns true.
                unsafe fn run_avx2(hulls: &[Hull], tris: &[([Vec3; 3], bool)]) {
                    use crate::solver::wide::lanes::avx2::Avx2W8;
                    run_wide_tri_hull_parity::<Avx2W8>("Avx2W8", hulls, tris);
                }
                // SAFETY: guarded by `is_avx2_available()` above.
                #[allow(unsafe_code)]
                unsafe {
                    run_avx2(&hulls, &tris);
                }
            }
        }
        // det-scan: allow(arch_cfg): test NEON triangle-hull parity on aarch64
        #[cfg(target_arch = "aarch64")]
        {
            use crate::solver::wide::lanes::neon::NeonW4;
            run_wide_tri_hull_parity::<NeonW4>("NeonW4", &hulls, &tris);
        }
    }
}
