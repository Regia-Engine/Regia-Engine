// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics Jacobi delta accumulator clear and per-body average apply
// (`docs/specs/146-gpu-physics.md` § 2, § 4 item 4; ADR-15690, ADR-15786).
// Uses 4 storage buffers, workgroup size 64. Instant early-out when no contacts overflowed.

struct NarrowSolveUniform {
    body_count: u32,
    max_manifolds: u32,
    max_impulses: u32,
    max_gs_colors: u32,
    h: f32,
    inv_h: f32,
    compliance: f32,
    friction: f32,
    post_integrate: u32,
    _reserved0: u32,
    frame_lo: u32,
    frame_hi: u32,
    max_dyn_pairs: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    _pad0: u32,
}

@group(0) @binding(0) var<uniform> params: NarrowSolveUniform;
@group(0) @binding(1) var<storage, read_write> jacobi_accum: array<u32>;
@group(0) @binding(2) var<storage, read_write> linear_velocities: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> angular_velocities: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> color_buf: array<u32>;

const JACOBI_COUNT_IDX: u32 = 102u;

@compute @workgroup_size(128)
fn jacobi_clear(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    if color_buf[JACOBI_COUNT_IDX] == 0u {
        return;
    }
    let stride = nwg.x * 128u;
    for (var i = gid.x; i < params.body_count; i = i + stride) {
        let base = i * 8u;
        for (var k = 0u; k < 8u; k = k + 1u) {
            jacobi_accum[base + k] = 0u;
        }
    }
}

@compute @workgroup_size(128)
fn jacobi_apply(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    if color_buf[JACOBI_COUNT_IDX] == 0u {
        return;
    }
    let stride = nwg.x * 128u;
    for (var i = gid.x; i < params.body_count; i = i + stride) {
        let base = i * 8u;
        let cnt = jacobi_accum[base + 6u];
        if cnt == 0u {
            continue;
        }
        let inv_cnt = 1.0 / f32(cnt);
        let dv = vec3<f32>(
            bitcast<f32>(jacobi_accum[base + 0u]),
            bitcast<f32>(jacobi_accum[base + 1u]),
            bitcast<f32>(jacobi_accum[base + 2u]),
        ) * inv_cnt;
        let dw = vec3<f32>(
            bitcast<f32>(jacobi_accum[base + 3u]),
            bitcast<f32>(jacobi_accum[base + 4u]),
            bitcast<f32>(jacobi_accum[base + 5u]),
        ) * inv_cnt;
        linear_velocities[i] = vec4<f32>(linear_velocities[i].xyz + dv, 0.0);
        angular_velocities[i] = vec4<f32>(angular_velocities[i].xyz + dw, 0.0);
        // Zero touched slots in-place so the next iteration does not need a separate clear pass.
        for (var k = 0u; k < 7u; k = k + 1u) {
            jacobi_accum[base + k] = 0u;
        }
    }
}
