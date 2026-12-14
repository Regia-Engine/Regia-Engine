// SPDX-License-Identifier: MPL-2.0
// Browser Low tier (WebGL2) post shader (spec 141 § 3, ADR-11410): a fullscreen triangle,
// a luminance edge filter used when MSAA is unavailable or off, and a plain copy.
//
// The edge filter measures local luma contrast in a plus-shaped neighborhood; below the
// threshold the pixel is returned untouched. Otherwise it estimates the edge orientation from
// the luma gradient and averages two bilinear taps placed across the edge with the center.
// Explicit-LOD sampling only, so control flow need not be uniform. One uniform block (32 B).

struct Post {
    // xy 1 / target size in pixels, z contrast threshold, w blend strength.
    texel_threshold: vec4<f32>,
    // Reserved (keeps the block 32 bytes for a later output-encode switch).
    output: vec4<f32>,
};

@group(0) @binding(0) var<uniform> post: Post;
@group(0) @binding(1) var scene_tex: texture_2d<f32>;
@group(0) @binding(2) var scene_sampler: sampler;

struct FsIn {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> FsIn {
    let x = f32((index << 1u) & 2u);
    let y = f32(index & 2u);
    var out: FsIn;
    out.clip = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

fn luma(c: vec3<f32>) -> f32 {
    return dot(c, vec3<f32>(0.299, 0.587, 0.114));
}

fn tap(uv: vec2<f32>) -> vec4<f32> {
    return textureSampleLevel(scene_tex, scene_sampler, uv, 0.0);
}

@fragment
fn fs_edge_aa(i: FsIn) -> @location(0) vec4<f32> {
    let px = post.texel_threshold.xy;
    let c = tap(i.uv);
    let l_c = luma(c.rgb);
    let l_n = luma(tap(i.uv + vec2<f32>(0.0, -px.y)).rgb);
    let l_s = luma(tap(i.uv + vec2<f32>(0.0, px.y)).rgb);
    let l_e = luma(tap(i.uv + vec2<f32>(px.x, 0.0)).rgb);
    let l_w = luma(tap(i.uv + vec2<f32>(-px.x, 0.0)).rgb);
    let lo = min(l_c, min(min(l_n, l_s), min(l_e, l_w)));
    let hi = max(l_c, max(max(l_n, l_s), max(l_e, l_w)));
    let contrast = hi - lo;
    if contrast < max(post.texel_threshold.z, 1e-4) * max(hi, 0.05) {
        return c;
    }
    // Gradient points across the edge; the taps sit half a pixel either side along it.
    let grad = vec2<f32>(l_e - l_w, l_s - l_n);
    let len = max(length(grad), 1e-5);
    let across = grad / len * px * 0.5;
    let blurred = (tap(i.uv + across) + tap(i.uv - across) + c) / 3.0;
    let amount = clamp(contrast / max(hi, 1e-4), 0.0, 1.0) * post.texel_threshold.w;
    return mix(c, blurred, amount);
}

@fragment
fn fs_copy(i: FsIn) -> @location(0) vec4<f32> {
    return tap(i.uv);
}
