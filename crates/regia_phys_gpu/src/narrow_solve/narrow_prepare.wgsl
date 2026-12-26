// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics narrowphase metadata setup and broadphase-flag guard
// (`docs/specs/146-gpu-physics.md` § 2, § 4 items 3–4; ADR-15690, ADR-15786).
//
// `narrow_meta` layout (8 u32 atomics):
//   [0] raw manifold count emitted by narrowphase
//   [1] clamped dynamic pair count to process (0 when any broadphase flag is set)
//   [2] clamped static pair count to process (0 when any broadphase flag is set)
//   [3] copied broadphase flags (`pair_meta[1]`)
//   [4] manifold overflow flag (1 if `raw_manifolds > max_manifolds`)
//   [5] static convex pair count emitted by `filter_static_convex`
//   [6] active manifold count (`min(raw, max_manifolds)`)
//   [7] direct-solve mode flag (1 when manifolds were uploaded directly by host)
//   [8] kinematic-contact flag (1 when any dynamic-vs-kinematic manifold was emitted)
//
// Baseline WebGPU limits only: f32/u32, 32-bit atomics, 3 storage buffers, workgroup size 64.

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

struct PassIndexUniform {
    value: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var<uniform> params: NarrowSolveUniform;
@group(0) @binding(1) var<storage, read> pair_meta: array<u32>;
@group(0) @binding(2) var<storage, read_write> narrow_meta: array<atomic<u32>>;
@group(0) @binding(3) var<storage, read_write> impulse_meta: array<atomic<u32>>;
@group(1) @binding(0) var<uniform> pass_flag: PassIndexUniform;

@compute @workgroup_size(64)
fn narrow_prepare(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x != 0u {
        return;
    }
    let raw_dyn = pair_meta[0];
    let bp_flags = pair_meta[1];
    let raw_static = pair_meta[2];

    atomicStore(&narrow_meta[0], 0u);
    atomicStore(&narrow_meta[3], bp_flags);
    atomicStore(&narrow_meta[4], 0u);
    atomicStore(&narrow_meta[5], 0u);
    atomicStore(&narrow_meta[6], 0u);
    atomicStore(&narrow_meta[7], 0u);
    atomicStore(&narrow_meta[8], 0u);

    if pass_flag.value != 0u {
        atomicStore(&impulse_meta[0], 0u);
        atomicStore(&impulse_meta[1], 0u);
        atomicStore(&impulse_meta[2], 0u);
        atomicStore(&impulse_meta[3], 0u);
    }

    if bp_flags != 0u {
        atomicStore(&narrow_meta[1], 0u);
        atomicStore(&narrow_meta[2], 0u);
        return;
    }

    let dyn_count = min(raw_dyn, params.max_dyn_pairs);
    let static_count = select(0u, min(raw_static, params.max_static_pairs), params.static_node_count > 0u);
    atomicStore(&narrow_meta[1], dyn_count);
    atomicStore(&narrow_meta[2], static_count);
}

@compute @workgroup_size(64)
fn finalize_narrow_meta(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x != 0u {
        return;
    }
    let raw_m = atomicLoad(&narrow_meta[0]);
    let bp_flags = atomicLoad(&narrow_meta[3]);
    let direct_mode = atomicLoad(&narrow_meta[7]);
    if bp_flags != 0u && direct_mode == 0u {
        atomicStore(&narrow_meta[6], 0u);
        return;
    }
    let active_count = min(raw_m, params.max_manifolds);
    atomicStore(&narrow_meta[6], active_count);
    if raw_m > params.max_manifolds {
        atomicStore(&narrow_meta[4], 1u);
    }
}
