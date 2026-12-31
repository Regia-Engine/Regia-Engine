// SPDX-License-Identifier: MPL-2.0
// Volumetric Stable Neo-Hookean tetrahedral gradients (Smith et al. 2018),
// accumulated into signed 64-bit Q31.32 dual-atomic<u32> buffers (spec 55 §§ 11.3, 11.4).

const FLAG_NON_FINITE: u32 = 1u;
const FLAG_ACCUM_CLAMPED: u32 = 4u;
const Q31_32_CLAMP_MAX: f32 = 1048576.0;

struct EnergyParams {
    counts0: vec4<u32>,
    counts1: vec4<u32>,
    gravity_inv_dt_sq: vec4<f32>,
    scalar_params: vec4<f32>,
};

struct TetElem {
    indices: vec4<u32>,
    dm_col0_vol: vec4<f32>,
    dm_col1_mu: vec4<f32>,
    dm_col2_lambda: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: EnergyParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> tets: array<TetElem>;
@group(0) @binding(3) var<storage, read_write> grad_acc: array<atomic<u32>>;
@group(0) @binding(4) var<storage, read_write> status: array<atomic<u32>>;

fn is_non_finite(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u;
}

fn is_non_finite_vec3(v: vec3<f32>) -> bool {
    return is_non_finite(v.x) || is_non_finite(v.y) || is_non_finite(v.z);
}

fn add_q31_32(word_base: u32, v: f32) {
    if (is_non_finite(v)) {
        atomicOr(&status[0u], FLAG_NON_FINITE);
        return;
    }
    let abs_v = abs(v);
    if (abs_v > Q31_32_CLAMP_MAX) {
        atomicOr(&status[0u], FLAG_ACCUM_CLAMPED);
    }
    let ax = min(abs_v, Q31_32_CLAMP_MAX);
    let whole = floor(ax);
    let frac = ax - whole;
    let scaled = frac * 65536.0;
    let f_hi = floor(scaled);
    let f_lo = round((scaled - f_hi) * 65536.0);
    let f_hi_u = u32(f_hi);
    let f_lo_u = u32(f_lo);
    let carry_mid = f_lo_u >> 16u;
    let f_lo_masked = f_lo_u & 0xFFFFu;
    let f_hi_total = f_hi_u + carry_mid;
    let carry_hi = f_hi_total >> 16u;
    let lo_u = ((f_hi_total & 0xFFFFu) << 16u) | f_lo_masked;
    let hi_u = u32(whole) + carry_hi;

    let is_neg = v < 0.0;
    let neg_lo = (~lo_u) + 1u;
    let neg_hi = (~hi_u) + select(0u, 1u, neg_lo == 0u);
    let val_lo = select(lo_u, neg_lo, is_neg);
    let val_hi = select(hi_u, neg_hi, is_neg);

    let old_lo = atomicAdd(&grad_acc[word_base], val_lo);
    let carry = select(0u, 1u, (old_lo + val_lo) < old_lo);
    atomicAdd(&grad_acc[word_base + 1u], val_hi + carry);
}

fn add_grad_vec3(v_idx: u32, g: vec3<f32>) {
    let base = v_idx * 6u;
    add_q31_32(base, g.x);
    add_q31_32(base + 2u, g.y);
    add_q31_32(base + 4u, g.z);
}

@compute @workgroup_size(64, 1, 1)
fn energy_tet(@builtin(global_invocation_id) gid: vec3<u32>) {
    let t = gid.x;
    if (t >= params.counts1.x) {
        return;
    }

    let idx = tets[t].indices;
    let i0 = idx.x;
    let i1 = idx.y;
    let i2 = idx.z;
    let i3 = idx.w;

    let x0 = positions[i0].xyz;
    let x1 = positions[i1].xyz;
    let x2 = positions[i2].xyz;
    let x3 = positions[i3].xyz;
    if (is_non_finite_vec3(x0)
        || is_non_finite_vec3(x1)
        || is_non_finite_vec3(x2)
        || is_non_finite_vec3(x3))
    {
        atomicOr(&status[0u], FLAG_NON_FINITE);
        return;
    }

    let c0 = tets[t].dm_col0_vol;
    let c1 = tets[t].dm_col1_mu;
    let c2 = tets[t].dm_col2_lambda;
    let vol = c0.w;
    let mu = c1.w;
    let lam = c2.w;
    if (vol <= 0.0 || lam <= 0.0) {
        return;
    }

    let s0 = x1 - x0;
    let s1 = x2 - x0;
    let s2 = x3 - x0;

    let f0 = s0 * c0.x + s1 * c0.y + s2 * c0.z;
    let f1 = s0 * c1.x + s1 * c1.y + s2 * c1.z;
    let f2 = s0 * c2.x + s1 * c2.y + s2 * c2.z;

    let cof0 = cross(f1, f2);
    let cof1 = cross(f2, f0);
    let cof2 = cross(f0, f1);
    let j_det = dot(f0, cof0);
    let alpha = 1.0 + mu / lam;
    let j_term = lam * (j_det - alpha);

    let p0 = mu * f0 + j_term * cof0;
    let p1 = mu * f1 + j_term * cof1;
    let p2 = mu * f2 + j_term * cof2;

    let g1 = vol * (p0 * c0.x + p1 * c1.x + p2 * c2.x);
    let g2 = vol * (p0 * c0.y + p1 * c1.y + p2 * c2.y);
    let g3 = vol * (p0 * c0.z + p1 * c1.z + p2 * c2.z);
    let g0 = -(g1 + g2 + g3);

    if (is_non_finite_vec3(g0)
        || is_non_finite_vec3(g1)
        || is_non_finite_vec3(g2)
        || is_non_finite_vec3(g3))
    {
        atomicOr(&status[0u], FLAG_NON_FINITE);
        return;
    }

    add_grad_vec3(i0, g0);
    add_grad_vec3(i1, g1);
    add_grad_vec3(i2, g2);
    add_grad_vec3(i3, g3);
}
