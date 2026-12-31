// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics batched ray cast against the uploaded static BVH
// (`docs/specs/146-gpu-physics.md` § 6; ADR-15690, ADR-16922).
//
// Updates `hits[q]` in place whenever a static triangle, oriented box, half-space, sphere, or
// capsule lies strictly closer than the dynamic LBVH hit.
// Baseline WebGPU limits: f32/u32, 1 uniform + 5 storage buffers, workgroup size 64.

const STACK_MAX: u32 = 128u;
const STATIC_PRIM_TRIANGLE: u32 = 0u;
const STATIC_PRIM_BOX: u32 = 1u;
const STATIC_PRIM_HALF_SPACE: u32 = 2u;
const STATIC_PRIM_SPHERE: u32 = 3u;
const STATIC_PRIM_CAPSULE: u32 = 4u;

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

struct StaticBvhNode {
    min_x: f32,
    min_y: f32,
    min_z: f32,
    packed: u32,
    max_x: f32,
    max_y: f32,
    max_z: f32,
    proxy_offset: u32,
}

struct StaticProxy {
    min_x: f32,
    min_y: f32,
    min_z: f32,
    body_id: u32,
    max_x: f32,
    max_y: f32,
    max_z: f32,
    primitive_id: u32,
    body_generation: u32,
    proxy_kind: u32,
    material_index: u32,
    edge_flags: u32,
}

struct StaticPrim {
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
}

struct GpuRayQuery {
    origin_max_dist: vec4<f32>,
    dir_mask: vec4<f32>,
}

struct GpuRayHit {
    normal_fraction: vec4<f32>,
    hit_slot_source: vec4<u32>,
}

struct RayHitLocal {
    hit: bool,
    t: f32,
    normal: vec3<f32>,
}

@group(0) @binding(0) var<uniform> params: QueryParams;
@group(0) @binding(1) var<storage, read> static_nodes: array<StaticBvhNode>;
@group(0) @binding(2) var<storage, read> static_proxies: array<StaticProxy>;
@group(0) @binding(3) var<storage, read> static_prims: array<StaticPrim>;
@group(0) @binding(4) var<storage, read> rays: array<GpuRayQuery>;
@group(0) @binding(5) var<storage, read_write> hits: array<GpuRayHit>;

fn miss_local() -> RayHitLocal {
    return RayHitLocal(false, 0.0, vec3<f32>(0.0));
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

fn ray_aabb_entry(origin: vec3<f32>, dir: vec3<f32>, lo: vec3<f32>, hi: vec3<f32>, t_max: f32) -> f32 {
    var tmin = 0.0;
    var tmax = t_max;
    if abs(dir.x) < 1.0e-12 {
        if origin.x < lo.x || origin.x > hi.x { return -1.0; }
    } else {
        let inv = 1.0 / dir.x;
        let t0 = (lo.x - origin.x) * inv;
        let t1 = (hi.x - origin.x) * inv;
        tmin = max(tmin, min(t0, t1));
        tmax = min(tmax, max(t0, t1));
    }
    if abs(dir.y) < 1.0e-12 {
        if origin.y < lo.y || origin.y > hi.y { return -1.0; }
    } else {
        let inv = 1.0 / dir.y;
        let t0 = (lo.y - origin.y) * inv;
        let t1 = (hi.y - origin.y) * inv;
        tmin = max(tmin, min(t0, t1));
        tmax = min(tmax, max(t0, t1));
    }
    if abs(dir.z) < 1.0e-12 {
        if origin.z < lo.z || origin.z > hi.z { return -1.0; }
    } else {
        let inv = 1.0 / dir.z;
        let t0 = (lo.z - origin.z) * inv;
        let t1 = (hi.z - origin.z) * inv;
        tmin = max(tmin, min(t0, t1));
        tmax = min(tmax, max(t0, t1));
    }
    if tmax >= tmin && tmin <= t_max { return tmin; }
    return -1.0;
}

fn ray_vs_sphere(origin: vec3<f32>, dir: vec3<f32>, t_max: f32, center: vec3<f32>, radius: f32) -> RayHitLocal {
    let m = origin - center;
    let c = dot(m, m) - radius * radius;
    if c <= 0.0 {
        let n = normalize_or_zero(m);
        return RayHitLocal(true, 0.0, select(-dir, n, dot(n, n) > 0.0));
    }
    let b = dot(m, dir);
    if b > 0.0 { return miss_local(); }
    let disc = b * b - c;
    if disc < 0.0 { return miss_local(); }
    let t = max(-b - sqrt(disc), 0.0);
    if t > t_max { return miss_local(); }
    return RayHitLocal(true, t, normalize_or_zero((origin + dir * t) - center));
}

fn ray_vs_local_box(lo: vec3<f32>, ld: vec3<f32>, t_max: f32, half: vec3<f32>) -> RayHitLocal {
    var tmin = 0.0;
    var tmax = t_max;
    var hit_axis = -1i;
    var hit_sign = 0.0;
    if abs(ld.x) < 1.0e-12 {
        if lo.x < -half.x || lo.x > half.x { return miss_local(); }
    } else {
        let inv = 1.0 / ld.x;
        var t1 = (-half.x - lo.x) * inv;
        var t2 = (half.x - lo.x) * inv;
        var s = -1.0;
        if t1 > t2 { let tmp = t1; t1 = t2; t2 = tmp; s = 1.0; }
        if t1 > tmin { tmin = t1; hit_axis = 0i; hit_sign = s; }
        tmax = min(tmax, t2);
        if tmin > tmax { return miss_local(); }
    }
    if abs(ld.y) < 1.0e-12 {
        if lo.y < -half.y || lo.y > half.y { return miss_local(); }
    } else {
        let inv = 1.0 / ld.y;
        var t1 = (-half.y - lo.y) * inv;
        var t2 = (half.y - lo.y) * inv;
        var s = -1.0;
        if t1 > t2 { let tmp = t1; t1 = t2; t2 = tmp; s = 1.0; }
        if t1 > tmin { tmin = t1; hit_axis = 1i; hit_sign = s; }
        tmax = min(tmax, t2);
        if tmin > tmax { return miss_local(); }
    }
    if abs(ld.z) < 1.0e-12 {
        if lo.z < -half.z || lo.z > half.z { return miss_local(); }
    } else {
        let inv = 1.0 / ld.z;
        var t1 = (-half.z - lo.z) * inv;
        var t2 = (half.z - lo.z) * inv;
        var s = -1.0;
        if t1 > t2 { let tmp = t1; t1 = t2; t2 = tmp; s = 1.0; }
        if t1 > tmin { tmin = t1; hit_axis = 2i; hit_sign = s; }
        tmax = min(tmax, t2);
        if tmin > tmax { return miss_local(); }
    }
    if tmin < 0.0 || tmin > t_max { return miss_local(); }
    var n = vec3<f32>(0.0, 1.0, 0.0);
    if hit_axis == 0i { n = vec3<f32>(hit_sign, 0.0, 0.0); }
    else if hit_axis == 1i { n = vec3<f32>(0.0, hit_sign, 0.0); }
    else if hit_axis == 2i { n = vec3<f32>(0.0, 0.0, hit_sign); }
    return RayHitLocal(true, tmin, n);
}

fn ray_vs_local_capsule(lo: vec3<f32>, ld: vec3<f32>, t_max: f32, radius: f32, hh: f32) -> RayHitLocal {
    let cy = clamp(lo.y, -hh, hh);
    let d0 = lo - vec3<f32>(0.0, cy, 0.0);
    if dot(d0, d0) <= radius * radius {
        let n = normalize_or_zero(d0);
        return RayHitLocal(true, 0.0, select(-ld, n, dot(n, n) > 0.0));
    }
    var best = miss_local();
    best.t = t_max;
    let a = ld.x * ld.x + ld.z * ld.z;
    if a > 1.0e-12 {
        let b = lo.x * ld.x + lo.z * ld.z;
        let c = lo.x * lo.x + lo.z * lo.z - radius * radius;
        let disc = b * b - a * c;
        if disc >= 0.0 {
            let t = (-b - sqrt(disc)) / a;
            if t >= 0.0 && t <= best.t {
                let y = lo.y + t * ld.y;
                if y >= -hh && y <= hh {
                    let hit_p = lo + ld * t;
                    best = RayHitLocal(true, t, normalize_or_zero(vec3<f32>(hit_p.x, 0.0, hit_p.z)));
                }
            }
        }
    }
    let cap_lo = ray_vs_sphere(lo, ld, best.t, vec3<f32>(0.0, -hh, 0.0), radius);
    if cap_lo.hit && (!best.hit || cap_lo.t < best.t) { best = cap_lo; }
    let cap_hi = ray_vs_sphere(lo, ld, best.t, vec3<f32>(0.0, hh, 0.0), radius);
    if cap_hi.hit && (!best.hit || cap_hi.t < best.t) { best = cap_hi; }
    return best;
}

fn ray_vs_triangle(origin: vec3<f32>, dir: vec3<f32>, t_max: f32, v0: vec3<f32>, v1: vec3<f32>, v2: vec3<f32>) -> RayHitLocal {
    let e1 = v1 - v0;
    let e2 = v2 - v0;
    let p = cross3(dir, e2);
    let det = dot(e1, p);
    if abs(det) < 1.0e-10 { return miss_local(); }
    let inv_det = 1.0 / det;
    let tvec = origin - v0;
    let u = dot(tvec, p) * inv_det;
    if u < 0.0 || u > 1.0 { return miss_local(); }
    let qvec = cross3(tvec, e1);
    let v = dot(dir, qvec) * inv_det;
    if v < 0.0 || u + v > 1.0 { return miss_local(); }
    let t = dot(e2, qvec) * inv_det;
    if t < 0.0 || t > t_max { return miss_local(); }
    var n = normalize_or_zero(cross3(e1, e2));
    if dot(n, dir) > 0.0 { n = -n; }
    return RayHitLocal(true, t, n);
}

fn ray_vs_static_prim(origin: vec3<f32>, dir: vec3<f32>, t_max: f32, proxy_idx: u32) -> RayHitLocal {
    let p0 = static_prims[proxy_idx].p0;
    let p1 = static_prims[proxy_idx].p1;
    let p2 = static_prims[proxy_idx].p2;
    let kind = bitcast<u32>(p0.w);
    if kind == STATIC_PRIM_TRIANGLE {
        return ray_vs_triangle(origin, dir, t_max, p0.xyz, p1.xyz, p2.xyz);
    }
    if kind == STATIC_PRIM_BOX {
        let lo = quat_inv_rotate(p1, origin - p0.xyz);
        let ld = quat_inv_rotate(p1, dir);
        let h = ray_vs_local_box(lo, ld, t_max, p2.xyz);
        if h.hit {
            return RayHitLocal(true, h.t, normalize_or_zero(quat_rotate(p1, h.normal)));
        }
        return miss_local();
    }
    if kind == STATIC_PRIM_HALF_SPACE {
        let n = p0.xyz;
        let offset = p1.x;
        let dist = dot(n, origin) - offset;
        if dist <= 0.0 { return RayHitLocal(true, 0.0, n); }
        let denom = dot(n, dir);
        if denom >= -1.0e-12 { return miss_local(); }
        let t = -dist / denom;
        if t >= 0.0 && t <= t_max { return RayHitLocal(true, t, n); }
        return miss_local();
    }
    if kind == STATIC_PRIM_SPHERE {
        return ray_vs_sphere(origin, dir, t_max, p0.xyz, p1.x);
    }
    if kind == STATIC_PRIM_CAPSULE {
        let a = p0.xyz;
        let b = p1.xyz;
        let radius = p1.w;
        let mid = 0.5 * (a + b);
        let axis = b - a;
        let len = length(axis);
        if len <= 1.0e-6 {
            return ray_vs_sphere(origin, dir, t_max, mid, radius);
        }
        let y_axis = axis * (1.0 / len);
        let ref_v = select(vec3<f32>(1.0, 0.0, 0.0), vec3<f32>(0.0, 1.0, 0.0), abs(y_axis.y) < 0.9);
        let x_axis = normalize_or_zero(cross3(ref_v, y_axis));
        let z_axis = cross3(x_axis, y_axis);
        let rel = origin - mid;
        let lo = vec3<f32>(dot(rel, x_axis), dot(rel, y_axis), dot(rel, z_axis));
        let ld = vec3<f32>(dot(dir, x_axis), dot(dir, y_axis), dot(dir, z_axis));
        let h = ray_vs_local_capsule(lo, ld, t_max, radius, 0.5 * len);
        if h.hit {
            let wn = x_axis * h.normal.x + y_axis * h.normal.y + z_axis * h.normal.z;
            return RayHitLocal(true, h.t, normalize_or_zero(wn));
        }
    }
    return miss_local();
}

@compute @workgroup_size(64)
fn cast_rays_static(@builtin(global_invocation_id) gid: vec3<u32>) {
    let q_idx = gid.x;
    if q_idx >= params.query_count || params.static_node_count == 0u {
        return;
    }
    let om = rays[q_idx].origin_max_dist;
    let dm = rays[q_idx].dir_mask;
    let origin = om.xyz;
    let max_dist = om.w;
    let dir = dm.xyz;

    let prev_meta = hits[q_idx].hit_slot_source;
    let prev_nf = hits[q_idx].normal_fraction;
    var best_hit = prev_meta.x != 0u;
    var best_t = select(max_dist, prev_nf.w * max_dist, best_hit);
    var updated = false;
    var best_n = prev_nf.xyz;
    var best_body_id = 0u;
    var best_proxy = 0u;

    var stack_node: array<u32, 128>;
    var stack_t: array<f32, 128>;
    var sp = 1u;
    stack_node[0u] = 0u;
    stack_t[0u] = 0.0;

    loop {
        if sp == 0u { break; }
        sp = sp - 1u;
        if stack_t[sp] > best_t { continue; }
        let node_idx = stack_node[sp];
        if node_idx >= params.static_node_count { break; }
        let nlo = vec3<f32>(static_nodes[node_idx].min_x, static_nodes[node_idx].min_y, static_nodes[node_idx].min_z);
        let nhi = vec3<f32>(static_nodes[node_idx].max_x, static_nodes[node_idx].max_y, static_nodes[node_idx].max_z);
        if ray_aabb_entry(origin, dir, nlo, nhi, best_t) < 0.0 {
            continue;
        }
        let packed = static_nodes[node_idx].packed;
        let tag = packed & 3u;
        let payload = packed >> 2u;
        if tag == 3u {
            let start = static_nodes[node_idx].proxy_offset;
            for (var k = 0u; k < payload; k = k + 1u) {
                let p_idx = start + k;
                let plo = vec3<f32>(static_proxies[p_idx].min_x, static_proxies[p_idx].min_y, static_proxies[p_idx].min_z);
                let phi = vec3<f32>(static_proxies[p_idx].max_x, static_proxies[p_idx].max_y, static_proxies[p_idx].max_z);
                if ray_aabb_entry(origin, dir, plo, phi, best_t) < 0.0 {
                    continue;
                }
                let h = ray_vs_static_prim(origin, dir, best_t, p_idx);
                if h.hit && (!best_hit || h.t < best_t) {
                    best_hit = true;
                    updated = true;
                    best_t = h.t;
                    best_n = h.normal;
                    best_body_id = static_proxies[p_idx].body_id;
                    best_proxy = p_idx;
                }
            }
        } else {
            let c_left = node_idx + 1u;
            let c_right = node_idx + payload;
            var tl = -1.0;
            if c_left < params.static_node_count {
                let llo = vec3<f32>(static_nodes[c_left].min_x, static_nodes[c_left].min_y, static_nodes[c_left].min_z);
                let lhi = vec3<f32>(static_nodes[c_left].max_x, static_nodes[c_left].max_y, static_nodes[c_left].max_z);
                tl = ray_aabb_entry(origin, dir, llo, lhi, best_t);
            }
            var tr = -1.0;
            if c_right < params.static_node_count {
                let rlo = vec3<f32>(static_nodes[c_right].min_x, static_nodes[c_right].min_y, static_nodes[c_right].min_z);
                let rhi = vec3<f32>(static_nodes[c_right].max_x, static_nodes[c_right].max_y, static_nodes[c_right].max_z);
                tr = ray_aabb_entry(origin, dir, rlo, rhi, best_t);
            }
            if tl >= 0.0 && tr >= 0.0 {
                if sp + 2u <= STACK_MAX {
                    if tl <= tr {
                        stack_node[sp] = c_right; stack_t[sp] = tr; sp = sp + 1u;
                        stack_node[sp] = c_left; stack_t[sp] = tl; sp = sp + 1u;
                    } else {
                        stack_node[sp] = c_left; stack_t[sp] = tl; sp = sp + 1u;
                        stack_node[sp] = c_right; stack_t[sp] = tr; sp = sp + 1u;
                    }
                }
            } else if tl >= 0.0 && sp + 1u <= STACK_MAX {
                stack_node[sp] = c_left; stack_t[sp] = tl; sp = sp + 1u;
            } else if tr >= 0.0 && sp + 1u <= STACK_MAX {
                stack_node[sp] = c_right; stack_t[sp] = tr; sp = sp + 1u;
            }
        }
    }

    if updated {
        let frac = select(0.0, clamp(best_t / max_dist, 0.0, 1.0), max_dist > 0.0);
        hits[q_idx].normal_fraction = vec4<f32>(best_n, frac);
        hits[q_idx].hit_slot_source = vec4<u32>(1u, 1u, best_body_id, best_proxy);
    }
}
