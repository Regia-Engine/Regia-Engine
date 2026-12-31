// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics batched shape cast against dynamic/kinematic GPU bodies via Karras 2012 LBVH
// and van den Bergen (2004) GJK-raycast on Minkowski difference `B - A`
// (`docs/specs/146-gpu-physics.md` § 6; ADR-15690, ADR-16922).
//
// Baseline WebGPU limits: f32/u32/i32, 1 uniform + 8 storage buffers, workgroup size 64.

const LEAF_BIT: i32 = 0x40000000;
const STACK_MAX: i32 = 128;
const SHAPE_KIND_SPHERE: u32 = 0u;
const SHAPE_KIND_CAPSULE: u32 = 1u;
const SHAPE_KIND_BOX: u32 = 2u;
const SHAPE_KIND_CONVEX: u32 = 3u;
const EPS_SQ: f32 = 1.0e-12;
// GJK-raycast tolerances, relative to the largest coordinate in the current simplex: the hit
// distance, and the distance that decides hit or miss when rounding stops the advance.
const CAST_EPS: f32 = 1.0e-6;
const CAST_REL_TOL: f32 = 1.0e-5;
const CAST_STALL_REL_TOL: f32 = 1.0e-3;

struct QueryParams {
    query_count: u32,
    body_count: u32,
    n_internal: u32,
    static_node_count: u32,
    out_header_words: u32,
    out_total_words: u32,
    _pad0: u32,
    _pad1: u32,
}

struct AabbGpu {
    lo: vec4<f32>,
    hi: vec4<f32>,
}

struct GpuQueryBody {
    pos_kind: vec4<f32>,
    orientation: vec4<f32>,
    shape: vec4<u32>,
    aabb_min_mask: vec4<f32>,
    aabb_max_type: vec4<f32>,
}

struct GpuShapeCastQuery {
    pos_kind: vec4<f32>,
    orientation: vec4<f32>,
    shape: vec4<u32>,
    disp_mask: vec4<f32>,
}

struct GpuRayHit {
    normal_fraction: vec4<f32>,
    hit_slot_source: vec4<u32>,
}

struct CastHitLocal {
    hit: bool,
    t: f32,
    normal: vec3<f32>,
}

struct SimplexOut {
    pt: vec3<f32>,
    len: u32,
    w0: vec3<f32>,
    w1: vec3<f32>,
    w2: vec3<f32>,
    w3: vec3<f32>,
}

@group(0) @binding(0) var<uniform> params: QueryParams;
@group(0) @binding(1) var<storage, read> morton_pairs: array<vec2<u32>>;
@group(0) @binding(2) var<storage, read> nodes: array<i32>;
@group(0) @binding(3) var<storage, read> internal_aabbs: array<AabbGpu>;
@group(0) @binding(4) var<storage, read> query_bodies: array<GpuQueryBody>;
@group(0) @binding(5) var<storage, read> convex_vertices: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read> casts: array<GpuShapeCastQuery>;
@group(0) @binding(7) var<storage, read_write> hits: array<GpuRayHit>;
@group(0) @binding(8) var<storage, read> refit_ready: array<u32>;

fn miss_local() -> CastHitLocal {
    return CastHitLocal(false, 0.0, vec3<f32>(0.0));
}

fn cross3(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        a.y * b.z - a.z * b.y,
        a.z * b.x - a.x * b.z,
        a.x * b.y - a.y * b.x,
    );
}

fn normalize_or_zero(v: vec3<f32>) -> vec3<f32> {
    let l2 = dot(v, v);
    if l2 > 1.0e-20 {
        return v * (1.0 / sqrt(l2));
    }
    return vec3<f32>(0.0);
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

fn shape_half_extents(q: vec4<f32>, kind: u32, shp: vec4<u32>) -> vec3<f32> {
    if kind == SHAPE_KIND_SPHERE {
        let r = bitcast<f32>(shp.x);
        return vec3<f32>(r, r, r);
    }
    if kind == SHAPE_KIND_CAPSULE {
        let r = bitcast<f32>(shp.x);
        let hh = bitcast<f32>(shp.y);
        let axis = abs(quat_rotate(q, vec3<f32>(0.0, hh, 0.0)));
        return axis + vec3<f32>(r, r, r);
    }
    let h = vec3<f32>(bitcast<f32>(shp.x), bitcast<f32>(shp.y), bitcast<f32>(shp.z));
    let ax = abs(quat_rotate(q, vec3<f32>(h.x, 0.0, 0.0)));
    let ay = abs(quat_rotate(q, vec3<f32>(0.0, h.y, 0.0)));
    let az = abs(quat_rotate(q, vec3<f32>(0.0, 0.0, h.z)));
    return ax + ay + az;
}

fn sweep_aabb_entry(origin: vec3<f32>, disp: vec3<f32>, q_ext: vec3<f32>, lo_in: vec3<f32>, hi_in: vec3<f32>, t_max: f32) -> f32 {
    let lo = lo_in - q_ext;
    let hi = hi_in + q_ext;
    var tmin = 0.0;
    var tmax = t_max;
    if abs(disp.x) < 1.0e-12 {
        if origin.x < lo.x || origin.x > hi.x { return -1.0; }
    } else {
        let inv = 1.0 / disp.x;
        let t0 = (lo.x - origin.x) * inv;
        let t1 = (hi.x - origin.x) * inv;
        tmin = max(tmin, min(t0, t1));
        tmax = min(tmax, max(t0, t1));
    }
    if abs(disp.y) < 1.0e-12 {
        if origin.y < lo.y || origin.y > hi.y { return -1.0; }
    } else {
        let inv = 1.0 / disp.y;
        let t0 = (lo.y - origin.y) * inv;
        let t1 = (hi.y - origin.y) * inv;
        tmin = max(tmin, min(t0, t1));
        tmax = min(tmax, max(t0, t1));
    }
    if abs(disp.z) < 1.0e-12 {
        if origin.z < lo.z || origin.z > hi.z { return -1.0; }
    } else {
        let inv = 1.0 / disp.z;
        let t0 = (lo.z - origin.z) * inv;
        let t1 = (hi.z - origin.z) * inv;
        tmin = max(tmin, min(t0, t1));
        tmax = min(tmax, max(t0, t1));
    }
    if tmax >= tmin && tmin <= t_max { return tmin; }
    return -1.0;
}

fn support_prim(pos: vec3<f32>, q: vec4<f32>, kind: u32, shp: vec4<u32>, dir: vec3<f32>) -> vec3<f32> {
    let ld = quat_inv_rotate(q, dir);
    var local = vec3<f32>(0.0);
    if kind == SHAPE_KIND_SPHERE {
        let r = bitcast<f32>(shp.x);
        let c = vec3<f32>(bitcast<f32>(shp.y), bitcast<f32>(shp.z), bitcast<f32>(shp.w));
        local = c + normalize_or_zero(ld) * r;
    } else if kind == SHAPE_KIND_CAPSULE {
        let r = bitcast<f32>(shp.x);
        let hh = bitcast<f32>(shp.y);
        let cap = vec3<f32>(0.0, select(-hh, hh, ld.y >= 0.0), 0.0);
        local = cap + normalize_or_zero(ld) * r;
    } else if kind == SHAPE_KIND_BOX {
        let hx = bitcast<f32>(shp.x);
        let hy = bitcast<f32>(shp.y);
        let hz = bitcast<f32>(shp.z);
        local = vec3<f32>(
            select(-hx, hx, ld.x >= 0.0),
            select(-hy, hy, ld.y >= 0.0),
            select(-hz, hz, ld.z >= 0.0),
        );
    } else if kind == SHAPE_KIND_CONVEX {
        let first = shp.x;
        let count = shp.y;
        if count > 0u && first + count <= arrayLength(&convex_vertices) {
            var best = convex_vertices[first].xyz;
            var best_d = dot(best, ld);
            for (var k = 1u; k < count; k = k + 1u) {
                let p = convex_vertices[first + k].xyz;
                let d = dot(p, ld);
                if d > best_d {
                    best_d = d;
                    best = p;
                }
            }
            local = best;
        }
    }
    return pos + quat_rotate(q, local);
}

fn closest_on_triangle(a: vec3<f32>, b: vec3<f32>, c: vec3<f32>, p: vec3<f32>) -> SimplexOut {
    let z = vec3<f32>(0.0);
    let ab = b - a;
    let ac = c - a;
    let ap = p - a;
    let d1 = dot(ab, ap);
    let d2 = dot(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 { return SimplexOut(a, 1u, a, z, z, z); }
    let bp = p - b;
    let d3 = dot(ab, bp);
    let d4 = dot(ac, bp);
    if d3 >= 0.0 && d4 <= d3 { return SimplexOut(b, 1u, b, z, z, z); }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        return SimplexOut(a + ab * v, 2u, a, b, z, z);
    }
    let cp = p - c;
    let d5 = dot(ab, cp);
    let d6 = dot(ac, cp);
    if d6 >= 0.0 && d5 <= d6 { return SimplexOut(c, 1u, c, z, z, z); }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        return SimplexOut(a + ac * w, 2u, a, c, z, z);
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return SimplexOut(b + (c - b) * w, 2u, b, c, z, z);
    }
    let denom = 1.0 / (va + vb + vc);
    return SimplexOut(a + ab * (vb * denom) + ac * (vc * denom), 3u, a, b, c, z);
}

fn point_outside_plane(p: vec3<f32>, a: vec3<f32>, b: vec3<f32>, c: vec3<f32>, d: vec3<f32>) -> bool {
    let n = cross3(b - a, c - a);
    return dot(p - a, n) * dot(d - a, n) < 0.0;
}

fn closest_on_simplex(w0: vec3<f32>, w1: vec3<f32>, w2: vec3<f32>, w3: vec3<f32>, len: u32, x: vec3<f32>) -> SimplexOut {
    let z = vec3<f32>(0.0);
    if len == 1u { return SimplexOut(w0, 1u, w0, z, z, z); }
    if len == 2u {
        let ab = w1 - w0;
        let denom = dot(ab, ab);
        if denom <= 1.0e-18 { return SimplexOut(w0, 1u, w0, z, z, z); }
        let t = dot(x - w0, ab) / denom;
        if t <= 0.0 { return SimplexOut(w0, 1u, w0, z, z, z); }
        if t >= 1.0 { return SimplexOut(w1, 1u, w1, z, z, z); }
        return SimplexOut(w0 + ab * t, 2u, w0, w1, z, z);
    }
    if len == 3u { return closest_on_triangle(w0, w1, w2, x); }
    var best = SimplexOut(x, 4u, w0, w1, w2, w3);
    var best_d2 = 1.0e30;
    var outside = false;
    if point_outside_plane(x, w0, w1, w2, w3) {
        outside = true;
        let cand = closest_on_triangle(w0, w1, w2, x);
        let d2 = dot(cand.pt - x, cand.pt - x);
        if d2 < best_d2 { best_d2 = d2; best = cand; }
    }
    if point_outside_plane(x, w0, w2, w3, w1) {
        outside = true;
        let cand = closest_on_triangle(w0, w2, w3, x);
        let d2 = dot(cand.pt - x, cand.pt - x);
        if d2 < best_d2 { best_d2 = d2; best = cand; }
    }
    if point_outside_plane(x, w0, w3, w1, w2) {
        outside = true;
        let cand = closest_on_triangle(w0, w3, w1, x);
        let d2 = dot(cand.pt - x, cand.pt - x);
        if d2 < best_d2 { best_d2 = d2; best = cand; }
    }
    if point_outside_plane(x, w1, w3, w2, w0) {
        outside = true;
        let cand = closest_on_triangle(w1, w3, w2, x);
        let d2 = dot(cand.pt - x, cand.pt - x);
        if d2 < best_d2 { best_d2 = d2; best = cand; }
    }
    if !outside { return SimplexOut(x, 4u, w0, w1, w2, w3); }
    return best;
}

// Radius that inflates the core of a sphere or capsule; 0 for polytopes.
fn core_radius(kind: u32, shp: vec4<u32>) -> f32 {
    return select(0.0, bitcast<f32>(shp.x), kind == SHAPE_KIND_SPHERE || kind == SHAPE_KIND_CAPSULE);
}

// Shape record with the inflating radius removed.
fn core_shape(kind: u32, shp: vec4<u32>) -> vec4<u32> {
    return vec4<u32>(select(shp.x, 0u, kind == SHAPE_KIND_SPHERE || kind == SHAPE_KIND_CAPSULE), shp.yzw);
}

// van den Bergen (2004) GJK-raycast on the Minkowski difference of the core shapes (point, segment,
// polytope); sphere and capsule radii enter as a margin because GJK only converges asymptotically on
// curved surfaces.
fn cast_vs_body(
    q_pos: vec3<f32>,
    q_ori: vec4<f32>,
    q_kind: u32,
    q_shp: vec4<u32>,
    q_ext: vec3<f32>,
    disp: vec3<f32>,
    best_t: f32,
    slot: u32,
    q_mask: u32,
) -> CastHitLocal {
    let aabb_min_m = query_bodies[slot].aabb_min_mask;
    if (bitcast<u32>(aabb_min_m.w) & q_mask) == 0u {
        return miss_local();
    }
    let aabb_max_t = query_bodies[slot].aabb_max_type;
    if sweep_aabb_entry(q_pos, disp, q_ext, aabb_min_m.xyz, aabb_max_t.xyz, best_t) < 0.0 {
        return miss_local();
    }
    let b_pos_k = query_bodies[slot].pos_kind;
    let b_pos = b_pos_k.xyz;
    let b_kind = bitcast<u32>(b_pos_k.w);
    let b_ori = query_bodies[slot].orientation;
    let b_shp = query_bodies[slot].shape;

    var lambda = 0.0;
    var x = vec3<f32>(0.0);
    var n = vec3<f32>(0.0);
    var w0 = vec3<f32>(0.0);
    var w1 = vec3<f32>(0.0);
    var w2 = vec3<f32>(0.0);
    var w3 = vec3<f32>(0.0);
    var w_len = 0u;
    let radius = core_radius(b_kind, b_shp) + core_radius(q_kind, q_shp);
    let b_core = core_shape(b_kind, b_shp);
    let q_core = core_shape(q_kind, q_shp);
    // Supports are taken relative to the query so that rounding scales with the pair, not with the
    // distance from the world origin.
    let rel = b_pos - q_pos;
    var v = -rel;
    if dot(v, v) <= EPS_SQ {
        return CastHitLocal(true, 0.0, -normalize_or_zero(disp));
    }

    var stall_reach = 0.0;
    for (var iter = 0u; iter < 64u; iter = iter + 1u) {
        let p = support_prim(rel, b_ori, b_kind, b_core, v)
            - support_prim(vec3<f32>(0.0), q_ori, q_kind, q_core, -v);
        // Signed gap, scaled by |v|, between x and the supporting plane of the inflated set.
        let gap = dot(v, x - p) - radius * sqrt(dot(v, v));
        if gap > 0.0 {
            let vr = dot(v, disp);
            if vr >= 0.0 {
                return miss_local();
            }
            lambda = lambda - gap / vr;
            if lambda > best_t {
                return miss_local();
            }
            x = disp * lambda;
            n = normalize_or_zero(v);
            w_len = 0u;
        }
        var dup = false;
        if w_len >= 1u && dot(w0 - p, w0 - p) <= 1.0e-12 { dup = true; }
        if w_len >= 2u && dot(w1 - p, w1 - p) <= 1.0e-12 { dup = true; }
        if w_len >= 3u && dot(w2 - p, w2 - p) <= 1.0e-12 { dup = true; }
        if w_len >= 4u && dot(w3 - p, w3 - p) <= 1.0e-12 { dup = true; }
        if !dup && w_len < 4u {
            if w_len == 0u { w0 = p; }
            else if w_len == 1u { w1 = p; }
            else if w_len == 2u { w2 = p; }
            else { w3 = p; }
            w_len = w_len + 1u;
        }
        let s = closest_on_simplex(w0, w1, w2, w3, w_len, x);
        w0 = s.w0; w1 = s.w1; w2 = s.w2; w3 = s.w3;
        w_len = s.len;
        v = x - s.pt;
        var scale_sq = max(dot(x, x), dot(w0, w0));
        if w_len >= 2u { scale_sq = max(scale_sq, dot(w1, w1)); }
        if w_len >= 3u { scale_sq = max(scale_sq, dot(w2, w2)); }
        if w_len >= 4u { scale_sq = max(scale_sq, dot(w3, w3)); }
        let scale = sqrt(scale_sq);
        if sqrt(dot(v, v)) <= radius + max(CAST_EPS, CAST_REL_TOL * scale) {
            return CastHitLocal(true, lambda, n);
        }
        // No separating plane and no new support point: only rounding keeps x off the surface.
        stall_reach = radius + CAST_STALL_REL_TOL * scale;
        if dup && gap <= 0.0 {
            break;
        }
    }
    if sqrt(dot(v, v)) <= stall_reach {
        return CastHitLocal(true, lambda, n);
    }
    return miss_local();
}

@compute @workgroup_size(64)
fn shape_cast_dynamic(@builtin(global_invocation_id) gid: vec3<u32>) {
    let q_idx = gid.x;
    if q_idx >= params.query_count {
        return;
    }
    let pk = casts[q_idx].pos_kind;
    let q_pos = pk.xyz;
    let q_kind = bitcast<u32>(pk.w);
    let q_ori = casts[q_idx].orientation;
    let q_shp = casts[q_idx].shape;
    let dm = casts[q_idx].disp_mask;
    let disp = dm.xyz;
    let mask = bitcast<u32>(dm.w);
    let q_ext = shape_half_extents(q_ori, q_kind, q_shp);

    var best_hit = false;
    var best_t = 1.0;
    var best_n = vec3<f32>(0.0);
    var best_slot = 0u;

    if params.body_count == 1u {
        let h = cast_vs_body(q_pos, q_ori, q_kind, q_shp, q_ext, disp, best_t, 0u, mask);
        if h.hit {
            best_hit = true;
            best_t = h.t;
            best_n = h.normal;
            best_slot = 0u;
        }
    } else if params.body_count >= 2u {
        let root = nodes[params.n_internal * 4u + params.body_count];
        if root >= 0i && refit_ready[u32(root)] != 0u {
            let root_t = sweep_aabb_entry(
                q_pos, disp, q_ext,
                internal_aabbs[u32(root)].lo.xyz,
                internal_aabbs[u32(root)].hi.xyz,
                best_t,
            );
            if root_t >= 0.0 {
                var stack_node: array<i32, 128>;
                var stack_t: array<f32, 128>;
                var sp = 1i;
                stack_node[0u] = root;
                stack_t[0u] = root_t;

                loop {
                    if sp <= 0i { break; }
                    sp = sp - 1i;
                    if stack_t[u32(sp)] > best_t { continue; }
                    let enc = stack_node[u32(sp)];
                    if (enc & LEAF_BIT) != 0 {
                        let slot = morton_pairs[u32(enc & 0x3fffffff)].y;
                        let h = cast_vs_body(q_pos, q_ori, q_kind, q_shp, q_ext, disp, best_t, slot, mask);
                        if h.hit && (!best_hit || h.t < best_t) {
                            best_hit = true;
                            best_t = h.t;
                            best_n = h.normal;
                            best_slot = slot;
                        }
                    } else {
                        let c0 = nodes[u32(enc) * 4u];
                        let c1 = nodes[u32(enc) * 4u + 1u];

                        var t0 = -1.0;
                        if (c0 & LEAF_BIT) != 0 {
                            let s0 = morton_pairs[u32(c0 & 0x3fffffff)].y;
                            t0 = sweep_aabb_entry(q_pos, disp, q_ext, query_bodies[s0].aabb_min_mask.xyz, query_bodies[s0].aabb_max_type.xyz, best_t);
                        } else {
                            t0 = sweep_aabb_entry(q_pos, disp, q_ext, internal_aabbs[u32(c0)].lo.xyz, internal_aabbs[u32(c0)].hi.xyz, best_t);
                        }

                        var t1 = -1.0;
                        if (c1 & LEAF_BIT) != 0 {
                            let s1 = morton_pairs[u32(c1 & 0x3fffffff)].y;
                            t1 = sweep_aabb_entry(q_pos, disp, q_ext, query_bodies[s1].aabb_min_mask.xyz, query_bodies[s1].aabb_max_type.xyz, best_t);
                        } else {
                            t1 = sweep_aabb_entry(q_pos, disp, q_ext, internal_aabbs[u32(c1)].lo.xyz, internal_aabbs[u32(c1)].hi.xyz, best_t);
                        }

                        if t0 >= 0.0 && t1 >= 0.0 {
                            if sp + 2i <= STACK_MAX {
                                if t0 <= t1 {
                                    stack_node[u32(sp)] = c1; stack_t[u32(sp)] = t1; sp = sp + 1i;
                                    stack_node[u32(sp)] = c0; stack_t[u32(sp)] = t0; sp = sp + 1i;
                                } else {
                                    stack_node[u32(sp)] = c0; stack_t[u32(sp)] = t0; sp = sp + 1i;
                                    stack_node[u32(sp)] = c1; stack_t[u32(sp)] = t1; sp = sp + 1i;
                                }
                            }
                        } else if t0 >= 0.0 && sp + 1i <= STACK_MAX {
                            stack_node[u32(sp)] = c0; stack_t[u32(sp)] = t0; sp = sp + 1i;
                        } else if t1 >= 0.0 && sp + 1i <= STACK_MAX {
                            stack_node[u32(sp)] = c1; stack_t[u32(sp)] = t1; sp = sp + 1i;
                        }
                    }
                }
            }
        }
    }

    if best_hit {
        hits[q_idx].normal_fraction = vec4<f32>(best_n, clamp(best_t, 0.0, 1.0));
        hits[q_idx].hit_slot_source = vec4<u32>(1u, 0u, best_slot, 0u);
    } else {
        hits[q_idx].normal_fraction = vec4<f32>(0.0, 0.0, 0.0, 2.0);
        hits[q_idx].hit_slot_source = vec4<u32>(0u, 0u, 0u, 0u);
    }
}
