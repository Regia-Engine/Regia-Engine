// SPDX-License-Identifier: MPL-2.0
// Membrane stretch energy gradients with C^1 linear extension below det = 1e-20,
// accumulated into signed 64-bit Q31.32 dual-atomic<u32> buffers (spec 55 §§ 11.3, 11.4).

const FLAG_NON_FINITE: u32 = 1u;
const FLAG_ACCUM_CLAMPED: u32 = 4u;
const Q31_32_CLAMP_MAX: f32 = 1048576.0;
const STRETCH_DET_EPS: f32 = 1e-20;
const STRETCH_J0: f32 = 1e-10;

struct EnergyParams {
    counts0: vec4<u32>,
    counts1: vec4<u32>,
    gravity_inv_dt_sq: vec4<f32>,
    scalar_params: vec4<f32>,
};

struct TriangleElem {
    indices: vec4<u32>,
    dm_inv: vec4<f32>,
    mat: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: EnergyParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> triangles: array<TriangleElem>;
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
fn energy_stretch(@builtin(global_invocation_id) gid: vec3<u32>) {
    let t = gid.x;
    if (t >= params.counts0.y) {
        return;
    }

    let idx = triangles[t].indices;
    let i = idx.x;
    let j = idx.y;
    let k = idx.z;

    let xi = positions[i].xyz;
    let xj = positions[j].xyz;
    let xk = positions[k].xyz;
    if (is_non_finite_vec3(xi) || is_non_finite_vec3(xj) || is_non_finite_vec3(xk)) {
        atomicOr(&status[0u], FLAG_NON_FINITE);
        return;
    }

    let dm = triangles[t].dm_inv;
    let mat = triangles[t].mat;
    let area = mat.x;
    let mu = mat.y;
    let bulk = mat.z;

    let a = xj - xi;
    let b = xk - xi;
    let f0 = a * dm.x + b * dm.z;
    let f1 = a * dm.y + b * dm.w;

    let c = cross(f0, f1);
    let det = dot(c, c);

    var dpsi_ddet: f32;
    if (det >= STRETCH_DET_EPS) {
        let j_val = sqrt(det);
        dpsi_ddet = (bulk * (j_val - 1.0) - mu) / (2.0 * j_val);
    } else {
        dpsi_ddet = (bulk * (STRETCH_J0 - 1.0) - mu) / (2.0 * STRETCH_J0);
    }

    let g_f0 = area * (mu * f0 + (2.0 * dpsi_ddet) * cross(f1, c));
    let g_f1 = area * (mu * f1 + (2.0 * dpsi_ddet) * cross(c, f0));

    let g_j = g_f0 * dm.x + g_f1 * dm.y;
    let g_k = g_f0 * dm.z + g_f1 * dm.w;
    let g_i = -(g_j + g_k);

    if (is_non_finite_vec3(g_i) || is_non_finite_vec3(g_j) || is_non_finite_vec3(g_k)) {
        atomicOr(&status[0u], FLAG_NON_FINITE);
        return;
    }

    add_grad_vec3(i, g_i);
    add_grad_vec3(j, g_j);
    add_grad_vec3(k, g_k);
}
