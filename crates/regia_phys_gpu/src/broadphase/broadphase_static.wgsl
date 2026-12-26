// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics broadphase stage 4b: dynamic-static BVH traversal against the uploaded
// static BVH node/proxy buffers (spec 146 § 3, § 4 item 2; ADR-15690).
//
// Baseline WebGPU limits only: f32/u32, 32-bit atomics, 1 uniform + 5 storage buffers,
// workgroup size 64, fixed 128-entry traversal stack.

const STACK_MAX: u32 = 128u;
const FLAG_STACK_OVERFLOW: u32 = 1u;
const FLAG_PAIR_OVERFLOW: u32 = 2u;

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

@group(0) @binding(0) var<uniform> params: BroadphaseParams;
@group(0) @binding(1) var<storage, read> leaf_aabbs: array<AabbGpu>;
@group(0) @binding(2) var<storage, read> static_nodes: array<StaticBvhNode>;
@group(0) @binding(3) var<storage, read> static_proxies: array<StaticProxy>;
@group(0) @binding(4) var<storage, read_write> static_pair_out: array<vec2<u32>>;
@group(0) @binding(5) var<storage, read_write> pair_meta: array<atomic<u32>>;

fn overlap(a0: vec3<f32>, a1: vec3<f32>, b0: vec3<f32>, b1: vec3<f32>) -> bool {
    return a0.x <= b1.x && b0.x <= a1.x && a0.y <= b1.y && b0.y <= a1.y && a0.z <= b1.z && b0.z <= a1.z;
}

@compute @workgroup_size(64)
fn traverse_static(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= params.n || params.static_node_count == 0u {
        return;
    }
    let body_slot = gid.x;
    let body_box = leaf_aabbs[body_slot];
    let slo = body_box.lo.xyz;
    let shi = body_box.hi.xyz;

    var stack: array<u32, 128>;
    var sp: u32 = 1u;
    stack[0u] = 0u;
    var steps: u32 = 0u;
    let max_steps: u32 = params.static_node_count * 2u + 8u;

    var batch: array<u32, 8>;
    var b_count: u32 = 0u;

    loop {
        if sp == 0u {
            break;
        }
        steps = steps + 1u;
        if steps > max_steps {
            atomicOr(&pair_meta[1], FLAG_STACK_OVERFLOW);
            break;
        }
        sp = sp - 1u;
        let node_idx = stack[sp];
        if node_idx >= params.static_node_count {
            atomicOr(&pair_meta[1], FLAG_STACK_OVERFLOW);
            break;
        }
        let node = static_nodes[node_idx];
        let nlo = vec3<f32>(node.min_x, node.min_y, node.min_z);
        let nhi = vec3<f32>(node.max_x, node.max_y, node.max_z);
        if !overlap(slo, shi, nlo, nhi) {
            continue;
        }
        let tag = node.packed & 3u;
        let payload = node.packed >> 2u;
        if tag == 3u {
            let start = node.proxy_offset;
            for (var k = 0u; k < payload; k = k + 1u) {
                let proxy_idx = start + k;
                let proxy = static_proxies[proxy_idx];
                let plo = vec3<f32>(proxy.min_x, proxy.min_y, proxy.min_z);
                let phi = vec3<f32>(proxy.max_x, proxy.max_y, proxy.max_z);
                if overlap(slo, shi, plo, phi) {
                    batch[b_count] = proxy_idx;
                    b_count = b_count + 1u;
                    if b_count == 8u {
                        let base = atomicAdd(&pair_meta[2], 8u);
                        if base + 8u > params.max_static_pairs {
                            atomicOr(&pair_meta[1], FLAG_PAIR_OVERFLOW);
                        }
                        for (var j = 0u; j < 8u; j = j + 1u) {
                            let out_i = base + j;
                            if out_i < params.max_static_pairs {
                                static_pair_out[out_i] = vec2<u32>(body_slot, batch[j]);
                            }
                        }
                        b_count = 0u;
                    }
                }
            }
        } else {
            if sp + 2u > STACK_MAX {
                atomicOr(&pair_meta[1], FLAG_STACK_OVERFLOW);
            } else {
                stack[sp] = node_idx + payload;
                sp = sp + 1u;
                stack[sp] = node_idx + 1u;
                sp = sp + 1u;
            }
        }
    }

    if b_count > 0u {
        let base = atomicAdd(&pair_meta[2], b_count);
        if base + b_count > params.max_static_pairs {
            atomicOr(&pair_meta[1], FLAG_PAIR_OVERFLOW);
        }
        for (var j = 0u; j < b_count; j = j + 1u) {
            let out_i = base + j;
            if out_i < params.max_static_pairs {
                static_pair_out[out_i] = vec2<u32>(body_slot, batch[j]);
            }
        }
    }
}
