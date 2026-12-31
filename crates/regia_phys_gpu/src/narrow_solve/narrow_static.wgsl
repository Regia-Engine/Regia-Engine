// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics analytic static narrowphase: Sphere, Capsule, and Box against uploaded
// static BVH primitives (Triangle, Box, HalfSpace, Sphere, Capsule)
// (`docs/specs/146-gpu-physics.md` § 3, § 4 item 3; ADR-15690, ADR-15786).
//
// Baseline WebGPU limits only: f32/u32, 32-bit atomics, 1 uniform + 8 storage buffers,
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
    frame_dt: f32,
    frame_lo: u32,
    frame_hi: u32,
    max_dyn_pairs: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    _pad0: u32,
}

struct GpuStaticPrim {
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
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
@group(0) @binding(5) var<storage, read> static_pair_out: array<vec2<u32>>;
@group(0) @binding(6) var<storage, read> static_prims: array<GpuStaticPrim>;
@group(0) @binding(7) var<storage, read_write> manifolds: array<GpuContactManifold>;
@group(0) @binding(8) var<storage, read_write> narrow_meta: array<atomic<u32>>;

const INVALID_SLOT: u32 = 0xffffffffu;
const BODY_TYPE_DYNAMIC: u32 = 0u;
const SHAPE_KIND_SPHERE: u32 = 0u;
const SHAPE_KIND_CAPSULE: u32 = 1u;
const SHAPE_KIND_BOX: u32 = 2u;
const SHAPE_KIND_CONVEX: u32 = 3u;

const STATIC_PRIM_TRIANGLE: u32 = 0u;
const STATIC_PRIM_BOX: u32 = 1u;
const STATIC_PRIM_HALF_SPACE: u32 = 2u;
const STATIC_PRIM_SPHERE: u32 = 3u;
const STATIC_PRIM_CAPSULE: u32 = 4u;

const MANIFOLD_FLAG_STATIC_B: u32 = 1u;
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

struct StaticEvalOut {
    slot_a: u32,
    mf: ManifoldOut,
}

var<workgroup> wg_static_count: u32;
var<workgroup> wg_hit_count: atomic<u32>;
var<workgroup> wg_base_out: u32;

fn empty_manifold() -> ManifoldOut {
    return ManifoldOut(0u, vec3<f32>(0.0, -1.0, 0.0), vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0));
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

fn box_axis(q: vec4<f32>, axis: u32) -> vec3<f32> {
    if axis == 0u {
        return quat_rotate(q, vec3<f32>(1.0, 0.0, 0.0));
    }
    if axis == 1u {
        return quat_rotate(q, vec3<f32>(0.0, 1.0, 0.0));
    }
    return quat_rotate(q, vec3<f32>(0.0, 0.0, 1.0));
}

fn sphere_center(pos: vec3<f32>, q: vec4<f32>, shp: vec4<u32>) -> vec3<f32> {
    if shp.y == 0u && shp.z == 0u && shp.w == 0u {
        return pos;
    }
    let lc = vec3<f32>(bitcast<f32>(shp.y), bitcast<f32>(shp.z), bitcast<f32>(shp.w));
    return pos + quat_rotate(q, lc);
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
    var i0 = 0u;
    for (var i = 1u; i < count; i = i + 1u) {
        if (*pts)[i].w > (*pts)[i0].w {
            i0 = i;
        }
    }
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

// Ericson, Real-Time Collision Detection (2005) § 5.1.5: closest point on triangle to point p.
fn closest_pt_point_triangle(p: vec3<f32>, a: vec3<f32>, b: vec3<f32>, c: vec3<f32>) -> vec3<f32> {
    let ab = b - a;
    let ac = c - a;
    let ap = p - a;
    let d1 = dot(ab, ap);
    let d2 = dot(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }
    let bp = p - b;
    let d3 = dot(ab, bp);
    let d4 = dot(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        return a + ab * v;
    }
    let cp = p - c;
    let d5 = dot(ab, cp);
    let d6 = dot(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        return a + ac * w;
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return b + (c - b) * w;
    }
    let denom = 1.0 / (va + vb + vc);
    let v = vb * denom;
    let w = vc * denom;
    return a + ab * v + ac * w;
}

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

fn sphere_vs_triangle(c_a: vec3<f32>, r_a: f32, v0: vec3<f32>, v1: vec3<f32>, v2: vec3<f32>) -> ManifoldOut {
    let closest = closest_pt_point_triangle(c_a, v0, v1, v2);
    let diff = closest - c_a;
    let dist = length(diff);
    let raw_pen = r_a - dist;
    if raw_pen < -TOUCH_EPS {
        return empty_manifold();
    }
    let pen = max(raw_pen, 0.0);
    var n = vec3<f32>(0.0, -1.0, 0.0);
    if dist > 1.0e-7 {
        n = diff / dist;
    } else {
        let tn = cross3(v1 - v0, v2 - v0);
        let l2 = dot(tn, tn);
        if l2 > 1.0e-12 {
            var u = tn * inverseSqrt(l2);
            if dot(u, c_a - v0) < 0.0 {
                u = -u;
            }
            n = -u;
        }
    }
    var out = empty_manifold();
    out.count = 1u;
    out.normal = n;
    out.p0 = vec4<f32>(closest - n * (0.5 * pen), pen);
    return out;
}

fn capsule_vs_triangle(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    v0: vec3<f32>,
    v1: vec3<f32>,
    v2: vec3<f32>,
) -> ManifoldOut {
    let r_a = bitcast<f32>(shp_a.x);
    let hh_a = bitcast<f32>(shp_a.y);
    let axis = quat_rotate(q_a, vec3<f32>(0.0, hh_a, 0.0));
    let a0 = pos_a - axis;
    let a1 = pos_a + axis;

    // Candidate closest pairs: endpoints against triangle, segment against 3 triangle edges, and plane intersection.
    var best_seg = a0;
    var best_tri = closest_pt_point_triangle(a0, v0, v1, v2);
    var best_d2 = dot(best_tri - best_seg, best_tri - best_seg);

    let q1 = closest_pt_point_triangle(a1, v0, v1, v2);
    let d2_1 = dot(q1 - a1, q1 - a1);
    if d2_1 < best_d2 {
        best_d2 = d2_1;
        best_seg = a1;
        best_tri = q1;
    }

    var tri_e0: array<vec3<f32>, 3>;
    var tri_e1: array<vec3<f32>, 3>;
    tri_e0[0] = v0; tri_e1[0] = v1;
    tri_e0[1] = v1; tri_e1[1] = v2;
    tri_e0[2] = v2; tri_e1[2] = v0;
    for (var ek = 0u; ek < 3u; ek = ek + 1u) {
        let st = closest_pt_seg_seg(a0, a1, tri_e0[ek], tri_e1[ek]);
        let ps = a0 + (a1 - a0) * st.x;
        let pt = tri_e0[ek] + (tri_e1[ek] - tri_e0[ek]) * st.y;
        let d2 = dot(pt - ps, pt - ps);
        if d2 < best_d2 {
            best_d2 = d2;
            best_seg = ps;
            best_tri = pt;
        }
    }

    let tn_raw = cross3(v1 - v0, v2 - v0);
    let tn_l2 = dot(tn_raw, tn_raw);
    if tn_l2 > 1.0e-12 {
        let tn = tn_raw * inverseSqrt(tn_l2);
        let d0 = dot(a0 - v0, tn);
        let d1 = dot(a1 - v0, tn);
        if (d0 * d1) <= 0.0 && abs(d0 - d1) > 1.0e-10 {
            let t = clamp(d0 / (d0 - d1), 0.0, 1.0);
            let p_hit = a0 + (a1 - a0) * t;
            let q_hit = closest_pt_point_triangle(p_hit, v0, v1, v2);
            let d2 = dot(q_hit - p_hit, q_hit - p_hit);
            if d2 < best_d2 {
                best_d2 = d2;
                best_seg = p_hit;
                best_tri = q_hit;
            }
        }
    }

    let dist = sqrt(best_d2);
    let raw_pen = r_a - dist;
    if raw_pen < -TOUCH_EPS {
        return empty_manifold();
    }
    let pen = max(raw_pen, 0.0);
    var n = vec3<f32>(0.0, -1.0, 0.0);
    if dist > 1.0e-7 {
        n = (best_tri - best_seg) / dist;
    } else if tn_l2 > 1.0e-12 {
        var u = tn_raw * inverseSqrt(tn_l2);
        if dot(u, pos_a - v0) < 0.0 {
            u = -u;
        }
        n = -u;
    }
    var out = empty_manifold();
    out.count = 1u;
    out.normal = n;
    out.p0 = vec4<f32>(best_tri - n * (0.5 * pen), pen);
    return out;
}

// Box vs Triangle: 13-axis SAT + Sutherland-Hodgman face clipping against triangle edges (<= 4 points).
fn box_vs_triangle(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    v0: vec3<f32>,
    v1: vec3<f32>,
    v2: vec3<f32>,
) -> ManifoldOut {
    let ha = vec3<f32>(bitcast<f32>(shp_a.x), bitcast<f32>(shp_a.y), bitcast<f32>(shp_a.z));
    var ra: array<vec3<f32>, 3>;
    ra[0] = box_axis(q_a, 0u);
    ra[1] = box_axis(q_a, 1u);
    ra[2] = box_axis(q_a, 2u);

    let tn_raw = cross3(v1 - v0, v2 - v0);
    let tn_l2 = dot(tn_raw, tn_raw);
    if tn_l2 <= 1.0e-14 {
        return empty_manifold();
    }
    var tri_n = tn_raw * inverseSqrt(tn_l2);
    // Double-sided orientation: orient tri_n toward box center so normal A->B is -tri_n.
    let tri_c = (v0 + v1 + v2) * (1.0 / 3.0);
    var tv0 = v0;
    var tv1 = v1;
    var tv2 = v2;
    if dot(tri_n, pos_a - v0) < 0.0 {
        tri_n = -tri_n;
        tv1 = v2;
        tv2 = v1;
    }

    // 1. Triangle face normal axis.
    let box_r_tri = ha.x * abs(dot(ra[0], tri_n)) + ha.y * abs(dot(ra[1], tri_n)) + ha.z * abs(dot(ra[2], tri_n));
    let plane_d = dot(tri_n, tv0);
    let center_dist = dot(tri_n, pos_a) - plane_d;
    let tri_sep = abs(center_dist) - box_r_tri;
    if tri_sep > TOUCH_EPS {
        return empty_manifold();
    }
    let tri_pen = max(-tri_sep, 0.0);

    // 2. 3 Box face axes (test overlap of triangle vertices in box local space).
    var min_pen = tri_pen;
    var best_normal = -tri_n;
    var best_is_tri_face = true;

    let lv0 = quat_inv_rotate(q_a, tv0 - pos_a);
    let lv1 = quat_inv_rotate(q_a, tv1 - pos_a);
    let lv2 = quat_inv_rotate(q_a, tv2 - pos_a);
    for (var i = 0u; i < 3u; i = i + 1u) {
        let t_min = min(lv0[i], min(lv1[i], lv2[i]));
        let t_max = max(lv0[i], max(lv1[i], lv2[i]));
        if t_min > ha[i] + TOUCH_EPS || t_max < -ha[i] - TOUCH_EPS {
            return empty_manifold();
        }
        let pen_pos = ha[i] - t_min;
        let pen_neg = t_max + ha[i];
        let pen = max(min(pen_pos, pen_neg), 0.0);
        // Prefer triangle face normal whenever a box axis is roughly aligned with the triangle face
        // (avoids large floor triangles flipping to a tilted box normal and dropping face clipping).
        if abs(dot(ra[i], tri_n)) <= 0.7 && pen < min_pen * 0.98 - 1.0e-4 {
            min_pen = pen;
            best_is_tri_face = false;
            best_normal = select(-ra[i], ra[i], pen_pos <= pen_neg);
        }
    }

    // 3. 9 Box-edge x Triangle-edge cross axes (Ericson § 5.2.9).
    var edges: array<vec3<f32>, 3>;
    edges[0] = lv1 - lv0;
    edges[1] = lv2 - lv1;
    edges[2] = lv0 - lv2;
    for (var i = 0u; i < 3u; i = i + 1u) {
        // Built whole: FXC cannot address a store to a vector component at a loop index (X3550, ADR-1583).
        let box_e = select(vec3<f32>(0.0), vec3<f32>(1.0), vec3<u32>(0u, 1u, 2u) == vec3<u32>(i));
        for (var j = 0u; j < 3u; j = j + 1u) {
            let ax = cross3(box_e, edges[j]);
            let l2 = dot(ax, ax);
            if l2 < 1.0e-8 {
                continue;
            }
            let inv_l = inverseSqrt(l2);
            let n_loc = ax * inv_l;
            let p0 = dot(lv0, n_loc);
            let p1 = dot(lv1, n_loc);
            let p2 = dot(lv2, n_loc);
            let t_min = min(p0, min(p1, p2));
            let t_max = max(p0, max(p1, p2));
            let r = ha.x * abs(n_loc.x) + ha.y * abs(n_loc.y) + ha.z * abs(n_loc.z);
            if t_min > r + TOUCH_EPS || t_max < -r - TOUCH_EPS {
                return empty_manifold();
            }
            let pen_pos = r - t_min;
            let pen_neg = t_max + r;
            let pen = max(min(pen_pos, pen_neg), 0.0);
            if pen < min_pen * 0.95 - 1.0e-4 {
                var n_w = quat_rotate(q_a, n_loc);
                if abs(dot(n_w, tri_n)) <= 0.7 {
                    min_pen = pen;
                    best_is_tri_face = false;
                    if dot(n_w, tri_c - pos_a) < 0.0 {
                        n_w = -n_w;
                    }
                    best_normal = n_w;
                }
            }
        }
    }

    // Clip incident box face (most aligned with -tri_n) against the 3 edge planes of the triangle.
    if best_is_tri_face {
        var inc_axis = 0u;
        var inc_sign = 1.0;
        var min_dot = 1.0e30;
        for (var k = 0u; k < 3u; k = k + 1u) {
            let d = dot(ra[k], tri_n);
            if d < min_dot {
                min_dot = d;
                inc_axis = k;
                inc_sign = 1.0;
            }
            if -d < min_dot {
                min_dot = -d;
                inc_axis = k;
                inc_sign = -1.0;
            }
        }
        let iu = (inc_axis + 1u) % 3u;
        let iv = (inc_axis + 2u) % 3u;
        let fc = pos_a + ra[inc_axis] * (inc_sign * ha[inc_axis]);
        let du = ra[iu] * ha[iu];
        let dv = ra[iv] * ha[iv];

        var poly_a: array<vec3<f32>, 8>;
        var poly_b: array<vec3<f32>, 8>;
        poly_a[0] = fc - du - dv;
        poly_a[1] = fc + du - dv;
        poly_a[2] = fc + du + dv;
        poly_a[3] = fc - du + dv;
        var p_count = 4u;

        var e_verts: array<vec3<f32>, 3>;
        e_verts[0] = tv0;
        e_verts[1] = tv1;
        e_verts[2] = tv2;

        for (var ek = 0u; ek < 3u; ek = ek + 1u) {
            let ea = e_verts[ek];
            let eb = e_verts[(ek + 1u) % 3u];
            let edge_out_raw = cross3(eb - ea, tri_n);
            let el2 = dot(edge_out_raw, edge_out_raw);
            if el2 <= 1.0e-12 {
                continue;
            }
            let pn = edge_out_raw * inverseSqrt(el2);
            let pd = dot(pn, ea);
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
                break;
            }
            for (var i = 0u; i < p_count; i = i + 1u) {
                poly_a[i] = poly_b[i];
            }
        }

        var cands: array<vec4<f32>, 8>;
        var c_count = 0u;
        for (var i = 0u; i < p_count; i = i + 1u) {
            let raw_pen = plane_d - dot(poly_a[i], tri_n);
            if raw_pen >= -TOUCH_EPS && c_count < 8u {
                let pen = max(raw_pen, 0.0);
                let pt = poly_a[i] + tri_n * (0.5 * pen);
                cands[c_count] = vec4<f32>(pt, pen);
                c_count = c_count + 1u;
            }
        }
        if c_count > 0u {
            return reduce_points_4(&cands, c_count, -tri_n);
        }
    }

    // Fallback single point at closest triangle point to box center projected along best_normal.
    let closest = closest_pt_point_triangle(pos_a, tv0, tv1, tv2);
    var out = empty_manifold();
    out.count = 1u;
    out.normal = best_normal;
    out.p0 = vec4<f32>(closest, max(min_pen, 0.0));
    return out;
}

fn sphere_vs_half_space(c_a: vec3<f32>, r_a: f32, plane_n: vec3<f32>, offset: f32) -> ManifoldOut {
    let signed_dist = dot(plane_n, c_a) - offset;
    let raw_pen = r_a - signed_dist;
    if raw_pen < -TOUCH_EPS {
        return empty_manifold();
    }
    let pen = max(raw_pen, 0.0);
    var out = empty_manifold();
    out.count = 1u;
    out.normal = -plane_n;
    out.p0 = vec4<f32>(c_a - plane_n * (r_a - 0.5 * pen), pen);
    return out;
}

fn capsule_vs_half_space(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    plane_n: vec3<f32>,
    offset: f32,
) -> ManifoldOut {
    let r_a = bitcast<f32>(shp_a.x);
    let hh_a = bitcast<f32>(shp_a.y);
    let axis = quat_rotate(q_a, vec3<f32>(0.0, hh_a, 0.0));
    let a0 = pos_a - axis;
    let a1 = pos_a + axis;
    let pen0 = r_a - (dot(plane_n, a0) - offset);
    let pen1 = r_a - (dot(plane_n, a1) - offset);
    var out = empty_manifold();
    out.normal = -plane_n;
    if pen0 >= -TOUCH_EPS {
        let p = max(pen0, 0.0);
        out.p0 = vec4<f32>(a0 - plane_n * (r_a - 0.5 * p), p);
        out.count = 1u;
    }
    if pen1 >= -TOUCH_EPS {
        let p = max(pen1, 0.0);
        let pt = vec4<f32>(a1 - plane_n * (r_a - 0.5 * p), p);
        if out.count == 0u {
            out.p0 = pt;
            out.count = 1u;
        } else {
            out.p1 = pt;
            out.count = 2u;
        }
    }
    return out;
}

fn box_vs_half_space(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    plane_n: vec3<f32>,
    offset: f32,
) -> ManifoldOut {
    let ha = vec3<f32>(bitcast<f32>(shp_a.x), bitcast<f32>(shp_a.y), bitcast<f32>(shp_a.z));
    let ax = box_axis(q_a, 0u) * ha.x;
    let ay = box_axis(q_a, 1u) * ha.y;
    let az = box_axis(q_a, 2u) * ha.z;
    var cands: array<vec4<f32>, 8>;
    var c_count = 0u;
    for (var mask = 0u; mask < 8u; mask = mask + 1u) {
        let sx = select(-1.0, 1.0, (mask & 1u) != 0u);
        let sy = select(-1.0, 1.0, (mask & 2u) != 0u);
        let sz = select(-1.0, 1.0, (mask & 4u) != 0u);
        let corner = pos_a + ax * sx + ay * sy + az * sz;
        let raw_pen = offset - dot(plane_n, corner);
        if raw_pen >= -TOUCH_EPS {
            let pen = max(raw_pen, 0.0);
            cands[c_count] = vec4<f32>(corner + plane_n * (0.5 * pen), pen);
            c_count = c_count + 1u;
        }
    }
    return reduce_points_4(&cands, c_count, -plane_n);
}

fn sphere_vs_static_box(
    c_a: vec3<f32>,
    r_a: f32,
    pos_b: vec3<f32>,
    q_b: vec4<f32>,
    half_b: vec3<f32>,
) -> ManifoldOut {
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
        let n = quat_rotate(q_b, diff / dist);
        let pt_b = pos_b + quat_rotate(q_b, clamped);
        out.count = 1u;
        out.normal = n;
        out.p0 = vec4<f32>(pt_b - n * (0.5 * pen), pen);
        return out;
    }
    let dx = half_b.x - abs(local_c.x);
    let dy = half_b.y - abs(local_c.y);
    let dz = half_b.z - abs(local_c.z);
    var n_local = vec3<f32>(0.0);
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

fn box_vs_static_box(
    pos_a: vec3<f32>,
    q_a: vec4<f32>,
    shp_a: vec4<u32>,
    pos_b: vec3<f32>,
    q_b: vec4<f32>,
    hb: vec3<f32>,
) -> ManifoldOut {
    let ha = vec3<f32>(bitcast<f32>(shp_a.x), bitcast<f32>(shp_a.y), bitcast<f32>(shp_a.z));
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
        abs_c[i] = abs(vec3<f32>(dot(ra[i], rb[0]), dot(ra[i], rb[1]), dot(ra[i], rb[2]))) + vec3<f32>(1.0e-6);
    }

    var min_pen = 1.0e30;
    var best_axis = 0u;
    var best_normal = ra[0];

    for (var i = 0u; i < 3u; i = i + 1u) {
        let sep = abs(t_a[i]) - (ha[i] + dot(hb, abs_c[i]));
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
    for (var j = 0u; j < 3u; j = j + 1u) {
        let tb = dot(t_world, rb[j]);
        let proj_a = ha.x * abs_c[0][j] + ha.y * abs_c[1][j] + ha.z * abs_c[2][j];
        let sep = abs(tb) - (proj_a + hb[j]);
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

    var normal = best_normal;
    if dot(normal, t_world) < 0.0 {
        normal = -normal;
    }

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
            cands[c_count] = vec4<f32>(poly_a[i] + ref_n * (0.5 * pen), pen);
            c_count = c_count + 1u;
        }
    }
    return reduce_points_4(&cands, c_count, normal);
}

fn eval_static_pair(pair_idx: u32) -> StaticEvalOut {
    let empty_eval = StaticEvalOut(0u, empty_manifold());
    let pair = static_pair_out[pair_idx];
    let slot_a = pair.x;
    let proxy_idx = pair.y;
    if slot_a >= params.body_count || proxy_idx >= arrayLength(&static_prims) {
        return empty_eval;
    }

    let fa = flags_buf[slot_a];
    if fa.x != BODY_TYPE_DYNAMIC {
        return empty_eval;
    }
    let asleep_a = (fa.z & 1u) != 0u && (fa.z & 6u) == 0u;
    if asleep_a {
        return empty_eval;
    }

    let kind_a = fa.y;
    if kind_a == SHAPE_KIND_CONVEX {
        // Convex-vs-static pairs are handled by `narrow_static_convex.wgsl`.
        return empty_eval;
    }

    let pos_a = positions[slot_a].xyz;
    let q_a = orientations[slot_a];
    let shp_a = shapes[slot_a];
    let prim = static_prims[proxy_idx];
    let p_kind = bitcast<u32>(prim.p0.w);

    var res = empty_manifold();
    if p_kind == STATIC_PRIM_TRIANGLE {
        let v0 = prim.p0.xyz;
        let v1 = prim.p1.xyz;
        let v2 = prim.p2.xyz;
        if kind_a == SHAPE_KIND_SPHERE {
            let c_a = sphere_center(pos_a, q_a, shp_a);
            res = sphere_vs_triangle(c_a, bitcast<f32>(shp_a.x), v0, v1, v2);
        } else if kind_a == SHAPE_KIND_CAPSULE {
            res = capsule_vs_triangle(pos_a, q_a, shp_a, v0, v1, v2);
        } else if kind_a == SHAPE_KIND_BOX {
            res = box_vs_triangle(pos_a, q_a, shp_a, v0, v1, v2);
        }
    } else if p_kind == STATIC_PRIM_HALF_SPACE {
        let pn = prim.p0.xyz;
        let off = prim.p1.x;
        if kind_a == SHAPE_KIND_SPHERE {
            let c_a = sphere_center(pos_a, q_a, shp_a);
            res = sphere_vs_half_space(c_a, bitcast<f32>(shp_a.x), pn, off);
        } else if kind_a == SHAPE_KIND_CAPSULE {
            res = capsule_vs_half_space(pos_a, q_a, shp_a, pn, off);
        } else if kind_a == SHAPE_KIND_BOX {
            res = box_vs_half_space(pos_a, q_a, shp_a, pn, off);
        }
    } else if p_kind == STATIC_PRIM_BOX {
        let b_pos = prim.p0.xyz;
        let b_q = prim.p1;
        let b_half = prim.p2.xyz;
        if kind_a == SHAPE_KIND_SPHERE {
            let c_a = sphere_center(pos_a, q_a, shp_a);
            res = sphere_vs_static_box(c_a, bitcast<f32>(shp_a.x), b_pos, b_q, b_half);
        } else if kind_a == SHAPE_KIND_BOX {
            res = box_vs_static_box(pos_a, q_a, shp_a, b_pos, b_q, b_half);
        } else if kind_a == SHAPE_KIND_CAPSULE {
            // Test both capsule endpoints and midpoint against static OBB.
            let r_a = bitcast<f32>(shp_a.x);
            let hh_a = bitcast<f32>(shp_a.y);
            let axis = quat_rotate(q_a, vec3<f32>(0.0, hh_a, 0.0));
            let c0 = sphere_vs_static_box(pos_a - axis, r_a, b_pos, b_q, b_half);
            let c1 = sphere_vs_static_box(pos_a + axis, r_a, b_pos, b_q, b_half);
            if c0.count > 0u && c1.count > 0u {
                res = c0;
                res.p1 = c1.p0;
                res.count = 2u;
            } else if c0.count > 0u {
                res = c0;
            } else if c1.count > 0u {
                res = c1;
            } else {
                res = sphere_vs_static_box(pos_a, r_a, b_pos, b_q, b_half);
            }
        }
    } else if p_kind == STATIC_PRIM_SPHERE {
        let sc = prim.p0.xyz;
        let sr = prim.p1.x;
        if kind_a == SHAPE_KIND_SPHERE {
            let c_a = sphere_center(pos_a, q_a, shp_a);
            let r_a = bitcast<f32>(shp_a.x);
            let delta = sc - c_a;
            let dist = length(delta);
            let raw_pen = (r_a + sr) - dist;
            if raw_pen >= -TOUCH_EPS {
                let pen = max(raw_pen, 0.0);
                let n = select(vec3<f32>(1.0, 0.0, 0.0), delta / dist, dist > 1.0e-7);
                res.count = 1u;
                res.normal = n;
                res.p0 = vec4<f32>(c_a + n * (r_a - 0.5 * pen), pen);
            }
        } else if kind_a == SHAPE_KIND_BOX {
            let half_a = vec3<f32>(bitcast<f32>(shp_a.x), bitcast<f32>(shp_a.y), bitcast<f32>(shp_a.z));
            res = sphere_vs_static_box(sc, sr, pos_a, q_a, half_a);
            res.normal = -res.normal;
        } else if kind_a == SHAPE_KIND_CAPSULE {
            let r_a = bitcast<f32>(shp_a.x);
            let hh_a = bitcast<f32>(shp_a.y);
            let axis = quat_rotate(q_a, vec3<f32>(0.0, hh_a, 0.0));
            let a0 = pos_a - axis;
            let a1 = pos_a + axis;
            let ab = a1 - a0;
            let ab_sq = dot(ab, ab);
            let t = select(0.0, clamp(dot(sc - a0, ab) / ab_sq, 0.0, 1.0), ab_sq > 1.0e-12);
            let closest = a0 + ab * t;
            let delta = sc - closest;
            let dist = length(delta);
            let raw_pen = (r_a + sr) - dist;
            if raw_pen >= -TOUCH_EPS {
                let pen = max(raw_pen, 0.0);
                let n = select(vec3<f32>(1.0, 0.0, 0.0), delta / dist, dist > 1.0e-7);
                res.count = 1u;
                res.normal = n;
                res.p0 = vec4<f32>(closest + n * (r_a - 0.5 * pen), pen);
            }
        }
    } else if p_kind == STATIC_PRIM_CAPSULE {
        let b0 = prim.p0.xyz;
        let b1 = prim.p1.xyz;
        let rb = prim.p1.w;
        if kind_a == SHAPE_KIND_SPHERE {
            let c_a = sphere_center(pos_a, q_a, shp_a);
            let r_a = bitcast<f32>(shp_a.x);
            let ab = b1 - b0;
            let ab_sq = dot(ab, ab);
            let t = select(0.0, clamp(dot(c_a - b0, ab) / ab_sq, 0.0, 1.0), ab_sq > 1.0e-12);
            let closest = b0 + ab * t;
            let delta = closest - c_a;
            let dist = length(delta);
            let raw_pen = (r_a + rb) - dist;
            if raw_pen >= -TOUCH_EPS {
                let pen = max(raw_pen, 0.0);
                let n = select(vec3<f32>(1.0, 0.0, 0.0), delta / dist, dist > 1.0e-7);
                res.count = 1u;
                res.normal = n;
                res.p0 = vec4<f32>(c_a + n * (r_a - 0.5 * pen), pen);
            }
        } else if kind_a == SHAPE_KIND_CAPSULE {
            let r_a = bitcast<f32>(shp_a.x);
            let hh_a = bitcast<f32>(shp_a.y);
            let axis = quat_rotate(q_a, vec3<f32>(0.0, hh_a, 0.0));
            let a0 = pos_a - axis;
            let a1 = pos_a + axis;
            let st = closest_pt_seg_seg(a0, a1, b0, b1);
            let ca = a0 + (a1 - a0) * st.x;
            let cb = b0 + (b1 - b0) * st.y;
            let delta = cb - ca;
            let dist = length(delta);
            let raw_pen = (r_a + rb) - dist;
            if raw_pen >= -TOUCH_EPS {
                let pen = max(raw_pen, 0.0);
                let n = select(vec3<f32>(1.0, 0.0, 0.0), delta / dist, dist > 1.0e-7);
                res.count = 1u;
                res.normal = n;
                res.p0 = vec4<f32>(ca + n * (r_a - 0.5 * pen), pen);
            }
        } else if kind_a == SHAPE_KIND_BOX {
            let half_a = vec3<f32>(bitcast<f32>(shp_a.x), bitcast<f32>(shp_a.y), bitcast<f32>(shp_a.z));
            let mid = 0.5 * (b0 + b1);
            res = sphere_vs_static_box(mid, rb, pos_a, q_a, half_a);
            res.normal = -res.normal;
        }
    }

    if res.count == 0u {
        return empty_eval;
    }
    return StaticEvalOut(slot_a, res);
}

@compute @workgroup_size(64)
fn narrow_static(
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    if lid.x == 0u {
        wg_static_count = atomicLoad(&narrow_meta[2]);
    }
    let static_count = workgroupUniformLoad(&wg_static_count);
    let stride = nwg.x * 64u;

    for (var base = wid.x * 64u; base < static_count; base = base + stride) {
        if lid.x == 0u {
            atomicStore(&wg_hit_count, 0u);
        }
        workgroupBarrier();

        let pair_idx = base + lid.x;
        var ev = StaticEvalOut(0u, empty_manifold());
        if pair_idx < static_count {
            ev = eval_static_pair(pair_idx);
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
                manifolds[out_idx] = GpuContactManifold(
                    ev.slot_a,
                    INVALID_SLOT,
                    ev.mf.count,
                    MANIFOLD_FLAG_STATIC_B | MANIFOLD_UNCOLORED_SHIFTED,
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
