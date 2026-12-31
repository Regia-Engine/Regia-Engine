// SPDX-License-Identifier: MPL-2.0
// Integer-millimeter Jacobi sand slump compute pass (ADR-16530, ADR-16944).
//
// Each invocation updates one cell of a local height window using the exact integer-millimeter
// arithmetic of `regia_terrain::sand_slump::relax_height_grid_materials`. Emulated 64/96-bit
// unsigned and two's-complement arithmetic keeps every intermediate quotient, square root, and
// cross-slope bit-identical to the CPU reference without floats or 64-bit shader extensions.

struct SandSlumpParams {
    width: u32,
    height: u32,
    spacing_x_mm: i32,
    spacing_z_mm: i32,
    rate_x_q16: u32,
    min_mm: i32,
    max_mm: i32,
    pass_index: u32,
    law_count: u32,
    rate_z_q16: u32,
    _pad0: u32,
    _pad1: u32,
}

struct SandLawGpu {
    dry_q16: u32,
    wet_q16: u32,
    soaked_q16: u32,
    wet_at_milli: u32,
    soaked_at_milli: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var<uniform> params: SandSlumpParams;
@group(0) @binding(1) var<storage, read> heights_in: array<i32>;
@group(0) @binding(2) var<storage, read_write> heights_out: array<i32>;
@group(0) @binding(3) var<storage, read> cell_meta: array<u32>;
@group(0) @binding(4) var<storage, read> laws: array<SandLawGpu>;
@group(0) @binding(5) var<storage, read_write> pass_moved: array<atomic<u32>>;

fn u64_add(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let lo = a.x + b.x;
    let carry = select(0u, 1u, lo < a.x);
    let hi = a.y + b.y + carry;
    return vec2<u32>(lo, hi);
}

fn u64_sub(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let lo = a.x - b.x;
    let borrow = select(0u, 1u, a.x < b.x);
    let hi = a.y - b.y - borrow;
    return vec2<u32>(lo, hi);
}

fn u64_ge(a: vec2<u32>, b: vec2<u32>) -> bool {
    if (a.y != b.y) {
        return a.y > b.y;
    }
    return a.x >= b.x;
}

fn u64_le(a: vec2<u32>, b: vec2<u32>) -> bool {
    if (a.y != b.y) {
        return a.y < b.y;
    }
    return a.x <= b.x;
}

fn i64_from_i32(v: i32) -> vec2<u32> {
    let lo = bitcast<u32>(v);
    let hi = select(0u, 0xFFFFFFFFu, v < 0);
    return vec2<u32>(lo, hi);
}

fn i64_is_neg(a: vec2<u32>) -> bool {
    return (a.y & 0x80000000u) != 0u;
}

fn i64_neg(a: vec2<u32>) -> vec2<u32> {
    return u64_add(vec2<u32>(~a.x, ~a.y), vec2<u32>(1u, 0u));
}

fn i64_lt(a: vec2<u32>, b: vec2<u32>) -> bool {
    let ah = bitcast<i32>(a.y);
    let bh = bitcast<i32>(b.y);
    if (ah != bh) {
        return ah < bh;
    }
    return a.x < b.x;
}

fn u32_mul_u32(a: u32, b: u32) -> vec2<u32> {
    let a0 = a & 0xFFFFu;
    let a1 = a >> 16u;
    let b0 = b & 0xFFFFu;
    let b1 = b >> 16u;
    let p00 = a0 * b0;
    let p01 = a0 * b1;
    let p10 = a1 * b0;
    let p11 = a1 * b1;
    let mid = (p00 >> 16u) + (p01 & 0xFFFFu) + (p10 & 0xFFFFu);
    let lo = (p00 & 0xFFFFu) | ((mid & 0xFFFFu) << 16u);
    let hi = p11 + (p01 >> 16u) + (p10 >> 16u) + (mid >> 16u);
    return vec2<u32>(lo, hi);
}

fn u64_mul_u64_to_u96(a: vec2<u32>, b: vec2<u32>) -> vec3<u32> {
    let p00 = u32_mul_u32(a.x, b.x);
    let p10 = u32_mul_u32(a.y, b.x);
    let p01 = u32_mul_u32(a.x, b.y);
    let p11_lo = a.y * b.y;
    let w0 = p00.x;
    let s1 = u64_add(vec2<u32>(p00.y, 0u), vec2<u32>(p10.x, 0u));
    let s1b = u64_add(s1, vec2<u32>(p01.x, 0u));
    let w1 = s1b.x;
    let w2 = s1b.y + p10.y + p01.y + p11_lo;
    return vec3<u32>(w0, w1, w2);
}

// Exact restoring square root `floor(sqrt(x))` for a 65-bit unsigned value `x` (`x.z <= 1`).
fn isqrt_u65(x: vec3<u32>) -> vec2<u32> {
    var rem = vec2<u32>(0u, 0u);
    var root = vec2<u32>(0u, 0u);
    for (var step = 0u; step < 33u; step = step + 1u) {
        let k = 32u - step;
        var pair = 0u;
        if (k == 32u) {
            pair = x.z & 3u;
        } else if (k >= 16u) {
            pair = (x.y >> ((k - 16u) * 2u)) & 3u;
        } else {
            pair = (x.x >> (k * 2u)) & 3u;
        }
        rem = vec2<u32>((rem.x << 2u) | pair, (rem.y << 2u) | (rem.x >> 30u));
        let trial = vec2<u32>((root.x << 2u) | 1u, (root.y << 2u) | (root.x >> 30u));
        root = vec2<u32>(root.x << 1u, (root.y << 1u) | (root.x >> 31u));
        if (u64_ge(rem, trial)) {
            rem = u64_sub(rem, trial);
            root = vec2<u32>(root.x | 1u, root.y);
        }
    }
    return root;
}

// Exact truncating division `floor(n / d)` when `n < 2^32 * d` and `d > 0`.
fn u65_div_u64_to_u32(n: vec3<u32>, d: vec2<u32>) -> u32 {
    var rem = vec2<u32>(n.y, n.z);
    var q = 0u;
    for (var bit = 0u; bit < 32u; bit = bit + 1u) {
        let shift = 31u - bit;
        let in_bit = (n.x >> shift) & 1u;
        rem = vec2<u32>((rem.x << 1u) | in_bit, (rem.y << 1u) | (rem.x >> 31u));
        q = q << 1u;
        if (u64_ge(rem, d)) {
            rem = u64_sub(rem, d);
            q = q | 1u;
        }
    }
    return q;
}

fn lerp_q16(a: u32, b: u32, numer: u32, denom: u32) -> u32 {
    if (denom == 0u) {
        return b;
    }
    if (b >= a) {
        let diff = b - a;
        let prod = u32_mul_u32(diff, numer);
        let q = u65_div_u64_to_u32(vec3<u32>(prod.x, prod.y, 0u), vec2<u32>(denom, 0u));
        return a + q;
    }
    let diff = a - b;
    let prod = u32_mul_u32(diff, numer);
    let q = u65_div_u64_to_u32(vec3<u32>(prod.x, prod.y, 0u), vec2<u32>(denom, 0u));
    return a - q;
}

fn repose_tan_for_meta(cell_word: u32) -> u32 {
    let m = min((cell_word >> 8u) & 0xFFFu, 1000u);
    let raw_mat = (cell_word >> 20u) & 0xFFu;
    let mat_idx = select(0u, raw_mat, raw_mat < params.law_count);
    let dry_q16 = laws[mat_idx].dry_q16;
    let wet_q16 = laws[mat_idx].wet_q16;
    let soaked_q16 = laws[mat_idx].soaked_q16;
    let wet_at = laws[mat_idx].wet_at_milli;
    let soaked_at = laws[mat_idx].soaked_at_milli;
    if (m >= soaked_at) {
        return soaked_q16;
    }
    if (m >= wet_at) {
        let span = soaked_at - wet_at;
        if (span == 0u) {
            return soaked_q16;
        }
        return lerp_q16(wet_q16, soaked_q16, m - wet_at, span);
    }
    if (wet_at == 0u) {
        return wet_q16;
    }
    return lerp_q16(dry_q16, wet_q16, m, wet_at);
}

fn crit_drop_mm(tan_q16: u32, spacing_mm: i32) -> i32 {
    let spacing = u32(max(spacing_mm, 1));
    let prod = u32_mul_u32(tan_q16, spacing);
    let drop_lo = (prod.x >> 16u) | (prod.y << 16u);
    let drop_hi = prod.y >> 16u;
    if (drop_hi > 0u || drop_lo >= 0x7FFFFFFFu) {
        return 0x7FFFFFFF;
    }
    return bitcast<i32>(drop_lo);
}

fn sample_at(c: i32, r: i32) -> i32 {
    let max_c = i32(params.width) - 1;
    let max_r = i32(params.height) - 1;
    let cc = u32(clamp(c, 0, max_c));
    let rr = u32(clamp(r, 0, max_r));
    return heights_in[rr * params.width + cc];
}

// Mean drop across an edge from the sum of its two central differences, rescaled from the
// `across_mm` spacing they were taken at to the edge's own `along_mm` (`cross_drop` on the CPU):
// `sum * along / (4 * across)` truncated toward zero and clamped to `i32`.
fn cross_drop(sum: vec2<u32>, along_mm: i32, across_mm: i32) -> i32 {
    let neg = i64_is_neg(sum);
    let mag = select(sum, i64_neg(sum), neg);
    let across = bitcast<u32>(across_mm);
    let num = u64_mul_u64_to_u96(mag, vec2<u32>(bitcast<u32>(along_mm), 0u));
    let den = vec2<u32>(across << 2u, across >> 30u);
    // The quotient fits 32 bits only while the upper words stay below the divisor.
    var q = 0xFFFFFFFFu;
    if (!u64_ge(vec2<u32>(num.y, num.z), den)) {
        q = u65_div_u64_to_u32(num, den);
    }
    if (neg) {
        return bitcast<i32>(0u - min(q, 0x80000000u));
    }
    return bitcast<i32>(min(q, 0x7FFFFFFFu));
}

fn cross_x(c: i32, r: i32) -> i32 {
    var sum = u64_add(i64_from_i32(sample_at(c, r + 1)), i64_from_i32(sample_at(c + 1, r + 1)));
    sum = u64_sub(sum, i64_from_i32(sample_at(c, r - 1)));
    sum = u64_sub(sum, i64_from_i32(sample_at(c + 1, r - 1)));
    return cross_drop(sum, params.spacing_x_mm, params.spacing_z_mm);
}

fn cross_z(c: i32, r: i32) -> i32 {
    var sum = u64_add(i64_from_i32(sample_at(c + 1, r)), i64_from_i32(sample_at(c + 1, r + 1)));
    sum = u64_sub(sum, i64_from_i32(sample_at(c - 1, r)));
    sum = u64_sub(sum, i64_from_i32(sample_at(c - 1, r + 1)));
    return cross_drop(sum, params.spacing_z_mm, params.spacing_x_mm);
}

fn slide_flux(hi: i32, hj: i32, dt: i32, crit_mm: i32, rate_q16: u32) -> vec2<u32> {
    if (hi == hj) {
        return vec2<u32>(0u, 0u);
    }
    let dn = u64_sub(i64_from_i32(hi), i64_from_i32(hj));
    let dn_neg = i64_is_neg(dn);
    let abs_dn_64 = select(dn, i64_neg(dn), dn_neg);
    let abs_dn = abs_dn_64.x;
    let dt_64 = i64_from_i32(dt);
    let abs_dt_64 = select(dt_64, i64_neg(dt_64), i64_is_neg(dt_64));
    let abs_dt = abs_dt_64.x;

    let dn2 = u32_mul_u32(abs_dn, abs_dn);
    let dt2 = u32_mul_u32(abs_dt, abs_dt);
    let g2_lo_hi = u64_add(dn2, dt2);
    let g2_carry = select(0u, 1u, g2_lo_hi.y < dn2.y || (g2_lo_hi.y == dn2.y && g2_lo_hi.x < dn2.x));
    let g = isqrt_u65(vec3<u32>(g2_lo_hi.x, g2_lo_hi.y, g2_carry));

    let crit_u = select(0u, bitcast<u32>(crit_mm), crit_mm > 0);
    let crit64 = vec2<u32>(crit_u, 0u);
    if (u64_le(g, crit64) || (g.x == 0u && g.y == 0u)) {
        return vec2<u32>(0u, 0u);
    }
    let excess = u64_sub(g, crit64);
    let p64 = u32_mul_u32(abs_dn, rate_q16);
    let num96 = u64_mul_u64_to_u96(p64, excess);
    let shifted = vec3<u32>(
        (num96.x >> 16u) | (num96.y << 16u),
        (num96.y >> 16u) | (num96.z << 16u),
        num96.z >> 16u,
    );
    var flux_u = u65_div_u64_to_u32(shifted, g);
    if (flux_u == 0u) {
        flux_u = 1u;
    }
    let flux_pos = vec2<u32>(flux_u, 0u);
    return select(flux_pos, i64_neg(flux_pos), dn_neg);
}

fn edge_flux_x(c: u32, r: u32) -> vec2<u32> {
    let i = r * params.width + c;
    let j = i + 1u;
    let meta_i = cell_meta[i];
    let meta_j = cell_meta[j];
    if ((meta_i & 1u) == 0u || (meta_j & 1u) == 0u) {
        return vec2<u32>(0u, 0u);
    }
    let hi = heights_in[i];
    let hj = heights_in[j];
    let dt = cross_x(i32(c), i32(r));
    let donor_meta = select(meta_j, meta_i, hi > hj);
    let crit = crit_drop_mm(repose_tan_for_meta(donor_meta), params.spacing_x_mm);
    return slide_flux(hi, hj, dt, crit, params.rate_x_q16);
}

fn edge_flux_z(c: u32, r: u32) -> vec2<u32> {
    let i = r * params.width + c;
    let j = i + params.width;
    let meta_i = cell_meta[i];
    let meta_j = cell_meta[j];
    if ((meta_i & 1u) == 0u || (meta_j & 1u) == 0u) {
        return vec2<u32>(0u, 0u);
    }
    let hi = heights_in[i];
    let hj = heights_in[j];
    let dt = cross_z(i32(c), i32(r));
    let donor_meta = select(meta_j, meta_i, hi > hj);
    let crit = crit_drop_mm(repose_tan_for_meta(donor_meta), params.spacing_z_mm);
    return slide_flux(hi, hj, dt, crit, params.rate_z_q16);
}

@compute @workgroup_size(8, 8, 1)
fn sand_slump_step(@builtin(global_invocation_id) gid: vec3<u32>) {
    let c = gid.x;
    let r = gid.y;
    if (c >= params.width || r >= params.height) {
        return;
    }
    let idx = r * params.width + c;
    let cur = heights_in[idx];
    if (params.pass_index > 0u && atomicLoad(&pass_moved[params.pass_index - 1u]) == 0u) {
        heights_out[idx] = cur;
        return;
    }
    if ((cell_meta[idx] & 1u) == 0u) {
        heights_out[idx] = cur;
        return;
    }
    var delta = vec2<u32>(0u, 0u);
    var moved = false;
    if (c > 0u) {
        let f_left = edge_flux_x(c - 1u, r);
        if (f_left.x != 0u || f_left.y != 0u) {
            delta = u64_add(delta, f_left);
            moved = true;
        }
    }
    if (c + 1u < params.width) {
        let f_right = edge_flux_x(c, r);
        if (f_right.x != 0u || f_right.y != 0u) {
            delta = u64_sub(delta, f_right);
            moved = true;
        }
    }
    if (r > 0u) {
        let f_up = edge_flux_z(c, r - 1u);
        if (f_up.x != 0u || f_up.y != 0u) {
            delta = u64_add(delta, f_up);
            moved = true;
        }
    }
    if (r + 1u < params.height) {
        let f_down = edge_flux_z(c, r);
        if (f_down.x != 0u || f_down.y != 0u) {
            delta = u64_sub(delta, f_down);
            moved = true;
        }
    }
    if (moved) {
        atomicStore(&pass_moved[params.pass_index], 1u);
    }
    let raw = u64_add(i64_from_i32(cur), delta);
    let min_v = i64_from_i32(params.min_mm);
    let max_v = i64_from_i32(params.max_mm);
    var clamped = raw;
    if (i64_lt(clamped, min_v)) {
        clamped = min_v;
    } else if (i64_lt(max_v, clamped)) {
        clamped = max_v;
    }
    heights_out[idx] = bitcast<i32>(clamped.x);
}
