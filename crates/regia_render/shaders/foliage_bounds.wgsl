// SPDX-License-Identifier: MPL-2.0
// Foliage dynamics bounds pass (spec 141 § 8.1, ADR-10997): per moving instance and cluster, the
// motion radius of the previous and the current tick from the bone pass's rigid transforms.
// CPU mirror: `regia_render::foliage_dynamics::bounds_gpu::mirror_radius` (same order of
// operations). For each bone sphere of the cluster, with `e` the sphere center relative to the
// bone's rest pivot, `q` and `p` the bone's rotation and pivot for the tick:
//   T(c) - c = (rotate(q, e) - e) + (p - rest_pivot),   |R - I| = 2 |q.xyz| (unit quaternion),
//   r = max over spheres of |T(c) - c| + |R - I| * radius,
// then plus the instance's extra (flutter, ground wave). The cull reads max(previous, current).
//
// `clusters` per species cluster: [first sphere, sphere count, 0, 0].
// `spheres` per sphere, 2 vec4 of u32 words (floats bit-cast): [e xyz, radius], [rest pivot xyz, bone].
// `boxes` per sphere, 3 vec4 of u32 words (floats bit-cast): oriented box half-extents [a0 xyz, 0], [a1 xyz, 0], [a2 xyz, 0].
// `work` per output slot: [bone_base, species cluster, instance, 0].
// `extras` per instance: [extra metres, 0, 0, 0].
// `bones` per (bone_base + b): [previous rotation, previous pivot, current rotation, current pivot]
//   (`bones_out` of shaders/foliage_modal.wgsl).
// `radii` per output slot: [previous, current, max(previous, current), 0].

struct Params {
    // output slots, invocations per dispatch row, box count, 0
    counts: vec4<u32>,
};

@group(0) @binding(0) var<uniform> P: Params;
@group(0) @binding(1) var<storage, read> clusters: array<vec4<u32>>;
@group(0) @binding(2) var<storage, read> spheres: array<vec4<u32>>;
@group(0) @binding(3) var<storage, read> work: array<vec4<u32>>;
@group(0) @binding(4) var<storage, read> extras: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> bones: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read_write> radii: array<vec4<f32>>;
@group(0) @binding(7) var<storage, read> boxes: array<vec4<u32>>;

fn cross3(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x);
}

fn quat_rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let t = cross3(q.xyz, v) * 2.0;
    return v + t * q.w + cross3(q.xyz, t);
}

fn len3(v: vec3<f32>) -> f32 {
    return sqrt(v.x * v.x + v.y * v.y + v.z * v.z);
}

fn obb_radius(q: vec4<f32>, d: vec3<f32>, box_ix: u32) -> f32 {
    let b = box_ix * 3u;
    let a0 = bitcast<vec3<f32>>(boxes[b].xyz);
    let a1 = bitcast<vec3<f32>>(boxes[b + 1u].xyz);
    let a2 = bitcast<vec3<f32>>(boxes[b + 2u].xyz);
    let v0 = quat_rotate(q, a0) - a0;
    let v1 = quat_rotate(q, a1) - a1;
    let v2 = quat_rotate(q, a2) - a2;
    let p01 = v0 + v1;
    let m01 = v0 - v1;
    var m2 = 0.0;
    let u0 = d + p01 + v2; m2 = max(m2, dot(u0, u0));
    let u1 = d + p01 - v2; m2 = max(m2, dot(u1, u1));
    let u2 = d - p01 + v2; m2 = max(m2, dot(u2, u2));
    let u3 = d - p01 - v2; m2 = max(m2, dot(u3, u3));
    let u4 = d + m01 + v2; m2 = max(m2, dot(u4, u4));
    let u5 = d + m01 - v2; m2 = max(m2, dot(u5, u5));
    let u6 = d - m01 + v2; m2 = max(m2, dot(u6, u6));
    let u7 = d - m01 - v2; m2 = max(m2, dot(u7, u7));
    return sqrt(m2);
}

// The sphere/OBB bound for one tick: `slot` 0 is the previous tick, 2 the current.
fn sphere_radius(e: vec4<f32>, rest: vec3<f32>, sphere_ix: u32, record: u32, slot: u32) -> f32 {
    let q = bones[record + slot];
    let p = bones[record + slot + 1u].xyz;
    let d = (quat_rotate(q, e.xyz) - e.xyz) + (p - rest);
    let chord = 2.0 * len3(q.xyz);
    let sr = len3(d) + chord * e.w;
    if sphere_ix < P.counts.z {
        return min(obb_radius(q, d, sphere_ix), sr);
    }
    return sr;
}

@compute @workgroup_size(64)
fn bounds_pass(@builtin(global_invocation_id) id: vec3<u32>) {
    let o = id.x + id.y * P.counts.y;
    if o >= P.counts.x { return; }
    let w = work[o];
    let c = clusters[w.y];
    var prev = 0.0;
    var cur = 0.0;
    for (var s = 0u; s < c.y; s = s + 1u) {
        let sphere_ix = c.x + s;
        let at = 2u * sphere_ix;
        let e = bitcast<vec4<f32>>(spheres[at]);
        let rb = spheres[at + 1u];
        let rest = bitcast<vec3<f32>>(rb.xyz);
        let record = (w.x + rb.w) * 4u;
        prev = max(prev, sphere_radius(e, rest, sphere_ix, record, 0u));
        cur = max(cur, sphere_radius(e, rest, sphere_ix, record, 2u));
    }
    let extra = extras[w.z].x;
    // A margin for the f32 rounding of the bone pass and of this pass.
    prev = (prev + extra) * 1.00001 + 1e-6;
    cur = (cur + extra) * 1.00001 + 1e-6;
    radii[o] = vec4<f32>(prev, cur, max(prev, cur), 0.0);
}
