// SPDX-License-Identifier: MPL-2.0
// Zero-readback instanced rigid-body debris draw from GPU pose buffers
// (docs/specs/146-gpu-physics.md § 7, ADR-15690, ADR-15780).
//
// WebGPU baseline limits only: f32/u32, 1 uniform buffer + 2 read-only storage buffers
// in the vertex stage, no 64-bit atomics, no subgroups.

struct PoseDrawUniform {
    view_proj: mat4x4<f32>,
    base_color: vec4<f32>,
    light_dir_ambient: vec4<f32>,
    scale_exposure: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: PoseDrawUniform;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> orientations: array<vec4<f32>>;

struct VertexIn {
    @location(0) local_pos: vec3<f32>,
    @location(1) local_normal: vec3<f32>,
}

struct VertexOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) world_normal: vec3<f32>,
}

fn rotate_by_quat(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let q_xyz = q.xyz;
    let t = 2.0 * cross(q_xyz, v);
    return v + q.w * t + cross(q_xyz, t);
}

@vertex
fn vs_main(v: VertexIn, @builtin(instance_index) instance_idx: u32) -> VertexOut {
    let center = positions[instance_idx].xyz;
    let q = orientations[instance_idx];
    let scaled = v.local_pos * params.scale_exposure.xyz;
    let world_pos = center + rotate_by_quat(q, scaled);
    let world_normal = normalize(rotate_by_quat(q, v.local_normal));

    var out: VertexOut;
    out.clip_position = params.view_proj * vec4<f32>(world_pos, 1.0);
    out.world_normal = world_normal;
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let n = normalize(in.world_normal);
    let light_dir = normalize(-params.light_dir_ambient.xyz);
    let ndotl = max(dot(n, light_dir), 0.0);
    let hemi = 0.5 + 0.5 * n.y;
    let ambient = params.light_dir_ambient.w * (0.4 + 0.6 * hemi);
    let lit = params.base_color.rgb * (ambient + 0.85 * ndotl) * params.scale_exposure.w;
    return vec4<f32>(lit, params.base_color.a);
}
