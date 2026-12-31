// SPDX-License-Identifier: MPL-2.0
// Broad-phase tree, pass 2: 30-bit Morton code of each primitive box center inside the scene bounds
// (spec 55 § 11.5). Keys are written in primitive order as (code, primitive).

struct LbvhParams {
    counts: vec4<u32>,
    bases: vec4<u32>,
    bounds_params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: LbvhParams;
@group(0) @binding(1) var<storage, read> prim_aabbs: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> scene_bounds: array<u32>;
@group(0) @binding(3) var<storage, read_write> keys: array<vec2<u32>>;

// Inverse of the order-preserving float image written by the bounds pass.
fn from_ordered_bits(w: u32) -> f32 {
    if ((w & 0x80000000u) != 0u) {
        return bitcast<f32>(w & 0x7FFFFFFFu);
    }
    return bitcast<f32>(~w);
}

// Spreads the low 10 bits of v so two zero bits follow each of them.
fn expand_bits_10(v: u32) -> u32 {
    var x = v & 0x3FFu;
    x = (x * 0x00010001u) & 0xFF0000FFu;
    x = (x * 0x00000101u) & 0x0F00F00Fu;
    x = (x * 0x00000011u) & 0xC30C30C3u;
    x = (x * 0x00000005u) & 0x49249249u;
    return x;
}

@compute @workgroup_size(64, 1, 1)
fn morton_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = gid.x;
    if (p >= params.counts.x) {
        return;
    }
    let lo = vec3<f32>(
        from_ordered_bits(scene_bounds[0u]),
        from_ordered_bits(scene_bounds[1u]),
        from_ordered_bits(scene_bounds[2u]),
    );
    let hi = vec3<f32>(
        from_ordered_bits(scene_bounds[4u]),
        from_ordered_bits(scene_bounds[5u]),
        from_ordered_bits(scene_bounds[6u]),
    );
    let extent = max(hi - lo, vec3<f32>(1e-9));
    let center = 0.5 * (prim_aabbs[2u * p].xyz + prim_aabbs[2u * p + 1u].xyz);
    let cell = clamp((center - lo) / extent * 1024.0, vec3<f32>(0.0), vec3<f32>(1023.0));
    let code = (expand_bits_10(u32(cell.x)) << 2u)
        | (expand_bits_10(u32(cell.y)) << 1u)
        | expand_bits_10(u32(cell.z));
    keys[p] = vec2<u32>(code, p);
}
