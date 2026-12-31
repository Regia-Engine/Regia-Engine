// SPDX-License-Identifier: MPL-2.0
// Broad-phase tree, pass 1: one inflated box per primitive and the scene bounds (spec 55 § 11.5).
//
// A primitive is three vertex indices (an edge repeats its second vertex), so one kernel serves the
// triangle and the edge trees. Scene bounds are reduced with atomicMin/atomicMax on an order-preserving
// integer image of each float, because core WGSL has no float atomics.

struct LbvhParams {
    counts: vec4<u32>,
    bases: vec4<u32>,
    bounds_params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: LbvhParams;
@group(0) @binding(1) var<storage, read> points: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> prims: array<vec4<u32>>;
@group(0) @binding(3) var<storage, read_write> prim_aabbs: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> scene_bounds: array<atomic<u32>>;

fn is_non_finite(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u;
}

// Maps a float to a u32 whose unsigned order is the float order.
fn ordered_bits(v: f32) -> u32 {
    let b = bitcast<u32>(v);
    if ((b & 0x80000000u) != 0u) {
        return ~b;
    }
    return b | 0x80000000u;
}

// Words 0..2 hold the running minimum and words 4..6 the running maximum.
@compute @workgroup_size(64, 1, 1)
fn bounds_reset(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= 4u) {
        return;
    }
    atomicStore(&scene_bounds[gid.x], 0xFFFFFFFFu);
    atomicStore(&scene_bounds[gid.x + 4u], 0u);
}

@compute @workgroup_size(64, 1, 1)
fn bounds_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = gid.x;
    if (p >= params.counts.x) {
        return;
    }
    let prim = prims[p];
    let base = params.bases.x;
    let a = points[base + prim.x].xyz;
    let b = points[base + prim.y].xyz;
    let c = points[base + prim.z].xyz;
    let inflate = vec3<f32>(params.bounds_params.x);
    var lo = min(a, min(b, c)) - inflate;
    var hi = max(a, max(b, c)) + inflate;
    // A non-finite primitive is parked at the origin so it cannot poison the scene bounds; the energy
    // passes report the non-finite position itself.
    let bad = is_non_finite(lo.x) || is_non_finite(lo.y) || is_non_finite(lo.z)
        || is_non_finite(hi.x) || is_non_finite(hi.y) || is_non_finite(hi.z);
    if (bad) {
        lo = vec3<f32>(0.0);
        hi = vec3<f32>(0.0);
    }
    prim_aabbs[2u * p] = vec4<f32>(lo, 0.0);
    prim_aabbs[2u * p + 1u] = vec4<f32>(hi, 0.0);
    atomicMin(&scene_bounds[0u], ordered_bits(lo.x));
    atomicMin(&scene_bounds[1u], ordered_bits(lo.y));
    atomicMin(&scene_bounds[2u], ordered_bits(lo.z));
    atomicMax(&scene_bounds[4u], ordered_bits(hi.x));
    atomicMax(&scene_bounds[5u], ordered_bits(hi.y));
    atomicMax(&scene_bounds[6u], ordered_bits(hi.z));
}
