// SPDX-License-Identifier: MPL-2.0
// Browser Low tier (WebGL2) forward shader (spec 141 § 3, ADR-11410).
//
// Uniform blocks and sampled textures only: no storage buffers, storage textures, compute or
// cube arrays, so every entry point translates to GLSL ES 3.00 (checked by
// `web_game::shader_gate::tests::web_low_has_no_forbidden_resources`). Instances come from a
// vertex buffer (3x4 affine rows + lightmap scale/offset). Lights are a fixed uniform array.
// Indirect light is a baked lightmap or L2 SH irradiance; the sun has two fixed cascades in one
// depth atlas. The tone map runs here and the target is SDR.
//
// Bind groups: 0 frame + shadow atlas, 1 material, 2 skin palette (vs_skinned, vs_shadow_skinned
// and vs_shadow_skinned_masked only), 3 shadow pass (the four vs_shadow* entries only;
// fs_shadow_masked also reads group 1). Uniform sizes: Frame 1200 B, Material 80 B, Skin 3072 B,
// ShadowPass 64 B, all far inside WebGL2's 16 KiB binding limit.

struct Light {
    // xyz world position, w range (0 = directional, not used for punctual lights).
    position_range: vec4<f32>,
    // rgb linear color times intensity, w unused.
    color: vec4<f32>,
    // xyz spot direction, w cosine of the outer cone (-1 for a point light).
    direction_cone: vec4<f32>,
};

struct Frame {
    view_proj: mat4x4<f32>,
    // xyz camera position, w time in seconds (wrapped by the host).
    camera_time: vec4<f32>,
    // xyz direction toward the sun, w punctual light count.
    sun_dir_count: vec4<f32>,
    // rgb sun color times illuminance, w exposure multiplier.
    sun_color_exposure: vec4<f32>,
    // L2 SH irradiance, rgb per coefficient (Ramamoorthi-Hanrahan basis order).
    sh: array<vec4<f32>, 9>,
    cascade_view_proj: array<mat4x4<f32>, 2>,
    // x split distance of cascade 0, y far distance of cascade 1, z depth bias, w normal bias.
    cascade_params: vec4<f32>,
    // rgb fog color, w density per metre.
    fog: vec4<f32>,
    // x fog base height, y height falloff, z tone-map white point, w 1 = encode sRGB in-shader.
    fog_height_output: vec4<f32>,
    lights: array<Light, 16>,
};

struct Material {
    base_color: vec4<f32>,
    // rgb emissive, w alpha cutoff (fs_masked).
    emissive_cutoff: vec4<f32>,
    // x metallic, y roughness, z normal scale, w occlusion strength.
    params: vec4<f32>,
    // x 1 = lightmapped, y water scroll speed, z water normal tiling, w water fresnel floor.
    flags: vec4<f32>,
    // rgb deep-water color, w water opacity at normal incidence.
    water_deep: vec4<f32>,
};

struct Skin {
    // Three rows (a 3x4 affine matrix) per joint, 64 joints.
    rows: array<vec4<f32>, 192>,
};

struct ShadowPass {
    view_proj: mat4x4<f32>,
};

@group(0) @binding(0) var<uniform> frame: Frame;
@group(0) @binding(1) var shadow_atlas: texture_depth_2d;
@group(0) @binding(2) var shadow_sampler: sampler_comparison;

@group(1) @binding(0) var<uniform> material: Material;
@group(1) @binding(1) var base_tex: texture_2d<f32>;
@group(1) @binding(2) var normal_tex: texture_2d<f32>;
@group(1) @binding(3) var mr_tex: texture_2d<f32>;
@group(1) @binding(4) var emissive_tex: texture_2d<f32>;
@group(1) @binding(5) var material_sampler: sampler;
@group(1) @binding(6) var lightmap_tex: texture_2d<f32>;
@group(1) @binding(7) var lightmap_sampler: sampler;

@group(2) @binding(0) var<uniform> skin: Skin;

@group(3) @binding(0) var<uniform> shadow_pass: ShadowPass;

struct StaticIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) tangent: vec4<f32>,
    @location(3) uv0: vec2<f32>,
    @location(4) uv1: vec2<f32>,
    @location(5) model_row0: vec4<f32>,
    @location(6) model_row1: vec4<f32>,
    @location(7) model_row2: vec4<f32>,
    @location(8) lightmap_rect: vec4<f32>,
};

struct SkinnedIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) tangent: vec4<f32>,
    @location(3) uv0: vec2<f32>,
    @location(4) uv1: vec2<f32>,
    @location(5) model_row0: vec4<f32>,
    @location(6) model_row1: vec4<f32>,
    @location(7) model_row2: vec4<f32>,
    @location(8) lightmap_rect: vec4<f32>,
    @location(9) joints: vec4<u32>,
    @location(10) weights: vec4<f32>,
};

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) world_tangent: vec4<f32>,
    @location(3) uv0: vec2<f32>,
    @location(4) uv1: vec2<f32>,
};

fn affine_point(r0: vec4<f32>, r1: vec4<f32>, r2: vec4<f32>, p: vec3<f32>) -> vec3<f32> {
    let h = vec4<f32>(p, 1.0);
    return vec3<f32>(dot(r0, h), dot(r1, h), dot(r2, h));
}

fn affine_dir(r0: vec4<f32>, r1: vec4<f32>, r2: vec4<f32>, d: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(dot(r0.xyz, d), dot(r1.xyz, d), dot(r2.xyz, d));
}

// Instance transforms are rigid or uniformly scaled (the cook bakes non-uniform scale into the
// mesh for the Low tier), so normals transform with the same rows and are renormalized.
fn finish(world: vec3<f32>, n: vec3<f32>, t: vec4<f32>, uv0: vec2<f32>, uv1: vec2<f32>, rect: vec4<f32>) -> VsOut {
    var out: VsOut;
    out.clip = frame.view_proj * vec4<f32>(world, 1.0);
    out.world_pos = world;
    out.world_normal = normalize(n);
    out.world_tangent = vec4<f32>(normalize(t.xyz), t.w);
    out.uv0 = uv0;
    out.uv1 = uv1 * rect.xy + rect.zw;
    return out;
}

@vertex
fn vs_static(v: StaticIn) -> VsOut {
    let world = affine_point(v.model_row0, v.model_row1, v.model_row2, v.position);
    let n = affine_dir(v.model_row0, v.model_row1, v.model_row2, v.normal);
    let t = affine_dir(v.model_row0, v.model_row1, v.model_row2, v.tangent.xyz);
    return finish(world, n, vec4<f32>(t, v.tangent.w), v.uv0, v.uv1, v.lightmap_rect);
}

struct SkinRows {
    r0: vec4<f32>,
    r1: vec4<f32>,
    r2: vec4<f32>,
};

fn identity_skin() -> SkinRows {
    var m: SkinRows;
    m.r0 = vec4<f32>(1.0, 0.0, 0.0, 0.0);
    m.r1 = vec4<f32>(0.0, 1.0, 0.0, 0.0);
    m.r2 = vec4<f32>(0.0, 0.0, 1.0, 0.0);
    return m;
}

// Weight-normalized sum of the joints' affine rows (linear blend skinning, bounded palette).
// Matches `cpu_skin_positions`: zero total weight or an out-of-range joint with positive weight
// keeps the bind pose (identity rows). Shared by the forward and skinned shadow entries
// (`vs_skinned`, `vs_shadow_skinned`, `vs_shadow_skinned_masked`), so a skinned caster's shadow
// matches its forward pose and CPU-skinned non-opaque meshes exactly.
fn blend_skin(joints: vec4<u32>, weights: vec4<f32>) -> SkinRows {
    var total = 0.0;
    for (var k = 0u; k < 4u; k = k + 1u) {
        let w = weights[k];
        if w > 0.0 {
            if joints[k] >= 64u {
                return identity_skin();
            }
            total = total + w;
        }
    }
    if total <= 0.0 {
        return identity_skin();
    }
    var m: SkinRows;
    m.r0 = vec4<f32>(0.0);
    m.r1 = vec4<f32>(0.0);
    m.r2 = vec4<f32>(0.0);
    for (var k = 0u; k < 4u; k = k + 1u) {
        let w = weights[k];
        if w > 0.0 {
            let j = min(joints[k], 63u) * 3u;
            let s = w / total;
            m.r0 = m.r0 + skin.rows[j] * s;
            m.r1 = m.r1 + skin.rows[j + 1u] * s;
            m.r2 = m.r2 + skin.rows[j + 2u] * s;
        }
    }
    return m;
}

@vertex
fn vs_skinned(v: SkinnedIn) -> VsOut {
    let m = blend_skin(v.joints, v.weights);
    let local = affine_point(m.r0, m.r1, m.r2, v.position);
    let ln = affine_dir(m.r0, m.r1, m.r2, v.normal);
    let lt = affine_dir(m.r0, m.r1, m.r2, v.tangent.xyz);
    let world = affine_point(v.model_row0, v.model_row1, v.model_row2, local);
    let n = affine_dir(v.model_row0, v.model_row1, v.model_row2, ln);
    let t = affine_dir(v.model_row0, v.model_row1, v.model_row2, lt);
    return finish(world, n, vec4<f32>(t, v.tangent.w), v.uv0, v.uv1, v.lightmap_rect);
}

@vertex
fn vs_shadow(v: StaticIn) -> @builtin(position) vec4<f32> {
    let world = affine_point(v.model_row0, v.model_row1, v.model_row2, v.position);
    return shadow_pass.view_proj * vec4<f32>(world, 1.0);
}

// Palette-skinned casters: the forward pose (blend_skin), then the cascade's projection. Draws
// with fs_shadow, the skin palette at group 2 and the skin vertex stream at slot 2.
@vertex
fn vs_shadow_skinned(v: SkinnedIn) -> @builtin(position) vec4<f32> {
    let m = blend_skin(v.joints, v.weights);
    let local = affine_point(m.r0, m.r1, m.r2, v.position);
    let world = affine_point(v.model_row0, v.model_row1, v.model_row2, local);
    return shadow_pass.view_proj * vec4<f32>(world, 1.0);
}

// Depth-only pass: the fragment writes nothing.
@fragment
fn fs_shadow() {
}

struct ShadowMaskedOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv0: vec2<f32>,
};

// Alpha-tested casters: the same transform as vs_shadow, plus the UV for the cutoff.
@vertex
fn vs_shadow_masked(v: StaticIn) -> ShadowMaskedOut {
    let world = affine_point(v.model_row0, v.model_row1, v.model_row2, v.position);
    var out: ShadowMaskedOut;
    out.clip = shadow_pass.view_proj * vec4<f32>(world, 1.0);
    out.uv0 = v.uv0;
    return out;
}

// Palette-skinned alpha-tested casters: the forward pose (blend_skin), cascade projection, plus
// the UV for the cutoff in fs_shadow_masked. Draws with the material at group 1, the skin
// palette at group 2, the shadow pass at group 3 and the skin vertex stream at slot 2.
@vertex
fn vs_shadow_skinned_masked(v: SkinnedIn) -> ShadowMaskedOut {
    let m = blend_skin(v.joints, v.weights);
    let local = affine_point(m.r0, m.r1, m.r2, v.position);
    let world = affine_point(v.model_row0, v.model_row1, v.model_row2, local);
    var out: ShadowMaskedOut;
    out.clip = shadow_pass.view_proj * vec4<f32>(world, 1.0);
    out.uv0 = v.uv0;
    return out;
}

// The same cutoff as fs_masked (base texture alpha times the material alpha), so a cut-out
// card casts the shadow of its opaque texels only. Writes depth only.
@fragment
fn fs_shadow_masked(i: ShadowMaskedOut) {
    let alpha = textureSample(base_tex, material_sampler, i.uv0).a * material.base_color.a;
    if alpha < material.emissive_cutoff.w {
        discard;
    }
}

const PI: f32 = 3.14159265;

// L2 SH irradiance in direction n (coefficients pre-convolved with the cosine lobe).
fn sh_irradiance(n: vec3<f32>) -> vec3<f32> {
    var e = frame.sh[0].rgb;
    e = e + frame.sh[1].rgb * n.y + frame.sh[2].rgb * n.z + frame.sh[3].rgb * n.x;
    e = e + frame.sh[4].rgb * (n.x * n.y) + frame.sh[5].rgb * (n.y * n.z);
    e = e + frame.sh[6].rgb * (3.0 * n.z * n.z - 1.0);
    e = e + frame.sh[7].rgb * (n.x * n.z) + frame.sh[8].rgb * (n.x * n.x - n.y * n.y);
    return max(e, vec3<f32>(0.0));
}

// GGX distribution, Smith-Schlick visibility and Schlick Fresnel (single specular lobe).
fn specular_term(n: vec3<f32>, v: vec3<f32>, l: vec3<f32>, f0: vec3<f32>, roughness: f32) -> vec3<f32> {
    let h = normalize(v + l);
    let nh = max(dot(n, h), 0.0);
    let nv = max(dot(n, v), 1e-4);
    let nl = max(dot(n, l), 1e-4);
    let vh = max(dot(v, h), 0.0);
    let a = roughness * roughness;
    let a2 = a * a;
    let d_den = nh * nh * (a2 - 1.0) + 1.0;
    let d = a2 / (PI * d_den * d_den);
    let k = a * 0.5;
    let vis = 0.25 / ((nv * (1.0 - k) + k) * (nl * (1.0 - k) + k));
    let fresnel = f0 + (vec3<f32>(1.0) - f0) * pow(1.0 - vh, 5.0);
    return d * vis * fresnel;
}

fn shade_light(n: vec3<f32>, v: vec3<f32>, l: vec3<f32>, radiance: vec3<f32>, albedo: vec3<f32>, f0: vec3<f32>, metallic: f32, roughness: f32) -> vec3<f32> {
    let nl = max(dot(n, l), 0.0);
    let diffuse = albedo * (1.0 - metallic) / PI;
    return (diffuse + specular_term(n, v, l, f0, roughness)) * radiance * nl;
}

// Smooth range window for punctual lights.
fn range_falloff(dist: f32, range: f32) -> f32 {
    let r = dist / max(range, 1e-3);
    let window = clamp(1.0 - r * r * r * r, 0.0, 1.0);
    return window * window / (dist * dist + 1.0);
}

// Cascade 0 occupies the left half of the atlas, cascade 1 the right half. The comparison
// sampler filters 2x2 in hardware; four offset taps widen the kernel.
fn sun_visibility(world: vec3<f32>, n: vec3<f32>) -> f32 {
    let dist = distance(world, frame.camera_time.xyz);
    let far = frame.cascade_params.y;
    if dist >= far {
        return 1.0;
    }
    let pick = select(1u, 0u, dist < frame.cascade_params.x);
    let biased = world + n * frame.cascade_params.w;
    let clip = frame.cascade_view_proj[pick] * vec4<f32>(biased, 1.0);
    let ndc = clip.xyz / clip.w;
    let uv_local = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    let uv = vec2<f32>(uv_local.x * 0.5 + f32(pick) * 0.5, uv_local.y);
    let depth = ndc.z - frame.cascade_params.z;
    let texel = 1.0 / vec2<f32>(textureDimensions(shadow_atlas));
    var lit = 0.0;
    lit = lit + textureSampleCompareLevel(shadow_atlas, shadow_sampler, uv + vec2<f32>(-0.5, -0.5) * texel, depth);
    lit = lit + textureSampleCompareLevel(shadow_atlas, shadow_sampler, uv + vec2<f32>(0.5, -0.5) * texel, depth);
    lit = lit + textureSampleCompareLevel(shadow_atlas, shadow_sampler, uv + vec2<f32>(-0.5, 0.5) * texel, depth);
    lit = lit + textureSampleCompareLevel(shadow_atlas, shadow_sampler, uv + vec2<f32>(0.5, 0.5) * texel, depth);
    let inside = all(uv_local >= vec2<f32>(0.0)) && all(uv_local <= vec2<f32>(1.0));
    return select(1.0, lit * 0.25, inside);
}

// Exponential height fog integrated along the view ray (closed form for density
// fog.w * exp(-falloff * (height - base))).
fn apply_fog(color: vec3<f32>, world: vec3<f32>) -> vec3<f32> {
    let cam = frame.camera_time.xyz;
    let dist = distance(world, cam);
    let falloff = max(frame.fog_height_output.y, 1e-4);
    let base = frame.fog_height_output.x;
    let dh = world.y - cam.y;
    let start = exp(-falloff * (cam.y - base));
    let ratio = select((1.0 - exp(-falloff * dh)) / (falloff * dh), 1.0, abs(dh) < 1e-3);
    let optical = frame.fog.w * dist * start * ratio;
    let t = clamp(exp(-optical), 0.0, 1.0);
    return mix(frame.fog.rgb, color, t);
}

// Exposure, then an extended Reinhard curve on luminance with a configurable white point, and an
// in-shader sRGB encode when the swapchain format is linear (WebGL2 canvases may be).
fn tone_map(hdr: vec3<f32>) -> vec3<f32> {
    let c = hdr * frame.sun_color_exposure.w;
    let white = max(frame.fog_height_output.z, 1.0);
    let lum = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    let mapped = lum * (1.0 + lum / (white * white)) / (1.0 + lum);
    let ldr = clamp(c * (mapped / max(lum, 1e-5)), vec3<f32>(0.0), vec3<f32>(1.0));
    let encoded = select(
        1.055 * pow(ldr, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055),
        ldr * 12.92,
        ldr <= vec3<f32>(0.0031308),
    );
    return select(ldr, encoded, frame.fog_height_output.w > 0.5);
}

struct Surface {
    albedo: vec3<f32>,
    alpha: f32,
    n: vec3<f32>,
    metallic: f32,
    roughness: f32,
    occlusion: f32,
    emissive: vec3<f32>,
    baked: vec3<f32>,
};

// Every texture is sampled unconditionally (uniform control flow for implicit-derivative
// sampling); the lightmap/SH choice is a select on a material uniform.
fn surface(i: VsOut) -> Surface {
    let base = textureSample(base_tex, material_sampler, i.uv0) * material.base_color;
    let nt = textureSample(normal_tex, material_sampler, i.uv0).xyz * 2.0 - vec3<f32>(1.0);
    let mr = textureSample(mr_tex, material_sampler, i.uv0);
    let em = textureSample(emissive_tex, material_sampler, i.uv0).rgb * material.emissive_cutoff.rgb;
    let lm = textureSample(lightmap_tex, lightmap_sampler, i.uv1).rgb;
    let ng = normalize(i.world_normal);
    let t = normalize(i.world_tangent.xyz - ng * dot(ng, i.world_tangent.xyz));
    let b = cross(ng, t) * i.world_tangent.w;
    let scaled = vec3<f32>(nt.xy * material.params.z, nt.z);
    var s: Surface;
    s.albedo = base.rgb;
    s.alpha = base.a;
    s.n = normalize(t * scaled.x + b * scaled.y + ng * scaled.z);
    s.metallic = clamp(material.params.x * mr.b, 0.0, 1.0);
    s.roughness = clamp(material.params.y * mr.g, 0.045, 1.0);
    s.occlusion = mix(1.0, mr.r, material.params.w);
    s.emissive = em;
    s.baked = select(sh_irradiance(s.n), lm, material.flags.x > 0.5);
    return s;
}

fn lighting(s: Surface, world: vec3<f32>) -> vec3<f32> {
    let v = normalize(frame.camera_time.xyz - world);
    let f0 = mix(vec3<f32>(0.04), s.albedo, s.metallic);
    let sun_l = normalize(frame.sun_dir_count.xyz);
    var color = shade_light(s.n, v, sun_l, frame.sun_color_exposure.rgb, s.albedo, f0, s.metallic, s.roughness)
        * sun_visibility(world, s.n);
    let count = min(u32(max(frame.sun_dir_count.w, 0.0)), 16u);
    for (var k = 0u; k < count; k = k + 1u) {
        let light = frame.lights[k];
        let to_light = light.position_range.xyz - world;
        let dist = length(to_light);
        let l = to_light / max(dist, 1e-4);
        let cone = light.direction_cone.w;
        let cos_angle = dot(-l, normalize(light.direction_cone.xyz));
        let spot = select(smoothstep(cone, mix(cone, 1.0, 0.1), cos_angle), 1.0, cone <= -1.0);
        let radiance = light.color.rgb * range_falloff(dist, light.position_range.w) * spot;
        color = color + shade_light(s.n, v, l, radiance, s.albedo, f0, s.metallic, s.roughness);
    }
    let diffuse_ambient = s.baked * s.albedo * (1.0 - s.metallic) * s.occlusion;
    let specular_ambient = sh_irradiance(reflect(-v, s.n)) * f0 * s.occlusion * (1.0 - s.roughness * 0.5);
    return color + diffuse_ambient + specular_ambient + s.emissive;
}

@fragment
fn fs_opaque(i: VsOut) -> @location(0) vec4<f32> {
    let s = surface(i);
    return vec4<f32>(tone_map(apply_fog(lighting(s, i.world_pos), i.world_pos)), 1.0);
}

@fragment
fn fs_masked(i: VsOut) -> @location(0) vec4<f32> {
    let s = surface(i);
    let rgb = tone_map(apply_fog(lighting(s, i.world_pos), i.world_pos));
    if s.alpha < material.emissive_cutoff.w {
        discard;
    }
    return vec4<f32>(rgb, 1.0);
}

// Sorted transparency (CPU back-to-front): premultiplied alpha output.
@fragment
fn fs_transparent(i: VsOut) -> @location(0) vec4<f32> {
    let s = surface(i);
    let rgb = tone_map(apply_fog(lighting(s, i.world_pos), i.world_pos));
    return vec4<f32>(rgb * s.alpha, s.alpha);
}

// Forward water material: two scrolling normal-map samples, Fresnel blend between the deep
// color and the SH sky in the reflected direction, sun specular, premultiplied alpha.
@fragment
fn fs_water(i: VsOut) -> @location(0) vec4<f32> {
    let time = frame.camera_time.w * material.flags.y;
    let tiling = max(material.flags.z, 1e-3);
    let uv_a = i.world_pos.xz * tiling + vec2<f32>(time, time * 0.37);
    let uv_b = i.world_pos.xz * (tiling * 1.7) - vec2<f32>(time * 0.61, time * 0.23);
    let na = textureSample(normal_tex, material_sampler, uv_a).xyz * 2.0 - vec3<f32>(1.0);
    let nb = textureSample(normal_tex, material_sampler, uv_b).xyz * 2.0 - vec3<f32>(1.0);
    let lm = textureSample(lightmap_tex, lightmap_sampler, i.uv1).rgb;
    let ripple = (na.xy + nb.xy) * 0.5 * material.params.z;
    let n = normalize(vec3<f32>(ripple.x, 1.0, ripple.y));
    let v = normalize(frame.camera_time.xyz - i.world_pos);
    let nv = clamp(dot(n, v), 0.0, 1.0);
    let floor_f = material.flags.w;
    let fresnel = floor_f + (1.0 - floor_f) * pow(1.0 - nv, 5.0);
    let sky = sh_irradiance(reflect(-v, n)) / PI;
    let ambient = select(sh_irradiance(n), lm, material.flags.x > 0.5);
    let body = material.water_deep.rgb * ambient / PI;
    let sun_l = normalize(frame.sun_dir_count.xyz);
    let glint = specular_term(n, v, sun_l, vec3<f32>(0.02), 0.08) * frame.sun_color_exposure.rgb
        * max(dot(n, sun_l), 0.0) * sun_visibility(i.world_pos, n);
    let hdr = mix(body, sky, fresnel) + glint;
    let alpha = clamp(mix(material.water_deep.w, 1.0, fresnel), 0.0, 1.0);
    let rgb = tone_map(apply_fog(hdr, i.world_pos));
    return vec4<f32>(rgb * alpha, alpha);
}
