// SPDX-License-Identifier: MPL-2.0
// Broad-phase tree, pass 3: one stable least-significant-digit radix pass over the Morton keys
// (spec 55 § 11.5). Six passes of five bits sort the 30-bit codes.
//
// Each invocation owns one block of 256 consecutive keys: it histograms the block, a single invocation
// turns the per-block histograms into global offsets (bucket by bucket, block by block), and each block
// then scatters its keys in input order. No atomics are involved, so the output order is the same on
// every run. Because the keys start in primitive order and every pass is stable, equal codes end up
// ordered by primitive index.
//
// The histogram and the running offsets of a block live in that block's own row of `block_hist`, which
// no other invocation touches; function-local arrays are not allowed in these modules.

struct LbvhParams {
    counts: vec4<u32>,
    bases: vec4<u32>,
    bounds_params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: LbvhParams;
@group(0) @binding(1) var<storage, read> keys_src: array<vec2<u32>>;
@group(0) @binding(2) var<storage, read_write> keys_dst: array<vec2<u32>>;
@group(0) @binding(3) var<storage, read_write> block_hist: array<u32>;

const SORT_BLOCK: u32 = 256u;
const SORT_BUCKETS: u32 = 32u;

@compute @workgroup_size(64, 1, 1)
fn sort_histogram(@builtin(global_invocation_id) gid: vec3<u32>) {
    let block = gid.x;
    if (block >= params.counts.z) {
        return;
    }
    let row = block * SORT_BUCKETS;
    for (var b = 0u; b < SORT_BUCKETS; b = b + 1u) {
        block_hist[row + b] = 0u;
    }
    let begin = block * SORT_BLOCK;
    let end = min(begin + SORT_BLOCK, params.counts.x);
    let shift = params.counts.w;
    for (var i = begin; i < end; i = i + 1u) {
        let digit = (keys_src[i].x >> shift) & (SORT_BUCKETS - 1u);
        block_hist[row + digit] = block_hist[row + digit] + 1u;
    }
}

// Exclusive scan in (bucket, block) order: afterwards block_hist[block * 32 + b] is the output index of
// the first key of bucket b in that block.
@compute @workgroup_size(64, 1, 1)
fn sort_prefix(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x != 0u) {
        return;
    }
    let blocks = params.counts.z;
    var running = 0u;
    for (var b = 0u; b < SORT_BUCKETS; b = b + 1u) {
        for (var block = 0u; block < blocks; block = block + 1u) {
            let slot = block * SORT_BUCKETS + b;
            let count = block_hist[slot];
            block_hist[slot] = running;
            running = running + count;
        }
    }
}

@compute @workgroup_size(64, 1, 1)
fn sort_scatter(@builtin(global_invocation_id) gid: vec3<u32>) {
    let block = gid.x;
    if (block >= params.counts.z) {
        return;
    }
    // The block's row of offsets advances in place; the next pass rebuilds it from scratch.
    let row = block * SORT_BUCKETS;
    let begin = block * SORT_BLOCK;
    let end = min(begin + SORT_BLOCK, params.counts.x);
    let shift = params.counts.w;
    for (var i = begin; i < end; i = i + 1u) {
        let key = keys_src[i];
        let digit = (key.x >> shift) & (SORT_BUCKETS - 1u);
        let slot = block_hist[row + digit];
        keys_dst[slot] = key;
        block_hist[row + digit] = slot + 1u;
    }
}
