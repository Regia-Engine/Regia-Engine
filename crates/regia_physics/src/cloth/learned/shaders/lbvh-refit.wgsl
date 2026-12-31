// SPDX-License-Identifier: MPL-2.0
// Bottom-up refit of the binary radix tree (spec 55 § 11.5, ADR-17444).
//
// A relaxed arrival counter cannot publish a box in another buffer. Each bound instead travels
// through the very atomic word that signals its arrival. The six reductions need no mutual ordering.

struct LbvhParams {
    counts: vec4<u32>,
    bases: vec4<u32>,
    bounds_params: vec4<f32>,
};

// Same layout as LbvhNode in the tree and traversal passes: min.xyz, left, max.xyz, right.
struct RefitNode {
    words: array<atomic<u32>, 8>,
};

@group(0) @binding(0) var<uniform> params: LbvhParams;
@group(0) @binding(1) var<storage, read> keys: array<vec2<u32>>;
@group(0) @binding(2) var<storage, read> prim_aabbs: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> parents: array<u32>;
@group(0) @binding(4) var<storage, read_write> nodes: array<RefitNode>;

const LBVH_LEAF: u32 = 0xFFFFFFFFu;
// The bounds pass replaces non-finite boxes, so this pattern cannot be a coordinate.
const EMPTY_BOUND: u32 = 0xFFFFFFFFu;
const MAX_DEPTH: u32 = 64u;

@compute @workgroup_size(64, 1, 1)
fn refit_clear(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    let internal = params.counts.y;
    let leaf = internal + i;
    let prim = keys[i].y;
    let lo = prim_aabbs[2u * prim].xyz;
    let hi = prim_aabbs[2u * prim + 1u].xyz;
    for (var axis = 0u; axis < 3u; axis++) {
        atomicStore(&nodes[leaf].words[axis], bitcast<u32>(lo[axis]));
        atomicStore(&nodes[leaf].words[4u + axis], bitcast<u32>(hi[axis]));
        if (i < internal) {
            atomicStore(&nodes[i].words[axis], EMPTY_BOUND);
            atomicStore(&nodes[i].words[4u + axis], EMPTY_BOUND);
        }
    }
    atomicStore(&nodes[leaf].words[3u], prim);
    atomicStore(&nodes[leaf].words[7u], LBVH_LEAF);
}

// One invocation per leaf and extremum. No invocation reads a sibling's node.
@compute @workgroup_size(64, 1, 1)
fn refit_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x / 6u;
    if (i >= params.counts.x) {
        return;
    }
    let component = gid.x % 6u;
    let upper = component >= 3u;
    let word = select(component, component + 1u, upper);
    let leaf = params.counts.y + i;
    var bits = atomicLoad(&nodes[leaf].words[word]);
    var node = parents[leaf];
    for (var depth = 0u; depth < MAX_DEPTH && node != LBVH_LEAF; depth++) {
        let other = atomicExchange(&nodes[node].words[word], bits);
        if (other == EMPTY_BOUND) {
            break;
        }
        // Only two children can arrive. The second owns the final store and carries the result up.
        let a = bitcast<f32>(bits);
        let b = bitcast<f32>(other);
        bits = bitcast<u32>(select(min(a, b), max(a, b), upper));
        atomicStore(&nodes[node].words[word], bits);
        node = parents[node];
    }
}
