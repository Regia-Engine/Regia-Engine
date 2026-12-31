// SPDX-License-Identifier: MPL-2.0
// Message-passing block and direction head of the learned cloth optimizer (spec 55 § 11.4, stages
// 4 to 10). `net_message` gathers each vertex's neighbor mean from the compressed adjacency rows
// with signed Q31.32 integer sums (the same numbers in any neighbor order), applies
// `block.msg_proj` and `block.norm2`. `net_mlp` runs the 96-384-96 MLP with tanh-GELU, the output
// norm, adds the normalized row to the global Q31.32 sum for the scale head, and evaluates the
// direction head. Each vertex owns a 480-float scratch row: columns 0..96 hold the current
// normalized vector, 96..480 the hidden layer. No function-local arrays.

const FLAG_NON_FINITE: u32 = 1u;
const FLAG_ACCUM_CLAMPED: u32 = 4u;
const NS_FLAGS_ITER: u32 = 4u;
const NS_HSUM: u32 = 224u;
const OFF_BLOCK_MSG_PROJ_WEIGHT: u32 = 10464u;
const OFF_BLOCK_MSG_PROJ_BIAS: u32 = 19680u;
const OFF_BLOCK_NORM2_WEIGHT: u32 = 19776u;
const OFF_BLOCK_NORM2_BIAS: u32 = 19872u;
const OFF_BLOCK_MLP_0_WEIGHT: u32 = 19968u;
const OFF_BLOCK_MLP_0_BIAS: u32 = 56832u;
const OFF_BLOCK_MLP_2_WEIGHT: u32 = 57216u;
const OFF_BLOCK_MLP_2_BIAS: u32 = 94080u;
const OFF_OUTPUT_NORM_WEIGHT: u32 = 94176u;
const OFF_OUTPUT_NORM_BIAS: u32 = 94272u;
const OFF_DIRECTION_HEAD_0_WEIGHT: u32 = 94368u;
const OFF_DIRECTION_HEAD_0_BIAS: u32 = 103584u;
const OFF_DIRECTION_HEAD_2_WEIGHT: u32 = 103680u;
const OFF_DIRECTION_HEAD_2_BIAS: u32 = 103968u;
const HIDDEN: u32 = 96u;
const MLP_HIDDEN: u32 = 384u;
const SCRATCH_STRIDE: u32 = 480u;
const Q31_32_CLAMP_MAX: f32 = 1048576.0;

struct NetParams {
    counts: vec4<u32>,
    scalars0: vec4<f32>,
    scalars1: vec4<f32>,
    scalars2: vec4<f32>,
    log_scale_init: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: NetParams;
@group(0) @binding(1) var<storage, read_write> feat_x: array<f32>;
@group(0) @binding(2) var<storage, read> feat_h: array<f32>;
@group(0) @binding(3) var<storage, read_write> scratch: array<f32>;
@group(0) @binding(4) var<storage, read> adjacency: array<u32>;
@group(0) @binding(5) var<storage, read> weights: array<f32>;
@group(0) @binding(6) var<storage, read_write> net_state: array<atomic<u32>>;
@group(0) @binding(7) var<storage, read_write> direction: array<vec4<f32>>;

fn is_non_finite(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u;
}

fn is_non_finite_vec3(v: vec3<f32>) -> bool {
    return is_non_finite(v.x) || is_non_finite(v.y) || is_non_finite(v.z);
}

// Weight fetch and matmul-input rounding. The half-precision variant of this file swaps the
// `weights` element type and the bodies of these two functions; everything else stays f32.
fn weight(idx: u32) -> f32 {
    return weights[idx];
}

fn quant(x: f32) -> f32 {
    return x;
}

fn silu(x: f32) -> f32 {
    return x / (1.0 + exp(min(-x, 80.0)));
}

fn gelu_tanh(z: f32) -> f32 {
    let inner = 0.7978845608028654 * (z + 0.044715 * z * z * z);
    return 0.5 * z * (1.0 + tanh(clamp(inner, -20.0, 20.0)));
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

// LayerNorm of this vertex's `feat_x` row into scratch columns 0..96, with the gain and bias
// tensors at the given offsets.
fn norm_row_to_scratch(row: u32, srow: u32, gain_off: u32, bias_off: u32) {
    var mean = 0.0;
    for (var k = 0u; k < HIDDEN; k += 1u) {
        mean += feat_x[row + k];
    }
    mean = mean / f32(HIDDEN);
    var variance = 0.0;
    for (var k = 0u; k < HIDDEN; k += 1u) {
        let d = feat_x[row + k] - mean;
        variance += d * d;
    }
    variance = variance / f32(HIDDEN);
    if (is_non_finite(mean) || is_non_finite(variance)) {
        atomicOr(&net_state[NS_FLAGS_ITER], FLAG_NON_FINITE);
    }
    let inv_std = 1.0 / sqrt(variance + params.scalars0.w);
    for (var k = 0u; k < HIDDEN; k += 1u) {
        scratch[srow + k] = (feat_x[row + k] - mean) * inv_std * weight(gain_off + k) + weight(bias_off + k);
    }
}

@compute @workgroup_size(64, 1, 1)
fn net_message(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    let row = i * HIDDEN;
    let srow = i * SCRATCH_STRIDE;
    let first = adjacency[i];
    let last = adjacency[i + 1u];
    let inv_degree = 1.0 / f32(max(last - first, 1u));

    // Stage 4: neighbor mean per channel; a vertex without neighbors reads zero.
    for (var c = 0u; c < HIDDEN; c += 1u) {
        var sum_lo = 0u;
        var sum_hi = 0u;
        for (var n = first; n < last; n += 1u) {
            let enc = encode_q31_32(feat_h[adjacency[n] * HIDDEN + c]);
            let next_lo = sum_lo + enc.x;
            sum_hi = sum_hi + enc.y + select(0u, 1u, next_lo < sum_lo);
            sum_lo = next_lo;
        }
        scratch[srow + c] = decode_q31_32(sum_lo, sum_hi) * inv_degree;
    }

    // Stage 5: residual message projection.
    for (var k = 0u; k < HIDDEN; k += 1u) {
        let w = OFF_BLOCK_MSG_PROJ_WEIGHT + k * HIDDEN;
        var acc = weight(OFF_BLOCK_MSG_PROJ_BIAS + k);
        for (var c = 0u; c < HIDDEN; c += 1u) {
            acc += weight(w + c) * quant(scratch[srow + c]);
        }
        feat_x[row + k] = feat_x[row + k] + acc;
    }

    // Stage 6.
    norm_row_to_scratch(row, srow, OFF_BLOCK_NORM2_WEIGHT, OFF_BLOCK_NORM2_BIAS);
}

@compute @workgroup_size(64, 1, 1)
fn net_mlp(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    let row = i * HIDDEN;
    let srow = i * SCRATCH_STRIDE;
    let hrow = srow + HIDDEN;

    // Stage 7: Linear(96, 384) and tanh-GELU.
    for (var m = 0u; m < MLP_HIDDEN; m += 1u) {
        let w = OFF_BLOCK_MLP_0_WEIGHT + m * HIDDEN;
        var acc = weight(OFF_BLOCK_MLP_0_BIAS + m);
        for (var c = 0u; c < HIDDEN; c += 1u) {
            acc += weight(w + c) * quant(scratch[srow + c]);
        }
        scratch[hrow + m] = gelu_tanh(acc);
    }

    // Stage 8: residual Linear(384, 96).
    for (var k = 0u; k < HIDDEN; k += 1u) {
        let w = OFF_BLOCK_MLP_2_WEIGHT + k * MLP_HIDDEN;
        var acc = weight(OFF_BLOCK_MLP_2_BIAS + k);
        for (var m = 0u; m < MLP_HIDDEN; m += 1u) {
            acc += weight(w + m) * quant(scratch[hrow + m]);
        }
        feat_x[row + k] = feat_x[row + k] + acc;
    }

    // Stage 9: output norm; the row also joins the global sum of the scale head.
    norm_row_to_scratch(row, srow, OFF_OUTPUT_NORM_WEIGHT, OFF_OUTPUT_NORM_BIAS);
    for (var k = 0u; k < HIDDEN; k += 1u) {
        add_state_q31_32(NS_HSUM + 2u * k, scratch[srow + k]);
    }

    // Stage 10: direction head. The hidden layer reuses the first 96 hidden columns.
    for (var k = 0u; k < HIDDEN; k += 1u) {
        let w = OFF_DIRECTION_HEAD_0_WEIGHT + k * HIDDEN;
        var acc = weight(OFF_DIRECTION_HEAD_0_BIAS + k);
        for (var c = 0u; c < HIDDEN; c += 1u) {
            acc += weight(w + c) * quant(scratch[srow + c]);
        }
        scratch[hrow + k] = silu(acc);
    }
    var d = vec3<f32>(
        weight(OFF_DIRECTION_HEAD_2_BIAS),
        weight(OFF_DIRECTION_HEAD_2_BIAS + 1u),
        weight(OFF_DIRECTION_HEAD_2_BIAS + 2u));
    for (var c = 0u; c < HIDDEN; c += 1u) {
        let v = quant(scratch[hrow + c]);
        d += v * vec3<f32>(
            weight(OFF_DIRECTION_HEAD_2_WEIGHT + c),
            weight(OFF_DIRECTION_HEAD_2_WEIGHT + HIDDEN + c),
            weight(OFF_DIRECTION_HEAD_2_WEIGHT + 2u * HIDDEN + c));
    }
    if (is_non_finite_vec3(d)) {
        atomicOr(&net_state[NS_FLAGS_ITER], FLAG_NON_FINITE);
    }
    direction[i] = vec4<f32>(tanh(clamp(d, vec3<f32>(-20.0), vec3<f32>(20.0))), 0.0);
}
