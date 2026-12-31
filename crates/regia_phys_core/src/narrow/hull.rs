// SPDX-License-Identifier: MIT
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit
// c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3), include/box3d/types.h (b3HullData, b3HullVertex,
// b3HullHalfEdge, b3HullFace, b3Sphere, b3Capsule), include/box3d/constants.h and src/hull.c
// (the box template and b3MakeTransformedBoxHull). SPDX-FileCopyrightText: 2026 Erin Catto.
// SPDX-License-Identifier: MIT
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
// ADR-14217. Mark: adapt. Ported: the runtime hull layout (vertices, points, half-edges, planes,
// faces, edge cosines, center, inner radius, box) with the same index widths and limits, the box
// template's topology table and the transformed-box builder. Named issues: the byte-offset blob is
// a struct of `Vec`s (no `intptr_t` arithmetic in Rust); the SoA copies, surface area, version
// and hash are not kept (the scalar narrowphase reads none of them). Also ported: the volume and
// central inertia (`b3BoxInertia` and `b3RotateInertia` for the box, the tetrahedron accumulation of
// `b3UpdateHullBulkProperties` for `from_triangles`), which `b3ComputeHullMass` reads. Added
// (Regia's own code): `Hull::from_triangles`, which merges an outward triangle hull (the cook-time
// hull builder's output) into this layout.

//! Collision shapes: sphere, capsule and the half-edge convex hull.

use std::collections::BTreeMap;

use super::vec_math::{
    Aabb, LINEAR_SLOP, Matrix3, Plane, Quaternion, Transform, Vec3, abs_f, cross, dot, make_aabb,
    make_matrix_from_quat, make_plane_from_normal_and_point, min_f, normalize, transform_plane,
    transform_point,
};

/// Most vertices a hull may have (`B3_MAX_HULL_VERTICES`).
pub const MAX_HULL_VERTICES: usize = 128;
/// Most faces a hull may have (`B3_MAX_HULL_FACES`).
pub const MAX_HULL_FACES: usize = 128;
/// Most half-edges a hull may have: the indices are `u8`.
pub const MAX_HULL_HALF_EDGES: usize = 254;

/// A sphere in its body's frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sphere {
    /// The local center.
    pub center: Vec3,
    /// The radius.
    pub radius: f32,
}

/// A capsule: a segment swept by a sphere.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Capsule {
    /// Local center of the first hemisphere.
    pub center1: Vec3,
    /// Local center of the second hemisphere.
    pub center2: Vec3,
    /// The radius of the hemispheres.
    pub radius: f32,
}

/// A hull vertex: one half-edge leaving it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HullVertex {
    /// A half-edge whose origin is this vertex.
    pub edge: u8,
}

/// A directed half-edge. Half-edges `2k` and `2k + 1` are twins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HullHalfEdge {
    /// The next half-edge counter-clockwise around the same face.
    pub next: u8,
    /// The opposite half-edge.
    pub twin: u8,
    /// The vertex this half-edge starts at.
    pub origin: u8,
    /// The face on the left of this half-edge.
    pub face: u8,
}

/// A hull face: one half-edge of its counter-clockwise loop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HullFace {
    /// A half-edge on this face.
    pub edge: u8,
}

/// A convex hull in the half-edge layout the narrowphase walks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hull {
    /// Axis-aligned box in local space.
    pub aabb: Aabb,
    /// The radius of the largest sphere at `center` inside the hull.
    pub inner_radius: f32,
    /// The local centroid.
    pub center: Vec3,
    /// One outgoing half-edge per vertex.
    pub vertices: Vec<HullVertex>,
    /// Vertex positions.
    pub points: Vec<Vec3>,
    /// Half-edges, twins adjacent.
    pub edges: Vec<HullHalfEdge>,
    /// Outward face planes.
    pub planes: Vec<Plane>,
    /// Faces.
    pub faces: Vec<HullFace>,
    /// `dot(n1, n2)` of the two faces of each full edge.
    pub edge_cosines: Vec<f32>,
    /// Volume (the mass at unit density).
    pub volume: f32,
    /// Inertia at unit density about the hull's own centroid, in hull axes.
    pub central_inertia: Matrix3,
}

/// Why [`Hull::from_triangles`] refused its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HullBuildError {
    /// A triangle index is out of range, a triangle is degenerate, or an edge is not shared by
    /// exactly two triangles.
    BadTopology,
    /// More vertices, faces or half-edges than the `u8` indices allow.
    TooLarge,
}

impl core::fmt::Display for HullBuildError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BadTopology => f.write_str("triangles do not form a closed convex hull"),
            Self::TooLarge => f.write_str("hull exceeds the vertex, face or edge limit"),
        }
    }
}

impl std::error::Error for HullBuildError {}

// The box template: half-edges as (next, twin, origin, face), from `s_boxHull`.
const BOX_VERTEX_EDGES: [u8; 8] = [8, 1, 0, 9, 13, 3, 5, 11];
const BOX_EDGES: [[u8; 4]; 24] = [
    [2, 1, 2, 0],
    [17, 0, 1, 5],
    [4, 3, 1, 0],
    [20, 2, 5, 3],
    [6, 5, 5, 0],
    [23, 4, 6, 4],
    [0, 7, 6, 0],
    [18, 6, 2, 2],
    [10, 9, 0, 1],
    [21, 8, 3, 5],
    [12, 11, 3, 1],
    [16, 10, 7, 2],
    [14, 13, 7, 1],
    [19, 12, 4, 4],
    [8, 15, 4, 1],
    [22, 14, 0, 3],
    [7, 17, 3, 2],
    [9, 16, 2, 5],
    [11, 19, 6, 2],
    [5, 18, 7, 4],
    [15, 21, 1, 3],
    [1, 20, 0, 5],
    [3, 23, 4, 3],
    [13, 22, 5, 4],
];
const BOX_FACE_EDGES: [u8; 6] = [0, 8, 16, 20, 19, 21];

impl Hull {
    /// A box with half widths `hx`, `hy`, `hz` centered at the origin.
    pub fn make_box(hx: f32, hy: f32, hz: f32) -> Self {
        Self::make_transformed_box(hx, hy, hz, Transform::IDENTITY)
    }

    /// A cube with half width `h`.
    pub fn make_cube(h: f32) -> Self {
        Self::make_box(h, h, h)
    }

    /// A box with positive half widths placed by `transform` (Box3D's `b3MakeTransformedBoxHull`).
    /// Half widths below `0.2 * LINEAR_SLOP` are raised to it.
    pub fn make_transformed_box(hx: f32, hy: f32, hz: f32, transform: Transform) -> Self {
        let min_h = 0.2 * LINEAR_SLOP;
        let h = super::vec_math::max_v(Vec3::new(min_h, min_h, min_h), Vec3::new(hx, hy, hz));
        let lower = -h;
        let upper = h;
        let planes = vec![
            transform_plane(transform, make_plane_from_normal_and_point(-Vec3::X, lower)),
            transform_plane(transform, make_plane_from_normal_and_point(Vec3::X, upper)),
            transform_plane(transform, make_plane_from_normal_and_point(-Vec3::Y, lower)),
            transform_plane(transform, make_plane_from_normal_and_point(Vec3::Y, upper)),
            transform_plane(transform, make_plane_from_normal_and_point(-Vec3::Z, lower)),
            transform_plane(transform, make_plane_from_normal_and_point(Vec3::Z, upper)),
        ];
        let corners = [
            Vec3::new(h.x, h.y, h.z),
            Vec3::new(-h.x, h.y, h.z),
            Vec3::new(-h.x, -h.y, h.z),
            Vec3::new(h.x, -h.y, h.z),
            Vec3::new(h.x, h.y, -h.z),
            Vec3::new(-h.x, h.y, -h.z),
            Vec3::new(-h.x, -h.y, -h.z),
            Vec3::new(h.x, -h.y, -h.z),
        ];
        let points: Vec<Vec3> = corners.iter().map(|&c| transform_point(transform, c)).collect();
        // The box's own bound in its frame, moved by the transform (b3AABB_Transform).
        let aabb = transform_aabb(transform, Aabb { lower, upper });
        let volume = 8.0 * h.x * h.y * h.z;
        let central_inertia = rotate_inertia(transform.q, box_inertia(volume, lower, upper));
        Hull {
            aabb,
            inner_radius: min_f(h.x, min_f(h.y, h.z)),
            center: transform.p,
            vertices: BOX_VERTEX_EDGES.iter().map(|&edge| HullVertex { edge }).collect(),
            points,
            edges: BOX_EDGES
                .iter()
                .map(|e| HullHalfEdge {
                    next: e[0],
                    twin: e[1],
                    origin: e[2],
                    face: e[3],
                })
                .collect(),
            planes,
            faces: BOX_FACE_EDGES.iter().map(|&edge| HullFace { edge }).collect(),
            // Adjacent box faces are perpendicular.
            edge_cosines: vec![0.0; 12],
            volume,
            central_inertia,
        }
    }

    /// Builds the half-edge hull from an outward-wound closed triangle hull: `points` and
    /// counter-clockwise `triangles` (as the cook-time hull builder returns). Adjacent triangles
    /// whose planes agree to within `1e-5` in normal and `LINEAR_SLOP * 0.01` in offset are
    /// merged into one polygon face. A triangle too flat to have a plane is first folded into its
    /// neighbor, and a point that only subdivides the ridge between two faces is dropped, as are
    /// points no triangle uses; the rest keep their input order.
    ///
    /// # Errors
    ///
    /// [`HullBuildError::BadTopology`] when an index is out of range, a triangle has no area and no
    /// neighbor to fold into, or an edge is not shared by exactly two triangles;
    /// [`HullBuildError::TooLarge`] past the limits.
    pub fn from_triangles(points: &[Vec3], triangles: &[[u32; 3]]) -> Result<Self, HullBuildError> {
        let n = points.len();
        if triangles.len() < 4 {
            return Err(HullBuildError::BadTopology);
        }
        let cleaned = flip_slivers(points, triangles);
        let triangles = cleaned.as_deref().unwrap_or(triangles);
        // Triangle planes.
        let mut tri_normals = Vec::with_capacity(triangles.len());
        for t in triangles {
            if t.iter().any(|&i| i as usize >= n) || t[0] == t[1] || t[1] == t[2] || t[0] == t[2] {
                return Err(HullBuildError::BadTopology);
            }
            let (a, b, c) = (
                points[t[0] as usize],
                points[t[1] as usize],
                points[t[2] as usize],
            );
            let nrm = normalize(cross(b - a, c - a));
            if nrm == Vec3::ZERO {
                return Err(HullBuildError::BadTopology);
            }
            tri_normals.push(nrm);
        }
        // Directed edge -> triangle; every directed edge appears once and its reverse once.
        let mut directed: BTreeMap<(u32, u32), usize> = BTreeMap::new();
        for (ti, t) in triangles.iter().enumerate() {
            for k in 0..3 {
                let e = (t[k], t[(k + 1) % 3]);
                if directed.insert(e, ti).is_some() {
                    return Err(HullBuildError::BadTopology);
                }
            }
        }
        for &(a, b) in directed.keys() {
            if !directed.contains_key(&(b, a)) {
                return Err(HullBuildError::BadTopology);
            }
        }
        // Union coplanar neighbours (smallest triangle index is the root, so groups are ordered).
        let mut parent: Vec<usize> = (0..triangles.len()).collect();
        fn find(parent: &mut [usize], mut i: usize) -> usize {
            while parent[i] != i {
                parent[i] = parent[parent[i]];
                i = parent[i];
            }
            i
        }
        let offset_tol = 0.01 * LINEAR_SLOP;
        for (ti, t) in triangles.iter().enumerate() {
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                let tj = directed[&(b, a)];
                let (ni, nj) = (tri_normals[ti], tri_normals[tj]);
                let pa = points[a as usize];
                if dot(ni, nj) > 1.0 - 1e-5 && abs_f(dot(ni, pa) - dot(nj, pa)) <= offset_tol {
                    let (ri, rj) = (find(&mut parent, ti), find(&mut parent, tj));
                    if ri != rj {
                        let (lo, hi) = if ri < rj { (ri, rj) } else { (rj, ri) };
                        parent[hi] = lo;
                    }
                }
            }
        }
        let roots: Vec<usize> = (0..triangles.len()).map(|i| find(&mut parent, i)).collect();
        // Face per group, in order of the group's smallest triangle.
        let mut face_of_root: BTreeMap<usize, usize> = BTreeMap::new();
        for &r in &roots {
            let next = face_of_root.len();
            face_of_root.entry(r).or_insert(next);
        }
        let face_count = face_of_root.len();
        if face_count > MAX_HULL_FACES {
            return Err(HullBuildError::TooLarge);
        }
        // Boundary edges of each face (edges whose reverse lies in another face), keyed by origin.
        let mut boundary: Vec<BTreeMap<u32, u32>> = vec![BTreeMap::new(); face_count];
        let mut first_edge: Vec<Option<(u32, u32)>> = vec![None; face_count];
        for (ti, t) in triangles.iter().enumerate() {
            let f = face_of_root[&roots[ti]];
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                let tj = directed[&(b, a)];
                if face_of_root[&roots[tj]] != f {
                    if boundary[f].insert(a, b).is_some() {
                        return Err(HullBuildError::BadTopology);
                    }
                    if first_edge[f].is_none() {
                        first_edge[f] = Some((a, b));
                    }
                }
            }
        }
        // Face loops.
        let mut loops: Vec<Vec<u32>> = Vec::with_capacity(face_count);
        for f in 0..face_count {
            let Some((start, _)) = first_edge[f] else {
                return Err(HullBuildError::BadTopology);
            };
            let mut lp = vec![start];
            let mut v = boundary[f][&start];
            while v != start {
                if lp.len() > boundary[f].len() {
                    return Err(HullBuildError::BadTopology);
                }
                lp.push(v);
                v = *boundary[f].get(&v).ok_or(HullBuildError::BadTopology)?;
            }
            if lp.len() != boundary[f].len() || lp.len() < 3 {
                return Err(HullBuildError::BadTopology);
            }
            loops.push(lp);
        }
        drop_ridge_points(points, &mut loops, offset_tol);
        // Vertex remap: used points in input order.
        let mut used = vec![false; n];
        for &a in loops.iter().flatten() {
            used[a as usize] = true;
        }
        let mut remap = vec![u32::MAX; n];
        let mut hull_points = Vec::new();
        for (i, &u) in used.iter().enumerate() {
            if u {
                remap[i] = hull_points.len() as u32;
                hull_points.push(points[i]);
            }
        }
        if hull_points.len() > MAX_HULL_VERTICES || hull_points.len() < 4 {
            return Err(if hull_points.len() < 4 {
                HullBuildError::BadTopology
            } else {
                HullBuildError::TooLarge
            });
        }
        let half_edge_count: usize = loops.iter().map(Vec::len).sum();
        if half_edge_count > MAX_HULL_HALF_EDGES {
            return Err(HullBuildError::TooLarge);
        }
        // Half-edges: a full edge gets indices 2k (first seen) and 2k + 1 (its twin).
        let mut index_of: BTreeMap<(u32, u32), usize> = BTreeMap::new();
        let mut edges = vec![HullHalfEdge::default(); half_edge_count];
        let mut next_free = 0usize;
        for lp in &loops {
            for k in 0..lp.len() {
                let (a, b) = (lp[k], lp[(k + 1) % lp.len()]);
                if !index_of.contains_key(&(a, b)) {
                    index_of.insert((a, b), next_free);
                    index_of.insert((b, a), next_free + 1);
                    next_free += 2;
                }
            }
        }
        if next_free != half_edge_count {
            return Err(HullBuildError::BadTopology);
        }
        let mut faces = Vec::with_capacity(face_count);
        let mut vertices = vec![HullVertex { edge: u8::MAX }; hull_points.len()];
        for (f, lp) in loops.iter().enumerate() {
            let m = lp.len();
            for k in 0..m {
                let (a, b, c) = (lp[k], lp[(k + 1) % m], lp[(k + 2) % m]);
                let e = index_of[&(a, b)];
                let origin = remap[a as usize] as usize;
                edges[e] = HullHalfEdge {
                    next: index_of[&(b, c)] as u8,
                    twin: (e ^ 1) as u8,
                    origin: origin as u8,
                    face: f as u8,
                };
                if vertices[origin].edge == u8::MAX {
                    vertices[origin].edge = e as u8;
                }
            }
            faces.push(HullFace {
                edge: index_of[&(lp[0], lp[1])] as u8,
            });
        }
        // Face planes: area-weighted normal of the loop, offset through the loop's mean point.
        let mut planes = Vec::with_capacity(face_count);
        for lp in &loops {
            let p0 = points[lp[0] as usize];
            let mut nsum = Vec3::ZERO;
            let mut psum = Vec3::ZERO;
            for k in 0..lp.len() {
                psum += points[lp[k] as usize];
                if k + 2 < lp.len() {
                    let (p1, p2) = (points[lp[k + 1] as usize], points[lp[k + 2] as usize]);
                    nsum += cross(p1 - p0, p2 - p0);
                }
            }
            let normal = normalize(nsum);
            if normal == Vec3::ZERO {
                return Err(HullBuildError::BadTopology);
            }
            let mean = (1.0 / lp.len() as f32) * psum;
            planes.push(make_plane_from_normal_and_point(normal, mean));
        }
        let edge_cosines = (0..half_edge_count / 2)
            .map(|k| {
                let e = edges[2 * k];
                let t = edges[2 * k + 1];
                dot(planes[e.face as usize].normal, planes[t.face as usize].normal)
            })
            .collect();
        let center = volume_centroid(&hull_points, &edges, &faces);
        let mut inner_radius = f32::MAX;
        for p in &planes {
            inner_radius = min_f(inner_radius, p.offset - dot(p.normal, center));
        }
        let (volume, central_inertia) = bulk_properties(&hull_points, &edges, &faces);
        if volume <= 0.0 {
            return Err(HullBuildError::BadTopology);
        }
        Ok(Hull {
            aabb: make_aabb(&hull_points, 0.0),
            inner_radius,
            center,
            vertices,
            points: hull_points,
            edges,
            planes,
            faces,
            edge_cosines,
            volume,
            central_inertia,
        })
    }

    /// Builds the half-edge hull from a [`crate::geom::model::ConvexPart`] by running the crate's
    /// deterministic `f64` Quickhull over the part's finite vertices and merging coplanar triangles
    /// through [`Hull::from_triangles`].
    ///
    /// # Errors
    ///
    /// [`HullBuildError::BadTopology`] when the part has fewer than 4 finite distinct non-coplanar
    /// vertices or non-finite coordinates; [`HullBuildError::TooLarge`] when authored entries
    /// exceed [`MAX_HULL_VERTICES`] before deduplication (duplicates count), or when the resulting
    /// topology exceeds [`MAX_HULL_FACES`] or [`MAX_HULL_HALF_EDGES`].
    pub fn from_convex_part(part: &crate::geom::model::ConvexPart) -> Result<Self, HullBuildError> {
        if part.vertices.len() < 4 {
            return Err(HullBuildError::BadTopology);
        }
        if part.vertices.len() > MAX_HULL_VERTICES {
            return Err(HullBuildError::TooLarge);
        }
        let mut pts: Vec<[f64; 3]> = Vec::with_capacity(part.vertices.len());
        for &v in &part.vertices {
            if !(v[0].is_finite() && v[1].is_finite() && v[2].is_finite()) {
                return Err(HullBuildError::BadTopology);
            }
            pts.push([f64::from(v[0]), f64::from(v[1]), f64::from(v[2])]);
        }
        // Sort by bits and deduplicate so input vertex order cannot alter the resulting hull.
        pts.sort_by(|a, b| {
            a[0].total_cmp(&b[0])
                .then(a[1].total_cmp(&b[1]))
                .then(a[2].total_cmp(&b[2]))
        });
        pts.dedup_by(|a, b| a.map(f64::to_bits) == b.map(f64::to_bits));
        if pts.len() < 4 {
            return Err(HullBuildError::BadTopology);
        }
        let (tri_hull, _) = crate::geom::hull::greedy_hull(&pts, MAX_HULL_VERTICES, 0.0)
            .map_err(|_| HullBuildError::BadTopology)?;
        let points: Vec<Vec3> = tri_hull
            .vertices
            .iter()
            .map(|v| Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32))
            .collect();
        let triangles: Vec<[u32; 3]> = tri_hull
            .faces
            .iter()
            .map(|f| [f[0] as u32, f[1] as u32, f[2] as u32])
            .collect();
        Self::from_triangles(&points, &triangles)
    }

    /// Vertex count.
    #[inline]
    pub fn vertex_count(&self) -> usize {
        self.points.len()
    }

    /// Half-edge count.
    #[inline]
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Face count.
    #[inline]
    pub fn face_count(&self) -> usize {
        self.faces.len()
    }
}

impl TryFrom<&crate::geom::model::ConvexPart> for Hull {
    type Error = HullBuildError;

    fn try_from(part: &crate::geom::model::ConvexPart) -> Result<Self, Self::Error> {
        Self::from_convex_part(part)
    }
}

/// The volume centroid from a fan of tetrahedra per face (about the first point, which keeps the
/// sums small).
fn volume_centroid(points: &[Vec3], edges: &[HullHalfEdge], faces: &[HullFace]) -> Vec3 {
    let origin = points[0];
    let mut volume = 0.0f32;
    let mut sum = Vec3::ZERO;
    for face in faces {
        let e0 = edges[face.edge as usize];
        let p1 = points[e0.origin as usize] - origin;
        let mut e = edges[e0.next as usize];
        let mut p2 = points[e.origin as usize] - origin;
        let mut idx = e.next;
        while idx != face.edge {
            e = edges[idx as usize];
            let p3 = points[e.origin as usize] - origin;
            let v = dot(p1, cross(p2, p3));
            volume += v;
            sum += v * (p1 + p2 + p3);
            p2 = p3;
            idx = e.next;
        }
    }
    if volume > 0.0 {
        origin + (1.0 / (4.0 * volume)) * sum
    } else {
        origin
    }
}

/// Box3D's `b3BoxInertia`: the inertia of a solid box of `mass` spanning `min` to `max`, about its
/// center.
fn box_inertia(mass: f32, min: Vec3, max: Vec3) -> Matrix3 {
    let delta = max - min;
    let ixx = mass * (delta.y * delta.y + delta.z * delta.z) / 12.0;
    let iyy = mass * (delta.x * delta.x + delta.z * delta.z) / 12.0;
    let izz = mass * (delta.x * delta.x + delta.y * delta.y) / 12.0;
    Matrix3::diagonal(ixx, iyy, izz)
}

/// Box3D's `b3RotateInertia`: `R I R^T` for the rotation of `q`.
fn rotate_inertia(q: Quaternion, central_inertia: Matrix3) -> Matrix3 {
    let r = make_matrix_from_quat(q);
    r.mul_m(central_inertia.mul_m(r.transpose()))
}

/// The volume and the unit-density central inertia of a closed hull, from the signed tetrahedra
/// each face fan makes with the first point (the accumulation of Box3D's
/// `b3UpdateHullBulkProperties`, after M. Kallay, "Computing the Moment of Inertia of a Solid
/// Defined by a Triangle Mesh"). The inertia is about the centroid this accumulation gives.
fn bulk_properties(points: &[Vec3], edges: &[HullHalfEdge], faces: &[HullFace]) -> (f32, Matrix3) {
    // The first point as origin keeps the products small and the round-off low.
    let origin = points[0];
    let mut volume = 0.0f32;
    let mut center = Vec3::ZERO;
    let (mut xx, mut xy, mut yy, mut xz, mut zz, mut yz) = (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for face in faces {
        let edge1 = face.edge;
        let mut edge2 = edges[edge1 as usize].next;
        let mut edge3 = edges[edge2 as usize].next;
        let v1 = points[edges[edge1 as usize].origin as usize] - origin;
        while edge3 != edge1 {
            let v2 = points[edges[edge2 as usize].origin as usize] - origin;
            let v3 = points[edges[edge3 as usize].origin as usize] - origin;
            // The scalar triple product v1 . (v2 x v3), in Box3D's term order.
            let d = Vec3::new(
                v2.y * v3.z - v2.z * v3.y,
                v2.z * v3.x - v2.x * v3.z,
                v2.x * v3.y - v2.y * v3.x,
            );
            let det = v1.x * d.x + v1.y * d.y + v1.z * d.z;
            volume += det;
            let v4 = v1 + (v2 + v3);
            center += det * v4;
            xx += det * (v1.x * v1.x + v2.x * v2.x + v3.x * v3.x + v4.x * v4.x);
            yy += det * (v1.y * v1.y + v2.y * v2.y + v3.y * v3.y + v4.y * v4.y);
            zz += det * (v1.z * v1.z + v2.z * v2.z + v3.z * v3.z + v4.z * v4.z);
            xy += det * (v1.x * v1.y + v2.x * v2.y + v3.x * v3.y + v4.x * v4.y);
            xz += det * (v1.x * v1.z + v2.x * v2.z + v3.x * v3.z + v4.x * v4.z);
            yz += det * (v1.y * v1.z + v2.y * v2.z + v3.y * v3.z + v4.y * v4.z);
            edge2 = edge3;
            edge3 = edges[edge3 as usize].next;
        }
    }
    let local_center = if volume > 0.0 {
        (0.25 / volume) * center
    } else {
        Vec3::ZERO
    };
    let inertia = Matrix3 {
        cx: Vec3::new(yy + zz, -xy, -xz),
        cy: Vec3::new(-xy, xx + zz, -yz),
        cz: Vec3::new(-xz, -yz, xx + yy),
    };
    let mass = volume / 6.0;
    // Box3D's `b3SubMM`: a + (-b) rounds exactly as a - b.
    let central = inertia
        .scale(1.0 / 120.0)
        .add_m(crate::linalg::steiner(mass, local_center).scale(-1.0));
    (mass, central)
}

/// The bound of `aabb` moved by `t` (Box3D's `b3AABB_Transform`): the rotated half extents summed
/// by absolute value about the moved center.
pub fn transform_aabb(t: Transform, aabb: Aabb) -> Aabb {
    let center = 0.5 * (aabb.lower + aabb.upper);
    let extent = 0.5 * (aabb.upper - aabb.lower);
    let m = super::vec_math::abs_matrix(super::vec_math::make_matrix_from_quat(t.q));
    let c = transform_point(t, center);
    let e = super::vec_math::mul_mv(m, extent);
    Aabb {
        lower: c - e,
        upper: c + e,
    }
}

/// Longest-edge fraction below which a triangle's height is rounding noise in `f32`: its computed
/// normal is then zero or points anywhere.
const SLIVER_HEIGHT: f32 = 1e-5;

/// The longest edge of a sliver as `k` (edge `t[k]`, `t[(k + 1) % 3]`), or `None` when the triangle
/// has a usable plane. Coincident corners are not a sliver: no flip gives them an area.
fn sliver_edge(points: &[Vec3], t: &[u32; 3]) -> Option<usize> {
    let p = t.map(|i| points[i as usize]);
    let len_sq = |k: usize| {
        let e = p[(k + 1) % 3] - p[k];
        dot(e, e)
    };
    let longest = (1..3).fold(0, |best, k| if len_sq(k) > len_sq(best) { k } else { best });
    if (0..3).any(|k| len_sq(k) <= 0.0) {
        return None;
    }
    let n = cross(p[1] - p[0], p[2] - p[0]);
    let base = len_sq(longest);
    // |n| = base length * height, so this compares height / base length.
    (dot(n, n) <= SLIVER_HEIGHT * SLIVER_HEIGHT * base * base).then_some(longest)
}

/// Replaces each sliver triangle and its neighbor across the sliver's longest edge by the other
/// split of the same quadrilateral, so the sliver's middle corner lies on an edge of real
/// triangles. Returns `None` when there is nothing to do.
///
/// A convex hull builder emits a sliver when a point lies on the ridge between two faces to within
/// rounding: the point is a corner of the hull, but the triangle that joins it to the ridge has no
/// area.
fn flip_slivers(points: &[Vec3], triangles: &[[u32; 3]]) -> Option<Vec<[u32; 3]>> {
    let valid = |t: &[u32; 3]| {
        t.iter().all(|&i| (i as usize) < points.len()) && t[0] != t[1] && t[1] != t[2] && t[0] != t[2]
    };
    if !triangles.iter().all(valid) || !triangles.iter().any(|t| sliver_edge(points, t).is_some()) {
        return None;
    }
    let mut out = triangles.to_vec();
    // Each useful flip removes one sliver; the bound stops two slivers trading an edge forever.
    for _ in 0..triangles.len() {
        let mut flipped = false;
        for ti in 0..out.len() {
            let Some(k) = sliver_edge(points, &out[ti]) else {
                continue;
            };
            let t = out[ti];
            let (a, b, m) = (t[k], t[(k + 1) % 3], t[(k + 2) % 3]);
            let across = out.iter().enumerate().find_map(|(tj, u)| {
                (0..3)
                    .find(|&j| u[j] == b && u[(j + 1) % 3] == a)
                    .map(|j| (tj, u[(j + 2) % 3]))
            });
            let Some((tj, d)) = across else {
                continue;
            };
            if d == m {
                continue;
            }
            out[ti] = [m, a, d];
            out[tj] = [m, d, b];
            flipped = true;
            break;
        }
        if !flipped {
            break;
        }
    }
    Some(out)
}

/// Removes points that only two faces share and that lie within `tolerance` of the line between
/// their neighbors on both. Such a point subdivides a ridge: it adds nothing to the solid, and it
/// would leave the solver a vertex with two half-edges and no corner.
fn drop_ridge_points(points: &[Vec3], loops: &mut [Vec<u32>], tolerance: f32) {
    let mut faces_at: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (f, lp) in loops.iter().enumerate() {
        for &v in lp {
            faces_at.entry(v).or_default().push(f);
        }
    }
    for (&v, faces) in &faces_at {
        let &[f, g] = faces.as_slice() else {
            continue;
        };
        if loops[f].len() < 4 || loops[g].len() < 4 {
            continue;
        }
        let lp = &loops[f];
        let Some(at) = lp.iter().position(|&x| x == v) else {
            continue;
        };
        let prev = points[lp[(at + lp.len() - 1) % lp.len()] as usize];
        let next = points[lp[(at + 1) % lp.len()] as usize];
        let (ridge, arm) = (next - prev, points[v as usize] - prev);
        let n = cross(ridge, arm);
        if dot(n, n) <= tolerance * tolerance * dot(ridge, ridge) {
            loops[f].retain(|&x| x != v);
            loops[g].retain(|&x| x != v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_topology(h: &Hull) {
        for (i, e) in h.edges.iter().enumerate() {
            assert_eq!(h.edges[e.twin as usize].twin as usize, i);
            assert_eq!(e.twin as usize, i ^ 1);
            // The twin starts where this edge ends.
            assert_eq!(h.edges[e.twin as usize].origin, h.edges[e.next as usize].origin);
            assert_eq!(h.edges[e.next as usize].face, e.face);
        }
        for (v, hv) in h.vertices.iter().enumerate() {
            assert_eq!(h.edges[hv.edge as usize].origin as usize, v);
        }
        for (f, face) in h.faces.iter().enumerate() {
            assert_eq!(h.edges[face.edge as usize].face as usize, f);
            // Every face vertex lies on its plane, every other vertex below it.
            for p in &h.points {
                assert!(super::super::vec_math::plane_separation(h.planes[f], *p) < 1e-5);
            }
        }
    }

    #[test]
    fn box_template_is_consistent() {
        let h = Hull::make_box(1.0, 2.0, 3.0);
        check_topology(&h);
        assert_eq!(h.inner_radius, 1.0);
        assert_eq!(h.aabb.upper, Vec3::new(1.0, 2.0, 3.0));
    }

    #[test]
    fn triangles_merge_into_box_faces() {
        let b = Hull::make_box(0.5, 0.5, 0.5);
        // Triangulate each box face into a fan.
        let mut tris = Vec::new();
        for face in &b.faces {
            let mut lp = Vec::new();
            let mut e = face.edge;
            loop {
                lp.push(b.edges[e as usize].origin as u32);
                e = b.edges[e as usize].next;
                if e == face.edge {
                    break;
                }
            }
            for k in 1..lp.len() - 1 {
                tris.push([lp[0], lp[k], lp[k + 1]]);
            }
        }
        let h = Hull::from_triangles(&b.points, &tris).expect("box triangles");
        check_topology(&h);
        assert_eq!(h.face_count(), 6);
        assert_eq!(h.edge_count(), 24);
        assert!(abs_f(h.inner_radius - 0.5) < 1e-6);
        assert!(super::super::vec_math::length(h.center) < 1e-6);
    }

    /// A tetrahedron whose edge 0-1 carries an extra point, joined by the zero-area triangle a hull
    /// builder leaves there.
    #[test]
    fn a_point_on_a_ridge_is_folded_away() {
        let p = [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z, Vec3::new(0.25, 0.0, 0.0)];
        let plain = [[0, 2, 1], [0, 1, 3], [1, 2, 3], [2, 0, 3]];
        // The ridge is split on the base only; the sliver closes the gap to the side face.
        let sliver = [[0, 2, 4], [4, 2, 1], [0, 4, 1], [0, 1, 3], [1, 2, 3], [2, 0, 3]];
        // The ridge is split on both faces.
        let split = [[0, 2, 4], [4, 2, 1], [0, 4, 3], [4, 1, 3], [1, 2, 3], [2, 0, 3]];
        let want = Hull::from_triangles(&p, &plain).expect("tetrahedron");
        for tris in [&sliver, &split] {
            let h = Hull::from_triangles(&p, tris).expect("split ridge");
            check_topology(&h);
            assert_eq!(h.points, want.points);
            assert_eq!(h.face_count(), 4);
            assert_eq!(h.edge_count(), 12);
            assert!(abs_f(h.volume - want.volume) < 1e-7);
        }
    }

    #[test]
    fn open_or_bad_meshes_are_refused() {
        let p = [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z];
        let tris = [[0, 2, 1], [0, 1, 3], [0, 3, 2]];
        assert_eq!(Hull::from_triangles(&p, &tris), Err(HullBuildError::BadTopology));
        let tet = [[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]];
        let h = Hull::from_triangles(&p, &tet).expect("tetrahedron");
        check_topology(&h);
        let bad = [[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 9]];
        assert_eq!(Hull::from_triangles(&p, &bad), Err(HullBuildError::BadTopology));
    }
}
