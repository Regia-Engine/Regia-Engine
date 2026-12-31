// SPDX-License-Identifier: MIT
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit
// c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3), src/convex_manifold.c.
// SPDX-FileCopyrightText: 2026 Erin Catto. SPDX-License-Identifier: MIT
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
// ADR-14217. Mark: adapt. Ported: the scalar convex manifolds of convex_manifold.c, the
// B3_MAX_MANIFOLD_POINTS == 4 point reduction, and the B3_SIMD_NONE separating axis query of
// convex_manifold_wide.inl. Named issues:
// - The manifold's point capacity is the fixed array length instead of a parameter, so the
//   capacity early-outs are gone.
// - The scalar separating axis query replaces the SIMD width dispatch (the AtWidth entry points
//   only pick a SIMD width). Its support search embeds the vertex index in the low 7 mantissa bits
//   exactly like the wide search, over the real vertex count instead of padded lanes; the padding
//   lanes never win, so the chosen vertex is the same.
// - Manifold points are written whole: the triangle index, triangle feature and mesh flags of a
//   convex point are zero instead of whatever an earlier query left in the slot.
// - Cached SAT indices out of range for the current hulls fall through to the full query instead
//   of asserting; query indices out of range build no contact.
// - Clipping truncates the polygon to MAX_CLIP_POINTS after every side plane (the source asserts
//   that bound), so the double-length clip buffers cannot overflow.
// - If the four-point footprint misses the supporting corner by more than linear slop, retain
//   that corner as a solver point (ADR-15939).

//! Convex pair manifolds: spheres, capsules and half-edge hulls, in frame A.

use core::cell::RefCell;

use super::distance::{DistanceInput, ShapeProxy, SimplexCache, shape_distance};
use super::hull::{Capsule, Hull, MAX_HULL_FACES, MAX_HULL_HALF_EDGES, MAX_HULL_VERTICES, Sphere};
use super::manifold::{
    AxisQuery, ClipVertex, FeatureOwner, FeaturePair, LocalManifold, LocalManifoldPoint, MAX_CLIP_POINTS,
    SatCache, SeparatingAxis, SeparatingFeature, clip_polygon, find_incident_face, flip_pair,
    make_feature_pair,
};
use super::vec_math::{
    FLT_EPSILON, FLT_MAX, FLT_MIN, LINEAR_SLOP, MIN_CAPSULE_LENGTH, PARALLEL_EDGE_TOL, Plane,
    SPECULATIVE_DISTANCE, SegmentDistanceResult, Transform, Vec3, abs_f, abs_v, arbitrary_perp, cross,
    distance, dot, get_length_and_normalize, inv_mul_mv, inv_rotate_vector, inv_transform_point,
    invert_transform, length, length_squared, lerp, line_distance, make_matrix_from_quat,
    make_plane_from_normal_and_point, max_f, min_f, mul_add, mul_mv, mul_sub, normalize, plane_separation,
    point_to_segment_distance, rotate_vector, segment_distance, sqrt_f, transform_point,
};

/// Box3D's `B3_NULL_INDEX`.
const NULL_INDEX: i32 = -1;

/// Clip buffers hold one clip's output: at most twice its input of `MAX_CLIP_POINTS`.
const CLIP_BUFFER_LEN: usize = 2 * MAX_CLIP_POINTS;

/// Working space of one face clip. Every read stays inside the prefix the same clip wrote, so the
/// buffers are never cleared.
struct FaceScratch {
    front: [ClipVertex; CLIP_BUFFER_LEN],
    back: [ClipVertex; CLIP_BUFFER_LEN],
    points: [LocalManifoldPoint; MAX_CLIP_POINTS],
}

thread_local! {
    /// Clearing several kilobytes costs more than a typical four-sided clip, so each thread keeps one
    /// set for all of its face contacts. It lives in thread-local storage, not on the heap, so a step
    /// allocates nothing for it.
    static FACE_SCRATCH: RefCell<FaceScratch> = RefCell::new(FaceScratch {
        front: [ClipVertex::default(); CLIP_BUFFER_LEN],
        back: [ClipVertex::default(); CLIP_BUFFER_LEN],
        points: [LocalManifoldPoint::default(); MAX_CLIP_POINTS],
    });
}

/// Mantissa bits that carry the vertex index in the support search (128 vertices).
const HULL_BIT_COUNT: u32 = 7;
const HULL_INDEX_MASK: u32 = (1 << HULL_BIT_COUNT) - 1;

/// Below this `1 - c^2` an edge arc is too degenerate for the inscribed-sphere bound.
const PARALLEL_TOL: f32 = 1.0e-4;

/// Edge pair tests needed before the probe culling pass pays for itself.
const EDGE_PROBE_MIN_TESTS: usize = 10;

/// Most full edges a hull can have.
const MAX_HULL_FULL_EDGES: usize = MAX_HULL_HALF_EDGES / 2 + 1;

/// A manifold point with the mesh fields zeroed.
#[inline]
fn manifold_point(point: Vec3, separation: f32, pair: FeaturePair) -> LocalManifoldPoint {
    LocalManifoldPoint {
        point,
        separation,
        pair,
        ..LocalManifoldPoint::default()
    }
}

/// `i` as an index below `len`, or `None` for null and out-of-range indices.
#[inline]
fn checked_index(i: i32, len: usize) -> Option<usize> {
    if i < 0 {
        return None;
    }
    let i = i as usize;
    if i < len { Some(i) } else { None }
}

/// True when both closest-point fractions lie on their segments (`b3IsWithinSegments`).
#[inline]
fn is_within_segments(result: &SegmentDistanceResult) -> bool {
    (0.0 <= result.fraction1 && result.fraction1 <= 1.0)
        && (0.0 <= result.fraction2 && result.fraction2 <= 1.0)
}

/// A capsule segment vertex for clipping, tagged with its end index.
#[inline]
fn segment_vertex(position: Vec3, end: usize) -> ClipVertex {
    ClipVertex {
        position,
        separation: 0.0,
        pair: make_feature_pair(FeatureOwner::ShapeA, end, FeatureOwner::ShapeA, end),
    }
}

/// Keeps the part of `segment` behind `plane` in place and returns its vertex count
/// (`b3ClipSegment`). The separation of a new vertex is left as it was.
fn clip_segment(segment: &mut [ClipVertex; 2], plane: Plane) -> usize {
    let mut vertex_count = 0;
    let vertex1 = segment[0];
    let vertex2 = segment[1];

    let distance1 = plane_separation(plane, vertex1.position);
    let distance2 = plane_separation(plane, vertex2.position);

    if distance1 <= 0.0 {
        segment[vertex_count] = vertex1;
        vertex_count += 1;
    }
    if distance2 <= 0.0 {
        segment[vertex_count] = vertex2;
        vertex_count += 1;
    }

    // Opposite sides: one vertex was kept, so the crossing lands in slot 1.
    if distance1 * distance2 < 0.0 {
        let t = distance1 / (distance1 - distance2);
        segment[vertex_count].position = (1.0 - t) * vertex1.position + t * vertex2.position;
        segment[vertex_count].pair = if distance1 > 0.0 {
            vertex1.pair
        } else {
            vertex2.pair
        };
        vertex_count += 1;
    }

    vertex_count
}

/// Clips `segment` against the side planes of a hull face; 2 when it survives, else 0
/// (`b3ClipSegmentToHullFace`).
fn clip_segment_to_hull_face(segment: &mut [ClipVertex; 2], hull: &Hull, ref_face: usize) -> usize {
    let ref_plane = hull.planes[ref_face];
    let first = hull.faces[ref_face].edge as usize;
    let mut edge_index = first;

    loop {
        let edge = hull.edges[edge_index];
        let next_edge_index = edge.next as usize;
        let next = hull.edges[next_edge_index];

        let vertex1 = hull.points[edge.origin as usize];
        let vertex2 = hull.points[next.origin as usize];
        let tangent = normalize(vertex2 - vertex1);
        let binormal = cross(tangent, ref_plane.normal);

        let point_count = clip_segment(segment, make_plane_from_normal_and_point(binormal, vertex1));
        if point_count < 2 {
            return 0;
        }

        edge_index = next_edge_index;
        if edge_index == first {
            break;
        }
    }

    2
}

/// Index of the point farthest along `axis`, measured from the first point (`b3GetPointSupport`).
fn get_point_support(points: &[Vec3], axis: Vec3) -> usize {
    let origin = points[0];
    let mut max_index = 0;
    let mut max_projection = 0.0;

    for (index, &point) in points.iter().enumerate().skip(1) {
        let projection = dot(point - origin, axis);
        if projection > max_projection {
            max_index = index;
            max_projection = projection;
        }
    }

    max_index
}

/// The hull vertex farthest along `direction`, lowest index on ties (`b3FindHullSupportVertex`).
fn find_hull_support_vertex(hull: &Hull, direction: Vec3) -> usize {
    let mut best_index = 0;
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

/// The hull face whose normal is most aligned with `direction` (`b3FindHullSupportFace`).
fn find_hull_support_face(hull: &Hull, direction: Vec3) -> usize {
    let mut best_index = 0;
    let mut best_dot = -FLT_MAX;

    for (index, plane) in hull.planes.iter().enumerate() {
        let d = dot(plane.normal, direction);
        if d > best_dot {
            best_dot = d;
            best_index = index;
        }
    }

    best_index
}

/// The hull face that best separates the capsule segment (`b3QueryFaceDirectionHullAndCapsule`).
fn query_face_direction_hull_and_capsule(
    hull: &Hull,
    capsule: &Capsule,
    capsule_transform: Transform,
) -> SeparatingAxis {
    let mut max_face_index = 0;
    let mut max_vertex_index = 0;
    let mut max_face_separation = -FLT_MAX;

    let capsule_points = [
        transform_point(capsule_transform, capsule.center1),
        transform_point(capsule_transform, capsule.center2),
    ];

    for (face_index, &plane) in hull.planes.iter().enumerate() {
        let vertex_index = get_point_support(&capsule_points, -plane.normal);
        let support = capsule_points[vertex_index];
        let separation = plane_separation(plane, support);
        if separation > max_face_separation {
            max_vertex_index = vertex_index;
            max_face_index = face_index;
            max_face_separation = separation;
        }
    }

    let normal = hull
        .planes
        .get(max_face_index)
        .map_or(Vec3::ZERO, |plane| plane.normal);
    SeparatingAxis {
        normal,
        separation: max_face_separation,
        index_a: max_face_index as u8 as i32,
        index_b: max_vertex_index as u8 as i32,
        kind: SeparatingFeature::Invalid,
    }
}

/// The hull edge whose cross with the capsule segment best separates them
/// (`b3QueryEdgeDirectionHullAndCapsule`).
fn query_edge_direction_hull_and_capsule(
    hull: &Hull,
    capsule: &Capsule,
    capsule_transform: Transform,
) -> SeparatingAxis {
    let mut max_normal = Vec3::ZERO;
    let mut max_separation = -FLT_MAX;
    let mut max_index_a = NULL_INDEX;
    let mut max_index_b = NULL_INDEX;

    let p_a = transform_point(capsule_transform, capsule.center1);
    let q_a = transform_point(capsule_transform, capsule.center2);
    let e_a = q_a - p_a;

    let squared_tolerance = PARALLEL_EDGE_TOL * PARALLEL_EDGE_TOL;

    for index in (0..hull.edges.len()).step_by(2) {
        let edge = hull.edges[index];
        let twin = hull.edges[index + 1];

        let q_b = hull.points[twin.origin as usize];
        let u_b = hull.planes[edge.face as usize].normal;
        let v_b = hull.planes[twin.face as usize].normal;

        // A lone segment is a great circle through the origin on the Gauss map, so the arc overlap
        // test reduces to a sign change against its plane.
        let cba = dot(u_b, e_a);
        let dba = dot(v_b, e_a);

        if cba * dba < 0.0 {
            // Nearly parallel edges give separations at the noise floor.
            if max_f(cba * cba, dba * dba) < squared_tolerance * length_squared(e_a) {
                continue;
            }

            // The axis lands between two face normals of the hull, so it points from the hull to
            // the capsule without orienting by centers.
            let t = cba / (cba - dba);
            let axis = normalize(lerp(u_b, v_b, t));
            let separation = dot(axis, q_a - q_b);

            if separation > max_separation {
                max_normal = axis;
                max_separation = separation;
                max_index_a = 0;
                max_index_b = index as i32;
            }
        }
    }

    SeparatingAxis {
        normal: max_normal,
        separation: max_separation,
        index_a: max_index_a,
        index_b: max_index_b,
        kind: SeparatingFeature::Invalid,
    }
}

/// Two spheres (`b3CollideSpheres`). Leaves `point_count` untouched when separated.
pub fn collide_spheres(
    manifold: &mut LocalManifold,
    sphere_a: &Sphere,
    sphere_b: &Sphere,
    transform_b_to_a: Transform,
) {
    let center1 = sphere_a.center;
    let center2 = transform_point(transform_b_to_a, sphere_b.center);

    let total_radius = sphere_a.radius + sphere_b.radius;
    let max_distance = total_radius + SPECULATIVE_DISTANCE;
    let offset = center2 - center1;
    let distance_sq = length_squared(offset);

    if distance_sq > max_distance * max_distance {
        return;
    }

    let mut normal = Vec3::new(0.0, 1.0, 0.0);
    let distance = sqrt_f(distance_sq);
    if distance * distance > 1000.0 * FLT_MIN {
        normal = (1.0 / distance) * offset;
    }

    // Contact at the midpoint: 0.5 * (((c1 + rA*n) + c2) - rB*n).
    let point = 0.5
        * mul_sub(
            mul_add(center1, sphere_a.radius, normal) + center2,
            sphere_b.radius,
            normal,
        );

    manifold.normal = normal;
    manifold.point_count = 1;
    manifold.points[0] = manifold_point(point, distance - total_radius, FeaturePair::SINGLE);
}

/// A capsule and a sphere (`b3CollideCapsuleAndSphere`).
pub fn collide_capsule_and_sphere(
    manifold: &mut LocalManifold,
    capsule_a: &Capsule,
    sphere_b: &Sphere,
    transform_b_to_a: Transform,
) {
    manifold.point_count = 0;

    let center = transform_point(transform_b_to_a, sphere_b.center);
    let center1 = capsule_a.center1;
    let center2 = capsule_a.center2;

    let total_radius = sphere_b.radius + capsule_a.radius;
    let max_distance = total_radius + SPECULATIVE_DISTANCE;

    let closest_point = point_to_segment_distance(center1, center2, center);
    let offset = center - closest_point;
    let distance_sq = length_squared(offset);

    if distance_sq > max_distance * max_distance {
        return;
    }

    let mut normal = Vec3::new(0.0, 1.0, 0.0);
    let distance = sqrt_f(distance_sq);
    if distance * distance > 1000.0 * FLT_MIN {
        normal = (1.0 / distance) * offset;
    }

    // Contact at the midpoint: 0.5 * (((center - rB*n) + closest) + rA*n).
    let point = 0.5
        * mul_add(
            mul_sub(center, sphere_b.radius, normal) + closest_point,
            capsule_a.radius,
            normal,
        );

    manifold.normal = normal;
    manifold.point_count = 1;
    manifold.points[0] = manifold_point(point, distance - total_radius, FeaturePair::SINGLE);
}

/// A hull and a sphere (`b3CollideHullAndSphere`).
pub fn collide_hull_and_sphere(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    sphere_b: &Sphere,
    transform_b_to_a: Transform,
    cache: &mut SimplexCache,
) {
    manifold.point_count = 0;

    let center = transform_point(transform_b_to_a, sphere_b.center);
    let center_points = [center];

    let distance_input = DistanceInput {
        proxy_a: ShapeProxy::new(&hull_a.points, 0.0),
        proxy_b: ShapeProxy::new(&center_points, 0.0),
        transform: Transform::IDENTITY,
        use_radii: false,
    };

    let radius_a = 0.0;
    let radius_b = sphere_b.radius;
    let radius = radius_a + radius_b;

    let distance_output = shape_distance(&distance_input, cache, None);

    if distance_output.distance > radius + SPECULATIVE_DISTANCE {
        *cache = SimplexCache::default();
        return;
    }

    if distance_output.distance > 100.0 * FLT_EPSILON {
        // Shallow: the closest points give the normal.
        let normal = normalize(distance_output.point_b - distance_output.point_a);

        // cA projects the sphere center onto the hull; cB is the deepest sphere point.
        let c_a = mul_add(
            center,
            radius_a - dot(center - distance_output.point_a, normal),
            normal,
        );
        let c_b = mul_sub(center, radius_b, normal);
        let point = lerp(c_a, c_b, 0.5);

        manifold.normal = normal;
        manifold.point_count = 1;
        manifold.points[0] = manifold_point(point, distance_output.distance - radius, FeaturePair::SINGLE);
    } else {
        // Deep: the face plane the center is farthest above.
        let mut best_index = 0;
        let mut best_distance = -FLT_MAX;

        for (index, &plane) in hull_a.planes.iter().enumerate() {
            let d = plane_separation(plane, center);
            if d > best_distance {
                best_index = index;
                best_distance = d;
            }
        }

        let Some(best_plane) = hull_a.planes.get(best_index) else {
            return;
        };
        let normal = best_plane.normal;

        let c_a = mul_add(
            center,
            radius_a - dot(center - distance_output.point_a, normal),
            normal,
        );
        let c_b = mul_sub(center, radius_b, normal);
        let point = lerp(c_a, c_b, 0.5);

        manifold.normal = normal;
        manifold.point_count = 1;
        manifold.points[0] = manifold_point(point, best_distance - radius, FeaturePair::SINGLE);
    }
}

/// Two capsules (`b3CollideCapsules`).
pub fn collide_capsules(
    manifold: &mut LocalManifold,
    capsule_a: &Capsule,
    capsule_b: &Capsule,
    transform_b_to_a: Transform,
) {
    manifold.point_count = 0;

    let center_a1 = capsule_a.center1;
    let center_a2 = capsule_a.center2;
    let center_b1 = transform_point(transform_b_to_a, capsule_b.center1);
    let center_b2 = transform_point(transform_b_to_a, capsule_b.center2);

    let radius = capsule_a.radius + capsule_b.radius;
    let max_distance = radius + SPECULATIVE_DISTANCE;

    let result = segment_distance(center_a1, center_a2, center_b1, center_b2);
    let offset = result.point2 - result.point1;
    let distance_squared = length_squared(offset);
    let min_distance = 0.01 * LINEAR_SLOP;

    if distance_squared > max_distance * max_distance || distance_squared < min_distance * min_distance {
        return;
    }

    let (length_a, edge_a) = get_length_and_normalize(center_a2 - center_a1);
    if length_a < MIN_CAPSULE_LENGTH {
        return;
    }

    let (length_b, edge_b) = get_length_and_normalize(center_b2 - center_b1);
    if length_b < MIN_CAPSULE_LENGTH {
        return;
    }

    // Parallel edges: |eA x eB| = sin(alpha).
    let alpha_tol = 0.05;
    let alpha_tol_sqr = alpha_tol * alpha_tol;
    let axis = cross(edge_a, edge_b);

    // Nearly parallel capsules get two points from clipping B against the end planes of A.
    if length_squared(axis) < alpha_tol_sqr {
        let planes_a = [
            Plane {
                normal: -edge_a,
                offset: -dot(edge_a, capsule_a.center1),
            },
            Plane {
                normal: edge_a,
                offset: dot(edge_a, capsule_a.center2),
            },
        ];

        let mut vertices_b = [segment_vertex(center_b1, 0), segment_vertex(center_b2, 1)];

        let mut point_count = clip_segment(&mut vertices_b, planes_a[0]);
        if point_count == 2 {
            point_count = clip_segment(&mut vertices_b, planes_a[1]);
        }

        if point_count == 2 {
            let closest_point1 = point_to_segment_distance(center_a1, center_a2, vertices_b[0].position);
            let closest_point2 = point_to_segment_distance(center_a1, center_a2, vertices_b[1].position);

            let distance1 = distance(closest_point1, vertices_b[0].position);
            let distance2 = distance(closest_point2, vertices_b[1].position);
            if distance1 <= radius && distance2 <= radius {
                // The normals below divide by these distances.
                if distance1 < min_distance || distance2 < min_distance {
                    return;
                }

                let normal1 = (1.0 / distance1) * (vertices_b[0].position - closest_point1);
                let normal2 = (1.0 / distance2) * (vertices_b[1].position - closest_point2);
                let normal = normalize(normal1 + normal2);
                let radius_a = capsule_a.radius;
                let radius_b = capsule_b.radius;

                // Contact at the midpoint: 0.5 * (((vB + rA*nK) + cP) - rB*n).
                let point1 = 0.5
                    * mul_sub(
                        mul_add(vertices_b[0].position, radius_a, normal1) + closest_point1,
                        radius_b,
                        normal,
                    );
                let point2 = 0.5
                    * mul_sub(
                        mul_add(vertices_b[1].position, radius_a, normal2) + closest_point2,
                        radius_b,
                        normal,
                    );

                manifold.normal = normal;
                manifold.point_count = 2;
                manifold.points[0] = manifold_point(point1, distance1 - radius, vertices_b[0].pair);
                manifold.points[1] = manifold_point(point2, distance2 - radius, vertices_b[1].pair);
                return;
            }
        }
    }

    let (distance, normal) = get_length_and_normalize(offset);
    // Contact at the midpoint: 0.5 * (((p1 + rA*n) + p2) - rB*n).
    let point = 0.5
        * mul_sub(
            mul_add(result.point1, capsule_a.radius, normal) + result.point2,
            capsule_b.radius,
            normal,
        );

    manifold.normal = normal;
    manifold.point_count = 1;
    manifold.points[0] = manifold_point(point, distance - radius, FeaturePair::SINGLE);
}

/// Two points from clipping the capsule segment to the query's hull face
/// (`b3BuildHullFaceAndCapsuleContact`).
fn build_hull_face_and_capsule_contact(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    capsule_b: &Capsule,
    transform_b_to_a: Transform,
    query: SeparatingAxis,
) -> bool {
    let Some(ref_face) = checked_index(query.index_a, hull_a.planes.len()) else {
        return false;
    };
    let ref_plane = hull_a.planes[ref_face];

    let mut segment_b = [
        segment_vertex(transform_point(transform_b_to_a, capsule_b.center1), 0),
        segment_vertex(transform_point(transform_b_to_a, capsule_b.center2), 1),
    ];

    let point_count = clip_segment_to_hull_face(&mut segment_b, hull_a, ref_face);
    if point_count < 2 {
        return false;
    }

    let distance1 = plane_separation(ref_plane, segment_b[0].position);
    let distance2 = plane_separation(ref_plane, segment_b[1].position);

    if distance1 <= SPECULATIVE_DISTANCE || distance2 <= SPECULATIVE_DISTANCE {
        let normal = ref_plane.normal;
        let point1 = mul_sub(
            segment_b[0].position,
            0.5 * (distance1 + capsule_b.radius),
            normal,
        );
        let point2 = mul_sub(
            segment_b[1].position,
            0.5 * (distance2 + capsule_b.radius),
            normal,
        );

        manifold.normal = normal;
        manifold.point_count = 2;
        manifold.points[0] = manifold_point(point1, distance1 - capsule_b.radius, segment_b[0].pair);
        manifold.points[1] = manifold_point(point2, distance2 - capsule_b.radius, segment_b[1].pair);
        return true;
    }

    false
}

/// One point between the query's hull edge and the capsule segment
/// (`b3BuildHullAndCapsuleEdgeContact`).
fn build_hull_and_capsule_edge_contact(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    capsule_b: &Capsule,
    transform_b_to_a: Transform,
    query: SeparatingAxis,
) -> bool {
    let pc = transform_point(transform_b_to_a, capsule_b.center1);
    let qc = transform_point(transform_b_to_a, capsule_b.center2);
    let ec = qc - pc;

    let Some(edge_index) = checked_index(query.index_b, hull_a.edges.len()) else {
        return false;
    };
    let edge2 = hull_a.edges[edge_index];
    let twin2 = hull_a.edges[edge2.twin as usize];
    let ph = hull_a.points[edge2.origin as usize];
    let qh = hull_a.points[twin2.origin as usize];
    let eh = qh - ph;

    let normal = query.normal;

    let result = line_distance(ph, eh, pc, ec);

    if !is_within_segments(&result) {
        return false;
    }

    let point = 0.5 * (mul_sub(result.point1, capsule_b.radius, normal) + result.point2);
    let separation = dot(normal, result.point2 - result.point1);

    manifold.normal = normal;
    manifold.point_count = 1;
    let pair = make_feature_pair(
        FeatureOwner::ShapeA,
        query.index_a as u8 as usize,
        FeatureOwner::ShapeB,
        query.index_b as u8 as usize,
    );
    manifold.points[0] = manifold_point(point, separation - capsule_b.radius, pair);
    true
}

/// A hull and a capsule (`b3CollideHullAndCapsule`).
pub fn collide_hull_and_capsule(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    capsule_b: &Capsule,
    transform_b_to_a: Transform,
    cache: &mut SimplexCache,
) {
    manifold.point_count = 0;

    let capsule_points = [capsule_b.center1, capsule_b.center2];
    let distance_input = DistanceInput {
        proxy_a: ShapeProxy::new(&hull_a.points, 0.0),
        proxy_b: ShapeProxy::new(&capsule_points, 0.0),
        transform: transform_b_to_a,
        use_radii: false,
    };

    let distance_output = shape_distance(&distance_input, cache, None);

    if distance_output.distance > capsule_b.radius + SPECULATIVE_DISTANCE {
        *cache = SimplexCache::default();
        return;
    }

    if distance_output.distance > 100.0 * FLT_EPSILON {
        // Shallow: the closest points give the normal.
        let delta = distance_output.normal;
        let ref_face = find_hull_support_face(hull_a, delta);
        let Some(&ref_plane) = hull_a.planes.get(ref_face) else {
            return;
        };

        // Two points when the closest-point direction is nearly the face normal.
        let k_tolerance = 0.998;
        if abs_f(dot(ref_plane.normal, delta)) > k_tolerance {
            let mut vertices_b = [
                segment_vertex(transform_point(transform_b_to_a, capsule_b.center1), 0),
                segment_vertex(transform_point(transform_b_to_a, capsule_b.center2), 1),
            ];

            let point_count = clip_segment_to_hull_face(&mut vertices_b, hull_a, ref_face);

            if point_count == 2 {
                let distance1 = plane_separation(ref_plane, vertices_b[0].position);
                let distance2 = plane_separation(ref_plane, vertices_b[1].position);
                if distance1 <= capsule_b.radius + SPECULATIVE_DISTANCE
                    || distance2 <= capsule_b.radius + SPECULATIVE_DISTANCE
                {
                    let normal = ref_plane.normal;
                    let point1 = mul_sub(
                        vertices_b[0].position,
                        0.5 * (capsule_b.radius + distance1),
                        normal,
                    );
                    let point2 = mul_sub(
                        vertices_b[1].position,
                        0.5 * (capsule_b.radius + distance2),
                        normal,
                    );

                    manifold.normal = normal;
                    manifold.point_count = 2;
                    manifold.points[0] =
                        manifold_point(point1, distance1 - capsule_b.radius, vertices_b[0].pair);
                    manifold.points[1] =
                        manifold_point(point2, distance2 - capsule_b.radius, vertices_b[1].pair);
                    return;
                }
            }
        }

        let point =
            0.5 * (mul_sub(distance_output.point_a, capsule_b.radius, delta) + distance_output.point_b);

        manifold.normal = delta;
        manifold.point_count = 1;
        manifold.points[0] = manifold_point(
            point,
            distance_output.distance - capsule_b.radius,
            FeaturePair::SINGLE,
        );
        return;
    }

    // Deep: SAT over the hull faces and the hull edges crossed with the segment.
    let face_query = query_face_direction_hull_and_capsule(hull_a, capsule_b, transform_b_to_a);
    if face_query.separation > capsule_b.radius {
        return;
    }

    let edge_query = query_edge_direction_hull_and_capsule(hull_a, capsule_b, transform_b_to_a);
    if edge_query.separation > capsule_b.radius {
        return;
    }

    let mut face_separation = face_query.separation - capsule_b.radius;
    build_hull_face_and_capsule_contact(manifold, hull_a, capsule_b, transform_b_to_a, face_query);
    if manifold.point_count == 2 {
        // The clipped separation.
        face_separation = min_f(manifold.points[0].separation, manifold.points[1].separation);
    }

    if edge_query.index_a == NULL_INDEX {
        return;
    }

    // The face contact can be empty when the face does not realize the minimum penetration.
    let edge_separation = edge_query.separation - capsule_b.radius;
    if manifold.point_count == 0 || edge_separation > face_separation + LINEAR_SLOP {
        build_hull_and_capsule_edge_contact(manifold, hull_a, capsule_b, transform_b_to_a, edge_query);
    }
}

/// Copies up to four of `points[..count]` into the manifold: the deepest touching extreme point,
/// the farthest from it, then the largest triangle, then the most area outside it
/// (`b3ReduceManifoldPoints`, the four-point build). Reorders `points`.
pub(crate) fn reduce_manifold_points(
    manifold: &mut LocalManifold,
    points: &mut [LocalManifoldPoint],
    count: usize,
) {
    if count <= 4 {
        manifold.points[..count].copy_from_slice(&points[..count]);
        manifold.point_count = count;
        return;
    }

    // An intact incident polygon is made entirely of material corners. On a clipped
    // edge/edge patch the overlap footprint can migrate, so preserve its area-based selection.
    if !points[..count]
        .iter()
        .all(|p| p.pair.owner1 == FeatureOwner::ShapeB as u8 && p.pair.owner2 == FeatureOwner::ShapeB as u8)
    {
        reduce_contact_footprint(manifold, points, count);
        return;
    }
    let mut deepest = points[0];
    for point in &points[1..count] {
        if point.separation < deepest.separation {
            deepest = *point;
        }
    }
    reduce_contact_footprint(manifold, points, count);
    if manifold.point_count == 0
        || manifold
            .points()
            .iter()
            .any(|p| p.separation <= deepest.separation + LINEAR_SLOP)
    {
        return;
    }

    // Keep an existing footprint when it represents the support within slop. Otherwise replace
    // its nearest sample in the contact plane, preserving its more distant moment arms.
    if manifold.point_count < 4 {
        manifold.points[manifold.point_count] = deepest;
        manifold.point_count += 1;
    } else {
        let normal = manifold.normal;
        let mut closest = 0;
        let mut min_dist = FLT_MAX;
        for (i, point) in manifold.points().iter().enumerate() {
            let d = point.point - deepest.point;
            let dist = length_squared(mul_sub(d, dot(d, normal), normal));
            if dist < min_dist {
                closest = i;
                min_dist = dist;
            }
        }
        manifold.points[closest] = deepest;
    }
}

fn reduce_contact_footprint(
    manifold: &mut LocalManifold,
    points: &mut [LocalManifoldPoint],
    mut count: usize,
) {
    let normal = manifold.normal;
    let tol_sqr = SPECULATIVE_DISTANCE * SPECULATIVE_DISTANCE;

    // The bias gives a pecking order so near-equal candidates do not flicker between steps.
    let bias = 0.95;

    // Step 1: the extreme touching point.
    let mut best_index = None;
    let mut best_score = -FLT_MAX;

    let search_direction = arbitrary_perp(normal);
    for (index, pt) in points[..count].iter().enumerate() {
        if pt.separation > SPECULATIVE_DISTANCE {
            continue;
        }

        let score = -pt.separation + dot(search_direction, pt.point);
        if bias * score > best_score {
            best_index = Some(index);
            best_score = score;
        }
    }

    let Some(first) = best_index else {
        manifold.point_count = 0;
        return;
    };

    manifold.points[0] = points[first];
    manifold.point_count = 1;
    points[first] = points[count - 1];
    count -= 1;

    let a = manifold.points[0].point;

    // Step 2: the farthest point in the contact plane, deeper points weighted up.
    best_score = 0.0;
    best_index = None;

    for (index, pt) in points[..count].iter().enumerate() {
        let d = pt.point - a;
        let v = mul_sub(d, dot(d, normal), normal);
        let distance_squared = length_squared(v);
        let separation = max_f(0.0, -pt.separation);
        let score = distance_squared + 4.0 * separation * separation;
        if bias * score > best_score {
            best_score = score;
            best_index = Some(index);
        }
    }

    if best_score < tol_sqr {
        return;
    }
    let Some(second) = best_index else {
        return;
    };

    manifold.points[1] = points[second];
    manifold.point_count = 2;
    points[second] = points[count - 1];
    count -= 1;

    let b = manifold.points[1].point;

    // Step 3: the point making the largest triangle.
    best_score = tol_sqr;
    best_index = None;
    let mut best_signed_area = 0.0;
    let ba = b - a;
    for (index, pt) in points[..count].iter().enumerate() {
        let signed_area = dot(normal, cross(ba, pt.point - a));
        let score = abs_f(signed_area);
        if bias * score >= best_score {
            best_score = score;
            best_index = Some(index);
            best_signed_area = signed_area;
        }
    }

    let Some(third) = best_index else {
        return;
    };

    manifold.points[2] = points[third];
    manifold.point_count = 3;
    points[third] = points[count - 1];
    count -= 1;

    let c = manifold.points[2].point;

    // Step 4: the point adding the most area outside the triangle.
    best_score = tol_sqr;
    best_index = None;
    let sign = if best_signed_area < 0.0 { -1.0 } else { 1.0 };
    for (index, pt) in points[..count].iter().enumerate() {
        let p = pt.point;
        let u1 = sign * dot(normal, cross(p - a, ba));
        let u2 = sign * dot(normal, cross(p - b, c - b));
        let u3 = sign * dot(normal, cross(p - c, a - c));
        let score = max_f(u1, max_f(u2, u3));

        if bias * score > best_score {
            best_score = score;
            best_index = Some(index);
        }
    }

    if let Some(fourth) = best_index {
        manifold.points[manifold.point_count] = points[fourth];
        manifold.point_count += 1;
    }
}

/// The incident face of `hull` in the reference frame, with separations from `ref_plane`
/// (`b3BuildPolygon`).
fn build_polygon(
    out: &mut [ClipVertex],
    transform: Transform,
    hull: &Hull,
    inc_face: usize,
    ref_plane: Plane,
) -> usize {
    let first = hull.faces[inc_face].edge as usize;
    let mut edge_index = first;
    let mut out_count = 0;

    let matrix = make_matrix_from_quat(transform.q);

    loop {
        let edge = hull.edges[edge_index];
        let next_edge_index = edge.next as usize;
        let next = hull.edges[next_edge_index];

        let position = mul_mv(matrix, hull.points[next.origin as usize]) + transform.p;
        out[out_count] = ClipVertex {
            position,
            separation: plane_separation(ref_plane, position),
            pair: make_feature_pair(
                FeatureOwner::ShapeB,
                edge_index,
                FeatureOwner::ShapeB,
                next_edge_index,
            ),
        };
        out_count += 1;

        edge_index = next_edge_index;
        if edge_index == first || out_count >= MAX_CLIP_POINTS {
            break;
        }
    }

    out_count
}

/// Clips B's incident face against the side planes of A's reference face (`b3BuildFaceAContact`).
fn build_face_a_contact(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    hull_b: &Hull,
    transform_b_to_a: Transform,
    query: SeparatingAxis,
    cache: &mut SatCache,
) -> bool {
    FACE_SCRATCH.with_borrow_mut(|scratch| {
        clip_face_a_contact(manifold, hull_a, hull_b, transform_b_to_a, query, cache, scratch)
    })
}

/// [`build_face_a_contact`] with its working space.
fn clip_face_a_contact(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    hull_b: &Hull,
    transform_b_to_a: Transform,
    query: SeparatingAxis,
    cache: &mut SatCache,
    scratch: &mut FaceScratch,
) -> bool {
    let (Some(ref_face), Some(vertex_b)) = (
        checked_index(query.index_a, hull_a.planes.len()),
        checked_index(query.index_b, hull_b.points.len()),
    ) else {
        *cache = SatCache::default();
        return false;
    };
    let ref_plane = hull_a.planes[ref_face];

    let ref_normal_in_b = inv_rotate_vector(transform_b_to_a.q, ref_plane.normal);
    let inc_face = find_incident_face(hull_b, ref_normal_in_b, vertex_b);

    let FaceScratch { front, back, points } = scratch;
    let mut input = front;
    let mut output = back;
    let mut point_count = build_polygon(&mut input[..], transform_b_to_a, hull_b, inc_face, ref_plane);

    let first = hull_a.faces[ref_face].edge as usize;
    let mut edge_index = first;

    loop {
        let edge = hull_a.edges[edge_index];
        let next_edge_index = edge.next as usize;
        let next = hull_a.edges[next_edge_index];
        let vertex1 = hull_a.points[edge.origin as usize];
        let vertex2 = hull_a.points[next.origin as usize];
        let tangent = normalize(vertex2 - vertex1);
        let binormal = cross(tangent, ref_plane.normal);

        let clip_plane = make_plane_from_normal_and_point(binormal, vertex1);

        point_count = clip_polygon(
            &mut output[..],
            &input[..point_count],
            clip_plane,
            edge_index,
            ref_plane,
        );
        if point_count > MAX_CLIP_POINTS {
            point_count = MAX_CLIP_POINTS;
        }

        core::mem::swap(&mut input, &mut output);

        if point_count < 3 {
            *cache = SatCache::default();
            return false;
        }

        edge_index = next_edge_index;
        if edge_index == first {
            break;
        }
    }

    let mut min_separation = FLT_MAX;

    manifold.normal = ref_plane.normal;

    for (pt, clip_point) in points.iter_mut().zip(input[..point_count].iter()) {
        // The half-way point stays put when the reference face swaps between A and B.
        let point = mul_sub(clip_point.position, 0.5 * clip_point.separation, ref_plane.normal);
        *pt = manifold_point(point, clip_point.separation, clip_point.pair);
        min_separation = min_f(min_separation, clip_point.separation);
    }

    if min_separation >= SPECULATIVE_DISTANCE {
        *cache = SatCache::default();
        return false;
    }

    reduce_manifold_points(manifold, &mut points[..], point_count);

    cache.separation = min_separation;
    cache.kind = SeparatingFeature::FaceAxisA as u8;
    cache.index_a = query.index_a as u8;
    cache.index_b = query.index_b as u8;

    true
}

/// Face contact with B's face as reference, built in frame B and moved to frame A
/// (`b3BuildFaceBContact`).
fn build_face_b_contact(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    hull_b: &Hull,
    transform_b_to_a: Transform,
    query: SeparatingAxis,
    cache: &mut SatCache,
) -> bool {
    let transform_a_to_b = invert_transform(transform_b_to_a);
    let flipped_query = SeparatingAxis {
        normal: -query.normal,
        separation: query.separation,
        index_a: query.index_b,
        index_b: query.index_a,
        kind: SeparatingFeature::FaceAxisA,
    };

    let touching = build_face_a_contact(manifold, hull_b, hull_a, transform_a_to_b, flipped_query, cache);
    if !touching {
        *cache = SatCache::default();
        return false;
    }

    let matrix = make_matrix_from_quat(transform_b_to_a.q);

    // The normal still points from A to B although B holds the reference face.
    manifold.normal = -mul_mv(matrix, manifold.normal);

    // Flipping the pairs keeps their ids matching the A-reference contact.
    let count = manifold.point_count;
    for pt in manifold.points[..count].iter_mut() {
        pt.point = mul_mv(matrix, pt.point) + transform_b_to_a.p;
        pt.pair = flip_pair(pt.pair);
    }

    cache.kind = SeparatingFeature::FaceAxisB as u8;
    cache.index_a = query.index_a as u8;
    cache.index_b = query.index_b as u8;

    true
}

/// One point between the query's edge of A and edge of B (`b3BuildEdgeContact`).
fn build_edge_contact(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    hull_b: &Hull,
    transform_b_to_a: Transform,
    query: SeparatingAxis,
    cache: &mut SatCache,
) -> bool {
    let (Some(index_a), Some(index_b)) = (
        checked_index(query.index_a, hull_a.edges.len()),
        checked_index(query.index_b, hull_b.edges.len()),
    ) else {
        *cache = SatCache::default();
        return false;
    };

    let edge_a = hull_a.edges[index_a];
    let twin_a = hull_a.edges[edge_a.twin as usize];
    let p_a = hull_a.points[edge_a.origin as usize];
    let q_a = hull_a.points[twin_a.origin as usize];
    let e_a = q_a - p_a;

    let edge_b = hull_b.edges[index_b];
    let twin_b = hull_b.edges[edge_b.twin as usize];
    let p_b = transform_point(transform_b_to_a, hull_b.points[edge_b.origin as usize]);
    let q_b = transform_point(transform_b_to_a, hull_b.points[twin_b.origin as usize]);
    let e_b = q_b - p_b;

    let normal = query.normal;
    let result = line_distance(p_a, e_a, p_b, e_b);

    if !is_within_segments(&result) {
        *cache = SatCache::default();
        return false;
    }

    // Cached features can slide off the ends; the within-segments test above catches that.
    let separation = dot(normal, result.point2 - result.point1);
    let point = 0.5 * (result.point1 + result.point2);

    manifold.normal = normal;
    manifold.point_count = 1;
    let pair = make_feature_pair(FeatureOwner::ShapeA, index_a, FeatureOwner::ShapeB, index_b);
    manifold.points[0] = manifold_point(point, separation, pair);

    cache.separation = separation;
    cache.kind = SeparatingFeature::EdgePairAxis as u8;
    cache.index_a = query.index_a as u8;
    cache.index_b = query.index_b as u8;

    true
}

/// Minimizes `bias - dot(normal, v)` over `points` with the vertex index embedded in the low
/// mantissa bits, then recomputes the support exactly. The bias keeps the minimized value
/// positive, so the float order equals the bit order and the index never decides a strict win.
fn get_support_embedded(normal: Vec3, points: &[Vec3], bias: f32) -> (f32, usize) {
    let mut min_value = f32::INFINITY;

    for (i, &v) in points.iter().enumerate() {
        let d = dot(normal, v);
        let value = bias - d;
        let augmented = f32::from_bits((value.to_bits() & !HULL_INDEX_MASK) | (i as u32 & HULL_INDEX_MASK));
        min_value = if min_value <= augmented {
            min_value
        } else {
            augmented
        };
    }

    let vertex_index = (min_value.to_bits() & HULL_INDEX_MASK) as usize;
    let v = points.get(vertex_index).copied().unwrap_or(Vec3::ZERO);
    let support = normal.x * v.x + normal.y * v.y + normal.z * v.z;
    (support, vertex_index)
}

/// `plane_separation - support` for the support of `points` along `direction`, with the bias from
/// the points' box (`b3GetFaceSeparation`).
fn get_face_separation(
    direction: Vec3,
    plane_separation: f32,
    points: &[Vec3],
    center: Vec3,
    extents: Vec3,
) -> (f32, usize) {
    let bias = dot(direction, center) + 1.0625 * dot(abs_v(direction), extents);
    let (support, vertex_index) = get_support_embedded(direction, points, bias);
    (plane_separation - support, vertex_index)
}

/// Whether the edge whose face planes sit `a1` and `a2` above the other hull's center can reach
/// `bound` anywhere on its Gauss-map arc; `c` is the cosine between the faces
/// (`b3TestEdgeCandidateSorted`). Returns 0 or 1 so callers can compact in place.
pub(super) fn test_edge_candidate_sorted(a1: f32, a2: f32, c: f32, bound: f32) -> usize {
    // The arc maximum is at the larger endpoint or at an interior critical point.
    let hi = max_f(a1, a2);
    let lo = min_f(a1, a2);
    let exterior = hi >= bound;

    // An interior maximum needs lo >= c * hi.
    let u = lo - c * hi;
    let max_is_interior = u >= 0.0;

    // f(tmax)^2 = hi^2 + u^2 / (1 - c^2), compared without the division.
    let s = 1.0 - c * c;
    let bound_term = (bound - hi) * (bound + hi);
    let lhs = u * u;
    let rhs = bound_term * s;
    let max_beats_bound = lhs >= rhs;

    // A degenerate arc stays a candidate.
    let nearly_parallel = s < PARALLEL_TOL;

    let interior = max_is_interior & (max_beats_bound | nearly_parallel);

    (exterior | interior) as usize
}

/// Keeps the candidate edges whose arcs can still reach `bound` against new plane separations
/// (`b3FilterEdgeCandidates`).
pub(super) fn filter_edge_candidates(
    hull: &Hull,
    plane_separations: &[f32],
    bound: f32,
    edge_indices: &mut [usize],
) -> usize {
    let mut kept_count = 0;

    for k in 0..edge_indices.len() {
        let i = edge_indices[k];
        let i1 = hull.edges[i].face as usize;
        let i2 = hull.edges[i + 1].face as usize;
        let c = hull.edge_cosines[i >> 1];
        edge_indices[kept_count] = i;
        kept_count += test_edge_candidate_sorted(plane_separations[i1], plane_separations[i2], c, bound);
    }

    kept_count
}

/// A's per-edge data for the edge pair loop.
#[derive(Clone, Copy, Default)]
struct EdgeDataA {
    n0: Vec3,
    n1: Vec3,
    d: Vec3,
    v0: Vec3,
    tol: f32,
}

/// The best face axis of each hull and the best edge pair axis, with inscribed-sphere culling;
/// returns early on a separating axis when `early_return` (`b3ComputeSeparatingAxis`, scalar build).
pub(super) fn compute_separating_axis(
    hull_a: &Hull,
    hull_b: &Hull,
    xf_b: Transform,
    early_return: bool,
) -> AxisQuery {
    let r = make_matrix_from_quat(xf_b.q);

    let mut res = AxisQuery {
        face_a: SeparatingAxis {
            normal: Vec3::ZERO,
            separation: f32::NEG_INFINITY,
            index_a: NULL_INDEX,
            index_b: NULL_INDEX,
            kind: SeparatingFeature::FaceAxisA,
        },
        face_b: SeparatingAxis {
            normal: Vec3::ZERO,
            separation: f32::NEG_INFINITY,
            index_a: NULL_INDEX,
            index_b: NULL_INDEX,
            kind: SeparatingFeature::FaceAxisB,
        },
        edge: SeparatingAxis {
            normal: Vec3::ZERO,
            separation: f32::NEG_INFINITY,
            index_a: NULL_INDEX,
            index_b: NULL_INDEX,
            kind: SeparatingFeature::EdgePairAxis,
        },
        separated_feature: SeparatingFeature::Invalid,
    };

    let face_count_a = hull_a.planes.len();
    let face_count_b = hull_b.planes.len();
    if face_count_a == 0
        || face_count_b == 0
        || face_count_a > MAX_HULL_FACES
        || face_count_b > MAX_HULL_FACES
        || hull_a.points.len() > MAX_HULL_VERTICES
        || hull_b.points.len() > MAX_HULL_VERTICES
        || hull_a.edges.len() > MAX_HULL_HALF_EDGES
        || hull_b.edges.len() > MAX_HULL_HALF_EDGES
    {
        return res;
    }

    let points_a = &hull_a.points[..];
    let points_b = &hull_b.points[..];
    let planes_a = &hull_a.planes[..];
    let planes_b = &hull_b.planes[..];

    let c_b = 0.5 * (hull_b.aabb.upper + hull_b.aabb.lower);
    let h_b = 0.5 * (hull_b.aabb.upper - hull_b.aabb.lower);

    // An axis cannot separate by more than dot(axis, centerB - centerA) minus both inner radii, so
    // faces whose bound loses to the best separation so far skip the support search.
    let delta_center = (mul_mv(r, hull_b.center) + xf_b.p) - hull_a.center;
    let center_distance = length(delta_center);
    let radius = hull_a.inner_radius + hull_b.inner_radius;

    // Loosened so the best axis is never skipped.
    let radius_bound = radius - (LINEAR_SLOP + 0.001 * (center_distance + radius));

    let mut dot_a = [0.0f32; MAX_HULL_FACES];
    for (d, plane) in dot_a.iter_mut().zip(planes_a) {
        *d = dot(plane.normal, delta_center);
    }

    let mut seed_index_a = 0;
    let mut max_dot_a = dot_a[0];
    for (i, &d) in dot_a[..face_count_a].iter().enumerate().skip(1) {
        if d > max_dot_a {
            max_dot_a = d;
            seed_index_a = i;
        }
    }

    // The seed face gives a lower bound for A's face separations.
    let mut floor_a = f32::NEG_INFINITY;
    let mut seed_separation_a = f32::NEG_INFINITY;
    let mut seed_vertex_b = 0;
    if early_return {
        let plane = planes_a[seed_index_a];
        let direction = -inv_mul_mv(r, plane.normal);
        let plane_sep = dot(plane.normal, xf_b.p) - plane.offset;
        let (separation, vertex) = get_face_separation(direction, plane_sep, points_b, c_b, h_b);
        seed_separation_a = separation;
        seed_vertex_b = vertex;
        floor_a = min_f(seed_separation_a, SPECULATIVE_DISTANCE);
    }

    for (i, &plane) in planes_a.iter().enumerate() {
        // The bound offset guarantees the seed is evaluated.
        if dot_a[i] - radius_bound < max_f(floor_a, res.face_a.separation) {
            continue;
        }

        let mut vertex_index = seed_vertex_b;
        let mut separation = seed_separation_a;

        if !early_return || i != seed_index_a {
            let direction = -inv_mul_mv(r, plane.normal);
            let plane_sep = dot(plane.normal, xf_b.p) - plane.offset;
            (separation, vertex_index) = get_face_separation(direction, plane_sep, points_b, c_b, h_b);
        }

        if separation > res.face_a.separation {
            res.face_a.normal = plane.normal;
            res.face_a.separation = separation;
            res.face_a.index_a = i as i32;
            res.face_a.index_b = vertex_index as i32;
            if separation > SPECULATIVE_DISTANCE && early_return {
                res.separated_feature = SeparatingFeature::FaceAxisA;
                return res;
            }
        }
    }

    let c_a = 0.5 * (hull_a.aabb.upper + hull_a.aabb.lower);
    let h_a = 0.5 * (hull_a.aabb.upper - hull_a.aabb.lower);

    // B's face most aligned with the direction from B's center to A's center.
    let delta_in_b = -inv_mul_mv(r, delta_center);
    let mut dot_b = [0.0f32; MAX_HULL_FACES];
    for (d, plane) in dot_b.iter_mut().zip(planes_b) {
        *d = dot(plane.normal, delta_in_b);
    }

    let mut seed_index_b = 0;
    let mut max_dot_b = dot_b[0];
    for (i, &d) in dot_b[..face_count_b].iter().enumerate().skip(1) {
        if d > max_dot_b {
            max_dot_b = d;
            seed_index_b = i;
        }
    }

    let mut floor_b = f32::NEG_INFINITY;
    let mut seed_separation_b = f32::NEG_INFINITY;
    let mut seed_vertex_a = 0;
    if early_return {
        let plane = planes_b[seed_index_b];
        let direction = -mul_mv(r, plane.normal);
        let plane_sep = dot(direction, xf_b.p) - plane.offset;
        let (separation, vertex) = get_face_separation(direction, plane_sep, points_a, c_a, h_a);
        seed_separation_b = separation;
        seed_vertex_a = vertex;

        // A's faces already set a floor.
        floor_b = max_f(seed_separation_b, res.face_a.separation);
        floor_b = min_f(floor_b, SPECULATIVE_DISTANCE);
    }

    for (i, &plane) in planes_b.iter().enumerate() {
        if dot_b[i] - radius_bound < max_f(floor_b, res.face_b.separation) {
            continue;
        }

        let direction = -mul_mv(r, plane.normal);
        let mut vertex_index = seed_vertex_a;
        let mut separation = seed_separation_b;

        if !early_return || i != seed_index_b {
            let plane_sep = dot(direction, xf_b.p) - plane.offset;
            (separation, vertex_index) = get_face_separation(direction, plane_sep, points_a, c_a, h_a);
        }

        if separation > res.face_b.separation {
            res.face_b.normal = direction;
            res.face_b.separation = separation;
            res.face_b.index_a = vertex_index as i32;
            res.face_b.index_b = i as i32;
            if separation > SPECULATIVE_DISTANCE && early_return {
                res.separated_feature = SeparatingFeature::FaceAxisB;
                return res;
            }
        }
    }

    // Gather the edges that could still beat the best face separation.
    let mut edge_indices_a = [0usize; MAX_HULL_FULL_EDGES];
    let mut na = 0;
    let mut edge_indices_b = [0usize; MAX_HULL_FULL_EDGES];
    let mut nb = 0;

    let max_face_separation = max_f(res.face_a.separation, res.face_b.separation);
    let bound_slack = radius - radius_bound;
    let threshold_a = if early_return {
        max_face_separation + hull_b.inner_radius - bound_slack
    } else {
        f32::NEG_INFINITY
    };
    let threshold_b = if early_return {
        max_face_separation + hull_a.inner_radius - bound_slack
    } else {
        f32::NEG_INFINITY
    };

    let center_b_in_a = mul_mv(r, hull_b.center) + xf_b.p;
    let center_a_in_b = inv_mul_mv(r, hull_a.center - xf_b.p);

    let mut plane_dot_a = [0.0f32; MAX_HULL_FACES];
    let mut plane_dot_b = [0.0f32; MAX_HULL_FACES];
    for (d, &plane) in plane_dot_a.iter_mut().zip(planes_a) {
        *d = plane_separation(plane, center_b_in_a);
    }
    for (d, &plane) in plane_dot_b.iter_mut().zip(planes_b) {
        *d = plane_separation(plane, center_a_in_b);
    }

    for i in (0..hull_a.edges.len()).step_by(2) {
        let i1 = hull_a.edges[i].face as usize;
        let i2 = hull_a.edges[i + 1].face as usize;
        let c = hull_a.edge_cosines[i >> 1];
        edge_indices_a[na] = i;
        na += test_edge_candidate_sorted(plane_dot_a[i1], plane_dot_a[i2], c, threshold_a);
    }

    for i in (0..hull_b.edges.len()).step_by(2) {
        let i1 = hull_b.edges[i].face as usize;
        let i2 = hull_b.edges[i + 1].face as usize;
        let c = hull_b.edge_cosines[i >> 1];
        edge_indices_b[nb] = i;
        nb += test_edge_candidate_sorted(plane_dot_b[i1], plane_dot_b[i2], c, threshold_b);
    }

    // The best faces' support vertices lie on the other hull, so an edge pair axis cannot beat
    // their plane separations over the edge arc. Skipped when there are too few pairs to pay.
    if early_return && nb * ((na + 3) >> 2) >= EDGE_PROBE_MIN_TESTS {
        let probe_bound = max_face_separation - (0.1 * LINEAR_SLOP + 0.001 * abs_f(center_distance + radius));

        let vertex_b = checked_index(res.face_a.index_b, points_b.len()).unwrap_or(seed_vertex_b);
        let probe_b = mul_mv(r, points_b[vertex_b]) + xf_b.p;
        for (d, &plane) in plane_dot_a.iter_mut().zip(planes_a) {
            *d = plane_separation(plane, probe_b);
        }
        na = filter_edge_candidates(hull_a, &plane_dot_a, probe_bound, &mut edge_indices_a[..na]);

        let vertex_a = checked_index(res.face_b.index_a, points_a.len()).unwrap_or(seed_vertex_a);
        let probe_a = inv_mul_mv(r, points_a[vertex_a] - xf_b.p);
        for (d, &plane) in plane_dot_b.iter_mut().zip(planes_b) {
            *d = plane_separation(plane, probe_a);
        }
        nb = filter_edge_candidates(hull_b, &plane_dot_b, probe_bound, &mut edge_indices_b[..nb]);
    }

    if na == 0 || nb == 0 {
        return res;
    }

    // B face normals and vertices in A's frame, negated.
    let mut b_face_normals = [Vec3::ZERO; MAX_HULL_FACES];
    for (out, plane) in b_face_normals.iter_mut().zip(planes_b) {
        *out = -mul_mv(r, plane.normal);
    }
    let mut b_vertices = [Vec3::ZERO; MAX_HULL_VERTICES];
    for (out, &v) in b_vertices.iter_mut().zip(points_b) {
        *out = -(mul_mv(r, v) + xf_b.p);
    }

    let squared_tol = PARALLEL_EDGE_TOL * PARALLEL_EDGE_TOL;
    let mut edges_a = [EdgeDataA::default(); MAX_HULL_FULL_EDGES];
    for (data, &index) in edges_a.iter_mut().zip(&edge_indices_a[..na]) {
        let edge = hull_a.edges[index];
        let twin = hull_a.edges[index + 1];
        let v0 = points_a[edge.origin as usize];
        let v1 = points_a[twin.origin as usize];
        let d = v1 - v0;
        *data = EdgeDataA {
            n0: planes_a[edge.face as usize].normal,
            n1: planes_a[twin.face as usize].normal,
            d,
            v0,
            tol: squared_tol * (d.x * d.x + d.y * d.y + d.z * d.z),
        };
    }

    let eps = -LINEAR_SLOP * LINEAR_SLOP;

    for &index_b in &edge_indices_b[..nb] {
        let edge = hull_b.edges[index_b];
        let twin = hull_b.edges[index_b + 1];

        let c = b_face_normals[edge.face as usize];
        let dn = b_face_normals[twin.face as usize];
        let bv0 = b_vertices[edge.origin as usize];
        let bv1 = b_vertices[twin.origin as usize];
        let dc = bv1 - bv0;

        for (k, a) in edges_a[..na].iter().enumerate() {
            // Gauss-map arc overlap: the arcs cross when each straddles the other's plane.
            let cba = dot(c, a.d);
            let dba = dot(dn, a.d);
            if cba * dba >= eps {
                continue;
            }

            let adc = dot(a.n0, dc);
            let bdc = dot(a.n1, dc);
            if adc * bdc >= eps || cba * bdc >= eps {
                continue;
            }

            // Reject nearly parallel edges.
            let max_cd = max_f(cba * cba, dba * dba);
            if max_cd <= a.tol {
                continue;
            }

            let t = -cba / (dba - cba);

            // normal = C + (D - C) * t
            let mut n = mul_add(c, t, dn - c);
            let len2 = dot(n, n);

            let inv = 1.0 / sqrt_f(len2);
            n = inv * n;

            let separation = -dot(a.v0 + bv0, n);

            if separation > res.edge.separation {
                res.edge.normal = n;
                res.edge.separation = separation;
                res.edge.index_a = edge_indices_a[k] as i32;
                res.edge.index_b = index_b as i32;

                if separation > SPECULATIVE_DISTANCE && early_return {
                    res.separated_feature = SeparatingFeature::EdgePairAxis;
                    return res;
                }
            }
        }
    }

    res
}

/// Two hulls (`b3CollideHulls`). `cache` carries the last axis between steps: a cached separating
/// axis that still separates, or a cached contact feature that rebuilds within `LINEAR_SLOP` of its
/// separation, sets `cache.hit` and skips the full query.
pub fn collide_hulls(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    hull_b: &Hull,
    transform_b_to_a: Transform,
    cache: &mut SatCache,
) {
    collide_hulls_with_sat(
        manifold,
        hull_a,
        hull_b,
        transform_b_to_a,
        cache,
        compute_separating_axis,
    );
}

/// Two hulls with a selectable separating-axis kernel (scalar or wide SIMD).
pub(super) fn collide_hulls_with_sat(
    manifold: &mut LocalManifold,
    hull_a: &Hull,
    hull_b: &Hull,
    transform_b_to_a: Transform,
    cache: &mut SatCache,
    sat_fn: fn(&Hull, &Hull, Transform, bool) -> AxisQuery,
) {
    manifold.point_count = 0;

    let edges_a = &hull_a.edges;
    let planes_a = &hull_a.planes;
    let points_a = &hull_a.points;
    let edges_b = &hull_b.edges;
    let planes_b = &hull_b.planes;
    let points_b = &hull_b.points;

    cache.hit = 0;

    match SeparatingFeature::from_u8(cache.kind) {
        SeparatingFeature::FaceAxisA => {
            if let Some(&plane) = planes_a.get(cache.index_a as usize) {
                let search_direction_in_b = -inv_rotate_vector(transform_b_to_a.q, plane.normal);

                let vertex_index = find_hull_support_vertex(hull_b, search_direction_in_b);
                let support = transform_point(transform_b_to_a, points_b[vertex_index]);
                let separation = plane_separation(plane, support);

                if separation >= SPECULATIVE_DISTANCE {
                    cache.hit = 1;
                    return;
                }

                let face_query = SeparatingAxis {
                    normal: plane.normal,
                    separation: 0.0,
                    index_a: i32::from(cache.index_a),
                    index_b: vertex_index as i32,
                    kind: SeparatingFeature::FaceAxisA,
                };

                let mut local_cache = SatCache::default();
                let touching = build_face_a_contact(
                    manifold,
                    hull_a,
                    hull_b,
                    transform_b_to_a,
                    face_query,
                    &mut local_cache,
                );
                if touching && abs_f(cache.separation - local_cache.separation) < LINEAR_SLOP {
                    cache.hit = 1;
                    return;
                }
            }
        }

        SeparatingFeature::FaceAxisB => {
            if let Some(&plane) = planes_b.get(cache.index_b as usize) {
                let search_direction_in_a = -rotate_vector(transform_b_to_a.q, plane.normal);

                let vertex_index = find_hull_support_vertex(hull_a, search_direction_in_a);
                let support = inv_transform_point(transform_b_to_a, points_a[vertex_index]);
                let separation = plane_separation(plane, support);

                if separation >= SPECULATIVE_DISTANCE {
                    cache.hit = 1;
                    return;
                }

                let face_query = SeparatingAxis {
                    normal: -plane.normal,
                    separation: 0.0,
                    index_a: vertex_index as i32,
                    index_b: i32::from(cache.index_b),
                    kind: SeparatingFeature::FaceAxisB,
                };

                let mut local_cache = SatCache::default();
                let touching = build_face_b_contact(
                    manifold,
                    hull_a,
                    hull_b,
                    transform_b_to_a,
                    face_query,
                    &mut local_cache,
                );
                if touching && abs_f(cache.separation - local_cache.separation) < LINEAR_SLOP {
                    cache.hit = 1;
                    return;
                }
            }
        }

        SeparatingFeature::EdgePairAxis => {
            let index_a = cache.index_a as usize;
            let index_b = cache.index_b as usize;
            if index_a + 1 < edges_a.len() && index_b + 1 < edges_b.len() {
                let edge1 = edges_a[index_a];
                let twin1 = edges_a[index_a + 1];

                let p_a = points_a[edge1.origin as usize];
                let q_a = points_a[twin1.origin as usize];
                let e_a = q_a - p_a;

                let u_a = planes_a[edge1.face as usize].normal;
                let v_a = planes_a[twin1.face as usize].normal;

                let edge2 = edges_b[index_b];
                let twin2 = edges_b[index_b + 1];

                let p_b = transform_point(transform_b_to_a, points_b[edge2.origin as usize]);
                let q_b = transform_point(transform_b_to_a, points_b[twin2.origin as usize]);
                let e_b = q_b - p_b;

                let u_b = rotate_vector(transform_b_to_a.q, planes_b[edge2.face as usize].normal);
                let v_b = rotate_vector(transform_b_to_a.q, planes_b[twin2.face as usize].normal);

                // Negating uB and vB leaves cross(vB, uB) unchanged, so -eB still applies.
                let cba = dot(u_b, e_a);
                let dba = dot(v_b, e_a);
                let adc = -dot(u_a, e_b);
                let bdc = -dot(v_a, e_b);

                if cba * dba < 0.0 && adc * bdc < 0.0 && cba * bdc > 0.0 {
                    // Nearly parallel edges give separations at the noise floor.
                    let squared_tolerance = PARALLEL_EDGE_TOL * PARALLEL_EDGE_TOL;
                    if max_f(cba * cba, dba * dba) >= squared_tolerance * length_squared(e_a) {
                        let t = cba / (cba - dba);
                        let axis = normalize(lerp(u_b, v_b, t));
                        let separation = dot(axis, q_a - q_b);

                        if separation > SPECULATIVE_DISTANCE {
                            cache.hit = 1;
                            return;
                        }

                        let edge_query = SeparatingAxis {
                            normal: -axis,
                            separation: 0.0,
                            index_a: i32::from(cache.index_a),
                            index_b: i32::from(cache.index_b),
                            kind: SeparatingFeature::EdgePairAxis,
                        };

                        let mut local_cache = SatCache::default();
                        let touching = build_edge_contact(
                            manifold,
                            hull_a,
                            hull_b,
                            transform_b_to_a,
                            edge_query,
                            &mut local_cache,
                        );

                        if touching && abs_f(cache.separation - local_cache.separation) < LINEAR_SLOP {
                            cache.hit = 1;
                            return;
                        }
                    }
                }
            }
        }

        SeparatingFeature::ManualFaceAxisA => {
            let axis_query = sat_fn(hull_a, hull_b, transform_b_to_a, false);
            build_face_a_contact(
                manifold,
                hull_a,
                hull_b,
                transform_b_to_a,
                axis_query.face_a,
                cache,
            );
            return;
        }

        SeparatingFeature::ManualFaceAxisB => {
            let axis_query = sat_fn(hull_a, hull_b, transform_b_to_a, false);
            build_face_b_contact(
                manifold,
                hull_a,
                hull_b,
                transform_b_to_a,
                axis_query.face_b,
                cache,
            );
            return;
        }

        SeparatingFeature::ManualEdgePairAxis => {
            let axis_query = sat_fn(hull_a, hull_b, transform_b_to_a, false);
            if axis_query.edge.index_a != NULL_INDEX {
                build_edge_contact(manifold, hull_a, hull_b, transform_b_to_a, axis_query.edge, cache);
            }
            return;
        }

        SeparatingFeature::Invalid | SeparatingFeature::Backside | SeparatingFeature::ClosestPointsAxis => {}
    }

    manifold.point_count = 0;
    *cache = SatCache::default();

    let axis_query = sat_fn(hull_a, hull_b, transform_b_to_a, true);

    if axis_query.separated_feature != SeparatingFeature::Invalid {
        cache.kind = axis_query.separated_feature as u8;
        let axis = match axis_query.separated_feature {
            SeparatingFeature::FaceAxisA => axis_query.face_a,
            SeparatingFeature::FaceAxisB => axis_query.face_b,
            _ => axis_query.edge,
        };
        cache.separation = axis.separation;
        cache.index_a = axis.index_a as u8;
        cache.index_b = axis.index_b as u8;
        return;
    }

    if axis_query.face_a.separation > axis_query.face_b.separation {
        build_face_a_contact(
            manifold,
            hull_a,
            hull_b,
            transform_b_to_a,
            axis_query.face_a,
            cache,
        );
    } else {
        build_face_b_contact(
            manifold,
            hull_a,
            hull_b,
            transform_b_to_a,
            axis_query.face_b,
            cache,
        );
    }

    let edge_query = axis_query.edge;

    // No valid edge pair: every edge pair was parallel or culled.
    if edge_query.index_a == NULL_INDEX {
        return;
    }

    let face_separation = max_f(axis_query.face_a.separation, axis_query.face_b.separation);
    let clip_separation = cache.separation;
    let edge_tol = LINEAR_SLOP;

    // The face contact can be empty when its axis is not the deepest, or in narrow speculative
    // cases. Take the edge contact then, or when it is clearly better.
    if (manifold.point_count == 0 && edge_query.separation > face_separation)
        || edge_query.separation > clip_separation + edge_tol
    {
        let mut edge_manifold = LocalManifold::default();
        let mut edge_cache = SatCache::default();
        build_edge_contact(
            &mut edge_manifold,
            hull_a,
            hull_b,
            transform_b_to_a,
            edge_query,
            &mut edge_cache,
        );

        // Speculative vertex-vertex cases SAT misses give no edge point; keep the face contact.
        if edge_manifold.point_count == 1 {
            manifold.normal = edge_manifold.normal;
            manifold.triangle_normal = edge_manifold.triangle_normal;
            manifold.triangle_index = edge_manifold.triangle_index;
            manifold.feature = edge_manifold.feature;
            manifold.point_count = 1;
            manifold.points[0] = edge_manifold.points[0];
            *cache = edge_cache;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::narrow::manifold::make_feature_id;
    use crate::narrow::vec_math::Quaternion;

    const SIN_22_5: f32 = 0.382_683_43;
    const COS_22_5: f32 = 0.923_879_5;

    fn close(a: f32, b: f32, tol: f32) -> bool {
        abs_f(a - b) <= tol
    }

    fn rot_y_45() -> Quaternion {
        Quaternion::new(Vec3::new(0.0, SIN_22_5, 0.0), COS_22_5)
    }

    fn rot_z_45() -> Quaternion {
        Quaternion::new(Vec3::new(0.0, 0.0, SIN_22_5), COS_22_5)
    }

    fn rot_x_45() -> Quaternion {
        Quaternion::new(Vec3::new(SIN_22_5, 0.0, 0.0), COS_22_5)
    }

    fn ground() -> Hull {
        Hull::make_box(10.0, 0.5, 10.0)
    }

    fn feature_ids(m: &LocalManifold) -> Vec<u32> {
        let mut ids: Vec<u32> = m.points().iter().map(|p| make_feature_id(p.pair)).collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn a_tilted_clipped_face_keeps_its_lowest_corner() {
        let polygon = [(-1.0, -1.0), (0.0, -1.1), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)];
        let mut candidates = polygon.map(|(x, z)| {
            let separation = 0.2 * (z + 1.0);
            manifold_point(
                Vec3::new(x, 0.5 * separation, z),
                separation,
                make_feature_pair(FeatureOwner::ShapeB, 0, FeatureOwner::ShapeB, 1),
            )
        });
        let mut m = LocalManifold {
            normal: Vec3::Y,
            ..LocalManifold::default()
        };
        let lowest = candidates[1].separation;
        reduce_manifold_points(&mut m, &mut candidates, polygon.len());
        assert!(
            m.points().iter().any(|p| p.separation == lowest),
            "{:?}",
            m.points()
        );
    }

    // Sphere-sphere

    #[test]
    fn spheres_overlapping_depth() {
        let mut m = LocalManifold::default();
        let a = Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        };
        let b = Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        };
        collide_spheres(
            &mut m,
            &a,
            &b,
            Transform::from_translation(Vec3::new(0.0, 0.9, 0.0)),
        );
        assert_eq!(m.point_count, 1);
        assert!(close(m.points[0].separation, -0.1, 1e-5));
        assert!(close(m.normal.y, 1.0, 1e-6));
        assert!(close(m.points[0].point.y, 0.45, 1e-5));
        assert_eq!(m.points[0].pair, FeaturePair::SINGLE);
    }

    #[test]
    fn spheres_regimes() {
        let a = Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        };
        let b = Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        };
        let at = |y: f32| {
            let mut m = LocalManifold::default();
            collide_spheres(
                &mut m,
                &a,
                &b,
                Transform::from_translation(Vec3::new(y, 0.0, 0.0)),
            );
            m
        };
        let touching = at(1.0);
        assert_eq!(touching.point_count, 1);
        assert!(close(touching.points[0].separation, 0.0, 1e-6));
        assert!(close(touching.normal.x, 1.0, 1e-6));

        let speculative = at(1.0 + 0.5 * SPECULATIVE_DISTANCE);
        assert_eq!(speculative.point_count, 1);
        assert!(close(
            speculative.points[0].separation,
            0.5 * SPECULATIVE_DISTANCE,
            1e-6
        ));

        assert_eq!(at(1.0 + 2.0 * SPECULATIVE_DISTANCE).point_count, 0);
    }

    // Capsule-sphere

    #[test]
    fn capsule_and_sphere_regimes() {
        let capsule = Capsule {
            center1: Vec3::new(-1.0, 0.0, 0.0),
            center2: Vec3::new(1.0, 0.0, 0.0),
            radius: 0.25,
        };
        let sphere = Sphere {
            center: Vec3::ZERO,
            radius: 0.25,
        };
        let at = |y: f32| {
            let mut m = LocalManifold::default();
            collide_capsule_and_sphere(
                &mut m,
                &capsule,
                &sphere,
                Transform::from_translation(Vec3::new(0.5, y, 0.0)),
            );
            m
        };

        let overlap = at(0.4);
        assert_eq!(overlap.point_count, 1);
        assert!(close(overlap.points[0].separation, -0.1, 1e-5));
        assert!(close(overlap.normal.y, 1.0, 1e-6));
        assert!(close(overlap.points[0].point.x, 0.5, 1e-6));

        let touching = at(0.5);
        assert_eq!(touching.point_count, 1);
        assert!(close(touching.points[0].separation, 0.0, 1e-6));

        let speculative = at(0.5 + 0.5 * SPECULATIVE_DISTANCE);
        assert_eq!(speculative.point_count, 1);
        assert!(speculative.points[0].separation > 0.0);

        assert_eq!(at(0.5 + 2.0 * SPECULATIVE_DISTANCE).point_count, 0);
    }

    // Capsule-capsule

    fn capsule_x(radius: f32) -> Capsule {
        Capsule {
            center1: Vec3::new(-1.0, 0.0, 0.0),
            center2: Vec3::new(1.0, 0.0, 0.0),
            radius,
        }
    }

    #[test]
    fn capsules_parallel_two_points() {
        let a = capsule_x(0.25);
        let b = Capsule {
            center1: Vec3::new(-0.5, 0.0, 0.0),
            center2: Vec3::new(1.5, 0.0, 0.0),
            radius: 0.25,
        };
        let mut m = LocalManifold::default();
        collide_capsules(
            &mut m,
            &a,
            &b,
            Transform::from_translation(Vec3::new(0.0, 0.45, 0.0)),
        );
        assert_eq!(m.point_count, 2);
        assert!(close(m.normal.y, 1.0, 1e-6));
        for p in m.points() {
            assert!(close(p.separation, -0.05, 1e-5));
        }
        // B is clipped to A's end plane at x = 1.
        let xs = [m.points[0].point.x, m.points[1].point.x];
        assert!(xs.iter().any(|&x| close(x, -0.5, 1e-5)));
        assert!(xs.iter().any(|&x| close(x, 1.0, 1e-5)));
        assert_ne!(m.points[0].pair, m.points[1].pair);
    }

    #[test]
    fn capsules_crossed_one_point() {
        let a = capsule_x(0.25);
        let b = Capsule {
            center1: Vec3::new(0.0, 0.0, -1.0),
            center2: Vec3::new(0.0, 0.0, 1.0),
            radius: 0.25,
        };
        let at = |y: f32| {
            let mut m = LocalManifold::default();
            collide_capsules(
                &mut m,
                &a,
                &b,
                Transform::from_translation(Vec3::new(0.0, y, 0.0)),
            );
            m
        };

        let overlap = at(0.45);
        assert_eq!(overlap.point_count, 1);
        assert!(close(overlap.points[0].separation, -0.05, 1e-5));
        assert!(close(overlap.normal.y, 1.0, 1e-6));
        assert_eq!(overlap.points[0].pair, FeaturePair::SINGLE);

        let touching = at(0.5);
        assert_eq!(touching.point_count, 1);
        assert!(close(touching.points[0].separation, 0.0, 1e-6));

        let speculative = at(0.5 + 0.5 * SPECULATIVE_DISTANCE);
        assert_eq!(speculative.point_count, 1);
        assert!(speculative.points[0].separation > 0.0);

        assert_eq!(at(0.5 + 2.0 * SPECULATIVE_DISTANCE).point_count, 0);
    }

    // Hull-sphere and hull-capsule (GJK first)

    #[test]
    fn hull_and_sphere_on_ground() {
        let hull = ground();
        let sphere = Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        };
        let at = |y: f32| {
            let mut m = LocalManifold::default();
            let mut cache = SimplexCache::default();
            collide_hull_and_sphere(
                &mut m,
                &hull,
                &sphere,
                Transform::from_translation(Vec3::new(0.0, y, 0.0)),
                &mut cache,
            );
            m
        };

        let shallow_gap = at(1.0 + 0.5 * SPECULATIVE_DISTANCE);
        assert_eq!(shallow_gap.point_count, 1);
        assert!(close(shallow_gap.normal.y, 1.0, 1e-5));

        let touching = at(1.0);
        assert_eq!(touching.point_count, 1);
        assert!(close(touching.points[0].separation, 0.0, 1e-5));

        let overlap = at(0.99);
        assert_eq!(overlap.point_count, 1);
        assert!(close(overlap.points[0].separation, -0.01, 1e-5));
        assert!(close(overlap.normal.y, 1.0, 1e-5));

        assert_eq!(at(1.0 + 2.0 * SPECULATIVE_DISTANCE).point_count, 0);
    }

    #[test]
    fn hull_and_capsule_face_contact_two_points() {
        let hull = ground();
        let capsule = capsule_x(0.25);
        let at = |y: f32| {
            let mut m = LocalManifold::default();
            let mut cache = SimplexCache::default();
            collide_hull_and_capsule(
                &mut m,
                &hull,
                &capsule,
                Transform::from_translation(Vec3::new(0.0, y, 0.0)),
                &mut cache,
            );
            m
        };

        let overlap = at(0.74);
        assert_eq!(overlap.point_count, 2);
        assert!(close(overlap.normal.y, 1.0, 1e-5));
        for p in overlap.points() {
            assert!(close(p.separation, -0.01, 1e-5));
        }

        let touching = at(0.75);
        assert_eq!(touching.point_count, 2);

        let speculative = at(0.75 + 0.5 * SPECULATIVE_DISTANCE);
        assert_eq!(speculative.point_count, 2);

        assert_eq!(at(0.75 + 2.0 * SPECULATIVE_DISTANCE).point_count, 0);
    }

    #[test]
    fn hull_and_capsule_edge_contact_one_point() {
        // A box standing on an edge along z; the capsule crosses that edge along x.
        let hull = Hull::make_transformed_box(0.5, 0.5, 0.5, Transform::new(Vec3::ZERO, rot_z_45()));
        let top = 0.5 * sqrt_f(2.0);
        let capsule = capsule_x(0.25);
        let mut m = LocalManifold::default();
        let mut cache = SimplexCache::default();
        collide_hull_and_capsule(
            &mut m,
            &hull,
            &capsule,
            Transform::from_translation(Vec3::new(0.0, top + 0.25 - 0.01, 0.0)),
            &mut cache,
        );
        assert_eq!(m.point_count, 1);
        assert!(close(m.points[0].separation, -0.01, 1e-4));
        assert!(close(m.normal.y, 1.0, 1e-4));
    }

    // Hull-hull

    fn collide_fresh(a: &Hull, b: &Hull, xf: Transform) -> (LocalManifold, SatCache) {
        let mut m = LocalManifold::default();
        let mut cache = SatCache::default();
        collide_hulls(&mut m, a, b, xf, &mut cache);
        (m, cache)
    }

    #[test]
    fn boxes_face_resting_four_points() {
        let a = ground();
        let b = Hull::make_cube(0.5);
        let (m, _) = collide_fresh(&a, &b, Transform::from_translation(Vec3::new(0.0, 0.99, 0.0)));
        assert_eq!(m.point_count, 4);
        assert!(close(m.normal.y, 1.0, 1e-6));
        for p in m.points() {
            assert!(close(p.separation, -0.01, 1e-5));
            assert!(close(abs_f(p.point.x), 0.5, 1e-5));
            assert!(close(abs_f(p.point.z), 0.5, 1e-5));
        }
    }

    #[test]
    fn boxes_regimes() {
        let a = ground();
        let b = Hull::make_cube(0.5);
        let at = |y: f32| collide_fresh(&a, &b, Transform::from_translation(Vec3::new(0.0, y, 0.0)));

        let (touching, _) = at(1.0);
        assert_eq!(touching.point_count, 4);
        for p in touching.points() {
            assert!(close(p.separation, 0.0, 1e-6));
        }

        let (speculative, _) = at(1.0 + 0.5 * SPECULATIVE_DISTANCE);
        assert_eq!(speculative.point_count, 4);
        for p in speculative.points() {
            assert!(close(p.separation, 0.5 * SPECULATIVE_DISTANCE, 1e-5));
        }

        let (beyond, cache) = at(1.0 + 2.0 * SPECULATIVE_DISTANCE);
        assert_eq!(beyond.point_count, 0);
        assert_ne!(SeparatingFeature::from_u8(cache.kind), SeparatingFeature::Invalid);
    }

    #[test]
    fn boxes_rotated_45_reduce_to_four() {
        // Equal squares at 45 degrees clip to an octagon; the reduction keeps four points.
        let a = Hull::make_cube(0.5);
        let b = Hull::make_cube(0.5);
        let xf = Transform::new(Vec3::new(0.0, 0.99, 0.0), rot_y_45());
        let (m, _) = collide_fresh(&a, &b, xf);
        assert_eq!(m.point_count, 4);
        assert!(close(abs_f(m.normal.y), 1.0, 1e-5));
        for p in m.points() {
            assert!(close(p.separation, -0.01, 1e-5));
        }
    }

    #[test]
    fn boxes_crossed_edges_one_point() {
        let a = Hull::make_transformed_box(0.5, 0.5, 0.5, Transform::new(Vec3::ZERO, rot_z_45()));
        let b = Hull::make_transformed_box(0.5, 0.5, 0.5, Transform::new(Vec3::ZERO, rot_x_45()));
        let gap = sqrt_f(2.0);
        let (m, cache) = collide_fresh(
            &a,
            &b,
            Transform::from_translation(Vec3::new(0.0, gap - 0.01, 0.0)),
        );
        assert_eq!(m.point_count, 1);
        assert_eq!(
            SeparatingFeature::from_u8(cache.kind),
            SeparatingFeature::EdgePairAxis
        );
        assert!(close(m.points[0].separation, -0.01, 1e-4));
        assert!(close(abs_f(m.normal.y), 1.0, 1e-4));
    }

    #[test]
    fn triangle_hull_on_ground() {
        let points = [
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::new(0.0, 0.0, 1.0),
        ];
        let triangles = [[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]];
        let Ok(tet) = Hull::from_triangles(&points, &triangles) else {
            panic!("tetrahedron hull build failed");
        };
        let a = ground();
        let (m, _) = collide_fresh(&a, &tet, Transform::from_translation(Vec3::new(0.0, 0.49, 0.0)));
        assert_eq!(m.point_count, 3);
        assert!(close(m.normal.y, 1.0, 1e-5));
        for p in m.points() {
            assert!(close(p.separation, -0.01, 1e-5));
        }

        let (beyond, _) = collide_fresh(
            &a,
            &tet,
            Transform::from_translation(Vec3::new(0.0, 0.5 + 2.0 * SPECULATIVE_DISTANCE, 0.0)),
        );
        assert_eq!(beyond.point_count, 0);
    }

    #[test]
    fn box_feature_ids_deterministic_and_stable() {
        let a = ground();
        let b = Hull::make_cube(0.5);
        let xf = Transform::from_translation(Vec3::new(0.0, 0.99, 0.0));
        let (m1, _) = collide_fresh(&a, &b, xf);
        let (m2, _) = collide_fresh(&a, &b, xf);
        assert_eq!(m1.point_count, 4);
        let ids1: Vec<u32> = m1.points().iter().map(|p| make_feature_id(p.pair)).collect();
        let ids2: Vec<u32> = m2.points().iter().map(|p| make_feature_id(p.pair)).collect();
        assert_eq!(ids1, ids2);

        let moved = Transform::from_translation(Vec3::new(1.0e-4, 0.99, 0.0));
        let (m3, _) = collide_fresh(&a, &b, moved);
        assert_eq!(feature_ids(&m1), feature_ids(&m3));
    }

    #[test]
    fn box_cache_hits_on_repeat() {
        let a = ground();
        let b = Hull::make_cube(0.5);
        let xf = Transform::from_translation(Vec3::new(0.0, 0.99, 0.0));
        let mut m = LocalManifold::default();
        let mut cache = SatCache::default();
        collide_hulls(&mut m, &a, &b, xf, &mut cache);
        assert_eq!(cache.hit, 0);
        let first = feature_ids(&m);

        collide_hulls(&mut m, &a, &b, xf, &mut cache);
        assert_eq!(cache.hit, 1);
        assert_eq!(m.point_count, 4);
        assert_eq!(feature_ids(&m), first);

        // A separated pair caches its axis and hits on the next query.
        let far = Transform::from_translation(Vec3::new(0.0, 2.0, 0.0));
        let mut cache = SatCache::default();
        collide_hulls(&mut m, &a, &b, far, &mut cache);
        assert_eq!(m.point_count, 0);
        collide_hulls(&mut m, &a, &b, far, &mut cache);
        assert_eq!(cache.hit, 1);
        assert_eq!(m.point_count, 0);
    }

    #[test]
    fn stale_cache_indices_fall_back_to_full_query() {
        let a = ground();
        let b = Hull::make_cube(0.5);
        let xf = Transform::from_translation(Vec3::new(0.0, 0.99, 0.0));
        let mut m = LocalManifold::default();
        let mut cache = SatCache {
            separation: 0.0,
            kind: SeparatingFeature::EdgePairAxis as u8,
            index_a: 250,
            index_b: 250,
            hit: 0,
        };
        collide_hulls(&mut m, &a, &b, xf, &mut cache);
        assert_eq!(m.point_count, 4);
    }

    #[test]
    fn edge_candidate_test_bounds() {
        // Endpoint above the bound always passes.
        assert_eq!(test_edge_candidate_sorted(1.0, 0.0, 0.0, 0.5), 1);
        // Perpendicular faces both below the bound: the arc peaks at sqrt(a1^2 + a2^2).
        assert_eq!(test_edge_candidate_sorted(0.4, 0.4, 0.0, 0.5), 1);
        assert_eq!(test_edge_candidate_sorted(0.3, 0.3, 0.0, 0.5), 0);
    }
}
