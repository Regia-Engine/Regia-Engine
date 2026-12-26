// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics Luby / Jones-Plassmann contact graph coloring work kernels with compact
// 16-byte ping-pong edge compaction, 26-bit bijective per-round priorities, workgroup-batched
// direct bucket append, and a single-workgroup tail kernel
// (`docs/specs/146-gpu-physics.md` § 2, § 4 item 4; Fratarcangeli, Tibaldo, Pellacini, TOG 2016;
// Luby, SIAM 1986; ADR-15690, ADR-15786, ADR-15829).
//
// Each contact's 32-bit round priority packs:
// - top 6 bits: `round + 1` (`1..=32`), strictly monotonic across rounds so `body_max_prio` is
//   cleared only once before round 0 and never cleared inside the coloring loop;
// - bottom 26 bits: bijective multiply-xor permutation of `(manifold_idx + 1)` re-seeded each
//   round, guaranteeing strictly unique priorities for up to 67,108,863 manifolds with zero ties
//   and eliminating Morton-order correlation chains.
//
// Baseline WebGPU limits only: f32/u32, 32-bit atomics, 5 storage buffers, workgroup size <= 256.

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
@group(0) @binding(1) var<storage, read_write> edges_a: array<vec4<u32>>;
@group(0) @binding(2) var<storage, read_write> edges_b: array<vec4<u32>>;
@group(0) @binding(3) var<storage, read_write> body_max_prio: array<atomic<u32>>;
@group(0) @binding(4) var<storage, read_write> color_buf: array<atomic<u32>>;
@group(1) @binding(0) var<uniform> pass_idx: PassIndexUniform;

const INVALID_SLOT: u32 = 0xffffffffu;

const COUNT_BASE: u32 = 0u;
const OFFSET_BASE: u32 = 33u;
const UNCOLORED_IDX: u32 = 100u;
const NUM_COLORS_IDX: u32 = 101u;
const JACOBI_COUNT_IDX: u32 = 102u;
const COLORED_CURSOR_IDX: u32 = 104u;
const REM_COUNT_BASE: u32 = 105u;
const ACTIVE_BUF_IDX: u32 = 107u;
const INDEX_BASE: u32 = 128u;

var<workgroup> wg_rem: u32;
var<workgroup> wg_src_p: u32;
var<workgroup> wg_win_count: atomic<u32>;
var<workgroup> wg_lose_count: atomic<u32>;
var<workgroup> wg_win_base: u32;
var<workgroup> wg_lose_base: u32;

// Bijective 26-bit multiply-xor permutation (both odd multipliers are invertible mod 2^26).
fn round_edge_priority(round: u32, manifold_idx: u32) -> u32 {
    let mask: u32 = 0x03ffffffu;
    var x = (manifold_idx + 1u) & mask;
    x = x ^ (((round + 1u) * 0x019e3779u) & mask);
    x = (x * 0x02545f49u) & mask;
    x = x ^ (x >> 13u);
    x = (x * 0x01b56c4fu) & mask;
    x = x ^ (x >> 13u);
    let round_bits = ((round + 1u) & 0x3fu) << 26u;
    return round_bits | x;
}

fn read_edge(buf_sel: u32, idx: u32) -> vec4<u32> {
    if buf_sel == 0u {
        return edges_a[idx];
    }
    return edges_b[idx];
}

fn write_edge(buf_sel: u32, idx: u32, edge: vec4<u32>) {
    if buf_sel == 0u {
        edges_a[idx] = edge;
    } else {
        edges_b[idx] = edge;
    }
}

@compute @workgroup_size(64)
fn color_clear_prio(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    if atomicLoad(&color_buf[UNCOLORED_IDX]) == 0u {
        return;
    }
    let stride = nwg.x * 64u;
    for (var i = gid.x; i < params.body_count; i = i + stride) {
        atomicStore(&body_max_prio[i], 0u);
    }
}

@compute @workgroup_size(128)
fn color_propose(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    let round = pass_idx.value;
    let src_p = round & 1u;
    let dst_p = 1u - src_p;
    if gid.x == 0u {
        atomicStore(&color_buf[OFFSET_BASE + round], atomicLoad(&color_buf[COLORED_CURSOR_IDX]));
        atomicStore(&color_buf[COUNT_BASE + round], 0u);
        atomicStore(&color_buf[REM_COUNT_BASE + dst_p], 0u);
    }
    let rem = atomicLoad(&color_buf[REM_COUNT_BASE + src_p]);
    if rem == 0u {
        return;
    }
    let stride = nwg.x * 128u;
    for (var idx = gid.x; idx < rem; idx = idx + stride) {
        let edge = read_edge(src_p, idx);
        let prio = round_edge_priority(round, edge.z);
        if edge.x != INVALID_SLOT {
            atomicMax(&body_max_prio[edge.x], prio);
        }
        if edge.y != INVALID_SLOT {
            atomicMax(&body_max_prio[edge.y], prio);
        }
    }
}

@compute @workgroup_size(128)
fn color_assign(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    let round = pass_idx.value;
    let src_p = round & 1u;
    let dst_p = 1u - src_p;
    if lid.x == 0u {
        wg_rem = atomicLoad(&color_buf[REM_COUNT_BASE + src_p]);
    }
    let rem = workgroupUniformLoad(&wg_rem);
    if rem == 0u {
        return;
    }
    if gid.x == 0u {
        atomicStore(&color_buf[ACTIVE_BUF_IDX], dst_p);
    }

    let stride = nwg.x * 128u;
    for (var base = wid.x * 128u; base < rem; base = base + stride) {
        if lid.x == 0u {
            atomicStore(&wg_win_count, 0u);
            atomicStore(&wg_lose_count, 0u);
        }
        workgroupBarrier();

        let idx = base + lid.x;
        let valid = idx < rem;
        var edge = vec4<u32>(INVALID_SLOT, INVALID_SLOT, 0u, 0u);
        var won = false;
        var local_off = 0u;
        if valid {
            edge = read_edge(src_p, idx);
            let prio = round_edge_priority(round, edge.z);
            let win_a = edge.x == INVALID_SLOT || atomicLoad(&body_max_prio[edge.x]) == prio;
            let win_b = edge.y == INVALID_SLOT || atomicLoad(&body_max_prio[edge.y]) == prio;
            won = win_a && win_b;
            if won {
                local_off = atomicAdd(&wg_win_count, 1u);
            } else {
                local_off = atomicAdd(&wg_lose_count, 1u);
            }
        }
        workgroupBarrier();

        if lid.x == 0u {
            let wins = atomicLoad(&wg_win_count);
            if wins > 0u {
                wg_win_base = atomicAdd(&color_buf[COLORED_CURSOR_IDX], wins);
                atomicAdd(&color_buf[COUNT_BASE + round], wins);
            }
            let loses = atomicLoad(&wg_lose_count);
            if loses > 0u {
                wg_lose_base = atomicAdd(&color_buf[REM_COUNT_BASE + dst_p], loses);
            }
        }
        workgroupBarrier();

        if valid {
            if won {
                atomicStore(&color_buf[INDEX_BASE + wg_win_base + local_off], edge.z);
            } else {
                write_edge(dst_p, wg_lose_base + local_off, edge);
            }
        }
    }
}

// Single-workgroup `(1, 1, 1)` tail coloring for rounds `start_round..max_gs_colors`, followed by
// color-bucket header finalization (`NUM_COLORS_IDX`, Jacobi bucket offset/count).
@compute @workgroup_size(256)
fn color_tail(@builtin(local_invocation_id) lid: vec3<u32>) {
    let start_round = pass_idx.value;
    if lid.x == 0u {
        let p = atomicLoad(&color_buf[ACTIVE_BUF_IDX]);
        wg_src_p = p;
        wg_rem = atomicLoad(&color_buf[REM_COUNT_BASE + p]);
    }
    var src_p = workgroupUniformLoad(&wg_src_p);
    var rem = workgroupUniformLoad(&wg_rem);

    for (var round = start_round; round < params.max_gs_colors; round = round + 1u) {
        if rem == 0u {
            break;
        }
        let dst_p = 1u - src_p;
        if lid.x == 0u {
            let cur_colored = atomicLoad(&color_buf[COLORED_CURSOR_IDX]);
            atomicStore(&color_buf[OFFSET_BASE + round], cur_colored);
            atomicStore(&color_buf[COUNT_BASE + round], 0u);
            atomicStore(&color_buf[REM_COUNT_BASE + dst_p], 0u);
            wg_win_base = cur_colored;
            atomicStore(&wg_win_count, 0u);
            atomicStore(&wg_lose_count, 0u);
        }
        workgroupBarrier();

        for (var i = lid.x; i < rem; i = i + 256u) {
            let edge = read_edge(src_p, i);
            let prio = round_edge_priority(round, edge.z);
            if edge.x != INVALID_SLOT {
                atomicMax(&body_max_prio[edge.x], prio);
            }
            if edge.y != INVALID_SLOT {
                atomicMax(&body_max_prio[edge.y], prio);
            }
        }
        storageBarrier();

        for (var i = lid.x; i < rem; i = i + 256u) {
            let edge = read_edge(src_p, i);
            let prio = round_edge_priority(round, edge.z);
            let win_a = edge.x == INVALID_SLOT || atomicLoad(&body_max_prio[edge.x]) == prio;
            let win_b = edge.y == INVALID_SLOT || atomicLoad(&body_max_prio[edge.y]) == prio;
            if win_a && win_b {
                let off = atomicAdd(&wg_win_count, 1u);
                atomicStore(&color_buf[INDEX_BASE + wg_win_base + off], edge.z);
            } else {
                let off = atomicAdd(&wg_lose_count, 1u);
                write_edge(dst_p, off, edge);
            }
        }
        storageBarrier();
        workgroupBarrier();

        if lid.x == 0u {
            let wins = atomicLoad(&wg_win_count);
            let loses = atomicLoad(&wg_lose_count);
            atomicStore(&color_buf[COUNT_BASE + round], wins);
            atomicStore(&color_buf[COLORED_CURSOR_IDX], wg_win_base + wins);
            atomicStore(&color_buf[REM_COUNT_BASE + dst_p], loses);
            atomicStore(&color_buf[ACTIVE_BUF_IDX], dst_p);
            wg_rem = loses;
        }
        rem = workgroupUniformLoad(&wg_rem);
        src_p = dst_p;
    }

    if lid.x == 0u {
        let max_c = params.max_gs_colors;
        let final_buf = atomicLoad(&color_buf[ACTIVE_BUF_IDX]);
        let final_rem = atomicLoad(&color_buf[REM_COUNT_BASE + final_buf]);
        let final_cursor = atomicLoad(&color_buf[COLORED_CURSOR_IDX]);
        atomicStore(&color_buf[COUNT_BASE + max_c], final_rem);
        atomicStore(&color_buf[OFFSET_BASE + max_c], final_cursor);
        atomicStore(&color_buf[JACOBI_COUNT_IDX], final_rem);
        atomicStore(&color_buf[UNCOLORED_IDX], final_rem);
        var used = 0u;
        for (var k = 0u; k < max_c; k = k + 1u) {
            if atomicLoad(&color_buf[COUNT_BASE + k]) > 0u {
                used = k + 1u;
            }
        }
        atomicStore(&color_buf[NUM_COLORS_IDX], used);
    }
}

// Copy any uncolored Jacobi overflow edges from the final active ping-pong buffer directly into
// `color_buf[INDEX_BASE + offset..]` without atomics. Instant early-out when `jacobi_count == 0`.
@compute @workgroup_size(128)
fn color_copy_jacobi(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    let rem = atomicLoad(&color_buf[JACOBI_COUNT_IDX]);
    if rem == 0u {
        return;
    }
    let buf_sel = atomicLoad(&color_buf[ACTIVE_BUF_IDX]);
    let offset = atomicLoad(&color_buf[OFFSET_BASE + params.max_gs_colors]);
    let stride = nwg.x * 128u;
    for (var i = gid.x; i < rem; i = i + stride) {
        let edge = read_edge(buf_sel, i);
        atomicStore(&color_buf[INDEX_BASE + offset + i], edge.z);
    }
}
