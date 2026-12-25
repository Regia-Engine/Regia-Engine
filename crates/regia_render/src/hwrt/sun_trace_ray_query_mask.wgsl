// SPDX-License-Identifier: MPL-2.0
// Alpha test for a masked sun-shadow caster that has a mask texture (ADR-16426).
//
// Concatenated after `sun_trace_main.wgsl` with `enable wgpu_ray_query` and
// `enable wgpu_binding_array` already at the top of the module. Bindings 0-2 are the trace
// uniform, the depth, and the visibility target. This file adds the top-level acceleration
// structure, the mask storage buffers, and the albedo array.
//
// The albedo array is group 1. Group 0 already holds the trace uniform, and a bind group
// cannot contain both a uniform buffer and a binding array (ADR-16439). The storage buffers
// stay on group 0.
//
// A record with `use_mask == 0` keeps the fixed per-instance coverage hash (the same function
// as `sun_trace_ray_query.wgsl`). `use_mask == 1` samples the albedo's alpha at the hit's
// nearest texel and confirms the hit when that alpha is at or above `clip`. Opaque geometries
// never arrive here. A record whose opaque and mixed counts are both zero rejects every
// candidate, which is how a fully transparent mesh drops its shadow without an empty build.
//
// The texel coordinate matches `cutout_mask::nearest_texel`: half away from zero, then the
// sign-of-dividend wrap. WGSL `round` is half to even, so it is not used.

struct MaskRecord {
    use_mask: u32,
    texture_index: u32,
    material_index: u32,
    opaque_base: u32,
    opaque_count: u32,
    mixed_base: u32,
    mixed_count: u32,
    clip: f32,
}

@group(0) @binding(3) var scene_tlas: acceleration_structure;
@group(1) @binding(0) var mask_textures: binding_array<texture_2d<f32>, 64>;
@group(0) @binding(5) var<storage, read> mask_records: array<MaskRecord>;
@group(0) @binding(6) var<storage, read> mask_uvs: array<vec2<f32>>;
@group(0) @binding(7) var<storage, read> primitive_to_triangle: array<u32>;

// A primitive the map does not name. Reading it keeps the map binding live.
const MASK_NO_TRIANGLE: u32 = 0xffffffffu;

fn masked_hash(v: u32) -> u32 {
    let state = v * 747796405u + 2891336453u;
    let word = ((state >> ((state >> 28u) + 4u)) ^ state) * 277803737u;
    return (word >> 22u) ^ word;
}

fn any_hit_coverage(o: vec3<f32>, primitive_index: u32, instance_index: u32, coverage: u32) -> bool {
    if coverage >= 255u {
        return true;
    }
    let seed = masked_hash(bitcast<u32>(o.x) ^ masked_hash(bitcast<u32>(o.y) ^ masked_hash(bitcast<u32>(o.z))));
    let roll = masked_hash(seed ^ (primitive_index * 2654435761u) ^ instance_index) & 0xFFu;
    return roll < coverage;
}

fn round_half_away(x: f32) -> i32 {
    return i32(sign(x) * floor(abs(x) + 0.5));
}

fn wrap_texel(v: i32, size: i32) -> i32 {
    if size <= 0 {
        return 0;
    }
    var m = v % size;
    if m < 0 {
        m = m + size;
    }
    return m;
}

// `base` / `count` are the geometry's range in the UV and primitive-to-triangle arrays.
// Vertex 0's weight is `1 - bary.x - bary.y` (Vulkan barycentrics: x is vertex 1, y is vertex 2).
fn mask_accepts(record: MaskRecord, base: u32, count: u32, primitive_index: u32, bary: vec2<f32>) -> bool {
    if record.material_index == MASK_NO_TRIANGLE {
        return false;
    }
    if count == 0u || primitive_index >= count {
        return false;
    }
    let slot = base + primitive_index;
    let source = primitive_to_triangle[slot];
    if source == MASK_NO_TRIANGLE {
        return false;
    }
    let corner = slot * 3u;
    let w0 = 1.0 - bary.x - bary.y;
    let uv = mask_uvs[corner] * w0 + mask_uvs[corner + 1u] * bary.x + mask_uvs[corner + 2u] * bary.y;
    let tex = record.texture_index;
    let dims = vec2<i32>(textureDimensions(mask_textures[tex], 0));
    let px = wrap_texel(round_half_away(uv.x * f32(dims.x) - 0.5), dims.x);
    let py = wrap_texel(round_half_away(uv.y * f32(dims.y) - 0.5), dims.y);
    let alpha = textureLoad(mask_textures[tex], vec2<i32>(px, py), 0).a;
    return alpha >= record.clip;
}

fn any_hit_mask(o: vec3<f32>, primitive_index: u32, instance_index: u32, geometry_index: u32, bary: vec2<f32>, coverage: u32) -> bool {
    if instance_index >= arrayLength(&mask_records) {
        return any_hit_coverage(o, primitive_index, instance_index, coverage);
    }
    let record = mask_records[instance_index];
    if record.use_mask == 0u {
        return any_hit_coverage(o, primitive_index, instance_index, coverage);
    }
    // Fully transparent: the build kept the original indices and this record rejects them.
    if record.opaque_count == 0u && record.mixed_count == 0u {
        return false;
    }
    // Emission order is opaque first (when any), then mixed. Geometry 0 is opaque only when
    // `opaque_count` is non-zero; otherwise geometry 0 is the mixed range.
    var base = record.mixed_base;
    var count = record.mixed_count;
    if record.opaque_count > 0u && geometry_index == 0u {
        base = record.opaque_base;
        count = record.opaque_count;
    }
    return mask_accepts(record, base, count, primitive_index, bary);
}

fn sun_visibility(o: vec3<f32>, d: vec3<f32>, t_min: f32, t_max: f32) -> f32 {
    var rq: ray_query;
    rayQueryInitialize(&rq, scene_tlas, RayDesc(RAY_FLAG_TERMINATE_ON_FIRST_HIT, 0xFFu, t_min, t_max, o, d));
    while rayQueryProceed(&rq) {
        let candidate = rayQueryGetCandidateIntersection(&rq);
        if candidate.kind == RAY_QUERY_INTERSECTION_TRIANGLE {
            let coverage = candidate.instance_custom_data & 0xFFu;
            if any_hit_mask(o, candidate.primitive_index, candidate.instance_index, candidate.geometry_index, candidate.barycentrics, coverage) {
                rayQueryConfirmIntersection(&rq);
            }
        }
    }
    let hit = rayQueryGetCommittedIntersection(&rq);
    return select(1.0, 0.0, hit.kind != RAY_QUERY_INTERSECTION_NONE);
}
