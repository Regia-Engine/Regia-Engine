// SPDX-License-Identifier: MPL-2.0
// The lite forward fragment shader of the Mobile tiers on tile GPUs (ADR-1874,
// `crate::forward_lite`). `lab_forward.wgsl` stays the one desktop shader: its register pressure,
// not any single feature, is what a phone pays for (0.15-0.39 us per pixel on a Mali-G78 and an
// Adreno 643, ADR-1749), so this file is a separate small shader rather than more `#ifdef`s there.
//
// It draws opaque and masked standard materials on the CPU draw path, with the lab vertex stage
// and the same pipeline layout (a subset of its bindings). Blended, transmissive, graph and
// mask-decal draws keep their own pipelines. With `LIGHTMAP` it draws lightmap receivers
// (ADR-2107): the lab `LIGHTMAP` vertex stage, one bilinear fetch at Low, one more for the direction
// at High.
//
// What a frame here gives up against `lab_forward.wgsl`: skin, eye, hair, sheen, clearcoat and
// anisotropy shade as the standard surface; no detail maps, wear or parallax; no specular AA; no
// multi-scatter IBL, and the occlusion map as it is on the sky light (a lightmap receiver's baked
// light takes the lab shader's multi-scatter share and multi-bounce occlusion, ADR-5945); no SSAO,
// contact shadows, probes, baked GI volumes, mesh occluders, terrain sky occlusion, ground bounce
// or translucent shadows; the local light loop stops at `MAX_LIGHTS`.
//
// `FORWARD_LITE_LOW`: one sun cascade (Mobile Low plans one), hardware 2x2 PCF, 4 local lights, no
// local shadows. `FORWARD_LITE_HIGH`: two sun cascades (Mobile High plans two; no cross-fade), four
// bilinear taps, 8 local lights, one hardware 2x2 tap for a local shadow. Exactly one of the two is
// defined. Either tier reads every cascade a frame planned (a tier forced onto another profile,
// ADR-2403), one tap set per pixel.

// The texture table variant (`TEXTURE_TABLE`, ADR-863) declares a `binding_array`, which naga
// accepts only with this extension enabled, and naga_oil reads `enable` only at the top of a file:
// on for every variant, as in `lab_forward.wgsl`. Without it a lite tier on a table device failed to
// compose (ADR-7254).
enable wgpu_binding_array;

#import regia::utils
#import regia::pbr::lighting
#import regia::clustering
#import regia::shadows
#import regia::fog
#import regia::aerial
#import regia::forward::ltc::{safe_unit, ltc_edge, ltc_sphere}
#import regia::forward::util::{cube_face, override_emissive, override_tint, override_wetness, yaw_rotate}
#ifdef LITE_SURFACE_WEATHER
#import regia::forward::surface_weather
#endif
#ifdef LIGHTMAP
#import regia::ddgi
#import regia::forward::occlusion
#endif
#import regia::forward::capsule_shading

#ifdef FORWARD_LITE_LOW
const MAX_LIGHTS: u32 = 4u;
#endif
#ifdef FORWARD_LITE_HIGH
const MAX_LIGHTS: u32 = 8u;
#endif

// The interface and uniform blocks below are `lab_forward.wgsl`'s, field for field (the unit test
// `forward_lite::tests::the_lite_blocks_are_the_lab_blocks` compares them).

struct LabFrame {
    view_proj: mat4x4<f32>,
    view: mat4x4<f32>,
    camera_pos: vec4<f32>,
    params: vec4<f32>,
    screen: vec4<f32>,
    extra: vec4<f32>,
    post_exposure: vec4<f32>,
    fog_params: vec4<f32>,
    fog_color: vec4<f32>,
    quality: vec4<f32>,
    prev_view_proj: mat4x4<f32>,
    unjittered_view_proj: mat4x4<f32>,
    pcss: vec4<f32>,
    interior_center: vec4<f32>,
    interior_half: vec4<f32>,
    fill_dir: vec4<f32>,
    fill_color: vec4<f32>,
    specular_aa: vec4<f32>,
    cloud_sun: vec4<f32>,
    env_ground: vec4<f32>,
    env_ground_light: vec4<f32>,
    env_view: vec4<f32>,
    background: array<vec4<f32>, 3>,
    capture_center: array<vec4<f32>, 4>,
    capture_half: array<vec4<f32>, 4>,
    // Surface weather (spec 99 § 6.5): wetness, puddles, snow cover, ripple. Read only by the
    // `LITE_SURFACE_WEATHER` variant, which a dry frame never composes.
    weather: vec4<f32>,
    // The weather clock, the occlusion tile (-1 none), its extent, the precipitation's extinction.
    weather2: vec4<f32>,
    // Same trailing clock as `lab_forward.wgsl`. Mobile standard materials do not read it.
    clock: vec4<f32>,
    // Lights-and-views block (ADR-7211, `LightsViewsUniform`): x = the debug view
    // (`lights_views::shading_view_code`, 0 lit), y = extra directional lights, z = ambient volumes.
    view_mode: vec4<f32>,
    // Extra directional lights (up to 3): travel direction (w = 1), then color · lux.
    extra_dir: array<vec4<f32>, 6>,
    // Ambient volumes (up to 4): centre (w = blend distance), half extents, irradiance (lux).
    ambient_box: array<vec4<f32>, 12>,
    // Ambient volumes: the rotation from the world into each box's frame (quaternion xyzw, ADR-7275).
    ambient_rot: array<vec4<f32>, 4>,
    // Capsule occlusion (ADR-11270, `capsule_occlusion.rs`): x = capsules, y = characters (0 = off),
    // z = strength, w = 1 for the debug view.
    capsule_head: vec4<f32>,
    // Per character: bounding centre (w = reach), then first capsule and capsule count.
    capsule_chars: array<vec4<f32>, 32>,
    // Per capsule: one end (w = radius), the other end.
    capsules: array<vec4<f32>, 512>,
    // Linear RGB multiplier on the flat ambient (`post_exposure.w`) and its interior floor. w = 1 shades
    // the flat ambient with the procedural sky's colors (`sky_color`); w = 0 drops them, so rgb alone is
    // the ambient's color (`Environment::ambient_color`).
    ambient_tint: vec4<f32>,
    // Interior volumes each fragment is classified against (ADR-14801, `interior_shade_slots`):
    // x = volumes in use (0 unless `interior_center` is set).
    interior_list_head: vec4<f32>,
    // Row 0 is the eye's box, then the volumes nearest the eye. 32 volumes
    // (`MAX_INTERIOR_SHADE_VOLUMES`); the same bytes as 64 vec4 rows.
    interior_boxes: array<InteriorBox, 32>,
    // The studio image light's lookup yaw (`LabFrame::env_yaw`): x = cos, y = sin of the azimuth
    // rotation around world +Y, z = 1 when camera-relative. [1, 0, 0, 0] (yaw 0) changes nothing.
    env_yaw: vec4<f32>,
}

// One interior volume of `LabFrame::interior_boxes`: 32 bytes, the centre in the first 16 and the
// half extents (grown by the 2 cm face margin) in the second.
struct InteriorBox {
    center: vec3<f32>,
    extent: vec3<f32>,
}

struct GpuLight {
    position_kind: vec4<f32>,
    color_intensity: vec4<f32>,
    direction_radius: vec4<f32>,
    cone_shadow: vec4<f32>,
    specular_cone: vec4<f32>,
    polynomial: vec4<f32>,
}

struct DirectionalLight {
    direction: vec3<f32>,
    _pad0: u32,
    color: vec3<f32>,
    illuminance: f32,
}

struct LabMaterial {
    base_color: vec4<f32>,
    factors: vec4<f32>,
    emissive: vec4<f32>,
    alpha: vec4<f32>,
    detail: vec4<f32>,
    detail_fade: vec4<f32>,
    coat: vec4<f32>,
    response: vec4<f32>,
    wear: vec4<f32>,
    wear_tint: vec4<f32>,
    pom: vec4<f32>,
    transmit: vec4<f32>,
    shading: vec4<f32>,
    shading_a: vec4<f32>,
    shading_b: vec4<f32>,
    shading_c: vec4<f32>,
    sheen: vec4<f32>,
    hair_a: vec4<f32>,
    hair_b: vec4<f32>,
    hair_c: vec4<f32>,
    hair_d: vec4<f32>,
    hair_e: vec4<f32>,
    uv_tile: vec4<f32>,
#ifdef TEXTURE_TABLE
    texture_indices: vec4<u32>,
#endif
#ifdef MATERIAL_GRAPH
    graph: array<vec4<f32>, 16>,
    // Base offsets into `shared_params` for up to 4 shared parameter sets (MAT-07, ADR-14897).
    shared_bases: vec4<u32>,
#endif
}

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) world_position: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) world_tangent: vec4<f32>,
    @location(4) color: vec4<f32>,
    @location(5) @interpolate(flat) lod_dither: f32,
    @location(8) @interpolate(flat) overrides: vec2<u32>,
#ifdef LIGHTMAP
    @location(9) lightmap_uv: vec2<f32>,
    @location(10) @interpolate(flat) lightmap_scale_offset: vec4<f32>,
#endif
}

struct ShadowUniform {
    light_view_proj: mat4x4<f32>,
    split_distance: f32,
    bias: vec3<f32>,
}

struct ShadowUniforms {
    cascades: array<ShadowUniform, 4>,
    count: vec4<f32>,
}

@group(0) @binding(0) var<uniform> frame: LabFrame;
@group(0) @binding(1) var<uniform> dir_light: DirectionalLight;
@group(0) @binding(2) var<storage, read> lights: array<GpuLight>;
@group(0) @binding(3) var<storage, read> counts: array<u32>;
@group(0) @binding(4) var<storage, read> indices: array<u32>;
@group(0) @binding(5) var shadow_map_0: texture_depth_2d;
// The other sun cascades. The Mobile profiles plan as many as their tier reads (Low 1, High 2), so
// those frames never sample these; a lite tier forced onto a profile with more cascades
// (`FrameRenderer::set_forward_lite`, `REGIA_FORWARD_LITE`) reads every cascade it planned
// (ADR-2403): a cascade past the tier's count used to fall back to unshadowed sun.
@group(0) @binding(6) var shadow_map_1: texture_depth_2d;
@group(0) @binding(15) var shadow_map_2: texture_depth_2d;
@group(0) @binding(16) var shadow_map_3: texture_depth_2d;
@group(0) @binding(7) var shadow_samp: sampler_comparison;
@group(0) @binding(8) var<uniform> csm: ShadowUniforms;
@group(0) @binding(11) var irradiance_tex: texture_2d<f32>;
@group(0) @binding(12) var prefilter_tex: texture_2d<f32>;
@group(0) @binding(13) var brdf_lut: texture_2d<f32>;
@group(0) @binding(14) var ibl_samp: sampler;

#ifdef FORWARD_LITE_HIGH
struct ShadowTile {
    view_proj: mat4x4<f32>,
    uv: vec4<f32>,
    bias: vec4<f32>,
}

@group(0) @binding(9) var shadow_atlas: texture_depth_2d;
@group(0) @binding(10) var<storage, read> shadow_tiles: array<ShadowTile>;
#endif
// GGX LTC table (`lab_forward.wgsl` binding 32, `ltc.rs`): a `LightSourceLtc` sphere reads it with
// `textureLoad`. The frame's view group already binds it on every tier.
@group(0) @binding(32) var ltc_mat: texture_2d<f32>;
// The emitter probe atlas (`lab_forward.wgsl` binding 33): only its IES profile bands at the bottom are read here
// (`LightProfile`, ADR-2592; on the lite tiers since ADR-3247). The frame writes them on every tier.
@group(0) @binding(33) var emitter_probes: texture_2d<f32>;

#ifdef MATERIAL_SSBO
@group(2) @binding(0) var<storage, read> material: LabMaterial;
#else
@group(2) @binding(0) var<uniform> material: LabMaterial;
#endif

#ifdef TEXTURE_TABLE
@group(4) @binding(0) var texture_table: binding_array<texture_2d<f32>, #{TEXTURE_TABLE_SIZE}>;
@group(4) @binding(1) var tex_samp: sampler;

fn table_index(slot: u32) -> u32 {
    let word = material.texture_indices[slot >> 1u];
    return (word >> ((slot & 1u) * 16u)) & 0xffffu;
}
// The shared sampler set (ADR-2071, `lab_forward.wgsl` declares the same).
@group(4) @binding(3) var tex_samp_clamp: sampler;
@group(4) @binding(4) var tex_samp_point: sampler;
fn table_sample(slot: u32, uv: vec2<f32>) -> vec4<f32> {
    let choice = (material.texture_indices.w >> (16u + slot * 2u)) & 3u;
    if (choice == 1u) {
        return textureSample(texture_table[table_index(slot)], tex_samp_clamp, uv);
    }
    if (choice == 2u) {
        return textureSample(texture_table[table_index(slot)], tex_samp_point, uv);
    }
    return textureSample(texture_table[table_index(slot)], tex_samp, uv);
}
#else
@group(2) @binding(1) var albedo_tex: texture_2d<f32>;
@group(2) @binding(2) var tex_samp: sampler;
@group(2) @binding(3) var normal_tex: texture_2d<f32>;
@group(2) @binding(4) var occlusion_tex: texture_2d<f32>;
@group(2) @binding(5) var emissive_tex: texture_2d<f32>;
#endif

#ifdef LIGHTMAP
// The lab shader's group 3 without the draw block, which only the vertex stage reads.
@group(3) @binding(12) var lightmap_atlas: texture_2d<f32>;
@group(3) @binding(13) var lightmap_sampler: sampler;
@group(3) @binding(14) var<uniform> lightmap_params: LightmapParams;
@group(3) @binding(15) var lightmap_direction: texture_2d<f32>;
// @lightmap_lookup_source
#endif

// A tangent-space normal from its map's channel layout (`alpha.z` bits 1-2), as the lab shader.
fn decode_normal_sample(s: vec4<f32>) -> vec3<f32> {
    let channels = (u32(material.alpha.z + 0.5) >> 1u) & 3u;
    if (channels == 0u) {
        return s.xyz * 2.0 - vec3<f32>(1.0);
    }
    var xy = s.xy * 2.0 - vec2<f32>(1.0);
    if (channels == 2u) {
        xy = vec2<f32>(s.x, s.w) * 2.0 - vec2<f32>(1.0);
    }
    return vec3<f32>(xy, sqrt(max(1.0 - dot(xy, xy), 0.0)));
}

#ifdef ALPHA_TEST
// LOD cross-fade: the lab shader's Bayer test (`lod_dither_discard`), one fixed pattern per frame
// index.
fn lod_dither_rejects(code: f32, frag: vec2<f32>) -> bool {
    if (code == 0.0) {
        return false;
    }
    let t = u32(max(frame.quality.w, 0.0) + 0.5) & 15u;
    let ty = ((t >> 2u) & 1u) | ((t & 1u) << 1u);
    let tx = (((t >> 3u) & 1u) | (((t >> 1u) & 1u) << 1u)) ^ ty;
    let p = (vec2<u32>(frag) + vec2<u32>(tx, ty)) & vec2<u32>(3u);
    let v = p.x ^ p.y;
    let bayer = ((v & 1u) << 3u) | ((p.y & 1u) << 2u) | (((v >> 1u) & 1u) << 1u) | ((p.y >> 1u) & 1u);
    let d = (f32(bayer) + 0.5) / 16.0;
    if (code > 0.0) {
        return d >= code;
    }
    return d < -code;
}
#endif

// Equirectangular UV without `atan2` and `acos`, which drivers expand into long instruction runs.
// acos: Lagarde's linear fit (Inverse trigonometric functions GPU optimization for AMD GCN
// architecture, 2014). atan: Rajan, Wang and Inkol 2006, on the smaller ratio. The worst errors are
// in the unit test `forward_lite::tests::the_fast_equirect_fits_stay_inside_their_error`; the
// irradiance and prefilter maps are blurred far past them.
fn fast_equirect_uv(d: vec3<f32>) -> vec2<f32> {
    let ax = abs(d.x);
    let az = abs(d.z);
    let ratio = min(ax, az) / max(max(ax, az), 1e-6);
    let quarter = ratio * (0.7853982 + 0.273 * (1.0 - ratio));
    var phi = select(quarter, 1.5707963 - quarter, az > ax);
    phi = select(phi, 3.1415927 - phi, d.x < 0.0);
    phi = select(phi, -phi, d.z < 0.0);
    let ay = min(abs(d.y), 1.0);
    let acos_y = (1.5707963 - 0.156583 * ay) * sqrt(1.0 - ay);
    let theta = select(acos_y, 3.1415927 - acos_y, d.y < 0.0);
    return vec2<f32>(phi * 0.15915494 + 0.5, theta * 0.31830989);
}

// The split-sum scale and bias without a table fetch: Lazarov 2013 (Getting More Physical in Call
// of Duty: Black Ops II), with Karis 2014's fit (Physically Based Shading on Mobile, public blog).
fn env_brdf_approx(perceptual: f32, no_v: f32) -> vec2<f32> {
    let r = perceptual * vec4<f32>(-1.0, -0.0275, -0.572, 0.022) + vec4<f32>(1.0, 0.0425, 1.04, -0.04);
    let a004 = min(r.x * r.x, exp2(-9.28 * no_v)) * r.x + r.y;
    return vec2<f32>(-1.04, 1.04) * a004 + r.zw;
}

// Share of diffuse the analytic split-sum leaves at one cosine: 1 − clamp(F0·scale + bias, 0, 1).
fn lite_directional_leave(f0: vec3<f32>, perceptual: f32, mu: f32) -> vec3<f32> {
    let ab = env_brdf_approx(perceptual, clamp(mu, 0.0, 1.0));
    return vec3<f32>(1.0) - clamp(f0 * ab.x + vec3<f32>(ab.y), vec3<f32>(0.0), vec3<f32>(1.0));
}

// Direct compensated diffuse weight (ADR-15816): the minimum of the view leave and the light leave.
// Equal to the view leave when the cosines match, so a head-on fragment keeps one partition.
fn lite_reciprocal_diffuse_weight(f0: vec3<f32>, perceptual: f32, mu_o: f32, mu_i: f32) -> vec3<f32> {
    let w = min(lite_directional_leave(f0, perceptual, mu_o), lite_directional_leave(f0, perceptual, mu_i));
    // F0 of 1 is a perfect mirror. The analytic fit does not reach 1, so that channel keeps no diffuse.
    return select(w, vec3<f32>(0.0), f0 >= vec3<f32>(1.0));
}

// One light's diffuse plus specular, before colour and the cosine. GGX with Walter et al. 2007's D,
// correlated Smith visibility (Heitz 2014), Schlick Fresnel and the material's optional energy
// compensation, as the full shader (ADR-4930). DFG is fetched once per fragment, not per light.
// Under `BRDF_ENERGY_COMPENSATED` the caller's `diffuse_color` already carries the view leave.
// This function rescales that colour by min(leave(n·l), leave(n·v)) / leave(n·v), which is 1 when
// the cosines match (ADR-5622) and reciprocal in the two directions (ADR-15816).
fn lite_brdf(n: vec3<f32>, v: vec3<f32>, l: vec3<f32>, diffuse_color: vec3<f32>, f0: vec3<f32>, perceptual: f32, dfg: vec4<f32>) -> vec3<f32> {
    return lite_brdf_colored(n, v, l, diffuse_color, f0, perceptual, dfg, vec3<f32>(1.0), vec3<f32>(1.0));
}
fn lite_brdf_colored(n: vec3<f32>, v: vec3<f32>, l: vec3<f32>, diffuse_color: vec3<f32>, f0: vec3<f32>, perceptual: f32, dfg: vec4<f32>, diffuse_rgb: vec3<f32>, specular_rgb: vec3<f32>) -> vec3<f32> {
    let h = normalize(l + v);
    let nv = max(dot(n, v), 1e-5);
    let nl = max(dot(n, l), 1e-5);
    let f = regia::pbr::lighting::f_schlick(max(dot(l, h), 0.0), f0);
    let rough = perceptual * perceptual;
    let spec = f * regia::pbr::lighting::d_ggx(max(dot(n, h), 0.0), rough)
        * regia::pbr::lighting::v_smith_ggx_correlated(nv, nl, rough);
    let multi = material.response.y > 0.5;
#ifdef BRDF_ENERGY_COMPENSATED
    let leave_o = lite_directional_leave(f0, perceptual, nv);
    let diffuse_weight = lite_reciprocal_diffuse_weight(f0, perceptual, nv, nl) / max(leave_o, vec3<f32>(1e-4));
#else
    let es = clamp(f0 * dfg.x + vec3<f32>(dfg.y), vec3<f32>(0.0), vec3<f32>(1.0));
    let diffuse_weight = select(vec3<f32>(1.0) - f, vec3<f32>(1.0) - es, multi);
#endif
    let compensation = select(vec3<f32>(1.0), regia::pbr::lighting::energy_compensation(f0, dfg.z, dfg.w), multi);
    let diffuse_lobe = diffuse_color * diffuse_weight / regia::pbr::lighting::PI;
    let specular_lobe = spec * compensation;
    if all(diffuse_rgb == specular_rgb) { return (diffuse_lobe + specular_lobe) * diffuse_rgb; }
    return diffuse_lobe * diffuse_rgb + specular_lobe * specular_rgb;
}

// Depth bias and normal offset (texels) of the sun cascades, with a slope term in place of the lab
// shader's receiver-plane kernel, which a single hardware tap cannot use. `SUN_MAX_TAN` is the lab
// shader's `CSM_MAX_TAN`: a lower cap banded the faces the sun grazes on Mobile Low's coarse cascade.
// `material.shading.x` of an emission-only material (`crate::shading_model::MODEL_EMISSIVE`,
// ADR-10908): no light is evaluated, as the lab shader.
const MODEL_EMISSIVE: u32 = 3u;
// `material.alpha.z` bit 4 (`LabMaterial::fog` false, ADR-10908): no fog or rain extinction.
const MATERIAL_NO_FOG: u32 = 16u;
// Render override `skin.w` bit (`OVERRIDE_UNLIT_FOG`, `crate::UnlitFog`): shade unlit, then fog.
const OVERRIDE_UNLIT_FOG: u32 = 32u;
const SUN_DEPTH_BIAS_TEXELS: f32 = 1.5;
const SUN_NORMAL_OFFSET_TEXELS: f32 = 1.5;
const SUN_MAX_TAN: f32 = 12.0;

// `lab_forward.wgsl`'s `in_interior_volume` (ADR-14801): true when `p` lies in a volume of the
// frame's list (the eye's box first, each uploaded grown by the 2 cm face margin). Outdoor frames
// run no iterations; an interior frame tests at most `MAX_INTERIOR_SHADE_VOLUMES` boxes, stopping
// at the first hit.
fn in_interior_volume(p: vec3<f32>) -> bool {
    for (var i = 0u; i < u32(frame.interior_list_head.x); i++) {
        let interior_box = frame.interior_boxes[i];
        if (all(abs(p - interior_box.center) <= interior_box.extent)) {
            return true;
        }
    }
    return false;
}

// One hardware 2x2 compare tap in cascade `index`'s map.
fn cascade_tap(index: u32, uv: vec2<f32>, z: f32) -> f32 {
    switch index {
        case 0u: {
            return textureSampleCompareLevel(shadow_map_0, shadow_samp, uv, z);
        }
        case 1u: {
            return textureSampleCompareLevel(shadow_map_1, shadow_samp, uv, z);
        }
        case 2u: {
            return textureSampleCompareLevel(shadow_map_2, shadow_samp, uv, z);
        }
        default: {
            return textureSampleCompareLevel(shadow_map_3, shadow_samp, uv, z);
        }
    }
}

// Sun visibility from cascade `index`.
fn cascade_visibility(index: u32, world: vec3<f32>, n: vec3<f32>, no_l: f32) -> f32 {
    let bias = csm.cascades[index].bias;
    let texel_world = max(bias.x, 1e-6);
    let sin_theta = sqrt(max(1.0 - no_l * no_l, 0.0));
    let offset = world + n * (SUN_NORMAL_OFFSET_TEXELS * texel_world * sin_theta);
    let uvz = regia::shadows::shadow_uv_from_clip(csm.cascades[index].light_view_proj * vec4<f32>(offset, 1.0));
    if (uvz.x < 0.0 || uvz.y < 0.0 || uvz.x > 1.0 || uvz.y > 1.0) {
        return 1.0;
    }
    let tan_theta = min(sin_theta / max(no_l, 0.05), SUN_MAX_TAN);
    let z = uvz.z - SUN_DEPTH_BIAS_TEXELS * (1.0 + tan_theta) * texel_world * max(bias.y, 1e-9);
#ifdef FORWARD_LITE_HIGH
    // Four bilinear compare taps, half a texel out: the 3x3 box the Pcf3x3 row asks for.
    let t = 0.5 / f32(textureDimensions(shadow_map_0, 0).x);
    let a = vec2<f32>(t, t);
    let b = vec2<f32>(-t, t);
    return 0.25 * (cascade_tap(index, uvz.xy + a, z)
        + cascade_tap(index, uvz.xy - a, z)
        + cascade_tap(index, uvz.xy + b, z)
        + cascade_tap(index, uvz.xy - b, z));
#endif
#ifdef FORWARD_LITE_LOW
    return cascade_tap(index, uvz.xy, z);
#endif
}

// The cascade whose slice holds the pixel, of the ones the frame planned (one on Mobile Low, two on
// Mobile High; up to four on a forced tier, ADR-2403). Only the last cascade fades out; each one
// before it hands over to the next at its split.
fn sun_visibility(world: vec3<f32>, n: vec3<f32>, no_l: f32, view_z: f32) -> f32 {
    let count = clamp(u32(csm.count.x + 0.5), 1u, 4u);
    var index = 0u;
    for (var i = 0u; i + 1u < count; i = i + 1u) {
        if (view_z > csm.cascades[i].split_distance) {
            index = i + 1u;
        }
    }
    if (index + 1u < count) {
        return cascade_visibility(index, world, n, no_l);
    }
    let hi = csm.cascades[index].split_distance;
    let fade = clamp((hi - view_z) / max(hi * 0.15, 1e-3), 0.0, 1.0);
    if (fade <= 0.0) {
        return 1.0;
    }
    return mix(1.0, cascade_visibility(index, world, n, no_l), fade);
}

#ifdef FORWARD_LITE_HIGH
// One hardware 2x2 compare tap in the local-light atlas (the lab shader's mode 0, without the debug
// views).
fn atlas_visibility(tile_index: u32, world: vec3<f32>, n: vec3<f32>, l: vec3<f32>) -> f32 {
    let tile = shadow_tiles[tile_index];
    let perspective = tile.bias.z > 0.5;
    let w_at = (tile.view_proj * vec4<f32>(world, 1.0)).w;
    let texel_world = tile.bias.x * select(1.0, max(w_at, 1.0e-6), perspective);
    let clip = tile.view_proj * vec4<f32>(world + n * texel_world * 1.5, 1.0);
    let local = regia::shadows::shadow_uv_from_clip(clip);
    if (local.x < 0.0 || local.y < 0.0 || local.x > 1.0 || local.y > 1.0 || clip.w <= 0.0) {
        return 1.0;
    }
    let dz_dw = select(tile.bias.y, 1.0 / max(clip.w * clip.w * tile.bias.y, 1.0e-9), perspective);
    let ndl = max(clamp(dot(n, l), 0.0, 1.0), 0.16);
    let tan_theta = min(sqrt(max(1.0 - ndl * ndl, 0.0)) / ndl, 8.0);
    let half_texel = vec2<f32>(0.5 / max(frame.extra.y, 1.0));
    let uv = clamp(local.xy * tile.uv.xy + tile.uv.zw, tile.uv.zw + half_texel, tile.uv.zw + tile.uv.xy - half_texel);
    return textureSampleCompareLevel(shadow_atlas, shadow_samp, uv, local.z - (2.0 + tan_theta) * texel_world * dz_dw);
}

#ifdef LITE_EXTRA_DIR_SHADOW
// Visibility of an extra directional light at `world` (ADR-12692): the lab shader's
// `extra_dir_shadow` (ADR-10214) with the sun's lite filter. `code` is `w` of the light's color
// row: 0 = unshadowed, else the first of its consecutive atlas tiles + 1, plus 256 per cascade past
// the first. Each cascade is an orthographic tile (`bias` = texel meters, 1 / depth extent, 0, far
// view distance). The first cascade whose range holds `view_z` and whose square holds the offset
// receiver is read with one hardware 2x2 compare tap and `cascade_visibility`'s normal offset and
// slope-scaled bias. Over the last cascade's last tenth the shadow fades to lit; past it, lit.
fn lite_extra_dir_shadow(code: f32, world: vec3<f32>, n: vec3<f32>, no_l: f32, view_z: f32) -> f32 {
    let c = u32(max(code, 0.0) + 0.5);
    if ((c & 255u) == 0u) {
        return 1.0;
    }
    let first = (c & 255u) - 1u;
    let count = min((c >> 8u) + 1u, 4u);
    let atlas_px = max(frame.extra.y, 1.0);
    let sin_theta = sqrt(max(1.0 - no_l * no_l, 0.0));
    let tan_theta = min(sin_theta / max(no_l, 0.05), SUN_MAX_TAN);
    for (var k = 0u; k < count; k = k + 1u) {
        let tile = shadow_tiles[first + k];
        let range = tile.bias.w;
        if (view_z > range) {
            continue;
        }
        let texel_world = max(tile.bias.x, 1e-6);
        let offset = world + n * (SUN_NORMAL_OFFSET_TEXELS * texel_world * sin_theta);
        let local = regia::shadows::shadow_uv_from_clip(tile.view_proj * vec4<f32>(offset, 1.0));
        // One texel in from the square's edge, so the 2x2 tap never reads the neighbouring tile.
        let margin = 1.0 / max(tile.uv.x * atlas_px, 1.0);
        if (any(local.xy < vec2<f32>(margin)) || any(local.xy > vec2<f32>(1.0 - margin))) {
            continue;
        }
        let uv = local.xy * tile.uv.xy + tile.uv.zw;
        let z = min(local.z - SUN_DEPTH_BIAS_TEXELS * (1.0 + tan_theta) * texel_world * max(tile.bias.y, 1e-9), 1.0);
        let vis = textureSampleCompareLevel(shadow_atlas, shadow_samp, uv, z);
        if (k + 1u == count) {
            return mix(vis, 1.0, smoothstep(0.9 * range, range, view_z));
        }
        return vis;
    }
    return 1.0;
}
#endif
#endif

// M⁻¹ for `perceptual` roughness and n·v, bilinear between the LTC table's texels. The lite copy of
// `lab_forward.wgsl` `ltc_inverse` (the table is `LTC_SIZE` = 64 on a side).
const LTC_LAST: f32 = 63.0;
// Under this tangent of the angular radius a marked sphere leaves the tables for the representative
// point. Mirrors `ltc::LTC_SPHERE_MIN_TAN`.
const LTC_SPHERE_MIN_TAN: f32 = 0.02;

fn lite_ltc_inverse(perceptual: f32, no_v: f32) -> mat3x3<f32> {
    let x = sqrt(1.0 - regia::utils::saturate(no_v)) * LTC_LAST;
    let y = regia::utils::saturate(perceptual) * LTC_LAST;
    let x0 = min(floor(x), LTC_LAST - 1.0);
    let y0 = min(floor(y), LTC_LAST - 1.0);
    let fx = x - x0;
    let fy = y - y0;
    let ix = i32(x0);
    let iy = i32(y0);
    let c00 = textureLoad(ltc_mat, vec2<i32>(ix, iy), 0);
    let c10 = textureLoad(ltc_mat, vec2<i32>(ix + 1, iy), 0);
    let c01 = textureLoad(ltc_mat, vec2<i32>(ix, iy + 1), 0);
    let c11 = textureLoad(ltc_mat, vec2<i32>(ix + 1, iy + 1), 0);
    let e = mix(mix(c00, c10, fx), mix(c01, c11, fx), fy);
    return mat3x3<f32>(vec3<f32>(e.x, 0.0, e.z), vec3<f32>(0.0, 1.0, 0.0), vec3<f32>(e.y, 0.0, e.w));
}

// A marked sphere (`LightSourceLtc`) through the LTC tables, per unit radiance: the lite form of
// `lab_forward.wgsl` `sphere_ltc_light`. Diffuse is the clamped-cosine form factor; specular is the
// GGX form factor. The caller multiplies by I / (π r²).
fn lite_sphere_ltc(
    to_c: vec3<f32>,
    radius: f32,
    n: vec3<f32>,
    v_dir: vec3<f32>,
    no_v: f32,
    diffuse_color: vec3<f32>,
    f0: vec3<f32>,
    perceptual: f32,
    dfg: vec4<f32>,
    diffuse_rgb: vec3<f32>,
    specular_rgb: vec3<f32>,
) -> vec3<f32> {
    let t_raw = v_dir - n * dot(n, v_dir);
    var t1 = safe_unit(t_raw);
    if (dot(t_raw, t_raw) < 1e-10) {
        t1 = safe_unit(select(cross(n, vec3<f32>(0.0, 1.0, 0.0)), cross(n, vec3<f32>(1.0, 0.0, 0.0)), abs(n.y) > 0.9));
    }
    let t2 = cross(n, t1);
    let local = transpose(mat3x3<f32>(t1, t2, n)) * to_c;
    let identity = mat3x3<f32>(vec3<f32>(1.0, 0.0, 0.0), vec3<f32>(0.0, 1.0, 0.0), vec3<f32>(0.0, 0.0, 1.0));
    let ff_d = ltc_sphere(identity, local, radius);
    let ff_s = ltc_sphere(lite_ltc_inverse(perceptual, no_v), local, radius);
    let spec_mag = clamp(f0 * dfg.x + vec3<f32>(dfg.y), vec3<f32>(0.0), vec3<f32>(1.0));
    let multi = material.response.y > 0.5;
    let ms = select(vec3<f32>(1.0), regia::pbr::lighting::energy_compensation(f0, dfg.z, dfg.w), multi);
#ifdef BRDF_ENERGY_COMPENSATED
    // `diffuse_color` already carries 1 − E_s (ADR-2632), so the diffuse takes no second weight.
    let diffuse = diffuse_color * ff_d;
#else
    let diffuse = diffuse_color * (vec3<f32>(1.0) - spec_mag) * ff_d;
#endif
    let specular = spec_mag * ms * ff_s;
    if (all(diffuse_rgb == specular_rgb)) {
        return (diffuse + specular) * diffuse_rgb;
    }
    return diffuse * diffuse_rgb + specular * specular_rgb;
}

// A small marked sphere: diffuse at the centre (`l_center`), specular at the representative point
// (`l_spec`), with `spec_gain` on the specular lobe only (`sphere_light_gain`, which already
// carries that point's cosine over the centre's). The caller multiplies by the centre's n·l.
// Only a marked sphere under `LTC_SPHERE_MIN_TAN` calls it.
fn lite_brdf_sphere_point(n: vec3<f32>, v: vec3<f32>, l_spec: vec3<f32>, l_center: vec3<f32>, diffuse_color: vec3<f32>, f0: vec3<f32>, perceptual: f32, dfg: vec4<f32>, diffuse_rgb: vec3<f32>, specular_rgb: vec3<f32>, spec_gain: f32) -> vec3<f32> {
    let h = normalize(l_spec + v);
    let hc = normalize(l_center + v);
    let nv = max(dot(n, v), 1e-5);
    let nl_spec = max(dot(n, l_spec), 1e-5);
    let f = regia::pbr::lighting::f_schlick(max(dot(l_spec, h), 0.0), f0);
    let f_center = regia::pbr::lighting::f_schlick(max(dot(l_center, hc), 0.0), f0);
    let rough = perceptual * perceptual;
    let spec = f * regia::pbr::lighting::d_ggx(max(dot(n, h), 0.0), rough)
        * regia::pbr::lighting::v_smith_ggx_correlated(nv, nl_spec, rough);
    let multi = material.response.y > 0.5;
#ifdef BRDF_ENERGY_COMPENSATED
    let diffuse_weight = vec3<f32>(1.0);
#else
    let es = clamp(f0 * dfg.x + vec3<f32>(dfg.y), vec3<f32>(0.0), vec3<f32>(1.0));
    let diffuse_weight = select(vec3<f32>(1.0) - f_center, vec3<f32>(1.0) - es, multi);
#endif
    let compensation = select(vec3<f32>(1.0), regia::pbr::lighting::energy_compensation(f0, dfg.z, dfg.w), multi);
    let diffuse_lobe = diffuse_color * diffuse_weight / regia::pbr::lighting::PI;
    let specular_lobe = spec * compensation * spec_gain;
    if (all(diffuse_rgb == specular_rgb)) { return (diffuse_lobe + specular_lobe) * diffuse_rgb; }
    return diffuse_lobe * diffuse_rgb + specular_lobe * specular_rgb;
}

// The clustered light loop, stopped at `MAX_LIGHTS`. Fitted emitters (kind 4) never reach a Mobile
// frame (`emissive_lights` is 0 there) and are skipped if a host turned them on.
fn local_lights(world: vec3<f32>, n: vec3<f32>, v: vec3<f32>, pix: vec2<f32>, view_z: f32, diffuse_color: vec3<f32>, f0: vec3<f32>, perceptual: f32, dfg: vec4<f32>) -> vec3<f32> {
    let uv = pix / max(frame.screen.xy, vec2<f32>(1.0));
    let cx = min(u32(uv.x * 16.0), 15u);
    let cy = min(u32(uv.y * 9.0), 8u);
    let cz = regia::clustering::depth_to_slice(max(view_z, frame.params.x), frame.params.x, frame.params.y);
    let cid = regia::clustering::cluster_index(cx, cy, cz);
    let count = min(counts[cid], MAX_LIGHTS);
    let base_i = cid * u32(frame.screen.w);
    var sum = vec3<f32>(0.0);
    for (var i = 0u; i < count; i = i + 1u) {
        let li = indices[base_i + i];
        let kind = u32(lights[li].position_kind.w + 0.5);
        if (kind > 3u) {
            continue;
        }
        let lp = lights[li].position_kind.xyz;
        let to_light = lp - world;
        let dist = length(to_light);
        var att = regia::pbr::lighting::authored_distance_attenuation(dist, lights[li].direction_radius.w, lights[li].cone_shadow.w, lights[li].polynomial);
        if (att <= 0.0) {
            continue;
        }
        let ldir = to_light / max(dist, 1e-4);
        if (kind == 2u) {
            var cone_weight = regia::pbr::lighting::spot_attenuation(ldir, lights[li].direction_radius.xyz, lights[li].cone_shadow.x, lights[li].cone_shadow.y);
            if ((cone_weight > 0.0) & (lights[li].specular_cone.w != 1.0)) { cone_weight = pow(cone_weight, lights[li].specular_cone.w); }
            att *= cone_weight;
        }
        // An IES profile (ADR-2592, ADR-3247): a fractional kind names its atlas band, `direction_radius.xyz` is
        // the nadir. Whole kinds (every light without one) skip it, so those frames do not move.
        if (att > 0.0 && fract(lights[li].position_kind.w) > 0.0) {
            att *= regia::pbr::lighting::light_profile_relative(emitter_probes, regia::pbr::lighting::light_profile_code(lights[li].position_kind.w), lights[li].direction_radius.xyz, -ldir);
        }
        if (att <= 0.0) {
            continue;
        }
        // A sphere through the LTC tables (`LightSourceLtc`, ADR-2592): a negative `cone_shadow.w` is
        // the radius with its sign flipped. The falloff is the tracer's physical one, not the punctual
        // 1 m knee. Under `LTC_SPHERE_MIN_TAN` the 12-gon is f32 noise, so the representative point
        // shades it with that same falloff. A custom polynomial (`polynomial.w > 0`) keeps the punctual
        // path below, as the desktop forward does.
        if (lights[li].cone_shadow.w < 0.0 && lights[li].polynomial.w <= 0.0) {
            let sphere_r = -lights[li].cone_shadow.w;
            let unsoftened = att * (dist * dist + max(1.0, sphere_r * sphere_r));
            var sphere_shadow = 1.0;
#ifdef FORWARD_LITE_HIGH
            let sphere_tile_f = lights[li].cone_shadow.z;
            if (sphere_tile_f >= 0.0) {
                var sphere_tile = u32(sphere_tile_f + 0.5);
                if (kind == 1u) {
                    sphere_tile = sphere_tile + cube_face(world - lp);
                }
                sphere_shadow = atlas_visibility(sphere_tile, world, n, ldir);
                if (sphere_shadow <= 0.0) {
                    continue;
                }
            }
#endif
            let no_v = max(dot(n, v), 1e-5);
            // Wide enough for the 12-gon: the whole sphere below the horizon contributes nothing.
            // A smaller sphere keeps the punctual gate (centre n·l) on the representative point.
            if (sphere_r >= LTC_SPHERE_MIN_TAN * dist) {
                if (dot(n, to_light) <= -sphere_r) {
                    continue;
                }
                let scale = lights[li].color_intensity.w * unsoftened * sphere_shadow
                    / (regia::pbr::lighting::PI * sphere_r * sphere_r);
                sum += lite_sphere_ltc(to_light, sphere_r, n, v, no_v, diffuse_color, f0, perceptual, dfg, lights[li].color_intensity.rgb, lights[li].specular_cone.rgb) * scale;
                continue;
            }
            let nol_c = dot(n, ldir);
            if (nol_c <= 0.0) {
                continue;
            }
            let rough = max(perceptual * perceptual, regia::pbr::lighting::MIN_ALPHA);
            let refl = reflect(-v, n);
            let l_spec = regia::pbr::lighting::sphere_light_dir(to_light, refl, sphere_r, rough);
            let nol_s = max(dot(n, l_spec), 0.0);
            let h = normalize(l_spec + v);
            let hc = normalize(ldir + v);
            let spec_cos = nol_s / max(nol_c, 1e-4);
            let gain = regia::pbr::lighting::sphere_light_gain(rough, sphere_r, to_light, refl, max(dot(n, h), 0.0), max(dot(n, hc), 0.0), spec_cos);
            let phys = unsoftened / max(dist * dist, 1e-8);
            sum += lite_brdf_sphere_point(n, v, l_spec, ldir, diffuse_color, f0, perceptual, dfg, lights[li].color_intensity.rgb, lights[li].specular_cone.rgb, gain)
                * (lights[li].color_intensity.w * phys * sphere_shadow * nol_c);
            continue;
        }
        let nol = dot(n, ldir);
        if (att <= 0.0 || nol <= 0.0) {
            continue;
        }
#ifdef FORWARD_LITE_HIGH
        let tile_f = lights[li].cone_shadow.z;
        if (tile_f >= 0.0) {
            var tile_index = u32(tile_f + 0.5);
            if (kind == 1u) {
                tile_index = tile_index + cube_face(world - lp);
            }
            att *= atlas_visibility(tile_index, world, n, ldir);
            if (att <= 0.0) {
                continue;
            }
        }
#endif
        sum += lite_brdf_colored(n, v, ldir, diffuse_color, f0, perceptual, dfg, lights[li].color_intensity.rgb, lights[li].specular_cone.rgb)
            * (lights[li].color_intensity.w * att * nol);
    }
    return sum;
}

#ifdef LITE_SURFACE_WEATHER
// `lab_forward.wgsl`'s `precip_exposure`, less the atlas bookkeeping: 1 under open sky, 0 under
// cover. Only the High tier binds the atlas; the Low tier has no occlusion view (spec 99 § 5.7)
// and counts every point outside the frame's interior volumes as open.
fn lite_precip_exposure(world: vec3<f32>, n_geo: vec3<f32>) -> f32 {
#ifdef FORWARD_LITE_HIGH
    let index = i32(frame.weather2.y);
    if (index >= 0) {
        let tile = shadow_tiles[u32(index)];
        let offset = world + n_geo * tile.bias.x * 1.5;
        let local = regia::shadows::shadow_uv_from_clip(tile.view_proj * vec4<f32>(offset, 1.0));
        if (local.x >= 0.0 && local.y >= 0.0 && local.x <= 1.0 && local.y <= 1.0) {
            let tile_min = tile.uv.zw;
            let tile_max = tile.uv.zw + tile.uv.xy;
            let uv = local.xy * tile.uv.xy + tile.uv.zw;
            let texel = 1.0 / max(frame.extra.y, 1.0);
            let slope = regia::shadows::receiver_plane_slope(tile.view_proj, n_geo) * texel / tile.uv.x;
            let compare_z = min(local.z - abs(slope.x) - abs(slope.y) - 0.02 * tile.bias.y, 1.0);
            return regia::shadows::shadow_pcf_rect(shadow_atlas, shadow_samp, uv, compare_z, texel, tile_min, tile_max, 1);
        }
    }
#endif
    if (in_interior_volume(world)) {
        return 0.0;
    }
    return 1.0;
}

// `lab_forward.wgsl`'s `weather_response`: porosity, wet, snow, puddles from `alpha.w`'s bits.
fn lite_weather_response(roughness: f32, metallic: f32) -> vec4<f32> {
    let bits = u32(material.alpha.w + 0.5);
    let wet = 1.0 - f32((bits >> 2u) & 15u) / 15.0;
    let snow = 1.0 - f32((bits >> 6u) & 15u) / 15.0;
    let puddles = f32((bits >> 10u) & 1u);
    let stored = (bits >> 11u) & 255u;
    var porosity = regia::forward::surface_weather::weather_porosity(roughness, metallic);
    if (stored > 0u) {
        porosity = f32(stored - 1u) / 254.0;
    }
    return vec4<f32>(porosity, wet, snow, puddles);
}

// `lab_forward.wgsl`'s `weather_inscatter`: the fog's color in the fog's mode.
fn lite_weather_inscatter(view_dir: vec3<f32>) -> vec3<f32> {
#ifdef FORWARD_TRIM
    // Adreno (ADR-3145): the fog colour without the aerial haze.
    return frame.fog_color.rgb / max(frame.post_exposure.y, 1e-8);
#else
    if (frame.fog_color.a > 0.5) {
        let tint = frame.fog_color.rgb / max(regia::utils::luminance(frame.fog_color.rgb), 1e-3);
        return regia::aerial::haze_inscatter(
            view_dir,
            -normalize(dir_light.direction),
            dir_light.color * dir_light.illuminance,
            frame.post_exposure.z,
        ) * tint;
    }
    return frame.fog_color.rgb / max(frame.post_exposure.y, 1e-8);
#endif
}
#endif

// A blue → cyan → green → yellow → red ramp over t in [0, 1]: `lab_forward.wgsl`'s
// Exact IEC 61966-2-1 linear-to-sRGB transfer for direct-LDR matcap output (ADR-15975).
fn lite_matcap_linear_to_srgb(c: vec3<f32>) -> vec3<f32> {
    let clamped = clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
    let lo = clamped * 12.92;
    let hi = 1.055 * pow(max(clamped, vec3<f32>(1e-10)), vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055);
    return clamp(select(hi, lo, clamped <= vec3<f32>(0.0031308)), vec3<f32>(0.0), vec3<f32>(1.0));
}

// Material-capture shading on the lite forward path (Sloan et al. 2001, ADR-15975).
fn lite_matcap_display_color(world_n: vec3<f32>) -> vec3<f32> {
    let view_n = normalize((frame.view * vec4<f32>(world_n, 0.0)).xyz);
    let uv = clamp(
        vec2<f32>(view_n.x * 0.5 + 0.5, -view_n.y * 0.5 + 0.5),
        vec2<f32>(0.0),
        vec2<f32>(1.0),
    );
    let sample_lin = textureSampleLevel(irradiance_tex, ibl_samp, uv, 0.0).rgb;
#ifdef skip_srgb_encode
    return sample_lin;
#else
    return lite_matcap_linear_to_srgb(sample_lin);
#endif
}

// `debug_view_heat` (ADR-7211).
fn lite_view_heat(t_in: f32) -> vec3<f32> {
    let t = clamp(t_in, 0.0, 1.0);
    let r = clamp(1.5 - abs(4.0 * t - 3.0), 0.0, 1.0);
    let g = clamp(1.5 - abs(4.0 * t - 2.0), 0.0, 1.0);
    let b = clamp(1.5 - abs(4.0 * t - 1.0), 0.0, 1.0);
    return max(vec3<f32>(r, g, b), vec3<f32>(0.05, 0.05, 0.2));
}

// The display-referred colour of debug view `code` (`lights_views::shading_view_code`): the lab
// shader's `debug_view_color` on the lite frame's inputs (ADR-7254). Light complexity counts the
// froxel's whole list (the lite loop stops at `MAX_LIGHTS`); shadow cascades colours the cascades
// the frame planned.
fn lite_debug_view_color(
    code: u32,
    world: vec3<f32>,
    pix: vec2<f32>,
    view_z: f32,
    base: vec3<f32>,
    n: vec3<f32>,
    perceptual: f32,
    metallic: f32,
    // Not `occlusion`: naga_oil reads a bare identifier named like an imported module as that
    // module, and the lightmap variant imports `regia::forward::occlusion` (integ-post05b, ADR-7310).
    material_ao: f32,
    emissive_display: vec3<f32>,
    uv_footprint: f32,
    tex_size: f32,
) -> vec3<f32> {
    var out = base;
    switch code {
        case 1u: { out = base + emissive_display; }
        case 2u: { out = normalize(n) * 0.5 + vec3<f32>(0.5); }
        case 3u: { out = base; }
        case 4u: { out = vec3<f32>(perceptual); }
        case 5u: { out = vec3<f32>(metallic); }
        case 6u: { out = vec3<f32>(material_ao); }
        case 7u: {
            let uv = pix / max(frame.screen.xy, vec2<f32>(1.0));
            let cx = min(u32(uv.x * 16.0), 15u);
            let cy = min(u32(uv.y * 9.0), 8u);
            let cz = regia::clustering::depth_to_slice(max(view_z, frame.params.x), frame.params.x, frame.params.y);
            out = lite_view_heat(f32(counts[regia::clustering::cluster_index(cx, cy, cz)]) / 16.0);
        }
        case 8u: {
            out = vec3<f32>(0.3);
            if (frame.extra.x > 0.5) {
                let count = clamp(u32(csm.count.x + 0.5), 1u, 4u);
                var cascade = 0u;
                for (var i = 0u; i + 1u < count; i = i + 1u) {
                    if (view_z > csm.cascades[i].split_distance) {
                        cascade = i + 1u;
                    }
                }
                if (view_z <= csm.cascades[count - 1u].split_distance) {
                    switch cascade {
                        case 0u: { out = vec3<f32>(0.9, 0.2, 0.2); }
                        case 1u: { out = vec3<f32>(0.2, 0.85, 0.25); }
                        case 2u: { out = vec3<f32>(0.25, 0.4, 0.95); }
                        default: { out = vec3<f32>(0.95, 0.85, 0.2); }
                    }
                }
            }
        }
        case 9u: {
            let now = frame.unjittered_view_proj * vec4<f32>(world, 1.0);
            let prev = frame.prev_view_proj * vec4<f32>(world, 1.0);
            let mv = now.xy / max(abs(now.w), 1e-6) - prev.xy / max(abs(prev.w), 1e-6);
            out = vec3<f32>(clamp(vec2<f32>(0.5) + mv * 4.0, vec2<f32>(0.0), vec2<f32>(1.0)), 0.25);
        }
        case 10u: {
            let lod = log2(max(uv_footprint * tex_size, 1e-6));
            out = lite_view_heat(clamp(lod, 0.0, 10.0) / 10.0);
        }
#ifdef LITE_SHADOW_VIEWS
        case 11u, 12u, 13u, 14u, 15u: {
            out = lite_shadow_view_color(code, world, pix, view_z, n);
        }
#endif
        default: {}
    }
    return out;
}


// A render override's emissive, display-referred: divided by the exposure the frame applies (in
// the post stack or in `lite_output`), so it reads the same in any scene.
fn lite_override_glow(overrides: vec2<u32>) -> vec3<f32> {
    let glow = override_emissive(overrides);
    if any(glow > vec3<f32>(0.0)) {
        let exposure = select(frame.post_exposure.y, frame.post_exposure.x, frame.post_exposure.x > 0.0);
        return glow / max(exposure, 1e-8);
    }
    return vec3<f32>(0.0);
}

// What the view's media do to `scene_color` at `world_position`: aerial perspective or the fog,
// then the rain's extinction. A material with its fog off (`alpha.z` bit 4, ADR-10908) keeps it.
fn lite_media(scene_color_in: vec3<f32>, world_position: vec3<f32>) -> vec3<f32> {
    var scene_color = scene_color_in;
    if ((u32(material.alpha.z + 0.5) & MATERIAL_NO_FOG) != 0u) {
        return scene_color;
    }
    let extinction_only = u32(material.alpha.x + 0.5) == 4u;
    if (extinction_only) {
        let dist = length(world_position - frame.camera_pos.xyz);
        if (regia::fog::fog_is_underwater(frame.fog_params)) {
            scene_color *= regia::fog::underwater_transmittance(dist, frame.fog_params);
        } else {
            var transmittance = 1.0 - regia::fog::fog_factor(dist, world_position.y, frame.fog_params);
            if (frame.fog_color.a > 0.5 && frame.fog_params.w > 0.5) {
                // `fog_transmittance` honors the linear band (ADR-11644).
                transmittance = regia::aerial::fog_transmittance(frame.camera_pos.xyz, world_position, frame.fog_params);
            }
            scene_color *= transmittance;
        }
    } else if (frame.fog_color.a > 0.5) {
        let fog_tint = frame.fog_color.rgb / max(regia::utils::luminance(frame.fog_color.rgb), 1e-3);
        scene_color = regia::aerial::apply_aerial(
            scene_color,
            world_position,
            frame.camera_pos.xyz,
            frame.fog_params,
            fog_tint,
            -normalize(dir_light.direction),
            dir_light.color * dir_light.illuminance,
            frame.post_exposure.z,
        );
    } else {
        let exposure = max(frame.post_exposure.y, 1e-8);
        scene_color = regia::fog::apply_fog(
            scene_color,
            world_position,
            frame.camera_pos.xyz,
            frame.fog_params,
            vec4<f32>(frame.fog_color.rgb / exposure, frame.fog_color.a),
        );
    }
#ifdef LITE_SURFACE_WEATHER
    // The falling rain or snow's own constant extinction (spec 99 § 3.2), with the fog's color.
    if (frame.weather2.w > 0.0) {
        scene_color = regia::forward::surface_weather::weather_extinction(
            scene_color,
            length(world_position - frame.camera_pos.xyz),
            frame.weather2.w,
            select(lite_weather_inscatter(normalize(world_position - frame.camera_pos.xyz)), vec3<f32>(0.0), extinction_only),
        );
    }
#endif
    return scene_color;
}

// Lit callers. fog_color.a < 0 is authored fog the outdoor composite applies, so this
// skips aerial and flat fog. Weather extinction still runs. UnlitFog calls lite_media.
fn lite_lit_color(scene_color_in: vec3<f32>, world_position: vec3<f32>) -> vec3<f32> {
    if (frame.fog_color.a >= 0.0) {
        return lite_media(scene_color_in, world_position);
    }
    var scene_color = scene_color_in;
    let media_on = (u32(material.alpha.z + 0.5) & MATERIAL_NO_FOG) == 0u;
    if (!media_on) {
        return scene_color;
    }
#ifdef LITE_SURFACE_WEATHER
    if (frame.weather2.w > 0.0) {
        let extinction_only = u32(material.alpha.x + 0.5) == 4u;
        scene_color = regia::forward::surface_weather::weather_extinction(
            scene_color,
            length(world_position - frame.camera_pos.xyz),
            frame.weather2.w,
            select(lite_weather_inscatter(normalize(world_position - frame.camera_pos.xyz)), vec3<f32>(0.0), extinction_only),
        );
    }
#endif
    return scene_color;
}

// `UnlitFog` (render override bit `OVERRIDE_UNLIT_FOG`, ADR-14510): the unlit color `base` (linear,
// shown as is, like an unlit surface) seen through the view's media. The media act linearly on the
// radiance behind them, `m(c) = c * t + s`, so applying them to black gives the in-scatter `s` and to
// unit radiance gives `t + s`. Deep in the media (`t` 0) a lit surface shows the in-scatter's own
// color `s / (1 - t)`: a display-referred frame shows it through the default display transform
// (as `lite_output` shows a lit surface), linear HDR sends it pre-exposed to the post stack. `base`
// mixes towards that by `1 - t`, so the far end matches a lit surface's, and a solid clear of the
// fog's color, exactly.
fn unlit_fog_color(base: vec3<f32>, world_position: vec3<f32>) -> vec3<f32> {
    let scatter = lite_media(vec3<f32>(0.0), world_position);
    let keep = clamp(regia::utils::luminance(lite_media(vec3<f32>(1.0), world_position) - scatter), 0.0, 1.0);
    if (keep >= 1.0) {
        return base;
    }
    let veil = regia::utils::finite_or_zero(max(scatter, vec3<f32>(0.0)) / (1.0 - keep));
    var far = veil * frame.post_exposure.x;
    if (frame.post_exposure.x <= 0.0) {
        let exposed = clamp(veil * frame.post_exposure.y, vec3<f32>(0.0), vec3<f32>(1.0e4));
        far = regia::utils::decode_srgb(regia::utils::default_display_transform(exposed));
    }
    return mix(base, far, 1.0 - keep);
}

// The colour target's value for `scene_color`: pre-exposed radiance for the post stack (alpha is
// the lab shader's roughness for the SSR composite; no Mobile frame reads it), or the exposed,
// tonemapped display colour.
fn lite_output(scene_color: vec3<f32>, perceptual: f32) -> vec4<f32> {
    if (frame.post_exposure.x > 0.0) {
        let finite = regia::utils::finite_or_zero(scene_color);
        return vec4<f32>(min(max(finite, vec3<f32>(0.0)) * frame.post_exposure.x, vec3<f32>(6.0e4)), perceptual);
    }
    let exposed = clamp(scene_color * frame.post_exposure.y, vec3<f32>(0.0), vec3<f32>(1.0e4));
    var color = regia::utils::default_display_transform(exposed);
#ifdef skip_srgb_encode
    color = regia::utils::decode_srgb(color);
#endif
    return vec4<f32>(color, 1.0);
}

// BEGIN capsule visibility (ADR-11270). This block is identical in lab_forward.wgsl and
// forward_mobile.wgsl (test `capsule_visibility_wgsl_copies_match`); `capsule_occlusion.rs`
// `capsule_visibility` is its CPU mirror. Visibility (1 open) of the hemisphere around `n` at `p`
// under the capsules of every character whose reach holds `p`, as a product, scaled by strength.
fn capsule_visibility(p: vec3<f32>, n: vec3<f32>) -> f32 {
    let chars = u32(frame.capsule_head.y + 0.5);
    var vis = 1.0;
    for (var c = 0u; c < chars; c = c + 1u) {
        let s = frame.capsule_chars[2u * c];
        let off = p - s.xyz;
        if (dot(off, off) > s.w * s.w) {
            continue;
        }
        let range = frame.capsule_chars[2u * c + 1u];
        let first = u32(range.x + 0.5);
        let count = u32(range.y + 0.5);
        for (var k = 0u; k < count; k = k + 1u) {
            let a = frame.capsules[2u * (first + k)];
            let b = frame.capsules[2u * (first + k) + 1u];
            vis = vis * regia::forward::capsule_shading::capsule_occlusion(p, n, a.xyz, b.xyz, a.w);
        }
    }
    return 1.0 - frame.capsule_head.z * (1.0 - vis);
}
// END capsule visibility

#ifdef LITE_SHADOW_VIEWS
// Composed only for a frame that draws one of the shadow views 11-15 (ADR-12168): the Lit
// pipelines never contain this code, so a tile GPU's compiler never sees it on a lit frame.
// The cascade `sun_visibility` reads at camera depth `view_z` (x), and how far into the last
// cascade's fade-out the pixel is (y, 0 inside, 1 past its split). The lite tiers hand over at
// each split with no cross-fade.
fn lite_shadow_cascade(view_z: f32) -> vec2<f32> {
    let count = clamp(u32(csm.count.x + 0.5), 1u, 4u);
    var index = 0u;
    for (var i = 0u; i + 1u < count; i = i + 1u) {
        if (view_z > csm.cascades[i].split_distance) {
            index = i + 1u;
        }
    }
    var fade = 0.0;
    if (index + 1u == count) {
        let hi = csm.cascades[index].split_distance;
        fade = 1.0 - clamp((hi - view_z) / max(hi * 0.15, 1e-3), 0.0, 1.0);
    }
    return vec2<f32>(f32(index), fade);
}

fn lite_shadow_cascade_color(cascade: u32) -> vec3<f32> {
    switch cascade {
        case 0u: { return vec3<f32>(0.9, 0.2, 0.2); }
        case 1u: { return vec3<f32>(0.2, 0.85, 0.25); }
        case 2u: { return vec3<f32>(0.25, 0.4, 0.95); }
        default: { return vec3<f32>(0.95, 0.85, 0.2); }
    }
}

// One unfiltered depth texel of cascade `index`.
fn lite_cascade_load(index: u32, texel: vec2<i32>) -> f32 {
    switch index {
        case 0u: { return textureLoad(shadow_map_0, texel, 0); }
        case 1u: { return textureLoad(shadow_map_1, texel, 0); }
        case 2u: { return textureLoad(shadow_map_2, texel, 0); }
        default: { return textureLoad(shadow_map_3, texel, 0); }
    }
}

fn lite_cascade_dims(index: u32) -> vec2<u32> {
    switch index {
        case 0u: { return textureDimensions(shadow_map_0, 0); }
        case 1u: { return textureDimensions(shadow_map_1, 0); }
        case 2u: { return textureDimensions(shadow_map_2, 0); }
        default: { return textureDimensions(shadow_map_3, 0); }
    }
}

// The shadow debug views 11-15 (ADR-10977) on the lite tiers, with the lite sun model: cascade by
// camera depth, no cross-fade between cascades, the slope-scaled `SUN_DEPTH_BIAS_TEXELS` and the
// `SUN_NORMAL_OFFSET_TEXELS` offset of `cascade_visibility` (ADR-12168). 11 texels per pixel,
// 12 cascade seams, 13 bias check, 14 page grid, 15 tiled cascade depth. No screen-space
// derivatives and no extra compare taps: a lit frame never reaches this function.
fn lite_shadow_view_color(code: u32, world: vec3<f32>, pix: vec2<f32>, view_z: f32, n_in: vec3<f32>) -> vec3<f32> {
    if (frame.extra.x < 0.5) {
        return vec3<f32>(0.3);
    }
    let count = clamp(u32(csm.count.x + 0.5), 1u, 4u);
    if (code == 15u) {
        // The cascades' depth maps tiled 2 x 2 over the screen, near (black) to far (white).
        let uv = clamp(pix / max(frame.screen.xy, vec2<f32>(1.0)), vec2<f32>(0.0), vec2<f32>(0.9999));
        let tile = vec2<u32>(uv * 2.0);
        let c = tile.x + 2u * tile.y;
        if (c >= count) {
            return vec3<f32>(0.1, 0.0, 0.1);
        }
        let dims = vec2<f32>(lite_cascade_dims(c));
        let d = lite_cascade_load(c, vec2<i32>(fract(uv * 2.0) * dims));
        return vec3<f32>(pow(clamp(d, 0.0, 1.0), 4.0));
    }
    if (view_z > csm.cascades[count - 1u].split_distance) {
        return vec3<f32>(0.3);
    }
    let to_eye = frame.camera_pos.xyz - world;
    let v = to_eye / max(length(to_eye), 1e-6);
    let n = select(n_in, -n_in, dot(n_in, v) < 0.0);
    let ct = lite_shadow_cascade(view_z);
    let cascade = u32(ct.x + 0.5);
    let texel_world = max(csm.cascades[cascade].bias.x, 1e-6);
    let depth_scale = max(csm.cascades[cascade].bias.y, 1e-9);
    let l = -normalize(dir_light.direction);
    let no_l = dot(n, l);
    // World size of one screen pixel here: a centimetre along the camera's right axis, in pixels.
    let right = vec3<f32>(frame.view[0][0], frame.view[1][0], frame.view[2][0]);
    let c0 = frame.view_proj * vec4<f32>(world, 1.0);
    let c1 = frame.view_proj * vec4<f32>(world + right * 0.01, 1.0);
    let px = length((c1.xy / c1.w - c0.xy / c0.w) * 0.5 * frame.screen.xy);
    let pixel_m = 0.01 / max(px, 1e-9);
    var out = vec3<f32>(0.3);
    switch code {
        case 11u: {
            // Texels per pixel (ADR-11209's projected footprint), blue (<= 1/4: blocky) through
            // green (1) to red (>= 4: wasted); dark grey where the face looks away from the sun.
            let camera_back = vec3<f32>(frame.view[0][2], frame.view[1][2], frame.view[2][2]);
            let view_cos = clamp(abs(dot(v, camera_back)), 0.0, 1.0);
            let tpp = pixel_m * sqrt(max(no_l, 0.0) * view_cos / max(abs(dot(n, v)), 0.05)) / texel_world;
            out = lite_view_heat(log2(max(tpp, 1e-6)) * 0.25 + 0.5);
            if (no_l <= 0.0) {
                out = vec3<f32>(0.15);
            }
        }
        case 12u: {
            // The cascade colour, lighter over the last cascade's fade-out, magenta where the next
            // pixel along the steepest depth change reads another cascade: on the lite tiers every
            // handover is a hard seam.
            out = lite_shadow_cascade_color(cascade);
            if (ct.y > 0.0) {
                out = mix(out, vec3<f32>(1.0), 0.45);
            }
            let step_m = pixel_m / max(abs(dot(n, v)), 0.05);
            let next_z = view_z + step_m;
            let next = lite_shadow_cascade(next_z);
            if (u32(next.x + 0.5) != cascade && next_z <= csm.cascades[count - 1u].split_distance) {
                out = vec3<f32>(1.0, 0.0, 1.0);
            }
        }
        case 13u: {
            // Bias check over the receiver's own texel (one load): red = faces away from the sun
            // yet the biased compare passes (leak), cyan = an occluder closer than the bias (the
            // caster's contact lit: peter-panning), yellow = the bias does not cover half a texel
            // of the receiver's slope (acne). Grey by n . l elsewhere.
            let uvz = regia::shadows::shadow_uv_from_clip(csm.cascades[cascade].light_view_proj * vec4<f32>(world, 1.0));
            let inside = uvz.x >= 0.0 && uvz.y >= 0.0 && uvz.x <= 1.0 && uvz.y <= 1.0;
            let dims = vec2<f32>(lite_cascade_dims(cascade));
            let stored = lite_cascade_load(cascade, vec2<i32>(clamp(uvz.xy, vec2<f32>(0.0), vec2<f32>(0.9999)) * dims));
            let gap = uvz.z - stored;
            let nl = clamp(no_l, 0.0, 1.0);
            let sin_theta = sqrt(max(1.0 - nl * nl, 0.0));
            let tan_theta = min(sin_theta / max(nl, 0.05), SUN_MAX_TAN);
            let offset_m = SUN_NORMAL_OFFSET_TEXELS * texel_world * sin_theta;
            let constant_m = SUN_DEPTH_BIAS_TEXELS * (1.0 + tan_theta) * texel_world;
            let bias = (constant_m + offset_m * nl) * depth_scale;
            let slope_half = 0.5 * min(sin_theta / max(nl, 1e-3), SUN_MAX_TAN) * texel_world * depth_scale;
            out = vec3<f32>(0.25 + 0.5 * nl);
            if (!inside) {
                out = vec3<f32>(0.3);
            } else if (no_l <= 0.0 && gap <= bias) {
                out = vec3<f32>(1.0, 0.1, 0.1);
            } else if (no_l > 0.0 && gap > slope_half + texel_world * depth_scale && gap <= bias) {
                out = vec3<f32>(0.1, 0.9, 0.95);
            } else if (no_l > 0.0 && bias < slope_half) {
                out = vec3<f32>(0.95, 0.85, 0.1);
            }
        }
        default: {
            // 14: the cascade's page grid (`paged_shadow::SUN_PAGES_PER_AXIS` = 8 per axis) as a
            // checker in the cascade colour, page edges dark.
            let uvz = regia::shadows::shadow_uv_from_clip(csm.cascades[cascade].light_view_proj * vec4<f32>(world, 1.0));
            let page = clamp(uvz.xy, vec2<f32>(0.0), vec2<f32>(0.9999)) * 8.0;
            let cell = vec2<u32>(page);
            out = lite_shadow_cascade_color(cascade);
            if (((cell.x + cell.y) & 1u) == 1u) {
                out = out * 0.55;
            }
            let edge = min(fract(page), vec2<f32>(1.0) - fract(page)) * (texel_world * f32(lite_cascade_dims(cascade).x) / 8.0);
            if (min(edge.x, edge.y) < 0.6 * pixel_m) {
                out = vec3<f32>(0.05);
            }
        }
    }
    return out;
}
#endif

fn mobile_multi_tile_fallback(slot: u32) -> vec4<f32> {
    if (slot == 1u) {
        return vec4<f32>(0.5, 0.5, 1.0, 1.0);
    }
    return vec4<f32>(1.0, 1.0, 1.0, 1.0);
}

fn mobile_is_multi_tile(slot: u32) -> bool {
    let cols = material.uv_tile.x;
    let rows = material.uv_tile.y;
    let mask = u32(material.uv_tile.z + 0.5);
    return cols > 0.0 && rows > 0.0 && ((mask >> slot) & 1u) != 0u;
}

// Maps `uv` into a packed multi-tile atlas of `tex_size` texels (ADR-16593): the atlas UV in `xy`,
// and `z` 1 inside the grid, 0 outside. The caller samples, because an element of `texture_table`
// passed to a function stays a SPIR-V image parameter, which drivers fail to compile.
fn mobile_multi_tile_uv(tex_size: vec2<f32>, uv: vec2<f32>) -> vec3<f32> {
    let grid = max(material.uv_tile.xy, vec2<f32>(1.0));
    let tile = floor(uv);
    let in_bounds = tile.x >= 0.0 && tile.x < grid.x && tile.y >= 0.0 && tile.y < grid.y;
    let cell_px = max(tex_size / grid, vec2<f32>(1.0));
    let inset = vec2<f32>(0.5) / cell_px;
    let clamped_local = clamp(uv - tile, inset, vec2<f32>(1.0) - inset);
    let safe_tile = clamp(tile, vec2<f32>(0.0), grid - vec2<f32>(1.0));
    return vec3<f32>((safe_tile + clamped_local) / grid, select(0.0, 1.0, in_bounds));
}

#ifdef TEXTURE_TABLE
fn mobile_sample_slot(slot: u32, uv: vec2<f32>, uv_dx: vec2<f32>, uv_dy: vec2<f32>) -> vec4<f32> {
    if (mobile_is_multi_tile(slot)) {
        let grid = max(material.uv_tile.xy, vec2<f32>(1.0));
        let at = mobile_multi_tile_uv(vec2<f32>(textureDimensions(texture_table[table_index(slot)], 0)), uv);
        let sampled = textureSampleGrad(texture_table[table_index(slot)], tex_samp, at.xy, uv_dx / grid, uv_dy / grid);
        return select(mobile_multi_tile_fallback(slot), sampled, at.z > 0.5);
    }
    return table_sample(slot, uv);
}
#else
fn mobile_sample_slot_tex(t: texture_2d<f32>, slot: u32, uv: vec2<f32>, uv_dx: vec2<f32>, uv_dy: vec2<f32>) -> vec4<f32> {
    if (mobile_is_multi_tile(slot)) {
        let grid = max(material.uv_tile.xy, vec2<f32>(1.0));
        let at = mobile_multi_tile_uv(vec2<f32>(textureDimensions(t, 0)), uv);
        let sampled = textureSampleGrad(t, tex_samp, at.xy, uv_dx / grid, uv_dy / grid);
        return select(mobile_multi_tile_fallback(slot), sampled, at.z > 0.5);
    }
    return textureSample(t, tex_samp, uv);
}
#endif

@fragment
fn fs_main(in: VertexOutput, @builtin(front_facing) front_facing: bool) -> @location(0) vec4<f32> {
    // Every implicit derivative (the material samples) comes before the `discard` (ADR-265).
    let uv_dx = dpdx(in.uv);
    let uv_dy = dpdy(in.uv);
#ifdef TEXTURE_TABLE
    let alb = mobile_sample_slot(0u, in.uv, uv_dx, uv_dy);
    let orm = mobile_sample_slot(2u, in.uv, uv_dx, uv_dy);
#else
    let alb = mobile_sample_slot_tex(albedo_tex, 0u, in.uv, uv_dx, uv_dy);
    let orm = mobile_sample_slot_tex(occlusion_tex, 2u, in.uv, uv_dx, uv_dy);
#endif
    var emissive = vec3<f32>(0.0);
    if (material.emissive.w > 0.0) {
#ifdef TEXTURE_TABLE
        let e = mobile_sample_slot(3u, in.uv, uv_dx, uv_dy).rgb;
#else
        let e = mobile_sample_slot_tex(emissive_tex, 3u, in.uv, uv_dx, uv_dy).rgb;
#endif
        emissive = material.emissive.rgb * material.emissive.w * e;
    }
    var n = normalize(in.world_normal);
    if !front_facing {
        n = -n;
    }
#ifdef LITE_SURFACE_WEATHER
    let n_geo = n;
#endif
    let normal_scale = material.factors.z;
    if (normal_scale > 0.0) {
#ifdef TEXTURE_TABLE
        let ts = decode_normal_sample(mobile_sample_slot(1u, in.uv, uv_dx, uv_dy));
#else
        let ts = decode_normal_sample(mobile_sample_slot_tex(normal_tex, 1u, in.uv, uv_dx, uv_dy));
#endif
        let t_front = normalize(in.world_tangent.xyz);
        let b = cross(n, t_front) * in.world_tangent.w;
        let t = select(-t_front, t_front, front_facing);
        n = normalize(mat3x3<f32>(t, b, n) * vec3<f32>(ts.x * normal_scale, ts.y * normal_scale, ts.z));
    }
    // The mip-level debug view's UV footprint (ADR-7254), before the `discard` like every other
    // derivative; behind the frame uniform's view code, so a lit frame pays nothing for it.
    var view_uv_footprint = 0.0;
    if (u32(frame.view_mode.x + 0.5) == 10u) {
        view_uv_footprint = max(length(dpdx(in.uv)), length(dpdy(in.uv)));
    }
    let tint = override_tint(in.overrides);
    var base = alb.rgb * material.base_color.rgb * in.color.rgb * tint.rgb;
    // Same rank-one map as lab_forward.wgsl. This shader has no hair_on(); hair_b.w > 0.5 is hair.
    if (material.hair_c.w > 0.5 && material.hair_b.w <= 0.5) {
        let season_w = dot(material.hair_e.xyz, base);
        base = material.hair_d.w * max(base + material.hair_d.xyz * season_w, vec3<f32>(0.0));
    }
    // Per-vertex occlusion (`alpha.w` bit 1, ADR-1512): the vertex alpha is a factor on the
    // indirect light, not an opacity.
    let alpha_flags = u32(material.alpha.w + 0.5);
    let vertex_ao_on = (alpha_flags & 2u) != 0u;
    let vertex_ao = select(1.0, clamp(in.color.a, 0.0, 1.0), vertex_ao_on);
#ifdef ALPHA_TEST
    let alpha = alb.a * material.base_color.a * select(in.color.a, 1.0, vertex_ao_on);
    if ((u32(material.alpha.x + 0.5) == 1u && alpha < material.alpha.y) || lod_dither_rejects(in.lod_dither, in.clip_position.xy)) {
        discard;
    }
#endif
    // Material-capture viewport mode (code 16, ADR-15975): shade directly from view-space normal
    // (including normal maps) and bypass unlit, emission, weather, lighting, fog and tonemap.
    if (u32(frame.view_mode.x + 0.5) == 16u) {
        return vec4<f32>(lite_matcap_display_color(n), 1.0);
    }
    // Unlit (`alpha.z` bit 0, or a render override): display-referred, as the lab shader.
    if (((u32(material.alpha.z + 0.5) & 1u) != 0u) || (in.overrides.y & 3u) == 3u) {
        // `UnlitFog` fogs the unlit color (`lite_media` leaves a fog-off material as it is).
        var unlit_color = base;
        if ((in.overrides.y & OVERRIDE_UNLIT_FOG) != 0u) {
            unlit_color = unlit_fog_color(base, in.world_position);
        }
#ifdef skip_srgb_encode
        return vec4<f32>(unlit_color, 1.0);
#else
        return vec4<f32>(regia::utils::encode_srgb(unlit_color), 1.0);
#endif
    }

    // Emission only (ADR-10908): none of the light below is evaluated; the emission is fogged and
    // exposed like a lit surface's colour. Debug views continue to their shared override below.
    // The branch is uniform per draw.
    if ((u32(material.shading.x + 0.5) == MODEL_EMISSIVE) & (u32(frame.view_mode.x + 0.5) == 0u)) {
        return lite_output(lite_lit_color(emissive + lite_override_glow(in.overrides), in.world_position), 1.0);
    }
    // A packed ORM (`alpha.w` bit 0): G and B scale the glTF roughness and metallic factors.
    let mr_scale = select(vec2<f32>(1.0), orm.gb, (alpha_flags & 1u) != 0u);
    var metallic = regia::utils::saturate(material.factors.x * mr_scale.y);
    // The lab shader's `MIN_ALPHA` floor as a perceptual roughness: no firefly on a mirror.
    var perceptual = max(regia::utils::saturate(material.factors.y * mr_scale.x), 0.045);
#ifdef LITE_SURFACE_WEATHER
    // Surface weather (spec 99 § 6.5), the lab shader's rule after the surface and before
    // lighting. Still behind the lab's branch: an extinction-only frame skips it.
    // An object still wet from the water it was in (spec 99 § 18.6) runs it too, with the larger
    // of its own wetness and the weather's; a roof does not dry it, so the exposure is folded
    // into the weather's terms here.
    let object_wet = override_wetness(in.overrides);
    if (frame.weather.x + frame.weather.y + frame.weather.z > 0.0 || object_wet > 0.0) {
        var weather = frame.weather;
        var exposure = lite_precip_exposure(in.world_position, n_geo);
        if (object_wet > 0.0) {
            weather = vec4<f32>(max(weather.x * exposure, object_wet), weather.yz * exposure, weather.w);
            exposure = 1.0;
        }
        let weathered = regia::forward::surface_weather::weather_apply(
            regia::forward::surface_weather::WeatherSurface(base, perceptual, metallic, n),
            n_geo,
            n.y,
            in.world_position,
            weather,
            frame.weather2.x,
            lite_weather_response(perceptual, metallic),
            exposure,
            0.0,
        );
        base = weathered.albedo;
        perceptual = max(weathered.roughness, 0.045);
        metallic = weathered.metallic;
        n = weathered.normal;
    }
#endif
    // Capsule occlusion by characters (ADR-11270) on the indirect light: 1 exactly without
    // characters, so the frame is unchanged.
    var capsule_vis = 1.0;
    if (frame.capsule_head.y > 0.5) {
        capsule_vis = capsule_visibility(in.world_position, n);
        if (frame.capsule_head.w > 0.5) {
#ifdef skip_srgb_encode
            return vec4<f32>(vec3<f32>(capsule_vis), 1.0);
#else
            return vec4<f32>(regia::utils::encode_srgb(vec3<f32>(capsule_vis)), 1.0);
#endif
        }
    }
    let ao = mix(1.0, orm.r, regia::utils::saturate(material.factors.w)) * vertex_ao * capsule_vis;

    let v = normalize(frame.camera_pos.xyz - in.world_position);
    let no_v = clamp(dot(n, v), 1e-5, 1.0);
    let dfg = textureSampleLevel(brdf_lut, ibl_samp, vec2<f32>(no_v, perceptual), 0.0);
#ifdef BRDF_ENERGY_COMPENSATED
    // `BrdfEnergy::Compensated` (ADR-2632), the lite form. Image lights stay weighted by the view
    // leave, 1 − (F0·scale + bias) from the analytic split-sum fit. A direct light evaluates that
    // fit at both cosines and keeps the minimum, which equals the view leave when the cosines
    // match (ADR-15816). The floor, the flat ambient and an interior lightmap keep the whole diffuse.
    let f0 = mix(vec3<f32>(select(0.04, material.pom.w, material.pom.w > 0.0)), base, vec3<f32>(metallic));
    let lite_es = env_brdf_approx(perceptual, no_v);
    let diffuse_color = base * (1.0 - metallic)
        * (vec3<f32>(1.0) - clamp(f0 * lite_es.x + vec3<f32>(lite_es.y), vec3<f32>(0.0), vec3<f32>(1.0)));
#else
    let diffuse_color = base * (1.0 - metallic);
    let f0 = mix(vec3<f32>(select(0.04, material.pom.w, material.pom.w > 0.0)), base, vec3<f32>(metallic));
#endif

    let view_z = -(frame.view[0].z * in.world_position.x + frame.view[1].z * in.world_position.y
        + frame.view[2].z * in.world_position.z + frame.view[3].z);

    var lit = vec3<f32>(0.0);
    let l = -normalize(dir_light.direction);
    let no_l = dot(n, l);
    if (no_l > 0.0) {
#ifdef LIGHTMAP
        // A lightmap baked with `--direct-sun` already holds this diffuse term (ADR-2024).
        let sun_diffuse = select(diffuse_color, vec3<f32>(0.0), lightmap_holds_sun_diffuse(in.lightmap_scale_offset));
#else
        let sun_diffuse = diffuse_color;
#endif
        var sun = lite_brdf(n, v, l, sun_diffuse, f0, perceptual, dfg) * dir_light.color * (dir_light.illuminance * no_l);
        if (frame.extra.x > 0.5) {
            sun *= sun_visibility(in.world_position, n, no_l, view_z);
        }
        lit += sun;
    }
    // Planet-shine fill, unshadowed.
    if (frame.fill_dir.w > 0.5) {
        let lf = normalize(frame.fill_dir.xyz);
        lit += diffuse_color * frame.fill_color.rgb * (max(dot(n, lf), 0.0) * (1.0 / regia::pbr::lighting::PI));
    }
    // More directional lights (ADR-7211): the sun's BRDF, unshadowed. A Mobile High composition
    // with `LITE_EXTRA_DIR_SHADOW` reads each light's atlas cascades (ADR-12692); the shipped tiers
    // never compose it (`forward_lite::lite_extra_dir_shadows`).
    let extra_lights = min(u32(frame.view_mode.y + 0.5), 3u);
    for (var xi = 0u; xi < extra_lights; xi = xi + 1u) {
        let xl = -normalize(frame.extra_dir[2u * xi].xyz);
        let x_no_l = max(dot(n, xl), 0.0);
        if (x_no_l > 0.0) {
#ifdef LITE_EXTRA_DIR_SHADOW
            let x_vis = lite_extra_dir_shadow(frame.extra_dir[2u * xi + 1u].w, in.world_position, n, x_no_l, view_z);
            lit += lite_brdf(n, v, xl, diffuse_color, f0, perceptual, dfg) * frame.extra_dir[2u * xi + 1u].rgb * (x_no_l * x_vis);
#else
            lit += lite_brdf(n, v, xl, diffuse_color, f0, perceptual, dfg) * frame.extra_dir[2u * xi + 1u].rgb * x_no_l;
#endif
        }
    }
    // Ambient volumes (ADR-7211): a diffuse fill inside each box, fading over its blend distance.
    // The offset is turned into the box's own frame (`frame.ambient_rot`, ADR-7275), as the lab
    // shader's `ambient_volume_local`.
    let vol_count = min(u32(frame.view_mode.z + 0.5), 4u);
    for (var vi = 0u; vi < vol_count; vi = vi + 1u) {
        let vc = frame.ambient_box[3u * vi];
        let vq = frame.ambient_rot[vi];
        let vrel = in.world_position - vc.xyz;
        let vt = 2.0 * cross(vq.xyz, vrel);
        let vlocal = vrel + vq.w * vt + cross(vq.xyz, vt);
        let d = length(max(abs(vlocal) - frame.ambient_box[3u * vi + 1u].xyz, vec3<f32>(0.0)));
        var w = select(0.0, 1.0, d <= 0.0);
        if (d > 0.0 && vc.w > 0.0) {
            w = clamp(1.0 - d / vc.w, 0.0, 1.0);
        }
        lit += diffuse_color * frame.ambient_box[3u * vi + 2u].xyz * (w * ao * (1.0 / regia::pbr::lighting::PI));
    }
    lit += local_lights(in.world_position, n, v, in.clip_position.xy, view_z, diffuse_color, f0, perceptual, dfg);

    // Indirect: one irradiance and one prefilter fetch. An interior view (or its interior volumes)
    // takes the neutral floor, as the lab shader's no-probe path.
    let floor_diffuse = vec3<f32>(frame.post_exposure.w * (1.0 / regia::pbr::lighting::PI)) * frame.ambient_tint.rgb;
    let in_box = in_interior_volume(in.world_position);
#ifdef LIGHTMAP
    // A receiver: the baked irradiance replaces the diffuse term of all three branches below, and
    // holds the vertex occlusion already, so only the material's occlusion applies (as the lab
    // shader). The specular replaces the sky reflection while the receiver setting is on.
#ifdef FORWARD_LITE_LOW
    let lm_e = lightmap_atlas_sample(lightmap_atlas_uv(in.lightmap_uv, in.lightmap_scale_offset), lightmap_page(in.lightmap_scale_offset)).rgb * lightmap_params.scale.x;
    let baked = lm_e;
    // No direction lookup at Low: the specular reads the field as uniform (ADR-4762).
    let lm_direction = vec4<f32>(0.0);
#else
    let lm_texel = lightmap_sample(in.lightmap_uv, in.lightmap_scale_offset);
    let lm_e = lm_texel.e;
    let lm_direction = lm_texel.direction;
    let baked = lightmap_shade_directional(lm_e, lm_direction, n);
#endif
    // The capsule occluders the bake cannot hold (ADR-2656): one uniform read without capsules.
    let capsules = capsule_vis * regia::ddgi::ddgi_screen_occluder_visibility(in.clip_position.xy, in.world_position, frame.camera_pos.xyz);
    let lm_ao = mix(1.0, orm.r, regia::utils::saturate(material.factors.w));
    let lm_ab = dfg.rg;
    let lm_diffuse_weight = select(vec3<f32>(1.0), lightmap_diffuse_weight(f0, lm_ab), lightmap_specular_on(in.lightmap_scale_offset));
#ifdef BRDF_ENERGY_COMPENSATED
    // One partition for the baked diffuse (ADR-5622): with the baked specular on, `lm_diffuse_weight`
    // is it; with only the sky reflection beside it, `diffuse_color`'s; with no reflection, none.
    let lm_sky_reflects = !lightmap_specular_on(in.lightmap_scale_offset)
        && (!(frame.camera_pos.w > 0.5 && (frame.interior_center.w < 0.5 || in_box)) && frame.extra.z > 0.5);
    let lm_diffuse_color = select(base * (1.0 - metallic), diffuse_color, lm_sky_reflects);
#else
    let lm_diffuse_color = diffuse_color;
#endif
    // The multi-scatter share of the receiver's reflection (ADR-5945, the lab shader's rule): what
    // the single-scatter lobe loses comes back as a broad lobe lit by the same baked light, taken
    // out of the diffuse share first. Zero unless the baked specular is on and the material asks
    // for multi-scatter, which an authored material does by default: without it a rough metal
    // receiver kept as little as half of the baked light the lab shader gives it.
    var lm_multi_scatter = vec3<f32>(0.0);
    if (lightmap_specular_on(in.lightmap_scale_offset) && material.response.y > 0.5) {
        lm_multi_scatter = clamp(regia::pbr::lighting::multi_scatter_ems(f0, lm_ab), vec3<f32>(0.0), lm_diffuse_weight);
        lit += lightmap_diffuse(lm_multi_scatter, baked) * capsules * lm_ao;
    }
    // The baked diffuse takes the multi-bounce form of the material's occlusion (ADR-5945, the lab
    // shader's `ao_diffuse`): a bright surface loses less baked light in a cavity than its
    // occlusion map says. Only where the map occludes, so a material without one draws the same
    // frame. The reflection keeps the occlusion as it is: the lab shader's specular-occlusion
    // forms differ from it only on a smooth receiver.
    var lm_ao_diffuse = vec3<f32>(lm_ao);
    if (lm_ao < 1.0) {
        lm_ao_diffuse = regia::forward::occlusion::multi_bounce_ao(lm_ao, base * (1.0 - metallic) + f0 * metallic);
    }
    lit += lightmap_diffuse(lm_diffuse_color, baked) * capsules * lm_ao_diffuse * (lm_diffuse_weight - lm_multi_scatter);
    if (lightmap_specular_on(in.lightmap_scale_offset)) {
        // The receiver's indirect specular from the same baked light (ADR-4762, the lab shader's
        // rule): it replaces the sky's reflection, with the material's occlusion only.
        let lm_r = reflect(-v, n);
        let lm_lobe = lightmap_spec_lobe(n, lm_r, perceptual * perceptual);
        let lm_weight = vec3<f32>(1.0) - lm_diffuse_weight;
        lit += lightmap_lobe_radiance(lm_e, lm_direction, lm_lobe) * lm_weight * lm_ao;
    } else if (!(frame.camera_pos.w > 0.5 && (frame.interior_center.w < 0.5 || in_box)) && frame.extra.z > 0.5) {
        let pref = textureSampleLevel(prefilter_tex, ibl_samp, fast_equirect_uv(yaw_rotate(reflect(-v, n), frame.env_yaw.x, frame.env_yaw.y)), perceptual * frame.extra.w).rgb * frame.post_exposure.z;
        let ab = env_brdf_approx(perceptual, no_v);
        lit += pref * (f0 * ab.x + vec3<f32>(ab.y)) * ao;
    }
#else
    if (frame.camera_pos.w > 0.5 && (frame.interior_center.w < 0.5 || in_box)) {
#ifdef BRDF_ENERGY_COMPENSATED
        // No reflection beside the floor: its diffuse keeps the whole base (ADR-2632).
        lit += base * (1.0 - metallic) * floor_diffuse * ao;
#else
        lit += diffuse_color * floor_diffuse * ao;
#endif
    } else if (frame.extra.z > 0.5) {
        let ibl_scale = frame.post_exposure.z;
        let sky = textureSampleLevel(irradiance_tex, ibl_samp, fast_equirect_uv(yaw_rotate(n, frame.env_yaw.x, frame.env_yaw.y)), 0.0).rgb * ibl_scale;
        let r = reflect(-v, n);
        let pref = textureSampleLevel(prefilter_tex, ibl_samp, fast_equirect_uv(yaw_rotate(r, frame.env_yaw.x, frame.env_yaw.y)), perceptual * frame.extra.w).rgb * ibl_scale;
        let ab = env_brdf_approx(perceptual, no_v);
        lit += (diffuse_color * sky + pref * (f0 * ab.x + vec3<f32>(ab.y))) * ao;
    } else {
#ifdef BRDF_ENERGY_COMPENSATED
        // Flat ambient: no reflection beside it, so the whole base (ADR-2632).
        lit += base * (1.0 - metallic) * mix(vec3<f32>(1.0), regia::utils::sky_color(n), frame.ambient_tint.w) * frame.ambient_tint.rgb * (frame.post_exposure.w * (1.0 / regia::pbr::lighting::PI) * ao);
#else
        lit += diffuse_color * mix(vec3<f32>(1.0), regia::utils::sky_color(n), frame.ambient_tint.w) * frame.ambient_tint.rgb * (frame.post_exposure.w * (1.0 / regia::pbr::lighting::PI) * ao);
#endif
    }
#endif

    var scene_color = lite_lit_color(lit + emissive + lite_override_glow(in.overrides), in.world_position);
    // Debug view modes (ADR-7254): the lab shader's display-referred colour over the exposure the
    // frame applies, so it reads the same in any scene. Lit frames (code 0) skip it.
    let view_code = u32(frame.view_mode.x + 0.5);
    if (view_code != 0u) {
        let view_exposure = max(select(frame.post_exposure.y, frame.post_exposure.x, frame.post_exposure.x > 0.0), 1e-8);
#ifdef TEXTURE_TABLE
        let view_tex_size = f32(max(textureDimensions(texture_table[table_index(0u)]).x, 1u));
#else
        let view_tex_size = f32(max(textureDimensions(albedo_tex).x, 1u));
#endif
        scene_color = lite_debug_view_color(view_code, in.world_position, in.clip_position.xy, view_z, base, n, perceptual, metallic, ao, emissive * view_exposure, view_uv_footprint, view_tex_size) / view_exposure;
    }

    return lite_output(scene_color, perceptual);
}
