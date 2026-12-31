// SPDX-License-Identifier: MPL-2.0
// 2D light pass: normal-map targets, one additive quad per light with optional polar shadow row,
// then a multiply composite. A switch, not a function-storage array: naga 30 rejects that array
// in SPIR-V.

const PI: f32 = 3.14159265358979323846;
const TAU: f32 = 6.28318530717958647692;
const SHADOW_RES: f32 = 512.0;
const SHADOW_RES_MASK: u32 = 511u;
const SHADOW_BIAS: f32 = 0.002;

struct View {
    clip_from_world: mat4x4<f32>,
}

struct CompositeParams {
    bands: f32,
    scale: f32,
    _pad0: f32,
    _pad1: f32,
}

override store_scale: f32 = 1.0;

@group(0) @binding(0) var<uniform> view: View;
@group(1) @binding(0) var sprite_texture: texture_2d<f32>;
@group(1) @binding(1) var sprite_sampler: sampler;
@group(2) @binding(0) var normal_map: texture_2d<f32>;
@group(2) @binding(1) var normal_sampler: sampler;
@group(2) @binding(0) var light_normal: texture_2d<f32>;
@group(2) @binding(1) var shadow_tex: texture_2d<f32>;
@group(3) @binding(0) var<uniform> composite_params: CompositeParams;
@group(3) @binding(1) var color_tex: texture_2d<f32>;
@group(3) @binding(2) var accum_tex: texture_2d<f32>;

struct SpriteIn {
    @location(0) origin: vec2<f32>,
    @location(1) axis_x: vec2<f32>,
    @location(2) axis_y: vec2<f32>,
    @location(3) uv_min: vec2<f32>,
    @location(4) uv_max: vec2<f32>,
    @location(5) color: vec4<f32>,
    @location(6) flags: u32,
    @location(7) layer: u32,
}

struct NormalOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) flags: u32,
    @location(2) @interpolate(flat) layer: u32,
    @location(3) @interpolate(flat) alpha: f32,
}

struct LightIn {
    @location(0) position: vec2<f32>,
    @location(1) radius: f32,
    @location(2) height: f32,
    @location(3) color: vec3<f32>,
    @location(4) intensity: f32,
    @location(5) direction: vec2<f32>,
    @location(6) inner_angle: f32,
    @location(7) outer_angle: f32,
    @location(8) falloff: f32,
    @location(9) layers: u32,
    @location(10) kind: u32,
    @location(11) shadow_row: u32,
}

struct LightOut {
    @builtin(position) position: vec4<f32>,
    @location(0) world: vec2<f32>,
    @location(1) @interpolate(flat) light_pos: vec2<f32>,
    @location(2) @interpolate(flat) radius: f32,
    @location(3) @interpolate(flat) height: f32,
    @location(4) @interpolate(flat) color: vec3<f32>,
    @location(5) @interpolate(flat) intensity: f32,
    @location(6) @interpolate(flat) direction: vec2<f32>,
    @location(7) @interpolate(flat) inner_angle: f32,
    @location(8) @interpolate(flat) outer_angle: f32,
    @location(9) @interpolate(flat) falloff: f32,
    @location(10) @interpolate(flat) layers: u32,
    @location(11) @interpolate(flat) kind_shadow: vec2<u32>,
}

struct CompositeOut {
    @builtin(position) position: vec4<f32>,
}

fn corner(index: u32) -> vec2<f32> {
    switch index {
        case 1u: { return vec2<f32>(1.0, 0.0); }
        case 2u, 4u: { return vec2<f32>(1.0, 1.0); }
        case 5u: { return vec2<f32>(0.0, 1.0); }
        default: { return vec2<f32>(0.0, 0.0); }
    }
}

fn layer_alpha(layer: u32) -> f32 {
    if layer >= 32u {
        return 1.0;
    }
    return f32(layer + 1u) / 255.0;
}

fn rejected_alpha(alpha: f32) -> bool {
    return (bitcast<u32>(alpha) << 1u) >= 0xff000000u;
}

@vertex
fn vs_normal(@builtin(vertex_index) vertex: u32, instance: SpriteIn) -> NormalOut {
    if rejected_alpha(instance.color.a) {
        return NormalOut(vec4<f32>(0.0, 0.0, 0.0, 1.0), vec2<f32>(0.0), 0u, 0u, 0.0);
    }
    let c = corner(vertex);
    let world = instance.origin + c.x * instance.axis_x + c.y * instance.axis_y;
    var t = vec2<f32>(c.x, 1.0 - c.y);
    if (instance.flags & 2u) != 0u {
        t.y = 1.0 - t.y;
    }
    if (instance.flags & 1u) != 0u {
        t.x = 1.0 - t.x;
    }
    if (instance.flags & 4u) != 0u {
        t = t.yx;
    }
    return NormalOut(
        view.clip_from_world * vec4<f32>(world, 0.0, 1.0),
        mix(instance.uv_min, instance.uv_max, t),
        instance.flags,
        instance.layer,
        instance.color.a,
    );
}

// True where the sprite pass draws nothing: what is behind keeps its normal and its layer.
fn unpainted(texel_alpha: f32, alpha: f32) -> bool {
    return rejected_alpha(alpha) || texel_alpha * clamp(alpha, 0.0, 1.0) <= 0.0;
}

@fragment
fn fs_normal_flat(in: NormalOut) -> @location(0) vec4<f32> {
    let sprite_alpha = textureSample(sprite_texture, sprite_sampler, in.uv).a;
    if unpainted(sprite_alpha, in.alpha) {
        discard;
    }
    return vec4<f32>(0.5, 0.5, 1.0, layer_alpha(in.layer));
}

@fragment
fn fs_normal_map(in: NormalOut) -> @location(0) vec4<f32> {
    let sprite_alpha = textureSample(sprite_texture, sprite_sampler, in.uv).a;
    let texel = textureSample(normal_map, normal_sampler, in.uv);
    if unpainted(sprite_alpha, in.alpha) {
        discard;
    }
    var n = texel.rgb * 2.0 - 1.0;
    if (in.flags & 4u) != 0u {
        // The image is mirrored over its top-left to bottom-right axis; normals are +Y up.
        n = vec3<f32>(-n.y, -n.x, n.z);
    }
    if (in.flags & 1u) != 0u {
        n.x = -n.x;
    }
    if (in.flags & 2u) != 0u {
        n.y = -n.y;
    }
    return vec4<f32>(n * 0.5 + 0.5, layer_alpha(in.layer));
}

@vertex
fn vs_light(@builtin(vertex_index) vertex: u32, light: LightIn) -> LightOut {
    let c = corner(vertex);
    let world = light.position + (c * 2.0 - 1.0) * light.radius;
    return LightOut(
        view.clip_from_world * vec4<f32>(world, 0.0, 1.0),
        world,
        light.position,
        light.radius,
        light.height,
        light.color,
        light.intensity,
        light.direction,
        light.inner_angle,
        light.outer_angle,
        light.falloff,
        light.layers,
        vec2<u32>(light.kind, light.shadow_row),
    );
}

fn attenuate(dist: f32, radius: f32, falloff: f32) -> f32 {
    if falloff == 0.0 {
        return 1.0;
    }
    let t = clamp(dist / radius, 0.0, 1.0);
    let base = 1.0 - t * t;
    if base <= 0.0 {
        return 0.0;
    }
    return pow(base, 2.0 * falloff);
}

fn smooth_hermite(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = clamp((x - edge0) / (edge1 - edge0), 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

fn cone_factor(
    to_pixel: vec2<f32>,
    dist: f32,
    kind: u32,
    direction: vec2<f32>,
    inner_angle: f32,
    outer_angle: f32,
) -> f32 {
    if kind == 0u || dist <= 1.0e-4 {
        return 1.0;
    }
    let dir_len = length(direction);
    var dir = vec2<f32>(1.0, 0.0);
    if dir_len > 1.0e-6 {
        dir = direction / dir_len;
    }
    let facing = clamp(dot(to_pixel / dist, dir), -1.0, 1.0);
    let angle = acos(facing);
    if !(outer_angle > inner_angle) {
        if angle <= inner_angle {
            return 1.0;
        }
        return 0.0;
    }
    return 1.0 - smooth_hermite(inner_angle, outer_angle, angle);
}

fn layer_lit(code: u32, mask: u32) -> bool {
    if code == 0u {
        return false;
    }
    if code == 255u {
        return mask == 0xffffffffu;
    }
    if code >= 1u && code <= 32u {
        return (mask & (1u << (code - 1u))) != 0u;
    }
    return false;
}

@fragment
fn fs_light(in: LightOut) -> @location(0) vec4<f32> {
    let px = vec2<i32>(i32(in.position.x), i32(in.position.y));
    let texel = textureLoad(light_normal, px, 0);
    let code = u32(texel.a * 255.0 + 0.5);
    if !layer_lit(code, in.layers) {
        discard;
    }
    let to_pixel = in.world - in.light_pos;
    let dist = length(to_pixel);
    if !(in.radius > 0.0) || dist > in.radius {
        discard;
    }
    let shadow_row = in.kind_shadow.y;
    if shadow_row > 0u && dist > 1.0e-4 {
        let angle = atan2(to_pixel.y, to_pixel.x);
        let u = (angle + PI) / TAU;
        let col = i32(u32(floor(u * SHADOW_RES)) & SHADOW_RES_MASK);
        let stored = textureLoad(shadow_tex, vec2<i32>(col, i32(shadow_row - 1u)), 0).r;
        if dist / in.radius > stored + SHADOW_BIAS {
            discard;
        }
    }
    var n = texel.rgb * 2.0 - 1.0;
    let nlen = length(n);
    if nlen < 1.0e-4 {
        n = vec3<f32>(0.0, 0.0, 1.0);
    } else {
        n = n / nlen;
    }
    let ell = vec3<f32>(in.light_pos - in.world, in.height);
    let llen = length(ell);
    if llen < 1.0e-8 {
        discard;
    }
    let ndotl = max(dot(n, ell / llen), 0.0);
    let cone = cone_factor(to_pixel, dist, in.kind_shadow.x, in.direction, in.inner_angle, in.outer_angle);
    let scale = in.intensity * attenuate(dist, in.radius, in.falloff) * cone * ndotl * store_scale;
    return vec4<f32>(in.color * scale, 0.0);
}

@vertex
fn vs_composite(@builtin(vertex_index) vertex: u32) -> CompositeOut {
    let c = corner(vertex);
    return CompositeOut(vec4<f32>(c * 2.0 - 1.0, 0.0, 1.0));
}

@fragment
fn fs_composite(in: CompositeOut) -> @location(0) vec4<f32> {
    let px = vec2<i32>(i32(in.position.x), i32(in.position.y));
    let color = textureLoad(color_tex, px, 0);
    var light = textureLoad(accum_tex, px, 0).rgb * composite_params.scale;
    if composite_params.bands >= 2.0 {
        light = floor(light * composite_params.bands) / (composite_params.bands - 1.0);
    }
    return vec4<f32>(color.rgb * light, color.a);
}
