// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/mesh.c and include/box3d/types.h (`b3MeshNode`, `b3MeshData`, `b3Mesh`), MIT licence.
// Dirk Gregorius contributed portions of the upstream mesh BVH and adjacency code.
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

//! Static triangle meshes with a deterministic SAH/median BVH, edge convexity flags, neighbor
//! angles, octahedral vertex rings, overlap and ray queries, and [`TriangleSource`] support
//! (ADR-14294).
//!
//! Building is single-threaded, uses scalar `f32` arithmetic with no fused multiply-add, and never
//! iterates a hash container, so the same triangles produce identical BVH bytes on every target.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::constants::{FLT_EPSILON, FLT_MAX, LINEAR_SLOP, PI};
use crate::det_math::{DetMath, PortableTrig};
use crate::float::canonical;
use crate::geom::tri_index::{TriIndex, aabb_overlaps};
use crate::geom::tri_source::{
    BOUNDARY_EDGE_ANGLE, CONCAVE_EDGE_1, CONCAVE_EDGE_2, CONCAVE_EDGE_3, COS_5_DEG, INVERSE_CONCAVE_EDGE_1,
    INVERSE_CONCAVE_EDGE_2, INVERSE_CONCAVE_EDGE_3, SourceTriangle, TriangleSource, VERTEX_CONCAVE,
    VERTEX_FLAT, box3d_atan2, intersect_ray_triangle, quantize_edge_angle, test_bounds_overlap,
    test_bounds_ray_overlap, test_bounds_triangle_overlap,
};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Aabb, Transform, Vec3, sqrt};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

const BIN_COUNT: usize = 8;
const DESIRED_TRIANGLES_PER_LEAF: usize = 4;
const MAXIMUM_TRIANGLES_PER_LEAF: usize = 8;
const LEAF_NODE_TYPE: u32 = 3;
const MESH_STACK_SIZE: usize = 256;
const NULL_IDX: i32 = -1;

/// Lookup table for 8-bit quantized triangle neighbor angles (`s_quantizedCosSin`, Box3D `src/mesh.c`).
#[rustfmt::skip]
const QUANTIZED_COS_SIN: [(f32, f32); 255] = [
    (1.0, 0.0), (0.9999235, 0.012368159), (0.99969405, 0.024734428), (0.9993117, 0.03709691),
    (0.99877644, 0.04945372), (0.99808836, 0.061802965), (0.99724764, 0.074142754), (0.9962543, 0.0864712),
    (0.99510866, 0.09878642), (0.9938107, 0.111086525), (0.9923608, 0.12336964), (0.990759, 0.13563387),
    (0.9890057, 0.14787737), (0.9871011, 0.16009824), (0.9850455, 0.17229462), (0.98283917, 0.18446463),
    (0.98048246, 0.19660644), (0.97797585, 0.20871817), (0.97531956, 0.22079796), (0.9725141, 0.23284398),
    (0.96955985, 0.24485438), (0.9664573, 0.25682732), (0.9632069, 0.26876098), (0.9598091, 0.2806535),
    (0.95626456, 0.29250312), (0.9525737, 0.304308), (0.9487371, 0.3160663), (0.9447554, 0.32777625),
    (0.9406291, 0.33943605), (0.936359, 0.35104394), (0.9319456, 0.36259815), (0.9273896, 0.37409684),
    (0.9226918, 0.38553834), (0.9178528, 0.39692086), (0.91287345, 0.40824264), (0.9077544, 0.419502),
    (0.9024965, 0.43069714), (0.89710057, 0.44182643), (0.89156735, 0.4528881), (0.88589776, 0.4638805),
    (0.8800927, 0.47480196), (0.8741529, 0.48565078), (0.8680794, 0.4964253), (0.8618732, 0.5071239),
    (0.8555351, 0.51774484), (0.8490661, 0.52828664), (0.8424672, 0.5387476), (0.83573943, 0.5491262),
    (0.8288838, 0.55942076), (0.82190144, 0.5696297), (0.8147933, 0.57975155), (0.8075605, 0.58978474),
    (0.8002042, 0.59972763), (0.79272544, 0.60957885), (0.78512543, 0.6193367), (0.7774054, 0.62899995),
    (0.7695663, 0.6385669), (0.76160955, 0.6480362), (0.7535363, 0.65740633), (0.74534774, 0.66667587),
    (0.73704517, 0.6758435), (0.7286299, 0.6849077), (0.7201031, 0.6938671), (0.71146613, 0.70272034),
    (0.70272034, 0.71146613), (0.6938671, 0.7201031), (0.6849077, 0.7286299), (0.6758435, 0.73704517),
    (0.66667587, 0.74534774), (0.65740633, 0.7535363), (0.6480362, 0.76160955), (0.6385669, 0.7695663),
    (0.62899995, 0.7774054), (0.6193367, 0.78512543), (0.60957885, 0.79272544), (0.59972763, 0.8002042),
    (0.58978474, 0.8075605), (0.57975155, 0.8147933), (0.5696297, 0.82190144), (0.55942076, 0.8288838),
    (0.5491262, 0.83573943), (0.5387476, 0.8424672), (0.52828664, 0.8490661), (0.51774484, 0.8555351),
    (0.5071239, 0.8618732), (0.4964253, 0.8680794), (0.48565078, 0.8741529), (0.47480196, 0.8800927),
    (0.4638805, 0.88589776), (0.4528881, 0.89156735), (0.44182643, 0.89710057), (0.43069714, 0.9024965),
    (0.419502, 0.9077544), (0.40824264, 0.91287345), (0.39692086, 0.9178528), (0.38553834, 0.9226918),
    (0.37409684, 0.9273896), (0.36259815, 0.9319456), (0.35104394, 0.936359), (0.33943605, 0.9406291),
    (0.32777625, 0.9447554), (0.3160663, 0.9487371), (0.304308, 0.9525737), (0.29250312, 0.95626456),
    (0.2806535, 0.9598091), (0.26876098, 0.9632069), (0.25682732, 0.9664573), (0.24485438, 0.96955985),
    (0.23284398, 0.9725141), (0.22079796, 0.97531956), (0.20871817, 0.97797585), (0.19660644, 0.98048246),
    (0.18446463, 0.98283917), (0.17229462, 0.9850455), (0.16009824, 0.9871011), (0.14787737, 0.9890057),
    (0.13563387, 0.990759), (0.12336964, 0.9923608), (0.111086525, 0.9938107), (0.09878642, 0.99510866),
    (0.0864712, 0.9962543), (0.074142754, 0.99724764), (0.061802965, 0.99808836), (0.04945372, 0.99877644),
    (0.03709691, 0.9993117), (0.024734428, 0.99969405), (0.012368159, 0.9999235), (0.0, 1.0),
    (-0.012368159, 0.9999235), (-0.024734428, 0.99969405), (-0.03709691, 0.9993117), (-0.04945372, 0.99877644),
    (-0.061802965, 0.99808836), (-0.074142754, 0.99724764), (-0.0864712, 0.9962543), (-0.09878642, 0.99510866),
    (-0.111086525, 0.9938107), (-0.12336964, 0.9923608), (-0.13563387, 0.990759), (-0.14787737, 0.9890057),
    (-0.16009824, 0.9871011), (-0.17229462, 0.9850455), (-0.18446463, 0.98283917), (-0.19660644, 0.98048246),
    (-0.20871817, 0.97797585), (-0.22079796, 0.97531956), (-0.23284398, 0.9725141), (-0.24485438, 0.96955985),
    (-0.25682732, 0.9664573), (-0.26876098, 0.9632069), (-0.2806535, 0.9598091), (-0.29250312, 0.95626456),
    (-0.304308, 0.9525737), (-0.3160663, 0.9487371), (-0.32777625, 0.9447554), (-0.33943605, 0.9406291),
    (-0.35104394, 0.936359), (-0.36259815, 0.9319456), (-0.37409684, 0.9273896), (-0.38553834, 0.9226918),
    (-0.39692086, 0.9178528), (-0.40824264, 0.91287345), (-0.419502, 0.9077544), (-0.43069714, 0.9024965),
    (-0.44182643, 0.89710057), (-0.4528881, 0.89156735), (-0.4638805, 0.88589776), (-0.47480196, 0.8800927),
    (-0.48565078, 0.8741529), (-0.4964253, 0.8680794), (-0.5071239, 0.8618732), (-0.51774484, 0.8555351),
    (-0.52828664, 0.8490661), (-0.5387476, 0.8424672), (-0.5491262, 0.83573943), (-0.55942076, 0.8288838),
    (-0.5696297, 0.82190144), (-0.57975155, 0.8147933), (-0.58978474, 0.8075605), (-0.59972763, 0.8002042),
    (-0.60957885, 0.79272544), (-0.6193367, 0.78512543), (-0.62899995, 0.7774054), (-0.6385669, 0.7695663),
    (-0.6480362, 0.76160955), (-0.65740633, 0.7535363), (-0.66667587, 0.74534774), (-0.6758435, 0.73704517),
    (-0.6849077, 0.7286299), (-0.6938671, 0.7201031), (-0.70272034, 0.71146613), (-0.71146613, 0.70272034),
    (-0.7201031, 0.6938671), (-0.7286299, 0.6849077), (-0.73704517, 0.6758435), (-0.74534774, 0.66667587),
    (-0.7535363, 0.65740633), (-0.76160955, 0.6480362), (-0.7695663, 0.6385669), (-0.7774054, 0.62899995),
    (-0.78512543, 0.6193367), (-0.79272544, 0.60957885), (-0.8002042, 0.59972763), (-0.8075605, 0.58978474),
    (-0.8147933, 0.57975155), (-0.82190144, 0.5696297), (-0.8288838, 0.55942076), (-0.83573943, 0.5491262),
    (-0.8424672, 0.5387476), (-0.8490661, 0.52828664), (-0.8555351, 0.51774484), (-0.8618732, 0.5071239),
    (-0.8680794, 0.4964253), (-0.8741529, 0.48565078), (-0.8800927, 0.47480196), (-0.88589776, 0.4638805),
    (-0.89156735, 0.4528881), (-0.89710057, 0.44182643), (-0.9024965, 0.43069714), (-0.9077544, 0.419502),
    (-0.91287345, 0.40824264), (-0.9178528, 0.39692086), (-0.9226918, 0.38553834), (-0.9273896, 0.37409684),
    (-0.9319456, 0.36259815), (-0.936359, 0.35104394), (-0.9406291, 0.33943605), (-0.9447554, 0.32777625),
    (-0.9487371, 0.3160663), (-0.9525737, 0.304308), (-0.95626456, 0.29250312), (-0.9598091, 0.2806535),
    (-0.9632069, 0.26876098), (-0.9664573, 0.25682732), (-0.96955985, 0.24485438), (-0.9725141, 0.23284398),
    (-0.97531956, 0.22079796), (-0.97797585, 0.20871817), (-0.98048246, 0.19660644), (-0.98283917, 0.18446463),
    (-0.9850455, 0.17229462), (-0.9871011, 0.16009824), (-0.9890057, 0.14787737), (-0.990759, 0.13563387),
    (-0.9923608, 0.12336964), (-0.9938107, 0.111086525), (-0.99510866, 0.09878642), (-0.9962543, 0.0864712),
    (-0.99724764, 0.074142754), (-0.99808836, 0.061802965), (-0.99877644, 0.04945372), (-0.9993117, 0.03709691),
    (-0.99969405, 0.024734428), (-0.9999235, 0.012368159), (-1.0, 0.0),
];

#[inline]
fn get_quantized_cos_sin(code: i32) -> (f32, f32) {
    let idx = code.unsigned_abs().min(254) as usize;
    let (cos, sin) = QUANTIZED_COS_SIN[idx];
    if code < 0 { (cos, -sin) } else { (cos, sin) }
}

/// Input parameters for [`MeshData::build`] (Box3D's `b3MeshDef`).
#[derive(Clone, Copy, Debug)]
pub struct MeshDef<'a> {
    /// Vertex positions in local space.
    pub vertices: &'a [Vec3],
    /// Triangle vertex indices, three per triangle.
    pub indices: &'a [u32],
    /// Optional material index per triangle (defaults to `0`).
    pub material_indices: Option<&'a [u8]>,
    /// Merge nearby vertices within [`MeshDef::weld_tolerance`] before building.
    pub weld_vertices: bool,
    /// Per-axis tolerance used when [`MeshDef::weld_vertices`] is true.
    pub weld_tolerance: f32,
    /// Use longest-axis median split instead of 8-bin SAH.
    pub use_median_split: bool,
    /// Compute shared-edge convexity flags, quantized neighbor angles, vertex flags and vertex rings.
    pub identify_edges: bool,
    /// Reverse input winding from clockwise to counter-clockwise.
    pub clockwise_winding: bool,
}

impl<'a> MeshDef<'a> {
    /// Default definition for counter-clockwise triangles with SAH split and edge identification.
    #[must_use]
    pub fn new(vertices: &'a [Vec3], indices: &'a [u32]) -> Self {
        Self {
            vertices,
            indices,
            material_indices: None,
            weld_vertices: false,
            weld_tolerance: 0.0,
            use_median_split: false,
            identify_edges: true,
            clockwise_winding: false,
        }
    }
}

/// A triangle indexed into [`MeshData::vertices`] (`b3MeshTriangle`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MeshTriangle {
    /// First vertex index.
    pub index1: u32,
    /// Second vertex index.
    pub index2: u32,
    /// Third vertex index.
    pub index3: u32,
}

/// One node of the static mesh BVH (`b3MeshNode`).
///
/// `packed` stores the 2-bit node type/split axis in bits `0..2` (`0`/`1`/`2` = split axis of an
/// internal node, `3` = leaf) and the 30-bit right-child offset (internal) or triangle count (leaf)
/// in bits `2..32`. The left child of an internal node at index `i` is always `i + 1`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MeshNode {
    /// Lower bound of this node's AABB in unscaled mesh space.
    pub lower: Vec3,
    /// Packed axis/leaf tag (low 2 bits) and child offset or triangle count (high 30 bits).
    pub packed: u32,
    /// Upper bound of this node's AABB in unscaled mesh space.
    pub upper: Vec3,
    /// Index of the first triangle in [`MeshData::triangles`] for a leaf, `0` for an internal node.
    pub triangle_offset: u32,
}

impl MeshNode {
    /// Construct an internal BVH node.
    #[inline]
    pub const fn internal(lower: Vec3, upper: Vec3, axis: u32, right_offset: u32) -> Self {
        Self {
            lower,
            packed: (axis & 3) | (right_offset << 2),
            upper,
            triangle_offset: 0,
        }
    }

    /// Construct a leaf BVH node.
    #[inline]
    pub const fn leaf(lower: Vec3, upper: Vec3, triangle_count: u32, triangle_offset: u32) -> Self {
        Self {
            lower,
            packed: LEAF_NODE_TYPE | (triangle_count << 2),
            upper,
            triangle_offset,
        }
    }

    /// Whether this node is a leaf.
    #[inline]
    pub const fn is_leaf(self) -> bool {
        (self.packed & 3) == LEAF_NODE_TYPE
    }

    /// Split axis (`0`, `1`, or `2`) of an internal node.
    #[inline]
    pub const fn axis(self) -> usize {
        (self.packed & 3) as usize
    }

    /// Relative index offset to the right child of an internal node.
    #[inline]
    pub const fn right_child_offset(self) -> usize {
        (self.packed >> 2) as usize
    }

    /// Number of triangles in a leaf node.
    #[inline]
    pub const fn triangle_count(self) -> usize {
        (self.packed >> 2) as usize
    }
}

/// Ray hit against a [`Mesh`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MeshRayHit {
    /// Whether the ray hit a triangle.
    pub hit: bool,
    /// Hit fraction along `translation` in `(0, max_fraction)`.
    pub fraction: f32,
    /// Hit point in mesh local space (`origin + fraction * translation`).
    pub point: Vec3,
    /// Outward unit normal of the hit triangle in mesh local space.
    pub normal: Vec3,
    /// Index of the hit triangle (`-1` on miss).
    pub triangle_index: i32,
    /// Material index of the hit triangle.
    pub material_index: u8,
}

/// Static triangle mesh with a deterministic BVH and adjacency data (`b3MeshData`).
/// State hashes read canonical geometry/material/adjacency fields on every call; BVH nodes and
/// derived bounds never enter the hash. Snapshots rebuild those derived fields on restore.
#[derive(Clone, Debug, PartialEq)]
pub struct MeshData {
    /// Local-space bounds of all non-degenerate triangles.
    pub bounds: Aabb,
    /// Total single-sided surface area.
    pub surface_area: f32,
    /// Height of the BVH.
    pub tree_height: u32,
    /// Number of degenerate triangles dropped during build.
    pub degenerate_count: u32,
    /// Number of distinct material slots (`max(material_index) + 1`).
    pub material_count: u32,
    /// Flat DFS-ordered BVH nodes; index `0` is the root.
    pub nodes: Vec<MeshNode>,
    /// Mesh vertices in unscaled local space.
    pub vertices: Vec<Vec3>,
    /// Non-degenerate triangles, sorted in BVH depth-first order.
    pub triangles: Vec<MeshTriangle>,
    /// Material index per triangle (aligned with `triangles`).
    pub material_indices: Vec<u8>,
    /// Per-triangle edge convexity flags (`CONCAVE_EDGE_*`, `INVERSE_CONCAVE_EDGE_*`).
    pub flags: Vec<u8>,
    /// Quantized dihedral angles (`3 * triangles.len()` entries, or empty when `identify_edges` is false).
    pub edge_angles: Vec<i8>,
    /// Per-vertex ghost flags (`VERTEX_FLAT`, `VERTEX_CONCAVE`; empty when `identify_edges` is false).
    pub vertex_flags: Vec<u8>,
    /// Prefix offsets into `vertex_ring_entries` (`vertices.len() + 1` entries, or empty).
    pub vertex_ring_starts: Vec<u32>,
    /// Number of trailing cliff entries in each vertex's ring (`vertices.len()` entries, or empty).
    pub vertex_ring_cliff_counts: Vec<u16>,
    /// 16-bit octahedral-encoded edge and cliff directions for non-flat vertices.
    pub vertex_ring_entries: Vec<u16>,
}

/// A scaled instance of shared [`MeshData`] (`b3Mesh`).
#[derive(Clone, Debug, PartialEq)]
pub struct Mesh {
    /// Shared immutable mesh BVH and adjacency data.
    pub data: Arc<MeshData>,
    /// Per-axis scale; may be non-uniform or negative (reflected), never near zero.
    pub scale: Vec3,
}

impl Mesh {
    /// Construct a [`Mesh`] at unit scale `(1, 1, 1)`.
    #[must_use]
    pub fn from_data(data: Arc<MeshData>) -> Self {
        Self {
            data,
            scale: Vec3::new(1.0, 1.0, 1.0),
        }
    }

    /// Construct a [`Mesh`] with a finite per-axis scale whose components have magnitude above
    /// `1e-6`.
    ///
    /// Returns `None` for an invalid scale, overflowing scaled bounds, or unrepresentable scaled
    /// triangle centers, edges, or normals. Scaling happens per query, so a finite stored mesh can
    /// still overflow once scaled; this rejects those instances up front.
    #[must_use]
    pub fn with_scale(data: Arc<MeshData>, scale: Vec3) -> Option<Self> {
        let mesh = Self { data, scale };
        if !mesh.is_valid() || !mesh.has_finite_scaled_triangles() {
            return None;
        }
        Some(mesh)
    }

    fn has_finite_scaled_triangles(&self) -> bool {
        let vertex = |index: u32| {
            self.data
                .vertices
                .get(index as usize)
                .map(|&v| mul_vv(self.scale, v))
        };
        self.data.triangles.iter().all(|triangle| {
            let (Some(a), Some(b), Some(c)) = (
                vertex(triangle.index1),
                vertex(triangle.index2),
                vertex(triangle.index3),
            ) else {
                return false;
            };
            let bounds = Aabb {
                lower: min_v(a, min_v(b, c)),
                upper: max_v(a, max_v(b, c)),
            };
            if !aabb_center(bounds).is_finite() {
                return false;
            }
            let edges = [b - a, c - a, c - b];
            if edges.iter().any(|edge| !edge.dot(*edge).is_finite()) {
                return false;
            }
            let normal = edges[0].cross(edges[1]);
            let normal_squared = normal.dot(normal);
            normal_squared.is_finite() && normal_squared > 0.0
        })
    }

    /// Build a [`Mesh`] directly from a [`MeshDef`] at unit scale.
    #[must_use]
    pub fn build(def: &MeshDef<'_>) -> Option<Self> {
        MeshData::build(def).map(|d| Self::from_data(Arc::new(d)))
    }

    /// Whether the mesh data is non-empty, every scale component is finite and non-zero, and the
    /// scaled bounds have a finite center and surface area.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let lo = mul_vv(self.scale, self.data.bounds.lower);
        let hi = mul_vv(self.scale, self.data.bounds.upper);
        let bounds = Aabb {
            lower: min_v(lo, hi),
            upper: max_v(lo, hi),
        };
        !self.data.nodes.is_empty()
            && !self.data.triangles.is_empty()
            && self.scale.is_finite()
            && self.scale.x.abs() > 1e-6
            && self.scale.y.abs() > 1e-6
            && self.scale.z.abs() > 1e-6
            && is_sane_aabb(bounds)
            && aabb_center(bounds).is_finite()
            && aabb_area(bounds).is_finite()
    }

    /// World-space AABB at `transform` (`b3ComputeMeshAABB`).
    #[must_use]
    pub fn compute_aabb(&self, transform: Transform) -> Aabb {
        let s_lo = mul_vv(self.scale, self.data.bounds.lower);
        let s_hi = mul_vv(self.scale, self.data.bounds.upper);
        let local = Aabb {
            lower: min_v(s_lo, s_hi),
            upper: max_v(s_lo, s_hi),
        };
        transform_aabb(transform, local)
    }

    /// Candidate triangle ids overlapping `local_aabb` in upstream BVH depth-first traversal order.
    ///
    /// This is the index-level entry point consumed by `TriIndex` adapters without re-implementing
    /// the BVH traversal.
    pub fn visit_overlap_ids(&self, local_aabb: Aabb, visit: &mut dyn FnMut(u32) -> bool) {
        self.visit_overlap_ids_generic(local_aabb, |tri_idx| visit(tri_idx as u32));
    }

    /// Returns only the scaled counter-clockwise vertices of triangle `id`, skipping edge flags
    /// and material lookup.
    #[inline]
    #[must_use]
    pub fn triangle_vertices(&self, id: u32) -> Option<[Vec3; 3]> {
        let idx = id as usize;
        let tri = *self.data.triangles.get(idx)?;
        let vertices = &self.data.vertices;
        let v1 = vertices[tri.index1 as usize];
        let v2 = vertices[tri.index2 as usize];
        let v3 = vertices[tri.index3 as usize];
        let s = self.scale;
        if s.x == 1.0 && s.y == 1.0 && s.z == 1.0 {
            return Some([v1, v2, v3]);
        }
        let ccw = s.x * s.y * s.z > 0.0;
        let a = mul_vv(s, v1);
        let (b, c) = if ccw {
            (mul_vv(s, v2), mul_vv(s, v3))
        } else {
            (mul_vv(s, v3), mul_vv(s, v2))
        };
        Some([a, b, c])
    }

    /// Ray cast in mesh local space (`b3RayCastMesh`). Ties at the exact same fraction go to the
    /// lower triangle id.
    #[must_use]
    pub fn ray_cast(&self, origin: Vec3, translation: Vec3, max_fraction: f32) -> MeshRayHit {
        let mut best = MeshRayHit {
            hit: false,
            fraction: max_fraction,
            point: Vec3::ZERO,
            normal: Vec3::ZERO,
            triangle_index: NULL_IDX,
            material_index: 0,
        };
        if self.data.nodes.is_empty() || max_fraction <= 0.0 {
            return best;
        }

        let mesh_scale = self.scale;
        let inv_scale = Vec3::new(1.0 / mesh_scale.x, 1.0 / mesh_scale.y, 1.0 / mesh_scale.z);
        let ccw = mesh_scale.x * mesh_scale.y * mesh_scale.z > 0.0;

        let inv_start = mul_vv(inv_scale, origin);
        let inv_delta = mul_vv(inv_scale, translation);
        let mut inv_end = inv_start + inv_delta.scale(max_fraction);
        let mut inv_min = min_v(inv_start, inv_end);
        let mut inv_max = max_v(inv_start, inv_end);

        let nodes = &self.data.nodes;
        let triangles = &self.data.triangles;
        let vertices = &self.data.vertices;
        let materials = &self.data.material_indices;

        let mut stack = [0usize; MESH_STACK_SIZE];
        let mut sp = 0usize;
        let mut node_idx = 0usize;

        loop {
            let node = nodes[node_idx];
            if test_bounds_overlap(node.lower, node.upper, inv_min, inv_max)
                && test_bounds_ray_overlap(node.lower, node.upper, inv_start, inv_delta)
            {
                if node.is_leaf() {
                    let tri_count = node.triangle_count();
                    let tri_offset = node.triangle_offset as usize;
                    for i in 0..tri_count {
                        let tri_idx = tri_offset + i;
                        let tri = triangles[tri_idx];
                        let v1 = mul_vv(mesh_scale, vertices[tri.index1 as usize]);
                        let (v2, v3) = if ccw {
                            (
                                mul_vv(mesh_scale, vertices[tri.index2 as usize]),
                                mul_vv(mesh_scale, vertices[tri.index3 as usize]),
                            )
                        } else {
                            (
                                mul_vv(mesh_scale, vertices[tri.index3 as usize]),
                                mul_vv(mesh_scale, vertices[tri.index2 as usize]),
                            )
                        };

                        let alpha = intersect_ray_triangle(origin, translation, v1, v2, v3);
                        let is_better = alpha < best.fraction
                            || (best.hit && alpha == best.fraction && (tri_idx as i32) < best.triangle_index);
                        if is_better {
                            let e1 = v2 - v1;
                            let e2 = v3 - v1;
                            best.normal = e1.cross(e2).normalize();
                            best.point = origin + translation.scale(alpha);
                            best.fraction = alpha;
                            best.triangle_index = tri_idx as i32;
                            best.material_index = materials[tri_idx];
                            best.hit = true;

                            inv_end = inv_start + inv_delta.scale(alpha);
                            inv_min = min_v(inv_start, inv_end);
                            inv_max = max_v(inv_start, inv_end);
                        }
                    }
                } else {
                    let axis = node.axis();
                    let left = node_idx + 1;
                    let right = node_idx + node.right_child_offset();
                    if inv_delta.get(axis) > 0.0 {
                        debug_assert!(sp < MESH_STACK_SIZE);
                        stack[sp] = right;
                        sp += 1;
                        node_idx = left;
                    } else {
                        debug_assert!(sp < MESH_STACK_SIZE);
                        stack[sp] = left;
                        sp += 1;
                        node_idx = right;
                    }
                    continue;
                }
            }

            if sp == 0 {
                break;
            }
            sp -= 1;
            node_idx = stack[sp];
        }

        best
    }

    #[inline]
    fn visit_overlap_ids_generic<F: FnMut(usize) -> bool>(&self, bounds: Aabb, mut visit: F) {
        if self.data.nodes.is_empty() {
            return;
        }
        let Some((lo, hi)) = unscale_query_box(
            self.scale,
            [bounds.lower.x, bounds.lower.y, bounds.lower.z],
            [bounds.upper.x, bounds.upper.y, bounds.upper.z],
        ) else {
            return;
        };
        let inv_min = Vec3::new(lo[0], lo[1], lo[2]);
        let inv_max = Vec3::new(hi[0], hi[1], hi[2]);
        let inv_center = (inv_min + inv_max).scale(0.5);
        let inv_extent = inv_max - inv_center;

        let nodes = &self.data.nodes;
        let triangles = &self.data.triangles;
        let vertices = &self.data.vertices;

        if !test_bounds_overlap(nodes[0].lower, nodes[0].upper, inv_min, inv_max) {
            return;
        }

        let mut stack = [0usize; MESH_STACK_SIZE];
        let mut sp = 0usize;
        let mut node_idx = 0usize;

        loop {
            let node = &nodes[node_idx];
            if node.is_leaf() {
                let tri_count = node.triangle_count();
                let tri_offset = node.triangle_offset as usize;
                for i in 0..tri_count {
                    let tri_idx = tri_offset + i;
                    let tri = triangles[tri_idx];
                    let v1 = vertices[tri.index1 as usize];
                    let v2 = vertices[tri.index2 as usize];
                    let v3 = vertices[tri.index3 as usize];

                    let tri_min = min_v(v1, min_v(v2, v3));
                    let tri_max = max_v(v1, max_v(v2, v3));
                    if test_bounds_overlap(tri_min, tri_max, inv_min, inv_max)
                        && test_bounds_triangle_overlap(inv_center, inv_extent, v1, v2, v3)
                        && !visit(tri_idx)
                    {
                        return;
                    }
                }
            } else {
                let left = node_idx + 1;
                let right = node_idx + node.right_child_offset();
                let overlap_left =
                    test_bounds_overlap(nodes[left].lower, nodes[left].upper, inv_min, inv_max);
                let overlap_right =
                    test_bounds_overlap(nodes[right].lower, nodes[right].upper, inv_min, inv_max);

                if overlap_left {
                    if overlap_right {
                        debug_assert!(sp < MESH_STACK_SIZE);
                        stack[sp] = right;
                        sp += 1;
                    }
                    node_idx = left;
                    continue;
                }
                if overlap_right {
                    node_idx = right;
                    continue;
                }
            }

            if sp == 0 {
                break;
            }
            sp -= 1;
            node_idx = stack[sp];
        }
    }

    fn visit_overlap_impl(&self, bounds: Aabb, visit: &mut dyn FnMut(usize, Vec3, Vec3, Vec3) -> bool) {
        let mesh_scale = self.scale;
        let ccw = mesh_scale.x * mesh_scale.y * mesh_scale.z > 0.0;
        let triangles = &self.data.triangles;
        let vertices = &self.data.vertices;
        self.visit_overlap_ids_generic(bounds, |tri_idx| {
            let tri = triangles[tri_idx];
            let v1 = vertices[tri.index1 as usize];
            let v2 = vertices[tri.index2 as usize];
            let v3 = vertices[tri.index3 as usize];
            let a = mul_vv(mesh_scale, v1);
            let (b, c) = if ccw {
                (mul_vv(mesh_scale, v2), mul_vv(mesh_scale, v3))
            } else {
                (mul_vv(mesh_scale, v3), mul_vv(mesh_scale, v2))
            };
            visit(tri_idx, a, b, c)
        });
    }

    /// Triangle `id` in scaled local space with its edge flags and material.
    fn scaled_triangle(&self, id: u32) -> Option<SourceTriangle> {
        let idx = id as usize;
        if idx >= self.data.triangles.len() {
            return None;
        }
        let tri = self.data.triangles[idx];
        let s = self.scale;
        let ccw = s.x * s.y * s.z > 0.0;
        let a = mul_vv(s, self.data.vertices[tri.index1 as usize]);
        let (b, c) = if ccw {
            (
                mul_vv(s, self.data.vertices[tri.index2 as usize]),
                mul_vv(s, self.data.vertices[tri.index3 as usize]),
            )
        } else {
            (
                mul_vv(s, self.data.vertices[tri.index3 as usize]),
                mul_vv(s, self.data.vertices[tri.index2 as usize]),
            )
        };
        let raw_flags = self.data.flags[idx];
        let edge_flags = if ccw {
            raw_flags
        } else {
            // Reflection swaps vertices 1 and 2, so edges 0 and 2 swap and front/back invert.
            let c0 = (raw_flags & CONCAVE_EDGE_1) != 0;
            let c1 = (raw_flags & CONCAVE_EDGE_2) != 0;
            let c2 = (raw_flags & CONCAVE_EDGE_3) != 0;
            let ic0 = (raw_flags & INVERSE_CONCAVE_EDGE_1) != 0;
            let ic1 = (raw_flags & INVERSE_CONCAVE_EDGE_2) != 0;
            let ic2 = (raw_flags & INVERSE_CONCAVE_EDGE_3) != 0;
            let mut f = 0u8;
            if ic2 {
                f |= CONCAVE_EDGE_1;
            }
            if ic1 {
                f |= CONCAVE_EDGE_2;
            }
            if ic0 {
                f |= CONCAVE_EDGE_3;
            }
            if c2 {
                f |= INVERSE_CONCAVE_EDGE_1;
            }
            if c1 {
                f |= INVERSE_CONCAVE_EDGE_2;
            }
            if c0 {
                f |= INVERSE_CONCAVE_EDGE_3;
            }
            f
        };
        Some(SourceTriangle {
            id,
            vertices: [a, b, c],
            edge_flags,
            material: self.data.material_indices[idx],
        })
    }

    /// Reconstruct the neighbor triangle's unit normal across `edge_index` (`b3GetMeshNeighborNormal`).
    #[must_use]
    pub fn get_neighbor_normal(&self, triangle_index: usize, mut edge_index: usize) -> Option<Vec3> {
        if triangle_index >= self.data.triangles.len() || edge_index >= 3 {
            return None;
        }
        if self.data.edge_angles.is_empty() {
            return None;
        }
        let scale = self.scale;
        if scale.x * scale.y * scale.z < 0.0 {
            edge_index = 2 - edge_index;
        }
        let quantized = self.data.edge_angles[3 * triangle_index + edge_index];
        if quantized == BOUNDARY_EDGE_ANGLE {
            return None;
        }

        let tri = self.data.triangles[triangle_index];
        let indices = [tri.index1 as usize, tri.index2 as usize, tri.index3 as usize];
        let a = self.data.vertices[indices[edge_index]];
        let b = self.data.vertices[indices[(edge_index + 1) % 3]];
        let c = self.data.vertices[indices[(edge_index + 2) % 3]];
        let n = (b - a).cross(c - a).normalize();
        let outward = (b - a).normalize().cross(n);

        let (cosine, sine) = get_quantized_cos_sin(2 * i32::from(quantized));
        let unscaled = n.scale(cosine) + outward.scale(sine);

        let abs_s = scale.abs();
        if abs_s.y == abs_s.x && abs_s.z == abs_s.x {
            return Some(Vec3::new(
                if scale.x < 0.0 { -unscaled.x } else { unscaled.x },
                if scale.y < 0.0 { -unscaled.y } else { unscaled.y },
                if scale.z < 0.0 { -unscaled.z } else { unscaled.z },
            ));
        }

        let inv_scale = Vec3::new(1.0 / scale.x, 1.0 / scale.y, 1.0 / scale.z);
        Some(mul_vv(inv_scale, unscaled).normalize())
    }

    fn vertex_index_for_corner(&self, tri: MeshTriangle, mut vertex_index: usize) -> usize {
        if self.scale.x * self.scale.y * self.scale.z < 0.0 {
            vertex_index = (3 - vertex_index) % 3;
        }
        match vertex_index {
            0 => tri.index1 as usize,
            1 => tri.index2 as usize,
            _ => tri.index3 as usize,
        }
    }

    /// Return the vertex ghost flag (`VERTEX_FLAT`, `VERTEX_CONCAVE`) for a triangle corner
    /// (`b3GetMeshVertexFlag`).
    #[must_use]
    pub fn get_vertex_flag(&self, triangle_index: usize, vertex_index: usize) -> u8 {
        if triangle_index >= self.data.triangles.len() || vertex_index >= 3 {
            return VERTEX_FLAT;
        }
        if self.data.vertex_flags.is_empty() {
            return VERTEX_FLAT;
        }
        let tri = self.data.triangles[triangle_index];
        let v = self.vertex_index_for_corner(tri, vertex_index);
        self.data.vertex_flags[v]
    }

    /// Test whether `normal` (in scaled mesh local space) lies in the vertex's admissible Voronoi
    /// cone (`b3IsInMeshVertexRing`).
    #[must_use]
    pub fn is_in_vertex_ring(
        &self,
        triangle_index: usize,
        vertex_index: usize,
        normal: Vec3,
        tolerance: f32,
    ) -> bool {
        if triangle_index >= self.data.triangles.len() || vertex_index >= 3 {
            return false;
        }
        if self.data.vertex_ring_starts.is_empty() {
            return true;
        }
        let tri = self.data.triangles[triangle_index];
        let vertex = self.vertex_index_for_corner(tri, vertex_index);

        let scale = self.scale;
        let abs_s = scale.abs();
        let uniform = abs_s.y == abs_s.x && abs_s.z == abs_s.x;
        let (edge_scale, cliff_scale) = if uniform {
            let s = Vec3::new(
                if scale.x < 0.0 { -1.0 } else { 1.0 },
                if scale.y < 0.0 { -1.0 } else { 1.0 },
                if scale.z < 0.0 { -1.0 } else { 1.0 },
            );
            (s, s)
        } else {
            (scale, Vec3::new(1.0 / scale.x, 1.0 / scale.y, 1.0 / scale.z))
        };

        let start = self.data.vertex_ring_starts[vertex] as usize;
        let end = self.data.vertex_ring_starts[vertex + 1] as usize;
        if start == end {
            // Flat vertex: normal must match the face normal within tolerance.
            let v1 = self.data.vertices[tri.index1 as usize];
            let v2 = self.data.vertices[tri.index2 as usize];
            let v3 = self.data.vertices[tri.index3 as usize];
            let face_normal = (v2 - v1).cross(v3 - v1).normalize();
            let face_normal = mul_vv(cliff_scale, face_normal).normalize();
            let cos_angle = normal.dot(face_normal);
            return cos_angle > 0.0 && cos_angle * cos_angle >= 1.0 - tolerance * tolerance;
        }

        let entry_count = end - start;
        let cliff_count = self.data.vertex_ring_cliff_counts[vertex] as usize;
        let edge_count = entry_count.saturating_sub(cliff_count);

        let edge_normal = mul_vv(edge_scale, normal);
        let cliff_normal = mul_vv(cliff_scale, normal);

        for i in 0..entry_count {
            let is_cliff = i >= edge_count;
            let direction = decode_ring_direction(self.data.vertex_ring_entries[start + i]);
            let lean = if is_cliff { cliff_normal } else { edge_normal }.dot(direction);
            let mut limit = tolerance;
            if !uniform {
                let s = if is_cliff { cliff_scale } else { edge_scale };
                limit *= mul_vv(s, direction).length();
            }
            if lean.is_nan() || limit.is_nan() || lean > limit {
                return false;
            }
        }
        true
    }
}

impl TriangleSource for Mesh {
    fn visit_overlaps(&self, aabb: Aabb, visit: &mut dyn FnMut(SourceTriangle) -> bool) {
        let flags = &self.data.flags;
        let materials = &self.data.material_indices;
        let ccw = self.scale.x * self.scale.y * self.scale.z > 0.0;
        self.visit_overlap_impl(aabb, &mut |tri_idx, a, b, c| {
            let raw_flags = flags[tri_idx];
            let edge_flags = if ccw {
                raw_flags
            } else {
                reflect_edge_flags(raw_flags)
            };
            visit(SourceTriangle {
                id: tri_idx as u32,
                vertices: [a, b, c],
                edge_flags,
                material: materials[tri_idx],
            })
        });
    }

    fn visit_overlap_ids(&self, aabb: Aabb, visit: &mut dyn FnMut(u32) -> bool) {
        self.visit_overlap_ids_generic(aabb, |tri_idx| visit(tri_idx as u32));
    }

    fn triangle_by_id(&self, id: u32) -> Option<SourceTriangle> {
        self.scaled_triangle(id)
    }

    fn triangle_vertices_by_id(&self, id: u32) -> Option<[Vec3; 3]> {
        self.triangle_vertices(id)
    }

    fn bounds(&self) -> Aabb {
        let s_lo = mul_vv(self.scale, self.data.bounds.lower);
        let s_hi = mul_vv(self.scale, self.data.bounds.upper);
        Aabb {
            lower: min_v(s_lo, s_hi),
            upper: max_v(s_lo, s_hi),
        }
    }

    fn neighbor_normal(&self, id: u32, edge_index: usize) -> Option<Vec3> {
        self.get_neighbor_normal(id as usize, edge_index)
    }

    fn is_convex_vertex(&self, id: u32, vertex_index: usize) -> bool {
        let f = self.get_vertex_flag(id as usize, vertex_index);
        (f & (VERTEX_FLAT | VERTEX_CONCAVE)) == 0
    }

    fn is_in_vertex_cone(&self, id: u32, vertex_index: usize, local_normal: Vec3, tolerance: f32) -> bool {
        self.is_in_vertex_ring(id as usize, vertex_index, local_normal, tolerance)
    }
}

/// Visit candidate triangle ids in `data` whose unscaled AABB overlaps `[inv_min, inv_max]`, in
/// Box3D's depth-first BVH traversal order (left child before right child).
fn visit_mesh_data_aabb_ids(
    data: &MeshData,
    inv_min: [f32; 3],
    inv_max: [f32; 3],
    visit: &mut dyn FnMut(u32) -> bool,
) -> bool {
    if data.nodes.is_empty() {
        return false;
    }
    let nodes = &data.nodes;
    let root_lo = [nodes[0].lower.x, nodes[0].lower.y, nodes[0].lower.z];
    let root_hi = [nodes[0].upper.x, nodes[0].upper.y, nodes[0].upper.z];
    if !aabb_overlaps(root_lo, root_hi, inv_min, inv_max) {
        return false;
    }

    let triangles = &data.triangles;
    let vertices = &data.vertices;
    let mut stack = [0usize; MESH_STACK_SIZE];
    let mut sp = 0usize;
    let mut node_idx = 0usize;

    loop {
        let node = nodes[node_idx];
        if node.is_leaf() {
            let tri_count = node.triangle_count();
            let tri_offset = node.triangle_offset as usize;
            for i in 0..tri_count {
                let tri_idx = tri_offset + i;
                let tri = triangles[tri_idx];
                let v1 = vertices[tri.index1 as usize];
                let v2 = vertices[tri.index2 as usize];
                let v3 = vertices[tri.index3 as usize];
                let tri_lo = [
                    min_f(v1.x, min_f(v2.x, v3.x)),
                    min_f(v1.y, min_f(v2.y, v3.y)),
                    min_f(v1.z, min_f(v2.z, v3.z)),
                ];
                let tri_hi = [
                    max_f(v1.x, max_f(v2.x, v3.x)),
                    max_f(v1.y, max_f(v2.y, v3.y)),
                    max_f(v1.z, max_f(v2.z, v3.z)),
                ];
                if aabb_overlaps(tri_lo, tri_hi, inv_min, inv_max) && visit(tri_idx as u32) {
                    return true;
                }
            }
        } else {
            let left = node_idx + 1;
            let right = node_idx + node.right_child_offset();
            let l = &nodes[left];
            let r = &nodes[right];
            let overlap_left = aabb_overlaps(
                [l.lower.x, l.lower.y, l.lower.z],
                [l.upper.x, l.upper.y, l.upper.z],
                inv_min,
                inv_max,
            );
            let overlap_right = aabb_overlaps(
                [r.lower.x, r.lower.y, r.lower.z],
                [r.upper.x, r.upper.y, r.upper.z],
                inv_min,
                inv_max,
            );
            if overlap_left {
                if overlap_right {
                    debug_assert!(sp < MESH_STACK_SIZE);
                    stack[sp] = right;
                    sp += 1;
                }
                node_idx = left;
                continue;
            }
            if overlap_right {
                node_idx = right;
                continue;
            }
        }
        if sp == 0 {
            break;
        }
        sp -= 1;
        node_idx = stack[sp];
    }
    false
}

/// Transform a query box `[lo, hi]` from scaled mesh space into unscaled mesh space, preserving
/// infinite bounds (used by [`TriIndex::query_column`]). Returns `None` on inverted or NaN input
/// or a zero/non-finite scale axis.
fn unscale_query_box(scale: Vec3, lo: [f32; 3], hi: [f32; 3]) -> Option<([f32; 3], [f32; 3])> {
    if lo[0] > hi[0]
        || lo[1] > hi[1]
        || lo[2] > hi[2]
        || lo.iter().any(|v| v.is_nan())
        || hi.iter().any(|v| v.is_nan())
    {
        return None;
    }
    let axes = [scale.x, scale.y, scale.z];
    let mut inv_min = [0.0f32; 3];
    let mut inv_max = [0.0f32; 3];
    for i in 0..3 {
        let s = axes[i];
        if !s.is_finite() || s == 0.0 {
            return None;
        }
        // Include forward multiplication rounding before dividing, then include division rounding.
        let a = lo[i].next_down() / s;
        let b = hi[i].next_up() / s;
        if s > 0.0 {
            inv_min[i] = a.next_down();
            inv_max[i] = b.next_up();
        } else {
            inv_min[i] = b.next_down();
            inv_max[i] = a.next_up();
        }
    }
    Some((inv_min, inv_max))
}

impl TriIndex for MeshData {
    /// Candidate triangle ids overlapping `[lo, hi]` in Box3D's depth-first BVH traversal order
    /// (left child before right child; ascending triangle id on DFS-ordered [`MeshData::triangles`]).
    fn query_box(&self, lo: [f32; 3], hi: [f32; 3], out: &mut Vec<u32>) {
        out.clear();
        if lo[0] > hi[0]
            || lo[1] > hi[1]
            || lo[2] > hi[2]
            || lo.iter().any(|v| v.is_nan())
            || hi.iter().any(|v| v.is_nan())
        {
            return;
        }
        visit_mesh_data_aabb_ids(self, lo, hi, &mut |id| {
            out.push(id);
            false
        });
    }

    fn any_in_box(&self, lo: [f32; 3], hi: [f32; 3], visit: &mut dyn FnMut(u32) -> bool) -> bool {
        if lo[0] > hi[0]
            || lo[1] > hi[1]
            || lo[2] > hi[2]
            || lo.iter().any(|v| v.is_nan())
            || hi.iter().any(|v| v.is_nan())
        {
            return false;
        }
        visit_mesh_data_aabb_ids(self, lo, hi, visit)
    }
}

// Filter widened inverse candidates against the exact exported, scaled triangle bounds.
fn scaled_triangle_overlaps(mesh: &Mesh, id: u32, lo: [f32; 3], hi: [f32; 3]) -> bool {
    let Some(tri) = mesh.triangle_by_id(id) else {
        return false;
    };
    let [a, b, c] = tri.vertices;
    let lower = min_v(a, min_v(b, c));
    let upper = max_v(a, max_v(b, c));
    aabb_overlaps([lower.x, lower.y, lower.z], [upper.x, upper.y, upper.z], lo, hi)
}

impl TriIndex for Mesh {
    /// Candidate triangle ids overlapping `[lo, hi]` in scaled mesh space, in Box3D's depth-first
    /// BVH traversal order.
    fn query_box(&self, lo: [f32; 3], hi: [f32; 3], out: &mut Vec<u32>) {
        out.clear();
        let Some((inv_min, inv_max)) = unscale_query_box(self.scale, lo, hi) else {
            return;
        };
        visit_mesh_data_aabb_ids(&self.data, inv_min, inv_max, &mut |id| {
            if scaled_triangle_overlaps(self, id, lo, hi) {
                out.push(id);
            }
            false
        });
    }

    fn any_in_box(&self, lo: [f32; 3], hi: [f32; 3], visit: &mut dyn FnMut(u32) -> bool) -> bool {
        let Some((inv_min, inv_max)) = unscale_query_box(self.scale, lo, hi) else {
            return false;
        };
        visit_mesh_data_aabb_ids(&self.data, inv_min, inv_max, &mut |id| {
            scaled_triangle_overlaps(self, id, lo, hi) && visit(id)
        })
    }
}

/// Standalone deterministic BVH [`TriIndex`] over an external stored triangle list.
///
/// Built with the same 8-bin SAH / median split rules as [`MeshData::build`], while preserving the
/// caller's original `u32` triangle ids unchanged. This is a derived acceleration cache: never
/// hashed into [`StateHash`] and rebuilt on snapshot restore.
///
/// Visit order is pinned to Box3D's depth-first BVH traversal order (left child before right
/// child, leaf entries in partition order).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BvhTriIndex {
    nodes: Vec<MeshNode>,
    tri_ids: Vec<u32>,
    tri_bounds: Vec<([f32; 3], [f32; 3])>,
}

impl BvhTriIndex {
    /// Build an 8-bin SAH BVH index over `triangles`, keeping each triangle's index `0..len` as
    /// its `u32` id. Triangles with any non-finite coordinate are skipped.
    #[must_use]
    pub fn from_triangles(triangles: &[[[f32; 3]; 3]]) -> Self {
        Self::from_triangles_with(triangles, false)
    }

    /// Build a BVH index over `triangles`, choosing median split when `use_median_split` is `true`
    /// or 8-bin SAH otherwise, keeping each triangle's index `0..len` as its `u32` id.
    #[must_use]
    pub fn from_triangles_with(triangles: &[[[f32; 3]; 3]], use_median_split: bool) -> Self {
        let mut primitives = Vec::with_capacity(triangles.len());
        for (i, t) in triangles.iter().enumerate() {
            if !t.iter().flatten().all(|v| v.is_finite()) {
                continue;
            }
            let a = Vec3::new(t[0][0], t[0][1], t[0][2]);
            let b = Vec3::new(t[1][0], t[1][1], t[1][2]);
            let c = Vec3::new(t[2][0], t[2][1], t[2][2]);
            let lower = min_v(a, min_v(b, c));
            let upper = max_v(a, max_v(b, c));
            let aabb = Aabb { lower, upper };
            primitives.push(Primitive {
                aabb,
                center: finite_aabb_center(aabb),
                triangle_index: i,
                bin_index: [0; 3],
            });
        }
        Self::from_primitives(primitives, use_median_split)
    }

    /// Build a BVH index directly from precomputed per-triangle AABBs `(lo, hi)`, keeping each
    /// entry's index `0..len` as its `u32` id. Entries with inverted or non-finite bounds are
    /// skipped.
    #[must_use]
    pub fn from_aabbs(bounds: &[([f32; 3], [f32; 3])], use_median_split: bool) -> Self {
        let mut primitives = Vec::with_capacity(bounds.len());
        for (i, &(lo, hi)) in bounds.iter().enumerate() {
            let aabb = Aabb {
                lower: Vec3::new(lo[0], lo[1], lo[2]),
                upper: Vec3::new(hi[0], hi[1], hi[2]),
            };
            if !is_sane_aabb(aabb) {
                continue;
            }
            primitives.push(Primitive {
                aabb,
                center: finite_aabb_center(aabb),
                triangle_index: i,
                bin_index: [0; 3],
            });
        }
        Self::from_primitives(primitives, use_median_split)
    }

    fn from_primitives(mut primitives: Vec<Primitive>, use_median_split: bool) -> Self {
        if primitives.is_empty() {
            return Self::default();
        }
        let mut nodes = Vec::with_capacity(2 * primitives.len());
        if build_recursive(&mut nodes, &mut primitives, 0, use_median_split, 0).is_none() {
            return Self::default();
        }
        let tri_ids = primitives.iter().map(|p| p.triangle_index as u32).collect();
        let tri_bounds = primitives
            .iter()
            .map(|p| {
                (
                    [p.aabb.lower.x, p.aabb.lower.y, p.aabb.lower.z],
                    [p.aabb.upper.x, p.aabb.upper.y, p.aabb.upper.z],
                )
            })
            .collect();
        Self {
            nodes,
            tri_ids,
            tri_bounds,
        }
    }

    /// Number of indexed triangles.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.tri_ids.len()
    }

    /// Whether the index holds no triangles.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tri_ids.is_empty()
    }

    /// Number of BVH nodes.
    #[inline]
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    fn visit_aabb(&self, lo: [f32; 3], hi: [f32; 3], visit: &mut dyn FnMut(u32) -> bool) -> bool {
        if self.nodes.is_empty()
            || lo[0] > hi[0]
            || lo[1] > hi[1]
            || lo[2] > hi[2]
            || lo.iter().any(|v| v.is_nan())
            || hi.iter().any(|v| v.is_nan())
        {
            return false;
        }
        let nodes = &self.nodes;
        let root_lo = [nodes[0].lower.x, nodes[0].lower.y, nodes[0].lower.z];
        let root_hi = [nodes[0].upper.x, nodes[0].upper.y, nodes[0].upper.z];
        if !aabb_overlaps(root_lo, root_hi, lo, hi) {
            return false;
        }

        let mut stack = [0usize; MESH_STACK_SIZE];
        let mut sp = 0usize;
        let mut node_idx = 0usize;

        loop {
            let node = nodes[node_idx];
            if node.is_leaf() {
                let tri_count = node.triangle_count();
                let tri_offset = node.triangle_offset as usize;
                for i in 0..tri_count {
                    let slot = tri_offset + i;
                    let (t_lo, t_hi) = self.tri_bounds[slot];
                    if aabb_overlaps(t_lo, t_hi, lo, hi) && visit(self.tri_ids[slot]) {
                        return true;
                    }
                }
            } else {
                let left = node_idx + 1;
                let right = node_idx + node.right_child_offset();
                let l = &nodes[left];
                let r = &nodes[right];
                let overlap_left = aabb_overlaps(
                    [l.lower.x, l.lower.y, l.lower.z],
                    [l.upper.x, l.upper.y, l.upper.z],
                    lo,
                    hi,
                );
                let overlap_right = aabb_overlaps(
                    [r.lower.x, r.lower.y, r.lower.z],
                    [r.upper.x, r.upper.y, r.upper.z],
                    lo,
                    hi,
                );
                if overlap_left {
                    if overlap_right {
                        debug_assert!(sp < MESH_STACK_SIZE);
                        stack[sp] = right;
                        sp += 1;
                    }
                    node_idx = left;
                    continue;
                }
                if overlap_right {
                    node_idx = right;
                    continue;
                }
            }
            if sp == 0 {
                break;
            }
            sp -= 1;
            node_idx = stack[sp];
        }
        false
    }
}

impl TriIndex for BvhTriIndex {
    /// Candidate triangle ids overlapping `[lo, hi]` in Box3D's depth-first BVH traversal order,
    /// keeping the caller's original `u32` triangle ids.
    fn query_box(&self, lo: [f32; 3], hi: [f32; 3], out: &mut Vec<u32>) {
        out.clear();
        self.visit_aabb(lo, hi, &mut |id| {
            out.push(id);
            false
        });
    }

    fn any_in_box(&self, lo: [f32; 3], hi: [f32; 3], visit: &mut dyn FnMut(u32) -> bool) -> bool {
        self.visit_aabb(lo, hi, visit)
    }
}

#[inline]
fn reflect_edge_flags(raw: u8) -> u8 {
    let mut f = 0u8;
    if (raw & INVERSE_CONCAVE_EDGE_3) != 0 {
        f |= CONCAVE_EDGE_1;
    }
    if (raw & INVERSE_CONCAVE_EDGE_2) != 0 {
        f |= CONCAVE_EDGE_2;
    }
    if (raw & INVERSE_CONCAVE_EDGE_1) != 0 {
        f |= CONCAVE_EDGE_3;
    }
    if (raw & CONCAVE_EDGE_3) != 0 {
        f |= INVERSE_CONCAVE_EDGE_1;
    }
    if (raw & CONCAVE_EDGE_2) != 0 {
        f |= INVERSE_CONCAVE_EDGE_2;
    }
    if (raw & CONCAVE_EDGE_1) != 0 {
        f |= INVERSE_CONCAVE_EDGE_3;
    }
    f
}

// ---- BVH Build (Box3D src/mesh.c) ----

#[derive(Clone, Copy)]
struct Primitive {
    aabb: Aabb,
    center: Vec3,
    triangle_index: usize,
    bin_index: [u8; 3],
}

#[derive(Clone, Copy)]
struct Bucket {
    lower: Vec3,
    upper: Vec3,
    count: usize,
}

#[derive(Clone, Copy)]
struct Split {
    left_bounds: Aabb,
    right_bounds: Aabb,
    axis: i32,
    index: usize,
}

const EMPTY_AABB: Aabb = Aabb {
    lower: Vec3::new(FLT_MAX, FLT_MAX, FLT_MAX),
    upper: Vec3::new(-FLT_MAX, -FLT_MAX, -FLT_MAX),
};

#[inline]
fn min_f(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

#[inline]
fn max_f(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}

#[inline]
fn min_v(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(min_f(a.x, b.x), min_f(a.y, b.y), min_f(a.z, b.z))
}

#[inline]
fn max_v(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(max_f(a.x, b.x), max_f(a.y, b.y), max_f(a.z, b.z))
}

#[inline]
fn mul_vv(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(a.x * b.x, a.y * b.y, a.z * b.z)
}

#[inline]
fn aabb_union(a: Aabb, b: Aabb) -> Aabb {
    Aabb {
        lower: min_v(a.lower, b.lower),
        upper: max_v(a.upper, b.upper),
    }
}

#[inline]
fn aabb_extents(a: Aabb) -> Vec3 {
    (a.upper - a.lower).scale(0.5)
}

#[inline]
fn aabb_center(a: Aabb) -> Vec3 {
    (a.lower + a.upper).scale(0.5)
}

/// [`aabb_center`] for the index builders, which take any finite bounds: finite when the sum of the
/// corners overflows. Mesh data keeps refusing such bounds.
#[inline]
fn finite_aabb_center(a: Aabb) -> Vec3 {
    let c = aabb_center(a);
    if c.is_finite() {
        c
    } else {
        a.lower.scale(0.5) + a.upper.scale(0.5)
    }
}

#[inline]
fn aabb_area(a: Aabb) -> f32 {
    let d = a.upper - a.lower;
    2.0 * (d.x * d.y + d.y * d.z + d.z * d.x)
}

#[inline]
fn major_axis(v: Vec3) -> i32 {
    if v.x < v.y {
        if v.y < v.z { 2 } else { 1 }
    } else if v.x < v.z {
        2
    } else {
        0
    }
}

#[inline]
fn is_sane_aabb(a: Aabb) -> bool {
    a.lower.is_finite()
        && a.upper.is_finite()
        && a.lower.x <= a.upper.x
        && a.lower.y <= a.upper.y
        && a.lower.z <= a.upper.z
}

#[inline]
fn signed_volume(v1: Vec3, v2: Vec3, v3: Vec3, p: Vec3) -> f32 {
    let e1 = v2 - v1;
    let e2 = v3 - v1;
    e1.cross(e2).dot(p - v1)
}

#[inline]
fn transform_aabb(xf: Transform, aabb: Aabb) -> Aabb {
    let c = aabb_center(aabb);
    let e = aabb_extents(aabb);
    let m = xf.q.to_matrix();
    let world_c = xf.apply(c);
    let ex = Vec3::new(m.cx.x.abs(), m.cx.y.abs(), m.cx.z.abs()).scale(e.x);
    let ey = Vec3::new(m.cy.x.abs(), m.cy.y.abs(), m.cy.z.abs()).scale(e.y);
    let ez = Vec3::new(m.cz.x.abs(), m.cz.y.abs(), m.cz.z.abs()).scale(e.z);
    let world_e = ex + ey + ez;
    Aabb {
        lower: world_c - world_e,
        upper: world_c + world_e,
    }
}

fn primitive_bounds(primitives: &[Primitive]) -> Aabb {
    let mut lower = Vec3::new(FLT_MAX, FLT_MAX, FLT_MAX);
    let mut upper = Vec3::new(-FLT_MAX, -FLT_MAX, -FLT_MAX);
    for p in primitives {
        lower = min_v(lower, p.aabb.lower);
        upper = max_v(upper, p.aabb.upper);
    }
    Aabb { lower, upper }
}

fn primitive_center_bounds(primitives: &[Primitive]) -> Aabb {
    let mut lower = primitives[0].center;
    let mut upper = lower;
    for p in &primitives[1..] {
        lower = min_v(lower, p.center);
        upper = max_v(upper, p.center);
    }
    Aabb { lower, upper }
}

fn split_binned_sah(primitives: &mut [Primitive]) -> Split {
    let count = primitives.len();
    let mut split = Split {
        left_bounds: EMPTY_AABB,
        right_bounds: EMPTY_AABB,
        axis: -1,
        index: 0,
    };

    let bounds = primitive_center_bounds(primitives);
    let extent = aabb_extents(bounds);

    let mut bin_axis = [false; 3];
    let mut factors = [0.0f32; 3];
    let empty_bucket = Bucket {
        lower: Vec3::new(FLT_MAX, FLT_MAX, FLT_MAX),
        upper: Vec3::new(-FLT_MAX, -FLT_MAX, -FLT_MAX),
        count: 0,
    };
    let mut axis_buckets = [[empty_bucket; BIN_COUNT]; 3];

    for axis in 0..3 {
        bin_axis[axis] = extent.get(axis) >= LINEAR_SLOP;
        factors[axis] = if bin_axis[axis] {
            BIN_COUNT as f32 * (1.0 - FLT_EPSILON) / (bounds.upper.get(axis) - bounds.lower.get(axis))
        } else {
            0.0
        };
    }

    for p in primitives.iter_mut() {
        let c = p.center;
        let ix = ((factors[0] * (c.x - bounds.lower.x)) as usize).min(BIN_COUNT - 1);
        let iy = ((factors[1] * (c.y - bounds.lower.y)) as usize).min(BIN_COUNT - 1);
        let iz = ((factors[2] * (c.z - bounds.lower.z)) as usize).min(BIN_COUNT - 1);

        p.bin_index = [ix as u8, iy as u8, iz as u8];

        let bucket_x = &mut axis_buckets[0][ix];
        bucket_x.count += 1;
        bucket_x.lower = min_v(bucket_x.lower, p.aabb.lower);
        bucket_x.upper = max_v(bucket_x.upper, p.aabb.upper);

        let bucket_y = &mut axis_buckets[1][iy];
        bucket_y.count += 1;
        bucket_y.lower = min_v(bucket_y.lower, p.aabb.lower);
        bucket_y.upper = max_v(bucket_y.upper, p.aabb.upper);

        let bucket_z = &mut axis_buckets[2][iz];
        bucket_z.count += 1;
        bucket_z.lower = min_v(bucket_z.lower, p.aabb.lower);
        bucket_z.upper = max_v(bucket_z.upper, p.aabb.upper);
    }

    let mut best_bucket: i32 = -1;
    let mut best_cost = FLT_MAX;

    for (axis, buckets) in axis_buckets.iter().enumerate() {
        if !bin_axis[axis] {
            continue;
        }
        for i in 0..(BIN_COUNT - 1) {
            let mut left_count = 0usize;
            let mut left_lower = Vec3::new(FLT_MAX, FLT_MAX, FLT_MAX);
            let mut left_upper = Vec3::new(-FLT_MAX, -FLT_MAX, -FLT_MAX);
            for b in &buckets[..=i] {
                left_count += b.count;
                left_lower = min_v(left_lower, b.lower);
                left_upper = max_v(left_upper, b.upper);
            }

            let mut right_count = 0usize;
            let mut right_lower = Vec3::new(FLT_MAX, FLT_MAX, FLT_MAX);
            let mut right_upper = Vec3::new(-FLT_MAX, -FLT_MAX, -FLT_MAX);
            for b in &buckets[(i + 1)..BIN_COUNT] {
                right_count += b.count;
                right_lower = min_v(right_lower, b.lower);
                right_upper = max_v(right_upper, b.upper);
            }

            debug_assert_eq!(left_count + right_count, count);
            if left_count > 0 && right_count > 0 {
                let left_bounds = Aabb {
                    lower: left_lower,
                    upper: left_upper,
                };
                let right_bounds = Aabb {
                    lower: right_lower,
                    upper: right_upper,
                };
                let cost =
                    left_count as f32 * aabb_area(left_bounds) + right_count as f32 * aabb_area(right_bounds);
                if cost < best_cost {
                    best_bucket = i as i32;
                    best_cost = cost;
                    split.axis = axis as i32;
                    split.index = left_count;
                    split.left_bounds = left_bounds;
                    split.right_bounds = right_bounds;
                }
            }
        }
    }

    if best_bucket >= 0 {
        let axis = split.axis as usize;
        let best_u8 = best_bucket as u8;
        let mut split_index = 0usize;
        for i in 0..count {
            if primitives[i].bin_index[axis] <= best_u8 {
                primitives.swap(i, split_index);
                split_index += 1;
            }
        }
        debug_assert_eq!(split_index, split.index);
    }

    split
}

fn split_half(primitives: &[Primitive]) -> Split {
    let split_index = primitives.len() / 2;
    let left_bounds = primitive_bounds(&primitives[..split_index]);
    let right_bounds = primitive_bounds(&primitives[split_index..]);
    let bounds = aabb_union(left_bounds, right_bounds);
    let axis = major_axis(aabb_extents(bounds));
    Split {
        left_bounds,
        right_bounds,
        axis,
        index: split_index,
    }
}

fn split_median(primitives: &mut [Primitive]) -> Split {
    let count = primitives.len();
    debug_assert!(count > 2);

    let center_bounds = primitive_center_bounds(primitives);
    let d = center_bounds.upper - center_bounds.lower;
    let c = finite_aabb_center(center_bounds);

    let (axis, pivot) = if d.x >= d.y && d.x >= d.z {
        (0usize, c.x)
    } else if d.y >= d.z {
        (1usize, c.y)
    } else {
        (2usize, c.z)
    };

    let mut i1 = 0usize;
    let mut i2 = count;
    while i1 < i2 {
        while i1 < i2 && primitives[i1].center.get(axis) < pivot {
            i1 += 1;
        }
        while i1 < i2 && primitives[i2 - 1].center.get(axis) >= pivot {
            i2 -= 1;
        }
        if i1 < i2 {
            primitives.swap(i1, i2 - 1);
            i1 += 1;
            i2 -= 1;
        }
    }
    debug_assert_eq!(i1, i2);

    if i1 == 0 || i1 == count - 1 {
        i1 = count / 2;
    }

    let left_bounds = primitive_bounds(&primitives[..i1]);
    let right_bounds = primitive_bounds(&primitives[i1..]);
    Split {
        left_bounds,
        right_bounds,
        axis: axis as i32,
        index: i1,
    }
}

fn build_recursive(
    nodes: &mut Vec<MeshNode>,
    primitives: &mut [Primitive],
    base_offset: usize,
    use_median_split: bool,
    depth: usize,
) -> Option<(usize, u32)> {
    // Traversal keeps at most one pending right child per level in a fixed `MESH_STACK_SIZE` stack.
    if depth >= MESH_STACK_SIZE - 2 {
        return None;
    }
    let count = primitives.len();
    if count > DESIRED_TRIANGLES_PER_LEAF {
        let mut split = if use_median_split {
            split_median(primitives)
        } else {
            split_binned_sah(primitives)
        };

        if split.axis < 0 {
            if count > MAXIMUM_TRIANGLES_PER_LEAF {
                split = split_half(primitives);
            } else {
                let bounds = primitive_bounds(primitives);
                let index = nodes.len();
                nodes.push(MeshNode::leaf(
                    bounds.lower,
                    bounds.upper,
                    count as u32,
                    base_offset as u32,
                ));
                return Some((index, 0));
            }
        }

        let index = nodes.len();
        nodes.push(MeshNode::default());

        let (left_slice, right_slice) = primitives.split_at_mut(split.index);
        let (left_idx, height_left) =
            build_recursive(nodes, left_slice, base_offset, use_median_split, depth + 1)?;
        let (right_idx, height_right) = build_recursive(
            nodes,
            right_slice,
            base_offset + split.index,
            use_median_split,
            depth + 1,
        )?;
        debug_assert!(left_idx == index + 1 && right_idx > index + 1);

        let aabb = aabb_union(split.left_bounds, split.right_bounds);
        nodes[index] = MeshNode::internal(
            aabb.lower,
            aabb.upper,
            split.axis as u32,
            (right_idx - index) as u32,
        );

        let height = height_left.max(height_right) + 1;
        return Some((index, height));
    }

    let aabb = primitive_bounds(primitives);
    let index = nodes.len();
    nodes.push(MeshNode::leaf(
        aabb.lower,
        aabb.upper,
        count as u32,
        base_offset as u32,
    ));
    Some((index, 1))
}

/// Deterministic vertex welding using a BTreeMap spatial bucket grid (no HashMap iteration).
fn weld_vertices(
    src_vertices: &[Vec3],
    src_indices: &[u32],
    tolerance: f32,
) -> Option<(Vec<Vec3>, Vec<u32>)> {
    struct VertexNode {
        vertex_index: usize,
        next: i32,
    }

    let cell_size = 2.0 * tolerance;
    if !cell_size.is_finite() || cell_size <= 0.0 {
        return None;
    }
    let bucket = |coordinate: f32| {
        let value = (coordinate / cell_size).floor();
        // Reserve a neighbor on both sides; the f32 upper endpoint rounds to 2^31.
        (value.is_finite() && value > i32::MIN as f32 && value < i32::MAX as f32).then_some(value as i32)
    };
    let mut grid: BTreeMap<(i32, i32, i32), usize> = BTreeMap::new();
    let mut bucket_nodes: Vec<VertexNode> = Vec::with_capacity(src_vertices.len());
    let mut dst_vertices: Vec<Vec3> = Vec::with_capacity(src_vertices.len());
    let mut mapping: Vec<u32> = vec![0; src_vertices.len()];

    for (i, &v) in src_vertices.iter().enumerate() {
        let bucket_x = bucket(v.x)?;
        let bucket_y = bucket(v.y)?;
        let bucket_z = bucket(v.z)?;

        let mut dup: Option<usize> = None;
        'search: for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    let key = (
                        bucket_x.checked_add(dx)?,
                        bucket_y.checked_add(dy)?,
                        bucket_z.checked_add(dz)?,
                    );
                    if let Some(&head) = grid.get(&key) {
                        let mut cur = head as i32;
                        while cur != NULL_IDX {
                            let node = &bucket_nodes[cur as usize];
                            let other = src_vertices[node.vertex_index];
                            if (v.x - other.x).abs() <= tolerance
                                && (v.y - other.y).abs() <= tolerance
                                && (v.z - other.z).abs() <= tolerance
                            {
                                dup = Some(node.vertex_index);
                                break 'search;
                            }
                            cur = node.next;
                        }
                    }
                }
            }
        }

        if let Some(existing) = dup {
            mapping[i] = mapping[existing];
        } else {
            let unique_idx = dst_vertices.len() as u32;
            mapping[i] = unique_idx;
            dst_vertices.push(v);

            let key = (bucket_x, bucket_y, bucket_z);
            let next = grid.get(&key).map_or(NULL_IDX, |&h| h as i32);
            let node_idx = bucket_nodes.len();
            bucket_nodes.push(VertexNode {
                vertex_index: i,
                next,
            });
            grid.insert(key, node_idx);
        }
    }

    let dst_indices: Vec<u32> = src_indices.iter().map(|&idx| mapping[idx as usize]).collect();
    Some((dst_vertices, dst_indices))
}

fn sort_mesh_triangles(nodes: &mut [MeshNode], triangles: &mut [MeshTriangle], materials: &mut [u8]) -> bool {
    let tri_count = triangles.len();
    let mut temp_tris = Vec::with_capacity(tri_count);
    let mut temp_mats = Vec::with_capacity(tri_count);

    let mut stack = [0usize; MESH_STACK_SIZE];
    let mut sp = 1usize;
    stack[0] = 0;

    let mut offset = 0u32;
    while sp > 0 {
        sp -= 1;
        let idx = stack[sp];
        let node = nodes[idx];
        if !node.is_leaf() {
            if sp >= MESH_STACK_SIZE - 2 {
                return false;
            }
            stack[sp] = idx + node.right_child_offset();
            sp += 1;
            stack[sp] = idx + 1;
            sp += 1;
        } else {
            let count = node.triangle_count();
            let old_off = node.triangle_offset as usize;
            for k in 0..count {
                temp_tris.push(triangles[old_off + k]);
                temp_mats.push(materials[old_off + k]);
            }
            nodes[idx].triangle_offset = offset;
            offset += count as u32;
        }
    }

    debug_assert_eq!(temp_tris.len(), tri_count);
    triangles.copy_from_slice(&temp_tris);
    materials.copy_from_slice(&temp_mats);
    true
}

#[derive(Clone, Copy)]
struct MeshEdge {
    vertex1: usize,
    vertex2: usize,
    triangle1: usize,
    triangle2: usize,
    triangle_count: u16,
    triangle_edge_index1: u8,
    triangle_edge_index2: u8,
}

fn identify_edges(
    vertices: &[Vec3],
    triangles: &[MeshTriangle],
    flags: &mut [u8],
    edge_angles: &mut [i8],
    vertex_flags: &mut [u8],
    normals: &mut [Vec3],
) -> Option<()> {
    let vertex_count = vertices.len();
    let tri_count = triangles.len();
    let edge_count = 3 * tri_count;

    edge_angles.fill(BOUNDARY_EDGE_ANGLE);

    let mut edges = Vec::with_capacity(edge_count);
    for (i, tri) in triangles.iter().enumerate() {
        let i1 = tri.index1 as usize;
        let i2 = tri.index2 as usize;
        let i3 = tri.index3 as usize;

        for (k, (a, b)) in [(i1, i2), (i2, i3), (i3, i1)].into_iter().enumerate() {
            edges.push(MeshEdge {
                vertex1: a.min(b),
                vertex2: a.max(b),
                triangle1: i,
                triangle2: usize::MAX,
                triangle_count: 1,
                triangle_edge_index1: k as u8,
                triangle_edge_index2: 0xFF,
            });
        }

        let v1 = vertices[i1];
        let v2 = vertices[i2];
        let v3 = vertices[i3];
        normals[i] = (v2 - v1).cross(v3 - v1).normalize();
    }

    // Counting sort edges by `vertex1` (deterministic, O(V + E)).
    let mut edge_starts = vec![0usize; vertex_count + 1];
    for e in &edges {
        edge_starts[e.vertex1 + 1] += 1;
    }
    for i in 0..vertex_count {
        edge_starts[i + 1] += edge_starts[i];
    }
    let mut sorted_edges = vec![0usize; edge_count];
    for (i, e) in edges.iter().enumerate() {
        let v1 = e.vertex1;
        sorted_edges[edge_starts[v1]] = i;
        edge_starts[v1] += 1;
    }

    // Match twin half-edges.
    let mut stamps = vec![NULL_IDX; vertex_count];
    let mut first_edges = vec![0usize; vertex_count];
    let mut begin = 0usize;
    for (vertex1, &end) in edge_starts.iter().enumerate().take(vertex_count) {
        for &i in &sorted_edges[begin..end] {
            let v2 = edges[i].vertex2;
            if stamps[v2] != vertex1 as i32 {
                stamps[v2] = vertex1 as i32;
                first_edges[v2] = i;
                continue;
            }
            let other_idx = first_edges[v2];
            let tri1 = edges[i].triangle1;
            let edge_idx1 = edges[i].triangle_edge_index1;
            let base = &mut edges[other_idx];
            if base.triangle_count == 1 {
                base.triangle2 = tri1;
                base.triangle_edge_index2 = edge_idx1;
            }
            base.triangle_count = base.triangle_count.checked_add(1)?;
        }
        begin = end;
    }

    // Compute concavity flags and quantized neighbor dihedral angles.
    let concave_bits = [CONCAVE_EDGE_1, CONCAVE_EDGE_2, CONCAVE_EDGE_3];
    let inv_concave_bits = [
        INVERSE_CONCAVE_EDGE_1,
        INVERSE_CONCAVE_EDGE_2,
        INVERSE_CONCAVE_EDGE_3,
    ];

    for e in &edges {
        if e.triangle_count != 2 {
            continue;
        }
        let t1_idx = e.triangle1;
        let t2_idx = e.triangle2;
        let k1 = e.triangle_edge_index1 as usize;
        let k2 = e.triangle_edge_index2 as usize;

        let tri1 = triangles[t1_idx];
        let tri2 = triangles[t2_idx];
        let indices1 = [tri1.index1 as usize, tri1.index2 as usize, tri1.index3 as usize];
        let indices2 = [tri2.index1 as usize, tri2.index2 as usize, tri2.index3 as usize];

        let opposite = match k2 {
            0 => indices2[2],
            1 => indices2[0],
            _ => indices2[1],
        };

        let v1 = vertices[indices1[0]];
        let v2 = vertices[indices1[1]];
        let v3 = vertices[indices1[2]];
        let p = vertices[opposite];
        let n1 = normals[t1_idx];
        let n2 = normals[t2_idx];

        if indices1[k1] == indices2[(k2 + 1) % 3] {
            let a = vertices[indices1[k1]];
            let b = vertices[indices1[(k1 + 1) % 3]];
            let edge_vec = b - a;
            let outward = edge_vec.cross(n1);
            let ay = n2.dot(outward);
            let ax = n2.dot(n1) * sqrt(edge_vec.dot(edge_vec));
            let angle = box3d_atan2(ay, ax);
            let quantized = quantize_edge_angle(angle);
            edge_angles[3 * t1_idx + k1] = quantized;
            edge_angles[3 * t2_idx + k2] = quantized;
        }

        let sv = signed_volume(v1, v2, v3, p);
        let cos_angle = n1.dot(n2);
        if sv > 0.0 || cos_angle > COS_5_DEG {
            flags[t1_idx] |= concave_bits[k1];
            flags[t2_idx] |= concave_bits[k2];
        }
        if sv < 0.0 || cos_angle > COS_5_DEG {
            flags[t1_idx] |= inv_concave_bits[k1];
            flags[t2_idx] |= inv_concave_bits[k2];
        }
    }

    // Vertex flags for ghost collision handling.
    vertex_flags.fill(VERTEX_FLAT);
    for (i, tri) in triangles.iter().enumerate() {
        let indices = [tri.index1 as usize, tri.index2 as usize, tri.index3 as usize];
        for k in 0..3 {
            let angle = edge_angles[3 * i + k];
            let a = indices[k];
            let b = indices[if k < 2 { k + 1 } else { 0 }];
            if angle != 0 {
                vertex_flags[a] &= !VERTEX_FLAT;
                vertex_flags[b] &= !VERTEX_FLAT;
            }
            if angle < 0 && angle != BOUNDARY_EDGE_ANGLE {
                vertex_flags[a] |= VERTEX_CONCAVE;
                vertex_flags[b] |= VERTEX_CONCAVE;
            }
        }
    }
    Some(())
}

#[inline]
fn fold_octahedral(x: f32, y: f32) -> (f32, f32) {
    (
        (1.0 - y.abs()) * if x >= 0.0 { 1.0 } else { -1.0 },
        (1.0 - x.abs()) * if y >= 0.0 { 1.0 } else { -1.0 },
    )
}

#[inline]
fn bound_u8(v: i32) -> u16 {
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u16
    }
}

#[inline]
fn encode_ring_direction(d: Vec3) -> u16 {
    let sum = d.x.abs() + d.y.abs() + d.z.abs();
    let mut ox = d.x / sum;
    let mut oy = d.y / sum;
    if d.z < 0.0 {
        let (fx, fy) = fold_octahedral(ox, oy);
        ox = fx;
        oy = fy;
    }
    let u = bound_u8((127.5 * (ox + 1.0) + 0.5) as i32);
    let v = bound_u8((127.5 * (oy + 1.0) + 0.5) as i32);
    u | (v << 8)
}

#[inline]
fn decode_ring_direction(code: u16) -> Vec3 {
    let mut x = (code & 0xFF) as f32 * (2.0 / 255.0) - 1.0;
    let mut y = (code >> 8) as f32 * (2.0 / 255.0) - 1.0;
    let z = 1.0 - x.abs() - y.abs();
    if z < 0.0 {
        let (fx, fy) = fold_octahedral(x, y);
        x = fx;
        y = fy;
    }
    Vec3::new(x, y, z).normalize()
}

fn build_vertex_rings(
    vertices: &[Vec3],
    triangles: &[MeshTriangle],
    edge_angles: &[i8],
    vertex_flags: &[u8],
    normals: &[Vec3],
) -> Option<(Vec<u32>, Vec<u16>, Vec<u16>)> {
    let vertex_count = vertices.len();
    let tri_count = triangles.len();

    let mut fan_starts = vec![0usize; vertex_count + 1];
    for tri in triangles {
        fan_starts[tri.index1 as usize + 1] += 1;
        fan_starts[tri.index2 as usize + 1] += 1;
        fan_starts[tri.index3 as usize + 1] += 1;
    }
    for i in 0..vertex_count {
        fan_starts[i + 1] += fan_starts[i];
    }

    let mut cursors = fan_starts[..vertex_count].to_vec();
    let mut fans = vec![0usize; 3 * tri_count];
    for (i, tri) in triangles.iter().enumerate() {
        let i1 = tri.index1 as usize;
        let i2 = tri.index2 as usize;
        let i3 = tri.index3 as usize;
        fans[cursors[i1]] = i;
        cursors[i1] += 1;
        fans[cursors[i2]] = i;
        cursors[i2] += 1;
        fans[cursors[i3]] = i;
        cursors[i3] += 1;
    }

    let mut stamps = vec![NULL_IDX; vertex_count];
    let mut ring_starts = vec![0u32; vertex_count + 1];
    let mut cliff_counts = vec![0u16; vertex_count];
    let mut ring_entries = Vec::new();

    for vertex in 0..vertex_count {
        ring_starts[vertex] = u32::try_from(ring_entries.len()).ok()?;
        if (vertex_flags[vertex] & VERTEX_FLAT) != 0 {
            continue;
        }
        let fan = &fans[fan_starts[vertex]..fan_starts[vertex + 1]];

        // Neighbor edge directions.
        for &tri_idx in fan {
            let tri = triangles[tri_idx];
            let indices = [tri.index1 as usize, tri.index2 as usize, tri.index3 as usize];
            let k = if indices[0] == vertex {
                0
            } else if indices[1] == vertex {
                1
            } else {
                2
            };
            let others = [
                indices[if k < 2 { k + 1 } else { 0 }],
                indices[if k > 0 { k - 1 } else { 2 }],
            ];
            for other in others {
                if stamps[other] == vertex as i32 {
                    continue;
                }
                stamps[other] = vertex as i32;
                ring_entries.push(encode_ring_direction(vertices[other] - vertices[vertex]));
            }
        }

        // Boundary cliffs (90 degree drop along negative triangle normal).
        let mut cliffs = 0u16;
        for &tri_idx in fan {
            let tri = triangles[tri_idx];
            let indices = [tri.index1 as usize, tri.index2 as usize, tri.index3 as usize];
            let k = if indices[0] == vertex {
                0
            } else if indices[1] == vertex {
                1
            } else {
                2
            };
            let edge_indices = [k, if k > 0 { k - 1 } else { 2 }];
            for e_idx in edge_indices {
                if edge_angles[3 * tri_idx + e_idx] != BOUNDARY_EDGE_ANGLE {
                    continue;
                }
                ring_entries.push(encode_ring_direction(-normals[tri_idx]));
                cliffs = cliffs.checked_add(1)?;
            }
        }
        cliff_counts[vertex] = cliffs;
    }
    ring_starts[vertex_count] = u32::try_from(ring_entries.len()).ok()?;

    Some((ring_starts, cliff_counts, ring_entries))
}

/// Whether vertex and triangle counts fit the packed node offsets, signed vertex ids, and the
/// `u32` lengths of the per-edge tables.
fn representable_counts(vertices: usize, triangles: usize) -> bool {
    vertices <= i32::MAX as usize
        && triangles <= ((1usize << 30) - 1) / 2
        && triangles.checked_mul(12).is_some_and(|n| n <= u32::MAX as usize)
}

impl MeshData {
    /// Build a static triangle mesh BVH from `def` (`b3CreateMesh`).
    ///
    /// Returns `None` if the input has fewer than 3 vertices, no non-degenerate triangles, an
    /// out-of-range index, non-finite derived geometry, unrepresentable dimensions or counts,
    /// an overflowing weld bucket, or a BVH deeper than 254 levels. When adjacency is requested,
    /// edge incidence and vertex cliff counts must fit `u16`; topology counts are never saturated.
    #[must_use]
    pub fn build(def: &MeshDef<'_>) -> Option<Self> {
        if def.vertices.len() < 3 || def.indices.is_empty() || !def.indices.len().is_multiple_of(3) {
            return None;
        }
        let raw_tri_count = def.indices.len() / 3;
        if !representable_counts(def.vertices.len(), raw_tri_count) {
            return None;
        }
        if let Some(mats) = def.material_indices
            && mats.len() < raw_tri_count
        {
            return None;
        }
        if def.weld_vertices && (!def.weld_tolerance.is_finite() || def.weld_tolerance <= 0.0) {
            return None;
        }
        if !def.vertices.iter().all(|v| v.is_finite()) {
            return None;
        }
        if def
            .indices
            .iter()
            .any(|&idx| (idx as usize) >= def.vertices.len())
        {
            return None;
        }

        let (vertices, indices) = if def.weld_vertices && def.weld_tolerance > 0.0 {
            weld_vertices(def.vertices, def.indices, def.weld_tolerance)?
        } else {
            (def.vertices.to_vec(), def.indices.to_vec())
        };

        let mut primitives = Vec::with_capacity(raw_tri_count);
        let mut degenerate_count = 0u32;
        let min_area = 0.01 * LINEAR_SLOP * LINEAR_SLOP;
        let mut surface_area = 0.0f32;
        let mut material_count = 1u32;
        let mut mesh_bounds = EMPTY_AABB;

        for tri_idx in 0..raw_tri_count {
            let i1 = indices[3 * tri_idx] as usize;
            let i2 = indices[3 * tri_idx + 1] as usize;
            let i3 = indices[3 * tri_idx + 2] as usize;

            let v1 = vertices[i1];
            let v2 = vertices[i2];
            let v3 = vertices[i3];

            // Finite vertices can still produce infinite edge lengths or areas; reject those
            // instead of letting them reach bounds, contact normals, or the surface-area sum.
            let edges = [v2 - v1, v3 - v1, v3 - v2];
            if edges.iter().any(|e| !e.dot(*e).is_finite()) {
                return None;
            }
            let normal = edges[0].cross(edges[1]);
            let area = 0.5 * normal.length();
            if !area.is_finite() {
                return None;
            }
            if area < min_area {
                if i1 != i2 && i1 != i3 && i2 != i3 {
                    degenerate_count += 1;
                }
                continue;
            }

            surface_area += area;

            let box_aabb = Aabb {
                lower: min_v(v1, min_v(v2, v3)),
                upper: max_v(v1, max_v(v2, v3)),
            };
            let center = aabb_center(box_aabb);
            if !center.is_finite() {
                return None;
            }
            primitives.push(Primitive {
                aabb: box_aabb,
                center,
                triangle_index: tri_idx,
                bin_index: [0; 3],
            });

            if let Some(mats) = def.material_indices {
                material_count = material_count.max(u32::from(mats[tri_idx]) + 1);
            }
            mesh_bounds = aabb_union(mesh_bounds, box_aabb);
        }

        let tri_count = primitives.len();
        if tri_count == 0
            || !is_sane_aabb(mesh_bounds)
            || !surface_area.is_finite()
            || !aabb_area(mesh_bounds).is_finite()
            || !aabb_center(mesh_bounds).is_finite()
        {
            return None;
        }

        let mut nodes = Vec::with_capacity(2 * tri_count - 1);
        let (_, tree_height) = build_recursive(&mut nodes, &mut primitives, 0, def.use_median_split, 0)?;

        let mut triangles = Vec::with_capacity(tri_count);
        let mut material_indices = vec![0u8; tri_count];
        for (dst, prim) in primitives.iter().enumerate() {
            let base = 3 * prim.triangle_index;
            let (i1, mut i2, mut i3) = (indices[base], indices[base + 1], indices[base + 2]);
            if def.clockwise_winding {
                core::mem::swap(&mut i2, &mut i3);
            }
            triangles.push(MeshTriangle {
                index1: i1,
                index2: i2,
                index3: i3,
            });
            if let Some(mats) = def.material_indices {
                material_indices[dst] = mats[prim.triangle_index];
            }
        }

        if !sort_mesh_triangles(&mut nodes, &mut triangles, &mut material_indices) {
            return None;
        }

        let mut flags = vec![0u8; tri_count];
        let mut edge_angles = Vec::new();
        let mut vertex_flags = Vec::new();
        let mut vertex_ring_starts = Vec::new();
        let mut vertex_ring_cliff_counts = Vec::new();
        let mut vertex_ring_entries = Vec::new();

        if def.identify_edges {
            edge_angles.resize(3 * tri_count, BOUNDARY_EDGE_ANGLE);
            vertex_flags.resize(vertices.len(), VERTEX_FLAT);
            let mut normals = vec![Vec3::ZERO; tri_count];
            identify_edges(
                &vertices,
                &triangles,
                &mut flags,
                &mut edge_angles,
                &mut vertex_flags,
                &mut normals,
            )?;
            let (starts, cliffs, entries) =
                build_vertex_rings(&vertices, &triangles, &edge_angles, &vertex_flags, &normals)?;
            vertex_ring_starts = starts;
            vertex_ring_cliff_counts = cliffs;
            vertex_ring_entries = entries;
        }

        let mesh = Self {
            bounds: mesh_bounds,
            surface_area,
            tree_height,
            degenerate_count,
            material_count,
            nodes,
            vertices,
            triangles,
            material_indices,
            flags,
            edge_angles,
            vertex_flags,
            vertex_ring_starts,
            vertex_ring_cliff_counts,
            vertex_ring_entries,
        };
        Some(mesh)
    }

    /// Canonical little-endian byte representation of this mesh's BVH and adjacency tables.
    ///
    /// Every float is canonicalized via [`canonical`], so the same input triangles yield the same
    /// byte sequence on every supported platform.
    #[must_use]
    pub fn to_bvh_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let put_u32 = |buf: &mut Vec<u8>, v: u32| buf.extend_from_slice(&v.to_le_bytes());
        let put_f32 =
            |buf: &mut Vec<u8>, v: f32| buf.extend_from_slice(&canonical(v).to_bits().to_le_bytes());
        let put_v3 = |buf: &mut Vec<u8>, v: Vec3| {
            put_f32(buf, v.x);
            put_f32(buf, v.y);
            put_f32(buf, v.z);
        };

        out.extend_from_slice(b"RGMSH001");
        put_v3(&mut out, self.bounds.lower);
        put_v3(&mut out, self.bounds.upper);
        put_f32(&mut out, self.surface_area);
        put_u32(&mut out, self.tree_height);
        put_u32(&mut out, self.degenerate_count);
        put_u32(&mut out, self.material_count);

        put_u32(&mut out, self.nodes.len() as u32);
        for n in &self.nodes {
            put_v3(&mut out, n.lower);
            put_u32(&mut out, n.packed);
            put_v3(&mut out, n.upper);
            put_u32(&mut out, n.triangle_offset);
        }

        put_u32(&mut out, self.vertices.len() as u32);
        for &v in &self.vertices {
            put_v3(&mut out, v);
        }

        put_u32(&mut out, self.triangles.len() as u32);
        for t in &self.triangles {
            put_u32(&mut out, t.index1);
            put_u32(&mut out, t.index2);
            put_u32(&mut out, t.index3);
        }

        out.extend_from_slice(&self.material_indices);
        out.extend_from_slice(&self.flags);

        put_u32(&mut out, self.edge_angles.len() as u32);
        for &a in &self.edge_angles {
            out.push(a as u8);
        }

        put_u32(&mut out, self.vertex_flags.len() as u32);
        out.extend_from_slice(&self.vertex_flags);

        put_u32(&mut out, self.vertex_ring_starts.len() as u32);
        for &s in &self.vertex_ring_starts {
            put_u32(&mut out, s);
        }

        put_u32(&mut out, self.vertex_ring_cliff_counts.len() as u32);
        for &c in &self.vertex_ring_cliff_counts {
            out.extend_from_slice(&c.to_le_bytes());
        }

        put_u32(&mut out, self.vertex_ring_entries.len() as u32);
        for &e in &self.vertex_ring_entries {
            out.extend_from_slice(&e.to_le_bytes());
        }

        out
    }

    /// Create a flat grid mesh in the XZ plane (`b3CreateGridMesh`).
    #[must_use]
    pub fn create_grid(
        x_count: usize,
        z_count: usize,
        cell_width: f32,
        material_count: usize,
        identify_edges: bool,
    ) -> Option<Self> {
        if x_count == 0 || z_count == 0 || cell_width <= 0.0 || material_count > 255 {
            return None;
        }
        let vertex_count = x_count.checked_add(1)?.checked_mul(z_count.checked_add(1)?)?;
        let tri_count = x_count.checked_mul(z_count)?.checked_mul(2)?;
        if !representable_counts(vertex_count, tri_count) || !cell_width.is_finite() {
            return None;
        }
        let mut vertices = Vec::with_capacity(vertex_count);

        let x_width = cell_width * x_count as f32;
        let z_width = cell_width * z_count as f32;
        let mut x = -0.5 * x_width;
        for _ix in 0..=x_count {
            let mut z = -0.5 * z_width;
            for _iz in 0..=z_count {
                vertices.push(Vec3::new(x, 0.0, z));
                z += cell_width;
            }
            x += cell_width;
        }

        let mut indices = Vec::with_capacity(3 * tri_count);
        let mut material_indices = if material_count > 0 {
            vec![0u8; tri_count]
        } else {
            Vec::new()
        };

        let mut cell = 0usize;
        for ix in 0..x_count {
            for iz in 0..z_count {
                let i1 = (iz + (z_count + 1) * ix) as u32;
                let i2 = i1 + 1;
                let i3 = i2 + (z_count + 1) as u32;
                let i4 = i3 - 1;

                indices.extend_from_slice(&[i1, i2, i3, i3, i4, i1]);
                if material_count > 0 {
                    let m = (cell % material_count) as u8;
                    material_indices[2 * cell] = m;
                    material_indices[2 * cell + 1] = m;
                }
                cell += 1;
            }
        }

        let def = MeshDef {
            vertices: &vertices,
            indices: &indices,
            material_indices: if material_count > 0 {
                Some(&material_indices)
            } else {
                None
            },
            weld_vertices: false,
            weld_tolerance: 0.0,
            use_median_split: true,
            identify_edges,
            clockwise_winding: false,
        };
        Self::build(&def)
    }

    /// Create a sinusoidal wave terrain mesh in the XZ plane (`b3CreateWaveMesh`).
    #[must_use]
    pub fn create_wave(
        x_count: usize,
        z_count: usize,
        cell_width: f32,
        amplitude: f32,
        row_frequency: f32,
        column_frequency: f32,
    ) -> Option<Self> {
        if x_count == 0 || z_count == 0 || cell_width <= 0.0 {
            return None;
        }
        let vertex_count = x_count.checked_add(1)?.checked_mul(z_count.checked_add(1)?)?;
        let tri_count = x_count.checked_mul(z_count)?.checked_mul(2)?;
        if !representable_counts(vertex_count, tri_count) || !cell_width.is_finite() {
            return None;
        }
        let mut vertices = Vec::with_capacity(vertex_count);

        let x_width = cell_width * x_count as f32;
        let z_width = cell_width * z_count as f32;
        let omega_z = 2.0 * PI * row_frequency * cell_width;
        let omega_x = 2.0 * PI * column_frequency * cell_width;

        let mut x = -0.5 * x_width;
        for ix in 0..=x_count {
            let row_h = DetMath::sin(&PortableTrig, omega_x * ix as f32);
            let mut z = -0.5 * z_width;
            for iz in 0..=z_count {
                let col_h = DetMath::sin(&PortableTrig, omega_z * iz as f32);
                vertices.push(Vec3::new(x, amplitude * row_h * col_h, z));
                z += cell_width;
            }
            x += cell_width;
        }

        let mut indices = Vec::with_capacity(3 * tri_count);
        for ix in 0..x_count {
            for iz in 0..z_count {
                let i1 = (iz + (z_count + 1) * ix) as u32;
                let i2 = i1 + 1;
                let i3 = i2 + (z_count + 1) as u32;
                let i4 = i3 - 1;
                indices.extend_from_slice(&[i1, i2, i3, i3, i4, i1]);
            }
        }

        let def = MeshDef {
            vertices: &vertices,
            indices: &indices,
            material_indices: None,
            weld_vertices: false,
            weld_tolerance: 0.0,
            use_median_split: true,
            identify_edges: true,
            clockwise_winding: false,
        };
        Self::build(&def)
    }

    /// Create a closed torus mesh (`b3CreateTorusMesh`).
    #[must_use]
    pub fn create_torus(
        radial_resolution: usize,
        tubular_resolution: usize,
        radius: f32,
        thickness: f32,
    ) -> Option<Self> {
        if radial_resolution < 3 || tubular_resolution < 3 {
            return None;
        }
        let vertex_count = radial_resolution.checked_mul(tubular_resolution)?;
        let tri_count = vertex_count.checked_mul(2)?;
        if !representable_counts(vertex_count, tri_count) || !radius.is_finite() || !thickness.is_finite() {
            return None;
        }
        let two_pi = 2.0 * PI;
        let mut vertices = Vec::with_capacity(vertex_count);
        for r_idx in 0..radial_resolution {
            let v = r_idx as f32 / radial_resolution as f32 * two_pi;
            let (sin_v, cos_v) = DetMath::sin_cos(&PortableTrig, v);
            for t_idx in 0..tubular_resolution {
                let u = t_idx as f32 / tubular_resolution as f32 * two_pi;
                let (sin_u, cos_u) = DetMath::sin_cos(&PortableTrig, u);
                let ring = radius + thickness * cos_v;
                vertices.push(Vec3::new(ring * cos_u, ring * sin_u, thickness * sin_v));
            }
        }

        let mut indices = Vec::with_capacity(3 * tri_count);
        for r1 in 0..radial_resolution {
            let r2 = (r1 + 1) % radial_resolution;
            for t1 in 0..tubular_resolution {
                let t2 = (t1 + 1) % tubular_resolution;
                let i1 = (r1 * tubular_resolution + t1) as u32;
                let i2 = (r1 * tubular_resolution + t2) as u32;
                let i3 = (r2 * tubular_resolution + t2) as u32;
                let i4 = (r2 * tubular_resolution + t1) as u32;
                indices.extend_from_slice(&[i1, i2, i3, i3, i4, i1]);
            }
        }

        let def = MeshDef::new(&vertices, &indices);
        Self::build(&def)
    }

    /// Create a closed box mesh (`b3CreateBoxMesh`).
    #[must_use]
    pub fn create_box(center: Vec3, extent: Vec3, identify_edges: bool) -> Option<Self> {
        let (x, y, z) = (extent.x, extent.y, extent.z);
        let vertices = [
            Vec3::new(x, y, z) + center,
            Vec3::new(-x, y, z) + center,
            Vec3::new(-x, -y, z) + center,
            Vec3::new(x, -y, z) + center,
            Vec3::new(x, y, -z) + center,
            Vec3::new(-x, y, -z) + center,
            Vec3::new(-x, -y, -z) + center,
            Vec3::new(x, -y, -z) + center,
        ];
        #[rustfmt::skip]
        let indices: [u32; 36] = [
            0, 1, 3, 1, 2, 3, // front
            0, 4, 1, 1, 4, 5, // top
            0, 3, 7, 4, 0, 7, // right
            4, 7, 5, 6, 5, 7, // back
            1, 5, 2, 6, 2, 5, // left
            3, 2, 7, 6, 7, 2, // bottom
        ];
        let def = MeshDef {
            vertices: &vertices,
            indices: &indices,
            material_indices: None,
            weld_vertices: false,
            weld_tolerance: 0.0,
            use_median_split: false,
            identify_edges,
            clockwise_winding: false,
        };
        Self::build(&def)
    }
}

// Balanced contiguous ranges preserve stored ids while rebuilding all node offsets and bounds.
fn rebuild_ordered_nodes(nodes: &mut Vec<MeshNode>, boxes: &[Aabb], offset: usize) -> u32 {
    let bounds = boxes.iter().copied().fold(EMPTY_AABB, aabb_union);
    let index = nodes.len();
    nodes.push(MeshNode::default());
    if boxes.len() <= DESIRED_TRIANGLES_PER_LEAF {
        nodes[index] = MeshNode::leaf(bounds.lower, bounds.upper, boxes.len() as u32, offset as u32);
        return 1;
    }
    let mid = boxes.len() / 2;
    let left_height = rebuild_ordered_nodes(nodes, &boxes[..mid], offset);
    let right = nodes.len();
    let right_height = rebuild_ordered_nodes(nodes, &boxes[mid..], offset + mid);
    nodes[index] = MeshNode::internal(
        bounds.lower,
        bounds.upper,
        major_axis(aabb_extents(bounds)) as u32,
        (right - index) as u32,
    );
    1 + left_height.max(right_height)
}

impl StateHash for MeshData {
    fn hash_into(&self, mix: &mut Mix) {
        let _span = tracing::trace_span!("mesh_canonical_hash").entered();
        mix.u64(u64::from(self.degenerate_count));
        self.vertices.hash_into(mix);
        mix.u64(self.triangles.len() as u64);
        for t in &self.triangles {
            mix.u64(u64::from(t.index1));
            mix.u64(u64::from(t.index2));
            mix.u64(u64::from(t.index3));
        }
        self.material_indices.hash_into(mix);
        self.flags.hash_into(mix);
        self.edge_angles.hash_into(mix);
        self.vertex_flags.hash_into(mix);
        self.vertex_ring_starts.hash_into(mix);
        self.vertex_ring_cliff_counts.hash_into(mix);
        self.vertex_ring_entries.hash_into(mix);
    }
}

impl StateHash for Mesh {
    fn hash_into(&self, mix: &mut Mix) {
        self.data.hash_into(mix);
        self.scale.hash_into(mix);
    }
}

impl DetState for MeshData {
    const STATE_TAG: [u8; 8] = *b"phmeshda";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.degenerate_count);
        w.length(self.vertices.len());
        for &v in &self.vertices {
            v.save(w);
        }
        w.length(self.triangles.len());
        for t in &self.triangles {
            w.u32(t.index1);
            w.u32(t.index2);
            w.u32(t.index3);
        }
        w.length(self.material_indices.len());
        w.raw(&self.material_indices);
        w.length(self.flags.len());
        w.raw(&self.flags);
        w.length(self.edge_angles.len());
        for &a in &self.edge_angles {
            w.u8(a as u8);
        }
        w.length(self.vertex_flags.len());
        w.raw(&self.vertex_flags);
        w.length(self.vertex_ring_starts.len());
        for &s in &self.vertex_ring_starts {
            w.u32(s);
        }
        w.length(self.vertex_ring_cliff_counts.len());
        for &c in &self.vertex_ring_cliff_counts {
            w.u16(c);
        }
        w.length(self.vertex_ring_entries.len());
        for &e in &self.vertex_ring_entries {
            w.u16(e);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let degenerate_count = r.u32()?;
        let vertex_count = r.length()?;
        let mut vertices = Vec::with_capacity(vertex_count.min(256));
        for _ in 0..vertex_count {
            vertices.push(Vec3::load(r)?);
        }
        let tri_count = r.length()?;
        let mut triangles = Vec::with_capacity(tri_count.min(256));
        for _ in 0..tri_count {
            triangles.push(MeshTriangle {
                index1: r.u32()?,
                index2: r.u32()?,
                index3: r.u32()?,
            });
        }
        let mat_len = r.length()?;
        let mut material_indices = Vec::with_capacity(mat_len.min(256));
        for _ in 0..mat_len {
            material_indices.push(r.u8()?);
        }
        let flag_len = r.length()?;
        let mut flags = Vec::with_capacity(flag_len.min(256));
        for _ in 0..flag_len {
            flags.push(r.u8()?);
        }
        let angle_len = r.length()?;
        let mut edge_angles = Vec::with_capacity(angle_len.min(256));
        for _ in 0..angle_len {
            edge_angles.push(r.u8()? as i8);
        }
        let vflag_len = r.length()?;
        let mut vertex_flags = Vec::with_capacity(vflag_len.min(256));
        for _ in 0..vflag_len {
            vertex_flags.push(r.u8()?);
        }
        let starts_len = r.length()?;
        let mut vertex_ring_starts = Vec::with_capacity(starts_len.min(256));
        for _ in 0..starts_len {
            vertex_ring_starts.push(r.u32()?);
        }
        let cliffs_len = r.length()?;
        let mut vertex_ring_cliff_counts = Vec::with_capacity(cliffs_len.min(256));
        for _ in 0..cliffs_len {
            vertex_ring_cliff_counts.push(r.u16()?);
        }
        let entries_len = r.length()?;
        let mut vertex_ring_entries = Vec::with_capacity(entries_len.min(256));
        for _ in 0..entries_len {
            vertex_ring_entries.push(r.u16()?);
        }
        let bad = || DetStateError::bad_value("mesh geometry or adjacency");
        if vertices.len() < 3
            || triangles.is_empty()
            || !representable_counts(vertices.len(), triangles.len())
            || !vertices.iter().all(|v| v.is_finite())
            || material_indices.len() != triangles.len()
            || flags.len() != triangles.len()
            || triangles.iter().any(|t| {
                [t.index1, t.index2, t.index3]
                    .iter()
                    .any(|&i| i as usize >= vertices.len())
            })
        {
            return Err(bad());
        }
        let adjacency = !edge_angles.is_empty();
        if adjacency {
            if edge_angles.len() != triangles.len() * 3
                || vertex_flags.len() != vertices.len()
                || vertex_ring_starts.len() != vertices.len() + 1
                || vertex_ring_cliff_counts.len() != vertices.len()
                || vertex_ring_starts.first() != Some(&0)
                || vertex_ring_starts.last().copied().map(|v| v as usize) != Some(vertex_ring_entries.len())
            {
                return Err(bad());
            }
            for (pair, &cliffs) in vertex_ring_starts.windows(2).zip(&vertex_ring_cliff_counts) {
                if pair[0] > pair[1] || u32::from(cliffs) > pair[1] - pair[0] {
                    return Err(bad());
                }
            }
        } else if flags.iter().any(|&f| f != 0)
            || !vertex_flags.is_empty()
            || !vertex_ring_starts.is_empty()
            || !vertex_ring_cliff_counts.is_empty()
            || !vertex_ring_entries.is_empty()
        {
            return Err(bad());
        }
        let mut boxes = Vec::with_capacity(triangles.len());
        let mut surface_area = 0.0;
        for t in &triangles {
            let [a, b, c] = [
                vertices[t.index1 as usize],
                vertices[t.index2 as usize],
                vertices[t.index3 as usize],
            ];
            if [b - a, c - a, c - b].iter().any(|e| !e.dot(*e).is_finite()) {
                return Err(bad());
            }
            let area = 0.5 * (b - a).cross(c - a).length();
            if !area.is_finite() || area < 0.01 * LINEAR_SLOP * LINEAR_SLOP {
                return Err(bad());
            }
            surface_area += area;
            let triangle_bounds = Aabb {
                lower: min_v(a, min_v(b, c)),
                upper: max_v(a, max_v(b, c)),
            };
            if !aabb_center(triangle_bounds).is_finite() {
                return Err(bad());
            }
            boxes.push(triangle_bounds);
        }
        if !surface_area.is_finite() {
            return Err(bad());
        }
        if adjacency {
            // Stored adjacency must equal what the build derives from the checked triangles:
            // contact ghost filtering trusts these tables without bounds or consistency checks.
            let n = triangles.len();
            let v = vertices.len();
            let mut derived_flags = vec![0; n];
            let mut angles = vec![BOUNDARY_EDGE_ANGLE; 3 * n];
            let mut derived_vertex_flags = vec![VERTEX_FLAT; v];
            let mut normals = vec![Vec3::ZERO; n];
            identify_edges(
                &vertices,
                &triangles,
                &mut derived_flags,
                &mut angles,
                &mut derived_vertex_flags,
                &mut normals,
            )
            .ok_or_else(bad)?;
            if (derived_flags != flags || angles != edge_angles || derived_vertex_flags != vertex_flags)
                && !planar_outline_ghost_patch_valid(
                    &vertices,
                    &triangles,
                    MeshAdjacencyView {
                        flags: &derived_flags,
                        edge_angles: &angles,
                        vertex_flags: &derived_vertex_flags,
                    },
                    MeshAdjacencyView {
                        flags: &flags,
                        edge_angles: &edge_angles,
                        vertex_flags: &vertex_flags,
                    },
                )
            {
                return Err(bad());
            }
            let (starts, cliffs, entries) =
                build_vertex_rings(&vertices, &triangles, &angles, &derived_vertex_flags, &normals)
                    .ok_or_else(bad)?;
            if starts != vertex_ring_starts
                || cliffs != vertex_ring_cliff_counts
                || entries != vertex_ring_entries
            {
                return Err(bad());
            }
        }
        let mut nodes = Vec::new();
        let tree_height = rebuild_ordered_nodes(&mut nodes, &boxes, 0);
        let bounds = Aabb {
            lower: nodes[0].lower,
            upper: nodes[0].upper,
        };
        if !aabb_area(bounds).is_finite() || !aabb_center(bounds).is_finite() {
            return Err(bad());
        }
        let material_count = material_indices
            .iter()
            .copied()
            .max()
            .map_or(1, |m| u32::from(m) + 1);
        Ok(Self {
            bounds,
            surface_area,
            tree_height,
            degenerate_count,
            material_count,
            nodes,
            vertices,
            triangles,
            material_indices,
            flags,
            edge_angles,
            vertex_flags,
            vertex_ring_starts,
            vertex_ring_cliff_counts,
            vertex_ring_entries,
        })
    }
}

struct MeshAdjacencyView<'a> {
    flags: &'a [u8],
    edge_angles: &'a [i8],
    vertex_flags: &'a [u8],
}

/// Validates that any difference between `derived` and `stored` adjacency comes strictly from
/// planar-outline ghost boundary patches on vertical boundary edges (ADR-15433, ADR-15739).
fn planar_outline_ghost_patch_valid(
    vertices: &[Vec3],
    triangles: &[MeshTriangle],
    derived: MeshAdjacencyView<'_>,
    stored: MeshAdjacencyView<'_>,
) -> bool {
    let mut expected_flags = derived.flags.to_vec();
    let mut expected_vflags = derived.vertex_flags.to_vec();
    for (tri_idx, tri) in triangles.iter().enumerate() {
        let a = vertices[tri.index1 as usize];
        let b = vertices[tri.index2 as usize];
        let c = vertices[tri.index3 as usize];
        let is_lower =
            a.z < 0.0 && b.z < 0.0 && c.z > 0.0 && a.z == b.z && c.z == -a.z && b.x == c.x && b.y == c.y;
        let is_upper =
            a.z < 0.0 && b.z > 0.0 && c.z > 0.0 && b.z == c.z && b.z == -a.z && a.x == c.x && a.y == c.y;
        if !is_lower && !is_upper {
            return false;
        }
        let (ghost_edge, va, vb, concave_bit, inv_bit) = if is_lower {
            (
                1usize,
                tri.index2 as usize,
                tri.index3 as usize,
                CONCAVE_EDGE_2,
                INVERSE_CONCAVE_EDGE_2,
            )
        } else {
            (
                2usize,
                tri.index1 as usize,
                tri.index3 as usize,
                CONCAVE_EDGE_3,
                INVERSE_CONCAVE_EDGE_3,
            )
        };
        let base = 3 * tri_idx;
        for e in 0..3 {
            if e != ghost_edge && stored.edge_angles[base + e] != derived.edge_angles[base + e] {
                return false;
            }
        }
        let stored_q = stored.edge_angles[base + ghost_edge];
        let derived_q = derived.edge_angles[base + ghost_edge];
        if stored_q != derived_q {
            if derived_q != BOUNDARY_EDGE_ANGLE || stored_q == BOUNDARY_EDGE_ANGLE {
                return false;
            }
            let flat_bits = concave_bit | inv_bit;
            if (stored.flags[tri_idx] & flat_bits) == flat_bits && stored_q.unsigned_abs() <= 4 {
                expected_flags[tri_idx] |= flat_bits;
                expected_vflags[va] |= VERTEX_FLAT;
                expected_vflags[vb] |= VERTEX_FLAT;
            } else if stored_q < 0 {
                expected_flags[tri_idx] |= concave_bit;
                expected_vflags[va] |= VERTEX_CONCAVE;
                expected_vflags[vb] |= VERTEX_CONCAVE;
            }
        }
    }
    expected_flags == stored.flags && expected_vflags == stored.vertex_flags
}

impl DetState for Mesh {
    const STATE_TAG: [u8; 8] = *b"phmesh00";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        self.data.save(w);
        self.scale.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let data = Arc::new(MeshData::load(r)?);
        let scale = Vec3::load(r)?;
        Self::with_scale(data, scale).ok_or_else(|| DetStateError::bad_value("invalid mesh scale"))
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use crate::state::{restore, snapshot};

    #[test]
    fn weld_bucket_extremes_are_rejected() {
        for (x, tolerance) in [(1e10, 0.1), (-1e10, 0.1), (1.0, f32::from_bits(1))] {
            let vertices = [
                Vec3::new(x, 0.0, 0.0),
                Vec3::new(x, 1.0, 0.0),
                Vec3::new(x, 0.0, 1.0),
            ];
            let mut def = MeshDef::new(&vertices, &[0, 1, 2]);
            def.weld_vertices = true;
            def.weld_tolerance = tolerance;
            assert!(MeshData::build(&def).is_none());
        }
    }

    #[test]
    fn scaled_index_keeps_closed_triangle_boundary() {
        let vertices = [
            Vec3::new(0.1, 0.0, 0.0),
            Vec3::new(0.1, 1.0, 0.0),
            Vec3::new(0.1, 0.0, 1.0),
        ];
        let data =
            Arc::new(MeshData::build(&MeshDef::new(&vertices, &[0, 1, 2])).expect("valid test fixture"));
        for scale in [0.1, -0.1, 0.3, -0.3] {
            let mesh =
                Mesh::with_scale(data.clone(), Vec3::new(scale, 1.0, 1.0)).expect("valid test fixture");
            let x = mesh.triangle_by_id(0).expect("valid test fixture").vertices[0].x;
            let mut ids = Vec::new();
            mesh.query_column(x, 0.25, &mut ids);
            assert_eq!(ids, [0], "scale {scale}");
            assert!(mesh.any_in_box([x, 0.0, 0.25], [x, 1.0, 0.25], &mut |_| true));
        }
    }

    #[test]
    fn scaled_overlap_keeps_closed_triangle_boundary() {
        let vertices = [
            Vec3::new(0.1, 0.0, 0.0),
            Vec3::new(0.1, 1.0, 0.0),
            Vec3::new(0.1, 0.0, 1.0),
        ];
        let data =
            Arc::new(MeshData::build(&MeshDef::new(&vertices, &[0, 1, 2])).expect("valid test fixture"));
        for scale in [0.1, -0.1, 0.3, -0.3] {
            let mesh =
                Mesh::with_scale(data.clone(), Vec3::new(scale, 1.0, 1.0)).expect("valid test fixture");
            let x = mesh.triangle_by_id(0).expect("valid test fixture").vertices[0].x;
            let mut ids = Vec::new();
            mesh.visit_overlap_ids(
                Aabb {
                    lower: Vec3::new(x, 0.0, 0.25),
                    upper: Vec3::new(x, 1.0, 0.25),
                },
                &mut |id| {
                    ids.push(id);
                    true
                },
            );
            assert_eq!(ids, [0], "scale {scale}");
        }
    }

    #[test]
    fn grid_dimensions_are_checked() {
        assert!(MeshData::create_grid(usize::MAX, 1, 1.0, 0, true).is_none());
        assert!(MeshData::create_grid(u32::MAX as usize, 1, 1.0, 0, true).is_none());
    }

    #[test]
    fn wave_dimensions_are_checked() {
        assert!(MeshData::create_wave(1, usize::MAX, 1.0, 1.0, 1.0, 1.0).is_none());
    }

    #[test]
    fn torus_dimensions_are_checked() {
        assert!(MeshData::create_torus(usize::MAX, 3, 1.0, 0.2).is_none());
    }

    #[test]
    fn edge_incidence_overflow_is_rejected() {
        let vertices = [Vec3::ZERO, Vec3::new(1.0, 0.0, 0.0), Vec3::new(0.0, 0.0, 1.0)];
        let indices = [0, 1, 2].repeat(usize::from(u16::MAX) + 1);
        assert!(MeshData::build(&MeshDef::new(&vertices, &indices)).is_none());
    }

    #[test]
    fn cliff_incidence_overflow_is_rejected() {
        let count = usize::from(u16::MAX) / 2 + 1;
        let mut vertices = vec![Vec3::ZERO];
        let mut indices = Vec::new();
        for _ in 0..count {
            let a = vertices.len() as u32;
            vertices.extend([Vec3::new(1.0, 0.0, 0.0), Vec3::new(0.0, 0.0, 1.0)]);
            indices.extend([0, a, a + 1]);
        }
        assert!(MeshData::build(&MeshDef::new(&vertices, &indices)).is_none());
    }

    #[test]
    fn finite_vertices_with_overflowing_area_are_rejected() {
        let vertices = [
            Vec3::new(1e30, 0.0, 0.0),
            Vec3::new(0.0, 1e30, 0.0),
            Vec3::new(0.0, 0.0, 1e30),
        ];
        assert!(MeshData::build(&MeshDef::new(&vertices, &[0, 1, 2])).is_none());
    }

    fn round_trip(mesh: &MeshData) -> Result<MeshData, DetStateError> {
        restore::<MeshData>(&snapshot(mesh, 0)?).map(|(_, m)| m)
    }

    #[test]
    fn malformed_mesh_snapshots_are_rejected() {
        let original = MeshData::create_grid(3, 3, 1.0, 0, true).expect("valid test fixture");
        let mutations: &[fn(&mut MeshData)] = &[
            |m| m.vertices.clear(),
            |m| m.triangles[0].index1 = u32::MAX,
            |m| m.material_indices.clear(),
            |m| m.flags.clear(),
            |m| m.edge_angles[0] ^= 1,
            |m| m.vertex_flags[0] ^= 1,
            |m| m.vertex_ring_entries[0] ^= 1,
            |m| {
                let _ = m.edge_angles.pop();
            },
            |m| m.vertex_ring_starts[1] = u32::MAX,
            |m| m.vertex_ring_cliff_counts[0] = u16::MAX,
        ];
        for mutate in mutations {
            let mut bad = original.clone();
            mutate(&mut bad);
            assert_eq!(
                round_trip(&bad)
                    .expect_err("invalid snapshot must be rejected")
                    .code(),
                "bad_value"
            );
        }
        let canonical = round_trip(&original).expect("valid test fixture");
        assert_eq!(round_trip(&canonical).expect("valid test fixture"), canonical);
        assert_eq!(canonical.state_hash(), original.state_hash());
    }

    #[test]
    fn unstored_derived_fields_are_rebuilt_on_restore() {
        let original = MeshData::create_grid(3, 3, 1.0, 0, true).expect("valid test fixture");
        let canonical = round_trip(&original).expect("valid test fixture");
        let mutations: &[fn(&mut MeshData)] = &[
            |m| m.nodes[0].packed = 0,
            |m| m.tree_height = 0,
            |m| m.material_count += 1,
            |m| m.nodes[0].upper.x = -100.0,
            |m| m.nodes[0].lower.x = f32::NAN,
            |m| m.surface_area = f32::INFINITY,
        ];
        for mutate in mutations {
            let mut tampered = original.clone();
            mutate(&mut tampered);
            assert_eq!(
                round_trip(&tampered).expect("derived fields are not stored"),
                canonical
            );
        }
    }

    #[test]
    fn tampered_tree_shapes_are_rebuilt_on_restore() {
        let mut reordered = MeshData::create_grid(1, 4, 1.0, 0, true).expect("valid test fixture");
        let canonical = round_trip(&reordered).expect("valid test fixture");
        let (lo, hi) = (reordered.bounds.lower, reordered.bounds.upper);
        reordered.nodes = vec![
            MeshNode::internal(lo, hi, 2, 2),
            MeshNode::leaf(lo, hi, 4, 4),
            MeshNode::leaf(lo, hi, 4, 0),
        ];
        reordered.tree_height = 2;
        assert_eq!(round_trip(&reordered).expect("nodes are not stored"), canonical);

        let mut deep = MeshData::create_grid(1, 128, 1.0, 0, true).expect("valid test fixture");
        let canonical = round_trip(&deep).expect("valid test fixture");
        let count = deep.triangles.len();
        deep.nodes.clear();
        for id in 0..count - 1 {
            deep.nodes
                .push(MeshNode::internal(deep.bounds.lower, deep.bounds.upper, 0, 2));
            deep.nodes
                .push(MeshNode::leaf(deep.bounds.lower, deep.bounds.upper, 1, id as u32));
        }
        deep.nodes.push(MeshNode::leaf(
            deep.bounds.lower,
            deep.bounds.upper,
            1,
            (count - 1) as u32,
        ));
        deep.tree_height = 1;
        let restored = round_trip(&deep).expect("nodes are not stored");
        assert_eq!(restored, canonical);
        assert!((restored.tree_height as usize) < MESH_STACK_SIZE - 2);
    }

    fn separated_planes() -> MeshData {
        let vertices = [
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(1.0, 0.1, 0.0),
            Vec3::new(1.0, 0.0, 0.1),
            Vec3::new(-0.1, 0.0, 0.0),
            Vec3::new(-0.1, 0.1, 0.0),
            Vec3::new(-0.1, 0.0, 0.1),
        ];
        MeshData::build(&MeshDef::new(&vertices, &[0, 1, 2, 3, 4, 5])).expect("valid test fixture")
    }

    #[test]
    fn finite_scaled_vertices_with_overflowing_triangle_centers_are_rejected() {
        let data = Arc::new(separated_planes());
        let scale = Vec3::new(1.9e38, 1.0, 1.0);
        assert!(Mesh::with_scale(data.clone(), scale).is_none());
        let mesh = Mesh { data, scale };
        assert_eq!(
            restore::<Mesh>(&snapshot(&mesh, 0).expect("valid test fixture"))
                .expect_err("invalid snapshot must be rejected")
                .code(),
            "bad_value"
        );
    }

    #[test]
    fn loaded_triangle_centers_must_be_finite() {
        let mut mesh = separated_planes();
        for vertex in &mut mesh.vertices {
            vertex.x *= 1.9e38;
        }
        mesh.bounds.lower.x *= 1.9e38;
        mesh.bounds.upper.x *= 1.9e38;
        assert_eq!(
            restore::<MeshData>(&snapshot(&mesh, 0).expect("valid test fixture"))
                .expect_err("invalid snapshot must be rejected")
                .code(),
            "bad_value"
        );
    }

    #[test]
    fn invalid_mesh_scale_snapshot_is_rejected() {
        let mut mesh = Mesh::from_data(Arc::new(
            MeshData::create_grid(1, 1, 1.0, 0, true).expect("valid test fixture"),
        ));
        for scale in [
            Vec3::ZERO,
            Vec3::new(f32::NAN, 1.0, 1.0),
            Vec3::new(f32::INFINITY, 1.0, 1.0),
            Vec3::new(1e-8, 1.0, 1.0),
            Vec3::new(1e10, 1.0, 1e10),
            Vec3::new(1e20, 1.0, 1e20),
            Vec3::new(1e20, 1.0, 1e-4),
        ] {
            assert!(Mesh::with_scale(mesh.data.clone(), scale).is_none());
            mesh.scale = scale;
            assert_eq!(
                restore::<Mesh>(&snapshot(&mesh, 0).expect("valid test fixture"))
                    .expect_err("invalid snapshot must be rejected")
                    .code(),
                "bad_value"
            );
        }
    }
}

#[cfg(test)]
mod split_range_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn bvh_tri_index_median_split_handles_large_finite_bounds() {
        let bounds = [
            ([-2.0e38, 0.0, 0.0], [-2.0e38, 0.0, 0.0]),
            ([2.0e38, 0.0, 0.0], [2.0e38, 0.0, 0.0]),
            ([0.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
            ([0.0, 1.0, 0.0], [0.0, 1.0, 0.0]),
            ([0.0, 2.0, 0.0], [0.0, 2.0, 0.0]),
        ];
        let index = BvhTriIndex::from_aabbs(&bounds, true);
        assert_eq!(index.len(), 5);
    }
}
