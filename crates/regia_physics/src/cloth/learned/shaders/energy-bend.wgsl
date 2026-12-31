// SPDX-License-Identifier: MPL-2.0
// Interior dihedral bending gradients with rest angle theta_0 and degenerate skip < 1e-6,
// accumulated into signed 64-bit Q31.32 dual-atomic<u32> buffers (spec 55 §§ 11.3, 11.4).

const FLAG_NON_FINITE: u32 = 1u;
const FLAG_ACCUM_CLAMPED: u32 = 4u;
const Q31_32_CLAMP_MAX: f32 = 1048576.0;
const BEND_DEGENERATE_EPS: f32 = 1e-6;

struct EnergyParams {
    counts0: vec4<u32>,
    counts1: vec4<u32>,
    gravity_inv_dt_sq: vec4<f32>,
    scalar_params: vec4<f32>,
};

struct HingeElem {
    indices: vec4<u32>,
    params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: EnergyParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> hinges: array<HingeElem>;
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
fn energy_bend(@builtin(global_invocation_id) gid: vec3<u32>) {
    let h = gid.x;
    if (h >= params.counts0.z) {
        return;
    }

    let idx = hinges[h].indices;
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

    let a = x2 - x0;
    let b = x3 - x0;
    let c = x3 - x1;
    let d = x2 - x1;
    let e = x3 - x2;
    let l = length(e);
    let n1 = cross(a, b);
    let n2 = cross(c, d);
    let n1_sq = dot(n1, n1);
    let n2_sq = dot(n2, n2);

    if (l < BEND_DEGENERATE_EPS
        || sqrt(n1_sq) < BEND_DEGENERATE_EPS
        || sqrt(n2_sq) < BEND_DEGENERATE_EPS
        || length(a) < BEND_DEGENERATE_EPS
        || length(b) < BEND_DEGENERATE_EPS
        || length(c) < BEND_DEGENERATE_EPS
        || length(d) < BEND_DEGENERATE_EPS)
    {
        return;
    }

    let hp = hinges[h].params;
    let l_rest = hp.x;
    let theta0 = hp.y;
    let edge_ke = hp.z;

    let theta = atan2(dot(cross(n1, n2), e) / l, dot(n1, n2));
    let diff = theta - theta0;
    let delta_theta = atan2(sin(diff), cos(diff));
    let d_e_dtheta = edge_ke * l_rest * delta_theta;

    let inv_n1 = 1.0 / n1_sq;
    let inv_n2 = 1.0 / n2_sq;
    let inv_l_n1 = inv_n1 / l;
    let inv_l_n2 = inv_n2 / l;

    let g0 = d_e_dtheta * (-(l * inv_n1) * n1);
    let g1 = d_e_dtheta * (-(l * inv_n2) * n2);
    let g2 = d_e_dtheta * ((dot(b, e) * inv_l_n1) * n1 + (dot(c, e) * inv_l_n2) * n2);
    let g3 = d_e_dtheta * (-(dot(a, e) * inv_l_n1) * n1 - (dot(d, e) * inv_l_n2) * n2);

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
