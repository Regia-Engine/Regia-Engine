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
use super::hull::{Capsule, Hull, Sphere};
use super::manifold::{
    ClipVertex, FeatureOwner, FeaturePair, LocalManifold, MAX_CLIP_POINTS, MAX_LOCAL_POINTS, SatCache,
    SeparatingAxis, SeparatingFeature, clip_polygon, find_incident_face, flip_pair, make_feature_pair,
};
use super::vec_math::{
    FLT_EPSILON, FLT_MAX, FLT_MIN, LINEAR_SLOP, MESH_REST_OFFSET, Plane, SPECULATIVE_DISTANCE, Transform,
    Vec3, abs_f, cross, distance_squared, dot, length_squared, lerp, line_distance,
    make_plane_from_normal_and_point, max_f, min_f, mul_add, mul_sub, normalize, plane_separation, sqrt_f,
};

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

/// Closest point on triangle `(a, b, c)` to `p` (`b3ClosestPointOnTriangle`, Ericson RTCD p. 141).
pub fn closest_point_on_triangle(a: Vec3, b: Vec3, c: Vec3, p: Vec3) -> TrianglePoint {
    let ab = b - a;
    let ac = c - a;
    let ap = p - a;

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

            if max_f(cab * cab, dab * dab) < squared_tolerance * length_squared(tri_edge) {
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

    let buffer1 = &mut clip.front[..MAX_CLIP_POINTS];
    let buffer2 = &mut clip.back[..MAX_CLIP_POINTS];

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
        debug_assert!(point_count <= MAX_CLIP_POINTS);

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
    manifold.point_count = 0;

    let triangle_data = TriangleData {
        v1: triangle[0],
        v2: triangle[1],
        v3: triangle[2],
        e1: triangle[1] - triangle[0],
        e2: triangle[2] - triangle[1],
        e3: triangle[0] - triangle[2],
        plane: make_plane_from_points(triangle[0], triangle[1], triangle[2]),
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
    manifold.point_count = 0;
    manifold.feature = TriangleFeature::None as u8;

    if capacity < 4 {
        return;
    }

    let triangle_plane = make_plane_from_points(v1, v2, v3);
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

    let face_query_a = query_triangle_face(&triangle, hull_b);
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

#[cfg(test)]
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
}
