// SPDX-License-Identifier: MPL-2.0
// Shared ray-traced hit-attribute fetch from global vertex and index buffers (ADR-16043,
// ADR-16679).
//
// Included by ReSTIR GI (`restir_gi.wgsl`) and ray-traced reflections
// (`rt_reflections_ray_query.wgsl`). Each host shader declares the three read-only storage
// bindings at its own group and binding slots:
//   var<storage, read> rt_hit_records: array<RtHitRecord>;
//   var<storage, read> rt_hit_indices: array<u32>;
//   var<storage, read> rt_hit_vertices: array<f32>;
//
// Sources (public): Pharr, Jakob and Humphreys, "Physically Based Rendering", 4th ed.,
// §§ 2.7 & 3.6 (inverse-transpose normal transform and barycentric triangle interpolation);
// WGSL ray-query extension (`instance_custom_data`, `primitive_index`, `barycentrics`,
// `object_to_world`, `world_to_object`).

struct RtHitRecord {
    // First u32 index in `rt_hit_indices` (ignored when RT_HIT_FLAG_NON_INDEXED is set).
    index_offset: u32,
    // First 32-bit float word (`byte_offset / 4`) of vertex 0 in `rt_hit_vertices`.
    vertex_offset: u32,
    // Packed vertex layout:
    // - bits 0..16: vertex stride in 32-bit words (24 for LabVertex, 3 for Position3).
    // - bits 16..24: format code (0 = none, 1 = LabVertex, 2 = Position3).
    // - bits 24..32: flags (bit 0 = RT_HIT_FLAG_NON_INDEXED).
    vertex_stride_format: u32,
    // 1-based index into the pass's HitMaterial table (0 = default grey material).
    material_index: u32,
}

struct RtHitAttributes {
    // World-space geometric face normal, unit length, oriented against the incoming ray.
    geo_normal: vec3<f32>,
    // World-space interpolated shading normal, unit length, oriented against the incoming ray.
    shading_normal: vec3<f32>,
    // Barycentrically interpolated texture coordinates (zero for position-only geometry).
    uv: vec2<f32>,
    // 1-based material table index from the hit instance's record (0 = default material).
    material_index: u32,
    // 1 when attributes came from a valid record, 0 on sentinel or bounds fallback.
    valid: u32,
}

const RT_VERTEX_FORMAT_NONE: u32 = 0u;
const RT_VERTEX_FORMAT_LAB: u32 = 1u;
const RT_VERTEX_FORMAT_POSITION3: u32 = 2u;
const RT_HIT_FLAG_NON_INDEXED: u32 = 1u;

fn rt_hit_material_index(custom_data: u32) -> u32 {
    let count = arrayLength(&rt_hit_records);
    if custom_data == 0u || custom_data > count {
        return 0u;
    }
    return rt_hit_records[custom_data - 1u].material_index;
}

fn rt_hit_load_vec3(word_base: u32) -> vec3<f32> {
    return vec3<f32>(
        rt_hit_vertices[word_base],
        rt_hit_vertices[word_base + 1u],
        rt_hit_vertices[word_base + 2u],
    );
}

fn rt_hit_load_vec2(word_base: u32) -> vec2<f32> {
    return vec2<f32>(
        rt_hit_vertices[word_base],
        rt_hit_vertices[word_base + 1u],
    );
}

fn rt_fetch_hit_attributes(
    custom_data: u32,
    primitive_index: u32,
    barycentrics: vec2<f32>,
    object_to_world: mat4x3<f32>,
    world_to_object: mat4x3<f32>,
    ray_dir: vec3<f32>,
) -> RtHitAttributes {
    let dir_len = length(ray_dir);
    let fallback_n = select(vec3<f32>(0.0, 1.0, 0.0), -ray_dir / dir_len, dir_len > 1e-12);
    let rec_count = arrayLength(&rt_hit_records);
    if custom_data == 0u || custom_data > rec_count {
        return RtHitAttributes(fallback_n, fallback_n, vec2<f32>(0.0), 0u, 0u);
    }
    let rec = rt_hit_records[custom_data - 1u];
    let stride = rec.vertex_stride_format & 0xFFFFu;
    let format = (rec.vertex_stride_format >> 16u) & 0xFFu;
    let flags = (rec.vertex_stride_format >> 24u) & 0xFFu;
    if format == RT_VERTEX_FORMAT_NONE || stride < 3u {
        return RtHitAttributes(fallback_n, fallback_n, vec2<f32>(0.0), rec.material_index, 0u);
    }

    var i0: u32 = primitive_index * 3u;
    var i1: u32 = i0 + 1u;
    var i2: u32 = i0 + 2u;
    if (flags & RT_HIT_FLAG_NON_INDEXED) == 0u {
        let idx_base = rec.index_offset + primitive_index * 3u;
        let idx_len = arrayLength(&rt_hit_indices);
        if idx_base + 2u >= idx_len {
            return RtHitAttributes(fallback_n, fallback_n, vec2<f32>(0.0), rec.material_index, 0u);
        }
        i0 = rt_hit_indices[idx_base];
        i1 = rt_hit_indices[idx_base + 1u];
        i2 = rt_hit_indices[idx_base + 2u];
    }

    let b0 = rec.vertex_offset + i0 * stride;
    let b1 = rec.vertex_offset + i1 * stride;
    let b2 = rec.vertex_offset + i2 * stride;
    let vert_len = arrayLength(&rt_hit_vertices);
    let need = select(3u, 8u, format == RT_VERTEX_FORMAT_LAB);
    if b0 + need > vert_len || b1 + need > vert_len || b2 + need > vert_len {
        return RtHitAttributes(fallback_n, fallback_n, vec2<f32>(0.0), rec.material_index, 0u);
    }

    let p0 = rt_hit_load_vec3(b0);
    let p1 = rt_hit_load_vec3(b1);
    let p2 = rt_hit_load_vec3(b2);
    let w0 = object_to_world * vec4<f32>(p0, 1.0);
    let w1 = object_to_world * vec4<f32>(p1, 1.0);
    let w2 = object_to_world * vec4<f32>(p2, 1.0);
    var geo_n = cross(w1 - w0, w2 - w0);
    let geo_len = length(geo_n);
    geo_n = select(fallback_n, geo_n / geo_len, geo_len > 1e-12);
    if dot(geo_n, ray_dir) > 0.0 {
        geo_n = -geo_n;
    }

    if format != RT_VERTEX_FORMAT_LAB {
        return RtHitAttributes(geo_n, geo_n, vec2<f32>(0.0), rec.material_index, 1u);
    }

    let bw1 = barycentrics.x;
    let bw2 = barycentrics.y;
    let bw0 = 1.0 - bw1 - bw2;

    // LabVertex word layout: position +0..3, normal +3..6, uv +6..8.
    let n0 = rt_hit_load_vec3(b0 + 3u);
    let n1 = rt_hit_load_vec3(b1 + 3u);
    let n2 = rt_hit_load_vec3(b2 + 3u);
    let obj_n = bw0 * n0 + bw1 * n1 + bw2 * n2;

    // Inverse-transpose of upper 3x3(object_to_world) = transpose(upper 3x3(world_to_object)).
    let w2o3 = mat3x3<f32>(world_to_object[0], world_to_object[1], world_to_object[2]);
    var sh_n = obj_n * w2o3;
    let sh_len = length(sh_n);
    sh_n = select(geo_n, sh_n / sh_len, sh_len > 1e-12);
    if dot(sh_n, ray_dir) > 0.0 {
        sh_n = -sh_n;
    }

    let uv0 = rt_hit_load_vec2(b0 + 6u);
    let uv1 = rt_hit_load_vec2(b1 + 6u);
    let uv2 = rt_hit_load_vec2(b2 + 6u);
    let uv = bw0 * uv0 + bw1 * uv1 + bw2 * uv2;

    return RtHitAttributes(geo_n, sh_n, uv, rec.material_index, 1u);
}
