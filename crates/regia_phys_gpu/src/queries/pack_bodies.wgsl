// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics query body packer (`docs/specs/146-gpu-physics.md` § 6; ADR-15690, ADR-16922).
//
// Packs per-body pose, shape, world AABB, and 32-bit category mask into one contiguous 80-byte
// `GpuQueryBody` record so downstream ray, shape-cast, and overlap shaders stay strictly within
// the WebGPU baseline 8-storage-buffer limit with improved leaf cache locality.
// Baseline WebGPU limits: f32/u32, 1 uniform + 7 storage buffers, workgroup size 64.

struct PackBodiesParams {
    body_count: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

struct AabbGpu {
    lo: vec4<f32>,
    hi: vec4<f32>,
}

struct GpuQueryBody {
    pos_kind: vec4<f32>,
    orientation: vec4<f32>,
    shape: vec4<u32>,
    aabb_min_mask: vec4<f32>,
    aabb_max_type: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: PackBodiesParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> orientations: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> flags_buf: array<vec4<u32>>;
@group(0) @binding(4) var<storage, read> shapes: array<vec4<u32>>;
@group(0) @binding(5) var<storage, read> leaf_aabbs: array<AabbGpu>;
@group(0) @binding(6) var<storage, read> query_masks: array<u32>;
@group(0) @binding(7) var<storage, read_write> query_bodies: array<GpuQueryBody>;

@compute @workgroup_size(64)
fn pack_query_bodies(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if i >= params.body_count {
        return;
    }
    let pos = positions[i].xyz;
    let ori = orientations[i];
    let f = flags_buf[i];
    let shp = shapes[i];
    let alo = leaf_aabbs[i].lo.xyz;
    let ahi = leaf_aabbs[i].hi.xyz;
    let mask = query_masks[i];

    query_bodies[i].pos_kind = vec4<f32>(pos, bitcast<f32>(f.y));
    query_bodies[i].orientation = ori;
    query_bodies[i].shape = shp;
    query_bodies[i].aabb_min_mask = vec4<f32>(alo, bitcast<f32>(mask));
    query_bodies[i].aabb_max_type = vec4<f32>(ahi, bitcast<f32>(f.x));
}
