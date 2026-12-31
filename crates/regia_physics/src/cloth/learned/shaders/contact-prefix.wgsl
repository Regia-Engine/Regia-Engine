// SPDX-License-Identifier: MPL-2.0
// Contact pair offsets for learned cloth (spec 55 section 11.5).
//
// `prefix_main` runs as one invocation between the count and write passes of a pair set. It turns
// the per-query counts into exclusive offsets, cuts the list at the pair capacity (queries are
// served in index order, so the pairs that do not fit are always the tail), writes the pair count
// to the pair buffer header and the stats, and adds what was dropped to the stats.
//
// Stats words: 0..4 pair counts of the five sets, 5 dropped pairs, 6 traversal stack overflows.

struct PairParams {
    // query_count, prim_count, pair_capacity, mode.
    counts: vec4<u32>,
    // target_base, flags, stats_slot, query_base.
    bases: vec4<u32>,
    radii: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: PairParams;
@group(0) @binding(1) var<storage, read_write> slots: array<u32>;
@group(0) @binding(2) var<storage, read_write> pairs: array<vec2<u32>>;
@group(0) @binding(3) var<storage, read_write> stats: array<u32>;

const STATS_WORDS: u32 = 8u;
const STATS_DROPPED: u32 = 5u;
const STATS_STACK_OVERFLOWS: u32 = 6u;

@compute @workgroup_size(64, 1, 1)
fn stats_clear(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x < STATS_WORDS) {
        stats[gid.x] = 0u;
    }
}

@compute @workgroup_size(64, 1, 1)
fn prefix_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x != 0u) {
        return;
    }
    let capacity = params.counts.z;
    var cursor = 0u;
    var dropped = 0u;
    var overflows = 0u;
    for (var q = 0u; q < params.counts.x; q = q + 1u) {
        let kept = slots[2u * q];
        let word = slots[2u * q + 1u];
        dropped = dropped + (word & 0x7FFFFFFFu);
        overflows = overflows + (word >> 31u);
        let kept_final = min(kept, capacity - cursor);
        dropped = dropped + (kept - kept_final);
        slots[2u * q] = cursor;
        slots[2u * q + 1u] = kept_final;
        cursor = cursor + kept_final;
    }
    pairs[0] = vec2<u32>(cursor, 0u);
    stats[params.bases.z] = cursor;
    stats[STATS_DROPPED] = stats[STATS_DROPPED] + dropped;
    stats[STATS_STACK_OVERFLOWS] = stats[STATS_STACK_OVERFLOWS] + overflows;
}
