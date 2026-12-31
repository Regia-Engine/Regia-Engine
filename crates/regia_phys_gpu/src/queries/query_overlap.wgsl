// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics batched AABB / sphere overlap query against dynamic/kinematic GPU bodies
// via Karras 2012 LBVH (`docs/specs/146-gpu-physics.md` § 6; ADR-15690, ADR-16922).
//
// Each query writes privately into its pre-allocated slice of `out_buf`:
//   - header `out_buf[2*q] = written_count`, `out_buf[2*q + 1] = truncated_flag`
//   - payload `out_buf[out_header_words + out_offset .. + max_hits] = gpu_slot`
// Baseline WebGPU limits: f32/u32/i32, 1 uniform + 8 storage buffers, workgroup size 64.

const LEAF_BIT: i32 = 0x40000000;
const STACK_MAX: i32 = 128;
const SHAPE_KIND_SPHERE: u32 = 0u;
const SHAPE_KIND_CAPSULE: u32 = 1u;
const SHAPE_KIND_BOX: u32 = 2u;
const SHAPE_KIND_CONVEX: u32 = 3u;
const VOLUME_AABB: u32 = 0u;
const EPS_SQ: f32 = 1.0e-12;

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

struct GpuOverlapQuery {
    min_or_center_kind: vec4<f32>,
    max_or_radius_mask: vec4<f32>,
    slice_meta: vec4<u32>,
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
@group(0) @binding(6) var<storage, read> overlaps: array<GpuOverlapQuery>;
@group(0) @binding(7) var<storage, read_write> out_buf: array<u32>;
@group(0) @binding(8) var<storage, read> refit_ready: array<u32>;

fn overlap_aabb(a0: vec3<f32>, a1: vec3<f32>, b0: vec3<f32>, b1: vec3<f32>) -> bool {
    return a0.x <= b1.x && b0.x <= a1.x && a0.y <= b1.y && b0.y <= a1.y && a0.z <= b1.z && b0.z <= a1.z;
}

fn cross3(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x);
}

fn normalize_or_zero(v: vec3<f32>) -> vec3<f32> {
    let l2 = dot(v, v);
    if l2 > 1.0e-20 { return v * (1.0 / sqrt(l2)); }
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

fn support_body(pos: vec3<f32>, q: vec4<f32>, kind: u32, shp: vec4<u32>, dir: vec3<f32>) -> vec3<f32> {
    let ld = quat_inv_rotate(q, dir);
    var local = vec3<f32>(0.0);
    if kind == SHAPE_KIND_SPHERE {
        let r = bitcast<f32>(shp.x);
        let c = vec3<f32>(bitcast<f32>(shp.y), bitcast<f32>(shp.z), bitcast<f32>(shp.w));
        local = c + normalize_or_zero(ld) * r;
    } else if kind == SHAPE_KIND_CAPSULE {
        let r = bitcast<f32>(shp.x);
        let hh = bitcast<f32>(shp.y);
        local = vec3<f32>(0.0, select(-hh, hh, ld.y >= 0.0), 0.0) + normalize_or_zero(ld) * r;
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
                if d > best_d { best_d = d; best = p; }
            }
            local = best;
        }
    }
    return pos + quat_rotate(q, local);
}

fn closest_on_triangle(a: vec3<f32>, b: vec3<f32>, c: vec3<f32>, p: vec3<f32>) -> SimplexOut {
    let z = vec3<f32>(0.0);
    let ab = b - a; let ac = c - a; let ap = p - a;
    let d1 = dot(ab, ap); let d2 = dot(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 { return SimplexOut(a, 1u, a, z, z, z); }
    let bp = p - b; let d3 = dot(ab, bp); let d4 = dot(ac, bp);
    if d3 >= 0.0 && d4 <= d3 { return SimplexOut(b, 1u, b, z, z, z); }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        return SimplexOut(a + ab * (d1 / (d1 - d3)), 2u, a, b, z, z);
    }
    let cp = p - c; let d5 = dot(ab, cp); let d6 = dot(ac, cp);
    if d6 >= 0.0 && d5 <= d6 { return SimplexOut(c, 1u, c, z, z, z); }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        return SimplexOut(a + ac * (d2 / (d2 - d6)), 2u, a, c, z, z);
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

fn closest_on_simplex_origin(w0: vec3<f32>, w1: vec3<f32>, w2: vec3<f32>, w3: vec3<f32>, len: u32) -> SimplexOut {
    let z = vec3<f32>(0.0);
    if len == 1u { return SimplexOut(w0, 1u, w0, z, z, z); }
    if len == 2u {
        let ab = w1 - w0;
        let denom = dot(ab, ab);
        if denom <= 1.0e-18 { return SimplexOut(w0, 1u, w0, z, z, z); }
        let t = dot(-w0, ab) / denom;
        if t <= 0.0 { return SimplexOut(w0, 1u, w0, z, z, z); }
        if t >= 1.0 { return SimplexOut(w1, 1u, w1, z, z, z); }
        return SimplexOut(w0 + ab * t, 2u, w0, w1, z, z);
    }
    if len == 3u { return closest_on_triangle(w0, w1, w2, z); }
    var best = SimplexOut(z, 4u, w0, w1, w2, w3);
    var best_d2 = 1.0e30;
    var outside = false;
    if point_outside_plane(z, w0, w1, w2, w3) {
        outside = true;
        let cand = closest_on_triangle(w0, w1, w2, z);
        let d2 = dot(cand.pt, cand.pt);
        if d2 < best_d2 { best_d2 = d2; best = cand; }
    }
    if point_outside_plane(z, w0, w2, w3, w1) {
        outside = true;
        let cand = closest_on_triangle(w0, w2, w3, z);
        let d2 = dot(cand.pt, cand.pt);
        if d2 < best_d2 { best_d2 = d2; best = cand; }
    }
    if point_outside_plane(z, w0, w3, w1, w2) {
        outside = true;
        let cand = closest_on_triangle(w0, w3, w1, z);
        let d2 = dot(cand.pt, cand.pt);
        if d2 < best_d2 { best_d2 = d2; best = cand; }
    }
    if point_outside_plane(z, w1, w3, w2, w0) {
        outside = true;
        let cand = closest_on_triangle(w1, w3, w2, z);
        let d2 = dot(cand.pt, cand.pt);
        if d2 < best_d2 { best_d2 = d2; best = cand; }
    }
    if !outside { return SimplexOut(z, 4u, w0, w1, w2, w3); }
    return best;
}

fn gjk_overlap(
    vol_kind: u32,
    q_center: vec3<f32>,
    q_half_or_rad: vec3<f32>,
    b_pos: vec3<f32>,
    b_ori: vec4<f32>,
    b_kind: u32,
    b_shp: vec4<u32>,
) -> bool {
    var w0 = vec3<f32>(0.0);
    var w1 = vec3<f32>(0.0);
    var w2 = vec3<f32>(0.0);
    var w3 = vec3<f32>(0.0);
    var w_len = 0u;
    var v = -(b_pos - q_center);
    if dot(v, v) <= EPS_SQ { return true; }

    for (var iter = 0u; iter < 64u; iter = iter + 1u) {
        let sb = support_body(b_pos, b_ori, b_kind, b_shp, v);
        var sa = q_center;
        let neg_v = -v;
        if vol_kind == VOLUME_AABB {
            sa = q_center + vec3<f32>(
                select(-q_half_or_rad.x, q_half_or_rad.x, neg_v.x >= 0.0),
                select(-q_half_or_rad.y, q_half_or_rad.y, neg_v.y >= 0.0),
                select(-q_half_or_rad.z, q_half_or_rad.z, neg_v.z >= 0.0),
            );
        } else {
            sa = q_center + normalize_or_zero(neg_v) * q_half_or_rad.x;
        }
        let p = sb - sa;
        if dot(v, p) < 0.0 { return false; }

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
        let s = closest_on_simplex_origin(w0, w1, w2, w3, w_len);
        w0 = s.w0; w1 = s.w1; w2 = s.w2; w3 = s.w3;
        w_len = s.len;
        v = -s.pt;
        if dot(v, v) <= EPS_SQ { return true; }
        if dup { return false; }
    }
    return false;
}

fn volume_overlaps_body(
    vol_kind: u32,
    q_lo: vec3<f32>,
    q_hi: vec3<f32>,
    q_center: vec3<f32>,
    q_half_or_rad: vec3<f32>,
    q_mask: u32,
    slot: u32,
) -> bool {
    let aabb_min_m = query_bodies[slot].aabb_min_mask;
    if (bitcast<u32>(aabb_min_m.w) & q_mask) == 0u {
        return false;
    }
    let aabb_max_t = query_bodies[slot].aabb_max_type;
    if !overlap_aabb(q_lo, q_hi, aabb_min_m.xyz, aabb_max_t.xyz) {
        return false;
    }
    let b_pos_k = query_bodies[slot].pos_kind;
    let b_pos = b_pos_k.xyz;
    let b_kind = bitcast<u32>(b_pos_k.w);
    let b_ori = query_bodies[slot].orientation;
    let b_shp = query_bodies[slot].shape;

    if vol_kind == VOLUME_AABB {
        if b_kind == SHAPE_KIND_SPHERE {
            let r = bitcast<f32>(b_shp.x);
            let lc = vec3<f32>(bitcast<f32>(b_shp.y), bitcast<f32>(b_shp.z), bitcast<f32>(b_shp.w));
            let sc = b_pos + quat_rotate(b_ori, lc);
            let cl = clamp(sc, q_lo, q_hi);
            let d = sc - cl;
            return dot(d, d) <= r * r;
        }
        return gjk_overlap(VOLUME_AABB, q_center, q_half_or_rad, b_pos, b_ori, b_kind, b_shp);
    }

    // Sphere volume
    let qr = q_half_or_rad.x;
    if b_kind == SHAPE_KIND_SPHERE {
        let br = bitcast<f32>(b_shp.x);
        let lc = vec3<f32>(bitcast<f32>(b_shp.y), bitcast<f32>(b_shp.z), bitcast<f32>(b_shp.w));
        let sc = b_pos + quat_rotate(b_ori, lc);
        let d = q_center - sc;
        let sum = qr + br;
        return dot(d, d) <= sum * sum;
    }
    if b_kind == SHAPE_KIND_BOX {
        let bh = vec3<f32>(bitcast<f32>(b_shp.x), bitcast<f32>(b_shp.y), bitcast<f32>(b_shp.z));
        let lc = quat_inv_rotate(b_ori, q_center - b_pos);
        let cl = clamp(lc, -bh, bh);
        let d = lc - cl;
        return dot(d, d) <= qr * qr;
    }
    if b_kind == SHAPE_KIND_CAPSULE {
        let br = bitcast<f32>(b_shp.x);
        let hh = bitcast<f32>(b_shp.y);
        let lc = quat_inv_rotate(b_ori, q_center - b_pos);
        let d = lc - vec3<f32>(0.0, clamp(lc.y, -hh, hh), 0.0);
        let sum = qr + br;
        return dot(d, d) <= sum * sum;
    }
    return gjk_overlap(1u, q_center, q_half_or_rad, b_pos, b_ori, b_kind, b_shp);
}

@compute @workgroup_size(64)
fn overlap_dynamic(@builtin(global_invocation_id) gid: vec3<u32>) {
    let q_idx = gid.x;
    if q_idx >= params.query_count {
        return;
    }
    let p0 = overlaps[q_idx].min_or_center_kind;
    let p1 = overlaps[q_idx].max_or_radius_mask;
    let slice_info = overlaps[q_idx].slice_meta;
    let vol_kind = bitcast<u32>(p0.w);
    let mask = bitcast<u32>(p1.w);
    let out_offset = slice_info.x;
    let max_hits = slice_info.y;

    var q_lo = p0.xyz;
    var q_hi = p1.xyz;
    var q_center = 0.5 * (q_lo + q_hi);
    var q_half_or_rad = 0.5 * (q_hi - q_lo);
    if vol_kind != VOLUME_AABB {
        let r = p1.x;
        q_center = p0.xyz;
        q_lo = q_center - vec3<f32>(r, r, r);
        q_hi = q_center + vec3<f32>(r, r, r);
        q_half_or_rad = vec3<f32>(r, r, r);
    }

    var written = 0u;
    var truncated = 0u;
    let base_out = params.out_header_words + out_offset;

    if params.body_count == 1u {
        if volume_overlaps_body(vol_kind, q_lo, q_hi, q_center, q_half_or_rad, mask, 0u) {
            if written < max_hits && base_out + written < params.out_total_words {
                out_buf[base_out + written] = 0u;
                written = written + 1u;
            } else {
                truncated = 1u;
            }
        }
    } else if params.body_count >= 2u {
        let root = nodes[params.n_internal * 4u + params.body_count];
        if root >= 0i && refit_ready[u32(root)] != 0u {
            var stack: array<i32, 128>;
            var sp = 1i;
            stack[0u] = root;
            loop {
                if sp <= 0i { break; }
                sp = sp - 1i;
                let enc = stack[u32(sp)];
                if (enc & LEAF_BIT) != 0 {
                    let slot = morton_pairs[u32(enc & 0x3fffffff)].y;
                    if volume_overlaps_body(vol_kind, q_lo, q_hi, q_center, q_half_or_rad, mask, slot) {
                        if written < max_hits && base_out + written < params.out_total_words {
                            out_buf[base_out + written] = slot;
                            written = written + 1u;
                        } else {
                            truncated = 1u;
                        }
                    }
                } else {
                    let lo = internal_aabbs[u32(enc)].lo.xyz;
                    let hi = internal_aabbs[u32(enc)].hi.xyz;
                    if overlap_aabb(q_lo, q_hi, lo, hi) && sp + 2i <= STACK_MAX {
                        stack[u32(sp)] = nodes[u32(enc) * 4u];
                        sp = sp + 1i;
                        stack[u32(sp)] = nodes[u32(enc) * 4u + 1u];
                        sp = sp + 1i;
                    }
                }
            }
        }
    }

    out_buf[2u * q_idx] = written;
    out_buf[2u * q_idx + 1u] = truncated;
}
