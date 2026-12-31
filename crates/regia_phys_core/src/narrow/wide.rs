// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/convex_manifold_wide.inl, MIT licence.
//! Wide SIMD convex hull separating-axis test (SAT), bit-identical to
//! [`super::convex::collide_hulls`].
//!
//! Uses the crate-internal `SimdWide` abstraction to vectorize face-dot evaluation, vertex support
//! searches (with embedded low-mantissa vertex indices), frame transforms and the Gauss-map edge
//! pair crossing loop across 4 or 8 lanes.

use std::cell::RefCell;

use super::convex::{collide_hulls_with_sat, filter_edge_candidates, test_edge_candidate_sorted};
use super::hull::{Hull, MAX_HULL_FACES, MAX_HULL_HALF_EDGES, MAX_HULL_VERTICES};
use super::manifold::{AxisQuery, LocalManifold, SatCache, SeparatingAxis, SeparatingFeature};
use super::vec_math::{
    LINEAR_SLOP, Matrix3, PARALLEL_EDGE_TOL, SPECULATIVE_DISTANCE, Transform, Vec3, abs_f, abs_v, dot,
    inv_mul_mv, length, make_matrix_from_quat, max_f, min_f, mul_mv,
};
use crate::solver::wide::lanes::{MAX_SIMD_WIDTH, SimdWide, Vec3W};

// det-scan: allow(arch_cfg): scalar fallback import for non-x86_64/aarch64 targets
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
use crate::solver::wide::lanes::ScalarW4;

// det-scan: allow(arch_cfg): platform seam for wide SAT SIMD dispatch on x86_64
#[cfg(target_arch = "x86_64")]
use crate::solver::wide::lanes::is_avx2_available;
// det-scan: allow(arch_cfg): platform seam for wide SAT SIMD dispatch on x86_64
#[cfg(target_arch = "x86_64")]
use crate::solver::wide::lanes::sse2::Sse2W4;
// det-scan: allow(arch_cfg): platform seam for wide SAT SIMD dispatch on aarch64
#[cfg(target_arch = "aarch64")]
use crate::solver::wide::lanes::neon::NeonW4;

const NULL_INDEX: i32 = -1;
const HULL_BIT_COUNT: u32 = 7;
const EDGE_PROBE_MIN_TESTS: usize = 10;
const MAX_HULL_FULL_EDGES: usize = MAX_HULL_HALF_EDGES / 2 + 1;
const NV: usize = MAX_HULL_VERTICES + MAX_SIMD_WIDTH;
const NF: usize = MAX_HULL_FACES + MAX_SIMD_WIDTH;
const NE: usize = MAX_HULL_FULL_EDGES + MAX_SIMD_WIDTH;

/// Reusable SoA buffers for [`compute_separating_axis_wide`], kept per thread so hull-hull SAT
/// does not zero ~28 KiB of stack arrays on every call.
struct WideSatScratch {
    vx_b: [f32; NV],
    vy_b: [f32; NV],
    vz_b: [f32; NV],
    nx_a: [f32; NF],
    ny_a: [f32; NF],
    nz_a: [f32; NF],
    dot_a: [f32; NF],
    vx_a: [f32; NV],
    vy_a: [f32; NV],
    vz_a: [f32; NV],
    nx_b: [f32; NF],
    ny_b: [f32; NF],
    nz_b: [f32; NF],
    dot_b: [f32; NF],
    edge_indices_a: [usize; NE],
    edge_indices_b: [usize; MAX_HULL_FULL_EDGES],
    plane_dot_a: [f32; NF],
    plane_dot_b: [f32; NF],
    b_fn_x: [f32; NF],
    b_fn_y: [f32; NF],
    b_fn_z: [f32; NF],
    b_w_x: [f32; NV],
    b_w_y: [f32; NV],
    b_w_z: [f32; NV],
    a_n0_x: [f32; NE],
    a_n0_y: [f32; NE],
    a_n0_z: [f32; NE],
    a_n1_x: [f32; NE],
    a_n1_y: [f32; NE],
    a_n1_z: [f32; NE],
    a_dx: [f32; NE],
    a_dy: [f32; NE],
    a_dz: [f32; NE],
    a_v0_x: [f32; NE],
    a_v0_y: [f32; NE],
    a_v0_z: [f32; NE],
    a_tol: [f32; NE],
}

impl Default for WideSatScratch {
    fn default() -> Self {
        Self {
            vx_b: [0.0; NV],
            vy_b: [0.0; NV],
            vz_b: [0.0; NV],
            nx_a: [0.0; NF],
            ny_a: [0.0; NF],
            nz_a: [0.0; NF],
            dot_a: [0.0; NF],
            vx_a: [0.0; NV],
            vy_a: [0.0; NV],
            vz_a: [0.0; NV],
            nx_b: [0.0; NF],
            ny_b: [0.0; NF],
            nz_b: [0.0; NF],
            dot_b: [0.0; NF],
            edge_indices_a: [0; NE],
            edge_indices_b: [0; MAX_HULL_FULL_EDGES],
            plane_dot_a: [0.0; NF],
            plane_dot_b: [0.0; NF],
            b_fn_x: [0.0; NF],
            b_fn_y: [0.0; NF],
            b_fn_z: [0.0; NF],
            b_w_x: [0.0; NV],
            b_w_y: [0.0; NV],
            b_w_z: [0.0; NV],
            a_n0_x: [0.0; NE],
            a_n0_y: [0.0; NE],
            a_n0_z: [0.0; NE],
            a_n1_x: [0.0; NE],
            a_n1_y: [0.0; NE],
            a_n1_z: [0.0; NE],
            a_dx: [0.0; NE],
            a_dy: [0.0; NE],
            a_dz: [0.0; NE],
            a_v0_x: [0.0; NE],
            a_v0_y: [0.0; NE],
            a_v0_z: [0.0; NE],
            a_tol: [0.0; NE],
        }
    }
}

thread_local! {
    static WIDE_SAT_SCRATCH: RefCell<WideSatScratch> = RefCell::default();
}

#[inline(always)]
fn round_up_wide(count: usize, lanes: usize) -> usize {
    (count + lanes - 1) & !(lanes - 1)
}

#[inline(always)]
fn checked_index(i: i32, len: usize) -> Option<usize> {
    if i < 0 {
        return None;
    }
    let idx = i as usize;
    if idx < len { Some(idx) } else { None }
}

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

#[inline(always)]
fn store_v3<W: SimdWide>(x: &mut [f32], y: &mut [f32], z: &mut [f32], offset: usize, v: Vec3W<W>) {
    W::store(&mut x[offset..], v.x);
    W::store(&mut y[offset..], v.y);
    W::store(&mut z[offset..], v.z);
}

#[inline(always)]
fn pack_points_soa(points: &[Vec3], x: &mut [f32; NV], y: &mut [f32; NV], z: &mut [f32; NV], wide_n: usize) {
    for (i, &p) in points.iter().enumerate() {
        x[i] = p.x;
        y[i] = p.y;
        z[i] = p.z;
    }
    if !points.is_empty() {
        let p0 = points[0];
        for i in points.len()..wide_n {
            x[i] = p0.x;
            y[i] = p0.y;
            z[i] = p0.z;
        }
    }
}

#[inline(always)]
fn pack_normals_soa(hull: &Hull, x: &mut [f32; NF], y: &mut [f32; NF], z: &mut [f32; NF], wide_n: usize) {
    for (i, plane) in hull.planes.iter().enumerate() {
        x[i] = plane.normal.x;
        y[i] = plane.normal.y;
        z[i] = plane.normal.z;
    }
    if !hull.planes.is_empty() {
        let n0 = hull.planes[0].normal;
        for i in hull.planes.len()..wide_n {
            x[i] = n0.x;
            y[i] = n0.y;
            z[i] = n0.z;
        }
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn negative_transform_from_soa<W: SimdWide>(
    r: Matrix3,
    p: Vec3,
    in_x: &[f32],
    in_y: &[f32],
    in_z: &[f32],
    n: usize,
    out_x: &mut [f32],
    out_y: &mut [f32],
    out_z: &mut [f32],
    is_point: bool,
) {
    let r0: Vec3W<W> = Vec3W {
        x: W::splat(r.cx.x),
        y: W::splat(r.cy.x),
        z: W::splat(r.cz.x),
    };
    let r1: Vec3W<W> = Vec3W {
        x: W::splat(r.cx.y),
        y: W::splat(r.cy.y),
        z: W::splat(r.cz.y),
    };
    let r2: Vec3W<W> = Vec3W {
        x: W::splat(r.cx.z),
        y: W::splat(r.cy.z),
        z: W::splat(r.cz.z),
    };
    let t = if is_point { splat_v3::<W>(p) } else { Vec3W::zero() };

    let mut i = 0;
    while i < n {
        let v = load_v3::<W>(in_x, in_y, in_z, i);
        let mut out: Vec3W<W> = Vec3W {
            x: r0.dot(v),
            y: r1.dot(v),
            z: r2.dot(v),
        };
        if is_point {
            out = out.add(t);
        }
        let neg: Vec3W<W> = Vec3W {
            x: W::neg(out.x),
            y: W::neg(out.y),
            z: W::neg(out.z),
        };
        store_v3::<W>(out_x, out_y, out_z, i, neg);
        i += W::LANES;
    }
}

/// [`get_support_wide`] over the `n` real points only, one at a time and with the same tie rule.
#[cold]
fn get_support_unpadded(
    normal: Vec3,
    vx: &[f32],
    vy: &[f32],
    vz: &[f32],
    n: usize,
    bias: f32,
) -> (f32, usize) {
    let mask = (1u32 << HULL_BIT_COUNT) - 1;
    let dot_at = |i: usize| normal.x * vx[i] + normal.y * vy[i] + normal.z * vz[i];
    let mut min_value = f32::INFINITY;
    for i in 0..n {
        let value = bias - dot_at(i);
        let augmented = f32::from_bits((value.to_bits() & !mask) | (i as u32 & mask));
        if augmented < min_value {
            min_value = augmented;
        }
    }
    let vi = (min_value.to_bits() & mask) as usize;
    (dot_at(vi), vi)
}

#[inline(always)]
fn get_support_wide<W: SimdWide>(
    normal: Vec3,
    vx: &[f32],
    vy: &[f32],
    vz: &[f32],
    wide_n: usize,
    n: usize,
    bias: f32,
) -> (f32, usize) {
    let normal_w = splat_v3::<W>(normal);
    let bias_w = W::splat(bias);
    let mut min_value = W::splat(f32::INFINITY);

    let mut i = 0;
    while i < wide_n {
        let v = load_v3::<W>(vx, vy, vz, i);
        let d = normal_w.dot(v);
        let value = W::sub(bias_w, d);
        let augmented = W::embed_index(value, i as i32, HULL_BIT_COUNT);
        min_value = W::min(min_value, augmented);
        i += W::LANES;
    }

    let vi = W::min_index(min_value, HULL_BIT_COUNT);
    let support = normal.x * vx[vi] + normal.y * vy[vi] + normal.z * vz[vi];
    if vi >= n {
        // Far from the origin the bias can round below a dot product, and among negative values the
        // embedded index prefers the highest lane: a copy of the first point in the padding.
        return get_support_unpadded(normal, vx, vy, vz, n, bias);
    }
    (support, vi)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn get_face_separation_wide<W: SimdWide>(
    direction: Vec3,
    plane_separation: f32,
    vx: &[f32],
    vy: &[f32],
    vz: &[f32],
    wide_n: usize,
    n: usize,
    center: Vec3,
    extents: Vec3,
) -> (f32, usize) {
    let bias = dot(direction, center) + 1.0625 * dot(abs_v(direction), extents);
    let (support, vertex_index) = get_support_wide::<W>(direction, vx, vy, vz, wide_n, n, bias);
    (plane_separation - support, vertex_index)
}

#[inline(always)]
fn get_face_dots_wide<W: SimdWide>(
    nx: &[f32],
    ny: &[f32],
    nz: &[f32],
    wide_faces: usize,
    d: Vec3,
    dots: &mut [f32; NF],
) {
    let d_w = splat_v3::<W>(d);
    let mut i = 0;
    while i < wide_faces {
        let m = load_v3::<W>(nx, ny, nz, i).dot(d_w);
        W::store(&mut dots[i..], m);
        i += W::LANES;
    }
}

#[inline(always)]
fn get_face_plane_separations_wide<W: SimdWide>(
    hull: &Hull,
    nx: &[f32],
    ny: &[f32],
    nz: &[f32],
    wide_faces: usize,
    other_center: Vec3,
    separations: &mut [f32; NF],
) {
    get_face_dots_wide::<W>(nx, ny, nz, wide_faces, other_center, separations);
    for (sep, plane) in separations.iter_mut().zip(hull.planes.iter()) {
        *sep -= plane.offset;
    }
}

/// Wide SIMD separating-axis query (Box3D's `b3ComputeSeparatingAxis` from
/// `convex_manifold_wide.inl`), generic over `W: SimdWide`, using thread-local scratch.
#[cfg(test)]
#[inline(always)]
pub(crate) fn compute_separating_axis_wide<W: SimdWide>(
    hull_a: &Hull,
    hull_b: &Hull,
    xf_b: Transform,
    early_return: bool,
) -> AxisQuery {
    WIDE_SAT_SCRATCH.with_borrow_mut(|scratch| {
        compute_separating_axis_wide_with::<W>(hull_a, hull_b, xf_b, early_return, scratch)
    })
}

/// Wide SIMD separating-axis query using caller-supplied reusable scratch storage.
#[inline(always)]
fn compute_separating_axis_wide_with<W: SimdWide>(
    hull_a: &Hull,
    hull_b: &Hull,
    xf_b: Transform,
    early_return: bool,
    scratch: &mut WideSatScratch,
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

    let lanes = W::LANES;
    let wide_faces_a = round_up_wide(face_count_a, lanes);
    let wide_faces_b = round_up_wide(face_count_b, lanes);
    let wide_verts_a = round_up_wide(hull_a.points.len(), lanes);
    let wide_verts_b = round_up_wide(hull_b.points.len(), lanes);

    let WideSatScratch {
        vx_b,
        vy_b,
        vz_b,
        nx_a,
        ny_a,
        nz_a,
        dot_a,
        vx_a,
        vy_a,
        vz_a,
        nx_b,
        ny_b,
        nz_b,
        dot_b,
        edge_indices_a,
        edge_indices_b,
        plane_dot_a,
        plane_dot_b,
        b_fn_x,
        b_fn_y,
        b_fn_z,
        b_w_x,
        b_w_y,
        b_w_z,
        a_n0_x,
        a_n0_y,
        a_n0_z,
        a_n1_x,
        a_n1_y,
        a_n1_z,
        a_dx,
        a_dy,
        a_dz,
        a_v0_x,
        a_v0_y,
        a_v0_z,
        a_tol,
    } = scratch;

    pack_points_soa(&hull_b.points, vx_b, vy_b, vz_b, wide_verts_b);
    pack_normals_soa(hull_a, nx_a, ny_a, nz_a, wide_faces_a);

    let c_b = 0.5 * (hull_b.aabb.upper + hull_b.aabb.lower);
    let h_b = 0.5 * (hull_b.aabb.upper - hull_b.aabb.lower);

    let delta_center = (mul_mv(r, hull_b.center) + xf_b.p) - hull_a.center;
    let center_distance = length(delta_center);
    let radius = hull_a.inner_radius + hull_b.inner_radius;
    let radius_bound = radius - (LINEAR_SLOP + 0.001 * (center_distance + radius));

    get_face_dots_wide::<W>(nx_a, ny_a, nz_a, wide_faces_a, delta_center, dot_a);

    let mut seed_index_a = 0;
    let mut max_dot_a = dot_a[0];
    for (i, &d) in dot_a[..face_count_a].iter().enumerate().skip(1) {
        if d > max_dot_a {
            max_dot_a = d;
            seed_index_a = i;
        }
    }

    let mut floor_a = f32::NEG_INFINITY;
    let mut seed_separation_a = f32::NEG_INFINITY;
    let mut seed_vertex_b = 0;
    if early_return {
        let plane = hull_a.planes[seed_index_a];
        let direction = -inv_mul_mv(r, plane.normal);
        let plane_sep = dot(plane.normal, xf_b.p) - plane.offset;
        (seed_separation_a, seed_vertex_b) = get_face_separation_wide::<W>(
            direction,
            plane_sep,
            vx_b,
            vy_b,
            vz_b,
            wide_verts_b,
            hull_b.points.len(),
            c_b,
            h_b,
        );
        floor_a = min_f(seed_separation_a, SPECULATIVE_DISTANCE);
    }

    for (i, &plane) in hull_a.planes.iter().enumerate() {
        if dot_a[i] - radius_bound < max_f(floor_a, res.face_a.separation) {
            continue;
        }
        let mut vertex_index = seed_vertex_b;
        let mut separation = seed_separation_a;
        if !early_return || i != seed_index_a {
            let direction = -inv_mul_mv(r, plane.normal);
            let plane_sep = dot(plane.normal, xf_b.p) - plane.offset;
            (separation, vertex_index) = get_face_separation_wide::<W>(
                direction,
                plane_sep,
                vx_b,
                vy_b,
                vz_b,
                wide_verts_b,
                hull_b.points.len(),
                c_b,
                h_b,
            );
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

    pack_points_soa(&hull_a.points, vx_a, vy_a, vz_a, wide_verts_a);
    pack_normals_soa(hull_b, nx_b, ny_b, nz_b, wide_faces_b);

    let c_a = 0.5 * (hull_a.aabb.upper + hull_a.aabb.lower);
    let h_a = 0.5 * (hull_a.aabb.upper - hull_a.aabb.lower);

    let delta_in_b = -inv_mul_mv(r, delta_center);
    get_face_dots_wide::<W>(nx_b, ny_b, nz_b, wide_faces_b, delta_in_b, dot_b);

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
        let plane = hull_b.planes[seed_index_b];
        let direction = -mul_mv(r, plane.normal);
        let plane_sep = dot(direction, xf_b.p) - plane.offset;
        (seed_separation_b, seed_vertex_a) = get_face_separation_wide::<W>(
            direction,
            plane_sep,
            vx_a,
            vy_a,
            vz_a,
            wide_verts_a,
            hull_a.points.len(),
            c_a,
            h_a,
        );
        floor_b = max_f(seed_separation_b, res.face_a.separation);
        floor_b = min_f(floor_b, SPECULATIVE_DISTANCE);
    }

    for (i, &plane) in hull_b.planes.iter().enumerate() {
        if dot_b[i] - radius_bound < max_f(floor_b, res.face_b.separation) {
            continue;
        }
        let direction = -mul_mv(r, plane.normal);
        let mut vertex_index = seed_vertex_a;
        let mut separation = seed_separation_b;
        if !early_return || i != seed_index_b {
            let plane_sep = dot(direction, xf_b.p) - plane.offset;
            (separation, vertex_index) = get_face_separation_wide::<W>(
                direction,
                plane_sep,
                vx_a,
                vy_a,
                vz_a,
                wide_verts_a,
                hull_a.points.len(),
                c_a,
                h_a,
            );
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

    let mut na = 0;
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

    get_face_plane_separations_wide::<W>(hull_a, nx_a, ny_a, nz_a, wide_faces_a, center_b_in_a, plane_dot_a);
    get_face_plane_separations_wide::<W>(hull_b, nx_b, ny_b, nz_b, wide_faces_b, center_a_in_b, plane_dot_b);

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

    if early_return && nb * ((na + 3) >> 2) >= EDGE_PROBE_MIN_TESTS {
        let probe_bound = max_face_separation - (0.1 * LINEAR_SLOP + 0.001 * abs_f(center_distance + radius));

        let vertex_b = checked_index(res.face_a.index_b, hull_b.points.len()).unwrap_or(seed_vertex_b);
        let probe_b = mul_mv(r, hull_b.points[vertex_b]) + xf_b.p;
        get_face_plane_separations_wide::<W>(hull_a, nx_a, ny_a, nz_a, wide_faces_a, probe_b, plane_dot_a);
        na = filter_edge_candidates(hull_a, plane_dot_a, probe_bound, &mut edge_indices_a[..na]);

        let vertex_a = checked_index(res.face_b.index_a, hull_a.points.len()).unwrap_or(seed_vertex_a);
        let probe_a = inv_mul_mv(r, hull_a.points[vertex_a] - xf_b.p);
        get_face_plane_separations_wide::<W>(hull_b, nx_b, ny_b, nz_b, wide_faces_b, probe_a, plane_dot_b);
        nb = filter_edge_candidates(hull_b, plane_dot_b, probe_bound, &mut edge_indices_b[..nb]);
    }

    if na == 0 || nb == 0 {
        return res;
    }

    negative_transform_from_soa::<W>(
        r,
        xf_b.p,
        nx_b,
        ny_b,
        nz_b,
        wide_faces_b,
        b_fn_x,
        b_fn_y,
        b_fn_z,
        false,
    );
    negative_transform_from_soa::<W>(
        r,
        xf_b.p,
        vx_b,
        vy_b,
        vz_b,
        wide_verts_b,
        b_w_x,
        b_w_y,
        b_w_z,
        true,
    );

    let squared_tol = PARALLEL_EDGE_TOL * PARALLEL_EDGE_TOL;
    for (k, &edge_index) in edge_indices_a[..na].iter().enumerate() {
        let edge = hull_a.edges[edge_index];
        let twin = hull_a.edges[edge_index + 1];
        let na_face = hull_a.planes[edge.face as usize].normal;
        let nb_face = hull_a.planes[twin.face as usize].normal;
        a_n0_x[k] = na_face.x;
        a_n0_y[k] = na_face.y;
        a_n0_z[k] = na_face.z;
        a_n1_x[k] = nb_face.x;
        a_n1_y[k] = nb_face.y;
        a_n1_z[k] = nb_face.z;

        let v0 = edge.origin as usize;
        let v1 = twin.origin as usize;
        let dx = vx_a[v1] - vx_a[v0];
        let dy = vy_a[v1] - vy_a[v0];
        let dz = vz_a[v1] - vz_a[v0];
        a_dx[k] = dx;
        a_dy[k] = dy;
        a_dz[k] = dz;
        a_v0_x[k] = vx_a[v0];
        a_v0_y[k] = vy_a[v0];
        a_v0_z[k] = vz_a[v0];
        a_tol[k] = squared_tol * (dx * dx + dy * dy + dz * dz);
    }
    let wide_na = round_up_wide(na, lanes);
    for k in na..wide_na {
        a_n0_x[k] = 0.0;
        a_n0_y[k] = 0.0;
        a_n0_z[k] = 0.0;
        a_n1_x[k] = 0.0;
        a_n1_y[k] = 0.0;
        a_n1_z[k] = 0.0;
        a_dx[k] = 0.0;
        a_dy[k] = 0.0;
        a_dz[k] = 0.0;
        a_v0_x[k] = 0.0;
        a_v0_y[k] = 0.0;
        a_v0_z[k] = 0.0;
        a_tol[k] = 1.0;
    }

    let eps = W::splat(-LINEAR_SLOP * LINEAR_SLOP);
    let inf = W::splat(f32::INFINITY);
    let one = W::splat(1.0);

    for &index_b in &edge_indices_b[..nb] {
        let edge = hull_b.edges[index_b];
        let twin = hull_b.edges[index_b + 1];
        let f0 = edge.face as usize;
        let f1 = twin.face as usize;
        let v0 = edge.origin as usize;
        let v1 = twin.origin as usize;

        let nc = Vec3::new(b_fn_x[f0], b_fn_y[f0], b_fn_z[f0]);
        let nd = Vec3::new(b_fn_x[f1], b_fn_y[f1], b_fn_z[f1]);
        let pb = Vec3::new(b_w_x[v0], b_w_y[v0], b_w_z[v0]);
        let qb = Vec3::new(b_w_x[v1], b_w_y[v1], b_w_z[v1]);

        let c_w = splat_v3::<W>(nc);
        let d_w = splat_v3::<W>(nd);
        let dc_w = splat_v3::<W>(qb - pb);
        let bv0_w = splat_v3::<W>(pb);

        let mut i = 0;
        while i < na {
            let n0 = load_v3::<W>(a_n0_x, a_n0_y, a_n0_z, i);
            let n1 = load_v3::<W>(a_n1_x, a_n1_y, a_n1_z, i);
            let d = load_v3::<W>(a_dx, a_dy, a_dz, i);
            let av0 = load_v3::<W>(a_v0_x, a_v0_y, a_v0_z, i);
            let tol = W::load(&a_tol[i..]);

            let cba = c_w.dot(d);
            let dba = d_w.dot(d);
            let adc = n0.dot(dc_w);
            let bdc = n1.dot(dc_w);

            let m1 = W::lt(W::mul(cba, dba), eps);
            let m2 = W::lt(W::mul(adc, bdc), eps);
            let m3 = W::lt(W::mul(cba, bdc), eps);

            let max_cd = W::max(W::mul(cba, cba), W::mul(dba, dba));
            let not_parallel = W::gt(max_cd, tol);
            let mask = W::and(W::and(m1, m2), W::and(m3, not_parallel));

            if !W::any_true(mask) {
                i += lanes;
                continue;
            }

            let t = W::div(W::neg(cba), W::sub(dba, cba));
            let n_raw = c_w.add_scaled(t, d_w.sub(c_w));
            let len2 = n_raw.dot(n_raw);
            let inv = W::div(one, W::sqrt(len2));
            let n = n_raw.scale(inv);

            let support = av0.add(bv0_w).dot(n);
            let support = W::blend(inf, support, mask);
            let separation = W::neg(support);

            let improves = W::gt(separation, W::splat(res.edge.separation));
            if !W::any_true(improves) {
                i += lanes;
                continue;
            }

            let mut s_arr = [0.0f32; MAX_SIMD_WIDTH];
            let mut nx_arr = [0.0f32; MAX_SIMD_WIDTH];
            let mut ny_arr = [0.0f32; MAX_SIMD_WIDTH];
            let mut nz_arr = [0.0f32; MAX_SIMD_WIDTH];
            W::store(&mut s_arr, separation);
            W::store(&mut nx_arr, n.x);
            W::store(&mut ny_arr, n.y);
            W::store(&mut nz_arr, n.z);

            let limit = (na - i).min(lanes);
            for lane in 0..limit {
                let s = s_arr[lane];
                if s > res.edge.separation {
                    res.edge.normal = Vec3::new(nx_arr[lane], ny_arr[lane], nz_arr[lane]);
                    res.edge.separation = s;
                    res.edge.index_a = edge_indices_a[i + lane] as i32;
                    res.edge.index_b = index_b as i32;
                    if s > SPECULATIVE_DISTANCE && early_return {
                        res.separated_feature = SeparatingFeature::EdgePairAxis;
                        return res;
                    }
                }
            }
            i += lanes;
        }
    }

    res
}

// det-scan: allow(arch_cfg): runtime AVX2 SAT dispatch on x86_64
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
// SAFETY: `compute_separating_axis_fast` calls this only after `is_avx2_available()` is true,
// so the AVX2 instructions in `Avx2W8` are legal on this thread.
unsafe fn compute_separating_axis_avx2(
    hull_a: &Hull,
    hull_b: &Hull,
    xf_b: Transform,
    early_return: bool,
    scratch: &mut WideSatScratch,
) -> AxisQuery {
    use crate::solver::wide::lanes::avx2::Avx2W8;
    compute_separating_axis_wide_with::<Avx2W8>(hull_a, hull_b, xf_b, early_return, scratch)
}

/// Runtime-dispatched wide SIMD separating-axis query (AVX2 W8 / SSE2 W4 / NEON W4 / ScalarW4).
pub(crate) fn compute_separating_axis_fast(
    hull_a: &Hull,
    hull_b: &Hull,
    xf_b: Transform,
    early_return: bool,
) -> AxisQuery {
    WIDE_SAT_SCRATCH.with_borrow_mut(|scratch| {
        // det-scan: allow(arch_cfg): platform seam selects AVX2 or SSE2 on x86_64
        #[cfg(target_arch = "x86_64")]
        {
            if is_avx2_available() {
                // SAFETY: guarded by `is_avx2_available()`.
                #[allow(unsafe_code)]
                return unsafe { compute_separating_axis_avx2(hull_a, hull_b, xf_b, early_return, scratch) };
            }
            compute_separating_axis_wide_with::<Sse2W4>(hull_a, hull_b, xf_b, early_return, scratch)
        }
        // det-scan: allow(arch_cfg): platform seam selects NEON on aarch64
        #[cfg(target_arch = "aarch64")]
        {
            compute_separating_axis_wide_with::<NeonW4>(hull_a, hull_b, xf_b, early_return, scratch)
        }
        // det-scan: allow(arch_cfg): platform seam scalar fallback on other targets
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            compute_separating_axis_wide_with::<ScalarW4>(hull_a, hull_b, xf_b, early_return, scratch)
        }
    })
}

/// Wide SIMD hull-vs-hull manifold generator, bit-identical to [`super::convex::collide_hulls`].
pub fn collide_hulls_wide(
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
        compute_separating_axis_fast,
    );
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::linalg::Quaternion;
    use crate::narrow::convex::{collide_hulls, compute_separating_axis};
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
        fn unit(&mut self) -> f32 {
            (self.next_u32() >> 8) as f32 / ((1u32 << 24) as f32)
        }
        fn range(&mut self, lo: f32, hi: f32) -> f32 {
            lo + (hi - lo) * self.unit()
        }
        fn quat(&mut self) -> Quaternion {
            Quaternion::new(
                Vec3::new(
                    self.range(-1.0, 1.0),
                    self.range(-1.0, 1.0),
                    self.range(-1.0, 1.0),
                ),
                self.range(-1.0, 1.0),
            )
            .normalize()
        }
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

    fn assert_axis_eq(label: &str, a: SeparatingAxis, b: SeparatingAxis) {
        assert_eq!(a.kind, b.kind, "{label}: kind");
        assert_eq!(a.index_a, b.index_a, "{label}: index_a");
        assert_eq!(a.index_b, b.index_b, "{label}: index_b");
        assert_eq!(
            a.separation.to_bits(),
            b.separation.to_bits(),
            "{label}: separation"
        );
        assert_eq!(a.normal.x.to_bits(), b.normal.x.to_bits(), "{label}: normal.x");
        assert_eq!(a.normal.y.to_bits(), b.normal.y.to_bits(), "{label}: normal.y");
        assert_eq!(a.normal.z.to_bits(), b.normal.z.to_bits(), "{label}: normal.z");
    }

    fn assert_query_eq(label: &str, a: AxisQuery, b: AxisQuery) {
        assert_eq!(
            a.separated_feature, b.separated_feature,
            "{label}: separated_feature"
        );
        assert_axis_eq(&format!("{label}.face_a"), a.face_a, b.face_a);
        assert_axis_eq(&format!("{label}.face_b"), a.face_b, b.face_b);
        assert_axis_eq(&format!("{label}.edge"), a.edge, b.edge);
    }

    fn assert_manifold_eq(label: &str, a: &LocalManifold, b: &LocalManifold) {
        assert_eq!(a.point_count, b.point_count, "{label}: point_count");
        assert_eq!(a.normal.x.to_bits(), b.normal.x.to_bits(), "{label}: normal.x");
        assert_eq!(a.normal.y.to_bits(), b.normal.y.to_bits(), "{label}: normal.y");
        assert_eq!(a.normal.z.to_bits(), b.normal.z.to_bits(), "{label}: normal.z");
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

    #[test]
    fn wide_sat_and_hull_manifold_match_scalar_bit_for_bit() {
        let hulls = [
            Hull::make_cube(0.5),
            Hull::make_box(0.8, 0.3, 0.5),
            Hull::make_box(0.25, 0.9, 0.4),
            octahedron(0.6),
        ];
        let mut rng = Lcg(0x00A1_1DA7_A5A7_BEEF);
        let mut touching_count = 0usize;

        for trial in 0..2_000 {
            let a = &hulls[trial % hulls.len()];
            let b = &hulls[(trial / hulls.len()) % hulls.len()];
            let xf = Transform {
                p: Vec3::new(rng.range(-1.3, 1.3), rng.range(-1.3, 1.3), rng.range(-1.3, 1.3)),
                q: rng.quat(),
            };
            for early in [true, false] {
                let ref_q = compute_separating_axis(a, b, xf, early);
                let s4_q = compute_separating_axis_wide::<ScalarW4>(a, b, xf, early);
                let s8_q = compute_separating_axis_wide::<ScalarW8>(a, b, xf, early);
                let fast_q = compute_separating_axis_fast(a, b, xf, early);
                assert_query_eq(&format!("trial {trial} early={early} ScalarW4"), ref_q, s4_q);
                assert_query_eq(&format!("trial {trial} early={early} ScalarW8"), ref_q, s8_q);
                assert_query_eq(&format!("trial {trial} early={early} Fast"), ref_q, fast_q);

                // det-scan: allow(arch_cfg): test SSE2 wide SAT directly on x86_64
                #[cfg(target_arch = "x86_64")]
                {
                    let sse_q = compute_separating_axis_wide::<Sse2W4>(a, b, xf, early);
                    assert_query_eq(&format!("trial {trial} early={early} Sse2W4"), ref_q, sse_q);
                }
            }

            let mut m_scalar = LocalManifold::default();
            let mut m_wide = LocalManifold::default();
            let mut c_scalar = SatCache::default();
            let mut c_wide = SatCache::default();
            collide_hulls(&mut m_scalar, a, b, xf, &mut c_scalar);
            collide_hulls_wide(&mut m_wide, a, b, xf, &mut c_wide);
            assert_manifold_eq(&format!("trial {trial} cold"), &m_scalar, &m_wide);
            assert_eq!(c_scalar, c_wide, "trial {trial} cold cache");
            if m_scalar.point_count > 0 {
                touching_count += 1;
            }

            // Second call with a small perturbation exercises the SAT cache path.
            let xf2 = Transform {
                p: xf.p + Vec3::new(0.004, -0.003, 0.002),
                q: xf.q,
            };
            collide_hulls(&mut m_scalar, a, b, xf2, &mut c_scalar);
            collide_hulls_wide(&mut m_wide, a, b, xf2, &mut c_wide);
            assert_manifold_eq(&format!("trial {trial} cached"), &m_scalar, &m_wide);
            assert_eq!(c_scalar, c_wide, "trial {trial} cached cache");
        }
        assert!(
            touching_count > 200,
            "expected plenty of touching hull pairs, got {touching_count}"
        );
    }
}

#[cfg(test)]
mod far_hull_tests {
    use super::*;
    use crate::det_math::DetMath;
    use crate::linalg::Quaternion;
    use crate::narrow::convex::compute_separating_axis;
    use crate::solver::wide::lanes::{ScalarW4, ScalarW8};

    /// A small tetrahedron far from its own origin: the support bias rounds below the dot products.
    #[test]
    fn support_of_a_hull_far_from_its_origin_is_a_real_point_on_every_lane_width() {
        let c = Vec3::new(100_000.0, 100_000.0, 100_000.0);
        let e = 0.015_625;
        let far = [
            c,
            c + Vec3::new(e, 0.0, 0.0),
            c + Vec3::new(0.0, e, 0.0),
            c + Vec3::new(0.0, 0.0, e),
        ];
        let faces = [[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]];
        let far = Hull::from_triangles(&far, &faces).expect("far tetrahedron");
        let near = [
            Vec3::ZERO,
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::new(0.0, 0.0, 1.0),
        ];
        let near = Hull::from_triangles(&near, &faces).expect("near tetrahedron");
        let math = crate::PinnedLibm;
        let mut directions = 0;
        for i in 0..64 {
            let t = i as f32 * 0.37;
            let axis = Vec3::new(math.sin(t), math.cos(1.7 * t), math.sin(0.6 * t) + 0.2).normalize();
            let q = Quaternion::from_axis_angle(axis, t, &math);
            let xf = Transform::new(-q.rotate(c), q);
            let scalar = compute_separating_axis(&near, &far, xf, false);
            let w4 = compute_separating_axis_wide::<ScalarW4>(&near, &far, xf, false);
            let w8 = compute_separating_axis_wide::<ScalarW8>(&near, &far, xf, false);
            for (label, wide) in [("W4", &w4), ("W8", &w8)] {
                for (a, b) in [(scalar.face_a, wide.face_a), (scalar.face_b, wide.face_b)] {
                    assert!(
                        (0..4).contains(&b.index_a) && (0..4).contains(&b.index_b),
                        "{label} {i}: {b:?}"
                    );
                    assert_eq!((a.index_a, a.index_b), (b.index_a, b.index_b), "{label} {i}");
                    assert_eq!(a.separation.to_bits(), b.separation.to_bits(), "{label} {i}");
                }
            }
            directions += 1;
        }
        assert_eq!(directions, 64);
    }
}
