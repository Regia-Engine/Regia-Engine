// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025-2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// include/box3d/types.h (b3MeshEdgeFlags, b3MeshVertexFlags, B3_BOUNDARY_EDGE_ANGLE),
// src/height_field.c (edge convexity flags, hole handling, neighbor normals, vertex convexity and fan)
// src/simd.h (b3Atan2W4), and src/simd.c (b3TestBoundsTriangleOverlap,
// b3IntersectRayTriangle), MIT licence.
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

//! The shape-level triangle source trait ([`TriangleSource`]) and its implementation for
//! [`HeightGrid`] and [`HeightField`] (ADR-14294).
//!
//! Static triangle meshes ([`crate::geom::mesh::Mesh`]) and height grids ([`HeightGrid`],
//! [`HeightField`]) both expose their triangles through [`TriangleSource`], so the mesh contact
//! narrowphase runs one code path for both.
//!
//! Visit order is a pure function of the stored data and query box:
//! - For [`crate::geom::mesh::Mesh`], visits follow Box3D's depth-first BVH traversal order.
//! - For [`HeightGrid`] and [`HeightField`], visits follow ascending cell index
//!   `row * (cols - 1) + col`, then the cell's first triangle (`2 * cell_index`), then its second
//!   triangle (`2 * cell_index + 1`). Holes are skipped.

use crate::constants::{FLT_MAX, PI};
use crate::field::{DirtyCell, HeightDeltaEdit, HeightDeltaField, HeightDeltaHook};
use crate::float::{det_max, det_min};
use crate::geom::height::{
    Diagonal, EdgeRule, HeightGrid, HeightHookResolver, HeightInterp, HeightPatch, NoHeightHooks, PatchRule,
    PeakBound, TriangleForm, load_edge_rule_v2, load_edge_rule_with_hooks, load_grid_head, load_interp_v2,
    load_interp_with_hooks, load_patch_rule_v2, load_patch_rule_with_hooks, save_edge_rule, save_grid_head,
    save_interp, save_patch_rule,
};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Aabb, Vec3};
use crate::state::{self, DetReadLimits, DetReader, DetState, DetStateError, DetWriter, SnapshotKind};

/// Current [`DetState`] snapshot layout version for [`HeightField`] (ADR-15910).
pub const HEIGHT_FIELD_SNAPSHOT_VERSION: u32 = 3;

/// Oldest [`HeightField`] snapshot version accepted by [`HeightField::restore_with_hooks`] and
/// [`upgrade_height_field_snapshot`].
pub const MIN_HEIGHT_FIELD_SNAPSHOT_VERSION: u32 = 2;

/// Edge `v0 -> v1` is concave (or flat within 5 degrees) on the front side (`b3_concaveEdge1`).
pub const CONCAVE_EDGE_1: u8 = 0x01;
/// Edge `v1 -> v2` is concave (or flat within 5 degrees) on the front side (`b3_concaveEdge2`).
pub const CONCAVE_EDGE_2: u8 = 0x02;
/// Edge `v2 -> v0` is concave (or flat within 5 degrees) on the front side (`b3_concaveEdge3`).
pub const CONCAVE_EDGE_3: u8 = 0x04;

/// Edge `v0 -> v1` is concave (or flat within 5 degrees) on the back side (`b3_inverseConcaveEdge1`).
pub const INVERSE_CONCAVE_EDGE_1: u8 = 0x10;
/// Edge `v1 -> v2` is concave (or flat within 5 degrees) on the back side (`b3_inverseConcaveEdge2`).
pub const INVERSE_CONCAVE_EDGE_2: u8 = 0x20;
/// Edge `v2 -> v0` is concave (or flat within 5 degrees) on the back side (`b3_inverseConcaveEdge3`).
pub const INVERSE_CONCAVE_EDGE_3: u8 = 0x40;

/// All three edges are front-concave (`b3_allConcaveEdges`).
pub const ALL_CONCAVE_EDGES: u8 = CONCAVE_EDGE_1 | CONCAVE_EDGE_2 | CONCAVE_EDGE_3;

/// Edge `v0 -> v1` is flat (`b3_flatEdge1`).
pub const FLAT_EDGE_1: u8 = CONCAVE_EDGE_1 | INVERSE_CONCAVE_EDGE_1;
/// Edge `v1 -> v2` is flat (`b3_flatEdge2`).
pub const FLAT_EDGE_2: u8 = CONCAVE_EDGE_2 | INVERSE_CONCAVE_EDGE_2;
/// Edge `v2 -> v0` is flat (`b3_flatEdge3`).
pub const FLAT_EDGE_3: u8 = CONCAVE_EDGE_3 | INVERSE_CONCAVE_EDGE_3;

/// All three edges are flat (`b3_allFlatEdges`).
pub const ALL_FLAT_EDGES: u8 = FLAT_EDGE_1 | FLAT_EDGE_2 | FLAT_EDGE_3;

/// Quantized edge angle sentinel for a boundary or hole edge (`B3_BOUNDARY_EDGE_ANGLE`).
pub const BOUNDARY_EDGE_ANGLE: i8 = -128;

/// Mesh vertex flag: all incident edges are flat (`b3_flatVertex`).
pub const VERTEX_FLAT: u8 = 0x01;
/// Mesh vertex flag: at least one incident edge is concave (`b3_concaveVertex`).
pub const VERTEX_CONCAVE: u8 = 0x02;

/// Material index marking a hole cell in a [`HeightField`] (`B3_HEIGHT_FIELD_HOLE`).
pub const HEIGHT_FIELD_HOLE: u8 = 0xFF;

/// Cosine of 5 degrees used by Box3D's flat-edge test.
pub(crate) const COS_5_DEG: f32 = 0.9962;

/// One triangle yielded by a [`TriangleSource`] in local space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceTriangle {
    /// Stable triangle id for the lifetime of the source.
    pub id: u32,
    /// Triangle vertices in counter-clockwise front-face winding, local space.
    pub vertices: [Vec3; 3],
    /// Concave / inverse-concave edge bits (`CONCAVE_EDGE_*`, `INVERSE_CONCAVE_EDGE_*`).
    pub edge_flags: u8,
    /// Material index for this triangle.
    pub material: u8,
}

/// Shape-level triangle source consumed by mesh and height-field contact generation and queries.
///
/// The visit order of [`TriangleSource::visit_overlaps`] is deterministic and pinned per
/// implementation.
pub trait TriangleSource {
    /// Call `visit` for every triangle overlapping `aabb` in local space, in this source's pinned
    /// order. Stops early if `visit` returns `false`.
    fn visit_overlaps(&self, aabb: Aabb, visit: &mut dyn FnMut(SourceTriangle) -> bool);

    /// Call `visit` for the stable id of every triangle overlapping `aabb` in local space, in the
    /// same order as [`Self::visit_overlaps`]. Stops early if `visit` returns `false`.
    fn visit_overlap_ids(&self, aabb: Aabb, visit: &mut dyn FnMut(u32) -> bool) {
        self.visit_overlaps(aabb, &mut |tri| visit(tri.id));
    }

    /// Return the triangle with the given stable `id`, or `None` if out of range or a hole.
    fn triangle_by_id(&self, id: u32) -> Option<SourceTriangle>;

    /// Return only the counter-clockwise vertices of triangle `id` in local space, or `None` if
    /// out of range or a hole.
    fn triangle_vertices_by_id(&self, id: u32) -> Option<[Vec3; 3]> {
        self.triangle_by_id(id).map(|tri| tri.vertices)
    }

    /// Local-space bounding box of all triangles in this source.
    fn bounds(&self) -> Aabb;

    /// Unit normal (in local space) of the neighbor triangle sharing `edge_index` (`0`: `v0->v1`,
    /// `1`: `v1->v2`, `2`: `v2->v0`), or `None` on a boundary or hole edge.
    fn neighbor_normal(&self, _id: u32, _edge_index: usize) -> Option<Vec3> {
        None
    }

    /// Whether vertex `vertex_index` (`0..3`) of triangle `id` is strictly convex (neither flat
    /// nor adjacent to a concave edge).
    fn is_convex_vertex(&self, _id: u32, _vertex_index: usize) -> bool {
        true
    }

    /// Whether `local_normal` (in local space) lies within the admissible Voronoi cone of vertex
    /// `vertex_index` (`0..3`) of triangle `id`, within `tolerance`.
    fn is_in_vertex_cone(
        &self,
        _id: u32,
        _vertex_index: usize,
        _local_normal: Vec3,
        _tolerance: f32,
    ) -> bool {
        true
    }
}

/// Box3D's `b3Atan2W4` polynomial in scalar f32 (`+ - * /` only, no platform libm).
#[inline]
pub(crate) fn box3d_atan2(y: f32, x: f32) -> f32 {
    let ax = if x < 0.0 { -x } else { x };
    let ay = if y < 0.0 { -y } else { y };
    if ax + ay == 0.0 {
        return 0.0;
    }
    let mx = if ay > ax { ay } else { ax };
    let mn = if ay < ax { ay } else { ax };
    let a = mn / mx;

    let s = a * a;
    let c = s * a;
    let q = s * s;
    let r = 0.186_814_18 + 0.024_840_285 * q;
    let t = -0.094_097_95 * q - 0.332_130_72;
    let r = t + r * s;
    let mut r = a + r * c;

    if ay > ax {
        r = core::f32::consts::FRAC_PI_2 - r;
    }
    if x < 0.0 {
        r = PI - r;
    }
    if y < 0.0 {
        r = -r;
    }
    r
}

/// Quantize a dihedral angle in radians to `[-127, 127]` (`b3QuantizeEdgeAngle`).
#[inline]
pub(crate) fn quantize_edge_angle(radians: f32) -> i8 {
    let scaled = radians * (127.0 / PI);
    let quantized = if scaled >= 0.0 {
        (scaled + 0.5) as i32
    } else {
        -((0.5 - scaled) as i32)
    };
    quantized.clamp(-127, 127) as i8
}

/// Box3D's `b3TestBoundsOverlap`: closed-interval overlap of two AABBs.
#[inline]
pub(crate) fn test_bounds_overlap(min1: Vec3, max1: Vec3, min2: Vec3, max2: Vec3) -> bool {
    let sx = {
        let a = min2.x - max1.x;
        let b = min1.x - max2.x;
        if a > b { a } else { b }
    };
    let sy = {
        let a = min2.y - max1.y;
        let b = min1.y - max2.y;
        if a > b { a } else { b }
    };
    let sz = {
        let a = min2.z - max1.z;
        let b = min1.z - max2.z;
        if a > b { a } else { b }
    };
    sx <= 0.0 && sy <= 0.0 && sz <= 0.0
}

/// Box3D's `b3TestBoundsRayOverlap`: SAT edge test of a ray against an AABB.
#[inline]
pub(crate) fn test_bounds_ray_overlap(
    node_min: Vec3,
    node_max: Vec3,
    ray_start: Vec3,
    ray_delta: Vec3,
) -> bool {
    let node_center = (node_min + node_max).scale(0.5);
    let node_extent = node_max - node_center;
    let start = ray_start - node_center;
    let cross_abs = ray_delta.cross(start).abs();
    let bound = Vec3::modified_cross(ray_delta.abs(), node_extent);
    let sep = cross_abs - bound;
    sep.x <= 0.0 && sep.y <= 0.0 && sep.z <= 0.0
}

/// Box3D's `b3TestBoundsTriangleOverlap`: exact SAT overlap of an AABB `(center, extent)` and a
/// triangle `(v1, v2, v3)`.
#[inline]
pub(crate) fn test_bounds_triangle_overlap(
    node_center: Vec3,
    node_extent: Vec3,
    vertex1: Vec3,
    vertex2: Vec3,
    vertex3: Vec3,
) -> bool {
    let v1 = vertex1 - node_center;
    let v2 = vertex2 - node_center;
    let v3 = vertex3 - node_center;

    // AABB face axes.
    let tri_min = Vec3::new(
        min_f(v1.x, min_f(v2.x, v3.x)),
        min_f(v1.y, min_f(v2.y, v3.y)),
        min_f(v1.z, min_f(v2.z, v3.z)),
    );
    let tri_max = Vec3::new(
        max_f(v1.x, max_f(v2.x, v3.x)),
        max_f(v1.y, max_f(v2.y, v3.y)),
        max_f(v1.z, max_f(v2.z, v3.z)),
    );

    let sep1 = tri_min - node_extent;
    let sep2 = tri_max + node_extent;
    let face_sep = Vec3::new(
        max_f(sep1.x, -sep2.x),
        max_f(sep1.y, -sep2.y),
        max_f(sep1.z, -sep2.z),
    );
    if face_sep.x > 0.0 || face_sep.y > 0.0 || face_sep.z > 0.0 {
        return false;
    }

    // Triangle face axis.
    let edge1 = v2 - v1;
    let edge2 = v3 - v2;
    let edge3 = v1 - v3;
    let normal = edge1.cross(edge2);

    let tri_sep = normal.dot(v1).abs() - normal.abs().dot(node_extent);
    if tri_sep > 0.0 {
        return false;
    }

    // Cross-product edge axes.
    let edge_sep1 = edge1.cross(v1 + v3).abs()
        - edge1.cross(edge3).abs()
        - Vec3::modified_cross(edge1.abs(), node_extent).scale(2.0);
    if edge_sep1.x > 0.0 || edge_sep1.y > 0.0 || edge_sep1.z > 0.0 {
        return false;
    }

    let edge_sep2 = edge2.cross(v1 + v2).abs()
        - edge2.cross(edge1).abs()
        - Vec3::modified_cross(edge2.abs(), node_extent).scale(2.0);
    if edge_sep2.x > 0.0 || edge_sep2.y > 0.0 || edge_sep2.z > 0.0 {
        return false;
    }

    let edge_sep3 = edge3.cross(v2 + v3).abs()
        - edge3.cross(edge2).abs()
        - Vec3::modified_cross(edge3.abs(), node_extent).scale(2.0);
    if edge_sep3.x > 0.0 || edge_sep3.y > 0.0 || edge_sep3.z > 0.0 {
        return false;
    }

    true
}

/// Exact separating-axis overlap test between an axis-aligned box `aabb` and triangle `vertices`.
///
/// Uses a closed-interval AABB pre-check followed by Box3D's exact 13-axis SAT test. Returns
/// `false` if `aabb` is inverted or non-finite.
#[inline]
#[must_use]
pub fn aabb_overlaps_triangle(aabb: Aabb, vertices: [Vec3; 3]) -> bool {
    if !aabb.lower.is_finite()
        || !aabb.upper.is_finite()
        || aabb.lower.x > aabb.upper.x
        || aabb.lower.y > aabb.upper.y
        || aabb.lower.z > aabb.upper.z
    {
        return false;
    }
    let tri_min = Vec3::new(
        min_f(vertices[0].x, min_f(vertices[1].x, vertices[2].x)),
        min_f(vertices[0].y, min_f(vertices[1].y, vertices[2].y)),
        min_f(vertices[0].z, min_f(vertices[1].z, vertices[2].z)),
    );
    let tri_max = Vec3::new(
        max_f(vertices[0].x, max_f(vertices[1].x, vertices[2].x)),
        max_f(vertices[0].y, max_f(vertices[1].y, vertices[2].y)),
        max_f(vertices[0].z, max_f(vertices[1].z, vertices[2].z)),
    );
    if !test_bounds_overlap(tri_min, tri_max, aabb.lower, aabb.upper) {
        return false;
    }
    let center = (aabb.lower + aabb.upper).scale(0.5);
    let extent = aabb.upper - center;
    test_bounds_triangle_overlap(center, extent, vertices[0], vertices[1], vertices[2])
}

/// Box3D's `b3IntersectRayTriangle`: returns the hit fraction in `(0, 1)` on a front-face hit, or
/// `1.0` on a miss.
#[inline]
pub(crate) fn intersect_ray_triangle(ray_start: Vec3, ray_delta: Vec3, v1: Vec3, v2: Vec3, v3: Vec3) -> f32 {
    {
        let edge1 = v3 - v2;
        let edge2 = v1 - v3;
        let edge3 = v2 - v1;

        let mid1 = (v2 + v3).scale(0.5);
        let mid2 = (v3 + v1).scale(0.5);
        let mid3 = (v1 + v2).scale(0.5);

        let n1 = edge1.cross(mid1 - ray_start);
        let n2 = edge2.cross(mid2 - ray_start);
        let n3 = edge3.cross(mid3 - ray_start);

        let vol1 = n1.x * ray_delta.x + n1.y * ray_delta.y + n1.z * ray_delta.z;
        let vol2 = n2.x * ray_delta.x + n2.y * ray_delta.y + n2.z * ray_delta.z;
        let vol3 = n3.x * ray_delta.x + n3.y * ray_delta.y + n3.z * ray_delta.z;
        if !(vol1 >= 0.0 && vol2 >= 0.0 && vol3 >= 0.0) {
            return 1.0;
        }
    }

    let edge1 = v2 - v1;
    let edge2 = v3 - v1;
    let normal = edge1.cross(edge2);

    let denominator = normal.dot(ray_delta);
    if denominator.is_nan() || denominator >= 0.0 {
        return 1.0;
    }

    let lambda = normal.dot(v1 - ray_start) / denominator;
    if lambda.is_nan() || lambda <= 0.0 {
        return 1.0;
    }

    min_f(lambda, 1.0)
}

#[inline]
fn min_f(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

#[inline]
fn max_f(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}

// ---- HeightGrid / HeightField as a TriangleSource ----

/// Whether `grid` can be admitted as a collision triangle source: its edge rule keeps collision
/// inside the finite lattice (wrap and custom rules describe geometry past the edge that the
/// triangle ids cannot address) and its triangle ids `2 * cell + k` fit in `u32`.
fn collision_grid_supported(grid: &HeightGrid) -> bool {
    matches!(grid.edge_rule(), EdgeRule::Clamp | EdgeRule::NoneOutside)
        && (grid.cols() - 1)
            .checked_mul(grid.rows() - 1)
            .is_some_and(|n| n <= (u32::MAX as usize) / 2)
}

/// Extract the active [`Diagonal`] rule of a [`HeightGrid`]. Bilinear and custom grids default to
/// [`Diagonal::Rising`] for triangle mesh contacts.
#[inline]
fn grid_diagonal(grid: &HeightGrid) -> Diagonal {
    match grid.interp() {
        HeightInterp::TwoTriangle { diagonal, .. } => diagonal,
        HeightInterp::Bilinear | HeightInterp::BilinearDiff | HeightInterp::Custom(_) => Diagonal::Rising,
    }
}

/// Whether cell `(ix, iz)` is split on the rising diagonal `(0,0) -> (1,1)`.
#[inline]
fn cell_is_rising(diagonal: Diagonal, ix: usize, iz: usize) -> bool {
    let even = (ix + iz).is_multiple_of(2);
    match diagonal {
        Diagonal::Rising => true,
        Diagonal::Falling => false,
        Diagonal::CheckerRising => even,
        Diagonal::CheckerFalling => !even,
    }
}

/// Stored column index corresponding to world-ordered column `c`.
#[inline]
fn stored_col(grid: &HeightGrid, c: usize) -> usize {
    if grid.frame().mirror_x {
        (grid.cols() - 1) - c
    } else {
        c
    }
}

/// Local-space point for world-ordered lattice vertex `(c, r)`, including optional displacement.
#[inline]
fn grid_vertex_pos(grid: &HeightGrid, disp: Option<&HeightDeltaField>, c: usize, r: usize) -> Vec3 {
    let f = grid.frame();
    let x = f.origin[0] + c as f32 * f.spacing;
    let z = f.origin[1] + r as f32 * f.spacing;
    let mut y = grid.sample(stored_col(grid, c), r);
    if let Some(h) = grid.patches().iter().find_map(|patch| patch.sample(x, z)) {
        y = grid.patch_rule().combine(y, h);
    }
    if let Some(d) = disp
        && !d.is_empty()
    {
        y += d.total_vertex_delta_m(grid, c, r);
    }
    Vec3::new(x, y, z)
}

/// Center of `aabb`, also when the sum of its corners overflows.
#[inline]
fn box_center(aabb: Aabb) -> Vec3 {
    let c = (aabb.lower + aabb.upper).scale(0.5);
    if c.is_finite() {
        c
    } else {
        aabb.lower.scale(0.5) + aabb.upper.scale(0.5)
    }
}

/// Whether cell `(ix, iz)` is a hole, given the grid's cell mask and an optional per-cell material slice.
#[inline]
fn cell_is_hole(surf: HeightSurface<'_>, ix: usize, iz: usize) -> bool {
    let grid = surf.grid;
    let cell_materials = surf.cell_materials;
    let masked = surf.hole_policy.map_or_else(
        || grid.is_cell_hole(ix, iz),
        |terrain| terrain.cell_suppressed(ix, iz),
    );
    if masked {
        return true;
    }
    let cell_cols = grid.cols() - 1;
    let cell_index = iz * cell_cols + ix;
    if let Some(&mat) = cell_materials.get(cell_index)
        && mat == HEIGHT_FIELD_HOLE
    {
        return true;
    }
    let c0 = stored_col(grid, ix);
    let c1 = stored_col(grid, ix + 1);
    !(grid.sample(c0, iz).is_finite()
        && grid.sample(c1, iz).is_finite()
        && grid.sample(c0, iz + 1).is_finite()
        && grid.sample(c1, iz + 1).is_finite())
}

/// Material index of cell `(ix, iz)` (`0` when `cell_materials` is empty).
#[inline]
fn cell_material(grid: &HeightGrid, cell_materials: &[u8], ix: usize, iz: usize) -> u8 {
    let cell_cols = grid.cols() - 1;
    cell_materials.get(iz * cell_cols + ix).copied().unwrap_or(0)
}

/// Vertices `(v0, v1, v2)` and world-ordered lattice coordinates `[(c, r); 3]` of triangle
/// `tri_in_cell` (`0` = first, `1` = second) in cell `(ix, iz)`.
///
/// In all four combinations of `(rising, tri_in_cell)`:
/// - `v0` is the right-angle corner off the diagonal;
/// - winding `(v0, v1, v2)` is counter-clockwise with upward `+Y` normal;
/// - edge 1 (`v1 -> v2`) is always the cell's internal diagonal;
/// - edges 0 (`v0 -> v1`) and 2 (`v2 -> v0`) are the two outer cell borders.
#[inline]
fn cell_triangle_vertices(
    grid: &HeightGrid,
    disp: Option<&HeightDeltaField>,
    ix: usize,
    iz: usize,
    rising: bool,
    tri_in_cell: usize,
) -> ([Vec3; 3], [(usize, usize); 3]) {
    let coords = match (rising, tri_in_cell) {
        // Rising diagonal (0,0)-(1,1):
        // tri 0 (first, v <= u): right-angle corner (ix+1, iz), vertices p10, p00, p11
        (true, 0) => [(ix + 1, iz), (ix, iz), (ix + 1, iz + 1)],
        // tri 1 (second, v > u): right-angle corner (ix, iz+1), vertices p01, p11, p00
        (true, _) => [(ix, iz + 1), (ix + 1, iz + 1), (ix, iz)],
        // Falling diagonal (1,0)-(0,1):
        // tri 0 (first, u + v <= 1): right-angle corner (ix, iz), vertices p00, p01, p10
        (false, 0) => [(ix, iz), (ix, iz + 1), (ix + 1, iz)],
        // tri 1 (second, u + v > 1): right-angle corner (ix+1, iz+1), vertices p11, p10, p01
        (false, _) => [(ix + 1, iz + 1), (ix + 1, iz), (ix, iz + 1)],
    };
    let verts = [
        grid_vertex_pos(grid, disp, coords[0].0, coords[0].1),
        grid_vertex_pos(grid, disp, coords[1].0, coords[1].1),
        grid_vertex_pos(grid, disp, coords[2].0, coords[2].1),
    ];
    (verts, coords)
}

/// Which triangle (`0` or `1`) of cell `(ix, iz)` owns the given outer border.
/// Border tags: `0` = top (`iz`), `1` = bottom (`iz+1`), `2` = left (`ix`), `3` = right (`ix+1`).
#[inline]
fn border_owner_tri(rising: bool, border: u8) -> usize {
    match (rising, border) {
        (true, 0) => 0,  // top: p10->p00
        (true, 1) => 1,  // bottom: p01->p11
        (true, 2) => 1,  // left: p00->p01
        (true, _) => 0,  // right: p11->p10
        (false, 0) => 0, // top: p10->p00
        (false, 1) => 1, // bottom: p01->p11
        (false, 2) => 0, // left: p00->p01
        (false, _) => 1, // right: p11->p10
    }
}

/// Find the neighbor triangle `(nix, niz, ntri)` across `edge_index` (`0`, `1`, or `2`) of
/// `(ix, iz, tri_in_cell)`, returning `None` on grid boundaries or holes.
fn cell_neighbor(
    surf: HeightSurface<'_>,
    ix: usize,
    iz: usize,
    tri_in_cell: usize,
    edge_index: usize,
) -> Option<(usize, usize, usize)> {
    let grid = surf.grid;
    let cell_cols = grid.cols() - 1;
    let cell_rows = grid.rows() - 1;
    let diag = grid_diagonal(grid);
    let rising = cell_is_rising(diag, ix, iz);

    // Edge 1 is always the cell's internal diagonal.
    if edge_index == 1 {
        return Some((ix, iz, 1 - tri_in_cell));
    }

    // Determine which neighbor cell and which border of the neighbor cell shares this edge.
    let (nix, niz, nb_border): (isize, isize, u8) = match (rising, tri_in_cell, edge_index) {
        // Rising tri 0: edge 0 = top (iz-1, nb bottom=1), edge 2 = right (ix+1, nb left=2)
        (true, 0, 0) => (ix as isize, iz as isize - 1, 1),
        (true, 0, 2) => (ix as isize + 1, iz as isize, 2),
        // Rising tri 1: edge 0 = bottom (iz+1, nb top=0), edge 2 = left (ix-1, nb right=3)
        (true, 1, 0) => (ix as isize, iz as isize + 1, 0),
        (true, 1, 2) => (ix as isize - 1, iz as isize, 3),
        // Falling tri 0: edge 0 = left (ix-1, nb right=3), edge 2 = top (iz-1, nb bottom=1)
        (false, 0, 0) => (ix as isize - 1, iz as isize, 3),
        (false, 0, 2) => (ix as isize, iz as isize - 1, 1),
        // Falling tri 1: edge 0 = right (ix+1, nb left=2), edge 2 = bottom (iz+1, nb top=0)
        (false, 1, 0) => (ix as isize + 1, iz as isize, 2),
        (false, 1, 2) => (ix as isize, iz as isize + 1, 0),
        _ => return None,
    };

    if nix < 0 || niz < 0 || (nix as usize) >= cell_cols || (niz as usize) >= cell_rows {
        return None;
    }
    let (nix, niz) = (nix as usize, niz as usize);
    if cell_is_hole(surf, nix, niz) {
        return None;
    }
    let nb_rising = cell_is_rising(diag, nix, niz);
    let nb_tri = border_owner_tri(nb_rising, nb_border);
    Some((nix, niz, nb_tri))
}

/// Internal view combining a [`HeightGrid`], optional [`HeightDeltaField`], and cell materials.
#[derive(Clone, Copy)]
pub(crate) struct HeightSurface<'a> {
    pub(crate) grid: &'a HeightGrid,
    pub(crate) disp: Option<&'a HeightDeltaField>,
    pub(crate) cell_materials: &'a [u8],
    pub(crate) hole_policy: Option<&'a crate::geom::terrain::LayeredTerrain>,
}

/// Compute Box3D's edge convexity flags (`CONCAVE_EDGE_*`, `INVERSE_CONCAVE_EDGE_*`) for triangle
/// `(ix, iz, tri_in_cell)` from its neighbors.
fn compute_cell_triangle_flags(
    surf: HeightSurface<'_>,
    ix: usize,
    iz: usize,
    tri_in_cell: usize,
    verts: [Vec3; 3],
    coords: [(usize, usize); 3],
) -> u8 {
    let diag = grid_diagonal(surf.grid);
    let normal = (verts[1] - verts[0]).cross(verts[2] - verts[0]).normalize();
    let offset = normal.dot(verts[0]);

    let concave_bits = [CONCAVE_EDGE_1, CONCAVE_EDGE_2, CONCAVE_EDGE_3];
    let inv_concave_bits = [
        INVERSE_CONCAVE_EDGE_1,
        INVERSE_CONCAVE_EDGE_2,
        INVERSE_CONCAVE_EDGE_3,
    ];

    let mut flags = 0u8;
    for edge_index in 0..3 {
        let Some((nix, niz, ntri)) = cell_neighbor(surf, ix, iz, tri_in_cell, edge_index) else {
            continue;
        };
        let nb_rising = cell_is_rising(diag, nix, niz);
        let (nb_verts, nb_coords) = cell_triangle_vertices(surf.grid, surf.disp, nix, niz, nb_rising, ntri);
        let nb_normal = (nb_verts[1] - nb_verts[0])
            .cross(nb_verts[2] - nb_verts[0])
            .normalize();

        // Find the vertex of the neighbor triangle that is NOT one of the two shared edge vertices.
        let e0 = coords[edge_index];
        let e1 = coords[(edge_index + 1) % 3];
        let opp_idx = if nb_coords[0] != e0 && nb_coords[0] != e1 {
            0
        } else if nb_coords[1] != e0 && nb_coords[1] != e1 {
            1
        } else {
            2
        };
        let opp = nb_verts[opp_idx];

        let separation = normal.dot(opp) - offset;
        let cos_angle = normal.dot(nb_normal);
        if separation > 0.0 || cos_angle > COS_5_DEG {
            flags |= concave_bits[edge_index];
        }
        if separation < 0.0 || cos_angle > COS_5_DEG {
            flags |= inv_concave_bits[edge_index];
        }
    }
    flags
}

/// Collect all non-hole triangles incident to world-ordered lattice vertex `(vx, vz)`.
/// Returns `(count, [(tri_id, local_vertex_idx); 8])`.
fn grid_vertex_fan(surf: HeightSurface<'_>, vx: usize, vz: usize) -> (usize, [(u32, usize); 8]) {
    let grid = surf.grid;
    let cell_cols = grid.cols() - 1;
    let cell_rows = grid.rows() - 1;
    let diag = grid_diagonal(grid);

    let mut out = [(0u32, 0usize); 8];
    let mut count = 0usize;

    let offsets: [(isize, isize); 4] = [(0, 0), (-1, 0), (0, -1), (-1, -1)];
    for (dx, dz) in offsets {
        let cx = vx as isize + dx;
        let cz = vz as isize + dz;
        if cx < 0 || cz < 0 || (cx as usize) >= cell_cols || (cz as usize) >= cell_rows {
            continue;
        }
        let (ix, iz) = (cx as usize, cz as usize);
        if cell_is_hole(surf, ix, iz) {
            continue;
        }
        let rising = cell_is_rising(diag, ix, iz);
        let cell_index = iz * cell_cols + ix;
        for tri_in_cell in 0..2 {
            let (_, coords) = cell_triangle_vertices(grid, None, ix, iz, rising, tri_in_cell);
            for (k, &c) in coords.iter().enumerate() {
                if c == (vx, vz) {
                    out[count] = ((2 * cell_index + tri_in_cell) as u32, k);
                    count += 1;
                    break;
                }
            }
        }
    }
    (count, out)
}

/// Compute `VERTEX_FLAT` / `VERTEX_CONCAVE` flags for world-ordered lattice vertex `(vx, vz)`
/// using Box3D's quantized dihedral angle rule (`height_field.c:b3MarkGridEdge`).
fn grid_vertex_flags(surf: HeightSurface<'_>, vx: usize, vz: usize) -> u8 {
    let cell_cols = surf.grid.cols() - 1;
    let diag = grid_diagonal(surf.grid);
    let (fan_count, fan) = grid_vertex_fan(surf, vx, vz);
    if fan_count == 0 {
        return VERTEX_FLAT;
    }

    let mut vflag = VERTEX_FLAT;
    for &(tri_id, k) in &fan[..fan_count] {
        let cell_index = (tri_id / 2) as usize;
        let tri_in_cell = (tri_id & 1) as usize;
        let iz = cell_index / cell_cols;
        let ix = cell_index - iz * cell_cols;
        let rising = cell_is_rising(diag, ix, iz);
        let (verts, _) = cell_triangle_vertices(surf.grid, surf.disp, ix, iz, rising, tri_in_cell);
        let n1 = (verts[1] - verts[0]).cross(verts[2] - verts[0]).normalize();

        // Check both edges of this triangle incident to vertex `k`: edge `k` (k -> next) and edge
        // `prev` (prev -> k).
        let edge_indices = [k, if k > 0 { k - 1 } else { 2 }];
        for edge_idx in edge_indices {
            let Some((nix, niz, ntri)) = cell_neighbor(surf, ix, iz, tri_in_cell, edge_idx) else {
                // Boundary or hole edge: not flat.
                vflag &= !VERTEX_FLAT;
                continue;
            };
            let nb_rising = cell_is_rising(diag, nix, niz);
            let (nb_verts, _) = cell_triangle_vertices(surf.grid, surf.disp, nix, niz, nb_rising, ntri);
            let n2 = (nb_verts[1] - nb_verts[0])
                .cross(nb_verts[2] - nb_verts[0])
                .normalize();
            let p1 = verts[edge_idx];
            let p2 = verts[(edge_idx + 1) % 3];
            let outward = (p2 - p1).normalize().cross(n1);
            let angle = box3d_atan2(n2.dot(outward), n2.dot(n1));
            let quantized = quantize_edge_angle(angle);
            if quantized != 0 {
                vflag &= !VERTEX_FLAT;
            }
            if quantized < 0 {
                return vflag | VERTEX_CONCAVE;
            }
        }
    }
    vflag
}

/// Core `TriangleSource` operations shared by [`HeightGrid`] and [`HeightField`].
pub(crate) fn height_visit_overlaps(
    surf: HeightSurface<'_>,
    aabb: Aabb,
    visit: &mut dyn FnMut(SourceTriangle) -> bool,
) {
    let grid = surf.grid;
    let cell_materials = surf.cell_materials;
    let f = grid.frame();
    let cell_cols = grid.cols() - 1;
    let cell_rows = grid.rows() - 1;
    let diag = grid_diagonal(grid);

    // Quick reject against XZ extent of the grid.
    let grid_min_x = f.origin[0];
    let grid_min_z = f.origin[1];
    let grid_max_x = f.origin[0] + cell_cols as f32 * f.spacing;
    let grid_max_z = f.origin[1] + cell_rows as f32 * f.spacing;
    if aabb.upper.x < grid_min_x
        || aabb.lower.x > grid_max_x
        || aabb.upper.z < grid_min_z
        || aabb.lower.z > grid_max_z
    {
        return;
    }

    // Pad by one cell on each side so floating-point rounding on cell borders never misses a
    // touching triangle; the exact triangle-AABB test below filters precisely.
    let inv_s = 1.0 / f.spacing;
    let min_col = (((aabb.lower.x - f.origin[0]) * inv_s).floor() as isize)
        .saturating_sub(1)
        .max(0) as usize;
    let max_col = (((aabb.upper.x - f.origin[0]) * inv_s).floor() as isize)
        .saturating_add(1)
        .clamp(0, (cell_cols - 1) as isize) as usize;
    let min_row = (((aabb.lower.z - f.origin[1]) * inv_s).floor() as isize)
        .saturating_sub(1)
        .max(0) as usize;
    let max_row = (((aabb.upper.z - f.origin[1]) * inv_s).floor() as isize)
        .saturating_add(1)
        .clamp(0, (cell_rows - 1) as isize) as usize;

    let box_center = box_center(aabb);
    let box_extent = aabb.upper - box_center;

    // Outer loop on rows (iz), inner loop on columns (ix) for strictly ascending cell index.
    for iz in min_row..=max_row {
        let z0 = f.origin[1] + iz as f32 * f.spacing;
        let z1 = f.origin[1] + (iz + 1) as f32 * f.spacing;
        if aabb.lower.z - z1 > 0.0 || z0 - aabb.upper.z > 0.0 {
            continue;
        }
        for ix in min_col..=max_col {
            let x0 = f.origin[0] + ix as f32 * f.spacing;
            let x1 = f.origin[0] + (ix + 1) as f32 * f.spacing;
            if aabb.lower.x - x1 > 0.0 || x0 - aabb.upper.x > 0.0 {
                continue;
            }
            if cell_is_hole(surf, ix, iz) {
                continue;
            }
            let rising = cell_is_rising(diag, ix, iz);
            let cell_index = iz * cell_cols + ix;
            let material = cell_material(grid, cell_materials, ix, iz);

            for tri_in_cell in 0..2 {
                let (verts, coords) = cell_triangle_vertices(grid, surf.disp, ix, iz, rising, tri_in_cell);
                let tri_min = Vec3::new(
                    min_f(verts[0].x, min_f(verts[1].x, verts[2].x)),
                    min_f(verts[0].y, min_f(verts[1].y, verts[2].y)),
                    min_f(verts[0].z, min_f(verts[1].z, verts[2].z)),
                );
                let tri_max = Vec3::new(
                    max_f(verts[0].x, max_f(verts[1].x, verts[2].x)),
                    max_f(verts[0].y, max_f(verts[1].y, verts[2].y)),
                    max_f(verts[0].z, max_f(verts[1].z, verts[2].z)),
                );
                if test_bounds_overlap(tri_min, tri_max, aabb.lower, aabb.upper)
                    && test_bounds_triangle_overlap(box_center, box_extent, verts[0], verts[1], verts[2])
                {
                    let edge_flags = compute_cell_triangle_flags(surf, ix, iz, tri_in_cell, verts, coords);
                    let tri = SourceTriangle {
                        id: (2 * cell_index + tri_in_cell) as u32,
                        vertices: verts,
                        edge_flags,
                        material,
                    };
                    if !visit(tri) {
                        return;
                    }
                }
            }
        }
    }
}

/// Visits overlapping triangle ids on a height surface without computing edge flags or materials.
pub(crate) fn height_visit_overlap_ids(
    surf: HeightSurface<'_>,
    aabb: Aabb,
    visit: &mut dyn FnMut(u32) -> bool,
) {
    let grid = surf.grid;
    let f = grid.frame();
    let cell_cols = grid.cols() - 1;
    let cell_rows = grid.rows() - 1;
    let diag = grid_diagonal(grid);

    let grid_min_x = f.origin[0];
    let grid_min_z = f.origin[1];
    let grid_max_x = f.origin[0] + cell_cols as f32 * f.spacing;
    let grid_max_z = f.origin[1] + cell_rows as f32 * f.spacing;
    if aabb.upper.x < grid_min_x
        || aabb.lower.x > grid_max_x
        || aabb.upper.z < grid_min_z
        || aabb.lower.z > grid_max_z
    {
        return;
    }

    let inv_s = 1.0 / f.spacing;
    let min_col = (((aabb.lower.x - f.origin[0]) * inv_s).floor() as isize)
        .saturating_sub(1)
        .max(0) as usize;
    let max_col = (((aabb.upper.x - f.origin[0]) * inv_s).floor() as isize)
        .saturating_add(1)
        .clamp(0, (cell_cols - 1) as isize) as usize;
    let min_row = (((aabb.lower.z - f.origin[1]) * inv_s).floor() as isize)
        .saturating_sub(1)
        .max(0) as usize;
    let max_row = (((aabb.upper.z - f.origin[1]) * inv_s).floor() as isize)
        .saturating_add(1)
        .clamp(0, (cell_rows - 1) as isize) as usize;

    let box_center = box_center(aabb);
    let box_extent = aabb.upper - box_center;

    for iz in min_row..=max_row {
        let z0 = f.origin[1] + iz as f32 * f.spacing;
        let z1 = f.origin[1] + (iz + 1) as f32 * f.spacing;
        if aabb.lower.z - z1 > 0.0 || z0 - aabb.upper.z > 0.0 {
            continue;
        }
        for ix in min_col..=max_col {
            let x0 = f.origin[0] + ix as f32 * f.spacing;
            let x1 = f.origin[0] + (ix + 1) as f32 * f.spacing;
            if aabb.lower.x - x1 > 0.0 || x0 - aabb.upper.x > 0.0 {
                continue;
            }
            if cell_is_hole(surf, ix, iz) {
                continue;
            }
            let rising = cell_is_rising(diag, ix, iz);
            let cell_index = iz * cell_cols + ix;

            for tri_in_cell in 0..2 {
                let (verts, _) = cell_triangle_vertices(grid, surf.disp, ix, iz, rising, tri_in_cell);
                let tri_min = Vec3::new(
                    min_f(verts[0].x, min_f(verts[1].x, verts[2].x)),
                    min_f(verts[0].y, min_f(verts[1].y, verts[2].y)),
                    min_f(verts[0].z, min_f(verts[1].z, verts[2].z)),
                );
                let tri_max = Vec3::new(
                    max_f(verts[0].x, max_f(verts[1].x, verts[2].x)),
                    max_f(verts[0].y, max_f(verts[1].y, verts[2].y)),
                    max_f(verts[0].z, max_f(verts[1].z, verts[2].z)),
                );
                if test_bounds_overlap(tri_min, tri_max, aabb.lower, aabb.upper)
                    && test_bounds_triangle_overlap(box_center, box_extent, verts[0], verts[1], verts[2])
                    && !visit((2 * cell_index + tri_in_cell) as u32)
                {
                    return;
                }
            }
        }
    }
}

/// Returns only the vertices of triangle `id` on a height surface, skipping edge flags and material.
pub(crate) fn height_triangle_vertices_by_id(surf: HeightSurface<'_>, id: u32) -> Option<[Vec3; 3]> {
    let grid = surf.grid;
    let cell_cols = grid.cols() - 1;
    let cell_rows = grid.rows() - 1;
    let tri_count = 2 * cell_cols * cell_rows;
    let idx = id as usize;
    if idx >= tri_count {
        return None;
    }
    let cell_index = idx / 2;
    let tri_in_cell = idx & 1;
    let iz = cell_index / cell_cols;
    let ix = cell_index - iz * cell_cols;
    if cell_is_hole(surf, ix, iz) {
        return None;
    }
    let rising = cell_is_rising(grid_diagonal(grid), ix, iz);
    let (verts, _) = cell_triangle_vertices(grid, surf.disp, ix, iz, rising, tri_in_cell);
    Some(verts)
}

pub(crate) fn height_triangle_by_id(surf: HeightSurface<'_>, id: u32) -> Option<SourceTriangle> {
    let grid = surf.grid;
    let cell_materials = surf.cell_materials;
    let cell_cols = grid.cols() - 1;
    let cell_rows = grid.rows() - 1;
    let tri_count = 2 * cell_cols * cell_rows;
    let idx = id as usize;
    if idx >= tri_count {
        return None;
    }
    let cell_index = idx / 2;
    let tri_in_cell = idx & 1;
    let iz = cell_index / cell_cols;
    let ix = cell_index - iz * cell_cols;
    if cell_is_hole(surf, ix, iz) {
        return None;
    }
    let rising = cell_is_rising(grid_diagonal(grid), ix, iz);
    let (verts, coords) = cell_triangle_vertices(grid, surf.disp, ix, iz, rising, tri_in_cell);
    let edge_flags = compute_cell_triangle_flags(surf, ix, iz, tri_in_cell, verts, coords);
    Some(SourceTriangle {
        id,
        vertices: verts,
        edge_flags,
        material: cell_material(grid, cell_materials, ix, iz),
    })
}

pub(crate) fn height_neighbor_normal(surf: HeightSurface<'_>, id: u32, edge_index: usize) -> Option<Vec3> {
    if edge_index >= 3 {
        return None;
    }
    let grid = surf.grid;
    let cell_cols = grid.cols() - 1;
    let cell_rows = grid.rows() - 1;
    let idx = id as usize;
    if idx >= 2 * cell_cols * cell_rows {
        return None;
    }
    let cell_index = idx / 2;
    let tri_in_cell = idx & 1;
    let iz = cell_index / cell_cols;
    let ix = cell_index - iz * cell_cols;
    if cell_is_hole(surf, ix, iz) {
        return None;
    }
    let (nix, niz, ntri) = cell_neighbor(surf, ix, iz, tri_in_cell, edge_index)?;
    let nb_rising = cell_is_rising(grid_diagonal(grid), nix, niz);
    let (nb_verts, _) = cell_triangle_vertices(grid, surf.disp, nix, niz, nb_rising, ntri);
    Some(
        (nb_verts[1] - nb_verts[0])
            .cross(nb_verts[2] - nb_verts[0])
            .normalize(),
    )
}

pub(crate) fn height_is_convex_vertex(surf: HeightSurface<'_>, id: u32, vertex_index: usize) -> bool {
    if vertex_index >= 3 {
        return false;
    }
    let grid = surf.grid;
    let cell_cols = grid.cols() - 1;
    let cell_rows = grid.rows() - 1;
    let idx = id as usize;
    if idx >= 2 * cell_cols * cell_rows {
        return false;
    }
    let cell_index = idx / 2;
    let tri_in_cell = idx & 1;
    let iz = cell_index / cell_cols;
    let ix = cell_index - iz * cell_cols;
    if cell_is_hole(surf, ix, iz) {
        return false;
    }
    let rising = cell_is_rising(grid_diagonal(grid), ix, iz);
    let (_, coords) = cell_triangle_vertices(grid, None, ix, iz, rising, tri_in_cell);
    let (vx, vz) = coords[vertex_index];
    let vflag = grid_vertex_flags(surf, vx, vz);
    (vflag & (VERTEX_FLAT | VERTEX_CONCAVE)) == 0
}

pub(crate) fn height_is_in_vertex_cone(
    surf: HeightSurface<'_>,
    id: u32,
    vertex_index: usize,
    local_normal: Vec3,
    tolerance: f32,
) -> bool {
    if vertex_index >= 3 {
        return false;
    }
    let grid = surf.grid;
    let cell_cols = grid.cols() - 1;
    let cell_rows = grid.rows() - 1;
    let idx = id as usize;
    if idx >= 2 * cell_cols * cell_rows {
        return false;
    }
    let cell_index = idx / 2;
    let tri_in_cell = idx & 1;
    let iz = cell_index / cell_cols;
    let ix = cell_index - iz * cell_cols;
    if cell_is_hole(surf, ix, iz) {
        return false;
    }
    let diag = grid_diagonal(grid);
    let rising = cell_is_rising(diag, ix, iz);
    let (_, coords) = cell_triangle_vertices(grid, None, ix, iz, rising, tri_in_cell);
    let (vx, vz) = coords[vertex_index];

    let tol_sq = tolerance * tolerance;
    let (fan_count, fan) = grid_vertex_fan(surf, vx, vz);
    for &(fan_id, k) in &fan[..fan_count] {
        let f_cell = (fan_id / 2) as usize;
        let f_tri = (fan_id & 1) as usize;
        let f_iz = f_cell / cell_cols;
        let f_ix = f_cell - f_iz * cell_cols;
        let f_rising = cell_is_rising(diag, f_ix, f_iz);
        let (f_verts, _) = cell_triangle_vertices(grid, surf.disp, f_ix, f_iz, f_rising, f_tri);

        let next = if k < 2 { k + 1 } else { 0 };
        let prev = if k > 0 { k - 1 } else { 2 };
        let edges = [f_verts[next] - f_verts[k], f_verts[prev] - f_verts[k]];
        let edge_indices = [k, prev];

        for j in 0..2 {
            let lean = local_normal.dot(edges[j]);
            if lean.is_nan()
                || tol_sq.is_nan()
                || (lean > 0.0 && lean * lean > tol_sq * edges[j].length_squared())
            {
                return false;
            }
            if cell_neighbor(surf, f_ix, f_iz, f_tri, edge_indices[j]).is_none() {
                // Cliff at boundary or hole.
                let fan_normal = (f_verts[1] - f_verts[0])
                    .cross(f_verts[2] - f_verts[0])
                    .normalize();
                let dot = local_normal.dot(fan_normal);
                if dot.is_nan() || tolerance.is_nan() || dot < -tolerance {
                    return false;
                }
            }
        }
    }
    true
}

pub(crate) fn height_bounds(surf: HeightSurface<'_>) -> Aabb {
    let grid = surf.grid;
    let f = grid.frame();
    let cell_cols = grid.cols() - 1;
    let cell_rows = grid.rows() - 1;
    let mut lo_y = FLT_MAX;
    let mut hi_y = -FLT_MAX;
    for iz in 0..cell_rows {
        for ix in 0..cell_cols {
            if cell_is_hole(surf, ix, iz) {
                continue;
            }
            for (wc, wr) in [(ix, iz), (ix + 1, iz), (ix, iz + 1), (ix + 1, iz + 1)] {
                let y = grid_vertex_pos(grid, surf.disp, wc, wr).y;
                lo_y = det_min(lo_y, y);
                hi_y = det_max(hi_y, y);
            }
        }
    }
    if lo_y > hi_y {
        lo_y = 0.0;
        hi_y = 0.0;
    }
    Aabb {
        lower: Vec3::new(f.origin[0], lo_y, f.origin[1]),
        upper: Vec3::new(
            f.origin[0] + cell_cols as f32 * f.spacing,
            hi_y,
            f.origin[1] + cell_rows as f32 * f.spacing,
        ),
    }
}

/// Find the triangle of `grid` directly under world `(x, z)` and evaluate its plane height using
/// the grid's own [`HeightInterp`] diagonal, tie and evaluation-form rules.
///
/// Returns `None` if the cell under `(x, z)` is a hole, either coordinate is nonfinite, or the grid
/// has a wrap/custom edge rule. When `grid` uses [`HeightInterp::TwoTriangle`], the returned height
/// matches [`HeightGrid::base_height`] bit for bit inside the grid domain. Outside coordinates select
/// the nearest grid edge; this query does not extend collision geometry beyond that edge.
#[must_use]
pub fn height_triangle_under(
    grid: &HeightGrid,
    cell_materials: &[u8],
    x: f32,
    z: f32,
) -> Option<(SourceTriangle, f32)> {
    if !collision_grid_supported(grid) {
        return None;
    }
    height_triangle_under_surf(
        HeightSurface {
            hole_policy: None,
            grid,
            disp: None,
            cell_materials,
        },
        x,
        z,
    )
}

fn height_triangle_under_surf(surf: HeightSurface<'_>, x: f32, z: f32) -> Option<(SourceTriangle, f32)> {
    // A NaN coordinate would pass both clamp comparisons and select cell 0.
    if !x.is_finite() || !z.is_finite() {
        return None;
    }
    let grid = surf.grid;
    let f = grid.frame();
    let max_x = grid.cols() - 1;
    let max_z = grid.rows() - 1;

    let clamp_coord = |k: f32, max: usize| {
        let mut c = k;
        if c < 0.0 {
            c = 0.0;
        }
        if c > max as f32 {
            c = max as f32;
        }
        let i = (c as usize).min(max - 1);
        (i, c - i as f32)
    };
    let (ix, u) = clamp_coord((x - f.origin[0]) / f.spacing, max_x);
    let (iz, v) = clamp_coord((z - f.origin[1]) / f.spacing, max_z);
    if cell_is_hole(surf, ix, iz) {
        return None;
    }

    let (diag, tie, form) = match grid.interp() {
        HeightInterp::TwoTriangle { diagonal, tie, form } => (diagonal, tie, form),
        HeightInterp::Bilinear | HeightInterp::BilinearDiff | HeightInterp::Custom(_) => (
            Diagonal::Rising,
            crate::geom::height::DiagonalTie::First,
            TriangleForm::Barycentric,
        ),
    };
    let rising = cell_is_rising(diag, ix, iz);
    let is_first = |a: f32, b: f32| match tie {
        crate::geom::height::DiagonalTie::First => a <= b,
        crate::geom::height::DiagonalTie::Second => a < b,
    };
    let tri_in_cell = if rising {
        usize::from(!is_first(v, u))
    } else {
        usize::from(!is_first(u + v, 1.0))
    };

    let cell_index = iz * max_x + ix;
    let id = (2 * cell_index + tri_in_cell) as u32;
    let tri = height_triangle_by_id(surf, id)?;
    let h = eval_source_triangle_height(tri, rising, tri_in_cell, u, v, form);
    Some((tri, h))
}

/// Evaluate the height of a height-grid [`SourceTriangle`] at cell fraction `(u, v)` using the
/// exact operation order of [`TriangleForm`].
#[must_use]
pub fn eval_source_triangle_height(
    tri: SourceTriangle,
    rising: bool,
    tri_in_cell: usize,
    u: f32,
    v: f32,
    form: TriangleForm,
) -> f32 {
    let [v0, v1, v2] = tri.vertices;
    // Recall vertex order:
    // (rising, 0):  v0=h10, v1=h00, v2=h11
    // (rising, 1):  v0=h01, v1=h11, v2=h00
    // (falling, 0): v0=h00, v1=h01, v2=h10
    // (falling, 1): v0=h11, v1=h10, v2=h01
    match (rising, tri_in_cell, form) {
        (true, 0, TriangleForm::Barycentric) => v1.y * (1.0 - u) + v0.y * (u - v) + v2.y * v,
        (true, 0, TriangleForm::Corner) => {
            let du = v0.y - v1.y;
            let dv = v2.y - v0.y;
            (v0.y + du * (u - 1.0)) + dv * v
        }
        (true, 0, TriangleForm::Origin) => {
            let du = v0.y - v1.y;
            let dv = v2.y - v0.y;
            (v1.y + u * du) + v * dv
        }
        (true, _, TriangleForm::Barycentric) => v2.y * (1.0 - v) + v0.y * (v - u) + v1.y * u,
        (true, _, TriangleForm::Corner) => {
            let du = v1.y - v0.y;
            let dv = v0.y - v2.y;
            (v0.y + du * u) + dv * (v - 1.0)
        }
        (true, _, TriangleForm::Origin) => {
            let du = v1.y - v0.y;
            let dv = v0.y - v2.y;
            (v2.y + u * du) + v * dv
        }
        (false, 0, TriangleForm::Barycentric) => v0.y * ((1.0 - u) - v) + v2.y * u + v1.y * v,
        (false, 0, TriangleForm::Corner) => {
            let du = v2.y - v0.y;
            let dv = v1.y - v0.y;
            (v0.y + du * u) + dv * v
        }
        (false, 0, TriangleForm::Origin) => {
            let du = v2.y - v0.y;
            let dv = v1.y - v0.y;
            (v0.y + u * du) + v * dv
        }
        (false, _, TriangleForm::Barycentric) => v0.y * ((u + v) - 1.0) + v1.y * (1.0 - v) + v2.y * (1.0 - u),
        (false, _, TriangleForm::Corner | TriangleForm::Origin) => {
            let du = v0.y - v2.y;
            let dv = v0.y - v1.y;
            (v0.y + du * (u - 1.0)) + dv * (v - 1.0)
        }
    }
}

/// Grids with a wrap or custom edge rule expose no triangles; use [`HeightField::from_grid`] for
/// explicit fallible admission into collision.
impl TriangleSource for HeightGrid {
    fn visit_overlaps(&self, aabb: Aabb, visit: &mut dyn FnMut(SourceTriangle) -> bool) {
        if !collision_grid_supported(self) {
            return;
        }
        height_visit_overlaps(
            HeightSurface {
                hole_policy: None,
                grid: self,
                disp: None,
                cell_materials: &[],
            },
            aabb,
            visit,
        );
    }

    fn visit_overlap_ids(&self, aabb: Aabb, visit: &mut dyn FnMut(u32) -> bool) {
        if !collision_grid_supported(self) {
            return;
        }
        height_visit_overlap_ids(
            HeightSurface {
                hole_policy: None,
                grid: self,
                disp: None,
                cell_materials: &[],
            },
            aabb,
            visit,
        );
    }

    fn triangle_by_id(&self, id: u32) -> Option<SourceTriangle> {
        if !collision_grid_supported(self) {
            return None;
        }
        height_triangle_by_id(
            HeightSurface {
                hole_policy: None,
                grid: self,
                disp: None,
                cell_materials: &[],
            },
            id,
        )
    }

    fn triangle_vertices_by_id(&self, id: u32) -> Option<[Vec3; 3]> {
        if !collision_grid_supported(self) {
            return None;
        }
        height_triangle_vertices_by_id(
            HeightSurface {
                hole_policy: None,
                grid: self,
                disp: None,
                cell_materials: &[],
            },
            id,
        )
    }

    fn bounds(&self) -> Aabb {
        height_bounds(HeightSurface {
            hole_policy: None,
            grid: self,
            disp: None,
            cell_materials: &[],
        })
    }

    fn neighbor_normal(&self, id: u32, edge_index: usize) -> Option<Vec3> {
        if !collision_grid_supported(self) {
            return None;
        }
        height_neighbor_normal(
            HeightSurface {
                hole_policy: None,
                grid: self,
                disp: None,
                cell_materials: &[],
            },
            id,
            edge_index,
        )
    }

    fn is_convex_vertex(&self, id: u32, vertex_index: usize) -> bool {
        if !collision_grid_supported(self) {
            return false;
        }
        height_is_convex_vertex(
            HeightSurface {
                hole_policy: None,
                grid: self,
                disp: None,
                cell_materials: &[],
            },
            id,
            vertex_index,
        )
    }

    fn is_in_vertex_cone(&self, id: u32, vertex_index: usize, local_normal: Vec3, tolerance: f32) -> bool {
        if !collision_grid_supported(self) {
            return false;
        }
        height_is_in_vertex_cone(
            HeightSurface {
                hole_policy: None,
                grid: self,
                disp: None,
                cell_materials: &[],
            },
            id,
            vertex_index,
            local_normal,
            tolerance,
        )
    }
}

/// A collision height field backed directly by Regia's single [`HeightGrid`] storage, plus optional
/// per-cell material indices (`HEIGHT_FIELD_HOLE = 0xFF` skips a cell as a hole) and a persistent
/// [`HeightDeltaField`] displacement hook (integer-mm deltas and analytic waves).
///
/// Because this wraps [`HeightGrid`] directly without duplicating heights, the solver's floor
/// contacts and [`HeightGrid::base_height`] read the same samples and diagonal rule.
#[derive(Clone, Debug, PartialEq)]
pub struct HeightField {
    grid: HeightGrid,
    /// Empty means every cell uses material `0` and only non-finite samples form holes.
    /// When non-empty, length is `(cols - 1) * (rows - 1)` in row-major order.
    cell_materials: Vec<u8>,
    displacement: HeightDeltaField,
    bounds: Aabb,
}

impl HeightField {
    fn surface(&self) -> HeightSurface<'_> {
        HeightSurface {
            hole_policy: None,
            grid: &self.grid,
            disp: (!self.displacement.is_empty()).then_some(&self.displacement),
            cell_materials: &self.cell_materials,
        }
    }

    /// Wrap a [`HeightGrid`] with uniform material `0` and no material-masked holes.
    /// Returns `None` for wrap/custom edge rules, an unrepresentable cell count, or nonfinite bounds.
    #[must_use]
    pub fn from_grid(grid: HeightGrid) -> Option<Self> {
        Self::with_materials(grid, Vec::new())
    }

    /// Wrap a [`HeightGrid`] with per-cell material indices (`(cols - 1) * (rows - 1)` entries,
    /// row-major; [`HEIGHT_FIELD_HOLE`] marks a hole). Returns `None` if `cell_materials` is
    /// non-empty and its length does not match the cell count, or the surface is unsupported.
    /// Only clamp or outside-rejection edge rules are representable; collision stays inside the
    /// lattice when grid queries clamp outside it.
    #[must_use]
    pub fn with_materials(grid: HeightGrid, cell_materials: Vec<u8>) -> Option<Self> {
        if !collision_grid_supported(&grid) {
            return None;
        }
        let expected = (grid.cols() - 1).checked_mul(grid.rows() - 1)?;
        if !cell_materials.is_empty() && cell_materials.len() != expected {
            return None;
        }
        let displacement = HeightDeltaField::new(grid.cols(), grid.rows());
        let bounds = height_bounds(HeightSurface {
            hole_policy: None,
            grid: &grid,
            disp: None,
            cell_materials: &cell_materials,
        });
        let field = Self {
            grid,
            cell_materials,
            displacement,
            bounds,
        };
        field.is_valid().then_some(field)
    }

    /// Set the tick rate (`tick_hz`) used by analytic [`crate::field::DisplacementWave`]s attached
    /// to this height field.
    #[must_use]
    pub fn with_displacement_tick_hz(mut self, tick_hz: u32) -> Self {
        self.displacement = self.displacement.with_tick_hz(tick_hz);
        self
    }

    /// The underlying [`HeightGrid`].
    #[must_use]
    pub fn grid(&self) -> &HeightGrid {
        &self.grid
    }

    /// Optional per-cell material indices (empty means all `0`).
    #[must_use]
    pub fn cell_materials(&self) -> &[u8] {
        &self.cell_materials
    }

    /// The attached integer-mm / analytic-wave displacement field.
    #[must_use]
    pub fn displacement(&self) -> &HeightDeltaField {
        &self.displacement
    }

    /// Whether every bound is finite and the grid has at least one cell.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        collision_grid_supported(&self.grid)
            && self.grid.cols() >= 2
            && self.grid.rows() >= 2
            && self.bounds.lower.is_finite()
            && self.bounds.upper.is_finite()
            && (self.cell_materials.is_empty()
                || self.cell_materials.len() == (self.grid.cols() - 1) * (self.grid.rows() - 1))
    }

    /// Find the triangle directly under `(x, z)` and its displaced plane height.
    #[must_use]
    pub fn triangle_under(&self, x: f32, z: f32) -> Option<(SourceTriangle, f32)> {
        height_triangle_under_surf(self.surface(), x, z)
    }

    /// Evaluate the displaced collision surface height under `(x, z)`, or `None` over a hole.
    #[must_use]
    pub fn height_at(&self, x: f32, z: f32) -> Option<f32> {
        self.triangle_under(x, z).map(|(_, h)| h)
    }

    /// Local-space wake AABB covering `dirty` cells over their pre- and post-edit Y span.
    fn wake_aabb_for_dirty(
        &self,
        dirty: &[DirtyCell],
        y_shift_pad: (f32, f32),
        prev_wave_tick: Option<u64>,
    ) -> Option<Aabb> {
        if dirty.is_empty() {
            return None;
        }
        let f = self.grid.frame();
        let disp = (!self.displacement.is_empty()).then_some(&self.displacement);
        let mut lo_x = FLT_MAX;
        let mut hi_x = -FLT_MAX;
        let mut lo_z = FLT_MAX;
        let mut hi_z = -FLT_MAX;
        let mut lo_y = FLT_MAX;
        let mut hi_y = -FLT_MAX;
        for cell in dirty {
            let ix = cell.col as usize;
            let iz = cell.row as usize;
            let x0 = f.origin[0] + ix as f32 * f.spacing;
            let x1 = f.origin[0] + (ix + 1) as f32 * f.spacing;
            let z0 = f.origin[1] + iz as f32 * f.spacing;
            let z1 = f.origin[1] + (iz + 1) as f32 * f.spacing;
            lo_x = det_min(lo_x, x0);
            hi_x = det_max(hi_x, x1);
            lo_z = det_min(lo_z, z0);
            hi_z = det_max(hi_z, z1);
            for (wc, wr) in [(ix, iz), (ix + 1, iz), (ix, iz + 1), (ix + 1, iz + 1)] {
                let pos = grid_vertex_pos(&self.grid, disp, wc, wr);
                lo_y = det_min(lo_y, pos.y);
                hi_y = det_max(hi_y, pos.y);
                if let Some(prev_tick) = prev_wave_tick {
                    let stored_c = stored_col(&self.grid, wc);
                    let y_prev = self.grid.sample(stored_c, wr)
                        + self.displacement.delta_m(wc, wr)
                        + self
                            .displacement
                            .wave_displacement_at_tick(pos.x, pos.z, prev_tick);
                    lo_y = det_min(lo_y, y_prev);
                    hi_y = det_max(hi_y, y_prev);
                }
            }
        }
        lo_y += det_min(0.0, y_shift_pad.0);
        hi_y += det_max(0.0, y_shift_pad.1);
        Some(Aabb {
            lower: Vec3::new(lo_x, lo_y, lo_z),
            upper: Vec3::new(hi_x, hi_y, hi_z),
        })
    }

    /// Apply a deterministic [`HeightDeltaEdit`] (crater, raise, vertex delta, or quake wave),
    /// refresh bounds, and return the strictly ascending dirty-cell list and local wake AABB.
    pub fn apply_displacement_edit(&mut self, edit: &HeightDeltaEdit) -> (Vec<DirtyCell>, Option<Aabb>) {
        let (dirty, shift_pad) = self.displacement.apply_edit_with_shift(&self.grid, edit);
        if !dirty.is_empty() {
            self.bounds = height_bounds(self.surface());
        }
        let wake = self.wake_aabb_for_dirty(&dirty, shift_pad, None);
        (dirty, wake)
    }

    /// Apply a custom integer-mm [`HeightDeltaHook`], refresh bounds, and return the strictly
    /// ascending dirty-cell list and local wake AABB.
    pub fn apply_displacement_hook(&mut self, hook: &dyn HeightDeltaHook) -> (Vec<DirtyCell>, Option<Aabb>) {
        let (dirty, shift_pad) = self.displacement.apply_hook_with_shift(&self.grid, hook);
        if !dirty.is_empty() {
            self.bounds = height_bounds(self.surface());
        }
        let wake = self.wake_aabb_for_dirty(&dirty, shift_pad, None);
        (dirty, wake)
    }

    /// Advance attached analytic waves to `new_tick`, refresh bounds if any cell moved, and return
    /// the strictly ascending dirty-cell list and local wake AABB.
    pub fn advance_displacement_tick(&mut self, new_tick: u64) -> (Vec<DirtyCell>, Option<Aabb>) {
        if !self.displacement.has_waves() {
            return (Vec::new(), None);
        }
        let prev_tick = self.displacement.tick();
        let dirty = self.displacement.advance_tick(&self.grid, new_tick);
        if !dirty.is_empty() {
            self.bounds = height_bounds(self.surface());
        }
        let wake = self.wake_aabb_for_dirty(&dirty, (0.0, 0.0), Some(prev_tick));
        (dirty, wake)
    }

    /// Patch a world-ordered sample rectangle `[col_start, col_start + width) × [row_start,
    /// row_start + height)` directly in integer millimeters (ADR-16495), updating only the
    /// affected peak tiles and widening the collider's vertical AABB in `O(width * height)`.
    ///
    /// `heights_mm` is row-major (`row * width + col`) in millimeters. Returns the strictly
    /// ascending [`DirtyCell`] list and local wake [`Aabb`] covering the pre- and post-edit
    /// elevations of every touched cell. Out-of-bounds rectangles, length mismatches, or grids
    /// with a zero/non-finite `height_scale` leave the field untouched and return empty results.
    pub fn patch_heights_mm(
        &mut self,
        col_start: u32,
        row_start: u32,
        width: u32,
        height: u32,
        heights_mm: &[i32],
    ) -> (Vec<DirtyCell>, Option<Aabb>) {
        let cols = self.grid.cols();
        let rows = self.grid.rows();
        let scale = self.grid.frame().height_scale;
        if width == 0
            || height == 0
            || !scale.is_usable()
            || heights_mm.len() != width as usize * height as usize
        {
            return (Vec::new(), None);
        }
        let c0 = col_start as usize;
        let r0 = row_start as usize;
        let c1 = c0.saturating_add(width as usize);
        let r1 = r0.saturating_add(height as usize);
        if c1 > cols || r1 > rows || cols < 2 || rows < 2 {
            return (Vec::new(), None);
        }
        let mirror_x = self.grid.frame().mirror_x;
        // With displacement or grid patches the surface is not at the stored samples.
        let layered = !self.displacement.is_empty() || !self.grid.patches().is_empty();
        let mut lo_y = FLT_MAX;
        let mut hi_y = -FLT_MAX;
        let mut s_c0 = cols;
        let mut s_c1 = 0usize;
        for dr in 0..height as usize {
            let wr = r0 + dr;
            for dc in 0..width as usize {
                let wc = c0 + dc;
                let sc = if mirror_x { cols - 1 - wc } else { wc };
                s_c0 = s_c0.min(sc);
                s_c1 = s_c1.max(sc + 1);
                let mut old_y = self.grid.sample(sc, wr);
                let mut new_y = crate::debris::fixed::mm_to_m(heights_mm[dr * width as usize + dc]);
                if layered {
                    old_y = grid_vertex_pos(&self.grid, Some(&self.displacement), wc, wr).y;
                }
                self.grid.set_raw_sample(sc, wr, scale.invert(new_y));
                if layered {
                    new_y = grid_vertex_pos(&self.grid, Some(&self.displacement), wc, wr).y;
                }
                lo_y = det_min(lo_y, det_min(old_y, new_y));
                hi_y = det_max(hi_y, det_max(old_y, new_y));
                self.bounds.lower.y = det_min(self.bounds.lower.y, new_y);
                self.bounds.upper.y = det_max(self.bounds.upper.y, new_y);
            }
        }
        self.grid.rebuild_peaks_rect(s_c0, s_c1, r0, r1);
        let cell_c0 = c0.saturating_sub(1);
        let cell_c1 = (c1 - 1).min(cols - 2);
        let cell_r0 = r0.saturating_sub(1);
        let cell_r1 = (r1 - 1).min(rows - 2);
        let mut dirty = Vec::with_capacity((cell_c1 - cell_c0 + 1) * (cell_r1 - cell_r0 + 1));
        for row in cell_r0..=cell_r1 {
            for col in cell_c0..=cell_c1 {
                dirty.push(DirtyCell {
                    col: col as u32,
                    row: row as u32,
                });
            }
        }
        let f = self.grid.frame();
        let wake = Aabb {
            lower: Vec3::new(
                f.origin[0] + cell_c0 as f32 * f.spacing,
                lo_y,
                f.origin[1] + cell_r0 as f32 * f.spacing,
            ),
            upper: Vec3::new(
                f.origin[0] + (cell_c1 + 1) as f32 * f.spacing,
                hi_y,
                f.origin[1] + (cell_r1 + 1) as f32 * f.spacing,
            ),
        };
        (dirty, Some(wake))
    }
}

impl TriangleSource for HeightField {
    fn visit_overlaps(&self, aabb: Aabb, visit: &mut dyn FnMut(SourceTriangle) -> bool) {
        height_visit_overlaps(self.surface(), aabb, visit);
    }

    fn visit_overlap_ids(&self, aabb: Aabb, visit: &mut dyn FnMut(u32) -> bool) {
        height_visit_overlap_ids(self.surface(), aabb, visit);
    }

    fn triangle_by_id(&self, id: u32) -> Option<SourceTriangle> {
        height_triangle_by_id(self.surface(), id)
    }

    fn triangle_vertices_by_id(&self, id: u32) -> Option<[Vec3; 3]> {
        height_triangle_vertices_by_id(self.surface(), id)
    }

    fn bounds(&self) -> Aabb {
        self.bounds
    }

    fn neighbor_normal(&self, id: u32, edge_index: usize) -> Option<Vec3> {
        height_neighbor_normal(self.surface(), id, edge_index)
    }

    fn is_convex_vertex(&self, id: u32, vertex_index: usize) -> bool {
        height_is_convex_vertex(self.surface(), id, vertex_index)
    }

    fn is_in_vertex_cone(&self, id: u32, vertex_index: usize, local_normal: Vec3, tolerance: f32) -> bool {
        height_is_in_vertex_cone(self.surface(), id, vertex_index, local_normal, tolerance)
    }
}

impl StateHash for HeightField {
    fn hash_into(&self, mix: &mut Mix) {
        self.grid.hash_into(mix);
        self.cell_materials.hash_into(mix);
        self.displacement.hash_into(mix);
    }
}

impl HeightField {
    /// Decode a v3 [`HeightField`] body, resolving any custom interpolation, edge-rule or
    /// patch-rule hook through `resolver` (ADR-15910).
    pub fn load_with_hooks<R: HeightHookResolver + ?Sized>(
        r: &mut DetReader<'_>,
        resolver: &R,
    ) -> Result<Self, DetStateError> {
        Self::load_body(
            r,
            true,
            |r| load_interp_with_hooks(r, resolver),
            |r| load_edge_rule_with_hooks(r, resolver),
            |r| load_patch_rule_with_hooks(r, resolver),
        )
    }

    fn load_v2(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Self::load_body(r, false, load_interp_v2, load_edge_rule_v2, load_patch_rule_v2)
    }

    fn load_body(
        r: &mut DetReader<'_>,
        extensions: bool,
        read_interp: impl FnOnce(&mut DetReader<'_>) -> Result<HeightInterp, DetStateError>,
        read_edge: impl FnOnce(&mut DetReader<'_>) -> Result<EdgeRule, DetStateError>,
        read_patch: impl FnOnce(&mut DetReader<'_>) -> Result<PatchRule, DetStateError>,
    ) -> Result<Self, DetStateError> {
        let head = load_grid_head(r, extensions)?;
        let interp = read_interp(r)?;
        let pb = PeakBound {
            tile_cells: r.u32()? as usize,
            pad_cells: r.u32()? as usize,
            relative: r.f32()?,
            absolute: r.f32()?,
            margin: head.margin,
            negative_side_scale: head.negative_side_scale,
        };
        let cols = r.u32()? as usize;
        let rows = r.u32()? as usize;
        let count = cols
            .checked_mul(rows)
            .ok_or_else(|| DetStateError::bad_value(format_args!("grid size {cols}x{rows}")))?;
        let mut samples = Vec::with_capacity(count.min(4096));
        for _ in 0..count {
            samples.push(r.f32()?);
        }
        let mat_len = r.length()?;
        let mut cell_materials = Vec::with_capacity(mat_len.min(4096));
        for _ in 0..mat_len {
            cell_materials.push(r.u8()?);
        }
        let edge_rule = read_edge(r)?;
        let mask_len = r.length()?;
        let mut cell_holes = Vec::with_capacity(mask_len.min(4096));
        for _ in 0..mask_len {
            cell_holes.push(r.u8()?);
        }
        let patch_rule = read_patch(r)?;
        let patch_count = r.length()?;
        let mut patches = Vec::with_capacity(patch_count.min(64));
        for _ in 0..patch_count {
            patches.push(HeightPatch::load(r)?);
        }
        let displacement = HeightDeltaField::load(r)?;
        let grid = HeightGrid::new(head.frame, interp, cols, rows, samples)
            .map_err(|e| DetStateError::bad_value(format_args!("height grid: {e}")))?
            .with_peak_bound(pb)
            .with_edge_rule(edge_rule)
            .with_cell_rule(head.cell_rule)
            .with_hole_mask(cell_holes)
            .map_err(|e| DetStateError::bad_value(format_args!("height grid holes: {e}")))?
            .with_patches(patches, patch_rule);
        let expected = (grid.cols() - 1) * (grid.rows() - 1);
        if !cell_materials.is_empty() && cell_materials.len() != expected {
            return Err(DetStateError::bad_value(format_args!(
                "height field material count"
            )));
        }
        let bounds = height_bounds(HeightSurface {
            hole_policy: None,
            grid: &grid,
            disp: (!displacement.is_empty()).then_some(&displacement),
            cell_materials: &cell_materials,
        });
        let field = HeightField {
            grid,
            cell_materials,
            displacement,
            bounds,
        };
        if !field.is_valid() {
            return Err(DetStateError::bad_value(format_args!(
                "height field collision admission"
            )));
        }
        Ok(field)
    }

    /// Restore a framed [`HeightField`] snapshot under [`DetReadLimits::DEFAULT`], resolving any
    /// v3 custom hooks through `resolver` (ADR-15910).
    ///
    /// Also accepts v2 snapshots whose rules are built-in, while rejecting v2 unkeyed custom tags
    /// with [`DetStateError::BadValue`] and versions below [`MIN_HEIGHT_FIELD_SNAPSHOT_VERSION`]
    /// with [`DetStateError::BadVersion`].
    pub fn restore_with_hooks<R: HeightHookResolver + ?Sized>(
        bytes: &[u8],
        resolver: &R,
    ) -> Result<(u64, Self), DetStateError> {
        Self::restore_with_hooks_with_limits(bytes, DetReadLimits::DEFAULT, resolver)
    }

    /// [`HeightField::restore_with_hooks`] with explicit [`DetReadLimits`].
    pub fn restore_with_hooks_with_limits<R: HeightHookResolver + ?Sized>(
        bytes: &[u8],
        limits: DetReadLimits,
        resolver: &R,
    ) -> Result<(u64, Self), DetStateError> {
        let _span = tracing::trace_span!("height_field.restore_with_hooks", len = bytes.len()).entered();
        let (tick, version, mut body) = state::open_frame_upto(
            bytes,
            limits,
            SnapshotKind::State,
            <Self as DetState>::STATE_TAG,
            HEIGHT_FIELD_SNAPSHOT_VERSION,
        )?;
        let field = if version == HEIGHT_FIELD_SNAPSHOT_VERSION {
            Self::load_with_hooks(&mut body, resolver)?
        } else if version >= MIN_HEIGHT_FIELD_SNAPSHOT_VERSION {
            Self::load_v2(&mut body)?
        } else {
            return Err(DetStateError::BadVersion {
                found: version,
                expected: HEIGHT_FIELD_SNAPSHOT_VERSION,
            });
        };
        body.finish()?;
        Ok((tick, field))
    }
}

/// Migrate a framed [`HeightField`] snapshot to [`HEIGHT_FIELD_SNAPSHOT_VERSION`] at the same tick
/// (ADR-15910).
pub fn upgrade_height_field_snapshot(bytes: &[u8]) -> Result<Vec<u8>, DetStateError> {
    upgrade_height_field_snapshot_with_limits(bytes, DetReadLimits::DEFAULT)
}

/// [`upgrade_height_field_snapshot`] with explicit [`DetReadLimits`].
pub fn upgrade_height_field_snapshot_with_limits(
    bytes: &[u8],
    limits: DetReadLimits,
) -> Result<Vec<u8>, DetStateError> {
    let _span = tracing::trace_span!("height_field.upgrade_snapshot", len = bytes.len()).entered();
    let (tick, version, mut body) = state::open_frame_upto(
        bytes,
        limits,
        SnapshotKind::State,
        <HeightField as DetState>::STATE_TAG,
        HEIGHT_FIELD_SNAPSHOT_VERSION,
    )?;
    if version == HEIGHT_FIELD_SNAPSHOT_VERSION {
        return Ok(bytes.to_vec());
    }
    if version < MIN_HEIGHT_FIELD_SNAPSHOT_VERSION {
        return Err(DetStateError::BadVersion {
            found: version,
            expected: HEIGHT_FIELD_SNAPSHOT_VERSION,
        });
    }
    let field = HeightField::load_v2(&mut body)?;
    body.finish()?;
    state::snapshot(&field, tick)
}

impl DetState for HeightField {
    const STATE_TAG: [u8; 8] = *b"phhfield";
    const STATE_VERSION: u32 = HEIGHT_FIELD_SNAPSHOT_VERSION;

    fn save(&self, w: &mut DetWriter) {
        save_grid_head(&self.grid, w);
        save_interp(self.grid.interp(), w);
        let pb = self.grid.peak_bound();
        w.u32(pb.tile_cells as u32);
        w.u32(pb.pad_cells as u32);
        w.f32(pb.relative);
        w.f32(pb.absolute);
        w.u32(self.grid.cols() as u32);
        w.u32(self.grid.rows() as u32);
        for &raw in self.grid.raw_samples() {
            w.f32(raw);
        }
        w.length(self.cell_materials.len());
        w.raw(&self.cell_materials);
        save_edge_rule(self.grid.edge_rule(), w);
        let mask = self.grid.cell_mask();
        w.length(mask.len());
        w.raw(mask);
        save_patch_rule(self.grid.patch_rule(), w);
        w.length(self.grid.patches().len());
        for p in self.grid.patches() {
            p.save(w);
        }
        self.displacement.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Self::load_with_hooks(r, &NoHeightHooks)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::geom::height::GridFrame;
    use crate::geom::mesh::{Mesh, MeshData};
    use crate::geom::terrain::LayeredTerrain;
    use crate::geom::tris::StaticTriSet;
    use std::sync::Arc;

    fn assert_id_and_vertex_parity(source: &dyn TriangleSource, queries: &[Aabb]) {
        for &query in queries {
            let mut full_ids = Vec::new();
            let mut full_verts = Vec::new();
            source.visit_overlaps(query, &mut |tri| {
                full_ids.push(tri.id);
                full_verts.push(tri.vertices);
                true
            });

            let mut fast_ids = Vec::new();
            source.visit_overlap_ids(query, &mut |id| {
                fast_ids.push(id);
                true
            });

            assert_eq!(full_ids, fast_ids, "visit_overlap_ids mismatch for {query:?}");
            for (&id, &expected_verts) in fast_ids.iter().zip(full_verts.iter()) {
                let got = source
                    .triangle_vertices_by_id(id)
                    .expect("valid id must return vertices");
                let full = source
                    .triangle_by_id(id)
                    .expect("valid id must return SourceTriangle");
                assert_eq!(got, full.vertices, "triangle_vertices_by_id mismatch for id {id}");
                for k in 0..3 {
                    assert_eq!(got[k].x.to_bits(), expected_verts[k].x.to_bits());
                    assert_eq!(got[k].y.to_bits(), expected_verts[k].y.to_bits());
                    assert_eq!(got[k].z.to_bits(), expected_verts[k].z.to_bits());
                }
            }

            // Early-stop parity after 2 items.
            if fast_ids.len() > 2 {
                let mut stop_full = Vec::new();
                source.visit_overlaps(query, &mut |tri| {
                    stop_full.push(tri.id);
                    stop_full.len() < 2
                });
                let mut stop_fast = Vec::new();
                source.visit_overlap_ids(query, &mut |id| {
                    stop_fast.push(id);
                    stop_fast.len() < 2
                });
                assert_eq!(stop_full, stop_fast);
            }
        }
        assert!(source.triangle_vertices_by_id(u32::MAX).is_none());
    }

    #[test]
    fn fast_id_and_vertex_queries_match_full_across_sources() {
        let queries = [
            Aabb {
                lower: Vec3::new(-1.5, -1.0, -1.5),
                upper: Vec3::new(1.5, 2.0, 1.5),
            },
            Aabb {
                lower: Vec3::new(0.25, -0.5, 0.25),
                upper: Vec3::new(2.75, 1.5, 2.75),
            },
            Aabb {
                lower: Vec3::new(-50.0, -50.0, -50.0),
                upper: Vec3::new(-40.0, -40.0, -40.0),
            },
        ];

        // Mesh with unit, non-unit, and reflected scales.
        let grid_data = Arc::new(MeshData::create_grid(8, 8, 0.5, 1, true).expect("grid mesh"));
        for scale in [
            Vec3::new(1.0, 1.0, 1.0),
            Vec3::new(2.0, 1.5, 0.5),
            Vec3::new(-1.0, 1.0, 1.0),
        ] {
            let mesh = Mesh::with_scale(Arc::clone(&grid_data), scale).expect("scaled mesh");
            assert_id_and_vertex_parity(&mesh, &queries);
        }

        // HeightGrid, HeightField (with hole), and LayeredTerrain.
        let mut samples = Vec::with_capacity(25);
        for r in 0..5 {
            for c in 0..5 {
                samples.push(0.2 * ((r * 3 + c * 5) % 4) as f32);
            }
        }
        let grid = HeightGrid::new(
            GridFrame::default(),
            HeightInterp::two_triangle(Diagonal::CheckerRising),
            5,
            5,
            samples,
        )
        .expect("height grid");
        assert_id_and_vertex_parity(&grid, &queries);

        let mut mats = vec![0u8; 16];
        mats[5] = HEIGHT_FIELD_HOLE;
        let hf = HeightField::with_materials(grid.clone(), mats).expect("height field");
        assert_id_and_vertex_parity(&hf, &queries);
        assert!(hf.triangle_vertices_by_id(10).is_none());

        let layer_tris = vec![[[0.0, 1.0, 0.0], [0.0, 1.0, 2.0], [2.0, 1.0, 0.0]]];
        let terrain = LayeredTerrain::new(grid, StaticTriSet::new(&layer_tris, &[]).expect("layer tris"));
        assert_id_and_vertex_parity(&terrain, &queries);
    }
}

#[cfg(test)]
mod overlap_range_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::geom::height::{GridFrame, HeightGrid, HeightInterp};

    #[test]
    fn height_field_visit_overlaps_handles_huge_aabb_without_overflow() {
        let grid =
            HeightGrid::new(GridFrame::default(), HeightInterp::Bilinear, 4, 4, vec![0.0; 16]).unwrap();
        let hf = HeightField::from_grid(grid).unwrap();
        let huge = Aabb {
            lower: Vec3::new(-1.0e20, -10.0, -1.0e20),
            upper: Vec3::new(1.0e20, 10.0, 1.0e20),
        };
        let mut count = 0usize;
        hf.visit_overlaps(huge, &mut |_| {
            count += 1;
            true
        });
        assert_eq!(count, 3 * 3 * 2);
    }
}

#[cfg(test)]
mod patched_bounds_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::field::HeightDeltaEdit;
    use crate::geom::height::{GridFrame, HeightGrid, HeightInterp};

    #[test]
    fn patch_heights_mm_updates_bounds_with_active_displacement() {
        let grid =
            HeightGrid::new(GridFrame::default(), HeightInterp::Bilinear, 4, 4, vec![0.0; 16]).unwrap();
        let mut hf = HeightField::from_grid(grid).unwrap();
        hf.apply_displacement_edit(&HeightDeltaEdit::VertexSet(vec![(1, 1, 10_000)]));
        hf.patch_heights_mm(1, 1, 1, 1, &[5_000]);
        let actual_y = hf.height_at(1.0, 1.0).unwrap();
        assert!((actual_y - 15.0).abs() < 1e-4);
        assert!(
            hf.bounds().upper.y >= actual_y,
            "bounds upper.y={} < actual vertex y={actual_y}",
            hf.bounds().upper.y
        );
    }
}
