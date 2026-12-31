// SPDX-License-Identifier: MPL-2.0
// Clears the Q31.32 dual-atomic<u32> vertex gradient accumulator and status words before
// dispatching incremental-potential energy and contact gradient passes (spec 55 §§ 11.2, 11.4).

struct EnergyParams {
    counts0: vec4<u32>,
    counts1: vec4<u32>,
    gravity_inv_dt_sq: vec4<f32>,
    scalar_params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: EnergyParams;
@group(0) @binding(1) var<storage, read_write> grad_acc: array<atomic<u32>>;
@group(0) @binding(2) var<storage, read_write> status: array<atomic<u32>>;

@compute @workgroup_size(64, 1, 1)
fn clear_energy(@builtin(global_invocation_id) gid: vec3<u32>) {
    let idx = gid.x;
    if (idx < 4u) {
        atomicStore(&status[idx], 0u);
    }
    let total_words = params.counts0.x * 6u;
    if (idx < total_words) {
        atomicStore(&grad_acc[idx], 0u);
    }
}
