// SPDX-License-Identifier: MPL-2.0
// Broad-phase tree, pass 4: binary radix tree over the sorted Morton keys, one invocation per internal
// node (Karras 2012, "Maximizing Parallelism in the Construction of BVHs, Octrees, and k-d Trees", § 3;
// spec 55 § 11.5).
//
// Internal nodes are 0..n-2 with the root at 0; the leaf of sorted position i is node n-1+i. Each node
// has exactly one parent, so the parent writes never collide.

struct LbvhParams {
    counts: vec4<u32>,
    bases: vec4<u32>,
    bounds_params: vec4<f32>,
};

struct LbvhNode {
    aabb_min: vec3<f32>,
    left: u32,
    aabb_max: vec3<f32>,
    right: u32,
};

@group(0) @binding(0) var<uniform> params: LbvhParams;
@group(0) @binding(1) var<storage, read> keys: array<vec2<u32>>;
@group(0) @binding(2) var<storage, read_write> nodes: array<LbvhNode>;
@group(0) @binding(3) var<storage, read_write> parents: array<u32>;

const LBVH_LEAF: u32 = 0xFFFFFFFFu;

// Length of the common prefix of sorted keys i and j, or -1 when j is out of range. Equal codes fall
// back to the sorted positions, which makes every key distinct.
fn common_prefix(i: i32, j: i32) -> i32 {
    if (j < 0 || j >= i32(params.counts.x)) {
        return -1;
    }
    let ki = keys[u32(i)].x;
    let kj = keys[u32(j)].x;
    if (ki == kj) {
        return 32 + i32(countLeadingZeros(u32(i) ^ u32(j)));
    }
    return i32(countLeadingZeros(ki ^ kj));
}

@compute @workgroup_size(64, 1, 1)
fn tree_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let internal = params.counts.y;
    if (gid.x >= internal) {
        return;
    }
    let i = i32(gid.x);
    var d = -1;
    if (common_prefix(i, i + 1) > common_prefix(i, i - 1)) {
        d = 1;
    }
    let delta_min = common_prefix(i, i - d);

    // Upper bound of the range length, then the exact length by binary search.
    var l_max = 2;
    for (var guard = 0u; guard < 32u; guard = guard + 1u) {
        if (common_prefix(i, i + l_max * d) <= delta_min) {
            break;
        }
        l_max = l_max * 2;
    }
    var l = 0;
    for (var t = l_max / 2; t >= 1; t = t / 2) {
        if (common_prefix(i, i + (l + t) * d) > delta_min) {
            l = l + t;
        }
    }
    let j = i + l * d;

    // Split position: the last key that shares more than the node prefix with key i.
    let delta_node = common_prefix(i, j);
    var s = 0;
    var t = l;
    for (var guard = 0u; guard < 32u; guard = guard + 1u) {
        t = (t + 1) / 2;
        if (common_prefix(i, i + (s + t) * d) > delta_node) {
            s = s + t;
        }
        if (t <= 1) {
            break;
        }
    }
    let gamma = i + s * d + min(d, 0);

    var left = u32(gamma);
    if (min(i, j) == gamma) {
        left = internal + u32(gamma);
    }
    var right = u32(gamma + 1);
    if (max(i, j) == gamma + 1) {
        right = internal + u32(gamma + 1);
    }
    nodes[gid.x].left = left;
    nodes[gid.x].right = right;
    parents[left] = gid.x;
    parents[right] = gid.x;
    if (gid.x == 0u) {
        parents[0u] = LBVH_LEAF;
    }
}
