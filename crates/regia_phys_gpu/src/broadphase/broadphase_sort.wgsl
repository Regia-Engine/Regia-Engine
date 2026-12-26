// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics direct-dispatched 4-bit LSD radix sort of `(morton_code, body_slot)`
// `vec2<u32>` pairs (`docs/specs/146-gpu-physics.md` § 3, § 4 item 2; Blelloch 1990;
// Merrill & Grimshaw, Parallel Processing Letters 2011; ADR-15690, ADR-15829).
//
// Because `active_bodies` is known on the CPU at command-recording time, every pass is
// direct-dispatched with zero `dispatch_workgroups_indirect` validation overhead:
// - `n <= 256`: `sort_small` sorts all 8 4-bit digits in workgroup memory in one `(1, 1, 1)` dispatch.
// - `n > 256`: 8 passes of (`sort_count`, single-workgroup `sort_scan`, `sort_scatter`) with
//   `num_tg <= 256`, using packed 16-bin `vec4<u32>` 8-bit lane scans (`max 128 <= 255` per wave).
//
// Baseline WebGPU limits only: u32, 3 storage buffers, <= 6.2 KB workgroup memory, workgroup <= 256.

struct SortUniform {
    n: u32,
    num_tg: u32,
    blocks_per_tg: u32,
    extra_tg: u32,
}

struct PassShiftUniform {
    shift: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var<uniform> sp: SortUniform;
@group(0) @binding(1) var<storage, read_write> src: array<vec2<u32>>;
@group(0) @binding(2) var<storage, read_write> dst: array<vec2<u32>>;
@group(0) @binding(3) var<storage, read_write> sums: array<u32>;
@group(1) @binding(0) var<uniform> pass_shift: PassShiftUniform;

const BLOCK_ITEMS: u32 = 512u;
const WAVE_ITEMS: u32 = 128u;
const BINS: u32 = 16u;

var<workgroup> wg_hist: array<atomic<u32>, 16>;
var<workgroup> scan_u32: array<u32, 256>;
var<workgroup> wg_bin_total: u32;

var<workgroup> wg_bin_off: array<u32, 16>;
var<workgroup> scan_vec: array<vec4<u32>, 128>;
var<workgroup> wg_wave0_tot: vec4<u32>;
var<workgroup> wg_wave1_tot: vec4<u32>;
var<workgroup> smem_a: array<vec2<u32>, 256>;
var<workgroup> smem_b: array<vec2<u32>, 256>;

fn digit_onehot(d: u32) -> vec4<u32> {
    let word = 1u << ((d & 3u) * 8u);
    let q = d >> 2u;
    return vec4<u32>(
        select(0u, word, q == 0u),
        select(0u, word, q == 1u),
        select(0u, word, q == 2u),
        select(0u, word, q == 3u),
    );
}

fn extract_bin(v: vec4<u32>, d: u32) -> u32 {
    let q = d >> 2u;
    let word = select(
        select(v.z, v.w, q == 3u),
        select(v.x, v.y, q == 1u),
        q < 2u,
    );
    return (word >> ((d & 3u) * 8u)) & 0xffu;
}

fn wave_inclusive_scan(val: vec4<u32>, lid: u32) -> vec4<u32> {
    scan_vec[lid] = val;
    workgroupBarrier();
    for (var off = 1u; off < WAVE_ITEMS; off = off << 1u) {
        var add = vec4<u32>(0u);
        if lid >= off {
            add = scan_vec[lid - off];
        }
        workgroupBarrier();
        scan_vec[lid] = scan_vec[lid] + add;
        workgroupBarrier();
    }
    return scan_vec[lid];
}

fn group_range(wg: u32) -> vec2<u32> {
    let is_extra = wg < sp.extra_tg;
    let my_blocks = select(sp.blocks_per_tg, sp.blocks_per_tg + 1u, is_extra);
    let start_block = select(
        sp.extra_tg * (sp.blocks_per_tg + 1u) + (wg - sp.extra_tg) * sp.blocks_per_tg,
        wg * (sp.blocks_per_tg + 1u),
        is_extra,
    );
    let start_idx = start_block * BLOCK_ITEMS;
    let end_idx = min(start_idx + my_blocks * BLOCK_ITEMS, sp.n);
    return vec2<u32>(start_idx, end_idx);
}

// Single-workgroup `(1, 1, 1)` stable 30-bit LSD radix sort for `n <= 256` pairs, in-place on `src`.
@compute @workgroup_size(128)
fn sort_small(@builtin(local_invocation_index) lid: u32) {
    let n = sp.n;
    if lid < n {
        smem_a[lid] = src[lid];
    }
    if n > WAVE_ITEMS && (lid + WAVE_ITEMS) < n {
        smem_a[lid + WAVE_ITEMS] = src[lid + WAVE_ITEMS];
    }
    workgroupBarrier();

    for (var p = 0u; p < 8u; p = p + 1u) {
        let shift = p * 4u;
        let from_a = (p & 1u) == 0u;

        let valid0 = lid < n;
        var item0 = vec2<u32>(0u, 0u);
        var d0 = 0u;
        var oh0 = vec4<u32>(0u);
        if valid0 {
            item0 = select(smem_b[lid], smem_a[lid], from_a);
            d0 = (item0.x >> shift) & 0xfu;
            oh0 = digit_onehot(d0);
        }
        let inc0 = wave_inclusive_scan(oh0, lid);
        if lid == WAVE_ITEMS - 1u {
            wg_wave0_tot = inc0;
        }
        workgroupBarrier();

        var valid1 = false;
        var item1 = vec2<u32>(0u, 0u);
        var d1 = 0u;
        var ex1 = vec4<u32>(0u);
        if n > WAVE_ITEMS {
            let idx1 = lid + WAVE_ITEMS;
            valid1 = idx1 < n;
            var oh1 = vec4<u32>(0u);
            if valid1 {
                item1 = select(smem_b[idx1], smem_a[idx1], from_a);
                d1 = (item1.x >> shift) & 0xfu;
                oh1 = digit_onehot(d1);
            }
            let inc1 = wave_inclusive_scan(oh1, lid);
            ex1 = inc1 - oh1;
            if lid == WAVE_ITEMS - 1u {
                wg_wave1_tot = inc1;
            }
            workgroupBarrier();
        } else {
            if lid == 0u {
                wg_wave1_tot = vec4<u32>(0u);
            }
            workgroupBarrier();
        }

        var bin_cnt = 0u;
        if lid < BINS {
            bin_cnt = extract_bin(wg_wave0_tot, lid) + extract_bin(wg_wave1_tot, lid);
            wg_bin_off[lid] = bin_cnt;
        }
        workgroupBarrier();
        for (var off = 1u; off < BINS; off = off << 1u) {
            var add = 0u;
            if lid < BINS && lid >= off {
                add = wg_bin_off[lid - off];
            }
            workgroupBarrier();
            if lid < BINS {
                wg_bin_off[lid] = wg_bin_off[lid] + add;
            }
            workgroupBarrier();
        }
        if lid < BINS {
            wg_bin_off[lid] = wg_bin_off[lid] - bin_cnt;
        }
        workgroupBarrier();

        if valid0 {
            let dst_idx = wg_bin_off[d0] + extract_bin(inc0 - oh0, d0);
            if from_a {
                smem_b[dst_idx] = item0;
            } else {
                smem_a[dst_idx] = item0;
            }
        }
        if valid1 {
            let dst_idx = wg_bin_off[d1] + extract_bin(wg_wave0_tot, d1) + extract_bin(ex1, d1);
            if from_a {
                smem_b[dst_idx] = item1;
            } else {
                smem_a[dst_idx] = item1;
            }
        }
        workgroupBarrier();
    }

    if lid < n {
        src[lid] = smem_a[lid];
    }
    if n > WAVE_ITEMS && (lid + WAVE_ITEMS) < n {
        src[lid + WAVE_ITEMS] = smem_a[lid + WAVE_ITEMS];
    }
}

// Per-workgroup 16-bin histogram of the current 4-bit Morton digit.
@compute @workgroup_size(128)
fn sort_count(
    @builtin(local_invocation_index) lid: u32,
    @builtin(workgroup_id) wid: vec3<u32>,
) {
    if lid < BINS {
        atomicStore(&wg_hist[lid], 0u);
    }
    workgroupBarrier();

    let range = group_range(wid.x);
    let shift = pass_shift.shift;
    for (var i = range.x + lid; i < range.y; i = i + WAVE_ITEMS) {
        let d = (src[i].x >> shift) & 0xfu;
        atomicAdd(&wg_hist[d], 1u);
    }
    workgroupBarrier();

    if lid < BINS {
        sums[lid * sp.num_tg + wid.x] = atomicLoad(&wg_hist[lid]);
    }
}

// Single-workgroup `(1, 1, 1)` exclusive prefix scan across all `16 * num_tg` histogram entries
// (`1 <= num_tg <= 256`), replacing separate reduce + scan + scan_add dispatches.
@compute @workgroup_size(256)
fn sort_scan(@builtin(local_invocation_index) lid: u32) {
    let ntg = sp.num_tg;
    var running_base = 0u;
    for (var bin = 0u; bin < BINS; bin = bin + 1u) {
        let val = select(0u, sums[bin * ntg + lid], lid < ntg);
        scan_u32[lid] = val;
        workgroupBarrier();
        for (var off = 1u; off < ntg; off = off << 1u) {
            var add = 0u;
            if lid < ntg && lid >= off {
                add = scan_u32[lid - off];
            }
            workgroupBarrier();
            if lid < ntg {
                scan_u32[lid] = scan_u32[lid] + add;
            }
            workgroupBarrier();
        }
        let inc = scan_u32[lid];
        if lid == ntg - 1u {
            wg_bin_total = inc;
        }
        workgroupBarrier();
        if lid < ntg {
            sums[bin * ntg + lid] = running_base + (inc - val);
        }
        running_base = running_base + workgroupUniformLoad(&wg_bin_total);
    }
}

// Stable per-workgroup scatter using packed 16-bin `vec4<u32>` 8-bit lane scans per 128-item wave.
@compute @workgroup_size(128)
fn sort_scatter(
    @builtin(local_invocation_index) lid: u32,
    @builtin(workgroup_id) wid: vec3<u32>,
) {
    let wg = wid.x;
    if lid < BINS {
        wg_bin_off[lid] = sums[lid * sp.num_tg + wg];
    }
    workgroupBarrier();

    let range = group_range(wg);
    let start_idx = range.x;
    let end_idx = range.y;
    let waves = select(0u, (end_idx - start_idx + (WAVE_ITEMS - 1u)) >> 7u, end_idx > start_idx);
    let shift = pass_shift.shift;

    for (var w = 0u; w < waves; w = w + 1u) {
        let idx = start_idx + w * WAVE_ITEMS + lid;
        let valid = idx < end_idx;
        var item = vec2<u32>(0u, 0u);
        var d = 0u;
        var oh = vec4<u32>(0u);
        if valid {
            item = src[idx];
            d = (item.x >> shift) & 0xfu;
            oh = digit_onehot(d);
        }
        let inc = wave_inclusive_scan(oh, lid);
        if lid == WAVE_ITEMS - 1u {
            wg_wave0_tot = inc;
        }
        workgroupBarrier();

        if valid {
            let local_rank = extract_bin(inc - oh, d);
            dst[wg_bin_off[d] + local_rank] = item;
        }
        workgroupBarrier();

        if lid < BINS {
            wg_bin_off[lid] = wg_bin_off[lid] + extract_bin(wg_wave0_tot, lid);
        }
        workgroupBarrier();
    }
}
