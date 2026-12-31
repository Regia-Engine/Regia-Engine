// SPDX-License-Identifier: MIT
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit
// c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3), src/mesh_contact.c and b3Perp from
// include/box3d/math_functions.h. SPDX-FileCopyrightText: 2025-2026 Erin Catto.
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
// ADR-14294. Mark: adapt. Ported: b3RefreshCache, b3CullPoints, b3DropInteriorPoints,
// b3KeepDeepestPoint, b3ReduceCluster, b3TestNeighbors, b3ClassifyHullFacePoint,
// b3TestHullFaceNeighbors, b3CollideBoundaryEdge, b3CollideMeshTriangles, and
// b3ComputeMeshManifolds. Named adaptations: all triangle
// queries, vertex cones, and neighbor normals flow through the `TriangleSource` trait so meshes
// and height grids execute identical contact code; the 4-wide SIMD vertex transform + AABB cull
// loop is written as scalar f32 with identical add/mul order; bump-arena arrays use `Vec`.
// Triangle material ids are query metadata; contacts mix body materials (ADR-14372).

//! Mesh and height-field contact generation through [`TriangleSource`].
//!
//! Collides a sphere, capsule, or convex hull against all overlapping triangles of any
//! [`TriangleSource`], filters internal-edge ghost collisions using neighbor normals and vertex
//! cones, clusters co-planar contacts, caps the contact to at most [`MAX_MANIFOLDS`] manifolds and
//! [`MAX_MANIFOLD_POINTS`] points per manifold, and carries warm-start impulses across steps.

use std::cell::RefCell;

use crate::body::Material;
use crate::constants::MAX_AABB_MARGIN;
use crate::contact::sim::{
    ContactCache, ENABLE_SPECULATIVE_POINTS, Manifold, ManifoldPoint, MultiManifolds, mix_friction,
    mix_restitution,
};
use crate::geom::shape::Shape;
use crate::geom::tri_source::TriangleSource;
use crate::hash::{Mix, StateHash};
use crate::narrow::distance::{DistanceInput, ShapeProxy, SimplexCache, shape_distance};
use crate::narrow::hull::{Hull, transform_aabb};
use crate::narrow::manifold::{
    FeatureOwner, FeaturePair, LocalManifold, LocalManifoldPoint, MAX_LOCAL_POINTS, SatCache,
    SeparatingFeature, make_feature_id, make_feature_pair,
};
use crate::narrow::triangle::{
    ClipBuffers, HullTriCache, MESH_CONTACT_DEEP, MESH_CONTACT_HULL_FACE, MESH_CONTACT_SNAPPED,
    TriangleFeature, build_triangle_and_capsule_face_contact,
    build_triangle_and_hull_face_contact_with_plane, collide_triangle_and_capsule,
    collide_triangle_and_hull_with_plane, collide_triangle_and_sphere, make_normal_from_points,
    make_plane_from_points,
};
// det-scan: allow(arch_cfg): scalar fallback triangle-hull imports on non-x86_64/aarch64 targets
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
use crate::narrow::triangle::{
    build_triangle_and_hull_face_contact_scalar4, collide_triangle_and_hull_scalar4,
};
// det-scan: allow(arch_cfg): x86_64 AVX2/SSE2 triangle-hull imports
#[cfg(target_arch = "x86_64")]
use crate::narrow::triangle::{
    build_triangle_and_hull_face_contact_avx2, build_triangle_and_hull_face_contact_sse2,
    collide_triangle_and_hull_avx2, collide_triangle_and_hull_sse2,
};
// det-scan: allow(arch_cfg): aarch64 NEON triangle-hull imports
#[cfg(target_arch = "aarch64")]
use crate::narrow::triangle::{build_triangle_and_hull_face_contact_neon, collide_triangle_and_hull_neon};
use crate::solver::wide::lanes::{MAX_SIMD_WIDTH, SimdWide, Vec3W};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

// det-scan: allow(arch_cfg): scalar fallback import for non-x86_64/aarch64 targets
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
use crate::solver::wide::lanes::ScalarW4;
// det-scan: allow(arch_cfg): platform seam for wide mesh-hull SIMD dispatch on x86_64
#[cfg(target_arch = "x86_64")]
use crate::solver::wide::lanes::is_avx2_available;
// det-scan: allow(arch_cfg): platform seam for wide mesh-hull SIMD dispatch on x86_64
#[cfg(target_arch = "x86_64")]
use crate::solver::wide::lanes::sse2::Sse2W4;
// det-scan: allow(arch_cfg): platform seam for wide mesh-hull SIMD dispatch on aarch64
#[cfg(target_arch = "aarch64")]
use crate::solver::wide::lanes::neon::NeonW4;

use super::vec_math::{
    Aabb, FLT_MAX, FLT_MIN, LINEAR_SLOP, MAX_MANIFOLD_POINTS, MAX_MANIFOLDS, MESH_REST_OFFSET, Matrix3,
    OVERLAP_SLOP, Plane, SPECULATIVE_DISTANCE, Transform, Vec3, abs_f, clamp_f, cross, distance_squared, dot,
    inv_mul_mv, inv_mul_transforms, inv_rotate_vector, invert_transform, length_squared, lerp,
    make_matrix_from_quat, max_f, min_f, mul_add, mul_mv, mul_sub, normalize, rotate_vector, sqrt_f,
};

/// Sentinel index meaning none (`B3_NULL_INDEX`).
const NULL_INDEX: i32 = -1;

/// Neighbor Voronoi angular tolerance (~1.0027 degrees, `B3_NEIGHBOR_TOLERANCE`).
const NEIGHBOR_TOLERANCE: f32 = 0.0175;

/// Tight Voronoi tolerance for coplanar (flat) internal edges where neighbor normals are exact.
/// Prevents speculative GJK normals tilted up to `NEIGHBOR_TOLERANCE` (~1 deg) from leaking across
/// flat internal seams and poisoning co-planar clusters.
const FLAT_EDGE_TOLERANCE: f32 = 1.0e-5;

/// Above this point count, run octagon interior-point culling (`B3_CULL_FILTER_THRESHOLD`).
const CULL_FILTER_THRESHOLD: usize = 64;

/// Above this post-filter count, use linear sweep for the first pair (`B3_CULL_SWEEP_THRESHOLD`).
const CULL_SWEEP_THRESHOLD: usize = 256;

/// Normal cosine threshold for merging triangle manifolds into one cluster.
const CLUSTER_THRESHOLD: f32 = 0.996;

/// Normal cosine threshold for matching old manifolds during warm-start carry-over.
const NORMAL_MATCH_TOLERANCE: f32 = 0.995;

/// Per-triangle GJK/SAT cache entry stored inside [`MeshContactCache`] (`b3TriangleCache`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TriangleCacheEntry {
    /// Triangle identifier in the [`TriangleSource`].
    pub triangle_index: u32,
    /// Warm-start cache (GJK simplex or SAT axis) for this triangle.
    pub cache: ContactCache,
}

/// Persistent triangle-query cache for a mesh or height-field contact (`b3MeshContact`).
#[derive(Clone, Debug, PartialEq)]
pub struct MeshContactCache {
    /// World-space AABB for which `triangle_cache` is valid.
    pub query_bounds: Aabb,
    /// Source pose for which the candidate set was collected; `None` forces a refresh.
    pub query_pose: Option<Transform>,
    /// Cached triangles in the [`TriangleSource`]'s traversal order.
    pub triangle_cache: Vec<TriangleCacheEntry>,
}

impl Default for MeshContactCache {
    fn default() -> Self {
        Self {
            query_bounds: Aabb {
                lower: Vec3::new(FLT_MAX, FLT_MAX, FLT_MAX),
                upper: Vec3::new(-FLT_MAX, -FLT_MAX, -FLT_MAX),
            },
            query_pose: None,
            triangle_cache: Vec::new(),
        }
    }
}

impl MeshContactCache {
    /// Resets the cached query bounds and drops all cached triangle entries.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The state of [`MeshContactCache::default`], keeping the triangle list's capacity.
    pub(crate) fn reset_keeping_capacity(&mut self) {
        let mut triangle_cache = core::mem::take(&mut self.triangle_cache);
        triangle_cache.clear();
        *self = Self {
            triangle_cache,
            ..Self::default()
        };
    }
}

impl StateHash for TriangleCacheEntry {
    fn hash_into(&self, mix: &mut Mix) {
        self.triangle_index.hash_into(mix);
        self.cache.hash_into(mix);
    }
}

impl DetState for TriangleCacheEntry {
    const STATE_TAG: [u8; 8] = *b"phtricch";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.triangle_index);
        self.cache.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            triangle_index: r.u32()?,
            cache: ContactCache::load(r)?,
        })
    }
}

impl StateHash for MeshContactCache {
    fn hash_into(&self, mix: &mut Mix) {
        self.query_bounds.hash_into(mix);
        // The pose decides whether the next step refreshes the candidate set, so it is state.
        self.query_pose.hash_into(mix);
        (self.triangle_cache.len() as u64).hash_into(mix);
        for entry in &self.triangle_cache {
            entry.hash_into(mix);
        }
    }
}

impl DetState for MeshContactCache {
    const STATE_TAG: [u8; 8] = *b"phmshcch";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        w.bool(self.query_pose.is_some());
        if let Some(pose) = self.query_pose {
            pose.p.save(w);
            pose.q.v.save(w);
            w.f32(pose.q.s);
        }
        w.f32(self.query_bounds.lower.x);
        w.f32(self.query_bounds.lower.y);
        w.f32(self.query_bounds.lower.z);
        w.f32(self.query_bounds.upper.x);
        w.f32(self.query_bounds.upper.y);
        w.f32(self.query_bounds.upper.z);
        w.seq(&self.triangle_cache, |w, entry| entry.save(w));
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let query_pose = if r.bool()? {
            let p = Vec3::load(r)?;
            let q = crate::linalg::Quaternion::new(Vec3::load(r)?, r.f32()?);
            Some(Transform { p, q })
        } else {
            None
        };
        let query_bounds = Aabb {
            lower: Vec3::new(r.f32()?, r.f32()?, r.f32()?),
            upper: Vec3::new(r.f32()?, r.f32()?, r.f32()?),
        };
        let triangle_cache = r.seq(TriangleCacheEntry::load)?;
        Ok(Self {
            query_pose,
            query_bounds,
            triangle_cache,
        })
    }
}

/// Compact header for one triangle manifold that survived ghost filtering. Its points live
/// contiguously in [`MeshScratch::accepted_points`] at `point_start..point_start + point_count`,
/// keeping the per-contact working set inside L1 cache instead of striding across 2 KiB slots.
#[derive(Clone, Copy, Debug, Default)]
struct AcceptedTriManifold {
    normal: Vec3,
    triangle_normal: Vec3,
    feature: u8,
    survivor_idx: usize,
    point_start: usize,
    point_count: usize,
}

/// Working storage of one mesh contact. Every field is written before it is read, so what an
/// earlier contact left in it never reaches a result.
#[derive(Default)]
struct MeshScratch {
    /// The refreshed candidate list, before it replaces the cached one.
    entries: Vec<TriangleCacheEntry>,
    /// Candidates that passed the box test: cache index, vertices in frame B, and precomputed
    /// triangle plane (valid for hull contacts).
    survivors: Vec<(usize, [Vec3; 3], Plane)>,
    /// Reusable single local manifold slot for colliding one triangle at a time.
    current_manifold: LocalManifold,
    /// Compact headers of triangle manifolds that survived ghost filtering.
    accepted_manifolds: Vec<AcceptedTriManifold>,
    /// Flat point buffer backing [`MeshScratch::accepted_manifolds`].
    accepted_points: Vec<LocalManifoldPoint>,
    /// Indices into [`MeshScratch::accepted_manifolds`] that remain active after chamfer culling.
    accepted: Vec<usize>,
    /// Cluster of each accepted manifold.
    memberships: Vec<Option<usize>>,
    /// Cluster storage. It only grows; a run uses the prefix `collide_mesh_triangles` returns.
    clusters: Vec<Cluster>,
    /// Minimum separation of each cluster during capped reduction.
    cluster_separations: Vec<f32>,
    /// Selected cluster indices during capped reduction.
    cluster_remap: Vec<Option<usize>>,
    /// Tangent-plane points of the cluster being reduced.
    plane_points: Vec<Point2D>,
    /// Last step's manifolds, for the warm-start match.
    old_manifolds: Vec<Manifold>,
    /// Clip buffers of the triangle-hull tests, held inline so the scratch never allocates them.
    clip: ClipBuffers,
    /// Per-hull SoA geometry and lazy clip/edge cache for hull-mesh narrowphase.
    hull_cache: HullTriCache,
}

thread_local! {
    /// The buffers hold several kilobytes per triangle, so each thread keeps one set for all of its
    /// contacts. A contact borrows the set in place: taking it out would leave a fresh default
    /// behind on every call.
    static MESH_SCRATCH: RefCell<MeshScratch> = RefCell::default();
}

/// 2D vector used for tangent-plane manifold reduction (`b3Vec2`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Vec2 {
    x: f32,
    y: f32,
}

#[inline]
fn sub2(a: Vec2, b: Vec2) -> Vec2 {
    Vec2 {
        x: a.x - b.x,
        y: a.y - b.y,
    }
}

#[inline]
fn dot2(a: Vec2, b: Vec2) -> f32 {
    a.x * b.x + a.y * b.y
}

#[inline]
fn cross2(a: Vec2, b: Vec2) -> f32 {
    a.x * b.y - a.y * b.x
}

#[inline]
fn length2(a: Vec2) -> f32 {
    sqrt_f(a.x * a.x + a.y * a.y)
}

#[inline]
fn distance_squared2(a: Vec2, b: Vec2) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    dx * dx + dy * dy
}

/// Projected 2D candidate point for cluster reduction (`b3Point2D`).
#[derive(Clone, Copy, Debug, Default)]
struct Point2D {
    p: Vec2,
    separation: f32,
    original_index: usize,
}

/// Unit vector perpendicular to unit vector `a` (`b3Perp`).
#[inline]
fn perp(a: Vec3) -> Vec3 {
    let p = if a.x < -0.5 || 0.5 < a.x {
        Vec3::new(a.y, -a.x, 0.0)
    } else {
        Vec3::new(0.0, a.z, -a.y)
    };
    normalize(p)
}

/// True when `outer` fully encloses `inner` (`b3AABB_Contains`).
#[inline]
fn aabb_contains(outer: Aabb, inner: Aabb) -> bool {
    outer.lower.x <= inner.lower.x
        && outer.lower.y <= inner.lower.y
        && outer.lower.z <= inner.lower.z
        && inner.upper.x <= outer.upper.x
        && inner.upper.y <= outer.upper.y
        && inner.upper.z <= outer.upper.z
}

/// Refreshes the cached triangle list when the source pose changes or `world_bounds_b` leaves `query_bounds`
/// (`b3RefreshCache`).
fn refresh_cache<S: TriangleSource + ?Sized>(
    mesh_cache: &mut MeshContactCache,
    source: &S,
    xf_a: Transform,
    world_bounds_b: Aabb,
    entries: &mut Vec<TriangleCacheEntry>,
) {
    if mesh_cache.query_pose == Some(xf_a) && aabb_contains(mesh_cache.query_bounds, world_bounds_b) {
        return;
    }
    let _span = tracing::trace_span!("mesh_contact.refresh").entered();

    mesh_cache.query_pose = Some(xf_a);
    let radius = MAX_AABB_MARGIN + SPECULATIVE_DISTANCE;
    let extension = Vec3::new(radius, radius, radius);
    mesh_cache.query_bounds = Aabb {
        lower: world_bounds_b.lower - extension,
        upper: world_bounds_b.upper + extension,
    };

    let local_bounds = transform_aabb(invert_transform(xf_a), mesh_cache.query_bounds);

    // Preserve per-triangle caches via linear merge (both Mesh and HeightGrid visit in strictly
    // increasing id order; we never sort inside mesh contact).
    let old = &mesh_cache.triangle_cache;
    let mut old_idx = 0usize;
    entries.clear();
    source.visit_overlap_ids(local_bounds, &mut |tri_id| {
        while old_idx < old.len() && old[old_idx].triangle_index < tri_id {
            old_idx += 1;
        }
        let cache = match old.get(old_idx) {
            Some(entry) if entry.triangle_index == tri_id => entry.cache,
            _ => ContactCache::default(),
        };
        entries.push(TriangleCacheEntry {
            triangle_index: tri_id,
            cache,
        });
        true
    });

    mesh_cache.triangle_cache.clear();
    mesh_cache.triangle_cache.extend_from_slice(entries);
}

/// True if `(score, separation)` should replace `(best_score, best_separation)`
/// (`b3IsBetterCullCandidate`).
#[inline]
fn is_better_cull_candidate(
    score: f32,
    separation: f32,
    best_score: f32,
    best_separation: f32,
    score_tol: f32,
    separation_tol: f32,
) -> bool {
    if score > best_score + score_tol {
        return true;
    }
    if score < best_score - score_tol {
        return false;
    }
    separation < best_separation - separation_tol
}

/// Farthest 2D point from `points[index]` (`b3FindFarthestCullPoint`).
fn find_farthest_cull_point(
    points: &[Point2D],
    index: usize,
    score_tol: f32,
    separation_tol: f32,
) -> Option<usize> {
    let origin = points[index].p;
    let mut best_score = 0.0f32;
    let mut best_separation = FLT_MAX;
    let mut best_index = None;
    for (i, pt) in points.iter().enumerate() {
        if i == index {
            continue;
        }
        let score = distance_squared2(origin, pt.p);
        if is_better_cull_candidate(
            score,
            pt.separation,
            best_score,
            best_separation,
            score_tol,
            separation_tol,
        ) {
            best_index = Some(i);
            best_score = score;
            best_separation = pt.separation;
        }
    }
    best_index
}

/// Reduces a 2D point set to at most 4 points maximizing area (`b3CullPoints`).
fn cull_points(points: &mut [Point2D], sweep: bool) -> usize {
    let count = points.len();
    if count <= 1 {
        return count;
    }

    let tol = 0.25 * LINEAR_SLOP;
    let tol_sqr = tol * tol;
    let separation_tol = LINEAR_SLOP;

    let mut final_points = [Point2D::default(); 4];
    let mut best_score = 0.0f32;
    let mut best_separation = FLT_MAX;
    let mut best_index1: Option<usize> = None;
    let mut best_index2: Option<usize> = None;

    if sweep {
        let axis = Vec2 {
            x: 0.921_061,
            y: 0.389_418_34,
        };
        let mut start_index = 0usize;
        let mut start_score = dot2(axis, points[0].p);
        let mut start_separation = points[0].separation;
        for (i, pt) in points.iter().enumerate().skip(1) {
            let score = dot2(axis, pt.p);
            if is_better_cull_candidate(
                score,
                pt.separation,
                start_score,
                start_separation,
                tol,
                separation_tol,
            ) {
                start_index = i;
                start_score = score;
                start_separation = pt.separation;
            }
        }

        if let Some(i1) = find_farthest_cull_point(points, start_index, tol_sqr, separation_tol) {
            best_index1 = Some(i1);
            if let Some(i2) = find_farthest_cull_point(points, i1, tol_sqr, separation_tol) {
                best_index2 = Some(i2);
                best_score = distance_squared2(points[i1].p, points[i2].p);
            }
        }
    } else {
        let mut best_hi = best_score + tol_sqr;
        let mut best_lo = best_score - tol_sqr;
        for i in 0..count {
            let p1 = points[i].p;
            let sep_i = points[i].separation;
            for (j, pt_j) in points.iter().enumerate().take(count).skip(i + 1) {
                let score = distance_squared2(p1, pt_j.p);
                if score < best_lo {
                    continue;
                }
                let separation = sep_i + pt_j.separation;
                if score > best_hi || separation < best_separation - separation_tol {
                    best_index1 = Some(i);
                    best_index2 = Some(j);
                    best_score = score;
                    best_separation = separation;
                    best_hi = best_score + tol_sqr;
                    best_lo = best_score - tol_sqr;
                }
            }
        }
    }

    let (Some(idx1), Some(idx2)) = (best_index1, best_index2) else {
        let mut deepest = 0usize;
        for i in 1..count {
            if points[i].separation < points[deepest].separation {
                deepest = i;
            }
        }
        if deepest != 0 {
            points[0] = points[deepest];
        }
        return 1;
    };

    if best_score < tol_sqr {
        let mut deepest = 0usize;
        for i in 1..count {
            if points[i].separation < points[deepest].separation {
                deepest = i;
            }
        }
        if deepest != 0 {
            points[0] = points[deepest];
        }
        return 1;
    }

    final_points[0] = points[idx1];
    final_points[1] = points[idx2];

    if count == 2 {
        points[0] = final_points[0];
        points[1] = final_points[1];
        return 2;
    }

    let a = final_points[0].p;
    let mut b = final_points[1].p;
    let mut ba = sub2(b, a);

    best_score = 0.0;
    best_separation = FLT_MAX;
    let mut best_index3: Option<usize> = None;
    let mut best_signed_area = 0.0f32;

    for (i, pt) in points.iter().enumerate() {
        if i == idx1 || i == idx2 {
            continue;
        }
        let signed_area = cross2(ba, sub2(pt.p, a));
        let score = abs_f(signed_area);
        if is_better_cull_candidate(
            score,
            pt.separation,
            best_score,
            best_separation,
            tol_sqr,
            separation_tol,
        ) {
            best_signed_area = signed_area;
            best_score = score;
            best_separation = pt.separation;
            best_index3 = Some(i);
        }
    }

    let Some(idx3) = best_index3 else {
        points[0] = final_points[0];
        points[1] = final_points[1];
        return 2;
    };

    final_points[2] = points[idx3];

    if count == 3 {
        points[0] = final_points[0];
        points[1] = final_points[1];
        points[2] = final_points[2];
        return 3;
    }

    let mut c = final_points[2].p;
    if best_signed_area < 0.0 {
        core::mem::swap(&mut b, &mut c);
        ba = sub2(b, a);
    }

    let cb = sub2(c, b);
    let ac = sub2(a, c);

    best_score = 0.0;
    best_separation = FLT_MAX;
    let mut best_index4: Option<usize> = None;
    for (i, pt) in points.iter().enumerate() {
        if i == idx1 || i == idx2 || i == idx3 {
            continue;
        }
        let p = pt.p;
        let u1 = cross2(sub2(p, a), ba);
        let u2 = cross2(sub2(p, b), cb);
        let u3 = cross2(sub2(p, c), ac);
        let score = max_f(u1, max_f(u2, u3));
        if is_better_cull_candidate(
            score,
            pt.separation,
            best_score,
            best_separation,
            tol_sqr,
            separation_tol,
        ) {
            best_score = score;
            best_separation = pt.separation;
            best_index4 = Some(i);
        }
    }

    let Some(idx4) = best_index4 else {
        points[0] = final_points[0];
        points[1] = final_points[1];
        points[2] = final_points[2];
        return 3;
    };

    final_points[3] = points[idx4];
    points[..4].copy_from_slice(&final_points);
    4
}

/// Drops points strictly inside the bounding octagon before culling (`b3DropInteriorPoints`).
fn drop_interior_points(points: &mut [Point2D], margin: f32) -> usize {
    let count = points.len();
    let mut extremes = [0usize; 8];
    let p0 = points[0].p;
    let mut bests = [
        p0.x,
        p0.x + p0.y,
        p0.y,
        p0.y - p0.x,
        -p0.x,
        -p0.x - p0.y,
        -p0.y,
        p0.x - p0.y,
    ];

    for (i, pt) in points.iter().enumerate().skip(1) {
        let p = pt.p;
        let values = [p.x, p.x + p.y, p.y, p.y - p.x, -p.x, -p.x - p.y, -p.y, p.x - p.y];
        for k in 0..8 {
            if values[k] > bests[k] {
                bests[k] = values[k];
                extremes[k] = i;
            }
        }
    }

    let mut normals = [Vec2::default(); 8];
    let mut offsets = [0.0f32; 8];
    let mut edge_count = 0usize;
    for k in 0..8 {
        let a = points[extremes[k]].p;
        let b = points[extremes[(k + 1) & 7]].p;
        let normal = Vec2 {
            x: a.y - b.y,
            y: b.x - a.x,
        };
        let len = length2(normal);
        if len == 0.0 {
            continue;
        }
        normals[edge_count] = normal;
        offsets[edge_count] = dot2(normal, a) + margin * len;
        edge_count += 1;
    }

    if edge_count < 3 {
        return count;
    }

    let mut kept_count = 0usize;
    for i in 0..count {
        let p = points[i].p;
        let mut interior = true;
        for k in 0..edge_count {
            if dot2(normals[k], p) <= offsets[k] {
                interior = false;
                break;
            }
        }
        if !interior {
            points[kept_count] = points[i];
            kept_count += 1;
        }
    }

    kept_count
}

/// Ensures the deepest point survives culling when all kept points are separated
/// (`b3KeepDeepestPoint`).
fn keep_deepest_point(kept: &mut [Point2D], points: &[LocalManifoldPoint], origin: Vec3, u: Vec3, v: Vec3) {
    let mut deepest = 0usize;
    for i in 1..points.len() {
        if points[i].separation < points[deepest].separation {
            deepest = i;
        }
    }

    let mut kept_separation = FLT_MAX;
    for pt in kept.iter() {
        if pt.original_index == deepest {
            return;
        }
        kept_separation = min_f(kept_separation, points[pt.original_index].separation);
    }

    let separation = points[deepest].separation;
    if separation <= 0.0 || separation >= kept_separation - LINEAR_SLOP {
        return;
    }

    let kept_count = kept.len();
    let mut replace_index = 0usize;
    let mut best_area = -1.0f32;

    for candidate in 0..kept_count {
        let mut ring = [Vec2::default(); MAX_MANIFOLD_POINTS];
        for (i, slot) in ring.iter_mut().enumerate().take(kept_count) {
            let index = if i == candidate {
                deepest
            } else {
                kept[i].original_index
            };
            let d = points[index].point - origin;
            *slot = Vec2 {
                x: dot(d, u),
                y: dot(d, v),
            };
        }

        let mut area = 0.0f32;
        for i in 0..kept_count {
            for j in (i + 1)..kept_count {
                for k in (j + 1)..kept_count {
                    let signed_area = cross2(sub2(ring[j], ring[i]), sub2(ring[k], ring[i]));
                    area = max_f(area, abs_f(signed_area));
                }
            }
        }

        if area > best_area {
            best_area = area;
            replace_index = candidate;
        }
    }

    kept[replace_index].original_index = deepest;
}

/// Reduces a cluster's contact points to at most [`MAX_MANIFOLD_POINTS`] (`b3ReduceCluster`).
fn reduce_cluster(points: &mut Vec<LocalManifoldPoint>, normal: Vec3, pts: &mut Vec<Point2D>) {
    let count1 = points.len();
    if count1 <= 1 {
        return;
    }

    let u = perp(normal);
    let v = cross(normal, u);
    let origin = points[0].point;

    pts.clear();
    for (i, pt) in points.iter().enumerate() {
        let d = pt.point - origin;
        pts.push(Point2D {
            p: Vec2 {
                x: dot(d, u),
                y: dot(d, v),
            },
            separation: pt.separation,
            original_index: i,
        });
    }

    let count2 = if count1 <= CULL_FILTER_THRESHOLD {
        cull_points(pts, false)
    } else {
        let kept_count = drop_interior_points(pts, 0.25 * LINEAR_SLOP);
        cull_points(&mut pts[..kept_count], kept_count > CULL_SWEEP_THRESHOLD)
    };
    debug_assert!(count2 <= MAX_MANIFOLD_POINTS);

    keep_deepest_point(&mut pts[..count2], points, origin, u, v);

    let mut final_points = [LocalManifoldPoint::default(); MAX_MANIFOLD_POINTS];
    for i in 0..count2 {
        let index = pts[i].original_index;
        debug_assert!(index < count1);
        final_points[i] = points[index];
    }

    points.clear();
    points.extend_from_slice(&final_points[..count2]);
}

/// Co-planar cluster of triangle contact points in shape B's local frame (`b3Cluster`).
#[derive(Clone, Debug, Default)]
struct Cluster {
    manifold_normal: Vec3,
    triangle_normal: Vec3,
    points: Vec<LocalManifoldPoint>,
}

/// Outcome of the neighbor Voronoi ghost-collision test (`b3NeighborResult`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NeighborResult {
    /// Admit the contact normal as-is (flat or interior to Voronoi cone).
    Admit,
    /// Skip this triangle's contact and let the neighbor own it (convex edge).
    Skip,
    /// Snap the contact normal to the triangle face normal (concave edge).
    Snap,
    /// Drop the contact outright (boundary cliff).
    Drop,
}

/// Tangent pointing from an edge into its neighbor triangle's plane (`b3GetNeighborTangent`).
/// Also returns the unit edge direction when a neighbor exists so callers avoid re-normalizing.
fn get_neighbor_tangent<S: TriangleSource + ?Sized>(
    source: &S,
    triangle_index: u32,
    vertices: &[Vec3; 3],
    triangle_normal: Vec3,
    mesh_to_local: Matrix3,
    edge_index: usize,
) -> (bool, Vec3, Vec3) {
    let Some(neighbor_normal_mesh) = source.neighbor_normal(triangle_index, edge_index) else {
        return (false, -triangle_normal, Vec3::ZERO);
    };

    let neighbor_normal = mul_mv(mesh_to_local, neighbor_normal_mesh);
    let edge = normalize(vertices[(edge_index + 1) % 3] - vertices[edge_index]);
    (true, cross(edge, neighbor_normal), edge)
}

/// True when `normal` lies in the triangle vertex's Voronoi region (`b3IsInVertexRegion`).
fn is_in_vertex_region(vertices: &[Vec3; 3], vertex_index: usize, normal: Vec3) -> bool {
    let vertex = vertices[vertex_index];
    let next = vertices[if vertex_index < 2 { vertex_index + 1 } else { 0 }];
    let prev = vertices[if vertex_index > 0 { vertex_index - 1 } else { 2 }];
    let e1 = next - vertex;
    let e2 = prev - vertex;
    dot(normal, e1) <= 0.0 && dot(normal, e2) <= 0.0
}

/// True when `normal` (in local frame B) lies inside the vertex's outward normal cone
/// (`b3IsInVertexCone`).
fn is_in_vertex_cone<S: TriangleSource + ?Sized>(
    source: &S,
    triangle_index: u32,
    vertex_index: usize,
    mesh_to_local: Matrix3,
    normal: Vec3,
) -> bool {
    let mesh_normal = inv_mul_mv(mesh_to_local, normal);
    source.is_in_vertex_cone(triangle_index, vertex_index, mesh_normal, NEIGHBOR_TOLERANCE)
}

/// True when a convex vertex admits `normal` (`b3AdmitsVertexNormal`).
fn admits_vertex_normal<S: TriangleSource + ?Sized>(
    source: &S,
    triangle_index: u32,
    vertices: &[Vec3; 3],
    vertex_index: usize,
    mesh_to_local: Matrix3,
    normal: Vec3,
) -> bool {
    if !is_in_vertex_region(vertices, vertex_index, normal) {
        return false;
    }
    if !source.is_convex_vertex(triangle_index, vertex_index) {
        return false;
    }
    is_in_vertex_cone(source, triangle_index, vertex_index, mesh_to_local, normal)
}

/// Voronoi test of an edge or vertex normal against neighboring triangles (`b3TestNeighbors`).
#[allow(clippy::too_many_arguments)]
fn test_neighbors_with_normal<S: TriangleSource + ?Sized>(
    source: &S,
    triangle_index: u32,
    vertices: &[Vec3; 3],
    triangle_normal: Vec3,
    mesh_to_local: Matrix3,
    feature: TriangleFeature,
    candidate_normal: Vec3,
    owner_edge: &mut i32,
) -> NeighborResult {
    *owner_edge = NULL_INDEX;

    let mut edges = [0usize; 2];
    let mut edge_count = 1usize;
    let mut vertex_index: Option<usize> = None;

    match feature {
        TriangleFeature::Edge1 => edges[0] = 0,
        TriangleFeature::Edge2 => edges[0] = 1,
        TriangleFeature::Edge3 => edges[0] = 2,
        TriangleFeature::Vertex1 => {
            edges = [0, 2];
            edge_count = 2;
            vertex_index = Some(0);
        }
        TriangleFeature::Vertex2 => {
            edges = [0, 1];
            edge_count = 2;
            vertex_index = Some(1);
        }
        TriangleFeature::Vertex3 => {
            edges = [1, 2];
            edge_count = 2;
            vertex_index = Some(2);
        }
        _ => return NeighborResult::Admit,
    }

    let tolerance = NEIGHBOR_TOLERANCE;
    let mut admit = true;
    let mut convex = false;
    let mut all_flat = true;

    for &edge_i in &edges[..edge_count] {
        let (have_neighbor, neighbor_tangent, edge) = get_neighbor_tangent(
            source,
            triangle_index,
            vertices,
            triangle_normal,
            mesh_to_local,
            edge_i,
        );

        let edge_dot = dot(triangle_normal, neighbor_tangent);
        let is_flat = have_neighbor
            && dot(cross(neighbor_tangent, edge), triangle_normal) > 0.0
            && abs_f(edge_dot) <= FLAT_EDGE_TOLERANCE;
        all_flat = all_flat && is_flat;
        let edge_tol = if is_flat { FLAT_EDGE_TOLERANCE } else { tolerance };

        let admitted = dot(candidate_normal, neighbor_tangent) <= edge_tol;
        if !admitted && have_neighbor && *owner_edge == NULL_INDEX {
            *owner_edge = edge_i as i32;
        }

        admit = admit && admitted;
        convex = convex || edge_dot < -tolerance;
    }

    if admit {
        let Some(v_idx) = vertex_index else {
            return NeighborResult::Admit;
        };
        if is_in_vertex_cone(source, triangle_index, v_idx, mesh_to_local, candidate_normal) {
            return NeighborResult::Admit;
        }
        return if is_in_vertex_region(vertices, v_idx, candidate_normal) {
            NeighborResult::Skip
        } else {
            NeighborResult::Snap
        };
    }

    if !all_flat
        && let Some(v_idx) = vertex_index
        && is_in_vertex_region(vertices, v_idx, candidate_normal)
        && is_in_vertex_cone(source, triangle_index, v_idx, mesh_to_local, candidate_normal)
    {
        return NeighborResult::Admit;
    }

    if convex {
        return if *owner_edge == NULL_INDEX {
            NeighborResult::Drop
        } else {
            NeighborResult::Skip
        };
    }

    NeighborResult::Snap
}

/// Voronoi test of an edge or vertex normal against neighboring triangles (`b3TestNeighbors`).
#[cfg(test)]
fn test_neighbors<S: TriangleSource + ?Sized>(
    source: &S,
    triangle_index: u32,
    vertices: &[Vec3; 3],
    mesh_to_local: Matrix3,
    feature: TriangleFeature,
    candidate_normal: Vec3,
    owner_edge: &mut i32,
) -> NeighborResult {
    let triangle_normal = make_normal_from_points(vertices[0], vertices[1], vertices[2]);
    test_neighbors_with_normal(
        source,
        triangle_index,
        vertices,
        triangle_normal,
        mesh_to_local,
        feature,
        candidate_normal,
        owner_edge,
    )
}

/// Classifies a clipped hull-face contact point relative to the triangle's edges and vertices
/// (`b3ClassifyHullFacePoint`).
fn classify_hull_face_point(
    vertices: &[Vec3; 3],
    triangle_normal: Vec3,
    point: Vec3,
    pair: FeaturePair,
    vertex_mask: &mut u32,
    edge_mask: &mut u32,
) -> bool {
    debug_assert!(pair.owner1 != pair.owner2 || pair.index1 != pair.index2);

    let mut edges = [0usize; 3];
    let mut edge_count = 0usize;

    if pair.owner1 == FeatureOwner::ShapeA as u8 {
        edges[edge_count] = pair.index1 as usize;
        edge_count += 1;
    }
    if pair.owner2 == FeatureOwner::ShapeA as u8 && (edge_count == 0 || pair.index2 as usize != edges[0]) {
        edges[edge_count] = pair.index2 as usize;
        edge_count += 1;
    }

    if edge_count == 0 {
        for i in 0..3 {
            let vertex = vertices[i];
            let next = vertices[if i < 2 { i + 1 } else { 0 }];
            let edge = normalize(next - vertex);
            let inward_tangent = cross(triangle_normal, edge);
            if dot(inward_tangent, point - vertex) <= LINEAR_SLOP {
                edges[edge_count] = i;
                edge_count += 1;
            }
        }
    }

    if edge_count == 0 || edge_count == 3 {
        return false;
    }

    if edge_count == 2 {
        let a = edges[0];
        let b = edges[1];
        let vertex = if (if a < 2 { a + 1 } else { 0 }) == b {
            b
        } else {
            a
        };
        *vertex_mask |= 1u32 << vertex;
        return true;
    }

    debug_assert_eq!(edge_count, 1);
    let edge = edges[0];
    let next = if edge < 2 { edge + 1 } else { 0 };
    if distance_squared(point, vertices[edge]) <= LINEAR_SLOP * LINEAR_SLOP {
        *vertex_mask |= 1u32 << edge;
    } else if distance_squared(point, vertices[next]) <= LINEAR_SLOP * LINEAR_SLOP {
        *vertex_mask |= 1u32 << next;
    } else {
        *edge_mask |= 1u32 << edge;
    }

    true
}

#[inline]
fn is_subset(mask: u32, allowed: u32) -> bool {
    (mask & !allowed) == 0
}

/// Voronoi ghost-collision test for a hull-face contact against triangle neighbors
/// (`b3TestHullFaceNeighbors`).
#[allow(clippy::too_many_arguments)]
fn test_hull_face_neighbors<S: TriangleSource + ?Sized>(
    source: &S,
    triangle_index: u32,
    vertices: &[Vec3; 3],
    triangle_normal: Vec3,
    mesh_to_local: Matrix3,
    manifold: &LocalManifold,
    near_feature: &mut TriangleFeature,
) -> NeighborResult {
    *near_feature = TriangleFeature::None;
    let normal = manifold.normal;
    let tolerance = NEIGHBOR_TOLERANCE;
    let cos_angle = dot(normal, triangle_normal);
    if cos_angle > 0.0 && cos_angle * cos_angle >= 1.0 - tolerance * tolerance {
        return NeighborResult::Admit;
    }

    let mut min_separation = manifold.points[0].separation;
    for i in 1..manifold.point_count {
        min_separation = min_f(min_separation, manifold.points[i].separation);
    }

    let depth_limit = min_separation + LINEAR_SLOP;
    let mut vertex_mask = 0u32;
    let mut edge_mask = 0u32;
    let mut on_face = false;

    for i in 0..manifold.point_count {
        let mp = &manifold.points[i];
        if mp.separation > depth_limit {
            continue;
        }
        let point = mul_sub(mp.point, mp.separation, normal);
        let on_boundary = classify_hull_face_point(
            vertices,
            triangle_normal,
            point,
            mp.pair,
            &mut vertex_mask,
            &mut edge_mask,
        );
        on_face = on_face || !on_boundary;
    }

    let vertex_features = [
        TriangleFeature::Vertex1,
        TriangleFeature::Vertex2,
        TriangleFeature::Vertex3,
    ];
    let edge_features = [
        TriangleFeature::Edge1,
        TriangleFeature::Edge2,
        TriangleFeature::Edge3,
    ];

    if min_separation < 0.0 {
        for (i, &vf) in vertex_features.iter().enumerate() {
            if (vertex_mask & (1u32 << i)) == 0 {
                continue;
            }
            if admits_vertex_normal(source, triangle_index, vertices, i, mesh_to_local, normal) {
                *near_feature = vf;
                return NeighborResult::Admit;
            }
        }
    }

    if on_face {
        return NeighborResult::Snap;
    }

    debug_assert!(edge_mask != 0 || vertex_mask != 0);

    let mut feature = TriangleFeature::None;
    let mut edges = [0usize; 2];
    let mut edge_count = 0usize;

    if edge_mask == 0 && vertex_mask != 0 && (vertex_mask & (vertex_mask - 1)) == 0 {
        let vertex = if vertex_mask == 1 {
            0
        } else if vertex_mask == 2 {
            1
        } else {
            2
        };
        feature = vertex_features[vertex];
        edges[0] = vertex;
        edges[1] = if vertex > 0 { vertex - 1 } else { 2 };
        edge_count = 2;
    } else {
        for (i, &ef) in edge_features.iter().enumerate() {
            let next = if i < 2 { i + 1 } else { 0 };
            let edge_bit = 1u32 << i;
            let vertex_bits = (1u32 << i) | (1u32 << next);
            if is_subset(edge_mask, edge_bit) && is_subset(vertex_mask, vertex_bits) {
                feature = ef;
                edges[0] = i;
                edge_count = 1;
                break;
            }
        }
    }

    if feature == TriangleFeature::None {
        return NeighborResult::Snap;
    }

    for &edge_index in &edges[..edge_count] {
        let vertex = vertices[edge_index];
        let next = vertices[if edge_index < 2 { edge_index + 1 } else { 0 }];
        let edge = normalize(next - vertex);
        let inward_tangent = cross(triangle_normal, edge);

        if dot(normal, inward_tangent) > tolerance {
            return NeighborResult::Snap;
        }
        if edge_count == 1 && abs_f(dot(normal, edge)) > tolerance {
            return NeighborResult::Snap;
        }
    }

    *near_feature = feature;

    let mut owner_edge = NULL_INDEX;
    let result = test_neighbors_with_normal(
        source,
        triangle_index,
        vertices,
        triangle_normal,
        mesh_to_local,
        feature,
        normal,
        &mut owner_edge,
    );
    if result == NeighborResult::Skip || result == NeighborResult::Drop {
        NeighborResult::Snap
    } else {
        result
    }
}

/// Fallback speculative contact on an open mesh boundary when snapping drops all points
/// (`b3CollideBoundaryEdge`).
#[allow(clippy::too_many_arguments)]
fn collide_boundary_edge<S: TriangleSource + ?Sized>(
    manifold: &mut LocalManifold,
    source: &S,
    triangle_index: u32,
    vertices: &[Vec3; 3],
    triangle_normal: Vec3,
    mesh_to_local: Matrix3,
    hull: &Hull,
    speculative_distance: f32,
) {
    let input = DistanceInput {
        proxy_a: ShapeProxy::new(vertices, 0.0),
        proxy_b: ShapeProxy::new(&hull.points, 0.0),
        transform: Transform::IDENTITY,
        use_radii: false,
    };
    let mut simplex_cache = SimplexCache::default();
    let output = shape_distance(&input, &mut simplex_cache, None);

    if output.distance < OVERLAP_SLOP || output.distance > speculative_distance {
        return;
    }

    let tolerance = 0.01 * LINEAR_SLOP;
    let tol_sq = tolerance * tolerance;
    let mut feature = TriangleFeature::None;
    let mut on_boundary = false;

    let vertex_features = [
        TriangleFeature::Vertex1,
        TriangleFeature::Vertex2,
        TriangleFeature::Vertex3,
    ];
    let edge_features = [
        TriangleFeature::Edge1,
        TriangleFeature::Edge2,
        TriangleFeature::Edge3,
    ];

    for i in 0..3 {
        let a = vertices[i];
        let next_idx = if i < 2 { i + 1 } else { 0 };
        let e = vertices[next_idx] - a;
        let t = clamp_f(dot(output.point_a - a, e) / length_squared(e), 0.0, 1.0);
        let closest = mul_add(a, t, e);
        if distance_squared(closest, output.point_a) >= tol_sq {
            continue;
        }

        on_boundary = on_boundary || source.neighbor_normal(triangle_index, i).is_none();

        if distance_squared(a, output.point_a) < tol_sq {
            feature = vertex_features[i];
        } else if distance_squared(a + e, output.point_a) < tol_sq {
            feature = vertex_features[next_idx];
        } else if feature == TriangleFeature::None {
            feature = edge_features[i];
        }
    }

    if !on_boundary || feature == TriangleFeature::None {
        return;
    }

    let mut owner_edge = NULL_INDEX;
    if test_neighbors_with_normal(
        source,
        triangle_index,
        vertices,
        triangle_normal,
        mesh_to_local,
        feature,
        output.normal,
        &mut owner_edge,
    ) != NeighborResult::Admit
    {
        return;
    }

    let pt = &mut manifold.points[0];
    pt.point = lerp(output.point_a, output.point_b, 0.5);
    pt.separation = output.distance;
    pt.pair = make_feature_pair(
        FeatureOwner::ShapeA,
        feature as usize,
        FeatureOwner::ShapeA,
        feature as usize,
    );
    manifold.normal = output.normal;
    manifold.point_count = 1;
    manifold.feature = feature as u8;
}

/// Wide SIMD batch transform of cached mesh triangles into hull local space, AABB cull against
/// `hull_bounds`, and `make_plane_from_points` for surviving lanes. Bit-identical to the scalar
/// loop.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn transform_cull_and_planes_hull_wide<W: SimdWide, S: TriangleSource + ?Sized>(
    source: &S,
    relative_matrix: Matrix3,
    translation: Vec3,
    hull_bounds: Aabb,
    hull_speculative_distance: f32,
    triangle_caches: &mut [TriangleCacheEntry],
    survivors: &mut Vec<(usize, [Vec3; 3], Plane)>,
) {
    let lanes = W::LANES;
    let r0 = Vec3W::<W> {
        x: W::splat(relative_matrix.cx.x),
        y: W::splat(relative_matrix.cy.x),
        z: W::splat(relative_matrix.cz.x),
    };
    let r1 = Vec3W::<W> {
        x: W::splat(relative_matrix.cx.y),
        y: W::splat(relative_matrix.cy.y),
        z: W::splat(relative_matrix.cz.y),
    };
    let r2 = Vec3W::<W> {
        x: W::splat(relative_matrix.cx.z),
        y: W::splat(relative_matrix.cy.z),
        z: W::splat(relative_matrix.cz.z),
    };
    let px = W::splat(translation.x);
    let py = W::splat(translation.y);
    let pz = W::splat(translation.z);
    let spec_w = W::splat(hull_speculative_distance);
    let hb_lo_x = W::splat(hull_bounds.lower.x);
    let hb_lo_y = W::splat(hull_bounds.lower.y);
    let hb_lo_z = W::splat(hull_bounds.lower.z);
    let hb_hi_x = W::splat(hull_bounds.upper.x);
    let hb_hi_y = W::splat(hull_bounds.upper.y);
    let hb_hi_z = W::splat(hull_bounds.upper.z);
    let eps_len_sq = W::splat(1000.0 * FLT_MIN);
    let one = W::splat(1.0);
    let zero = W::zero();

    let mut cidx = [0usize; MAX_SIMD_WIDTH];
    let mut x0 = [0.0f32; MAX_SIMD_WIDTH];
    let mut y0 = [0.0f32; MAX_SIMD_WIDTH];
    let mut z0 = [0.0f32; MAX_SIMD_WIDTH];
    let mut x1 = [0.0f32; MAX_SIMD_WIDTH];
    let mut y1 = [0.0f32; MAX_SIMD_WIDTH];
    let mut z1 = [0.0f32; MAX_SIMD_WIDTH];
    let mut x2 = [0.0f32; MAX_SIMD_WIDTH];
    let mut y2 = [0.0f32; MAX_SIMD_WIDTH];
    let mut z2 = [0.0f32; MAX_SIMD_WIDTH];

    let mut idx = 0usize;
    let total = triangle_caches.len();
    while idx < total {
        let mut count = 0usize;
        while idx < total && count < lanes {
            let tri_id = triangle_caches[idx].triangle_index;
            if let Some(verts) = source.triangle_vertices_by_id(tri_id) {
                cidx[count] = idx;
                x0[count] = verts[0].x;
                y0[count] = verts[0].y;
                z0[count] = verts[0].z;
                x1[count] = verts[1].x;
                y1[count] = verts[1].y;
                z1[count] = verts[1].z;
                x2[count] = verts[2].x;
                y2[count] = verts[2].y;
                z2[count] = verts[2].z;
                count += 1;
            }
            idx += 1;
        }
        if count == 0 {
            break;
        }
        for pad in count..lanes {
            x0[pad] = x0[0];
            y0[pad] = y0[0];
            z0[pad] = z0[0];
            x1[pad] = x1[0];
            y1[pad] = y1[0];
            z1[pad] = z1[0];
            x2[pad] = x2[0];
            y2[pad] = y2[0];
            z2[pad] = z2[0];
        }

        let in0 = Vec3W::<W> {
            x: W::load(&x0),
            y: W::load(&y0),
            z: W::load(&z0),
        };
        let in1 = Vec3W::<W> {
            x: W::load(&x1),
            y: W::load(&y1),
            z: W::load(&z1),
        };
        let in2 = Vec3W::<W> {
            x: W::load(&x2),
            y: W::load(&y2),
            z: W::load(&z2),
        };

        let v0 = Vec3W::<W> {
            x: W::add(r0.dot(in0), px),
            y: W::add(r1.dot(in0), py),
            z: W::add(r2.dot(in0), pz),
        };
        let v1 = Vec3W::<W> {
            x: W::add(r0.dot(in1), px),
            y: W::add(r1.dot(in1), py),
            z: W::add(r2.dot(in1), pz),
        };
        let v2 = Vec3W::<W> {
            x: W::add(r0.dot(in2), px),
            y: W::add(r1.dot(in2), py),
            z: W::add(r2.dot(in2), pz),
        };

        let lower_x = W::sub(W::min(v0.x, W::min(v1.x, v2.x)), spec_w);
        let lower_y = W::sub(W::min(v0.y, W::min(v1.y, v2.y)), spec_w);
        let lower_z = W::sub(W::min(v0.z, W::min(v1.z, v2.z)), spec_w);
        let upper_x = W::add(W::max(v0.x, W::max(v1.x, v2.x)), spec_w);
        let upper_y = W::add(W::max(v0.y, W::max(v1.y, v2.y)), spec_w);
        let upper_z = W::add(W::max(v0.z, W::max(v1.z, v2.z)), spec_w);

        let sep_mask = W::or(
            W::or(W::lt(upper_x, hb_lo_x), W::gt(lower_x, hb_hi_x)),
            W::or(
                W::or(W::lt(upper_y, hb_lo_y), W::gt(lower_y, hb_hi_y)),
                W::or(W::lt(upper_z, hb_lo_z), W::gt(lower_z, hb_hi_z)),
            ),
        );
        let sep_bits = W::mask_bits(sep_mask);
        let active_mask = (1u32 << count) - 1;
        let surv_bits = (!sep_bits) & active_mask;

        if surv_bits == 0 {
            for &ci in &cidx[..count] {
                triangle_caches[ci].cache.sat = SatCache::default();
            }
            continue;
        }

        // Compute triangle planes for the whole batch in one vector sqrt + div.
        let e1 = v1.sub(v0);
        let e2 = v2.sub(v0);
        let cr = e1.cross(e2);
        let len_sq = cr.dot(cr);
        let valid = W::gt(len_sq, eps_len_sq);
        let safe_len_sq = W::blend(one, len_sq, valid);
        let inv = W::div(one, W::sqrt(safe_len_sq));
        let pn = Vec3W::<W> {
            x: W::blend(zero, W::mul(inv, cr.x), valid),
            y: W::blend(zero, W::mul(inv, cr.y), valid),
            z: W::blend(zero, W::mul(inv, cr.z), valid),
        };
        let poff = pn.dot(v0);

        W::store(&mut x0, v0.x);
        W::store(&mut y0, v0.y);
        W::store(&mut z0, v0.z);
        W::store(&mut x1, v1.x);
        W::store(&mut y1, v1.y);
        W::store(&mut z1, v1.z);
        W::store(&mut x2, v2.x);
        W::store(&mut y2, v2.y);
        W::store(&mut z2, v2.z);

        let mut pnx = [0.0f32; MAX_SIMD_WIDTH];
        let mut pny = [0.0f32; MAX_SIMD_WIDTH];
        let mut pnz = [0.0f32; MAX_SIMD_WIDTH];
        let mut po = [0.0f32; MAX_SIMD_WIDTH];
        W::store(&mut pnx, pn.x);
        W::store(&mut pny, pn.y);
        W::store(&mut pnz, pn.z);
        W::store(&mut po, poff);

        for lane in 0..count {
            if (sep_bits >> lane) & 1 != 0 {
                triangle_caches[cidx[lane]].cache.sat = SatCache::default();
            } else {
                survivors.push((
                    cidx[lane],
                    [
                        Vec3::new(x0[lane], y0[lane], z0[lane]),
                        Vec3::new(x1[lane], y1[lane], z1[lane]),
                        Vec3::new(x2[lane], y2[lane], z2[lane]),
                    ],
                    Plane {
                        normal: Vec3::new(pnx[lane], pny[lane], pnz[lane]),
                        offset: po[lane],
                    },
                ));
            }
        }
    }
}

// det-scan: allow(arch_cfg): runtime AVX2 transform/cull/plane dispatch on x86_64
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code, clippy::too_many_arguments)]
#[target_feature(enable = "avx2")]
// SAFETY: called only after `is_avx2_available()` returns true.
unsafe fn transform_cull_and_planes_hull_avx2<S: TriangleSource + ?Sized>(
    source: &S,
    relative_matrix: Matrix3,
    translation: Vec3,
    hull_bounds: Aabb,
    hull_speculative_distance: f32,
    triangle_caches: &mut [TriangleCacheEntry],
    survivors: &mut Vec<(usize, [Vec3; 3], Plane)>,
) {
    use crate::solver::wide::lanes::avx2::Avx2W8;
    transform_cull_and_planes_hull_wide::<Avx2W8, S>(
        source,
        relative_matrix,
        translation,
        hull_bounds,
        hull_speculative_distance,
        triangle_caches,
        survivors,
    );
}

/// Runs the transform/cull, wide triangle-hull SAT, and ghost-filter stages without duplicating
/// the outer ghost-filtering loop per SIMD backend.
#[allow(clippy::too_many_arguments)]
fn collide_mesh_hull_stage_fast<S: TriangleSource + ?Sized>(
    source: &S,
    hull: &Hull,
    relative_matrix: Matrix3,
    translation: Vec3,
    hull_speculative_distance: f32,
    triangle_caches: &mut [TriangleCacheEntry],
    enable_speculative: bool,
    handle_ghosts: bool,
    is_fast: bool,
    survivors: &mut Vec<(usize, [Vec3; 3], Plane)>,
    current_manifold: &mut LocalManifold,
    accepted_manifolds: &mut Vec<AcceptedTriManifold>,
    accepted_points: &mut Vec<LocalManifoldPoint>,
    clip: &mut ClipBuffers,
    hull_cache: &mut HullTriCache,
) {
    // det-scan: allow(arch_cfg): select runtime AVX2 vs SSE2 width once per contact on x86_64
    #[cfg(target_arch = "x86_64")]
    let use_avx2 = is_avx2_available();

    // det-scan: allow(arch_cfg): choose lane width matching runtime SIMD dispatch
    #[cfg(target_arch = "x86_64")]
    let lanes = if use_avx2 { 8 } else { 4 };
    // det-scan: allow(arch_cfg): 4-wide NEON/scalar lane width on non-x86_64 targets
    #[cfg(not(target_arch = "x86_64"))]
    let lanes = 4;

    let use_cached_wide = hull_cache.prepare(hull, lanes);

    // det-scan: allow(arch_cfg): dispatch batch transform/cull/plane on x86_64
    #[cfg(target_arch = "x86_64")]
    {
        if use_avx2 {
            // SAFETY: guarded by `use_avx2` (`is_avx2_available()`).
            #[allow(unsafe_code)]
            unsafe {
                transform_cull_and_planes_hull_avx2(
                    source,
                    relative_matrix,
                    translation,
                    hull.aabb,
                    hull_speculative_distance,
                    triangle_caches,
                    survivors,
                );
            }
        } else {
            transform_cull_and_planes_hull_wide::<Sse2W4, S>(
                source,
                relative_matrix,
                translation,
                hull.aabb,
                hull_speculative_distance,
                triangle_caches,
                survivors,
            );
        }
    }
    // det-scan: allow(arch_cfg): dispatch batch transform/cull/plane on aarch64
    #[cfg(target_arch = "aarch64")]
    {
        transform_cull_and_planes_hull_wide::<NeonW4, S>(
            source,
            relative_matrix,
            translation,
            hull.aabb,
            hull_speculative_distance,
            triangle_caches,
            survivors,
        );
    }
    // det-scan: allow(arch_cfg): scalar fallback batch transform/cull/plane on other targets
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        transform_cull_and_planes_hull_wide::<ScalarW4, S>(
            source,
            relative_matrix,
            translation,
            hull.aabb,
            hull_speculative_distance,
            triangle_caches,
            survivors,
        );
    }

    if survivors.is_empty() {
        return;
    }

    accepted_manifolds.clear();
    accepted_points.clear();

    for (survivor_idx, (cache_idx, vertices, plane)) in survivors.iter().enumerate() {
        let TriangleCacheEntry {
            triangle_index,
            ref mut cache,
        } = triangle_caches[*cache_idx];

        let manifold = &mut *current_manifold;
        manifold.normal = Vec3::ZERO;
        manifold.triangle_normal = Vec3::ZERO;
        manifold.point_count = 0;
        manifold.triangle_index = 0;
        manifold.feature = 0;
        let point_capacity = MAX_LOCAL_POINTS;

        if is_fast && SeparatingFeature::from_u8(cache.sat.kind) == SeparatingFeature::EdgePairAxis {
            cache.sat = SatCache::default();
        }
        let plane = *plane;
        if use_cached_wide {
            // det-scan: allow(arch_cfg): dispatch wide triangle-hull SAT on x86_64
            #[cfg(target_arch = "x86_64")]
            {
                if use_avx2 {
                    // SAFETY: guarded by `use_avx2` (`is_avx2_available()`).
                    #[allow(unsafe_code)]
                    unsafe {
                        collide_triangle_and_hull_avx2(
                            manifold,
                            point_capacity,
                            vertices[0],
                            vertices[1],
                            vertices[2],
                            plane,
                            hull,
                            hull_cache,
                            &mut cache.sat,
                            enable_speculative,
                            clip,
                        );
                    }
                } else {
                    collide_triangle_and_hull_sse2(
                        manifold,
                        point_capacity,
                        vertices[0],
                        vertices[1],
                        vertices[2],
                        plane,
                        hull,
                        hull_cache,
                        &mut cache.sat,
                        enable_speculative,
                        clip,
                    );
                }
            }
            // det-scan: allow(arch_cfg): dispatch wide triangle-hull SAT on aarch64
            #[cfg(target_arch = "aarch64")]
            {
                collide_triangle_and_hull_neon(
                    manifold,
                    point_capacity,
                    vertices[0],
                    vertices[1],
                    vertices[2],
                    plane,
                    hull,
                    hull_cache,
                    &mut cache.sat,
                    enable_speculative,
                    clip,
                );
            }
            // det-scan: allow(arch_cfg): scalar fallback triangle-hull SAT on other targets
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                collide_triangle_and_hull_scalar4(
                    manifold,
                    point_capacity,
                    vertices[0],
                    vertices[1],
                    vertices[2],
                    plane,
                    hull,
                    hull_cache,
                    &mut cache.sat,
                    enable_speculative,
                    clip,
                );
            }
        } else {
            collide_triangle_and_hull_with_plane(
                manifold,
                point_capacity,
                vertices[0],
                vertices[1],
                vertices[2],
                plane,
                hull,
                &mut cache.sat,
                enable_speculative,
                clip,
            );
        }

        let mut near_feature = TriangleFeature::from_u8(manifold.feature);
        let mut result = NeighborResult::Admit;
        let mut owner_edge = NULL_INDEX;
        let mut mesh_flags = if manifold.feature == TriangleFeature::HullFace as u8 {
            MESH_CONTACT_HULL_FACE
        } else {
            0
        };
        let tn = plane.normal;

        if handle_ghosts
            && manifold.point_count > 0
            && manifold.feature != TriangleFeature::TriangleFace as u8
        {
            if manifold.feature == TriangleFeature::HullFace as u8 {
                result = test_hull_face_neighbors(
                    source,
                    triangle_index,
                    vertices,
                    tn,
                    relative_matrix,
                    manifold,
                    &mut near_feature,
                );
            } else {
                result = test_neighbors_with_normal(
                    source,
                    triangle_index,
                    vertices,
                    tn,
                    relative_matrix,
                    TriangleFeature::from_u8(manifold.feature),
                    manifold.normal,
                    &mut owner_edge,
                );
            }

            if result == NeighborResult::Skip {
                let deep = manifold.points[..manifold.point_count]
                    .iter()
                    .any(|pt| pt.separation < -2.0 * LINEAR_SLOP);
                if deep {
                    mesh_flags |= MESH_CONTACT_DEEP;
                    result = NeighborResult::Snap;
                }
            }

            if result == NeighborResult::Snap {
                mesh_flags |= MESH_CONTACT_SNAPPED;
            }

            let mut raw_separation = FLT_MAX;
            for pt in &manifold.points[..manifold.point_count] {
                raw_separation = min_f(raw_separation, pt.separation);
            }

            if result == NeighborResult::Skip
                || result == NeighborResult::Snap
                || result == NeighborResult::Drop
            {
                manifold.point_count = 0;
            }

            if result == NeighborResult::Snap {
                if use_cached_wide {
                    // det-scan: allow(arch_cfg): dispatch wide triangle-hull snap on x86_64
                    #[cfg(target_arch = "x86_64")]
                    {
                        if use_avx2 {
                            // SAFETY: guarded by `use_avx2` (`is_avx2_available()`).
                            #[allow(unsafe_code)]
                            unsafe {
                                build_triangle_and_hull_face_contact_avx2(
                                    manifold,
                                    point_capacity,
                                    vertices,
                                    plane,
                                    hull,
                                    hull_cache,
                                    &mut cache.sat,
                                    enable_speculative,
                                    clip,
                                );
                            }
                        } else {
                            build_triangle_and_hull_face_contact_sse2(
                                manifold,
                                point_capacity,
                                vertices,
                                plane,
                                hull,
                                hull_cache,
                                &mut cache.sat,
                                enable_speculative,
                                clip,
                            );
                        }
                    }
                    // det-scan: allow(arch_cfg): dispatch wide triangle-hull snap on aarch64
                    #[cfg(target_arch = "aarch64")]
                    {
                        build_triangle_and_hull_face_contact_neon(
                            manifold,
                            point_capacity,
                            vertices,
                            plane,
                            hull,
                            hull_cache,
                            &mut cache.sat,
                            enable_speculative,
                            clip,
                        );
                    }
                    // det-scan: allow(arch_cfg): scalar fallback triangle-hull snap on other targets
                    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
                    {
                        build_triangle_and_hull_face_contact_scalar4(
                            manifold,
                            point_capacity,
                            vertices,
                            plane,
                            hull,
                            hull_cache,
                            &mut cache.sat,
                            enable_speculative,
                            clip,
                        );
                    }
                } else {
                    build_triangle_and_hull_face_contact_with_plane(
                        manifold,
                        point_capacity,
                        vertices,
                        plane,
                        hull,
                        &mut cache.sat,
                        enable_speculative,
                        clip,
                    );
                }
                if raw_separation > 0.0 {
                    collide_boundary_edge(
                        manifold,
                        source,
                        triangle_index,
                        vertices,
                        tn,
                        relative_matrix,
                        hull,
                        hull_speculative_distance,
                    );
                }
            }
        }

        let manifold_point_count = manifold.point_count;
        if manifold_point_count > 0 {
            debug_assert_ne!(manifold.feature, TriangleFeature::None as u8);

            let mut point_feature = TriangleFeature::from_u8(manifold.feature);
            if point_feature == TriangleFeature::HullFace
                && near_feature != TriangleFeature::HullFace
                && near_feature != TriangleFeature::None
            {
                point_feature = near_feature;
            } else if point_feature == TriangleFeature::HullFace
                && near_feature == TriangleFeature::None
                && result == NeighborResult::Admit
            {
                point_feature = TriangleFeature::TriangleFace;
            }

            let point_start = accepted_points.len();
            for &src_pt in &manifold.points[..manifold_point_count] {
                let mut pt = src_pt;
                pt.triangle_feature = point_feature as u8;
                pt.mesh_flags = mesh_flags;
                pt.triangle_index = triangle_index as i32;
                accepted_points.push(pt);
            }

            accepted_manifolds.push(AcceptedTriManifold {
                normal: manifold.normal,
                triangle_normal: tn,
                feature: manifold.feature,
                survivor_idx,
                point_start,
                point_count: manifold_point_count,
            });
        }
    }
}

/// Runs triangle collision, ghost filtering, clustering, and reduction for all cached triangles
/// (`b3CollideMeshTriangles`). The result is the first `n` entries of `scratch.clusters`, where `n`
/// is the returned count.
#[allow(clippy::too_many_arguments)]
fn collide_mesh_triangles<S: TriangleSource + ?Sized>(
    source: &S,
    shape_b: &Shape,
    transform_a_to_b: Transform,
    triangle_caches: &mut [TriangleCacheEntry],
    enable_speculative: bool,
    handle_ghosts: bool,
    is_fast: bool,
    manifold_capacity: usize,
    scratch: &mut MeshScratch,
) -> usize {
    if triangle_caches.is_empty() || manifold_capacity == 0 {
        return 0;
    }
    let MeshScratch {
        survivors,
        current_manifold,
        accepted_manifolds,
        accepted_points,
        accepted: accepted_indices,
        memberships: cluster_memberships,
        clusters,
        cluster_separations,
        cluster_remap,
        plane_points,
        clip,
        hull_cache,
        ..
    } = scratch;

    let relative_matrix = make_matrix_from_quat(transform_a_to_b.q);
    let rest_offset = MESH_REST_OFFSET;

    let hull_b = match shape_b {
        Shape::Hull(h) => Some(h),
        _ => None,
    };
    let hull_speculative_distance = if enable_speculative {
        SPECULATIVE_DISTANCE
    } else {
        rest_offset
    };

    survivors.clear();
    accepted_manifolds.clear();
    accepted_points.clear();

    if let Some(hull) = hull_b {
        collide_mesh_hull_stage_fast(
            source,
            hull,
            relative_matrix,
            transform_a_to_b.p,
            hull_speculative_distance,
            triangle_caches,
            enable_speculative,
            handle_ghosts,
            is_fast,
            survivors,
            current_manifold,
            accepted_manifolds,
            accepted_points,
            clip,
            hull_cache,
        );
        if accepted_manifolds.is_empty() {
            return 0;
        }
    } else {
        for (idx, entry) in triangle_caches.iter().enumerate() {
            let Some(verts) = source.triangle_vertices_by_id(entry.triangle_index) else {
                continue;
            };
            let v0 = mul_mv(relative_matrix, verts[0]) + transform_a_to_b.p;
            let v1 = mul_mv(relative_matrix, verts[1]) + transform_a_to_b.p;
            let v2 = mul_mv(relative_matrix, verts[2]) + transform_a_to_b.p;
            survivors.push((
                idx,
                [v0, v1, v2],
                Plane {
                    normal: Vec3::ZERO,
                    offset: 0.0,
                },
            ));
        }

        if survivors.is_empty() {
            return 0;
        }

        for (survivor_idx, (cache_idx, vertices, _)) in survivors.iter().enumerate() {
            let TriangleCacheEntry {
                triangle_index,
                ref mut cache,
            } = triangle_caches[*cache_idx];

            let manifold = &mut *current_manifold;
            manifold.normal = Vec3::ZERO;
            manifold.triangle_normal = Vec3::ZERO;
            manifold.point_count = 0;
            manifold.triangle_index = 0;
            manifold.feature = 0;
            let point_capacity = MAX_LOCAL_POINTS;

            match shape_b {
                Shape::Capsule(capsule) => {
                    collide_triangle_and_capsule(
                        manifold,
                        point_capacity,
                        vertices,
                        capsule,
                        &mut cache.simplex,
                    );
                }
                Shape::Sphere(sphere) => {
                    collide_triangle_and_sphere(manifold, point_capacity, vertices, sphere);
                }
                _ => {
                    debug_assert!(false, "mesh contact requires convex shape B");
                    return 0;
                }
            }

            let mut owner_edge = NULL_INDEX;
            let mut mesh_flags = 0u8;
            let mut tri_normal: Option<Vec3> = None;

            if handle_ghosts
                && manifold.point_count > 0
                && manifold.feature != TriangleFeature::TriangleFace as u8
            {
                let tn = *tri_normal
                    .get_or_insert_with(|| make_normal_from_points(vertices[0], vertices[1], vertices[2]));
                let mut result = test_neighbors_with_normal(
                    source,
                    triangle_index,
                    vertices,
                    tn,
                    relative_matrix,
                    TriangleFeature::from_u8(manifold.feature),
                    manifold.normal,
                    &mut owner_edge,
                );

                if result == NeighborResult::Skip {
                    let deep = manifold.points[..manifold.point_count]
                        .iter()
                        .any(|pt| pt.separation < -2.0 * LINEAR_SLOP);

                    if deep {
                        mesh_flags |= MESH_CONTACT_DEEP;

                        if let Shape::Sphere(sphere) = shape_b {
                            if owner_edge != NULL_INDEX
                                && let Some(neighbor_n_mesh) =
                                    source.neighbor_normal(triangle_index, owner_edge as usize)
                            {
                                let neighbor_n = mul_mv(relative_matrix, neighbor_n_mesh);
                                let neighbor_sep =
                                    dot(neighbor_n, sphere.center - vertices[owner_edge as usize]);
                                if neighbor_sep < 0.0 {
                                    result = NeighborResult::Admit;
                                }
                            }
                        } else {
                            result = NeighborResult::Snap;
                        }
                    }
                }

                if result == NeighborResult::Snap {
                    mesh_flags |= MESH_CONTACT_SNAPPED;
                }

                if result == NeighborResult::Skip
                    || result == NeighborResult::Snap
                    || result == NeighborResult::Drop
                {
                    manifold.point_count = 0;
                }

                if result == NeighborResult::Snap
                    && let Shape::Capsule(capsule) = shape_b
                {
                    let plane = make_plane_from_points(vertices[0], vertices[1], vertices[2]);
                    build_triangle_and_capsule_face_contact(manifold, vertices, plane, capsule);
                }
            }

            let manifold_point_count = manifold.point_count;
            if manifold_point_count > 0 {
                debug_assert_ne!(manifold.feature, TriangleFeature::None as u8);

                // A snap rebuilds the contact on the triangle face, so the feature is read after it.
                let point_feature = TriangleFeature::from_u8(manifold.feature);
                let point_start = accepted_points.len();
                for i in 0..manifold_point_count {
                    let mut pt = manifold.points[i];
                    pt.triangle_feature = point_feature as u8;
                    pt.mesh_flags = mesh_flags;
                    pt.triangle_index = triangle_index as i32;
                    accepted_points.push(pt);
                }

                let tn = tri_normal
                    .unwrap_or_else(|| make_normal_from_points(vertices[0], vertices[1], vertices[2]));
                accepted_manifolds.push(AcceptedTriManifold {
                    normal: manifold.normal,
                    triangle_normal: tn,
                    feature: manifold.feature,
                    survivor_idx,
                    point_start,
                    point_count: manifold_point_count,
                });
            }
        }
    }

    // Resting-face chamfer cull: drop tilted triangles strictly below a resting hull face.
    if let Some(hull) = hull_b
        && handle_ghosts
    {
        let tolerance = NEIGHBOR_TOLERANCE;
        let cos_sq_tol = 1.0 - tolerance * tolerance;
        let mut resting_idx: Option<usize> = None;

        for (i, m) in accepted_manifolds.iter().enumerate() {
            let cos_angle = dot(m.normal, m.triangle_normal);
            if m.point_count > 0
                && m.feature == TriangleFeature::HullFace as u8
                && cos_angle > 0.0
                && cos_angle * cos_angle >= cos_sq_tol
            {
                resting_idx = Some(i);
                break;
            }
        }

        if let Some(r_idx) = resting_idx {
            let resting = accepted_manifolds[r_idx];
            let resting_normal = resting.triangle_normal;
            let mut hull_bottom = FLT_MAX;
            for &hp in &hull.points {
                hull_bottom = min_f(hull_bottom, dot(resting_normal, hp));
            }

            let mut resting_separation = FLT_MAX;
            for pt in &accepted_points[resting.point_start..resting.point_start + resting.point_count] {
                resting_separation = min_f(resting_separation, pt.separation);
            }

            hull_bottom = min_f(hull_bottom, hull_bottom - resting_separation + 0.25 * LINEAR_SLOP);

            for m in accepted_manifolds.iter_mut() {
                let cos_angle = dot(m.normal, resting_normal);
                if cos_angle <= 0.0 || cos_angle * cos_angle < cos_sq_tol {
                    let vertices = &survivors[m.survivor_idx].1;
                    let height = max_f(
                        dot(resting_normal, vertices[0]),
                        max_f(dot(resting_normal, vertices[1]), dot(resting_normal, vertices[2])),
                    );
                    if height < hull_bottom {
                        m.point_count = 0;
                    }
                }
            }
        }
    }

    accepted_indices.clear();
    accepted_indices.extend(
        accepted_manifolds
            .iter()
            .enumerate()
            .filter(|(_, m)| m.point_count > 0)
            .map(|(i, _)| i),
    );

    if accepted_indices.is_empty() {
        return 0;
    }

    // Cluster accepted triangle manifolds by manifold normal and triangle normal.
    cluster_memberships.clear();
    let mut cluster_count = 0usize;

    for &m_idx in accepted_indices.iter() {
        let m = &accepted_manifolds[m_idx];
        let found = clusters[..cluster_count].iter().position(|cm| {
            let cos_manifold = dot(cm.manifold_normal, m.normal);
            let cos_triangle = dot(cm.triangle_normal, m.triangle_normal);
            !(cos_manifold <= CLUSTER_THRESHOLD || cos_triangle <= CLUSTER_THRESHOLD)
        });

        cluster_memberships.push(Some(found.unwrap_or_else(|| {
            if cluster_count == clusters.len() {
                clusters.push(Cluster::default());
            }
            let cm = &mut clusters[cluster_count];
            cm.manifold_normal = m.normal;
            cm.triangle_normal = m.triangle_normal;
            cm.points.clear();
            cluster_count += 1;
            cluster_count - 1
        })));
    }

    // Cap clusters to `manifold_capacity` via octant + deepest-separation selection.
    if cluster_count > manifold_capacity {
        cluster_separations.clear();
        cluster_separations.resize(cluster_count, FLT_MAX);
        cluster_remap.clear();
        cluster_remap.resize(cluster_count, None);

        for (acc_i, &m_idx) in accepted_indices.iter().enumerate() {
            let Some(c_idx) = cluster_memberships[acc_i] else {
                continue;
            };
            let m = &accepted_manifolds[m_idx];
            for pt in &accepted_points[m.point_start..m.point_start + m.point_count] {
                cluster_separations[c_idx] = min_f(cluster_separations[c_idx], pt.separation);
            }
        }

        let mut kept_count = 0usize;

        if manifold_capacity >= 8 {
            let mut octant_clusters: [Option<usize>; 8] = [None; 8];
            for (i, cm) in clusters[..cluster_count].iter().enumerate() {
                let n = inv_rotate_vector(transform_a_to_b.q, cm.manifold_normal);
                let octant =
                    usize::from(n.x > 0.0) | (usize::from(n.y > 0.0) << 1) | (usize::from(n.z > 0.0) << 2);
                let replace = match octant_clusters[octant] {
                    None => true,
                    Some(best) => cluster_separations[i] < cluster_separations[best],
                };
                if replace {
                    octant_clusters[octant] = Some(i);
                }
            }

            for slot in octant_clusters.into_iter().flatten() {
                cluster_remap[slot] = Some(0);
                kept_count += 1;
            }
        }

        while kept_count < manifold_capacity {
            let mut best: Option<usize> = None;
            for i in 0..cluster_count {
                if cluster_remap[i].is_some() {
                    continue;
                }
                let replace = match best {
                    None => true,
                    Some(b) => cluster_separations[i] < cluster_separations[b],
                };
                if replace {
                    best = Some(i);
                }
            }

            let Some(best_idx) = best else { break };
            cluster_remap[best_idx] = Some(0);
            kept_count += 1;
        }

        // Move the kept clusters to the front in order. Their point lists are still empty.
        let mut kept = 0usize;
        for (i, slot) in cluster_remap.iter_mut().enumerate() {
            if slot.is_some() {
                *slot = Some(kept);
                clusters.swap(kept, i);
                kept += 1;
            }
        }
        cluster_count = kept;

        for mem in cluster_memberships.iter_mut() {
            *mem = mem.and_then(|c| cluster_remap[c]);
        }
    }

    for (acc_i, &m_idx) in accepted_indices.iter().enumerate() {
        let Some(c_idx) = cluster_memberships[acc_i] else {
            continue;
        };
        let am = &accepted_manifolds[m_idx];
        let cm = &mut clusters[c_idx];
        cm.points
            .extend_from_slice(&accepted_points[am.point_start..am.point_start + am.point_count]);
    }

    // Reduce each cluster to at most MAX_MANIFOLD_POINTS.
    for cm in &mut clusters[..cluster_count] {
        reduce_cluster(&mut cm.points, cm.triangle_normal, plane_points);
    }

    cluster_count
}

/// Output of [`compute_mesh_manifolds`]: updated manifolds and mixed material properties.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MeshMaterialMix {
    /// Mixed friction.
    pub friction: f32,
    /// Mixed restitution.
    pub restitution: f32,
    /// Mixed rolling resistance.
    pub rolling_resistance: f32,
    /// Relative tangent velocity in world space.
    pub tangent_velocity: Vec3,
}

/// Computes up to [`MAX_MANIFOLDS`] world-orientation contact manifolds between a [`TriangleSource`]
/// (shape A) and a convex shape (shape B), updating `mesh_cache` and carrying warm-start impulses
/// from the previous step's `manifolds[..*manifold_count]` (`b3ComputeMeshManifolds`).
///
/// Returns `true` when at least one manifold was produced.
#[allow(clippy::too_many_arguments)]
pub fn compute_mesh_manifolds(
    source_a: &dyn TriangleSource,
    material_a: Material,
    xf_a: Transform,
    shape_b: &Shape,
    material_b: Material,
    xf_b: Transform,
    world_bounds_b: Aabb,
    flags: u32,
    is_fast: bool,
    mesh_cache: &mut MeshContactCache,
    manifolds: &mut Vec<Manifold>,
    material_mix: &mut MeshMaterialMix,
) -> bool {
    let _span = tracing::trace_span!("mesh_contact").entered();

    MESH_SCRATCH.with_borrow_mut(|scratch| {
        compute_mesh_manifolds_with(
            source_a,
            material_a,
            xf_a,
            shape_b,
            material_b,
            xf_b,
            world_bounds_b,
            flags,
            is_fast,
            mesh_cache,
            manifolds,
            material_mix,
            scratch,
        )
    })
}

/// Populates one world-space [`Manifold`] from `cm` and carries warm-start impulses from the best
/// unmatched entry of `old_manifolds`. Writes every active field so unused slots need not be zeroed.
#[inline]
#[allow(clippy::too_many_arguments)]
fn write_cluster_manifold(
    manifold: &mut Manifold,
    cm: &Cluster,
    matrix_b: Matrix3,
    offset_a: Vec3,
    rest_offset: f32,
    old_manifolds: &mut [Manifold],
    consumed: &mut [bool; MAX_MANIFOLDS],
) {
    let prev_point_count = manifold.point_count;
    let point_count = cm.points.len();
    debug_assert!(point_count > 0 && point_count <= MAX_MANIFOLD_POINTS);

    let cluster_normal = mul_mv(matrix_b, cm.manifold_normal);
    manifold.point_count = point_count;
    manifold.normal = cluster_normal;

    let mut best_dot = NORMAL_MATCH_TOLERANCE;
    let mut best_index: Option<usize> = None;

    for (j, old_m) in old_manifolds.iter().enumerate() {
        if consumed[j] {
            continue;
        }
        let d = dot(old_m.normal, cluster_normal);
        if d > best_dot {
            best_index = Some(j);
            best_dot = d;
        }
    }

    if let Some(matched_idx) = best_index {
        manifold.friction_impulse = old_manifolds[matched_idx].friction_impulse;
        manifold.rolling_impulse = old_manifolds[matched_idx].rolling_impulse;
        manifold.twist_impulse = old_manifolds[matched_idx].twist_impulse;
        consumed[matched_idx] = true;
    } else {
        manifold.friction_impulse = Vec3::ZERO;
        manifold.rolling_impulse = Vec3::ZERO;
        manifold.twist_impulse = 0.0;
    }

    for (j, src) in cm.points.iter().enumerate() {
        let target = &mut manifold.points[j];
        target.anchor_b = mul_mv(matrix_b, src.point);
        target.anchor_a = target.anchor_b + offset_a;
        target.separation = src.separation - rest_offset;
        target.total_normal_impulse = 0.0;
        target.normal_velocity = 0.0;
        target.base_separation = 0.0;
        target.feature_id = make_feature_id(src.pair);
        target.triangle_index = src.triangle_index;
        target.triangle_feature = src.triangle_feature;
        target.mesh_flags = src.mesh_flags;

        let mut matched_pt = false;
        if let Some(matched_idx) = best_index {
            let matched = &mut old_manifolds[matched_idx];
            for old_pt in &mut matched.points[..matched.point_count] {
                if target.feature_id == old_pt.feature_id && target.triangle_index == old_pt.triangle_index {
                    target.normal_impulse = old_pt.normal_impulse;
                    target.support_impulse = old_pt.support_impulse;
                    target.persisted = true;
                    old_pt.triangle_index = NULL_INDEX;
                    matched_pt = true;
                    break;
                }
            }
        }
        if !matched_pt {
            target.normal_impulse = 0.0;
            target.support_impulse = 0.0;
            target.persisted = false;
        }
    }

    let clear_end = prev_point_count.min(MAX_MANIFOLD_POINTS);
    if point_count < clear_end {
        for pt in &mut manifold.points[point_count..clear_end] {
            *pt = ManifoldPoint::default();
        }
    }
}

#[inline]
fn fill_material_mix(
    material_mix: &mut MeshMaterialMix,
    material_a: Material,
    xf_a: Transform,
    shape_b: &Shape,
    material_b: Material,
    xf_b: Transform,
) {
    material_mix.friction = mix_friction(material_a.friction, material_b.friction);
    material_mix.restitution = mix_restitution(material_a.restitution, material_b.restitution);

    let radius_b = match shape_b {
        Shape::Sphere(s) => s.radius,
        Shape::Capsule(c) => c.radius,
        Shape::Hull(h) => h.inner_radius,
        _ => 0.0,
    };
    material_mix.rolling_resistance = material_b.rolling_resistance * radius_b;

    let tangent_vel_a = rotate_vector(xf_a.q, material_a.tangent_velocity);
    let tangent_vel_b = rotate_vector(xf_b.q, material_b.tangent_velocity);
    material_mix.tangent_velocity = tangent_vel_a - tangent_vel_b;
}

/// Computes mesh/height-field contact manifolds for a concrete [`TriangleSource`] and writes them
/// directly into a contact's inline manifold (when one cluster results) or its overflow list.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_mesh_manifolds_direct<S: TriangleSource + ?Sized>(
    source_a: &S,
    material_a: Material,
    xf_a: Transform,
    shape_b: &Shape,
    material_b: Material,
    xf_b: Transform,
    world_bounds_b: Aabb,
    flags: u32,
    is_fast: bool,
    mesh_cache: &mut MeshContactCache,
    inline_manifold: &mut Manifold,
    manifold_count: &mut usize,
    multi_manifolds: &mut Option<Box<MultiManifolds>>,
    take_spare_list: fn() -> Option<Box<MultiManifolds>>,
    material_mix: &mut MeshMaterialMix,
) -> bool {
    let _span = tracing::trace_span!("mesh_contact").entered();

    MESH_SCRATCH.with_borrow_mut(|scratch| {
        refresh_cache(mesh_cache, source_a, xf_a, world_bounds_b, &mut scratch.entries);

        let transform_a_to_b = inv_mul_transforms(xf_b, xf_a);
        let enable_speculative = flags & ENABLE_SPECULATIVE_POINTS != 0;

        let cluster_count = collide_mesh_triangles(
            source_a,
            shape_b,
            transform_a_to_b,
            &mut mesh_cache.triangle_cache,
            enable_speculative,
            true,
            is_fast,
            MAX_MANIFOLDS,
            scratch,
        );

        if cluster_count == 0 {
            if *manifold_count > 0 {
                *inline_manifold = Manifold::default();
                if let Some(multi) = multi_manifolds.as_deref_mut() {
                    multi.0.clear();
                }
                *manifold_count = 0;
            }
            return false;
        }

        let old_count = (*manifold_count).min(MAX_MANIFOLDS);
        let matrix_b = make_matrix_from_quat(xf_b.q);
        let offset_a = xf_b.p - xf_a.p;
        let rest_offset = MESH_REST_OFFSET;
        let mut consumed = [false; MAX_MANIFOLDS];

        if cluster_count == 1 {
            let cm = &scratch.clusters[0];
            if old_count == 0 {
                write_cluster_manifold(
                    inline_manifold,
                    cm,
                    matrix_b,
                    offset_a,
                    rest_offset,
                    &mut [],
                    &mut consumed,
                );
            } else if old_count == 1 {
                let mut old_one = [*inline_manifold];
                write_cluster_manifold(
                    inline_manifold,
                    cm,
                    matrix_b,
                    offset_a,
                    rest_offset,
                    &mut old_one,
                    &mut consumed,
                );
            } else if let Some(multi) = multi_manifolds.as_deref_mut() {
                write_cluster_manifold(
                    inline_manifold,
                    cm,
                    matrix_b,
                    offset_a,
                    rest_offset,
                    &mut multi.0[..old_count],
                    &mut consumed,
                );
                multi.0.clear();
            } else {
                write_cluster_manifold(
                    inline_manifold,
                    cm,
                    matrix_b,
                    offset_a,
                    rest_offset,
                    &mut [],
                    &mut consumed,
                );
            }
            *manifold_count = 1;
        } else {
            let old_manifolds = &mut scratch.old_manifolds;
            old_manifolds.clear();
            if old_count == 1 {
                old_manifolds.push(*inline_manifold);
            } else if old_count > 1
                && let Some(multi) = multi_manifolds.as_deref()
            {
                old_manifolds.extend_from_slice(&multi.0[..old_count]);
            }

            let multi = multi_manifolds.get_or_insert_with(|| take_spare_list().unwrap_or_default());
            if multi.0.len() < cluster_count {
                multi.0.resize(cluster_count, Manifold::default());
            } else {
                multi.0.truncate(cluster_count);
            }

            for (i, cm) in scratch.clusters[..cluster_count].iter().enumerate() {
                write_cluster_manifold(
                    &mut multi.0[i],
                    cm,
                    matrix_b,
                    offset_a,
                    rest_offset,
                    old_manifolds,
                    &mut consumed,
                );
            }
            *inline_manifold = multi.0[0];
            *manifold_count = cluster_count;
        }

        fill_material_mix(material_mix, material_a, xf_a, shape_b, material_b, xf_b);
        true
    })
}

/// [`compute_mesh_manifolds`] with explicit working storage.
#[allow(clippy::too_many_arguments)]
fn compute_mesh_manifolds_with<S: TriangleSource + ?Sized>(
    source_a: &S,
    material_a: Material,
    xf_a: Transform,
    shape_b: &Shape,
    material_b: Material,
    xf_b: Transform,
    world_bounds_b: Aabb,
    flags: u32,
    is_fast: bool,
    mesh_cache: &mut MeshContactCache,
    manifolds: &mut Vec<Manifold>,
    material_mix: &mut MeshMaterialMix,
    scratch: &mut MeshScratch,
) -> bool {
    refresh_cache(mesh_cache, source_a, xf_a, world_bounds_b, &mut scratch.entries);

    let transform_a_to_b = inv_mul_transforms(xf_b, xf_a);
    let enable_speculative = flags & ENABLE_SPECULATIVE_POINTS != 0;

    let cluster_count = collide_mesh_triangles(
        source_a,
        shape_b,
        transform_a_to_b,
        &mut mesh_cache.triangle_cache,
        enable_speculative,
        true,
        is_fast,
        MAX_MANIFOLDS,
        scratch,
    );

    if cluster_count == 0 {
        manifolds.clear();
        return false;
    }

    let old_count = manifolds.len().min(MAX_MANIFOLDS);
    let old_manifolds = &mut scratch.old_manifolds;
    old_manifolds.clear();
    old_manifolds.extend_from_slice(&manifolds[..old_count]);

    manifolds.clear();
    manifolds.resize(cluster_count, Manifold::default());

    let mut consumed = [false; MAX_MANIFOLDS];
    let matrix_b = make_matrix_from_quat(xf_b.q);
    let offset_a = xf_b.p - xf_a.p;
    let rest_offset = MESH_REST_OFFSET;

    for (i, cm) in scratch.clusters[..cluster_count].iter().enumerate() {
        write_cluster_manifold(
            &mut manifolds[i],
            cm,
            matrix_b,
            offset_a,
            rest_offset,
            old_manifolds,
            &mut consumed,
        );
    }

    fill_material_mix(material_mix, material_a, xf_a, shape_b, material_b, xf_b);
    true
}

/// Standalone helper to collide any [`TriangleSource`] against a convex [`Shape`] without a
/// persistent contact cache (`b3CollideMeshAndShape`).
pub fn collide_source_and_shape(
    source: &dyn TriangleSource,
    shape_b: &Shape,
    transform_b_to_a: Transform,
    enable_speculative: bool,
    handle_ghosts: bool,
) -> Vec<Manifold> {
    let shape_bounds = shape_b.compute_aabb(transform_b_to_a);
    let margin = Vec3::new(SPECULATIVE_DISTANCE, SPECULATIVE_DISTANCE, SPECULATIVE_DISTANCE);
    let query_bounds = Aabb {
        lower: shape_bounds.lower - margin,
        upper: shape_bounds.upper + margin,
    };

    let mut triangle_caches = Vec::new();
    source.visit_overlap_ids(query_bounds, &mut |tri_id| {
        triangle_caches.push(TriangleCacheEntry {
            triangle_index: tri_id,
            cache: ContactCache::default(),
        });
        true
    });

    let transform_a_to_b = invert_transform(transform_b_to_a);
    let mut scratch = MESH_SCRATCH.take();
    let cluster_count = collide_mesh_triangles(
        source,
        shape_b,
        transform_a_to_b,
        &mut triangle_caches,
        enable_speculative,
        handle_ghosts,
        false,
        MAX_MANIFOLDS,
        &mut scratch,
    );
    let clusters = &scratch.clusters[..cluster_count];

    let matrix_b = make_matrix_from_quat(transform_b_to_a.q);
    let rest_offset = MESH_REST_OFFSET;
    let mut out = Vec::with_capacity(clusters.len());

    for cluster in clusters {
        let mut manifold = Manifold {
            normal: mul_mv(matrix_b, cluster.manifold_normal),
            point_count: cluster.points.len(),
            ..Manifold::default()
        };
        for (j, src) in cluster.points.iter().enumerate() {
            let target = &mut manifold.points[j];
            target.anchor_b = mul_mv(matrix_b, src.point);
            target.anchor_a = target.anchor_b + transform_b_to_a.p;
            target.separation = src.separation - rest_offset;
            target.feature_id = make_feature_id(src.pair);
            target.triangle_index = src.triangle_index;
            target.triangle_feature = src.triangle_feature;
            target.mesh_flags = src.mesh_flags;
        }
        out.push(manifold);
    }

    MESH_SCRATCH.set(scratch);
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::geom::mesh::{Mesh, MeshData};
    use crate::narrow::hull::{Capsule, Sphere};

    #[test]
    fn folded_back_edge_keeps_nonflat_tolerance() {
        use crate::geom::mesh::MeshDef;
        let vertices = [Vec3::ZERO, Vec3::new(0.0, 0.0, 1.0), Vec3::new(1.0, 0.0, 0.0)];
        let mesh = Mesh::build(&MeshDef::new(&vertices, &[0, 1, 2, 0, 2, 1])).expect("valid test fixture");
        let tri = mesh.triangle_by_id(0).expect("valid test fixture");
        let mut owner = NULL_INDEX;
        let result = test_neighbors(
            &mesh,
            0,
            &tri.vertices,
            Matrix3::IDENTITY,
            TriangleFeature::Edge1,
            normalize(Vec3::new(0.005, 1.0, 0.0)),
            &mut owner,
        );
        assert_eq!(result, NeighborResult::Admit);
    }

    #[test]
    fn ridge_valley_and_boundary_have_expected_ownership() {
        use crate::geom::mesh::MeshDef;
        for h in [-1.0, 1.0] {
            let vertices = [
                Vec3::new(0.0, 0.0, -1.0),
                Vec3::new(-1.0, h, 0.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec3::new(1.0, h, 0.0),
            ];
            let data = Arc::new(
                MeshData::build(&MeshDef::new(&vertices, &[0, 1, 2, 0, 2, 3])).expect("valid test fixture"),
            );
            for scale in [Vec3::new(1.0, 1.0, 1.0), Vec3::new(-2.0, 0.5, 3.0)] {
                let mesh = Mesh::with_scale(data.clone(), scale).expect("valid test fixture");
                let tri = mesh.triangle_by_id(0).expect("valid test fixture");
                let edge = if scale.x < 0.0 {
                    TriangleFeature::Edge1
                } else {
                    TriangleFeature::Edge3
                };
                let mut owner = NULL_INDEX;
                assert_eq!(
                    test_neighbors(
                        &mesh,
                        0,
                        &tri.vertices,
                        Matrix3::IDENTITY,
                        edge,
                        Vec3::new(0.0, 1.0, 0.0),
                        &mut owner
                    ),
                    if h < 0.0 {
                        NeighborResult::Admit
                    } else {
                        NeighborResult::Snap
                    }
                );
            }
        }
        let vertices = [Vec3::ZERO, Vec3::new(0.0, 0.0, 1.0), Vec3::new(1.0, 0.0, 0.0)];
        let mesh = Mesh::build(&MeshDef::new(&vertices, &[0, 1, 2])).expect("valid test fixture");
        let mut owner = NULL_INDEX;
        assert_eq!(
            test_neighbors(
                &mesh,
                0,
                &vertices,
                Matrix3::IDENTITY,
                TriangleFeature::Edge1,
                Vec3::new(0.0, -1.0, 0.0),
                &mut owner
            ),
            NeighborResult::Drop
        );
    }

    #[test]
    fn saddle_fan_rejects_a_ghost_vertical_vertex_normal() {
        use crate::geom::mesh::MeshDef;
        let vertices = [
            Vec3::ZERO,
            Vec3::new(1.0, 1.0, 0.0),
            Vec3::new(0.0, -1.0, -1.0),
            Vec3::new(-1.0, 1.0, 0.0),
            Vec3::new(0.0, -1.0, 1.0),
        ];
        let data = Arc::new(
            MeshData::build(&MeshDef::new(&vertices, &[0, 1, 2, 0, 2, 3, 0, 3, 4, 0, 4, 1]))
                .expect("valid test fixture"),
        );
        for scale in [Vec3::new(1.0, 1.0, 1.0), Vec3::new(-2.0, 0.5, 3.0)] {
            let mesh = Mesh::with_scale(data.clone(), scale).expect("valid test fixture");
            for id in 0..4 {
                let tri = mesh.triangle_by_id(id).expect("valid test fixture");
                let corner = tri
                    .vertices
                    .iter()
                    .position(|&v| v == Vec3::ZERO)
                    .expect("valid test fixture");
                assert!(!mesh.is_convex_vertex(id, corner));
                assert!(!mesh.is_in_vertex_cone(id, corner, Vec3::new(0.0, 1.0, 0.0), NEIGHBOR_TOLERANCE));
                let feature = [
                    TriangleFeature::Vertex1,
                    TriangleFeature::Vertex2,
                    TriangleFeature::Vertex3,
                ][corner];
                let mut owner = NULL_INDEX;
                assert_eq!(
                    test_neighbors(
                        &mesh,
                        id,
                        &tri.vertices,
                        Matrix3::IDENTITY,
                        feature,
                        Vec3::new(0.0, 1.0, 0.0),
                        &mut owner
                    ),
                    NeighborResult::Skip
                );
            }
        }
    }

    #[test]
    fn height_hole_exposes_boundary_without_phantom_contacts() {
        use crate::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
        use crate::geom::tri_source::{HEIGHT_FIELD_HOLE, HeightField};
        let grid = HeightGrid::new(
            GridFrame::default(),
            HeightInterp::two_triangle(Diagonal::Rising),
            3,
            2,
            vec![0.0; 6],
        )
        .expect("valid test fixture");
        let floor =
            HeightField::with_materials(grid, vec![0, HEIGHT_FIELD_HOLE]).expect("valid test fixture");
        assert!(floor.triangle_by_id(2).is_none());
        let tri = floor.triangle_by_id(0).expect("valid test fixture");
        assert!(floor.neighbor_normal(0, 2).is_none());
        let mut owner = NULL_INDEX;
        assert_eq!(
            test_neighbors(
                &floor,
                0,
                &tri.vertices,
                Matrix3::IDENTITY,
                TriangleFeature::Edge3,
                Vec3::new(0.0, -1.0, 0.0),
                &mut owner
            ),
            NeighborResult::Drop
        );
        let sphere = Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: 0.1,
        });
        assert!(
            collide_source_and_shape(
                &floor,
                &sphere,
                Transform::from_translation(Vec3::new(1.5, 0.09, 0.5)),
                true,
                true
            )
            .is_empty()
        );
    }

    #[test]
    fn moving_source_refreshes_stationary_body_candidates() {
        use crate::geom::mesh::MeshDef;
        let vertices = [
            Vec3::new(-1.0, 0.0, -1.0),
            Vec3::new(-1.0, 0.0, 1.0),
            Vec3::new(1.0, 0.0, -1.0),
            Vec3::new(9.0, 0.0, -1.0),
            Vec3::new(9.0, 0.0, 1.0),
            Vec3::new(11.0, 0.0, -1.0),
        ];
        let mesh = Mesh::build(&MeshDef::new(&vertices, &[0, 1, 2, 3, 4, 5])).expect("valid test fixture");
        let local_body = Aabb {
            lower: Vec3::new(-0.6, -0.1, -0.6),
            upper: Vec3::new(-0.4, 0.6, -0.4),
        };
        let child_pose = Transform {
            p: Vec3::new(4.0, 0.0, 3.0),
            q: crate::linalg::Quaternion::from_axis_angle(
                Vec3::new(0.0, 1.0, 0.0),
                0.7,
                &crate::PortableTrig,
            ),
        };
        for initial in [Transform::IDENTITY, child_pose] {
            let body = transform_aabb(initial, local_body);
            let mut entries = Vec::new();
            let mut cache = MeshContactCache::default();
            refresh_cache(&mut cache, &mesh, initial, body, &mut entries);
            assert_eq!(cache.triangle_cache.len(), 1);
            let old_id = cache.triangle_cache[0].triangle_index;
            let moved = Transform {
                p: initial.apply(Vec3::new(-10.0, 0.0, 0.0)),
                q: initial.q,
            };
            refresh_cache(&mut cache, &mesh, moved, body, &mut entries);
            assert_eq!(cache.triangle_cache.len(), 1);
            assert_ne!(cache.triangle_cache[0].triangle_index, old_id);
            let bytes = crate::state::snapshot(&cache, 0).expect("valid test fixture");
            assert_eq!(
                crate::state::restore::<MeshContactCache>(&bytes)
                    .expect("valid test fixture")
                    .1,
                cache
            );
            let shape = Shape::Sphere(Sphere {
                center: Vec3::ZERO,
                radius: 0.5,
            });
            let mut manifolds = Vec::new();
            let mut mix = MeshMaterialMix::default();
            assert!(compute_mesh_manifolds(
                &mesh,
                Material::default(),
                moved,
                &shape,
                Material::default(),
                Transform {
                    p: initial.apply(Vec3::new(-0.5, 0.49, -0.5)),
                    q: initial.q
                },
                body,
                ENABLE_SPECULATIVE_POINTS,
                false,
                &mut cache,
                &mut manifolds,
                &mut mix
            ));
            assert!(manifolds.iter().any(|m| m.normal.y > 0.99));
        }
    }

    #[test]
    fn box_on_fine_flat_mesh_clusters_to_one_upward_manifold() {
        let data = MeshData::create_grid(16, 16, 0.25, 1, true).expect("grid mesh");
        let mesh = Mesh::from_data(Arc::new(data));
        let box_shape = Shape::Hull(Hull::make_box(1.0, 0.5, 1.0));
        let xf = Transform::from_translation(Vec3::new(0.0, 0.5, 0.0));
        let manifolds = collide_source_and_shape(&mesh, &box_shape, xf, true, true);
        assert_eq!(manifolds.len(), 1);
        assert!(manifolds[0].point_count >= 3 && manifolds[0].point_count <= 4);
        assert!(abs_f(manifolds[0].normal.y - 1.0) < 1e-4);
    }

    #[test]
    fn sphere_sliding_over_seam_has_no_ghost_horizontal_normal() {
        let data = MeshData::create_grid(8, 8, 1.0, 1, true).expect("grid mesh");
        let mesh = Mesh::from_data(Arc::new(data));
        let sphere = Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        });
        for i in 0..=20 {
            let x = -2.0 + 0.2 * i as f32;
            let xf = Transform::from_translation(Vec3::new(x, 0.49, 0.0));
            let manifolds = collide_source_and_shape(&mesh, &sphere, xf, true, true);
            assert!(!manifolds.is_empty(), "sphere missed contact at x={x}");
            for m in &manifolds {
                assert!(
                    abs_f(m.normal.x) < 1e-4,
                    "ghost normal x={} at x={}",
                    m.normal.x,
                    x
                );
                assert!(
                    abs_f(m.normal.z) < 1e-4,
                    "ghost normal z={} at x={}",
                    m.normal.z,
                    x
                );
                assert!(m.normal.y > 0.999);
            }
        }
    }

    #[test]
    fn snapped_capsule_points_carry_the_face_feature() {
        let data = MeshData::create_grid(4, 4, 1.0, 1, true).expect("grid mesh");
        let mesh = Mesh::from_data(Arc::new(data));
        // A steep axis that pierces the surface: near an inner edge the closest feature is the edge,
        // and the flat neighbor turns that contact into a face contact.
        let capsule = Shape::Capsule(Capsule {
            center1: Vec3::new(-0.05, -0.2, 0.0),
            center2: Vec3::new(0.05, 0.6, 0.0),
            radius: 0.25,
        });
        let mut snapped = 0;
        for i in 0..=40 {
            let x = -1.0 + 0.05 * i as f32;
            let xf = Transform::from_translation(Vec3::new(x, 0.0, 0.3));
            for m in collide_source_and_shape(&mesh, &capsule, xf, true, true) {
                for pt in &m.points[..m.point_count] {
                    if pt.mesh_flags & MESH_CONTACT_SNAPPED != 0 {
                        snapped += 1;
                        assert_eq!(
                            pt.triangle_feature,
                            TriangleFeature::TriangleFace as u8,
                            "snapped point keeps an edge or vertex feature at x={x}"
                        );
                    }
                }
            }
        }
        assert!(snapped > 0, "no capsule contact was snapped to a face");
    }

    #[test]
    fn compute_mesh_manifolds_direct_matches_reference_single_and_multi() {
        // Test both a flat grid (1 manifold) and a 90-degree corner mesh (2 manifolds),
        // including shrinking point count and transitioning between 0, 1, and >1 manifolds.
        let flat_data = MeshData::create_grid(8, 8, 0.5, 1, true).expect("grid mesh");
        let flat_mesh = Mesh::from_data(Arc::new(flat_data));

        // L-shaped floor + vertical wall to trigger 2 simultaneous manifolds.
        use crate::geom::mesh::MeshDef;
        let verts = [
            Vec3::new(-2.0, 0.0, -2.0),
            Vec3::new(2.0, 0.0, -2.0),
            Vec3::new(2.0, 0.0, 2.0),
            Vec3::new(-2.0, 0.0, 2.0),
            Vec3::new(2.0, 2.0, -2.0),
            Vec3::new(2.0, 2.0, 2.0),
        ];
        let indices = [0, 3, 2, 0, 2, 1, 1, 2, 5, 1, 5, 4];
        let corner_mesh = Mesh::build(&MeshDef::new(&verts, &indices)).expect("corner mesh");

        let box_shape = Shape::Hull(Hull::make_box(0.5, 0.5, 0.5));
        let poses = [
            Transform::from_translation(Vec3::new(0.0, 0.49, 0.0)),
            Transform::from_translation(Vec3::new(1.51, 0.49, 0.0)),
            Transform::from_translation(Vec3::new(1.50, 0.49, 0.1)),
            Transform::from_translation(Vec3::new(0.0, 0.49, 0.0)),
            Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)),
            Transform::from_translation(Vec3::new(1.51, 0.49, 0.0)),
        ];

        for mesh in [&flat_mesh, &corner_mesh] {
            let mut ref_cache = MeshContactCache::default();
            let mut dir_cache = MeshContactCache::default();
            let mut ref_manifolds = Vec::new();
            let mut inline_m = Manifold::default();
            let mut m_count = 0usize;
            let mut multi: Option<Box<MultiManifolds>> = None;

            for &xf_b in &poses {
                let bounds_b = box_shape.compute_aabb(xf_b).inflate(SPECULATIVE_DISTANCE);
                let mut ref_mix = MeshMaterialMix::default();
                let mut dir_mix = MeshMaterialMix::default();

                let ref_hit = compute_mesh_manifolds(
                    mesh,
                    Material::default(),
                    Transform::IDENTITY,
                    &box_shape,
                    Material::default(),
                    xf_b,
                    bounds_b,
                    ENABLE_SPECULATIVE_POINTS,
                    false,
                    &mut ref_cache,
                    &mut ref_manifolds,
                    &mut ref_mix,
                );
                let dir_hit = compute_mesh_manifolds_direct(
                    mesh,
                    Material::default(),
                    Transform::IDENTITY,
                    &box_shape,
                    Material::default(),
                    xf_b,
                    bounds_b,
                    ENABLE_SPECULATIVE_POINTS,
                    false,
                    &mut dir_cache,
                    &mut inline_m,
                    &mut m_count,
                    &mut multi,
                    || None,
                    &mut dir_mix,
                );

                assert_eq!(ref_hit, dir_hit);
                assert_eq!(ref_cache, dir_cache);
                assert_eq!(ref_mix, dir_mix);
                assert_eq!(ref_manifolds.len(), m_count);
                if m_count == 1 {
                    assert_eq!(ref_manifolds[0], inline_m);
                } else if m_count > 1 {
                    let slice = &multi.as_ref().expect("multi present").0[..m_count];
                    assert_eq!(ref_manifolds.as_slice(), slice);
                    assert_eq!(ref_manifolds[0], inline_m);
                } else {
                    assert_eq!(inline_m, Manifold::default());
                }
            }
        }
    }

    #[test]
    fn wide_transform_cull_and_planes_match_scalar_bit_for_bit() {
        use crate::solver::wide::lanes::{ScalarW4, ScalarW8};

        let data = MeshData::create_wave(12, 12, 0.5, 0.35, 1.0, 1.0).expect("wave mesh");
        let mesh = Mesh::from_data(Arc::new(data));
        let hull = Hull::make_box(0.7, 0.45, 0.6);
        let q = crate::linalg::Quaternion::from_axis_angle(
            normalize(Vec3::new(0.3, 1.0, -0.4)),
            0.85,
            &crate::PortableTrig,
        );
        let xf = Transform {
            p: Vec3::new(-0.25, -0.35, 0.15),
            q,
        };
        let rot = make_matrix_from_quat(xf.q);
        let spec = SPECULATIVE_DISTANCE;

        let mut base_entries = Vec::new();
        mesh.visit_overlap_ids(
            Aabb {
                lower: Vec3::new(-2.0, -2.0, -2.0),
                upper: Vec3::new(2.0, 2.0, 2.0),
            },
            &mut |id| {
                base_entries.push(TriangleCacheEntry {
                    triangle_index: id,
                    cache: ContactCache {
                        sat: SatCache {
                            separation: -0.01,
                            kind: SeparatingFeature::FaceAxisA as u8,
                            index_a: 0,
                            index_b: 1,
                            hit: 1,
                        },
                        simplex: SimplexCache::default(),
                    },
                });
                true
            },
        );
        assert!(base_entries.len() > 20);

        // Reference scalar transform + AABB cull + plane.
        let mut ref_entries = base_entries.clone();
        let mut ref_survivors = Vec::new();
        for (idx, entry) in ref_entries.iter_mut().enumerate() {
            let Some(verts) = mesh.triangle_vertices_by_id(entry.triangle_index) else {
                continue;
            };
            let v0 = mul_mv(rot, verts[0]) + xf.p;
            let v1 = mul_mv(rot, verts[1]) + xf.p;
            let v2 = mul_mv(rot, verts[2]) + xf.p;
            let lower_x = min_f(v0.x, min_f(v1.x, v2.x)) - spec;
            let lower_y = min_f(v0.y, min_f(v1.y, v2.y)) - spec;
            let lower_z = min_f(v0.z, min_f(v1.z, v2.z)) - spec;
            let upper_x = max_f(v0.x, max_f(v1.x, v2.x)) + spec;
            let upper_y = max_f(v0.y, max_f(v1.y, v2.y)) + spec;
            let upper_z = max_f(v0.z, max_f(v1.z, v2.z)) + spec;
            let separated = upper_x < hull.aabb.lower.x
                || lower_x > hull.aabb.upper.x
                || upper_y < hull.aabb.lower.y
                || lower_y > hull.aabb.upper.y
                || upper_z < hull.aabb.lower.z
                || lower_z > hull.aabb.upper.z;
            if separated {
                entry.cache.sat = SatCache::default();
                continue;
            }
            ref_survivors.push((idx, [v0, v1, v2], make_plane_from_points(v0, v1, v2)));
        }
        assert!(!ref_survivors.is_empty() && ref_survivors.len() < base_entries.len());

        let check =
            |label: &str, got_entries: &[TriangleCacheEntry], got_survivors: &[(usize, [Vec3; 3], Plane)]| {
                assert_eq!(got_entries, ref_entries.as_slice(), "{label}: entries");
                assert_eq!(got_survivors.len(), ref_survivors.len(), "{label}: len");
                for (i, (r, g)) in ref_survivors.iter().zip(got_survivors.iter()).enumerate() {
                    assert_eq!(r.0, g.0, "{label} [{i}] idx");
                    for k in 0..3 {
                        assert_eq!(r.1[k].x.to_bits(), g.1[k].x.to_bits(), "{label} [{i}] v{k}.x");
                        assert_eq!(r.1[k].y.to_bits(), g.1[k].y.to_bits(), "{label} [{i}] v{k}.y");
                        assert_eq!(r.1[k].z.to_bits(), g.1[k].z.to_bits(), "{label} [{i}] v{k}.z");
                    }
                    assert_eq!(r.2.normal.x.to_bits(), g.2.normal.x.to_bits(), "{label} [{i}] nx");
                    assert_eq!(r.2.normal.y.to_bits(), g.2.normal.y.to_bits(), "{label} [{i}] ny");
                    assert_eq!(r.2.normal.z.to_bits(), g.2.normal.z.to_bits(), "{label} [{i}] nz");
                    assert_eq!(r.2.offset.to_bits(), g.2.offset.to_bits(), "{label} [{i}] off");
                }
            };

        let mut e4 = base_entries.clone();
        let mut s4 = Vec::new();
        transform_cull_and_planes_hull_wide::<ScalarW4, _>(
            &mesh, rot, xf.p, hull.aabb, spec, &mut e4, &mut s4,
        );
        check("ScalarW4", &e4, &s4);

        let mut e8 = base_entries.clone();
        let mut s8 = Vec::new();
        transform_cull_and_planes_hull_wide::<ScalarW8, _>(
            &mesh, rot, xf.p, hull.aabb, spec, &mut e8, &mut s8,
        );
        check("ScalarW8", &e8, &s8);

        // det-scan: allow(arch_cfg): test SSE2 and AVX2 transform/cull/plane parity on x86_64
        #[cfg(target_arch = "x86_64")]
        {
            let mut es = base_entries.clone();
            let mut ss = Vec::new();
            transform_cull_and_planes_hull_wide::<Sse2W4, _>(
                &mesh, rot, xf.p, hull.aabb, spec, &mut es, &mut ss,
            );
            check("Sse2W4", &es, &ss);

            if is_avx2_available() {
                #[target_feature(enable = "avx2")]
                #[allow(unsafe_code)]
                // SAFETY: called only after `is_avx2_available()` returns true.
                unsafe fn run_avx2(
                    mesh: &Mesh,
                    rot: Matrix3,
                    p: Vec3,
                    aabb: Aabb,
                    spec: f32,
                    entries: &mut [TriangleCacheEntry],
                    out: &mut Vec<(usize, [Vec3; 3], Plane)>,
                ) {
                    use crate::solver::wide::lanes::avx2::Avx2W8;
                    transform_cull_and_planes_hull_wide::<Avx2W8, _>(mesh, rot, p, aabb, spec, entries, out);
                }
                let mut ea = base_entries.clone();
                let mut sa = Vec::new();
                // SAFETY: guarded by `is_avx2_available()` above.
                #[allow(unsafe_code)]
                unsafe {
                    run_avx2(&mesh, rot, xf.p, hull.aabb, spec, &mut ea, &mut sa);
                }
                check("Avx2W8", &ea, &sa);
            }
        }

        // det-scan: allow(arch_cfg): test NEON transform/cull/plane parity on aarch64
        #[cfg(target_arch = "aarch64")]
        {
            let mut en = base_entries.clone();
            let mut sn = Vec::new();
            transform_cull_and_planes_hull_wide::<NeonW4, _>(
                &mesh, rot, xf.p, hull.aabb, spec, &mut en, &mut sn,
            );
            check("NeonW4", &en, &sn);
        }
    }
}
