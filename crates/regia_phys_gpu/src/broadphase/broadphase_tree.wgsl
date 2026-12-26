// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics broadphase stages 2 and 3: Karras 2012 binary radix tree build and
// level-by-level AABB refit with compacted single-workgroup tail refit
// (spec 146 § 4 item 2, ADR-15690, ADR-15829).
//
// Baseline WebGPU limits only: f32/u32/i32, 32-bit storage atomics, 1 uniform + 6 storage buffers,
// workgroup size 64.

const LEAF_BIT: i32 = 0x40000000;

struct BroadphaseParams {
    n: u32,
    max_pairs: u32,
    count_index: u32,
    n_internal: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    refit_par_rounds: u32,
    refit_end_round: u32,
    scene_min: vec4<f32>,
    scene_max: vec4<f32>,
}

struct AabbGpu {
    lo: vec4<f32>,
    hi: vec4<f32>,
}

struct Box3 {
    lo: vec3<f32>,
    hi: vec3<f32>,
}

struct RefitPassParams {
    round: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var<uniform> params: BroadphaseParams;
@group(0) @binding(1) var<storage, read> morton_pairs: array<vec2<u32>>;
@group(0) @binding(2) var<storage, read_write> nodes: array<i32>;
@group(0) @binding(3) var<storage, read> leaf_aabbs: array<AabbGpu>;
@group(0) @binding(4) var<storage, read_write> internal_aabbs: array<AabbGpu>;
@group(0) @binding(5) var<storage, read_write> refit_ready: array<atomic<u32>>;
@group(0) @binding(6) var<storage, read_write> unfitted_nodes: array<atomic<u32>>;
@group(1) @binding(0) var<uniform> refit_pass: RefitPassParams;

var<workgroup> wg_root_ready: u32;
var<workgroup> wg_tail_root: i32;
var<workgroup> wg_tail_count: u32;
var<workgroup> wg_hit_count: atomic<u32>;
var<workgroup> wg_base_out: u32;

// Out of range is -1. Equal Morton codes use `32 + clz(i ^ j)` so ranges stay unique.
fn delta(i: i32, j: i32) -> i32 {
    if j < 0 || u32(j) >= params.n {
        return -1;
    }
    let a = morton_pairs[u32(i)].x;
    let b = morton_pairs[u32(j)].x;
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

fn child_fitted(enc: i32, current_round: u32) -> bool {
    if (enc & LEAF_BIT) != 0 {
        return true;
    }
    let ready_round = atomicLoad(&refit_ready[u32(enc)]);
    return ready_round != 0u && ready_round < current_round;
}

fn box_of(enc: i32) -> Box3 {
    let idx = u32(enc & 0x3fffffff);
    if (enc & LEAF_BIT) != 0 {
        let body = morton_pairs[idx].y;
        let stored = leaf_aabbs[body];
        return Box3(stored.lo.xyz, stored.hi.xyz);
    }
    let stored = internal_aabbs[idx];
    return Box3(stored.lo.xyz, stored.hi.xyz);
}

fn union_box(a: Box3, b: Box3) -> Box3 {
    return Box3(min(a.lo, b.lo), max(a.hi, b.hi));
}

@compute @workgroup_size(64)
fn clear_nodes(@builtin(global_invocation_id) gid: vec3<u32>) {
    if params.n < 2u {
        return;
    }
    let count = 5u * params.n - 3u;
    if gid.x >= count {
        return;
    }
    nodes[gid.x] = -1i;
}

@compute @workgroup_size(64)
fn build_tree(@builtin(global_invocation_id) gid: vec3<u32>) {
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
    if nodes[gid.x * 4u + 2u] < 0i {
        nodes[params.n_internal * 4u + params.n] = i32(gid.x);
    }
}

@compute @workgroup_size(64)
fn clear_refit(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x == 0u {
        atomicStore(&unfitted_nodes[0], 0u);
    }
    if gid.x >= params.n_internal {
        return;
    }
    atomicStore(&refit_ready[gid.x], 0u);
}

// One tree level per dispatch for wide lower levels. Each node stamps `refit_ready[gid.x]` with
// `refit_pass.round` (1-based). A parent checks `0 < ready_round < current_round`, so it never
// reads a child AABB written in the same dispatch before the compute pass barrier publishes it.
@compute @workgroup_size(64)
fn refit_level(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= params.n_internal {
        return;
    }
    let root = nodes[params.n_internal * 4u + params.n];
    if root >= 0i && atomicLoad(&refit_ready[u32(root)]) != 0u {
        return;
    }
    if atomicLoad(&refit_ready[gid.x]) != 0u {
        return;
    }
    let current_round = refit_pass.round;
    let left = nodes[gid.x * 4u];
    let right = nodes[gid.x * 4u + 1u];
    if !child_fitted(left, current_round) || !child_fitted(right, current_round) {
        return;
    }
    let united = union_box(box_of(left), box_of(right));
    internal_aabbs[gid.x].lo = vec4<f32>(united.lo, 0.0);
    internal_aabbs[gid.x].hi = vec4<f32>(united.hi, 0.0);
    atomicStore(&refit_ready[gid.x], current_round);
}

// Compact remaining unfitted internal nodes after the parallel lower-level rounds into
// `unfitted_nodes[1..=count]` with workgroup-level atomic batching.
@compute @workgroup_size(64)
fn refit_collect_unfitted(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    if params.n_internal == 0u {
        return;
    }
    if lid.x == 0u {
        let r = nodes[params.n_internal * 4u + params.n];
        var skip = 1u;
        if r >= 0i && atomicLoad(&refit_ready[u32(r)]) == 0u {
            skip = 0u;
        }
        wg_root_ready = skip;
    }
    if workgroupUniformLoad(&wg_root_ready) != 0u {
        return;
    }

    if lid.x == 0u {
        atomicStore(&wg_hit_count, 0u);
    }
    workgroupBarrier();

    var is_unfitted = false;
    var local_off = 0u;
    if gid.x < params.n_internal && atomicLoad(&refit_ready[gid.x]) == 0u {
        is_unfitted = true;
        local_off = atomicAdd(&wg_hit_count, 1u);
    }
    workgroupBarrier();

    if lid.x == 0u {
        let total = atomicLoad(&wg_hit_count);
        if total > 0u {
            wg_base_out = atomicAdd(&unfitted_nodes[0], total);
        }
    }
    workgroupBarrier();

    if is_unfitted {
        atomicStore(&unfitted_nodes[1u + wg_base_out + local_off], gid.x);
    }
}

// Single-workgroup `(1, 1, 1)` tail refit over rounds `(refit_par_rounds + 1)..=refit_end_round`.
// Uses `storageBarrier()` between levels so writes are visible across all 256 invocations in the
// workgroup without inter-dispatch barriers, exiting as soon as the root is fitted.
@compute @workgroup_size(256)
fn refit_tail_levels(@builtin(local_invocation_id) lid: vec3<u32>) {
    // Two tests, not one `||`: its short circuit goes through a local HLSL cannot prove uniform.
    if params.n_internal == 0u {
        return;
    }
    if params.refit_par_rounds >= params.refit_end_round {
        return;
    }
    if lid.x == 0u {
        wg_tail_root = nodes[params.n_internal * 4u + params.n];
        if params.refit_par_rounds == 0u {
            wg_tail_count = params.n_internal;
        } else {
            wg_tail_count = atomicLoad(&unfitted_nodes[0]);
        }
    }
    let root = workgroupUniformLoad(&wg_tail_root);
    let count = workgroupUniformLoad(&wg_tail_count);
    // An empty tree leaves through the loop's first exit, not a `return`: HLSL rejects a `return`
    // it cannot prove uniform ahead of a workgroup barrier.
    let idle = root < 0i || count == 0u;
    let root_u = u32(max(root, 0i));
    let use_list = params.refit_par_rounds != 0u;

    for (var round = params.refit_par_rounds + 1u; round <= params.refit_end_round; round = round + 1u) {
        if lid.x == 0u {
            wg_root_ready = select(atomicLoad(&refit_ready[root_u]), 1u, idle);
        }
        if workgroupUniformLoad(&wg_root_ready) != 0u {
            break;
        }
        for (var k = lid.x; k < count; k = k + 256u) {
            var idx = k;
            if use_list {
                idx = atomicLoad(&unfitted_nodes[1u + k]);
            }
            if atomicLoad(&refit_ready[idx]) == 0u {
                let left = nodes[idx * 4u];
                let right = nodes[idx * 4u + 1u];
                if child_fitted(left, round) && child_fitted(right, round) {
                    let united = union_box(box_of(left), box_of(right));
                    internal_aabbs[idx].lo = vec4<f32>(united.lo, 0.0);
                    internal_aabbs[idx].hi = vec4<f32>(united.hi, 0.0);
                    atomicStore(&refit_ready[idx], round);
                }
            }
        }
        storageBarrier();
    }
}
