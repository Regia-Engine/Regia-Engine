// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics pre-solve velocity snapshot (`docs/specs/146-gpu-physics.md` § 2, § 4 item 4).
// Uses 4 storage buffers, workgroup size 64.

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
@group(0) @binding(1) var<storage, read> linear_velocities: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> angular_velocities: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> prev_linear_vel: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> prev_angular_vel: array<vec4<f32>>;

@compute @workgroup_size(64)
fn snapshot_velocities(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    let stride = nwg.x * 64u;
    for (var i = gid.x; i < params.body_count; i = i + stride) {
        prev_linear_vel[i] = linear_velocities[i];
        prev_angular_vel[i] = angular_velocities[i];
    }
}
