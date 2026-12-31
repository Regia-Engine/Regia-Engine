// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics broadphase stage 4a: dynamic-dynamic / dynamic-kinematic LBVH pair traversal
// with closed AABB overlap, fixed 128-entry stack, and 32-bit atomicAdd pair emission
// (spec 146 § 4 item 2, ADR-15690).
//
// Baseline WebGPU limits only: f32/u32/i32, 32-bit atomics, 1 uniform + 7 storage buffers,
// workgroup size 64.

const LEAF_BIT: i32 = 0x40000000;
const STACK_MAX: i32 = 128;
const FLAG_STACK_OVERFLOW: u32 = 1u;
const FLAG_PAIR_OVERFLOW: u32 = 2u;
const FLAG_REFIT_INCOMPLETE: u32 = 4u;

struct BroadphaseParams {
    n: u32,
    max_pairs: u32,
    count_index: u32,
    n_internal: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    _pad0: u32,
    _pad1: u32,
    scene_min: vec4<f32>,
    scene_max: vec4<f32>,
}

struct AabbGpu {
    lo: vec4<f32>,
    hi: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: BroadphaseParams;
@group(0) @binding(1) var<storage, read> morton_pairs: array<vec2<u32>>;
@group(0) @binding(2) var<storage, read> nodes: array<i32>;
@group(0) @binding(3) var<storage, read> leaf_aabbs: array<AabbGpu>;
@group(0) @binding(4) var<storage, read> internal_aabbs: array<AabbGpu>;
@group(0) @binding(5) var<storage, read> refit_ready: array<u32>;
@group(0) @binding(6) var<storage, read_write> pair_out: array<vec2<u32>>;
// pair_meta layout: [0] = dynamic pair count, [1] = flags, [2] = static pair count, [3] = root_ready
@group(0) @binding(7) var<storage, read_write> pair_meta: array<atomic<u32>>;

fn overlap(a0: vec3<f32>, a1: vec3<f32>, b0: vec3<f32>, b1: vec3<f32>) -> bool {
    return a0.x <= b1.x && b0.x <= a1.x && a0.y <= b1.y && b0.y <= a1.y && a0.z <= b1.z && b0.z <= a1.z;
}

@compute @workgroup_size(64)
fn clear_pairs(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x == 0u {
        atomicStore(&pair_meta[0], 0u);
        atomicStore(&pair_meta[1], 0u);
        atomicStore(&pair_meta[2], 0u);
        atomicStore(&pair_meta[3], select(0u, 1u, params.n < 2u));
    }
}

@compute @workgroup_size(64)
fn traverse_dynamic(@builtin(global_invocation_id) gid: vec3<u32>) {
    if params.n < 2u || gid.x >= params.n {
        return;
    }
    let root = nodes[params.n_internal * 4u + params.n];
    if root < 0i || refit_ready[u32(root)] == 0u {
        if gid.x == 0u {
            atomicOr(&pair_meta[1], FLAG_REFIT_INCOMPLETE);
            atomicStore(&pair_meta[3], 0u);
        }
        return;
    }
    if gid.x == 0u {
        atomicStore(&pair_meta[3], 1u);
    }

    let self_body = morton_pairs[gid.x].y;
    let self_box = leaf_aabbs[self_body];
    let slo = self_box.lo.xyz;
    let shi = self_box.hi.xyz;

    var stack: array<i32, 128>;
    var sp = 0i;
    stack[0u] = root;
    sp = 1i;
    var steps = 0u;
    let max_steps = params.n * 4u + 8u;

    // Per-thread local batch buffer cuts global atomicAdd contention on `pair_meta[0]` up to 8x.
    var batch: array<u32, 8>;
    var b_count = 0u;

    loop {
        if sp <= 0i {
            break;
        }
        steps = steps + 1u;
        if steps > max_steps {
            atomicOr(&pair_meta[1], FLAG_STACK_OVERFLOW);
            break;
        }
        sp = sp - 1i;
        let enc = stack[u32(sp)];
        if (enc & LEAF_BIT) != 0 {
            let slot = u32(enc & 0x3fffffff);
            let other = morton_pairs[slot].y;
            if other > self_body {
                let other_box = leaf_aabbs[other];
                if overlap(slo, shi, other_box.lo.xyz, other_box.hi.xyz) {
                    batch[b_count] = other;
                    b_count = b_count + 1u;
                    if b_count == 8u {
                        let base = atomicAdd(&pair_meta[0], 8u);
                        if base + 8u > params.max_pairs {
                            atomicOr(&pair_meta[1], FLAG_PAIR_OVERFLOW);
                        }
                        for (var k = 0u; k < 8u; k = k + 1u) {
                            let out_i = base + k;
                            if out_i < params.max_pairs {
                                pair_out[out_i] = vec2<u32>(self_body, batch[k]);
                            }
                        }
                        b_count = 0u;
                    }
                }
            }
        } else {
            let node_box = internal_aabbs[u32(enc)];
            if overlap(slo, shi, node_box.lo.xyz, node_box.hi.xyz) {
                if sp + 2i > STACK_MAX {
                    atomicOr(&pair_meta[1], FLAG_STACK_OVERFLOW);
                } else {
                    stack[u32(sp)] = nodes[u32(enc) * 4u];
                    sp = sp + 1i;
                    stack[u32(sp)] = nodes[u32(enc) * 4u + 1u];
                    sp = sp + 1i;
                }
            }
        }
    }

    if b_count > 0u {
        let base = atomicAdd(&pair_meta[0], b_count);
        if base + b_count > params.max_pairs {
            atomicOr(&pair_meta[1], FLAG_PAIR_OVERFLOW);
        }
        for (var k = 0u; k < b_count; k = k + 1u) {
            let out_i = base + k;
            if out_i < params.max_pairs {
                pair_out[out_i] = vec2<u32>(self_body, batch[k]);
            }
        }
    }
}
