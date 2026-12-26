// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics narrowphase for pairs involving convex hulls (<= 64 vertices) against
// Sphere, Capsule, Box, or Convex hull via GJK (Gilbert, Johnson, Keerthi 1988) and EPA
// (van den Bergen 2001/2003) (`docs/specs/146-gpu-physics.md` § 3, § 4 item 3; ADR-15690, ADR-15786).
//
// Dispatched only when active bodies contain at least one convex hull.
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
@group(0) @binding(5) var<storage, read> convex_vertices: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read> pair_out: array<vec2<u32>>;
@group(0) @binding(7) var<storage, read_write> manifolds: array<GpuContactManifold>;
@group(0) @binding(8) var<storage, read_write> narrow_meta: array<atomic<u32>>;

const BODY_TYPE_DYNAMIC: u32 = 0u;
const SHAPE_KIND_SPHERE: u32 = 0u;
const SHAPE_KIND_CAPSULE: u32 = 1u;
const SHAPE_KIND_BOX: u32 = 2u;
const SHAPE_KIND_CONVEX: u32 = 3u;
const MAX_CONVEX_VERTICES: u32 = 64u;

const MANIFOLD_FLAG_KINEMATIC_B: u32 = 2u;
const MANIFOLD_FLAG_KINEMATIC_A: u32 = 4u;
const MANIFOLD_UNCOLORED_SHIFTED: u32 = 0xff00u;

struct SupportPt {
    s: vec3<f32>,
    sa: vec3<f32>,
    sb: vec3<f32>,
}

struct EpaFace {
    a: u32,
    b: u32,
    c: u32,
    alive: u32,
    normal: vec3<f32>,
    dist: f32,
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

fn safe_norm(v: vec3<f32>) -> vec3<f32> {
    let l2 = dot(v, v);
    if l2 > 1.0e-14 {
        return v * inverseSqrt(l2);
    }
    return vec3<f32>(1.0, 0.0, 0.0);
}

fn support_body(
    kind: u32,
    pos: vec3<f32>,
    q: vec4<f32>,
    shp: vec4<u32>,
    dir_w: vec3<f32>,
) -> vec3<f32> {
    let dn = safe_norm(dir_w);
    if kind == SHAPE_KIND_SPHERE {
        let r = bitcast<f32>(shp.x);
        var center = pos;
        if shp.y != 0u || shp.z != 0u || shp.w != 0u {
            let lc = vec3<f32>(bitcast<f32>(shp.y), bitcast<f32>(shp.z), bitcast<f32>(shp.w));
            center = pos + quat_rotate(q, lc);
        }
        return center + dn * r;
    }
    if kind == SHAPE_KIND_CAPSULE {
        let r = bitcast<f32>(shp.x);
        let hh = bitcast<f32>(shp.y);
        let axis = quat_rotate(q, vec3<f32>(0.0, hh, 0.0));
        let end_pt = pos + select(-axis, axis, dot(axis, dn) >= 0.0);
        return end_pt + dn * r;
    }
    if kind == SHAPE_KIND_BOX {
        let half = vec3<f32>(bitcast<f32>(shp.x), bitcast<f32>(shp.y), bitcast<f32>(shp.z));
        let dl = quat_inv_rotate(q, dn);
        let local_s = vec3<f32>(
            select(-half.x, half.x, dl.x >= 0.0),
            select(-half.y, half.y, dl.y >= 0.0),
            select(-half.z, half.z, dl.z >= 0.0),
        );
        return pos + quat_rotate(q, local_s);
    }
    // SHAPE_KIND_CONVEX (capped at 64 vertices).
    let first = shp.x;
    let count = min(shp.y, MAX_CONVEX_VERTICES);
    let heap_len = arrayLength(&convex_vertices);
    if count == 0u || first >= heap_len {
        return pos;
    }
    let dl = quat_inv_rotate(q, dn);
    let end = min(first + count, heap_len);
    var best_v = convex_vertices[first].xyz;
    var best_d = dot(best_v, dl);
    for (var k = first + 1u; k < end; k = k + 1u) {
        let vk = convex_vertices[k].xyz;
        let dk = dot(vk, dl);
        if dk > best_d {
            best_d = dk;
            best_v = vk;
        }
    }
    return pos + quat_rotate(q, best_v);
}

fn support_diff(
    kind_a: u32, pos_a: vec3<f32>, q_a: vec4<f32>, shp_a: vec4<u32>,
    kind_b: u32, pos_b: vec3<f32>, q_b: vec4<f32>, shp_b: vec4<u32>,
    dir: vec3<f32>,
) -> SupportPt {
    let sa = support_body(kind_a, pos_a, q_a, shp_a, -dir);
    let sb = support_body(kind_b, pos_b, q_b, shp_b, dir);
    return SupportPt(sb - sa, sa, sb);
}

fn barycentric_tri(p: vec3<f32>, a: vec3<f32>, b: vec3<f32>, c: vec3<f32>) -> vec3<f32> {
    let v0 = b - a;
    let v1 = c - a;
    let v2 = p - a;
    let d00 = dot(v0, v0);
    let d01 = dot(v0, v1);
    let d11 = dot(v1, v1);
    let d20 = dot(v2, v0);
    let d21 = dot(v2, v1);
    let denom = d00 * d11 - d01 * d01;
    if abs(denom) <= 1.0e-12 {
        return vec3<f32>(1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0);
    }
    let v = clamp((d11 * d20 - d01 * d21) / denom, 0.0, 1.0);
    let w = clamp((d00 * d21 - d01 * d20) / denom, 0.0, 1.0);
    let u = max(1.0 - v - w, 0.0);
    let sum = u + v + w;
    if sum > 1.0e-12 {
        return vec3<f32>(u / sum, v / sum, w / sum);
    }
    return vec3<f32>(1.0, 0.0, 0.0);
}

fn make_epa_face(
    verts: ptr<function, array<SupportPt, 24>>,
    ia: u32,
    ib: u32,
    ic: u32,
) -> EpaFace {
    let va = (*verts)[ia].s;
    let vb = (*verts)[ib].s;
    let vc = (*verts)[ic].s;
    var n = cross3(vb - va, vc - va);
    let l2 = dot(n, n);
    if l2 <= 1.0e-14 {
        return EpaFace(ia, ib, ic, 0u, vec3<f32>(0.0, 1.0, 0.0), 1.0e30);
    }
    n = n * inverseSqrt(l2);
    var dist = dot(n, va);
    var out_b = ib;
    var out_c = ic;
    if dist < 0.0 {
        n = -n;
        dist = -dist;
        out_b = ic;
        out_c = ib;
    }
    return EpaFace(ia, out_b, out_c, 1u, n, dist);
}

fn narrow_convex_one(pair_idx: u32) {

    let pair = pair_out[pair_idx];
    let slot_a = pair.x;
    let slot_b = pair.y;
    if slot_a >= params.body_count || slot_b >= params.body_count || slot_a == slot_b {
        return;
    }

    let fa = flags_buf[slot_a];
    let fb = flags_buf[slot_b];
    let kind_a = fa.y;
    let kind_b = fb.y;
    if kind_a != SHAPE_KIND_CONVEX && kind_b != SHAPE_KIND_CONVEX {
        return;
    }

    let kin_a = fa.x != BODY_TYPE_DYNAMIC;
    let kin_b = fb.x != BODY_TYPE_DYNAMIC;
    if kin_a && kin_b {
        return;
    }
    let asleep_a = (fa.z & 1u) != 0u && (fa.z & 6u) == 0u;
    let asleep_b = (fb.z & 1u) != 0u && (fb.z & 6u) == 0u;
    if asleep_a && asleep_b {
        return;
    }

    let shp_a = shapes[slot_a];
    let shp_b = shapes[slot_b];
    // Spec 146 § 3 convex vertex cap: vertex 65+ is unsupported and emits no manifold.
    if kind_a == SHAPE_KIND_CONVEX && (shp_a.y == 0u || shp_a.y > MAX_CONVEX_VERTICES) {
        return;
    }
    if kind_b == SHAPE_KIND_CONVEX && (shp_b.y == 0u || shp_b.y > MAX_CONVEX_VERTICES) {
        return;
    }

    let pos_a = positions[slot_a].xyz;
    let pos_b = positions[slot_b].xyz;
    let q_a = orientations[slot_a];
    let q_b = orientations[slot_b];

    // GJK intersection test on Minkowski difference B - A.
    var simp: array<SupportPt, 4>;
    var sc = 1u;
    var dir = pos_b - pos_a;
    if dot(dir, dir) < 1.0e-10 {
        dir = vec3<f32>(1.0, 0.0, 0.0);
    }
    simp[0] = support_diff(kind_a, pos_a, q_a, shp_a, kind_b, pos_b, q_b, shp_b, dir);
    dir = -simp[0].s;

    var hit = false;
    for (var iter = 0u; iter < 24u; iter = iter + 1u) {
        if dot(dir, dir) < 1.0e-12 {
            hit = true;
            break;
        }
        let a_pt = support_diff(kind_a, pos_a, q_a, shp_a, kind_b, pos_b, q_b, shp_b, dir);
        if dot(a_pt.s, dir) < -1.0e-6 {
            return;
        }
        // Push newest point to index 0 (shifting previous points up).
        if sc == 1u {
            simp[1] = simp[0];
            simp[0] = a_pt;
            sc = 2u;
            let ab = simp[1].s - simp[0].s;
            let ao = -simp[0].s;
            if dot(ab, ao) > 0.0 {
                dir = cross3(cross3(ab, ao), ab);
            } else {
                sc = 1u;
                dir = ao;
            }
        } else if sc == 2u {
            simp[2] = simp[1];
            simp[1] = simp[0];
            simp[0] = a_pt;
            sc = 3u;
            let a = simp[0].s;
            let b = simp[1].s;
            let c = simp[2].s;
            let ab = b - a;
            let ac = c - a;
            let ao = -a;
            let abc = cross3(ab, ac);
            if dot(cross3(abc, ac), ao) > 0.0 {
                if dot(ac, ao) > 0.0 {
                    simp[1] = simp[2];
                    sc = 2u;
                    dir = cross3(cross3(ac, ao), ac);
                } else if dot(ab, ao) > 0.0 {
                    sc = 2u;
                    dir = cross3(cross3(ab, ao), ab);
                } else {
                    sc = 1u;
                    dir = ao;
                }
            } else if dot(cross3(ab, abc), ao) > 0.0 {
                if dot(ab, ao) > 0.0 {
                    sc = 2u;
                    dir = cross3(cross3(ab, ao), ab);
                } else {
                    sc = 1u;
                    dir = ao;
                }
            } else {
                if dot(abc, ao) > 0.0 {
                    dir = abc;
                } else {
                    let tmp = simp[1];
                    simp[1] = simp[2];
                    simp[2] = tmp;
                    dir = -abc;
                }
            }
        } else {
            simp[3] = simp[2];
            simp[2] = simp[1];
            simp[1] = simp[0];
            simp[0] = a_pt;
            sc = 4u;
            let a = simp[0].s;
            let b = simp[1].s;
            let c = simp[2].s;
            let d = simp[3].s;
            let ab = b - a;
            let ac = c - a;
            let ad = d - a;
            let ao = -a;
            let abc = cross3(ab, ac);
            let acd = cross3(ac, ad);
            let adb = cross3(ad, ab);
            if dot(abc, ao) > 0.0 {
                sc = 3u;
                dir = abc;
            } else if dot(acd, ao) > 0.0 {
                simp[1] = simp[2];
                simp[2] = simp[3];
                sc = 3u;
                dir = acd;
            } else if dot(adb, ao) > 0.0 {
                simp[2] = simp[1];
                simp[1] = simp[3];
                sc = 3u;
                dir = adb;
            } else {
                hit = true;
                break;
            }
        }
    }

    if !hit {
        return;
    }

    // Complete degenerate simplex (<4 vertices) into a tetrahedron for EPA.
    var card: array<vec3<f32>, 6>;
    card[0] = vec3<f32>(1.0, 0.0, 0.0);
    card[1] = vec3<f32>(-1.0, 0.0, 0.0);
    card[2] = vec3<f32>(0.0, 1.0, 0.0);
    card[3] = vec3<f32>(0.0, -1.0, 0.0);
    card[4] = vec3<f32>(0.0, 0.0, 1.0);
    card[5] = vec3<f32>(0.0, 0.0, -1.0);
    var c_idx = 0u;
    while sc < 4u && c_idx < 6u {
        let p = support_diff(kind_a, pos_a, q_a, shp_a, kind_b, pos_b, q_b, shp_b, card[c_idx]);
        c_idx = c_idx + 1u;
        var dup = false;
        for (var k = 0u; k < sc; k = k + 1u) {
            let dd = p.s - simp[k].s;
            if dot(dd, dd) < 1.0e-8 {
                dup = true;
            }
        }
        if !dup {
            simp[sc] = p;
            sc = sc + 1u;
        }
    }
    if sc < 4u {
        return;
    }

    // EPA polytope expansion (up to 24 vertices, 48 faces, 16 iterations).
    var verts: array<SupportPt, 24>;
    verts[0] = simp[0];
    verts[1] = simp[1];
    verts[2] = simp[2];
    verts[3] = simp[3];
    var v_count = 4u;

    var faces: array<EpaFace, 48>;
    for (var i = 0u; i < 48u; i = i + 1u) {
        faces[i].alive = 0u;
        faces[i].dist = 1.0e30;
    }
    faces[0] = make_epa_face(&verts, 0u, 1u, 2u);
    faces[1] = make_epa_face(&verts, 0u, 2u, 3u);
    faces[2] = make_epa_face(&verts, 0u, 3u, 1u);
    faces[3] = make_epa_face(&verts, 1u, 3u, 2u);
    var f_count = 4u;

    var best_face = 0u;
    for (var epa_it = 0u; epa_it < 16u; epa_it = epa_it + 1u) {
        var min_d = 1.0e30;
        best_face = 0u;
        var found_alive = false;
        for (var fi = 0u; fi < f_count; fi = fi + 1u) {
            if faces[fi].alive != 0u && faces[fi].dist < min_d {
                min_d = faces[fi].dist;
                best_face = fi;
                found_alive = true;
            }
        }
        if !found_alive {
            return;
        }
        let fn_best = faces[best_face].normal;
        let p_new = support_diff(kind_a, pos_a, q_a, shp_a, kind_b, pos_b, q_b, shp_b, fn_best);
        let d_new = dot(p_new.s, fn_best);
        if d_new - min_d < 1.0e-4 || v_count >= 24u {
            break;
        }

        // Collect silhouette horizon edges from faces visible from p_new.
        var edges_a: array<u32, 48>;
        var edges_b: array<u32, 48>;
        var e_count = 0u;
        for (var fi = 0u; fi < f_count; fi = fi + 1u) {
            if faces[fi].alive == 0u {
                continue;
            }
            if dot(faces[fi].normal, p_new.s) > faces[fi].dist + 1.0e-6 {
                faces[fi].alive = 0u;
                var tri_e0: array<u32, 3>;
                var tri_e1: array<u32, 3>;
                tri_e0[0] = faces[fi].a; tri_e1[0] = faces[fi].b;
                tri_e0[1] = faces[fi].b; tri_e1[1] = faces[fi].c;
                tri_e0[2] = faces[fi].c; tri_e1[2] = faces[fi].a;
                for (var ek = 0u; ek < 3u; ek = ek + 1u) {
                    let u = tri_e0[ek];
                    let v = tri_e1[ek];
                    var matched = false;
                    for (var ei = 0u; ei < e_count; ei = ei + 1u) {
                        if edges_a[ei] == v && edges_b[ei] == u {
                            e_count = e_count - 1u;
                            edges_a[ei] = edges_a[e_count];
                            edges_b[ei] = edges_b[e_count];
                            matched = true;
                            break;
                        }
                    }
                    if !matched && e_count < 48u {
                        edges_a[e_count] = u;
                        edges_b[e_count] = v;
                        e_count = e_count + 1u;
                    }
                }
            }
        }
        if e_count == 0u {
            break;
        }
        let new_vi = v_count;
        verts[new_vi] = p_new;
        v_count = v_count + 1u;

        // Stitch horizon edges to new_vi, reusing dead face slots first.
        for (var ei = 0u; ei < e_count; ei = ei + 1u) {
            let nf = make_epa_face(&verts, edges_a[ei], edges_b[ei], new_vi);
            if nf.alive == 0u {
                continue;
            }
            var placed = false;
            for (var fi = 0u; fi < f_count; fi = fi + 1u) {
                if faces[fi].alive == 0u {
                    faces[fi] = nf;
                    placed = true;
                    break;
                }
            }
            if !placed && f_count < 48u {
                faces[f_count] = nf;
                f_count = f_count + 1u;
            }
        }
    }

    let bf = faces[best_face];
    if bf.alive == 0u || bf.dist >= 1.0e20 {
        return;
    }
    // EPA normal points outward on (B - A), so normal from A to B is -bf.normal.
    let normal = -bf.normal;
    let pen = max(bf.dist, 0.0);
    let q_proj = bf.normal * bf.dist;
    let bary = barycentric_tri(q_proj, verts[bf.a].s, verts[bf.b].s, verts[bf.c].s);
    let pt_a = verts[bf.a].sa * bary.x + verts[bf.b].sa * bary.y + verts[bf.c].sa * bary.z;
    let pt_b = verts[bf.a].sb * bary.x + verts[bf.b].sb * bary.y + verts[bf.c].sb * bary.z;
    let contact_pt = 0.5 * (pt_a + pt_b);

    let out_idx = atomicAdd(&narrow_meta[0], 1u);
    if out_idx >= params.max_manifolds {
        atomicStore(&narrow_meta[4], 1u);
        return;
    }

    var m_flags = MANIFOLD_UNCOLORED_SHIFTED;
    if kin_a {
        m_flags = m_flags | MANIFOLD_FLAG_KINEMATIC_A;
    }
    if kin_b {
        m_flags = m_flags | MANIFOLD_FLAG_KINEMATIC_B;
    }
    if kin_a != kin_b {
        atomicStore(&narrow_meta[8], 1u);
    }

    manifolds[out_idx] = GpuContactManifold(
        slot_a,
        slot_b,
        1u,
        m_flags,
        vec4<f32>(normal, params.compliance),
        vec4<f32>(contact_pt, pen),
        vec4<f32>(0.0),
        vec4<f32>(0.0),
        vec4<f32>(0.0),
        vec4<f32>(0.0),
        vec4<f32>(0.0),
    );
}

@compute @workgroup_size(64)
fn narrow_convex(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    let dyn_count = atomicLoad(&narrow_meta[1]);
    let stride = nwg.x * 64u;
    for (var pair_idx = gid.x; pair_idx < dyn_count; pair_idx = pair_idx + stride) {
        narrow_convex_one(pair_idx);
    }
}
