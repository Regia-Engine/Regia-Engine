// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics contact graph coloring control kernels: initialization and compacted
// color-bucket prefix sum (`docs/specs/146-gpu-physics.md` § 2, § 4 item 4; Fratarcangeli,
// Tibaldo, Pellacini, TOG 2016; Luby, SIAM 1986; ADR-15690, ADR-15786).
//
// Dispatched directly at (1, 1, 1). Uses 2 storage buffers, workgroup size 64.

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
@group(0) @binding(1) var<storage, read_write> color_buf: array<atomic<u32>>;
@group(0) @binding(2) var<storage, read> narrow_meta: array<u32>;

const COUNT_BASE: u32 = 0u;
const OFFSET_BASE: u32 = 33u;
const CURSOR_BASE: u32 = 66u;
const UNCOLORED_IDX: u32 = 100u;
const NUM_COLORS_IDX: u32 = 101u;
const JACOBI_COUNT_IDX: u32 = 102u;
const TOTAL_MANIFOLDS_IDX: u32 = 103u;
const COLORED_CURSOR_IDX: u32 = 104u;
const REM_COUNT_BASE: u32 = 105u;
const ACTIVE_BUF_IDX: u32 = 107u;

@compute @workgroup_size(64)
fn color_init(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x != 0u {
        return;
    }
    let active_count = narrow_meta[6];
    for (var k = 0u; k < 33u; k = k + 1u) {
        atomicStore(&color_buf[COUNT_BASE + k], 0u);
        atomicStore(&color_buf[OFFSET_BASE + k], 0u);
        atomicStore(&color_buf[CURSOR_BASE + k], 0u);
    }
    atomicStore(&color_buf[UNCOLORED_IDX], active_count);
    atomicStore(&color_buf[NUM_COLORS_IDX], 0u);
    atomicStore(&color_buf[JACOBI_COUNT_IDX], 0u);
    atomicStore(&color_buf[TOTAL_MANIFOLDS_IDX], active_count);
    atomicStore(&color_buf[COLORED_CURSOR_IDX], 0u);
    atomicStore(&color_buf[REM_COUNT_BASE + 0u], active_count);
    atomicStore(&color_buf[REM_COUNT_BASE + 1u], 0u);
    atomicStore(&color_buf[ACTIVE_BUF_IDX], 0u);
}
