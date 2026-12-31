// SPDX-License-Identifier: MPL-2.0
// Contact pair extraction for learned cloth (spec 55 section 11.5), one pair set per dispatch.
//
// `pairs_count` walks the broad-phase tree once per query (a vertex or an edge) in a fixed
// left-before-right order and counts the candidates that pass the exclusion table and the exact
// distance test. A serial prefix pass turns the counts into offsets; `pairs_write` repeats the walk
// and writes the kept pairs at those offsets, so the list order never depends on thread timing.
//
// Slots hold two words per query. After the count pass: kept candidates (at most
// MAX_PAIRS_PER_QUERY), then the candidates beyond that cap in the low 31 bits and the traversal
// depth overflow flag in bit 31. After the prefix pass: pair offset, then pairs to write.
//
// The pair buffer holds a header at index 0 (`x` = pair count) followed by the pairs.

struct PairParams {
    // query_count, prim_count, pair_capacity, mode (0 = vertex-triangle, 1 = edge-edge).
    counts: vec4<u32>,
    // target_base, flags, stats_slot, query_base.
    bases: vec4<u32>,
    // query box half extent, exact distance limit, unused, unused.
    radii: vec4<f32>,
};

struct LbvhNode {
    aabb_min: vec3<f32>,
    left: u32,
    aabb_max: vec3<f32>,
    right: u32,
};

@group(0) @binding(0) var<uniform> params: PairParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> aux: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> cloth_edges: array<vec4<u32>>;
@group(0) @binding(4) var<storage, read> prims: array<vec4<u32>>;
@group(0) @binding(5) var<storage, read> nodes: array<LbvhNode>;
@group(0) @binding(6) var<storage, read> two_ring: array<u32>;
@group(0) @binding(7) var<storage, read_write> slots: array<u32>;
@group(0) @binding(8) var<storage, read_write> pairs: array<vec2<u32>>;

const LBVH_LEAF: u32 = 0xFFFFFFFFu;
// Tree levels the stackless walk can record; an internal node at this depth is not descended.
const TRAIL_LEVELS: u32 = 64u;
const MAX_PAIRS_PER_QUERY: u32 = 64u;
const MODE_EDGE_EDGE: u32 = 1u;
// Target points are cloth positions (otherwise auxiliary points from `target_base`).
const FLAG_TARGET_CLOTH: u32 = 1u;
// Query points are auxiliary points from `query_base` (otherwise cloth positions).
const FLAG_QUERY_AUX: u32 = 2u;
// Both sides are the cloth itself: apply the exclusion table and keep each edge pair once.
const FLAG_SELF: u32 = 4u;
// Squared lengths below this are treated as a point.
const DEGENERATE: f32 = 1e-12;
// Segments whose squared sine is below this are treated as parallel.
const PARALLEL: f32 = 1e-6;
const TINY: f32 = 1e-30;

fn query_point(i: u32) -> vec3<f32> {
    if ((params.bases.y & FLAG_QUERY_AUX) != 0u) {
        return aux[params.bases.w + i].xyz;
    }
    return positions[i].xyz;
}

fn target_point(i: u32) -> vec3<f32> {
    if ((params.bases.y & FLAG_TARGET_CLOTH) != 0u) {
        return positions[i].xyz;
    }
    return aux[params.bases.x + i].xyz;
}

// Whether vertices `a` and `b` are the same or listed as neighbors in the exclusion table. The
// table starts with one absolute row offset per vertex (plus an end offset); rows are sorted.
fn within_two_rings(a: u32, b: u32) -> bool {
    if (a == b) {
        return true;
    }
    var lo = two_ring[a];
    var hi = two_ring[a + 1u];
    for (var iter = 0u; iter < 32u; iter = iter + 1u) {
        if (lo >= hi) {
            break;
        }
        let mid = lo + ((hi - lo) >> 1u);
        let value = two_ring[mid];
        if (value == b) {
            return true;
        }
        if (value < b) {
            lo = mid + 1u;
        } else {
            hi = mid;
        }
    }
    return false;
}

// Squared distance from the origin to triangle (a, b, c): Voronoi region walk of Ericson,
// Real-Time Collision Detection, section 5.1.5, with the query point moved to the origin.
fn origin_triangle_distance_squared(a: vec3<f32>, b: vec3<f32>, c: vec3<f32>) -> f32 {
    let ab = b - a;
    let ac = c - a;
    let d1 = -dot(ab, a);
    let d2 = -dot(ac, a);
    if (d1 <= 0.0 && d2 <= 0.0) {
        return dot(a, a);
    }
    let d3 = -dot(ab, b);
    let d4 = -dot(ac, b);
    if (d3 >= 0.0 && d4 <= d3) {
        return dot(b, b);
    }
    let vc = d1 * d4 - d3 * d2;
    if (vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0) {
        let v = d1 / max(d1 - d3, TINY);
        let q = a + v * ab;
        return dot(q, q);
    }
    let d5 = -dot(ab, c);
    let d6 = -dot(ac, c);
    if (d6 >= 0.0 && d5 <= d6) {
        return dot(c, c);
    }
    let vb = d5 * d2 - d1 * d6;
    if (vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0) {
        let w = d2 / max(d2 - d6, TINY);
        let q = a + w * ac;
        return dot(q, q);
    }
    let va = d3 * d6 - d5 * d4;
    if (va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0) {
        let w = (d4 - d3) / max((d4 - d3) + (d5 - d6), TINY);
        let q = b + w * (c - b);
        return dot(q, q);
    }
    let denom = 1.0 / max(va + vb + vc, TINY);
    let q = a + ab * (vb * denom) + ac * (vc * denom);
    return dot(q, q);
}

// Squared distance between the segment from the origin to `d1` and the segment (p2, q2): Ericson,
// Real-Time Collision Detection, section 5.1.9.
fn segment_distance_squared(d1: vec3<f32>, p2: vec3<f32>, q2: vec3<f32>) -> f32 {
    let d2 = q2 - p2;
    let r = -p2;
    let a = dot(d1, d1);
    let e = dot(d2, d2);
    let f = dot(d2, r);
    var s = 0.0;
    var t = 0.0;
    if (a <= DEGENERATE && e <= DEGENERATE) {
        return dot(r, r);
    }
    if (a <= DEGENERATE) {
        t = clamp(f / e, 0.0, 1.0);
    } else {
        let c = dot(d1, r);
        if (e <= DEGENERATE) {
            s = clamp(-c / a, 0.0, 1.0);
        } else {
            let b = dot(d1, d2);
            let denom = a * e - b * b;
            if (denom > PARALLEL * a * e) {
                s = clamp((b * f - c * e) / denom, 0.0, 1.0);
            }
            t = (b * s + f) / e;
            if (t < 0.0) {
                t = 0.0;
                s = clamp(-c / a, 0.0, 1.0);
            } else if (t > 1.0) {
                t = 1.0;
                s = clamp((b - c) / a, 0.0, 1.0);
            }
        }
    }
    let delta = s * d1 - (p2 + t * d2);
    return dot(delta, delta);
}

// Whether primitive `prim_id` forms a pair with query `q`. A NaN distance fails the test.
fn accept_candidate(q: u32, prim_id: u32) -> bool {
    let prim = prims[prim_id];
    let is_self = (params.bases.y & FLAG_SELF) != 0u;
    let limit_squared = params.radii.y * params.radii.y;
    if (params.counts.w == MODE_EDGE_EDGE) {
        let edge = cloth_edges[q];
        if (is_self) {
            if (prim_id <= q) {
                return false;
            }
            if (within_two_rings(edge.x, prim.x) || within_two_rings(edge.x, prim.y)
                || within_two_rings(edge.y, prim.x) || within_two_rings(edge.y, prim.y)) {
                return false;
            }
        }
        let origin = positions[edge.x].xyz;
        let d1 = positions[edge.y].xyz - origin;
        let p2 = target_point(prim.x) - origin;
        let q2 = target_point(prim.y) - origin;
        return segment_distance_squared(d1, p2, q2) <= limit_squared;
    }
    if (is_self) {
        if (within_two_rings(q, prim.x) || within_two_rings(q, prim.y) || within_two_rings(q, prim.z)) {
            return false;
        }
    }
    let p = query_point(q);
    let a = target_point(prim.x) - p;
    let b = target_point(prim.y) - p;
    let c = target_point(prim.z) - p;
    return origin_triangle_distance_squared(a, b, c) <= limit_squared;
}

// Bit `level` of the walk's path from the root: 0 = left child, 1 = right child.
fn trail_bit(trail_lo: u32, trail_hi: u32, level: u32) -> u32 {
    if (level < 32u) {
        return (trail_lo >> level) & 1u;
    }
    return (trail_hi >> (level - 32u)) & 1u;
}

// Walks the tree for query `q` in depth-first order, left child first. Returns (accepted
// candidates, depth overflow flag). In write mode the first `limit` accepted candidates are stored
// from pair index `base` and the walk stops there.
fn traverse(q: u32, writing: bool, base: u32, limit: u32) -> vec2<u32> {
    let prim_count = params.counts.y;
    if (prim_count == 0u) {
        return vec2<u32>(0u, 0u);
    }
    var query_min: vec3<f32>;
    var query_max: vec3<f32>;
    if (params.counts.w == MODE_EDGE_EDGE) {
        let edge = cloth_edges[q];
        let p0 = positions[edge.x].xyz;
        let p1 = positions[edge.y].xyz;
        query_min = min(p0, p1);
        query_max = max(p0, p1);
    } else {
        query_min = query_point(q);
        query_max = query_min;
    }
    query_min = query_min - vec3<f32>(params.radii.x);
    query_max = query_max + vec3<f32>(params.radii.x);

    var accepted = 0u;
    var overflow = 0u;
    // Stackless walk: function-local arrays are not allowed in these modules, so the path from the
    // root to the current node is kept as one bit per level (0 = left child, 1 = right child) and
    // backing up re-descends from the root along those bits. Bits at `level` and deeper are zero.
    var trail_lo = 0u;
    var trail_hi = 0u;
    var level = 0u;
    var node_index = 0u;
    let max_iters = 2u * prim_count + 1u;
    for (var iter = 0u; iter < max_iters; iter = iter + 1u) {
        let node = nodes[node_index];
        var descend = false;
        if (!(any(node.aabb_min > query_max) || any(node.aabb_max < query_min))) {
            if (node.right == LBVH_LEAF) {
                if (accept_candidate(q, node.left)) {
                    if (writing && accepted < limit) {
                        pairs[1u + base + accepted] = vec2<u32>(q, node.left);
                    }
                    accepted = accepted + 1u;
                    if (writing && accepted >= limit) {
                        break;
                    }
                }
            } else if (level >= TRAIL_LEVELS) {
                overflow = 1u;
            } else {
                descend = true;
            }
        }
        if (descend) {
            node_index = node.left;
            level = level + 1u;
            continue;
        }
        // This subtree is done. Find the deepest level at which the walk went left; its right
        // sibling is next. When there is none, the whole tree has been walked.
        var turn = level;
        for (var k = 0u; k < TRAIL_LEVELS; k = k + 1u) {
            if (turn == 0u || trail_bit(trail_lo, trail_hi, turn - 1u) == 0u) {
                break;
            }
            turn = turn - 1u;
        }
        if (turn == 0u) {
            break;
        }
        turn = turn - 1u;
        if (turn < 32u) {
            trail_lo = (trail_lo & ((1u << turn) - 1u)) | (1u << turn);
            trail_hi = 0u;
        } else {
            let bit = turn - 32u;
            trail_hi = (trail_hi & ((1u << bit) - 1u)) | (1u << bit);
        }
        node_index = 0u;
        for (var k = 0u; k <= turn; k = k + 1u) {
            if (trail_bit(trail_lo, trail_hi, k) == 0u) {
                node_index = nodes[node_index].left;
            } else {
                node_index = nodes[node_index].right;
            }
        }
        level = turn + 1u;
    }
    return vec2<u32>(accepted, overflow);
}

@compute @workgroup_size(64, 1, 1)
fn pairs_count(@builtin(global_invocation_id) gid: vec3<u32>) {
    let q = gid.x;
    if (q >= params.counts.x) {
        return;
    }
    let found = traverse(q, false, 0u, 0u);
    let kept = min(found.x, MAX_PAIRS_PER_QUERY);
    slots[2u * q] = kept;
    slots[2u * q + 1u] = min(found.x - kept, 0x7FFFFFFFu) | (found.y << 31u);
}

@compute @workgroup_size(64, 1, 1)
fn pairs_write(@builtin(global_invocation_id) gid: vec3<u32>) {
    let q = gid.x;
    if (q >= params.counts.x) {
        return;
    }
    let kept = slots[2u * q + 1u];
    if (kept == 0u) {
        return;
    }
    traverse(q, true, slots[2u * q], kept);
}
