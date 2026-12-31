// SPDX-License-Identifier: MPL-2.0
//! Pure-Rust CPU oracle for batched tier-1 ray, shape-cast, and overlap queries
//! (`docs/specs/146-gpu-physics.md` § 6; ADR-15690, ADR-16922).
//!
//! Uses the same geometric algorithms as the WGSL compute query shaders:
//! - Analytic ray vs sphere, oriented box (Kay-Kajiya slabs), capsule (cylinder + endcaps),
//!   convex hull (van den Bergen 2004 GJK-raycast), triangle (Möller-Trumbore 1997), and
//!   half-space plane.
//! - Shape cast via van den Bergen (2004) GJK-raycast on the Minkowski difference `B ⊖ A` of the
//!   core shapes (point, segment, polytope), with sphere and capsule radii as a margin.
//! - Exact AABB and sphere overlap against sphere, box, capsule, and convex hull (analytic fast
//!   paths + GJK distance/overlap for general convex pairs).

use crate::broadphase::static_bvh::StaticBvhHostData;
use crate::layout::{
    GpuShapeRecord, GpuVec4, SHAPE_KIND_BOX, SHAPE_KIND_CAPSULE, SHAPE_KIND_CONVEX, SHAPE_KIND_SPHERE,
    SoaHostBuffers,
};
use crate::narrow_solve::{
    GpuStaticPrim, STATIC_PRIM_BOX, STATIC_PRIM_CAPSULE, STATIC_PRIM_HALF_SPACE, STATIC_PRIM_SPHERE,
    STATIC_PRIM_TRIANGLE,
};
use crate::queries::{
    OverlapHit, OverlapQuery, OverlapVolume, QueryHitSource, RayHit, RayQuery, ShapeCastQuery,
};

const EPS: f32 = 1.0e-6;
const GJK_MAX_ITERS: u32 = 64;
/// GJK-raycast hit tolerance, relative to the largest coordinate in the current simplex.
const CAST_REL_TOL: f32 = 1.0e-5;
/// Relative tolerance that decides hit or miss when rounding stops the GJK-raycast from advancing.
const CAST_STALL_REL_TOL: f32 = 1.0e-3;

/// Evaluate a batch of rays on the CPU against all bodies in `host` and static primitives in
/// `(static_bvh, static_prims)`.
#[must_use]
pub fn ray_batch_oracle(
    host: &SoaHostBuffers,
    static_bvh: &StaticBvhHostData,
    static_prims: &[GpuStaticPrim],
    rays: &[RayQuery],
) -> Vec<Option<RayHit>> {
    rays.iter()
        .map(|&ray| cast_one_ray(host, static_bvh, static_prims, ray))
        .collect()
}

/// Evaluate a batch of shape casts on the CPU against all bodies in `host` and static primitives
/// in `(static_bvh, static_prims)`.
#[must_use]
pub fn shape_cast_batch_oracle(
    host: &SoaHostBuffers,
    static_bvh: &StaticBvhHostData,
    static_prims: &[GpuStaticPrim],
    casts: &[ShapeCastQuery],
) -> Vec<Option<RayHit>> {
    casts
        .iter()
        .map(|&cast| cast_one_shape(host, static_bvh, static_prims, cast))
        .collect()
}

/// Evaluate a batch of AABB / sphere overlap queries on the CPU against all bodies in `host`.
///
/// Returned slot lists are sorted ascending and capped at each query's `max_hits`.
#[must_use]
pub fn overlap_batch_oracle(host: &SoaHostBuffers, queries: &[OverlapQuery]) -> Vec<OverlapHit> {
    queries.iter().map(|&q| overlap_one(host, q)).collect()
}

fn cast_one_ray(
    host: &SoaHostBuffers,
    static_bvh: &StaticBvhHostData,
    static_prims: &[GpuStaticPrim],
    ray: RayQuery,
) -> Option<RayHit> {
    let gpu = ray.to_gpu_record().ok()?;
    let origin = [
        gpu.origin_max_dist[0],
        gpu.origin_max_dist[1],
        gpu.origin_max_dist[2],
    ];
    let max_d = gpu.origin_max_dist[3];
    let dir = [gpu.dir_mask[0], gpu.dir_mask[1], gpu.dir_mask[2]];
    let mask = ray.mask;

    let mut best_t = max_d;
    let mut best_hit: Option<RayHit> = None;

    for slot in 0..host.len() {
        if (host.query_mask(slot as u32) & mask) == 0 {
            continue;
        }
        let pos = host.position[slot].data;
        let q = host.orientation[slot].data;
        let kind = host.flags[slot].shape_kind;
        let shp = host.shape[slot];
        if let Some((t, normal)) = ray_vs_body(
            origin,
            dir,
            best_t,
            BodyGeom {
                pos: [pos[0], pos[1], pos[2]],
                ori: q,
                kind,
                shp,
            },
            &host.convex_vertices,
        ) && (best_hit.is_none() || t < best_t)
        {
            best_t = t;
            let frac = if max_d > 0.0 {
                (t / max_d).clamp(0.0, 1.0)
            } else {
                0.0
            };
            best_hit = Some(RayHit {
                source: QueryHitSource::GpuBody,
                slot: Some(slot as u32),
                body: host.side_table.body_at_slot(slot as u32),
                static_id: None,
                fraction: frac,
                normal,
            });
        }
    }

    for (idx, prim) in static_prims.iter().enumerate() {
        if let Some((t, normal)) = ray_vs_static_prim(origin, dir, best_t, *prim)
            && (best_hit.is_none() || t < best_t)
        {
            best_t = t;
            let frac = if max_d > 0.0 {
                (t / max_d).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let static_body = static_bvh.proxies.get(idx).map(|p| p.body_id);
            best_hit = Some(RayHit {
                source: QueryHitSource::Static,
                slot: None,
                body: None,
                static_id: static_body,
                fraction: frac,
                normal,
            });
        }
    }

    best_hit
}

fn cast_one_shape(
    host: &SoaHostBuffers,
    static_bvh: &StaticBvhHostData,
    static_prims: &[GpuStaticPrim],
    cast: ShapeCastQuery,
) -> Option<RayHit> {
    let gpu = cast.to_gpu_record().ok()?;
    let q_pos = [gpu.pos_kind[0], gpu.pos_kind[1], gpu.pos_kind[2]];
    let q_kind = gpu.pos_kind[3].to_bits();
    let q_ori = gpu.orientation;
    let q_shp = GpuShapeRecord { words: gpu.shape };
    let disp = [gpu.disp_mask[0], gpu.disp_mask[1], gpu.disp_mask[2]];
    let mask = cast.mask;

    let mut best_t = 1.0_f32;
    let mut best_hit: Option<RayHit> = None;

    for slot in 0..host.len() {
        if (host.query_mask(slot as u32) & mask) == 0 {
            continue;
        }
        let b_pos = host.position[slot].data;
        let b_ori = host.orientation[slot].data;
        let b_kind = host.flags[slot].shape_kind;
        let b_shp = host.shape[slot];

        if let Some((frac, normal)) = gjk_shape_cast_vs_body(
            BodyGeom {
                pos: q_pos,
                ori: q_ori,
                kind: q_kind,
                shp: q_shp,
            },
            disp,
            best_t,
            BodyGeom {
                pos: [b_pos[0], b_pos[1], b_pos[2]],
                ori: b_ori,
                kind: b_kind,
                shp: b_shp,
            },
            &host.convex_vertices,
        ) && (best_hit.is_none() || frac < best_t)
        {
            best_t = frac;
            best_hit = Some(RayHit {
                source: QueryHitSource::GpuBody,
                slot: Some(slot as u32),
                body: host.side_table.body_at_slot(slot as u32),
                static_id: None,
                fraction: frac.clamp(0.0, 1.0),
                normal,
            });
        }
    }

    for (idx, prim) in static_prims.iter().enumerate() {
        if let Some((frac, normal)) =
            gjk_shape_cast_vs_static(q_pos, q_ori, q_kind, q_shp, disp, best_t, *prim)
            && (best_hit.is_none() || frac < best_t)
        {
            best_t = frac;
            let static_body = static_bvh.proxies.get(idx).map(|p| p.body_id);
            best_hit = Some(RayHit {
                source: QueryHitSource::Static,
                slot: None,
                body: None,
                static_id: static_body,
                fraction: frac.clamp(0.0, 1.0),
                normal,
            });
        }
    }

    best_hit
}

fn overlap_one(host: &SoaHostBuffers, query: OverlapQuery) -> OverlapHit {
    if query.to_gpu_record(0).is_err() {
        return OverlapHit::default();
    }
    let mut slots = Vec::new();
    let mut truncated = false;
    for slot in 0..host.len() {
        if (host.query_mask(slot as u32) & query.mask) == 0 {
            continue;
        }
        let pos = host.position[slot].data;
        let ori = host.orientation[slot].data;
        let kind = host.flags[slot].shape_kind;
        let shp = host.shape[slot];
        let hits = match query.volume {
            OverlapVolume::Aabb { min, max } => aabb_overlaps_body(
                min,
                max,
                [pos[0], pos[1], pos[2]],
                ori,
                kind,
                shp,
                &host.convex_vertices,
            ),
            OverlapVolume::Sphere { center, radius } => sphere_overlaps_body(
                center,
                radius,
                [pos[0], pos[1], pos[2]],
                ori,
                kind,
                shp,
                &host.convex_vertices,
            ),
        };
        if hits {
            if (slots.len() as u32) < query.max_hits {
                slots.push(slot as u32);
            } else {
                truncated = true;
            }
        }
    }
    slots.sort_unstable();
    OverlapHit { slots, truncated }
}

// ---------------------------------------------------------------------------
// Math helpers (matching WGSL shaders)
// ---------------------------------------------------------------------------

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn mul3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn normalize_or_zero(v: [f32; 3]) -> [f32; 3] {
    let l2 = dot3(v, v);
    if l2 > 1.0e-20 {
        mul3(v, 1.0 / l2.sqrt())
    } else {
        [0.0; 3]
    }
}

#[inline]
fn quat_rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [q[0], q[1], q[2]];
    let s = q[3];
    let t1 = cross3(qv, v);
    let t2 = [t1[0] + s * v[0], t1[1] + s * v[1], t1[2] + s * v[2]];
    let t3 = cross3(qv, t2);
    [v[0] + 2.0 * t3[0], v[1] + 2.0 * t3[1], v[2] + 2.0 * t3[2]]
}

#[inline]
fn quat_inv_rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [q[0], q[1], q[2]];
    let s = q[3];
    let t1 = cross3(qv, v);
    let t2 = [t1[0] - s * v[0], t1[1] - s * v[1], t1[2] - s * v[2]];
    let t3 = cross3(qv, t2);
    [v[0] + 2.0 * t3[0], v[1] + 2.0 * t3[1], v[2] + 2.0 * t3[2]]
}

// ---------------------------------------------------------------------------
// Analytic ray tests
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct BodyGeom {
    pos: [f32; 3],
    ori: [f32; 4],
    kind: u32,
    shp: GpuShapeRecord,
}

fn ray_vs_body(
    origin: [f32; 3],
    dir: [f32; 3],
    t_max: f32,
    body: BodyGeom,
    convex_verts: &[GpuVec4],
) -> Option<(f32, [f32; 3])> {
    let BodyGeom {
        pos,
        ori: q,
        kind,
        shp,
    } = body;
    match kind {
        SHAPE_KIND_SPHERE => {
            let f = shp.as_f32s();
            let radius = f[0];
            let center = add3(pos, quat_rotate(q, [f[1], f[2], f[3]]));
            ray_vs_sphere(origin, dir, t_max, center, radius)
        }
        SHAPE_KIND_BOX => {
            let f = shp.as_f32s();
            let half = [f[0], f[1], f[2]];
            let lo = quat_inv_rotate(q, sub3(origin, pos));
            let ld = quat_inv_rotate(q, dir);
            let (t, ln) = ray_vs_local_box(lo, ld, t_max, half)?;
            Some((t, normalize_or_zero(quat_rotate(q, ln))))
        }
        SHAPE_KIND_CAPSULE => {
            let f = shp.as_f32s();
            let radius = f[0];
            let hh = f[1];
            let lo = quat_inv_rotate(q, sub3(origin, pos));
            let ld = quat_inv_rotate(q, dir);
            let (t, ln) = ray_vs_local_capsule(lo, ld, t_max, radius, hh)?;
            Some((t, normalize_or_zero(quat_rotate(q, ln))))
        }
        SHAPE_KIND_CONVEX => {
            let (first, count) = shp.convex_span();
            let lo = quat_inv_rotate(q, sub3(origin, pos));
            let ld = quat_inv_rotate(q, dir);
            let (t, ln) = ray_vs_local_convex(lo, ld, t_max, first, count, convex_verts)?;
            Some((t, normalize_or_zero(quat_rotate(q, ln))))
        }
        _ => None,
    }
}

fn ray_vs_sphere(
    origin: [f32; 3],
    dir: [f32; 3],
    t_max: f32,
    center: [f32; 3],
    radius: f32,
) -> Option<(f32, [f32; 3])> {
    let m = sub3(origin, center);
    let c = dot3(m, m) - radius * radius;
    if c <= 0.0 {
        let n = normalize_or_zero(m);
        return Some((0.0, if dot3(n, n) > 0.0 { n } else { mul3(dir, -1.0) }));
    }
    let b = dot3(m, dir);
    if b > 0.0 {
        return None;
    }
    let disc = b * b - c;
    if disc < 0.0 {
        return None;
    }
    let t = (-b - disc.sqrt()).max(0.0);
    if t > t_max {
        return None;
    }
    let hit = add3(origin, mul3(dir, t));
    let n = normalize_or_zero(sub3(hit, center));
    Some((t, n))
}

fn ray_vs_local_box(lo: [f32; 3], ld: [f32; 3], t_max: f32, half: [f32; 3]) -> Option<(f32, [f32; 3])> {
    let mut tmin = 0.0_f32;
    let mut tmax = t_max;
    let mut hit_axis = -1_i32;
    let mut hit_sign = 0.0_f32;

    for axis in 0..3 {
        let o = lo[axis];
        let d = ld[axis];
        let h = half[axis];
        if d.abs() < 1.0e-12 {
            if o < -h || o > h {
                return None;
            }
        } else {
            let inv = 1.0 / d;
            let mut t1 = (-h - o) * inv;
            let mut t2 = (h - o) * inv;
            let mut s = -1.0_f32;
            if t1 > t2 {
                core::mem::swap(&mut t1, &mut t2);
                s = 1.0;
            }
            if t1 > tmin {
                tmin = t1;
                hit_axis = axis as i32;
                hit_sign = s;
            }
            if t2 < tmax {
                tmax = t2;
            }
            if tmin > tmax {
                return None;
            }
        }
    }
    if tmin < 0.0 || tmin > t_max {
        return None;
    }
    let normal = if hit_axis >= 0 {
        let mut n = [0.0; 3];
        n[hit_axis as usize] = hit_sign;
        n
    } else {
        // Started inside box: pick nearest face outward normal.
        let mut best_pen = f32::INFINITY;
        let mut best_n = [0.0, 1.0, 0.0];
        for axis in 0..3 {
            let pen = half[axis] - lo[axis].abs();
            if pen < best_pen {
                best_pen = pen;
                best_n = [0.0; 3];
                best_n[axis] = if lo[axis] >= 0.0 { 1.0 } else { -1.0 };
            }
        }
        best_n
    };
    Some((tmin, normal))
}

fn ray_vs_local_capsule(
    lo: [f32; 3],
    ld: [f32; 3],
    t_max: f32,
    radius: f32,
    hh: f32,
) -> Option<(f32, [f32; 3])> {
    // Check if origin starts inside the capsule.
    let clamped_y = lo[1].clamp(-hh, hh);
    let d0 = sub3(lo, [0.0, clamped_y, 0.0]);
    if dot3(d0, d0) <= radius * radius {
        let n = normalize_or_zero(d0);
        return Some((0.0, if dot3(n, n) > 0.0 { n } else { mul3(ld, -1.0) }));
    }

    let mut best: Option<(f32, [f32; 3])> = None;
    // Cylinder body x^2 + z^2 = r^2 clipped to y in [-hh, hh].
    let a = ld[0] * ld[0] + ld[2] * ld[2];
    if a > 1.0e-12 {
        let b = lo[0] * ld[0] + lo[2] * ld[2];
        let c = lo[0] * lo[0] + lo[2] * lo[2] - radius * radius;
        let disc = b * b - a * c;
        if disc >= 0.0 {
            let t = (-b - disc.sqrt()) / a;
            if t >= 0.0 && t <= t_max {
                let y = lo[1] + t * ld[1];
                if y >= -hh && y <= hh {
                    let hit = add3(lo, mul3(ld, t));
                    let n = normalize_or_zero([hit[0], 0.0, hit[2]]);
                    best = Some((t, n));
                }
            }
        }
    }

    // Endcap spheres at (0, -hh, 0) and (0, +hh, 0).
    for cap_y in [-hh, hh] {
        let cur_max = best.map_or(t_max, |(t, _)| t);
        if let Some((t, n)) = ray_vs_sphere(lo, ld, cur_max, [0.0, cap_y, 0.0], radius)
            && best.is_none_or(|(bt, _)| t < bt)
        {
            best = Some((t, n));
        }
    }
    best
}

fn ray_vs_local_convex(
    lo: [f32; 3],
    ld: [f32; 3],
    t_max: f32,
    first: u32,
    count: u32,
    convex_verts: &[GpuVec4],
) -> Option<(f32, [f32; 3])> {
    let start = first as usize;
    let end = start.saturating_add(count as usize);
    if count == 0 || end > convex_verts.len() {
        return None;
    }
    let slice = &convex_verts[start..end];
    let r = mul3(ld, t_max);
    let support_c = |d: [f32; 3]| -> [f32; 3] {
        let p = support_convex_local(slice, d);
        sub3(p, lo)
    };
    let p0 = sub3([slice[0].data[0], slice[0].data[1], slice[0].data[2]], lo);
    let (frac, n) = gjk_raycast_origin(r, 1.0, p0, 0.0, support_c)?;
    Some((frac * t_max, n))
}

fn ray_vs_static_prim(
    origin: [f32; 3],
    dir: [f32; 3],
    t_max: f32,
    prim: GpuStaticPrim,
) -> Option<(f32, [f32; 3])> {
    match prim.kind() {
        STATIC_PRIM_TRIANGLE => {
            let v0 = [prim.p0[0], prim.p0[1], prim.p0[2]];
            let v1 = [prim.p1[0], prim.p1[1], prim.p1[2]];
            let v2 = [prim.p2[0], prim.p2[1], prim.p2[2]];
            ray_vs_triangle(origin, dir, t_max, v0, v1, v2)
        }
        STATIC_PRIM_BOX => {
            let center = [prim.p0[0], prim.p0[1], prim.p0[2]];
            let q = prim.p1;
            let half = [prim.p2[0], prim.p2[1], prim.p2[2]];
            let lo = quat_inv_rotate(q, sub3(origin, center));
            let ld = quat_inv_rotate(q, dir);
            let (t, ln) = ray_vs_local_box(lo, ld, t_max, half)?;
            Some((t, normalize_or_zero(quat_rotate(q, ln))))
        }
        STATIC_PRIM_HALF_SPACE => {
            let n = [prim.p0[0], prim.p0[1], prim.p0[2]];
            let offset = prim.p1[0];
            let dist = dot3(n, origin) - offset;
            if dist <= 0.0 {
                return Some((0.0, n));
            }
            let denom = dot3(n, dir);
            if denom >= -1.0e-12 {
                return None;
            }
            let t = -dist / denom;
            if t >= 0.0 && t <= t_max {
                Some((t, n))
            } else {
                None
            }
        }
        STATIC_PRIM_SPHERE => {
            let center = [prim.p0[0], prim.p0[1], prim.p0[2]];
            let radius = prim.p1[0];
            ray_vs_sphere(origin, dir, t_max, center, radius)
        }
        STATIC_PRIM_CAPSULE => {
            let a = [prim.p0[0], prim.p0[1], prim.p0[2]];
            let b = [prim.p1[0], prim.p1[1], prim.p1[2]];
            let radius = prim.p1[3];
            let mid = mul3(add3(a, b), 0.5);
            let axis = sub3(b, a);
            let len = dot3(axis, axis).sqrt();
            if len <= 1.0e-6 {
                return ray_vs_sphere(origin, dir, t_max, mid, radius);
            }
            let y_axis = mul3(axis, 1.0 / len);
            let ref_v = if y_axis[1].abs() < 0.9 {
                [0.0, 1.0, 0.0]
            } else {
                [1.0, 0.0, 0.0]
            };
            let x_axis = normalize_or_zero(cross3(ref_v, y_axis));
            let z_axis = cross3(x_axis, y_axis);
            let rel = sub3(origin, mid);
            let lo = [dot3(rel, x_axis), dot3(rel, y_axis), dot3(rel, z_axis)];
            let ld = [dot3(dir, x_axis), dot3(dir, y_axis), dot3(dir, z_axis)];
            let (t, ln) = ray_vs_local_capsule(lo, ld, t_max, radius, 0.5 * len)?;
            let wn = add3(
                add3(mul3(x_axis, ln[0]), mul3(y_axis, ln[1])),
                mul3(z_axis, ln[2]),
            );
            Some((t, normalize_or_zero(wn)))
        }
        _ => None,
    }
}

fn ray_vs_triangle(
    origin: [f32; 3],
    dir: [f32; 3],
    t_max: f32,
    v0: [f32; 3],
    v1: [f32; 3],
    v2: [f32; 3],
) -> Option<(f32, [f32; 3])> {
    let e1 = sub3(v1, v0);
    let e2 = sub3(v2, v0);
    let p = cross3(dir, e2);
    let det = dot3(e1, p);
    if det.abs() < 1.0e-10 {
        return None;
    }
    let inv_det = 1.0 / det;
    let tvec = sub3(origin, v0);
    let u = dot3(tvec, p) * inv_det;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let qvec = cross3(tvec, e1);
    let v = dot3(dir, qvec) * inv_det;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = dot3(e2, qvec) * inv_det;
    if t < 0.0 || t > t_max {
        return None;
    }
    let mut n = normalize_or_zero(cross3(e1, e2));
    if dot3(n, dir) > 0.0 {
        n = mul3(n, -1.0);
    }
    Some((t, n))
}

// ---------------------------------------------------------------------------
// Support functions + van den Bergen (2004) GJK-raycast & GJK overlap
// ---------------------------------------------------------------------------

fn support_convex_local(verts: &[GpuVec4], dir: [f32; 3]) -> [f32; 3] {
    let mut best = [verts[0].data[0], verts[0].data[1], verts[0].data[2]];
    let mut best_d = dot3(best, dir);
    for v in &verts[1..] {
        let p = [v.data[0], v.data[1], v.data[2]];
        let d = dot3(p, dir);
        if d > best_d {
            best_d = d;
            best = p;
        }
    }
    best
}

fn support_body_world(
    pos: [f32; 3],
    q: [f32; 4],
    kind: u32,
    shp: GpuShapeRecord,
    convex_verts: &[GpuVec4],
    dir: [f32; 3],
) -> [f32; 3] {
    let ld = quat_inv_rotate(q, dir);
    let local = match kind {
        SHAPE_KIND_SPHERE => {
            let f = shp.as_f32s();
            let radius = f[0];
            let c = [f[1], f[2], f[3]];
            add3(c, mul3(normalize_or_zero(ld), radius))
        }
        SHAPE_KIND_CAPSULE => {
            let f = shp.as_f32s();
            let radius = f[0];
            let hh = f[1];
            let cap = [0.0, if ld[1] >= 0.0 { hh } else { -hh }, 0.0];
            add3(cap, mul3(normalize_or_zero(ld), radius))
        }
        SHAPE_KIND_BOX => {
            let f = shp.as_f32s();
            [
                if ld[0] >= 0.0 { f[0] } else { -f[0] },
                if ld[1] >= 0.0 { f[1] } else { -f[1] },
                if ld[2] >= 0.0 { f[2] } else { -f[2] },
            ]
        }
        SHAPE_KIND_CONVEX => {
            let (first, count) = shp.convex_span();
            let start = first as usize;
            let end = start.saturating_add(count as usize);
            if count > 0 && end <= convex_verts.len() {
                support_convex_local(&convex_verts[start..end], ld)
            } else {
                [0.0; 3]
            }
        }
        _ => [0.0; 3],
    };
    add3(pos, quat_rotate(q, local))
}

fn support_static_prim(prim: GpuStaticPrim, dir: [f32; 3]) -> Option<[f32; 3]> {
    match prim.kind() {
        STATIC_PRIM_TRIANGLE => {
            let v0 = [prim.p0[0], prim.p0[1], prim.p0[2]];
            let v1 = [prim.p1[0], prim.p1[1], prim.p1[2]];
            let v2 = [prim.p2[0], prim.p2[1], prim.p2[2]];
            let d0 = dot3(v0, dir);
            let d1 = dot3(v1, dir);
            let d2 = dot3(v2, dir);
            if d0 >= d1 && d0 >= d2 {
                Some(v0)
            } else if d1 >= d2 {
                Some(v1)
            } else {
                Some(v2)
            }
        }
        STATIC_PRIM_BOX => {
            let center = [prim.p0[0], prim.p0[1], prim.p0[2]];
            let q = prim.p1;
            let half = [prim.p2[0], prim.p2[1], prim.p2[2]];
            let ld = quat_inv_rotate(q, dir);
            let local = [
                if ld[0] >= 0.0 { half[0] } else { -half[0] },
                if ld[1] >= 0.0 { half[1] } else { -half[1] },
                if ld[2] >= 0.0 { half[2] } else { -half[2] },
            ];
            Some(add3(center, quat_rotate(q, local)))
        }
        STATIC_PRIM_SPHERE => {
            let center = [prim.p0[0], prim.p0[1], prim.p0[2]];
            let r = prim.p1[0];
            Some(add3(center, mul3(normalize_or_zero(dir), r)))
        }
        STATIC_PRIM_CAPSULE => {
            let a = [prim.p0[0], prim.p0[1], prim.p0[2]];
            let b = [prim.p1[0], prim.p1[1], prim.p1[2]];
            let r = prim.p1[3];
            let base = if dot3(b, dir) >= dot3(a, dir) { b } else { a };
            Some(add3(base, mul3(normalize_or_zero(dir), r)))
        }
        _ => None,
    }
}

/// Closest point on a 1..=4 vertex simplex `W` to query point `x` (Ericson 2004 Voronoi regions),
/// returning `(closest_point, reduced_len, reduced_simplex)`.
fn closest_on_simplex(w: &[[f32; 3]; 4], len: usize, x: [f32; 3]) -> ([f32; 3], usize, [[f32; 3]; 4]) {
    let mut out = *w;
    match len {
        1 => (w[0], 1, out),
        2 => {
            let a = w[0];
            let b = w[1];
            let ab = sub3(b, a);
            let denom = dot3(ab, ab);
            if denom <= 1.0e-18 {
                return (a, 1, out);
            }
            let t = dot3(sub3(x, a), ab) / denom;
            if t <= 0.0 {
                (a, 1, out)
            } else if t >= 1.0 {
                out[0] = b;
                (b, 1, out)
            } else {
                (add3(a, mul3(ab, t)), 2, out)
            }
        }
        3 => closest_on_triangle(w[0], w[1], w[2], x),
        4 => closest_on_tetrahedron(w[0], w[1], w[2], w[3], x),
        _ => ([0.0; 3], 0, out),
    }
}

fn closest_on_triangle(
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
    p: [f32; 3],
) -> ([f32; 3], usize, [[f32; 3]; 4]) {
    let mut out = [[0.0; 3]; 4];
    let ab = sub3(b, a);
    let ac = sub3(c, a);
    let ap = sub3(p, a);
    let d1 = dot3(ab, ap);
    let d2 = dot3(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        out[0] = a;
        return (a, 1, out);
    }
    let bp = sub3(p, b);
    let d3 = dot3(ab, bp);
    let d4 = dot3(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        out[0] = b;
        return (b, 1, out);
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        out[0] = a;
        out[1] = b;
        return (add3(a, mul3(ab, v)), 2, out);
    }
    let cp = sub3(p, c);
    let d5 = dot3(ab, cp);
    let d6 = dot3(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        out[0] = c;
        return (c, 1, out);
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        out[0] = a;
        out[1] = c;
        return (add3(a, mul3(ac, w)), 2, out);
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        out[0] = b;
        out[1] = c;
        return (add3(b, mul3(sub3(c, b), w)), 2, out);
    }
    let denom = 1.0 / (va + vb + vc);
    let v = vb * denom;
    let w = vc * denom;
    out[0] = a;
    out[1] = b;
    out[2] = c;
    (add3(a, add3(mul3(ab, v), mul3(ac, w))), 3, out)
}

fn point_outside_plane(p: [f32; 3], a: [f32; 3], b: [f32; 3], c: [f32; 3], d: [f32; 3]) -> bool {
    let n = cross3(sub3(b, a), sub3(c, a));
    let sign_p = dot3(sub3(p, a), n);
    let sign_d = dot3(sub3(d, a), n);
    sign_p * sign_d < 0.0
}

fn closest_on_tetrahedron(
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
    d: [f32; 3],
    p: [f32; 3],
) -> ([f32; 3], usize, [[f32; 3]; 4]) {
    let mut best_pt = p;
    let mut best_dist_sq = f32::INFINITY;
    let mut best_len = 4usize;
    let mut best_w = [a, b, c, d];
    let mut outside_any = false;

    let faces = [(a, b, c, d), (a, c, d, b), (a, d, b, c), (b, d, c, a)];
    for (f0, f1, f2, opp) in faces {
        if point_outside_plane(p, f0, f1, f2, opp) {
            outside_any = true;
            let (q, l, w) = closest_on_triangle(f0, f1, f2, p);
            let diff = sub3(q, p);
            let d2 = dot3(diff, diff);
            if d2 < best_dist_sq {
                best_dist_sq = d2;
                best_pt = q;
                best_len = l;
                best_w = w;
            }
        }
    }
    if !outside_any {
        return (p, 4, [a, b, c, d]);
    }
    (best_pt, best_len, best_w)
}

/// Splits a shape into its core (point for a sphere, segment for a capsule, the shape itself for a
/// polytope) and the radius that inflates the core.
fn split_core_radius(kind: u32, shp: GpuShapeRecord) -> (GpuShapeRecord, f32) {
    if kind == SHAPE_KIND_SPHERE || kind == SHAPE_KIND_CAPSULE {
        let mut core = shp;
        core.words[0] = 0.0_f32.to_bits();
        return (core, shp.as_f32s()[0]);
    }
    (shp, 0.0)
}

/// [`split_core_radius`] for a static primitive.
fn split_static_core_radius(prim: GpuStaticPrim) -> (GpuStaticPrim, f32) {
    let mut core = prim;
    let lane = match prim.kind() {
        STATIC_PRIM_SPHERE => 0,
        STATIC_PRIM_CAPSULE => 3,
        _ => return (prim, 0.0),
    };
    core.p1[lane] = 0.0;
    (core, prim.p1[lane])
}

/// van den Bergen (2004) GJK-raycast of ray `x(t) = t * r` (`t in [0, best_t]`) against the convex
/// core set `C` inflated by `radius`, where `C` is given by `support_c(dir)` and a point `p0 in C`.
///
/// Curved surfaces stay out of the support mapping: on a rounded set GJK only converges
/// asymptotically and `f32` rounding stops it short of any fixed tolerance, while on the polytope
/// core it ends after finitely many support points.
fn gjk_raycast_origin<F: Fn([f32; 3]) -> [f32; 3]>(
    r: [f32; 3],
    best_t: f32,
    p0: [f32; 3],
    radius: f32,
    support_c: F,
) -> Option<(f32, [f32; 3])> {
    let mut lambda = 0.0_f32;
    let mut x = [0.0; 3];
    let mut n = [0.0; 3];
    let mut w_pts = [[0.0; 3]; 4];
    let mut w_len = 0usize;
    let mut v = sub3(x, p0);
    if dot3(v, v) <= EPS * EPS {
        return Some((0.0, mul3(normalize_or_zero(r), -1.0)));
    }

    let mut stall_reach = 0.0_f32;
    for _ in 0..GJK_MAX_ITERS {
        let p = support_c(v);
        // Signed gap, scaled by |v|, between `x` and the supporting plane of the inflated set.
        let gap = dot3(v, sub3(x, p)) - radius * dot3(v, v).sqrt();
        if gap > 0.0 {
            let vr = dot3(v, r);
            if vr >= 0.0 {
                return None;
            }
            lambda -= gap / vr;
            if lambda > best_t {
                return None;
            }
            x = mul3(r, lambda);
            n = normalize_or_zero(v);
            w_len = 0;
        }
        // Avoid duplicate vertex insertion that would stall simplex reduction.
        let mut dup = false;
        for pt in w_pts.iter().take(w_len) {
            let d = sub3(*pt, p);
            if dot3(d, d) <= 1.0e-12 {
                dup = true;
                break;
            }
        }
        if !dup && w_len < 4 {
            w_pts[w_len] = p;
            w_len += 1;
        }
        let (c, new_len, new_w) = closest_on_simplex(&w_pts, w_len, x);
        w_pts = new_w;
        w_len = new_len;
        v = sub3(x, c);

        let mut scale_sq = dot3(x, x);
        for pt in w_pts.iter().take(w_len) {
            scale_sq = scale_sq.max(dot3(*pt, *pt));
        }
        let scale = scale_sq.sqrt();
        let dist = dot3(v, v).sqrt();
        if dist <= radius + EPS.max(CAST_REL_TOL * scale) {
            return Some((lambda, n));
        }
        // No separating plane and no new support point: only rounding keeps `x` off the surface.
        stall_reach = radius + CAST_STALL_REL_TOL * scale;
        if dup && gap <= 0.0 {
            break;
        }
    }
    (dot3(v, v).sqrt() <= stall_reach).then_some((lambda, n))
}

fn gjk_shape_cast_vs_body(
    query: BodyGeom,
    disp: [f32; 3],
    best_t: f32,
    body: BodyGeom,
    convex_verts: &[GpuVec4],
) -> Option<(f32, [f32; 3])> {
    let (body_core, body_radius) = split_core_radius(body.kind, body.shp);
    let (query_core, query_radius) = split_core_radius(query.kind, query.shp);
    // Supports are taken relative to the query so that rounding scales with the pair, not with the
    // distance from the world origin.
    let rel = sub3(body.pos, query.pos);
    let support_c = |d: [f32; 3]| -> [f32; 3] {
        let sb = support_body_world(rel, body.ori, body.kind, body_core, convex_verts, d);
        let sa = support_body_world([0.0; 3], query.ori, query.kind, query_core, &[], mul3(d, -1.0));
        sub3(sb, sa)
    };
    gjk_raycast_origin(disp, best_t, rel, body_radius + query_radius, support_c)
}

fn gjk_shape_cast_vs_static(
    q_pos: [f32; 3],
    q_ori: [f32; 4],
    q_kind: u32,
    q_shp: GpuShapeRecord,
    disp: [f32; 3],
    best_t: f32,
    prim: GpuStaticPrim,
) -> Option<(f32, [f32; 3])> {
    if prim.kind() == STATIC_PRIM_HALF_SPACE {
        let n = [prim.p0[0], prim.p0[1], prim.p0[2]];
        let offset = prim.p1[0];
        let lowest = support_body_world(q_pos, q_ori, q_kind, q_shp, &[], mul3(n, -1.0));
        let dist = dot3(n, lowest) - offset;
        if dist <= 0.0 {
            return Some((0.0, n));
        }
        let denom = dot3(n, disp);
        if denom >= -1.0e-12 {
            return None;
        }
        let t = -dist / denom;
        if t >= 0.0 && t <= best_t {
            return Some((t, n));
        }
        return None;
    }
    let (prim_core, prim_radius) = split_static_core_radius(prim);
    let (query_core, query_radius) = split_core_radius(q_kind, q_shp);
    let sb0 = support_static_prim(prim_core, [1.0, 0.0, 0.0])?;
    let p0 = sub3(sb0, q_pos);
    let support_c = |d: [f32; 3]| -> [f32; 3] {
        let sb = sub3(support_static_prim(prim_core, d).unwrap_or(sb0), q_pos);
        let sa = support_body_world([0.0; 3], q_ori, q_kind, query_core, &[], mul3(d, -1.0));
        sub3(sb, sa)
    };
    gjk_raycast_origin(disp, best_t, p0, prim_radius + query_radius, support_c)
}

fn gjk_overlap_origin<F: Fn([f32; 3]) -> [f32; 3]>(p0: [f32; 3], support_c: F) -> bool {
    let mut w_pts = [[0.0; 3]; 4];
    let mut w_len = 0usize;
    let mut v = mul3(p0, -1.0);
    if dot3(v, v) <= EPS * EPS {
        return true;
    }
    for _ in 0..GJK_MAX_ITERS {
        let p = support_c(v);
        if dot3(v, p) < 0.0 {
            return false;
        }
        let mut dup = false;
        for pt in w_pts.iter().take(w_len) {
            let d = sub3(*pt, p);
            if dot3(d, d) <= 1.0e-12 {
                dup = true;
                break;
            }
        }
        if !dup && w_len < 4 {
            w_pts[w_len] = p;
            w_len += 1;
        }
        let (c, new_len, new_w) = closest_on_simplex(&w_pts, w_len, [0.0; 3]);
        w_pts = new_w;
        w_len = new_len;
        v = mul3(c, -1.0);
        if dot3(v, v) <= EPS * EPS {
            return true;
        }
        if dup {
            return false;
        }
    }
    false
}

fn aabb_overlaps_body(
    min: [f32; 3],
    max: [f32; 3],
    pos: [f32; 3],
    q: [f32; 4],
    kind: u32,
    shp: GpuShapeRecord,
    convex_verts: &[GpuVec4],
) -> bool {
    let center = mul3(add3(min, max), 0.5);
    let half = mul3(sub3(max, min), 0.5);
    if kind == SHAPE_KIND_SPHERE {
        let f = shp.as_f32s();
        let sc = add3(pos, quat_rotate(q, [f[1], f[2], f[3]]));
        let clamped = [
            sc[0].clamp(min[0], max[0]),
            sc[1].clamp(min[1], max[1]),
            sc[2].clamp(min[2], max[2]),
        ];
        let d = sub3(sc, clamped);
        return dot3(d, d) <= f[0] * f[0];
    }
    let aabb_shp = GpuShapeRecord::box_extents(half[0], half[1], half[2]);
    let p0 = sub3(pos, center);
    gjk_overlap_origin(p0, |d| {
        let sb = support_body_world(pos, q, kind, shp, convex_verts, d);
        let sa = support_body_world(
            center,
            [0.0, 0.0, 0.0, 1.0],
            SHAPE_KIND_BOX,
            aabb_shp,
            &[],
            mul3(d, -1.0),
        );
        sub3(sb, sa)
    })
}

fn sphere_overlaps_body(
    center: [f32; 3],
    radius: f32,
    pos: [f32; 3],
    q: [f32; 4],
    kind: u32,
    shp: GpuShapeRecord,
    convex_verts: &[GpuVec4],
) -> bool {
    match kind {
        SHAPE_KIND_SPHERE => {
            let f = shp.as_f32s();
            let sc = add3(pos, quat_rotate(q, [f[1], f[2], f[3]]));
            let d = sub3(center, sc);
            let sum = radius + f[0];
            dot3(d, d) <= sum * sum
        }
        SHAPE_KIND_BOX => {
            let f = shp.as_f32s();
            let lc = quat_inv_rotate(q, sub3(center, pos));
            let clamped = [
                lc[0].clamp(-f[0], f[0]),
                lc[1].clamp(-f[1], f[1]),
                lc[2].clamp(-f[2], f[2]),
            ];
            let d = sub3(lc, clamped);
            dot3(d, d) <= radius * radius
        }
        SHAPE_KIND_CAPSULE => {
            let f = shp.as_f32s();
            let lc = quat_inv_rotate(q, sub3(center, pos));
            let cy = lc[1].clamp(-f[1], f[1]);
            let d = sub3(lc, [0.0, cy, 0.0]);
            let sum = radius + f[0];
            dot3(d, d) <= sum * sum
        }
        SHAPE_KIND_CONVEX => {
            let sph_shp = GpuShapeRecord::sphere(radius, [0.0; 3]);
            let p0 = sub3(pos, center);
            gjk_overlap_origin(p0, |d| {
                let sb = support_body_world(pos, q, kind, shp, convex_verts, d);
                let sa = support_body_world(
                    center,
                    [0.0, 0.0, 0.0, 1.0],
                    SHAPE_KIND_SPHERE,
                    sph_shp,
                    &[],
                    mul3(d, -1.0),
                );
                sub3(sb, sa)
            })
        }
        _ => false,
    }
}
