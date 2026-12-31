// SPDX-License-Identifier: MIT
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit
// c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3), src/manifold.c, src/manifold.h and the collision types
// of include/box3d/types.h (b3FeaturePair, b3LocalManifoldPoint, b3LocalManifold, b3SATCache,
// b3SeparatingFeature). SPDX-FileCopyrightText: 2026 Erin Catto. SPDX-License-Identifier: MIT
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
// ADR-14217. Mark: adapt. Ported: b3FindIncidentFace, b3MakeFeaturePair, b3FlipPair,
// b3ValidatePolygon, b3ClipPolygon, b3MakeFeatureId, b3GetBestAxis and the types they use. Named
// issues, none of which moves a bit: the local manifold owns a fixed array of points instead of a
// caller's buffer pointer plus capacity (the capacity is the array length); the clip buffers are
// slices with an output count.

//! Contact feature pairs, polygon clipping and the local (frame A) manifold.

use super::hull::Hull;
use super::vec_math::{FLT_MAX, Plane, Vec3, abs_f, dot, mul_add, normalize, plane_separation};

/// Most points a clipped polygon may hold (`B3_MAX_CLIP_POINTS`).
pub const MAX_CLIP_POINTS: usize = 64;

/// Most points a local manifold holds before reduction: room for a full clipped polygon.
pub const MAX_LOCAL_POINTS: usize = MAX_CLIP_POINTS;

/// Which shape a feature belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FeatureOwner {
    /// Shape A.
    ShapeA = 0,
    /// Shape B.
    ShapeB = 1,
}

/// The two edges whose crossing makes a contact point: the incoming and outgoing edge. Used to
/// match points across steps for warm starting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FeaturePair {
    /// Incoming edge owner (0 = shape A, 1 = shape B).
    pub owner1: u8,
    /// Incoming edge index.
    pub index1: u8,
    /// Outgoing edge owner.
    pub owner2: u8,
    /// Outgoing edge index.
    pub index2: u8,
}

impl FeaturePair {
    /// The pair of single-point contacts (sphere against anything).
    pub const SINGLE: FeaturePair = FeaturePair {
        owner1: 0,
        index1: 0,
        owner2: 0,
        index2: 0,
    };
}

/// A feature pair from owners and indices (`b3MakeFeaturePair`). Indices must fit a `u8`.
#[inline]
pub fn make_feature_pair(
    owner1: FeatureOwner,
    index1: usize,
    owner2: FeatureOwner,
    index2: usize,
) -> FeaturePair {
    debug_assert!(index1 <= u8::MAX as usize && index2 <= u8::MAX as usize);
    FeaturePair {
        owner1: owner1 as u8,
        index1: index1 as u8,
        owner2: owner2 as u8,
        index2: index2 as u8,
    }
}

/// Swaps the roles of A and B so that picking either hull's face as reference gives the same pair
/// (`b3FlipPair`); this keeps impulses persisting when the reference face flip-flops.
#[inline]
pub fn flip_pair(pair: FeaturePair) -> FeaturePair {
    debug_assert!(pair.owner1 <= 1 && pair.owner2 <= 1);
    FeaturePair {
        owner1: 1 - pair.owner2,
        index1: pair.index2,
        owner2: 1 - pair.owner1,
        index2: pair.index1,
    }
}

/// The 32-bit id of a feature pair (`b3MakeFeatureId`).
#[inline]
pub fn make_feature_id(pair: FeaturePair) -> u32 {
    ((pair.owner1 as u32) << 24)
        | ((pair.index1 as u32) << 16)
        | ((pair.owner2 as u32) << 8)
        | pair.index2 as u32
}

/// A polygon vertex during clipping.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ClipVertex {
    /// Position in frame A.
    pub position: Vec3,
    /// Separation from the reference plane.
    pub separation: f32,
    /// The edges that cross here.
    pub pair: FeaturePair,
}

/// The incident face of `hull` at vertex `vertex_index` against `ref_normal` (`b3FindIncidentFace`):
/// of the edges around the vertex, the one most perpendicular to `ref_normal`, then of its two
/// faces the one most anti-parallel to `ref_normal`.
#[inline]
pub fn find_incident_face(hull: &Hull, ref_normal: Vec3, vertex_index: usize) -> usize {
    debug_assert!(vertex_index < hull.vertex_count());
    let edges = &hull.edges;
    let planes = &hull.planes;
    let points = &hull.points;

    let mut min_edge_index = usize::MAX;
    let mut min_edge_projection = FLT_MAX;

    let first = hull.vertices[vertex_index].edge as usize;
    let mut edge_index = first;
    let edge_origin = points[edges[edge_index].origin as usize];
    debug_assert_eq!(edges[edge_index].origin as usize, vertex_index);

    loop {
        let twin = edges[edges[edge_index].twin as usize];
        let twin_origin = points[twin.origin as usize];
        let axis = normalize(twin_origin - edge_origin);
        let edge_projection = abs_f(dot(axis, ref_normal));
        if edge_projection < min_edge_projection {
            min_edge_index = edge_index;
            min_edge_projection = edge_projection;
        }
        edge_index = twin.next as usize;
        debug_assert_eq!(edges[edge_index].origin as usize, vertex_index);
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

/// True when each vertex's outgoing edge is the next vertex's incoming edge (`b3ValidatePolygon`).
pub fn validate_polygon(polygon: &[ClipVertex]) -> bool {
    let Some(&last) = polygon.last() else {
        return true;
    };
    let mut vertex1 = last;
    for &vertex2 in polygon {
        if vertex1.pair.owner2 != vertex2.pair.owner1 || vertex1.pair.index2 != vertex2.pair.index1 {
            return false;
        }
        vertex1 = vertex2;
    }
    true
}

/// Sutherland-Hodgman clip of `polygon` (at least 3 vertices) against `clip_plane`, keeping the
/// side with separation `<= 0` (`b3ClipPolygon`). A new crossing point takes reference edge `edge`
/// of shape A as its outgoing (entering) or incoming (leaving) feature, and its separation is
/// measured from `ref_plane`. Writes into `out` (room for `2 * polygon.len()` points) and returns
/// the count.
#[inline]
pub fn clip_polygon(
    out: &mut [ClipVertex],
    polygon: &[ClipVertex],
    clip_plane: Plane,
    edge: usize,
    ref_plane: Plane,
) -> usize {
    debug_assert!(polygon.len() >= 3);
    let count = polygon.len();
    let mut vertex1 = polygon[count - 1];
    let mut distance1 = plane_separation(clip_plane, vertex1.position);
    let mut out_count = 0;

    for &vertex2 in polygon {
        let distance2 = plane_separation(clip_plane, vertex2.position);
        if distance1 <= 0.0 && distance2 <= 0.0 {
            // Both behind the plane: keep vertex2.
            out[out_count] = vertex2;
            out_count += 1;
        } else if distance1 <= 0.0 && distance2 > 0.0 {
            // Leaving: keep the crossing, with the reference edge as its outgoing feature.
            let fraction = distance1 / (distance1 - distance2);
            let position = mul_add(vertex1.position, fraction, vertex2.position - vertex1.position);
            let mut pair = vertex2.pair;
            pair.owner2 = FeatureOwner::ShapeA as u8;
            pair.index2 = edge as u8;
            out[out_count] = ClipVertex {
                position,
                separation: plane_separation(ref_plane, position),
                pair,
            };
            out_count += 1;
        } else if distance2 <= 0.0 && distance1 > 0.0 {
            // Entering: keep the crossing, with the reference edge as its incoming feature, then
            // vertex2.
            let fraction = distance1 / (distance1 - distance2);
            let position = mul_add(vertex1.position, fraction, vertex2.position - vertex1.position);
            let mut pair = vertex1.pair;
            pair.owner1 = FeatureOwner::ShapeA as u8;
            pair.index1 = edge as u8;
            out[out_count] = ClipVertex {
                position,
                separation: plane_separation(ref_plane, position),
                pair,
            };
            out_count += 1;
            out[out_count] = vertex2;
            out_count += 1;
        }
        vertex1 = vertex2;
        distance1 = distance2;
    }
    debug_assert!(validate_polygon(&out[..out_count]));
    out_count
}

/// Which axis separates (or least overlaps) two convex shapes (`b3SeparatingFeature`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum SeparatingFeature {
    /// No cached axis.
    #[default]
    Invalid = 0,
    /// A triangle back side.
    Backside,
    /// A face of A.
    FaceAxisA,
    /// A face of B.
    FaceAxisB,
    /// An edge of A crossed with an edge of B.
    EdgePairAxis,
    /// The axis between the closest points.
    ClosestPointsAxis,
    /// Forced face of A (testing).
    ManualFaceAxisA,
    /// Forced face of B (testing).
    ManualFaceAxisB,
    /// Forced edge pair (testing).
    ManualEdgePairAxis,
}

impl SeparatingFeature {
    /// The feature for a stored byte; unknown bytes are `Invalid`.
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Backside,
            2 => Self::FaceAxisA,
            3 => Self::FaceAxisB,
            4 => Self::EdgePairAxis,
            5 => Self::ClosestPointsAxis,
            6 => Self::ManualFaceAxisA,
            7 => Self::ManualFaceAxisB,
            8 => Self::ManualEdgePairAxis,
            _ => Self::Invalid,
        }
    }
}

/// A candidate separating axis.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SeparatingAxis {
    /// Axis in frame A.
    pub normal: Vec3,
    /// Separation along the axis.
    pub separation: f32,
    /// Feature index on A.
    pub index_a: i32,
    /// Feature index on B.
    pub index_b: i32,
    /// What the axis is.
    pub kind: SeparatingFeature,
}

/// The best face-of-A, face-of-B and edge-pair axes (`b3AxisQuery`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AxisQuery {
    /// Best face of A.
    pub face_a: SeparatingAxis,
    /// Best face of B.
    pub face_b: SeparatingAxis,
    /// Best edge pair.
    pub edge: SeparatingAxis,
    /// The feature that separated, if any did (early out).
    pub separated_feature: SeparatingFeature,
}

/// The axis with the largest separation: face A over face B on a tie, an edge only when strictly
/// larger (`b3GetBestAxis`).
#[inline]
pub fn get_best_axis(query: &AxisQuery) -> SeparatingAxis {
    if query.face_a.separation > query.face_b.separation {
        if query.edge.separation > query.face_a.separation {
            return query.edge;
        }
        return query.face_a;
    }
    if query.edge.separation > query.face_b.separation {
        return query.edge;
    }
    query.face_b
}

/// Separating-axis cache kept per contact between steps (`b3SATCache`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SatCache {
    /// Separation when the cache was filled; negative for overlap.
    pub separation: f32,
    /// A [`SeparatingFeature`] byte.
    pub kind: u8,
    /// Feature index on A.
    pub index_a: u8,
    /// Feature index on B.
    pub index_b: u8,
    /// Whether the cache was reused this step.
    pub hit: u8,
}

/// A contact point in frame A, without dynamics (`b3LocalManifoldPoint`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LocalManifoldPoint {
    /// Point in frame A.
    pub point: Vec3,
    /// Separation; negative for overlap.
    pub separation: f32,
    /// The feature pair.
    pub pair: FeaturePair,
    /// Triangle index against a mesh or height field.
    pub triangle_index: i32,
    /// Triangle feature byte.
    pub triangle_feature: u8,
    /// Mesh contact flags.
    pub mesh_flags: u8,
}

/// A manifold in frame A (`b3LocalManifold`). The normal points from A to B.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LocalManifold {
    /// Normal in frame A.
    pub normal: Vec3,
    /// The triangle normal (mesh contacts).
    pub triangle_normal: Vec3,
    /// Point storage; the first `point_count` are valid.
    pub points: [LocalManifoldPoint; MAX_LOCAL_POINTS],
    /// Number of valid points.
    pub point_count: usize,
    /// Triangle index (mesh contacts).
    pub triangle_index: i32,
    /// Triangle feature byte.
    pub feature: u8,
}

impl Default for LocalManifold {
    fn default() -> Self {
        Self {
            normal: Vec3::ZERO,
            triangle_normal: Vec3::ZERO,
            points: [LocalManifoldPoint::default(); MAX_LOCAL_POINTS],
            point_count: 0,
            triangle_index: 0,
            feature: 0,
        }
    }
}

impl LocalManifold {
    /// The valid points.
    #[inline]
    pub fn points(&self) -> &[LocalManifoldPoint] {
        &self.points[..self.point_count]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flip_pair_is_an_involution_and_ids_pack() {
        let p = make_feature_pair(FeatureOwner::ShapeA, 3, FeatureOwner::ShapeB, 7);
        assert_eq!(flip_pair(flip_pair(p)), p);
        assert_eq!(make_feature_id(p), 0x0003_0107);
        assert_eq!(
            flip_pair(p),
            FeaturePair {
                owner1: 0,
                index1: 7,
                owner2: 1,
                index2: 3
            }
        );
    }

    #[test]
    fn clipping_a_square_by_a_half_plane() {
        let sq = [
            Vec3::new(-1.0, -1.0, 0.0),
            Vec3::new(1.0, -1.0, 0.0),
            Vec3::new(1.0, 1.0, 0.0),
            Vec3::new(-1.0, 1.0, 0.0),
        ];
        let poly: Vec<ClipVertex> = (0..4)
            .map(|i| ClipVertex {
                position: sq[i],
                separation: 0.0,
                pair: make_feature_pair(FeatureOwner::ShapeB, (i + 3) % 4, FeatureOwner::ShapeB, i),
            })
            .collect();
        assert!(validate_polygon(&poly));
        let mut out = [ClipVertex::default(); 8];
        let clip = Plane {
            normal: Vec3::X,
            offset: 0.5,
        };
        let refp = Plane {
            normal: Vec3::Z,
            offset: 0.0,
        };
        let n = clip_polygon(&mut out, &poly, clip, 9, refp);
        assert_eq!(n, 4);
        assert!(out[..n].iter().all(|v| v.position.x <= 0.5));
        assert!(validate_polygon(&out[..n]));
    }

    #[test]
    fn incident_face_of_a_box_is_anti_parallel() {
        let h = Hull::make_cube(1.0);
        // Vertex 0 is (+,+,+); a reference normal of -z picks the +z face (index 5).
        assert_eq!(find_incident_face(&h, -Vec3::Z, 0), 5);
        assert_eq!(find_incident_face(&h, -Vec3::X, 0), 1);
    }
}
