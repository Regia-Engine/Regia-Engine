// SPDX-License-Identifier: MPL-2.0
// LBVH broadphase for the physics spike: Morton codes, Karras 2012 build, atomic refit, pair walk.
//
// 32-bit storage atomics only. No 64-bit atomics and no subgroups. One uniform and eight storage
// buffers, which is the WebGPU minimum for maxStorageBuffersPerShaderStage. The CPU tree in
// lbvh.rs uses the same range, split, and second-arriver rules.

const LEAF_BIT: i32 = 0x40000000;
const STACK_MAX: i32 = 128;

struct Params {
    n: u32,
    max_pairs: u32,
    count_index: u32,
    n_internal: u32,
    scene_min: vec4<f32>,
    scene_max: vec4<f32>,
    dt: vec4<f32>,
}

struct Body {
    center: vec4<f32>,
    extent: vec4<f32>,
    velocity: vec4<f32>,
}

struct AabbGpu {
    lo: vec4<f32>,
    hi: vec4<f32>,
}

struct Box3 {
    lo: vec3<f32>,
    hi: vec3<f32>,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> bodies: array<Body>;
@group(0) @binding(2) var<storage, read_write> pairs: array<vec2<u32>>;
@group(0) @binding(3) var<storage, read_write> counters: array<u32>;
@group(0) @binding(4) var<storage, read_write> nodes: array<i32>;
@group(0) @binding(5) var<storage, read_write> aabbs: array<AabbGpu>;
@group(0) @binding(6) var<storage, read_write> refit_counts: array<atomic<u32>>;
@group(0) @binding(7) var<storage, read_write> pair_out: array<vec2<u32>>;
@group(0) @binding(8) var<storage, read_write> pair_meta: array<atomic<u32>>;

fn quantize(p: f32, lo: f32, hi: f32) -> u32 {
    let span = max(hi - lo, 1e-6);
    let t = clamp((p - lo) / span, 0.0, 1.0);
    return min(u32(floor(t * 1023.0)), 1023u);
}

fn expand10(v: u32) -> u32 {
    var out = 0u;
    for (var bit = 0u; bit < 10u; bit = bit + 1u) {
        let piece = (v >> bit) & 1u;
        out = out | (piece << (bit * 3u));
    }
    return out;
}

fn morton3(p: vec3<f32>) -> u32 {
    let x = expand10(quantize(p.x, params.scene_min.x, params.scene_max.x));
    let y = expand10(quantize(p.y, params.scene_min.y, params.scene_max.y));
    let z = expand10(quantize(p.z, params.scene_min.z, params.scene_max.z));
    return x | (y << 1u) | (z << 2u);
}

fn overlap(a0: vec3<f32>, a1: vec3<f32>, b0: vec3<f32>, b1: vec3<f32>) -> bool {
    return a0.x <= b1.x && b0.x <= a1.x && a0.y <= b1.y && b0.y <= a1.y && a0.z <= b1.z && b0.z <= a1.z;
}

// Out of range is -1. Equal codes use the sorted index so the range stays unique.
fn delta(i: i32, j: i32) -> i32 {
    if j < 0 || u32(j) >= params.n {
        return -1;
    }
    let a = pairs[u32(i)].x;
    let b = pairs[u32(j)].x;
    if a == b {
        return 32 + i32(countLeadingZeros(u32(i) ^ u32(j)));
    }
    return i32(countLeadingZeros(a ^ b));
}

fn link_child(internal: i32, slot: i32, gamma: i32, leaf: bool) {
    let enc = select(gamma, LEAF_BIT | gamma, leaf);
    nodes[u32(internal) * 4u + u32(slot)] = enc;
    if leaf {
        nodes[params.n_internal * 4u + u32(gamma)] = internal;
    } else {
        nodes[u32(gamma) * 4u + 2u] = internal;
    }
}

fn box_of(enc: i32) -> Box3 {
    let leaf = (enc & LEAF_BIT) != 0;
    let idx = u32(enc & 0x3fffffff);
    var base = params.n + idx;
    if leaf {
        base = pairs[idx].y;
    }
    let stored = aabbs[base];
    return Box3(stored.lo.xyz, stored.hi.xyz);
}

fn union_box(a: Box3, b: Box3) -> Box3 {
    return Box3(min(a.lo, b.lo), max(a.hi, b.hi));
}

@compute @workgroup_size(64)
fn morton(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x == 0u {
        counters[params.count_index] = params.n;
        atomicStore(&pair_meta[1], 0u);
    }
    if gid.x >= params.n {
        return;
    }
    let body = bodies[gid.x];
    let dt = params.dt.x;
    // center = center + velocity * dt, one axis at a time, x then y then z.
    let center = vec3<f32>(
        body.center.x + body.velocity.x * dt,
        body.center.y + body.velocity.y * dt,
        body.center.z + body.velocity.z * dt,
    );
    var lo = vec3<f32>(0.0);
    var hi = vec3<f32>(0.0);
    if body.center.w < 0.5 {
        let r = body.extent.x;
        lo = center - vec3<f32>(r, r, r);
        hi = center + vec3<f32>(r, r, r);
    } else {
        lo = center - body.extent.xyz;
        hi = center + body.extent.xyz;
    }
    aabbs[gid.x].lo = vec4<f32>(lo, 0.0);
    aabbs[gid.x].hi = vec4<f32>(hi, 0.0);
    pairs[gid.x] = vec2<u32>(morton3(center), gid.x);
}

@compute @workgroup_size(64)
fn clear_nodes(@builtin(global_invocation_id) gid: vec3<u32>) {
    var count = 0u;
    if params.n >= 1u {
        count = 5u * params.n - 3u;
    }
    if gid.x >= count {
        return;
    }
    nodes[gid.x] = -1;
}

@compute @workgroup_size(64)
fn build(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= params.n_internal {
        return;
    }
    let i = i32(gid.x);
    let d = select(-1i, 1i, delta(i, i + 1i) >= delta(i, i - 1i));
    let delta_min = delta(i, i - d);
    var l_max = 2i;
    var guard = 0i;
    loop {
        if delta(i, i + l_max * d) <= delta_min || l_max > i32(params.n) {
            break;
        }
        l_max = l_max * 2i;
        guard = guard + 1i;
        if guard > 32i {
            break;
        }
    }
    var len = 0i;
    var step = l_max / 2i;
    loop {
        if step < 1i {
            break;
        }
        if delta(i, i + (len + step) * d) > delta_min {
            len = len + step;
        }
        step = step / 2i;
    }
    let j = i + len * d;
    let delta_node = delta(i, j);
    var s = 0i;
    var t = len;
    loop {
        t = (t + 1i) >> 1u;
        if delta(i, i + (s + t) * d) > delta_node {
            s = s + t;
        }
        if t <= 1i {
            break;
        }
    }
    let gamma = i + s * d + min(d, 0i);
    let lo = min(i, j);
    let hi = max(i, j);
    link_child(i, 0i, gamma, gamma == lo);
    link_child(i, 1i, gamma + 1i, gamma + 1i == hi);
}

@compute @workgroup_size(64)
fn find_root(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= params.n_internal {
        return;
    }
    if nodes[gid.x * 4u + 2u] < 0 {
        nodes[params.n_internal * 4u + params.n] = i32(gid.x);
    }
}

@compute @workgroup_size(64)
fn clear_refit(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= params.n_internal {
        return;
    }
    atomicStore(&refit_counts[gid.x], 0u);
}

fn child_fitted(enc: i32) -> bool {
    let leaf = (enc & LEAF_BIT) != 0;
    if leaf {
        return true;
    }
    return atomicLoad(&refit_counts[u32(enc)]) != 0u;
}

// One tree level. A parent reads a child's box only on a later dispatch, after the
// pass barrier publishes the write. A same-dispatch atomic does not order that box.
@compute @workgroup_size(64)
fn refit(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= params.n_internal {
        return;
    }
    if atomicLoad(&refit_counts[gid.x]) != 0u {
        return;
    }
    let left = nodes[gid.x * 4u];
    let right = nodes[gid.x * 4u + 1u];
    if !child_fitted(left) || !child_fitted(right) {
        return;
    }
    let united = union_box(box_of(left), box_of(right));
    let at = params.n + gid.x;
    aabbs[at].lo = vec4<f32>(united.lo, 0.0);
    aabbs[at].hi = vec4<f32>(united.hi, 0.0);
    atomicStore(&refit_counts[gid.x], 1u);
}

@compute @workgroup_size(64)
fn clear_pairs(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x == 0u {
        atomicStore(&pair_meta[0], 0u);
    }
}

@compute @workgroup_size(64)
fn traverse(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x == 0u && params.n >= 2u {
        let root = nodes[params.n_internal * 4u + params.n];
        if root < 0 || atomicLoad(&refit_counts[u32(root)]) == 0u {
            atomicOr(&pair_meta[1], 4u);
        }
    }
    if gid.x >= params.n || params.n < 2u {
        return;
    }
    let self_body = pairs[gid.x].y;
    let self_box = aabbs[self_body];
    let slo = self_box.lo.xyz;
    let shi = self_box.hi.xyz;
    var stack: array<i32, 128>;
    var sp = 0i;
    stack[0u] = nodes[params.n_internal * 4u + params.n];
    sp = 1i;
    var steps = 0u;
    loop {
        if sp <= 0i {
            break;
        }
        steps = steps + 1u;
        if steps > params.n * 4u + 8u {
            atomicOr(&pair_meta[1], 1u);
            break;
        }
        sp = sp - 1i;
        let enc = stack[u32(sp)];
        let leaf = (enc & LEAF_BIT) != 0;
        if leaf {
            let slot = u32(enc & 0x3fffffff);
            let other = pairs[slot].y;
            if other > self_body {
                let other_box = aabbs[other];
                if overlap(slo, shi, other_box.lo.xyz, other_box.hi.xyz) {
                    let out_i = atomicAdd(&pair_meta[0], 1u);
                    if out_i < params.max_pairs {
                        pair_out[out_i] = vec2<u32>(self_body, other);
                    } else {
                        atomicOr(&pair_meta[1], 2u);
                    }
                }
            }
        } else {
            let node_box = aabbs[params.n + u32(enc)];
            if overlap(slo, shi, node_box.lo.xyz, node_box.hi.xyz) {
                if sp + 2i > STACK_MAX {
                    atomicOr(&pair_meta[1], 1u);
                } else {
                    stack[u32(sp)] = nodes[u32(enc) * 4u];
                    sp = sp + 1i;
                    stack[u32(sp)] = nodes[u32(enc) * 4u + 1u];
                    sp = sp + 1i;
                }
            }
        }
    }
}
