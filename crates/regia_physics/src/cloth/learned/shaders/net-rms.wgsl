// SPDX-License-Identifier: MPL-2.0
// Gradient scale of the learned cloth optimizer (spec 55 § 11.4): the root mean square of the
// free-vertex gradient, reduced in two order-independent passes. `rms_max` takes the largest
// absolute component with an integer atomic maximum over the bit pattern of positive floats;
// `rms_sum` adds the squared gradient, scaled by that maximum, into one signed Q31.32 word pair.

const FLAG_NON_FINITE: u32 = 1u;
const FLAG_ACCUM_CLAMPED: u32 = 4u;
const NS_FLAGS_ITER: u32 = 4u;
const NS_GMAX_BITS: u32 = 5u;
const NS_RMS_SUM_LO: u32 = 6u;
const NS_RMS_SUM_HI: u32 = 7u;
const NS_RMS_BITS: u32 = 8u;
const NS_RESIDUAL_BITS: u32 = 15u;
const NS_HSUM: u32 = 224u;
const HSUM_WORDS: u32 = 192u;
const Q31_32_CLAMP_MAX: f32 = 1048576.0;

struct NetParams {
    counts: vec4<u32>,
    scalars0: vec4<f32>,
    scalars1: vec4<f32>,
    scalars2: vec4<f32>,
    log_scale_init: vec4<f32>,
};

struct VertexStatic {
    phys: vec4<f32>,
    flags_layer: vec4<u32>,
};

@group(0) @binding(0) var<uniform> params: NetParams;
@group(0) @binding(1) var<storage, read> grad: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> vertex_static: array<VertexStatic>;
@group(0) @binding(3) var<storage, read_write> net_state: array<atomic<u32>>;

fn is_non_finite(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u;
}

fn is_non_finite_vec3(v: vec3<f32>) -> bool {
    return is_non_finite(v.x) || is_non_finite(v.y) || is_non_finite(v.z);
}

fn encode_q31_32(v: f32) -> vec2<u32> {
    if (is_non_finite(v)) {
        atomicOr(&net_state[NS_FLAGS_ITER], FLAG_NON_FINITE);
        return vec2<u32>(0u, 0u);
    }
    let abs_v = abs(v);
    if (abs_v > Q31_32_CLAMP_MAX) {
        atomicOr(&net_state[NS_FLAGS_ITER], FLAG_ACCUM_CLAMPED);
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
    return vec2<u32>(select(lo_u, neg_lo, is_neg), select(hi_u, neg_hi, is_neg));
}

fn add_state_q31_32(word_base: u32, v: f32) {
    let enc = encode_q31_32(v);
    let old_lo = atomicAdd(&net_state[word_base], enc.x);
    let carry = select(0u, 1u, (old_lo + enc.x) < old_lo);
    atomicAdd(&net_state[word_base + 1u], enc.y + carry);
}

fn decode_q31_32(lo: u32, hi: u32) -> f32 {
    let is_neg = (hi >> 31u) != 0u;
    let neg_lo = (~lo) + 1u;
    let neg_hi = (~hi) + select(0u, 1u, neg_lo == 0u);
    let m_lo = select(lo, neg_lo, is_neg);
    let m_hi = select(hi, neg_hi, is_neg);
    let mag = f32(m_hi) + f32(m_lo >> 16u) * 1.52587890625e-5 + f32(m_lo & 0xFFFFu) * 2.3283064365386963e-10;
    return select(mag, -mag, is_neg);
}

// Zeroes the per-iteration reduction words. One invocation does the work.
@compute @workgroup_size(64, 1, 1)
fn net_clear(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x != 0u) {
        return;
    }
    atomicStore(&net_state[NS_FLAGS_ITER], 0u);
    atomicStore(&net_state[NS_GMAX_BITS], 0u);
    atomicStore(&net_state[NS_RMS_SUM_LO], 0u);
    atomicStore(&net_state[NS_RMS_SUM_HI], 0u);
    for (var w = 0u; w < HSUM_WORDS; w += 1u) {
        atomicStore(&net_state[NS_HSUM + w], 0u);
    }
}

@compute @workgroup_size(64, 1, 1)
fn rms_max(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    if (vertex_static[i].flags_layer.x != 0u) {
        return;
    }
    let g = grad[i].xyz;
    if (is_non_finite_vec3(g)) {
        atomicOr(&net_state[NS_FLAGS_ITER], FLAG_NON_FINITE);
        return;
    }
    let largest = max(abs(g.x), max(abs(g.y), abs(g.z)));
    atomicMax(&net_state[NS_GMAX_BITS], bitcast<u32>(largest));
}

@compute @workgroup_size(64, 1, 1)
fn rms_sum(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    if (vertex_static[i].flags_layer.x != 0u) {
        return;
    }
    let g_max = bitcast<f32>(atomicLoad(&net_state[NS_GMAX_BITS]));
    if (g_max <= 0.0) {
        return;
    }
    let g = grad[i].xyz;
    if (is_non_finite_vec3(g)) {
        return;
    }
    let u = g / g_max;
    add_state_q31_32(NS_RMS_SUM_LO, dot(u, u));
}

// Decodes the sum and stores the scale (with the epsilon of the weight file) and the residual
// (without it) as f32 bit patterns. One invocation does the work.
@compute @workgroup_size(64, 1, 1)
fn rms_finish(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x != 0u) {
        return;
    }
    let g_max = bitcast<f32>(atomicLoad(&net_state[NS_GMAX_BITS]));
    let total = decode_q31_32(atomicLoad(&net_state[NS_RMS_SUM_LO]), atomicLoad(&net_state[NS_RMS_SUM_HI]));
    let denom = 3.0 * f32(max(params.counts.y, 1u));
    let mean_sq = g_max * g_max * (total / denom);
    let rms = sqrt(mean_sq + params.scalars0.z);
    let residual = sqrt(mean_sq);
    if (is_non_finite(rms)) {
        atomicOr(&net_state[NS_FLAGS_ITER], FLAG_NON_FINITE);
    }
    atomicStore(&net_state[NS_RMS_BITS], bitcast<u32>(rms));
    atomicStore(&net_state[NS_RESIDUAL_BITS], bitcast<u32>(residual));
}
