// SPDX-License-Identifier: MPL-2.0
// Scale head of the learned cloth optimizer (spec 55 § 11.4, stage 11): the mean of the output
// features over every vertex of the garment (decoded from the Q31.32 sums), Linear(96, 96), SiLU,
// Linear(96, 3), then the bounded log-scale increment `2 * tanh(z / 2) - 1` and the clamped
// candidate log scale of spec 55 § 11.2. One invocation does the work; its vectors live in
// `net_state` words.

const FLAG_NON_FINITE: u32 = 1u;
const NS_FLAGS_ITER: u32 = 4u;
const NS_LOG_SCALE: u32 = 9u;
const NS_PREV_LOG_SCALE: u32 = 12u;
const NS_INCREMENT: u32 = 17u;
const NS_HMEAN: u32 = 32u;
const NS_SCALE_HIDDEN: u32 = 128u;
const NS_HSUM: u32 = 224u;
const OFF_SCALE_HEAD_0_WEIGHT: u32 = 103971u;
const OFF_SCALE_HEAD_0_BIAS: u32 = 113187u;
const OFF_SCALE_HEAD_2_WEIGHT: u32 = 113283u;
const OFF_SCALE_HEAD_2_BIAS: u32 = 113571u;
const HIDDEN: u32 = 96u;

struct NetParams {
    counts: vec4<u32>,
    scalars0: vec4<f32>,
    scalars1: vec4<f32>,
    scalars2: vec4<f32>,
    log_scale_init: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: NetParams;
@group(0) @binding(1) var<storage, read> weights: array<f32>;
@group(0) @binding(2) var<storage, read_write> net_state: array<atomic<u32>>;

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

fn decode_q31_32(lo: u32, hi: u32) -> f32 {
    let is_neg = (hi >> 31u) != 0u;
    let neg_lo = (~lo) + 1u;
    let neg_hi = (~hi) + select(0u, 1u, neg_lo == 0u);
    let m_lo = select(lo, neg_lo, is_neg);
    let m_hi = select(hi, neg_hi, is_neg);
    let mag = f32(m_hi) + f32(m_lo >> 16u) * 1.52587890625e-5 + f32(m_lo & 0xFFFFu) * 2.3283064365386963e-10;
    return select(mag, -mag, is_neg);
}

@compute @workgroup_size(64, 1, 1)
fn net_scale(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x != 0u) {
        return;
    }
    let inv_n = 1.0 / f32(max(params.counts.x, 1u));
    for (var k = 0u; k < HIDDEN; k += 1u) {
        let lo = atomicLoad(&net_state[NS_HSUM + 2u * k]);
        let hi = atomicLoad(&net_state[NS_HSUM + 2u * k + 1u]);
        atomicStore(&net_state[NS_HMEAN + k], bitcast<u32>(decode_q31_32(lo, hi) * inv_n));
    }
    for (var k = 0u; k < HIDDEN; k += 1u) {
        let w = OFF_SCALE_HEAD_0_WEIGHT + k * HIDDEN;
        var acc = weight(OFF_SCALE_HEAD_0_BIAS + k);
        for (var c = 0u; c < HIDDEN; c += 1u) {
            acc += weight(w + c) * quant(bitcast<f32>(atomicLoad(&net_state[NS_HMEAN + c])));
        }
        atomicStore(&net_state[NS_SCALE_HIDDEN + k], bitcast<u32>(silu(acc)));
    }
    for (var a = 0u; a < 3u; a += 1u) {
        let w = OFF_SCALE_HEAD_2_WEIGHT + a * HIDDEN;
        var z = weight(OFF_SCALE_HEAD_2_BIAS + a);
        for (var c = 0u; c < HIDDEN; c += 1u) {
            z += weight(w + c) * quant(bitcast<f32>(atomicLoad(&net_state[NS_SCALE_HIDDEN + c])));
        }
        let increment = 2.0 * tanh(clamp(0.5 * z, -20.0, 20.0)) - 1.0;
        if (is_non_finite(z) || is_non_finite(increment)) {
            atomicOr(&net_state[NS_FLAGS_ITER], FLAG_NON_FINITE);
        }
        let previous = bitcast<f32>(atomicLoad(&net_state[NS_PREV_LOG_SCALE + a]));
        let log_scale = clamp(previous + increment, params.scalars1.x, params.scalars1.y);
        atomicStore(&net_state[NS_INCREMENT + a], bitcast<u32>(increment));
        atomicStore(&net_state[NS_LOG_SCALE + a], bitcast<u32>(log_scale));
    }
}
