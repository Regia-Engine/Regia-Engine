// SPDX-License-Identifier: MPL-2.0
// Resolves signed 64-bit Q31.32 dual-atomic<u32> gradient accumulators to vec4<f32> and zeroes
// gradients of pinned vertices (spec 55 §§ 11.2, 11.4).

struct EnergyParams {
    counts0: vec4<u32>,
    counts1: vec4<u32>,
    gravity_inv_dt_sq: vec4<f32>,
    scalar_params: vec4<f32>,
};

struct VertexStatic {
    phys: vec4<f32>,
    flags_layer: vec4<u32>,
};

@group(0) @binding(0) var<uniform> params: EnergyParams;
@group(0) @binding(1) var<storage, read> vertex_static: array<VertexStatic>;
@group(0) @binding(2) var<storage, read_write> grad_acc: array<atomic<u32>>;
@group(0) @binding(3) var<storage, read_write> grad_out: array<vec4<f32>>;

fn decode_q31_32(lo: u32, hi: u32) -> f32 {
    let is_neg = (hi >> 31u) != 0u;
    let neg_lo = (~lo) + 1u;
    let neg_hi = (~hi) + select(0u, 1u, neg_lo == 0u);
    let m_lo = select(lo, neg_lo, is_neg);
    let m_hi = select(hi, neg_hi, is_neg);
    let mag = f32(m_hi)
        + f32(m_lo >> 16u) * 1.52587890625e-5
        + f32(m_lo & 0xFFFFu) * 2.3283064365386963e-10;
    return select(mag, -mag, is_neg);
}

@compute @workgroup_size(64, 1, 1)
fn resolve_grad(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.counts0.x) {
        return;
    }

    if (vertex_static[i].flags_layer.x != 0u) {
        grad_out[i] = vec4<f32>(0.0, 0.0, 0.0, 0.0);
        return;
    }

    let base = i * 6u;
    let gx = decode_q31_32(atomicLoad(&grad_acc[base]), atomicLoad(&grad_acc[base + 1u]));
    let gy = decode_q31_32(atomicLoad(&grad_acc[base + 2u]), atomicLoad(&grad_acc[base + 3u]));
    let gz = decode_q31_32(atomicLoad(&grad_acc[base + 4u]), atomicLoad(&grad_acc[base + 5u]));
    grad_out[i] = vec4<f32>(gx, gy, gz, 0.0);
}
