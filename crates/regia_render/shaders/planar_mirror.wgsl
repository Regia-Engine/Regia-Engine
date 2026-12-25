// SPDX-License-Identifier: MPL-2.0
// Planar mirror composite (ADR-15274). After screen-space reflections, replace pixels of a
// mirror (perceptual roughness under 0.01) that lie on a reflector with the reflection drawn
// for that plane. The reflection is display-referred; `v / max(1 - v, 1/16) * scale` puts it
// back into the pre-exposed HDR target. Two reflectors fit the default budget. A pixel on
// neither plane is copied unchanged.

struct MirrorParams {
    clip0: mat4x4<f32>,
    clip1: mat4x4<f32>,
    inv_view_proj: mat4x4<f32>,
    plane0: vec4<f32>,
    plane1: vec4<f32>,
    // x roughness blur 0, y inverse-tonemap scale, z debug (0 off, 1 texture, 2 corner), w plane epsilon (m)
    misc0: vec4<f32>,
    // x roughness blur 1, y 1 when a second reflector is bound, z 0, w 0
    misc1: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: MirrorParams;
@group(0) @binding(1) var hdr_tex: texture_2d<f32>;
@group(0) @binding(2) var depth_tex: texture_depth_2d;
@group(0) @binding(3) var planar0: texture_2d<f32>;
@group(0) @binding(4) var planar1: texture_2d<f32>;
@group(0) @binding(5) var linear_samp: sampler;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VsOut {
    let x = select(-1.0, 3.0, vertex_index == 1u);
    let y = select(-1.0, 3.0, vertex_index == 2u);
    return VsOut(vec4<f32>(x, y, 0.0, 1.0));
}

struct MirrorCode {
    mirror: bool,
    roughness: f32,
    weight: f32,
    env_share: f32,
}

// Negative alpha is the packed surface code (5 roughness, 5 weight, 4 env share). Alpha in
// 0..1 is perceptual roughness, which the lab forward pass writes when post is on.
fn decode_mirror(alpha: f32) -> MirrorCode {
    if alpha < 0.0 {
        let fe = frexp(-alpha);
        let e = fe.exp + 14;
        if e < 1 || e > 16 {
            return MirrorCode(false, 1.0, 0.0, 0.0);
        }
        let mantissa = u32(round((fe.fract * 2.0 - 1.0) * 1024.0));
        let code = (u32(e - 1) << 10u) | (mantissa & 1023u);
        let rough = f32(code & 31u) / 31.0;
        let w = f32((code >> 5u) & 31u) / 31.0;
        let share = f32((code >> 10u) & 15u) / 15.0;
        return MirrorCode(rough < 0.01 && w > 0.0, rough, w * w, share);
    }
    let rough = clamp(alpha, 0.0, 1.0);
    return MirrorCode(rough < 0.01, rough, 1.0, 1.0);
}

fn world_from_uvz(uv: vec2<f32>, z: f32) -> vec3<f32> {
    let ndc = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, z, 1.0);
    let p = params.inv_view_proj * ndc;
    return p.xyz / select(p.w, 1e-6, abs(p.w) < 1e-6);
}

// Texture coordinates of `world` in a reflection, and the clip `w` (positive in front of its eye).
// Depth is not returned: the reflector's surface lies between the plane and the clip plane the
// view was cut at (moved by its bias to the front side), so its reflected depth is below zero.
fn planar_uv(clip: mat4x4<f32>, world: vec3<f32>) -> vec3<f32> {
    let c = clip * vec4<f32>(world, 1.0);
    let w = select(c.w, 1e-6, abs(c.w) < 1e-6);
    let ndc = c.xy / w;
    return vec3<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5, c.w);
}

fn plane_distance(plane: vec4<f32>, world: vec3<f32>) -> f32 {
    return abs(dot(plane.xyz, world) - plane.w);
}

fn inverse_tonemap(texel: vec3<f32>, scale: f32) -> vec3<f32> {
    return texel / max(vec3<f32>(1.0) - texel, vec3<f32>(1.0 / 16.0)) * scale;
}

fn sample_planar(tex: texture_2d<f32>, uv: vec2<f32>, roughness: f32, blur: f32) -> vec3<f32> {
    let center = textureSampleLevel(tex, linear_samp, uv, 0.0).rgb;
    if blur <= 0.0 || roughness <= 0.0 {
        return center;
    }
    let radius = roughness * blur * 0.015;
    let ox = vec2<f32>(radius, 0.0);
    let oy = vec2<f32>(0.0, radius);
    return (center
        + textureSampleLevel(tex, linear_samp, uv + ox, 0.0).rgb
        + textureSampleLevel(tex, linear_samp, uv - ox, 0.0).rgb
        + textureSampleLevel(tex, linear_samp, uv + oy, 0.0).rgb
        + textureSampleLevel(tex, linear_samp, uv - oy, 0.0).rgb) * 0.2;
}

@fragment
fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let pix = vec2<i32>(frag.xy);
    let base = textureLoad(hdr_tex, pix, 0);
    let dims = vec2<f32>(textureDimensions(hdr_tex));
    let scale = params.misc0.y;
    if params.misc0.z > 1.5 && frag.x < dims.x * 0.25 && frag.y < dims.y * 0.25 {
        let uv = frag.xy / max(dims * 0.25, vec2<f32>(1.0));
        let texel = textureSampleLevel(planar0, linear_samp, uv, 0.0).rgb;
        return vec4<f32>(inverse_tonemap(texel, scale), base.a);
    }
    let z = textureLoad(depth_tex, pix, 0);
    if z <= 0.0 || z >= 1.0 {
        return base;
    }
    // The fragment position is already the pixel center.
    let uv = frag.xy / max(dims, vec2<f32>(1.0));
    let world = world_from_uvz(uv, z);
    let eps = max(params.misc0.w, 1e-4);
    let d0 = plane_distance(params.plane0, world);
    let d1 = plane_distance(params.plane1, world);
    let second = params.misc1.y > 0.5 && d1 <= eps && d1 < d0;
    let on0 = d0 <= eps;
    if !on0 && !second {
        return base;
    }
    let code = decode_mirror(base.a);
    let debug_texture = params.misc0.z >= 1.0;
    if !code.mirror && !debug_texture {
        return base;
    }
    var clip: mat4x4<f32>;
    var blur: f32;
    var texel: vec3<f32>;
    if second {
        clip = params.clip1;
        blur = params.misc1.x;
    } else {
        clip = params.clip0;
        blur = params.misc0.x;
    }
    let reflected = planar_uv(clip, world);
    if reflected.x < 0.0 || reflected.x > 1.0 || reflected.y < 0.0 || reflected.y > 1.0 || reflected.z <= 0.0 {
        return base;
    }
    if second {
        texel = sample_planar(planar1, reflected.xy, code.roughness, blur);
    } else {
        texel = sample_planar(planar0, reflected.xy, code.roughness, blur);
    }
    let planar_hdr = inverse_tonemap(max(texel, vec3<f32>(0.0)), scale);
    if debug_texture {
        return vec4<f32>(planar_hdr, base.a);
    }
    let share = max(code.env_share, 0.85);
    let mix_weight = clamp(share * code.weight, 0.0, 1.0);
    return vec4<f32>(mix(base.rgb, planar_hdr, mix_weight), base.a);
}
