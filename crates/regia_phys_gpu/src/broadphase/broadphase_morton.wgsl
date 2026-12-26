// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics broadphase stage 0: world AABBs from integrated SoA poses and 30-bit Morton
// codes over the CPU-computed scene domain (spec 146 § 4 item 2, ADR-15690).
//
// Baseline WebGPU limits only: f32/u32, 1 uniform + 8 storage buffers, workgroup size 64.

struct BroadphaseParams {
    n: u32,
    max_pairs: u32,
    count_index: u32,
    n_internal: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    _pad0: u32,
    _pad1: u32,
    scene_min: vec4<f32>,
    scene_max: vec4<f32>,
}

struct AabbGpu {
    lo: vec4<f32>,
    hi: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: BroadphaseParams;
@group(0) @binding(1) var<storage, read> positions: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> orientations: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> flags: array<vec4<u32>>;
@group(0) @binding(4) var<storage, read> shapes: array<vec4<u32>>;
@group(0) @binding(5) var<storage, read> convex_vertices: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read_write> leaf_aabbs: array<AabbGpu>;
@group(0) @binding(7) var<storage, read_write> morton_pairs: array<vec2<u32>>;
@group(0) @binding(8) var<storage, read_write> counters: array<u32>;

const SHAPE_KIND_SPHERE: u32 = 0u;
const SHAPE_KIND_CAPSULE: u32 = 1u;
const SHAPE_KIND_BOX: u32 = 2u;
const SHAPE_KIND_CONVEX: u32 = 3u;

fn is_non_finite(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7f800000u) == 0x7f800000u;
}

fn quantize(p: f32, lo: f32, hi: f32) -> u32 {
    if is_non_finite(p) || is_non_finite(lo) || is_non_finite(hi) {
        return 0u;
    }
    let span = max(hi - lo, 1e-6);
    let t = clamp((p - lo) / span, 0.0, 1.0);
    let scaled = floor(t * 1023.0);
    if is_non_finite(scaled) || scaled <= 0.0 {
        return 0u;
    }
    return min(u32(scaled), 1023u);
}

// Bit-dilation of a 10-bit integer into every third bit (30-bit Morton component).
fn expand10(v_in: u32) -> u32 {
    var v = v_in & 0x000003ffu;
    v = (v | (v << 16u)) & 0x030000ffu;
    v = (v | (v << 8u)) & 0x0300f00fu;
    v = (v | (v << 4u)) & 0x030c30c3u;
    v = (v | (v << 2u)) & 0x09249249u;
    return v;
}

fn morton3(p: vec3<f32>) -> u32 {
    let x = expand10(quantize(p.x, params.scene_min.x, params.scene_max.x));
    let y = expand10(quantize(p.y, params.scene_min.y, params.scene_max.y));
    let z = expand10(quantize(p.z, params.scene_min.z, params.scene_max.z));
    return x | (y << 1u) | (z << 2u);
}

fn cross3(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        a.y * b.z - a.z * b.y,
        a.z * b.x - a.x * b.z,
        a.x * b.y - a.y * b.x,
    );
}

fn quat_rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let qv = q.xyz;
    let s = q.w;
    let t1 = cross3(qv, v);
    let t2 = vec3<f32>(t1.x + s * v.x, t1.y + s * v.y, t1.z + s * v.z);
    let t3 = cross3(qv, t2);
    return vec3<f32>(v.x + 2.0 * t3.x, v.y + 2.0 * t3.y, v.z + 2.0 * t3.z);
}

fn rotated_box_extents(q: vec4<f32>, half: vec3<f32>) -> vec3<f32> {
    if q.x == 0.0 && q.y == 0.0 && q.z == 0.0 {
        return half;
    }
    let x = q.x;
    let y = q.y;
    let z = q.z;
    let w = q.w;
    let r00 = abs(1.0 - 2.0 * (y * y + z * z));
    let r01 = abs(2.0 * (x * y - w * z));
    let r02 = abs(2.0 * (x * z + w * y));
    let r10 = abs(2.0 * (x * y + w * z));
    let r11 = abs(1.0 - 2.0 * (x * x + z * z));
    let r12 = abs(2.0 * (y * z - w * x));
    let r20 = abs(2.0 * (x * z - w * y));
    let r21 = abs(2.0 * (y * z + w * x));
    let r22 = abs(1.0 - 2.0 * (x * x + y * y));
    return vec3<f32>(
        r00 * half.x + r01 * half.y + r02 * half.z,
        r10 * half.x + r11 * half.y + r12 * half.z,
        r20 * half.x + r21 * half.y + r22 * half.z,
    );
}

@compute @workgroup_size(64)
fn morton(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x == 0u {
        counters[params.count_index] = params.n;
    }
    let i = gid.x;
    if i >= params.n {
        return;
    }
    let pos = positions[i].xyz;
    let kind = flags[i].y;
    let shp = shapes[i];

    var lo = pos;
    var hi = pos;
    if kind == SHAPE_KIND_SPHERE {
        let r = bitcast<f32>(shp.x);
        var center = pos;
        if shp.y != 0u || shp.z != 0u || shp.w != 0u {
            let local_c = vec3<f32>(bitcast<f32>(shp.y), bitcast<f32>(shp.z), bitcast<f32>(shp.w));
            center = pos + quat_rotate(orientations[i], local_c);
        }
        lo = center - vec3<f32>(r, r, r);
        hi = center + vec3<f32>(r, r, r);
    } else if kind == SHAPE_KIND_BOX {
        let half = vec3<f32>(bitcast<f32>(shp.x), bitcast<f32>(shp.y), bitcast<f32>(shp.z));
        let ext = rotated_box_extents(orientations[i], half);
        lo = pos - ext;
        hi = pos + ext;
    } else if kind == SHAPE_KIND_CAPSULE {
        let r = bitcast<f32>(shp.x);
        let hh = bitcast<f32>(shp.y);
        let axis = quat_rotate(orientations[i], vec3<f32>(0.0, hh, 0.0));
        let ext = abs(axis) + vec3<f32>(r, r, r);
        lo = pos - ext;
        hi = pos + ext;
    } else if kind == SHAPE_KIND_CONVEX {
        let first = shp.x;
        let count = shp.y;
        let heap_len = arrayLength(&convex_vertices);
        if count > 0u && first < heap_len {
            let q = orientations[i];
            let end = min(first + count, heap_len);
            let p0 = pos + quat_rotate(q, convex_vertices[first].xyz);
            lo = p0;
            hi = p0;
            for (var k = first + 1u; k < end; k = k + 1u) {
                let pk = pos + quat_rotate(q, convex_vertices[k].xyz);
                lo = min(lo, pk);
                hi = max(hi, pk);
            }
        }
    }

    leaf_aabbs[i].lo = vec4<f32>(lo, 0.0);
    leaf_aabbs[i].hi = vec4<f32>(hi, 0.0);
    // Morton code uses the integrated center of mass, not the AABB midpoint.
    morton_pairs[i] = vec2<u32>(morton3(pos), i);
}
