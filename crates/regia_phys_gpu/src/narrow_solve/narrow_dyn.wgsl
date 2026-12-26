// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics analytic narrowphase for dynamic/kinematic pairs:
// Sphere, Capsule, and Box against each other (`docs/specs/146-gpu-physics.md` § 4 item 3;
// ADR-15690, ADR-15786). Convex hull pairs are handled by `narrow_convex.wgsl` so this hot
// shader keeps a small register footprint at 100,000 bodies.
//
// Baseline WebGPU limits only: f32/u32, 32-bit atomics, 1 uniform + 7 storage buffers,
// workgroup size 64.

struct NarrowSolveUniform {
    body_count: u32,
    max_manifolds: u32,
    max_impulses: u32,
    max_gs_colors: u32,
    h: f32,
    inv_h: f32,
    compliance: f32,
    friction: f32,
    post_integrate: u32,
    _reserved0: u32,
    frame_lo: u32,
    frame_hi: u32,
    max_dyn_pairs: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    _pad0: u32,
}

struct GpuContactManifold {
    body_a: u32,
    body_b: u32,
    point_count: u32,
    flags: u32,
    normal_compliance: vec4<f32>,
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
    p3: vec4<f32>,
    lambdas: vec4<f32>,
    biases: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: NarrowSolveUniform;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> orientations: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> flags_buf: array<vec4<u32>>;
@group(0) @binding(4) var<storage, read> shapes: array<vec4<u32>>;
@group(0) @binding(5) var<storage, read> pair_out: array<vec2<u32>>;
@group(0) @binding(6) var<storage, read_write> manifolds: array<GpuContactManifold>;
@group(0) @binding(7) var<storage, read_write> narrow_meta: array<atomic<u32>>;

const BODY_TYPE_DYNAMIC: u32 = 0u;
const SHAPE_KIND_SPHERE: u32 = 0u;
const SHAPE_KIND_CAPSULE: u32 = 1u;
const SHAPE_KIND_BOX: u32 = 2u;
const SHAPE_KIND_CONVEX: u32 = 3u;

const MANIFOLD_FLAG_KINEMATIC_B: u32 = 2u;
const MANIFOLD_FLAG_KINEMATIC_A: u32 = 4u;
const MANIFOLD_UNCOLORED_SHIFTED: u32 = 0xff00u;

const TOUCH_EPS: f32 = 1.0e-4;

struct ManifoldOut {
    count: u32,
    normal: vec3<f32>,
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
    p3: vec4<f32>,
}

struct DynEvalOut {
    slot_a: u32,
    slot_b: u32,
    flags: u32,
    mf: ManifoldOut,
}

var<workgroup> wg_dyn_count: u32;
var<workgroup> wg_hit_count: atomic<u32>;
var<workgroup> wg_base_out: u32;

fn empty_manifold() -> ManifoldOut {
    return ManifoldOut(0u, vec3<f32>(0.0, 1.0, 0.0), vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0));
}

fn cross3(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        a.y * b.z - a.z * b.y,
        a.z * b.x - a.x * b.z,
        a.x * b.y - a.y * b.x,
    );
}

fn quat_rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let qv = q.xyz;
    let s = q.w;
    let t1 = cross3(qv, v);
    let t2 = t1 + s * v;
    let t3 = cross3(qv, t2);
    return v + 2.0 * t3;
}

fn quat_inv_rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let qv = q.xyz;
    let s = q.w;
    let t1 = cross3(qv, v);
    let t2 = t1 - s * v;
    let t3 = cross3(qv, t2);
    return v + 2.0 * t3;
}

fn sphere_center(pos: vec3<f32>, q: vec4<f32>, shp: vec4<u32>) -> vec3<f32> {
    if shp.y == 0u && shp.z == 0u && shp.w == 0u {
        return pos;
    }
    let lc = vec3<f32>(bitcast<f32>(shp.y), bitcast<f32>(shp.z), bitcast<f32>(shp.w));
    return pos + quat_rotate(q, lc);
}

fn sphere_vs_sphere(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    pos_b: vec3<f32>,
    q_b: vec4<f32>,
    shp_b: vec4<u32>,
) -> ManifoldOut {
    let c_a = sphere_center(pos_a, q_a, shp_a);
    let c_b = sphere_center(pos_b, q_b, shp_b);
    let r_a = bitcast<f32>(shp_a.x);
    let r_b = bitcast<f32>(shp_b.x);
    let delta = c_b - c_a;
    let dist_sq = dot(delta, delta);
    let r_sum = r_a + r_b;
    let max_d = r_sum + TOUCH_EPS;
    if dist_sq > max_d * max_d {
        return empty_manifold();
    }
    let dist = sqrt(dist_sq);
    let raw_pen = r_sum - dist;
    if raw_pen < -TOUCH_EPS {
        return empty_manifold();
    }
    let pen = max(raw_pen, 0.0);
    var n = vec3<f32>(1.0, 0.0, 0.0);
    if dist > 1.0e-7 {
        n = delta / dist;
    }
    let pt = c_a + n * (r_a - 0.5 * pen);
    var out = empty_manifold();
    out.count = 1u;
    out.normal = n;
    out.p0 = vec4<f32>(pt, pen);
    return out;
}

fn sphere_vs_capsule(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    pos_b: vec3<f32>,
    q_b: vec4<f32>,
    shp_b: vec4<u32>,
) -> ManifoldOut {
    let c_a = sphere_center(pos_a, q_a, shp_a);
    let r_a = bitcast<f32>(shp_a.x);
    let r_b = bitcast<f32>(shp_b.x);
    let hh_b = bitcast<f32>(shp_b.y);
    let axis = quat_rotate(q_b, vec3<f32>(0.0, hh_b, 0.0));
    let p0 = pos_b - axis;
    let p1 = pos_b + axis;
    let ab = p1 - p0;
    let ab_sq = dot(ab, ab);
    let t = select(0.0, clamp(dot(c_a - p0, ab) / ab_sq, 0.0, 1.0), ab_sq > 1.0e-12);
    let closest = p0 + ab * t;
    let delta = closest - c_a;
    let dist = length(delta);
    let r_sum = r_a + r_b;
    let raw_pen = r_sum - dist;
    if raw_pen < -TOUCH_EPS {
        return empty_manifold();
    }
    let pen = max(raw_pen, 0.0);
    var n = vec3<f32>(1.0, 0.0, 0.0);
    if dist > 1.0e-7 {
        n = delta / dist;
    }
    let pt = c_a + n * (r_a - 0.5 * pen);
    var out = empty_manifold();
    out.count = 1u;
    out.normal = n;
    out.p0 = vec4<f32>(pt, pen);
    return out;
}

fn sphere_vs_box(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    pos_b: vec3<f32>,
    q_b: vec4<f32>,
    shp_b: vec4<u32>,
) -> ManifoldOut {
    let c_a = sphere_center(pos_a, q_a, shp_a);
    let r_a = bitcast<f32>(shp_a.x);
    let half_b = vec3<f32>(bitcast<f32>(shp_b.x), bitcast<f32>(shp_b.y), bitcast<f32>(shp_b.z));
    let local_c = quat_inv_rotate(q_b, c_a - pos_b);
    let clamped = clamp(local_c, -half_b, half_b);
    let diff = clamped - local_c;
    let dist_sq = dot(diff, diff);
    var out = empty_manifold();
    if dist_sq > 1.0e-12 {
        let dist = sqrt(dist_sq);
        let raw_pen = r_a - dist;
        if raw_pen < -TOUCH_EPS {
            return out;
        }
        let pen = max(raw_pen, 0.0);
        let n_local = diff / dist;
        let n = quat_rotate(q_b, n_local);
        let pt_b = pos_b + quat_rotate(q_b, clamped);
        let pt = pt_b - n * (0.5 * pen);
        out.count = 1u;
        out.normal = n;
        out.p0 = vec4<f32>(pt, pen);
        return out;
    }
    // Sphere center inside box: push out along shallowest face axis.
    let dx = half_b.x - abs(local_c.x);
    let dy = half_b.y - abs(local_c.y);
    let dz = half_b.z - abs(local_c.z);
    var n_local = vec3<f32>(0.0, 0.0, 0.0);
    var face_pt = local_c;
    var depth = dx;
    if dx <= dy && dx <= dz {
        let s = select(-1.0, 1.0, local_c.x >= 0.0);
        n_local = vec3<f32>(-s, 0.0, 0.0);
        face_pt.x = s * half_b.x;
        depth = dx;
    } else if dy <= dz {
        let s = select(-1.0, 1.0, local_c.y >= 0.0);
        n_local = vec3<f32>(0.0, -s, 0.0);
        face_pt.y = s * half_b.y;
        depth = dy;
    } else {
        let s = select(-1.0, 1.0, local_c.z >= 0.0);
        n_local = vec3<f32>(0.0, 0.0, -s);
        face_pt.z = s * half_b.z;
        depth = dz;
    }
    out.count = 1u;
    out.normal = quat_rotate(q_b, n_local);
    out.p0 = vec4<f32>(pos_b + quat_rotate(q_b, face_pt), r_a + depth);
    return out;
}

// Ericson, Real-Time Collision Detection (2005) § 5.1.9: closest points of two segments.
fn closest_pt_seg_seg(p1: vec3<f32>, q1: vec3<f32>, p2: vec3<f32>, q2: vec3<f32>) -> vec2<f32> {
    let d1 = q1 - p1;
    let d2 = q2 - p2;
    let r = p1 - p2;
    let a = dot(d1, d1);
    let e = dot(d2, d2);
    let f = dot(d2, r);
    var s = 0.0;
    var t = 0.0;
    if a <= 1.0e-12 && e <= 1.0e-12 {
        return vec2<f32>(0.0, 0.0);
    }
    if a <= 1.0e-12 {
        t = clamp(f / e, 0.0, 1.0);
    } else {
        let c = dot(d1, r);
        if e <= 1.0e-12 {
            s = clamp(-c / a, 0.0, 1.0);
        } else {
            let b = dot(d1, d2);
            let denom = a * e - b * b;
            if denom > 1.0e-12 {
                s = clamp((b * f - c * e) / denom, 0.0, 1.0);
            } else {
                s = 0.0;
            }
            let tnom = b * s + f;
            if tnom < 0.0 {
                t = 0.0;
                s = clamp(-c / a, 0.0, 1.0);
            } else if tnom > e {
                t = 1.0;
                s = clamp((b - c) / a, 0.0, 1.0);
            } else {
                t = tnom / e;
            }
        }
    }
    return vec2<f32>(s, t);
}

fn capsule_vs_capsule(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    pos_b: vec3<f32>,
    q_b: vec4<f32>,
    shp_b: vec4<u32>,
) -> ManifoldOut {
    let r_a = bitcast<f32>(shp_a.x);
    let hh_a = bitcast<f32>(shp_a.y);
    let r_b = bitcast<f32>(shp_b.x);
    let hh_b = bitcast<f32>(shp_b.y);
    let ax_a = quat_rotate(q_a, vec3<f32>(0.0, hh_a, 0.0));
    let ax_b = quat_rotate(q_b, vec3<f32>(0.0, hh_b, 0.0));
    let a0 = pos_a - ax_a;
    let a1 = pos_a + ax_a;
    let b0 = pos_b - ax_b;
    let b1 = pos_b + ax_b;

    let st = closest_pt_seg_seg(a0, a1, b0, b1);
    let ca = a0 + (a1 - a0) * st.x;
    let cb = b0 + (b1 - b0) * st.y;
    let delta = cb - ca;
    let dist = length(delta);
    let r_sum = r_a + r_b;
    let raw_pen = r_sum - dist;
    if raw_pen < -TOUCH_EPS {
        return empty_manifold();
    }
    let pen = max(raw_pen, 0.0);
    var n = vec3<f32>(1.0, 0.0, 0.0);
    if dist > 1.0e-7 {
        n = delta / dist;
    } else {
        let perp = cross3(ax_a, vec3<f32>(1.0, 0.0, 0.0));
        if dot(perp, perp) > 1.0e-8 {
            n = normalize(perp);
        }
    }
    var out = empty_manifold();
    out.normal = n;
    let pt0 = ca + n * (r_a - 0.5 * pen);
    out.p0 = vec4<f32>(pt0, pen);
    out.count = 1u;

    // Parallel capsules: emit a 2-point manifold spanning the overlapping segment projection.
    if hh_a > 1.0e-4 && hh_b > 1.0e-4 {
        let dir_a = ax_a / hh_a;
        let dir_b = ax_b / hh_b;
        if abs(dot(dir_a, dir_b)) > 0.995 {
            let p_b0 = dot(b0 - pos_a, dir_a);
            let p_b1 = dot(b1 - pos_a, dir_a);
            let lo = max(-hh_a, min(p_b0, p_b1));
            let hi = min(hh_a, max(p_b0, p_b1));
            if hi - lo > 1.0e-3 {
                let pa_lo = pos_a + dir_a * lo;
                let pa_hi = pos_a + dir_a * hi;
                out.p0 = vec4<f32>(pa_lo + n * (r_a - 0.5 * pen), pen);
                out.p1 = vec4<f32>(pa_hi + n * (r_a - 0.5 * pen), pen);
                out.count = 2u;
            }
        }
    }
    return out;
}

fn seg_aabb_dist_sq(p: vec3<f32>, half: vec3<f32>) -> f32 {
    let q = clamp(p, -half, half);
    let d = p - q;
    return dot(d, d);
}

fn capsule_vs_box(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    pos_b: vec3<f32>,
    q_b: vec4<f32>,
    shp_b: vec4<u32>,
) -> ManifoldOut {
    let r_a = bitcast<f32>(shp_a.x);
    let hh_a = bitcast<f32>(shp_a.y);
    let half_b = vec3<f32>(bitcast<f32>(shp_b.x), bitcast<f32>(shp_b.y), bitcast<f32>(shp_b.z));

    let axis_w = quat_rotate(q_a, vec3<f32>(0.0, hh_a, 0.0));
    let p0 = quat_inv_rotate(q_b, (pos_a - axis_w) - pos_b);
    let p1 = quat_inv_rotate(q_b, (pos_a + axis_w) - pos_b);
    let d = p1 - p0;

    // Exact convex piecewise-quadratic minimum of dist_sq(p0 + t*d, [-half_b, half_b]) on [0, 1].
    // Collect slab crossing breakpoints (0, 1, and up to 6 face crossings) and minimize on each interval.
    var ts: array<f32, 8>;
    ts[0] = 0.0;
    ts[1] = 1.0;
    var tc = 2u;
    for (var axis = 0u; axis < 3u; axis = axis + 1u) {
        let da = d[axis];
        if abs(da) > 1.0e-10 {
            let t_lo = (-half_b[axis] - p0[axis]) / da;
            if t_lo > 0.0 && t_lo < 1.0 {
                ts[tc] = t_lo;
                tc = tc + 1u;
            }
            let t_hi = (half_b[axis] - p0[axis]) / da;
            if t_hi > 0.0 && t_hi < 1.0 {
                ts[tc] = t_hi;
                tc = tc + 1u;
            }
        }
    }
    // Insertion sort up to 8 breakpoints.
    for (var i = 1u; i < tc; i = i + 1u) {
        let key = ts[i];
        var j = i;
        while j > 0u && ts[j - 1u] > key {
            ts[j] = ts[j - 1u];
            j = j - 1u;
        }
        ts[j] = key;
    }

    var best_t = 0.0;
    var best_d2 = seg_aabb_dist_sq(p0, half_b);
    let d2_end = seg_aabb_dist_sq(p1, half_b);
    if d2_end < best_d2 {
        best_d2 = d2_end;
        best_t = 1.0;
    }
    for (var i = 0u; i + 1u < tc; i = i + 1u) {
        let ta = ts[i];
        let tb = ts[i + 1u];
        if tb - ta <= 1.0e-7 {
            continue;
        }
        let tm = 0.5 * (ta + tb);
        let pm = p0 + d * tm;
        var quad_a = 0.0;
        var quad_b = 0.0;
        for (var k = 0u; k < 3u; k = k + 1u) {
            if pm[k] < -half_b[k] {
                let off = p0[k] + half_b[k];
                quad_a = quad_a + d[k] * d[k];
                quad_b = quad_b + off * d[k];
            } else if pm[k] > half_b[k] {
                let off = p0[k] - half_b[k];
                quad_a = quad_a + d[k] * d[k];
                quad_b = quad_b + off * d[k];
            }
        }
        let cand_t = select(tm, clamp(-quad_b / quad_a, ta, tb), quad_a > 1.0e-12);
        let cand_d2 = seg_aabb_dist_sq(p0 + d * cand_t, half_b);
        if cand_d2 < best_d2 {
            best_d2 = cand_d2;
            best_t = cand_t;
        }
    }

    let p_seg = p0 + d * best_t;
    let p_box = clamp(p_seg, -half_b, half_b);
    let diff = p_box - p_seg;
    var out = empty_manifold();

    if best_d2 > 1.0e-12 {
        let dist = sqrt(best_d2);
        let raw_pen = r_a - dist;
        if raw_pen < -TOUCH_EPS {
            return out;
        }
        let pen = max(raw_pen, 0.0);
        let n_local = diff / dist;
        let n_world = quat_rotate(q_b, n_local);
        out.normal = n_world;
        let pt_b = pos_b + quat_rotate(q_b, p_box);
        out.p0 = vec4<f32>(pt_b - n_world * (0.5 * pen), pen);
        out.count = 1u;

        // If the capsule axis is nearly parallel to the contact face, clip segment endpoints for 2 points.
        let d_len = length(d);
        if d_len > 1.0e-4 && abs(dot(d / d_len, n_local)) < 0.05 {
            var t_lo = 0.0;
            var t_hi = 1.0;
            for (var k = 0u; k < 3u; k = k + 1u) {
                if abs(n_local[k]) < 0.5 && abs(d[k]) > 1.0e-7 {
                    let s0 = (-half_b[k] - p0[k]) / d[k];
                    let s1 = (half_b[k] - p0[k]) / d[k];
                    t_lo = max(t_lo, min(s0, s1));
                    t_hi = min(t_hi, max(s0, s1));
                }
            }
            if t_hi - t_lo > 1.0e-3 {
                let qa = p0 + d * t_lo;
                let qb = p0 + d * t_hi;
                let pen0 = r_a - sqrt(seg_aabb_dist_sq(qa, half_b));
                let pen1 = r_a - sqrt(seg_aabb_dist_sq(qb, half_b));
                if pen0 >= -TOUCH_EPS && pen1 >= -TOUCH_EPS {
                    let wa = pos_b + quat_rotate(q_b, qa) + n_world * (r_a - 0.5 * max(pen0, 0.0));
                    let wb = pos_b + quat_rotate(q_b, qb) + n_world * (r_a - 0.5 * max(pen1, 0.0));
                    out.p0 = vec4<f32>(wa, max(pen0, 0.0));
                    out.p1 = vec4<f32>(wb, max(pen1, 0.0));
                    out.count = 2u;
                }
            }
        }
        return out;
    }

    // Segment intersects box interior: resolve along shallowest box face axis at midpoint.
    let dx = half_b.x - abs(p_seg.x);
    let dy = half_b.y - abs(p_seg.y);
    let dz = half_b.z - abs(p_seg.z);
    var n_local = vec3<f32>(0.0, 0.0, 0.0);
    var face_pt = p_seg;
    var depth = dx;
    if dx <= dy && dx <= dz {
        let s = select(-1.0, 1.0, p_seg.x >= 0.0);
        n_local = vec3<f32>(-s, 0.0, 0.0);
        face_pt.x = s * half_b.x;
        depth = dx;
    } else if dy <= dz {
        let s = select(-1.0, 1.0, p_seg.y >= 0.0);
        n_local = vec3<f32>(0.0, -s, 0.0);
        face_pt.y = s * half_b.y;
        depth = dy;
    } else {
        let s = select(-1.0, 1.0, p_seg.z >= 0.0);
        n_local = vec3<f32>(0.0, 0.0, -s);
        face_pt.z = s * half_b.z;
        depth = dz;
    }
    out.count = 1u;
    out.normal = quat_rotate(q_b, n_local);
    out.p0 = vec4<f32>(pos_b + quat_rotate(q_b, face_pt), r_a + depth);
    return out;
}

fn box_axis(q: vec4<f32>, axis: u32) -> vec3<f32> {
    if axis == 0u {
        return quat_rotate(q, vec3<f32>(1.0, 0.0, 0.0));
    }
    if axis == 1u {
        return quat_rotate(q, vec3<f32>(0.0, 1.0, 0.0));
    }
    return quat_rotate(q, vec3<f32>(0.0, 0.0, 1.0));
}

fn reduce_points_4(
    pts: ptr<function, array<vec4<f32>, 8>>,
    count: u32,
    normal: vec3<f32>,
) -> ManifoldOut {
    var out = empty_manifold();
    out.normal = normal;
    if count == 0u {
        return out;
    }
    if count <= 4u {
        out.count = count;
        out.p0 = (*pts)[0];
        if count > 1u { out.p1 = (*pts)[1]; }
        if count > 2u { out.p2 = (*pts)[2]; }
        if count > 3u { out.p3 = (*pts)[3]; }
        return out;
    }
    // Deepest point.
    var i0 = 0u;
    for (var i = 1u; i < count; i = i + 1u) {
        if (*pts)[i].w > (*pts)[i0].w {
            i0 = i;
        }
    }
    // Furthest from i0.
    var i1 = i0;
    var max_d2 = -1.0;
    let p0 = (*pts)[i0].xyz;
    for (var i = 0u; i < count; i = i + 1u) {
        let diff = (*pts)[i].xyz - p0;
        let d2 = dot(diff, diff);
        if d2 > max_d2 {
            max_d2 = d2;
            i1 = i;
        }
    }
    // Max triangle area with (i0, i1).
    var i2 = i1;
    var max_area = -1.0;
    let p1 = (*pts)[i1].xyz;
    let e01 = p1 - p0;
    for (var i = 0u; i < count; i = i + 1u) {
        let area = abs(dot(cross3(e01, (*pts)[i].xyz - p0), normal));
        if area > max_area {
            max_area = area;
            i2 = i;
        }
    }
    // Max remaining quad area.
    var i3 = i2;
    var max_quad = -1.0;
    let p2 = (*pts)[i2].xyz;
    for (var i = 0u; i < count; i = i + 1u) {
        if i == i0 || i == i1 || i == i2 {
            continue;
        }
        let pi = (*pts)[i].xyz;
        let a0 = abs(dot(cross3(p1 - p0, pi - p0), normal));
        let a1 = abs(dot(cross3(p2 - p1, pi - p1), normal));
        let a2 = abs(dot(cross3(p0 - p2, pi - p2), normal));
        let score = max(a0, max(a1, a2));
        if score > max_quad {
            max_quad = score;
            i3 = i;
        }
    }
    out.count = 4u;
    out.p0 = (*pts)[i0];
    out.p1 = (*pts)[i1];
    out.p2 = (*pts)[i2];
    out.p3 = (*pts)[i3];
    return out;
}

// 15-axis SAT + Sutherland-Hodgman face clipping (Gregorius GDC 2013, Ericson § 4.4.1).
fn box_vs_box(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    pos_b: vec3<f32>,
    q_b: vec4<f32>,
    shp_b: vec4<u32>,
) -> ManifoldOut {
    let ha = vec3<f32>(bitcast<f32>(shp_a.x), bitcast<f32>(shp_a.y), bitcast<f32>(shp_a.z));
    let hb = vec3<f32>(bitcast<f32>(shp_b.x), bitcast<f32>(shp_b.y), bitcast<f32>(shp_b.z));

    var ra: array<vec3<f32>, 3>;
    ra[0] = box_axis(q_a, 0u);
    ra[1] = box_axis(q_a, 1u);
    ra[2] = box_axis(q_a, 2u);

    var rb: array<vec3<f32>, 3>;
    rb[0] = box_axis(q_b, 0u);
    rb[1] = box_axis(q_b, 1u);
    rb[2] = box_axis(q_b, 2u);

    let t_world = pos_b - pos_a;
    let t_a = vec3<f32>(dot(t_world, ra[0]), dot(t_world, ra[1]), dot(t_world, ra[2]));

    var abs_c: array<vec3<f32>, 3>;
    for (var i = 0u; i < 3u; i = i + 1u) {
        let row = vec3<f32>(dot(ra[i], rb[0]), dot(ra[i], rb[1]), dot(ra[i], rb[2]));
        abs_c[i] = abs(row) + vec3<f32>(1.0e-6);
    }

    var min_pen = 1.0e30;
    var best_axis = 0u;
    var best_normal = ra[0];

    // 3 face axes of A.
    for (var i = 0u; i < 3u; i = i + 1u) {
        let proj_a = ha[i];
        let proj_b = dot(hb, abs_c[i]);
        let sep = abs(t_a[i]) - (proj_a + proj_b);
        if sep > TOUCH_EPS {
            return empty_manifold();
        }
        let pen = max(-sep, 0.0);
        if pen < min_pen {
            min_pen = pen;
            best_axis = i;
            best_normal = ra[i];
        }
    }

    // 3 face axes of B.
    for (var j = 0u; j < 3u; j = j + 1u) {
        let tb = dot(t_world, rb[j]);
        let proj_a = ha.x * abs_c[0][j] + ha.y * abs_c[1][j] + ha.z * abs_c[2][j];
        let proj_b = hb[j];
        let sep = abs(tb) - (proj_a + proj_b);
        if sep > TOUCH_EPS {
            return empty_manifold();
        }
        let pen = max(-sep, 0.0);
        if pen < min_pen - 1.0e-5 {
            min_pen = pen;
            best_axis = 3u + j;
            best_normal = rb[j];
        }
    }

    // 9 edge-edge cross axes with face-axis preference bias.
    let face_pen_threshold = 0.95 * min_pen - 1.0e-4;
    for (var i = 0u; i < 3u; i = i + 1u) {
        for (var j = 0u; j < 3u; j = j + 1u) {
            let axis_raw = cross3(ra[i], rb[j]);
            let len_sq = dot(axis_raw, axis_raw);
            if len_sq < 1.0e-5 {
                continue;
            }
            let inv_len = inverseSqrt(len_sq);
            let axis = axis_raw * inv_len;
            let i1 = (i + 1u) % 3u;
            let i2 = (i + 2u) % 3u;
            let j1 = (j + 1u) % 3u;
            let j2 = (j + 2u) % 3u;
            let proj_a = (ha[i1] * abs_c[i2][j] + ha[i2] * abs_c[i1][j]) * inv_len;
            let proj_b = (hb[j1] * abs_c[i][j2] + hb[j2] * abs_c[i][j1]) * inv_len;
            let dist = abs(dot(t_world, axis));
            let sep = dist - (proj_a + proj_b);
            if sep > TOUCH_EPS {
                return empty_manifold();
            }
            let pen = max(-sep, 0.0);
            if pen < face_pen_threshold && pen < min_pen {
                min_pen = pen;
                best_axis = 6u + i * 3u + j;
                best_normal = axis;
            }
        }
    }

    var normal = best_normal;
    if dot(normal, t_world) < 0.0 {
        normal = -normal;
    }

    // Edge-edge contact: closest points on supporting edges of A and B.
    if best_axis >= 6u {
        let ei = (best_axis - 6u) / 3u;
        let ej = (best_axis - 6u) % 3u;
        var pa_mid = pos_a;
        for (var k = 0u; k < 3u; k = k + 1u) {
            if k != ei {
                let s = select(-1.0, 1.0, dot(ra[k], normal) >= 0.0);
                pa_mid = pa_mid + ra[k] * (s * ha[k]);
            }
        }
        var pb_mid = pos_b;
        for (var k = 0u; k < 3u; k = k + 1u) {
            if k != ej {
                let s = select(-1.0, 1.0, dot(rb[k], -normal) >= 0.0);
                pb_mid = pb_mid + rb[k] * (s * hb[k]);
            }
        }
        let ea = ra[ei] * ha[ei];
        let eb = rb[ej] * hb[ej];
        let st = closest_pt_seg_seg(pa_mid - ea, pa_mid + ea, pb_mid - eb, pb_mid + eb);
        let ca = (pa_mid - ea) + (2.0 * ea) * st.x;
        let cb = (pb_mid - eb) + (2.0 * eb) * st.y;
        var out = empty_manifold();
        out.count = 1u;
        out.normal = normal;
        out.p0 = vec4<f32>(0.5 * (ca + cb), min_pen);
        return out;
    }

    // Face-face clipping: select reference box (box holding best_axis) and incident box.
    var ref_pos = pos_a;
    var ref_axes = ra;
    var ref_h = ha;
    var ref_axis_idx = best_axis;
    var ref_n = normal;
    var inc_pos = pos_b;
    var inc_axes = rb;
    var inc_h = hb;
    if best_axis >= 3u {
        ref_pos = pos_b;
        ref_axes = rb;
        ref_h = hb;
        ref_axis_idx = best_axis - 3u;
        ref_n = -normal;
        inc_pos = pos_a;
        inc_axes = ra;
        inc_h = ha;
    }

    // Find most anti-parallel face on incident box.
    var inc_axis_idx = 0u;
    var inc_sign = 1.0;
    var min_dot = 1.0e30;
    for (var k = 0u; k < 3u; k = k + 1u) {
        let d = dot(inc_axes[k], ref_n);
        if d < min_dot {
            min_dot = d;
            inc_axis_idx = k;
            inc_sign = 1.0;
        }
        if -d < min_dot {
            min_dot = -d;
            inc_axis_idx = k;
            inc_sign = -1.0;
        }
    }

    let iu = (inc_axis_idx + 1u) % 3u;
    let iv = (inc_axis_idx + 2u) % 3u;
    let inc_center = inc_pos + inc_axes[inc_axis_idx] * (inc_sign * inc_h[inc_axis_idx]);
    let du = inc_axes[iu] * inc_h[iu];
    let dv = inc_axes[iv] * inc_h[iv];

    var poly_a: array<vec3<f32>, 8>;
    var poly_b: array<vec3<f32>, 8>;
    poly_a[0] = inc_center - du - dv;
    poly_a[1] = inc_center + du - dv;
    poly_a[2] = inc_center + du + dv;
    poly_a[3] = inc_center - du + dv;
    var p_count = 4u;

    let ru = (ref_axis_idx + 1u) % 3u;
    let rv = (ref_axis_idx + 2u) % 3u;
    var planes_n: array<vec3<f32>, 4>;
    var planes_d: array<f32, 4>;
    let dot_ru = dot(ref_pos, ref_axes[ru]);
    let dot_rv = dot(ref_pos, ref_axes[rv]);
    planes_n[0] = ref_axes[ru];
    planes_d[0] = dot_ru + ref_h[ru];
    planes_n[1] = -ref_axes[ru];
    planes_d[1] = -dot_ru + ref_h[ru];
    planes_n[2] = ref_axes[rv];
    planes_d[2] = dot_rv + ref_h[rv];
    planes_n[3] = -ref_axes[rv];
    planes_d[3] = -dot_rv + ref_h[rv];

    for (var pl = 0u; pl < 4u; pl = pl + 1u) {
        let pn = planes_n[pl];
        let pd = planes_d[pl];
        var out_n = 0u;
        for (var i = 0u; i < p_count; i = i + 1u) {
            let va = poly_a[i];
            let vb = poly_a[(i + 1u) % p_count];
            let da = dot(va, pn) - pd;
            let db = dot(vb, pn) - pd;
            let in_a = da <= 1.0e-5;
            let in_b = db <= 1.0e-5;
            if in_a && out_n < 8u {
                poly_b[out_n] = va;
                out_n = out_n + 1u;
            }
            if in_a != in_b && out_n < 8u {
                let denom = da - db;
                if abs(denom) > 1.0e-12 {
                    let t = clamp(da / denom, 0.0, 1.0);
                    poly_b[out_n] = va + (vb - va) * t;
                    out_n = out_n + 1u;
                }
            }
        }
        p_count = out_n;
        if p_count == 0u {
            return empty_manifold();
        }
        for (var i = 0u; i < p_count; i = i + 1u) {
            poly_a[i] = poly_b[i];
        }
    }

    let ref_plane_d = dot(ref_pos, ref_n) + ref_h[ref_axis_idx];
    var cands: array<vec4<f32>, 8>;
    var c_count = 0u;
    for (var i = 0u; i < p_count; i = i + 1u) {
        let raw_pen = ref_plane_d - dot(poly_a[i], ref_n);
        if raw_pen >= -TOUCH_EPS && c_count < 8u {
            let pen = max(raw_pen, 0.0);
            let pt = poly_a[i] + ref_n * (0.5 * pen);
            cands[c_count] = vec4<f32>(pt, pen);
            c_count = c_count + 1u;
        }
    }
    return reduce_points_4(&cands, c_count, normal);
}

fn eval_dyn_pair(pair_idx: u32) -> DynEvalOut {
    let empty_eval = DynEvalOut(0u, 0u, 0u, empty_manifold());
    let pair = pair_out[pair_idx];
    let slot_a = pair.x;
    let slot_b = pair.y;
    if slot_a >= params.body_count || slot_b >= params.body_count || slot_a == slot_b {
        return empty_eval;
    }

    let fa = flags_buf[slot_a];
    let fb = flags_buf[slot_b];
    let kin_a = fa.x != BODY_TYPE_DYNAMIC;
    let kin_b = fb.x != BODY_TYPE_DYNAMIC;
    if kin_a && kin_b {
        return empty_eval;
    }
    let asleep_a = (fa.z & 1u) != 0u && (fa.z & 6u) == 0u;
    let asleep_b = (fb.z & 1u) != 0u && (fb.z & 6u) == 0u;
    if asleep_a && asleep_b {
        return empty_eval;
    }

    let kind_a = fa.y;
    let kind_b = fb.y;
    // Convex hull pairs are handled in `narrow_convex.wgsl`.
    if kind_a == SHAPE_KIND_CONVEX || kind_b == SHAPE_KIND_CONVEX {
        return empty_eval;
    }

    let pos_a = positions[slot_a].xyz;
    let pos_b = positions[slot_b].xyz;
    let q_a = orientations[slot_a];
    let q_b = orientations[slot_b];
    let shp_a = shapes[slot_a];
    let shp_b = shapes[slot_b];

    var res = empty_manifold();
    if kind_a == SHAPE_KIND_SPHERE && kind_b == SHAPE_KIND_SPHERE {
        res = sphere_vs_sphere(pos_a, q_a, shp_a, pos_b, q_b, shp_b);
    } else if kind_a == SHAPE_KIND_SPHERE && kind_b == SHAPE_KIND_BOX {
        res = sphere_vs_box(pos_a, q_a, shp_a, pos_b, q_b, shp_b);
    } else if kind_a == SHAPE_KIND_BOX && kind_b == SHAPE_KIND_SPHERE {
        res = sphere_vs_box(pos_b, q_b, shp_b, pos_a, q_a, shp_a);
        res.normal = -res.normal;
    } else if kind_a == SHAPE_KIND_BOX && kind_b == SHAPE_KIND_BOX {
        res = box_vs_box(pos_a, q_a, shp_a, pos_b, q_b, shp_b);
    } else if kind_a == SHAPE_KIND_SPHERE && kind_b == SHAPE_KIND_CAPSULE {
        res = sphere_vs_capsule(pos_a, q_a, shp_a, pos_b, q_b, shp_b);
    } else if kind_a == SHAPE_KIND_CAPSULE && kind_b == SHAPE_KIND_SPHERE {
        res = sphere_vs_capsule(pos_b, q_b, shp_b, pos_a, q_a, shp_a);
        res.normal = -res.normal;
    } else if kind_a == SHAPE_KIND_CAPSULE && kind_b == SHAPE_KIND_CAPSULE {
        res = capsule_vs_capsule(pos_a, q_a, shp_a, pos_b, q_b, shp_b);
    } else if kind_a == SHAPE_KIND_CAPSULE && kind_b == SHAPE_KIND_BOX {
        res = capsule_vs_box(pos_a, q_a, shp_a, pos_b, q_b, shp_b);
    } else if kind_a == SHAPE_KIND_BOX && kind_b == SHAPE_KIND_CAPSULE {
        res = capsule_vs_box(pos_b, q_b, shp_b, pos_a, q_a, shp_a);
        res.normal = -res.normal;
    }

    if res.count == 0u {
        return empty_eval;
    }

    var m_flags = MANIFOLD_UNCOLORED_SHIFTED;
    if kin_a {
        m_flags = m_flags | MANIFOLD_FLAG_KINEMATIC_A;
    }
    if kin_b {
        m_flags = m_flags | MANIFOLD_FLAG_KINEMATIC_B;
    }
    return DynEvalOut(slot_a, slot_b, m_flags, res);
}

@compute @workgroup_size(64)
fn narrow_dyn(
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    if lid.x == 0u {
        wg_dyn_count = atomicLoad(&narrow_meta[1]);
    }
    let dyn_count = workgroupUniformLoad(&wg_dyn_count);
    let stride = nwg.x * 64u;

    for (var base = wid.x * 64u; base < dyn_count; base = base + stride) {
        if lid.x == 0u {
            atomicStore(&wg_hit_count, 0u);
        }
        workgroupBarrier();

        let pair_idx = base + lid.x;
        var ev = DynEvalOut(0u, 0u, 0u, empty_manifold());
        if pair_idx < dyn_count {
            ev = eval_dyn_pair(pair_idx);
        }

        var local_off = 0u;
        if ev.mf.count > 0u {
            local_off = atomicAdd(&wg_hit_count, 1u);
        }
        workgroupBarrier();

        if lid.x == 0u {
            let total = atomicLoad(&wg_hit_count);
            if total > 0u {
                wg_base_out = atomicAdd(&narrow_meta[0], total);
            }
        }
        workgroupBarrier();

        if ev.mf.count > 0u {
            let out_idx = wg_base_out + local_off;
            if out_idx < params.max_manifolds {
                if (ev.flags & (MANIFOLD_FLAG_KINEMATIC_A | MANIFOLD_FLAG_KINEMATIC_B)) != 0u {
                    atomicStore(&narrow_meta[8], 1u);
                }
                manifolds[out_idx] = GpuContactManifold(
                    ev.slot_a,
                    ev.slot_b,
                    ev.mf.count,
                    ev.flags,
                    vec4<f32>(ev.mf.normal, params.compliance),
                    ev.mf.p0,
                    ev.mf.p1,
                    ev.mf.p2,
                    ev.mf.p3,
                    vec4<f32>(0.0),
                    vec4<f32>(0.0),
                );
            } else {
                atomicStore(&narrow_meta[4], 1u);
            }
        }
    }
}
