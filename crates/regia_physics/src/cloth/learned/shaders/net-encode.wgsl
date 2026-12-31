// SPDX-License-Identifier: MPL-2.0
// Input stage of the learned cloth optimizer (spec 55 § 11.4, stages 0 to 3): nine soft-clipped
// input channels per vertex, `input_encoder.0` with SiLU, `input_encoder.2`, then `block.norm1`.
// `feat_x` keeps the residual stream and `feat_h` the normalized features that the neighbor mean
// of the next pass reads. Intermediates live in storage rows: no function-local arrays.

const FLAG_NON_FINITE: u32 = 1u;
const NS_FLAGS_ITER: u32 = 4u;
const NS_RMS_BITS: u32 = 8u;
const NS_PREV_LOG_SCALE: u32 = 12u;
const OFF_INPUT_ENCODER_0_WEIGHT: u32 = 0u;
const OFF_INPUT_ENCODER_0_BIAS: u32 = 864u;
const OFF_INPUT_ENCODER_2_WEIGHT: u32 = 960u;
const OFF_INPUT_ENCODER_2_BIAS: u32 = 10176u;
const OFF_BLOCK_NORM1_WEIGHT: u32 = 10272u;
const OFF_BLOCK_NORM1_BIAS: u32 = 10368u;
const HIDDEN: u32 = 96u;
const INPUTS: u32 = 9u;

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

struct NetHistory {
    prev_grad: vec4<f32>,
    prev_update: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: NetParams;
@group(0) @binding(1) var<storage, read> grad: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> vertex_static: array<VertexStatic>;
@group(0) @binding(3) var<storage, read> history: array<NetHistory>;
@group(0) @binding(4) var<storage, read_write> net_state: array<atomic<u32>>;
@group(0) @binding(5) var<storage, read> weights: array<f32>;
@group(0) @binding(6) var<storage, read_write> feat_x: array<f32>;
@group(0) @binding(7) var<storage, read_write> feat_h: array<f32>;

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

fn soft_clip(u: vec3<f32>) -> vec3<f32> {
    return 10.0 * tanh(clamp(u * 0.1, vec3<f32>(-20.0), vec3<f32>(20.0)));
}

@compute @workgroup_size(64, 1, 1)
fn net_encode(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts.x) {
        return;
    }
    let row = i * HIDDEN;

    // Stage 0: a pinned vertex feeds zeros on all nine channels.
    var in_g = vec3<f32>(0.0);
    var in_pg = vec3<f32>(0.0);
    var in_pu = vec3<f32>(0.0);
    if (vertex_static[i].flags_layer.x == 0u) {
        let inv_rms = 1.0 / bitcast<f32>(atomicLoad(&net_state[NS_RMS_BITS]));
        let prev_scale = exp(vec3<f32>(
            bitcast<f32>(atomicLoad(&net_state[NS_PREV_LOG_SCALE])),
            bitcast<f32>(atomicLoad(&net_state[NS_PREV_LOG_SCALE + 1u])),
            bitcast<f32>(atomicLoad(&net_state[NS_PREV_LOG_SCALE + 2u]))));
        in_g = soft_clip(grad[i].xyz * inv_rms);
        in_pg = soft_clip(history[i].prev_grad.xyz * inv_rms);
        in_pu = soft_clip(history[i].prev_update.xyz / prev_scale);
    }
    let q_g = vec3<f32>(quant(in_g.x), quant(in_g.y), quant(in_g.z));
    let q_pg = vec3<f32>(quant(in_pg.x), quant(in_pg.y), quant(in_pg.z));
    let q_pu = vec3<f32>(quant(in_pu.x), quant(in_pu.y), quant(in_pu.z));

    // Stage 1: Linear(9, 96) and SiLU, kept in this vertex's `feat_h` row until stage 2 has read it.
    for (var k = 0u; k < HIDDEN; k += 1u) {
        let w = OFF_INPUT_ENCODER_0_WEIGHT + k * INPUTS;
        var acc = weight(OFF_INPUT_ENCODER_0_BIAS + k);
        acc += weight(w) * q_g.x + weight(w + 1u) * q_g.y + weight(w + 2u) * q_g.z;
        acc += weight(w + 3u) * q_pg.x + weight(w + 4u) * q_pg.y + weight(w + 5u) * q_pg.z;
        acc += weight(w + 6u) * q_pu.x + weight(w + 7u) * q_pu.y + weight(w + 8u) * q_pu.z;
        feat_h[row + k] = silu(acc);
    }

    // Stage 2: Linear(96, 96) into the residual stream.
    for (var k = 0u; k < HIDDEN; k += 1u) {
        let w = OFF_INPUT_ENCODER_2_WEIGHT + k * HIDDEN;
        var acc = weight(OFF_INPUT_ENCODER_2_BIAS + k);
        for (var c = 0u; c < HIDDEN; c += 1u) {
            acc += weight(w + c) * quant(feat_h[row + c]);
        }
        feat_x[row + k] = acc;
    }

    // Stage 3: LayerNorm with population variance, written over the stage 1 values.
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
        feat_h[row + k] = (feat_x[row + k] - mean) * inv_std * weight(OFF_BLOCK_NORM1_WEIGHT + k)
            + weight(OFF_BLOCK_NORM1_BIAS + k);
    }
}
