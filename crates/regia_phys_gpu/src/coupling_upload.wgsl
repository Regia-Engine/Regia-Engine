// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics kinematic CPU obstacle scatter upload (`docs/specs/146-gpu-physics.md` § 5;
// ADR-15690, ADR-16922).
//
// Writes updated CPU sim obstacle poses, velocities, and world AABBs into their dense GPU SoA
// slots while forcing `flags.body_type = BODY_TYPE_KINEMATIC (1)`, `sleep_state = AWAKE (0)`,
// and `inv_mass_inertia = 0` so kinematic obstacles are never integrated on the GPU.
// Baseline WebGPU limits only: f32/u32, 1 uniform + 8 storage buffers, workgroup size 64.

struct ObstacleUploadParams {
    upload_count: u32,
    body_count: u32,
    _pad0: u32,
    _pad1: u32,
}

struct GpuObstacleUpload {
    pos_slot: vec4<f32>,
    orientation: vec4<f32>,
    linear_velocity: vec4<f32>,
    angular_velocity: vec4<f32>,
    aabb_min: vec4<f32>,
    aabb_max: vec4<f32>,
}

struct AabbGpu {
    lo: vec4<f32>,
    hi: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: ObstacleUploadParams;
@group(0) @binding(1) var<storage, read> uploads: array<GpuObstacleUpload>;
@group(0) @binding(2) var<storage, read_write> positions: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> orientations: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> linear_velocities: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read_write> angular_velocities: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read_write> inv_mass_inertia: array<vec4<f32>>;
@group(0) @binding(7) var<storage, read_write> flags: array<vec4<u32>>;
@group(0) @binding(8) var<storage, read_write> aabbs: array<AabbGpu>;

const BODY_TYPE_KINEMATIC: u32 = 1u;
const SLEEP_STATE_AWAKE: u32 = 0u;

@compute @workgroup_size(64)
fn upload_kinematic_obstacles(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if i >= params.upload_count {
        return;
    }
    let pos_slot = uploads[i].pos_slot;
    let slot = bitcast<u32>(pos_slot.w);
    if slot >= params.body_count {
        return;
    }

    let ori = uploads[i].orientation;
    let lin = uploads[i].linear_velocity;
    let ang = uploads[i].angular_velocity;
    let alo = uploads[i].aabb_min;
    let ahi = uploads[i].aabb_max;

    positions[slot] = vec4<f32>(pos_slot.xyz, 0.0);
    orientations[slot] = ori;
    linear_velocities[slot] = vec4<f32>(lin.xyz, 0.0);
    angular_velocities[slot] = vec4<f32>(ang.xyz, 0.0);
    inv_mass_inertia[slot] = vec4<f32>(0.0, 0.0, 0.0, 0.0);

    var f = flags[slot];
    f.x = BODY_TYPE_KINEMATIC;
    f.z = SLEEP_STATE_AWAKE;
    flags[slot] = f;

    aabbs[slot].lo = vec4<f32>(alo.xyz, 0.0);
    aabbs[slot].hi = vec4<f32>(ahi.xyz, 0.0);
}
