// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics static convex pair filter (`docs/specs/146-gpu-physics.md` § 4 item 3;
// ADR-15690, ADR-15786). Uses 4 storage buffers (WebGPU baseline limit <= 8).

struct NarrowSolveUniform {
    body_count: u32,
    max_manifolds: u32,
    max_impulses: u32,
    max_gs_colors: u32,
    h: f32,
    inv_h: f32,
    compliance: f32,
    friction: f32,
    post_integrate: u32,
    _reserved0: u32,
    frame_lo: u32,
    frame_hi: u32,
    max_dyn_pairs: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    _pad0: u32,
}

@group(0) @binding(0) var<uniform> params: NarrowSolveUniform;
@group(0) @binding(1) var<storage, read> flags_buf: array<vec4<u32>>;
@group(0) @binding(2) var<storage, read> static_pair_out: array<vec2<u32>>;
@group(0) @binding(3) var<storage, read_write> static_convex_pairs: array<vec2<u32>>;
@group(0) @binding(4) var<storage, read_write> narrow_meta: array<atomic<u32>>;

const BODY_TYPE_DYNAMIC: u32 = 0u;
const SHAPE_KIND_CONVEX: u32 = 3u;

@compute @workgroup_size(64)
fn filter_static_convex(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    let static_count = atomicLoad(&narrow_meta[2]);
    let stride = nwg.x * 64u;
    for (var idx = gid.x; idx < static_count; idx = idx + stride) {
        let pair = static_pair_out[idx];
        let slot_a = pair.x;
        if slot_a >= params.body_count {
            continue;
        }
        let fa = flags_buf[slot_a];
        let asleep_a = (fa.z & 1u) != 0u && (fa.z & 6u) == 0u;
        if fa.x != BODY_TYPE_DYNAMIC || asleep_a || fa.y != SHAPE_KIND_CONVEX {
            continue;
        }
        let dst = atomicAdd(&narrow_meta[5], 1u);
        if dst < params.max_static_pairs {
            static_convex_pairs[dst] = pair;
        }
    }
}
