// SPDX-License-Identifier: MPL-2.0
// Ray-traced reflections, part 1: the traced pass and its composite (ADR-10115).
//
// `trace_reflections`: one mirror ray per output texel (half resolution by default) from the
// surface the depth buffer holds, for surfaces whose perceptual roughness (the forward pass's HDR
// alpha) is below the cutoff, traced with a hardware ray query against the frame's top-level
// acceleration structure. A hit is shaded with the hit instance's material (base colour and
// emissive, no texture) under the sun (with a shadow ray) and the ambient term; there is no
// recursive reflection. A miss returns the flat sky radiance of the ambient term. The output
// holds the radiance premultiplied by the texel's weight (alpha), 0 where nothing was traced.
//
// `composite_reflections`: one thread per full-resolution pixel; the reflection texture is
// sampled bilinearly, un-premultiplied and blended over the lit HDR image by its weight.
//
// Sources (public): the Vulkan specification's `VK_KHR_ray_query` and SPIR-V `SPV_KHR_ray_query`
// chapters, the WGSL ray-query extension notes (`enable wgpu_ray_query`); the mirror direction
// `r = d - 2 (d . n) n` (Pharr, Jakob and Humphreys, "Physically Based Rendering", 4th ed., § 9.2);
// the Lambertian hit `rho / pi * E` (ibid. § 9.1). The normal from depth differences and the
// half float roughness code are the engine's own (`ssr.wgsl`, `sssr_common.wgsl`).
// Composed after `enable wgpu_ray_query;` and `rt_hit_attributes.wgsl` (`RT_REFLECTIONS_WGSL`).

struct RtParams {
    world_from_clip: mat4x4<f32>,
    // xyz = eye, w = the HDR target's pre-exposure
    eye: vec4<f32>,
    // xyz = unit vector toward the sun, w = sun illuminance (lux, 0 = no sun)
    to_sun: vec4<f32>,
    // rgb = sun colour, w = ambient illuminance (lux)
    sun_color: vec4<f32>,
    // roughness cutoff, ray offset (m), ray offset per metre of eye distance, ray length (m)
    tune: vec4<f32>,
    // full width, full height, output width, output height
    size: vec4<u32>,
    // material records, output step in full pixels (1 or 2), frame seed, unused
    counts: vec4<u32>,
    // rgb = linear multiplier on the ambient illuminance (`FrameRenderer::set_ambient_tint`)
    ambient_tint: vec4<f32>,
}

struct HitMaterial {
    base_color: vec4<f32>,
    // rgb = colour, w = intensity
    emissive: vec4<f32>,
}

@group(0) @binding(0) var<uniform> rp: RtParams;
@group(0) @binding(1) var rt_depth: texture_depth_2d;
@group(0) @binding(2) var rt_color: texture_2d<f32>;
@group(0) @binding(3) var rt_tlas: acceleration_structure;
@group(0) @binding(4) var<storage, read> rt_materials: array<HitMaterial>;
@group(0) @binding(5) var rt_out: texture_storage_2d<rgba16float, write>;
// Global hit-attribute buffers (`rt_hit_attributes.wgsl`, ADR-16043, ADR-16679).
@group(0) @binding(25) var<storage, read> rt_hit_records: array<RtHitRecord>;
@group(0) @binding(26) var<storage, read> rt_hit_indices: array<u32>;
@group(0) @binding(27) var<storage, read> rt_hit_vertices: array<f32>;
// The composite's own bindings (binding 0 is shared).
@group(0) @binding(6) var rt_reflection: texture_2d<f32>;
@group(0) @binding(7) var rt_sampler: sampler;
@group(0) @binding(8) var rt_composited: texture_storage_2d<rgba16float, write>;

const RT_PI: f32 = 3.141592653589793;
// Instance mask of opaque casters (`hwrt::casters::OPAQUE_INSTANCE_MASK`).
const RT_OPAQUE_MASK: u32 = 0x01u;
// Blend strength of a fully weighted texel: the screen-space reflections' own (`ssr.wgsl`).
const RT_BLEND: f32 = 0.72;

// Perceptual roughness from the forward pass's HDR alpha: 0..1 directly, or the negative half
// float code of `forward_util.wgsl` `ssr_pack` (decoded as `sssr_common.wgsl` `decode_alpha`).
// A code without specular weight, or one that does not decode, reads as fully rough.
fn rt_roughness(a: f32) -> f32 {
    if a >= 0.0 {
        return clamp(a, 0.0, 1.0);
    }
    let fe = frexp(-a);
    let e = fe.exp + 14;
    if e < 1 || e > 16 {
        return 1.0;
    }
    let mantissa = u32(round((fe.fract * 2.0 - 1.0) * 1024.0));
    let code = (u32(e - 1) << 10u) | (mantissa & 1023u);
    let weight = (code >> 5u) & 31u;
    if weight == 0u {
        return 1.0;
    }
    return f32(code & 31u) / 31.0;
}

fn rt_world(p: vec2<i32>) -> vec3<f32> {
    let dims = vec2<f32>(f32(rp.size.x), f32(rp.size.y));
    let uv = (vec2<f32>(p) + vec2<f32>(0.5)) / dims;
    let raw = textureLoad(rt_depth, p, 0);
    let clip = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, raw, 1.0);
    let world = rp.world_from_clip * clip;
    return world.xyz / select(world.w, 1e-6, abs(world.w) < 1e-6);
}

// The surface normal from the depth buffer: on each axis the neighbour with the smaller depth
// step, so a silhouette next to the pixel does not bend it. Faces the eye.
fn rt_normal(p: vec2<i32>, world: vec3<f32>) -> vec3<f32> {
    let hi = vec2<i32>(i32(rp.size.x) - 1, i32(rp.size.y) - 1);
    let d0 = textureLoad(rt_depth, p, 0);
    let px = clamp(p + vec2<i32>(1, 0), vec2<i32>(0), hi);
    let mx = clamp(p - vec2<i32>(1, 0), vec2<i32>(0), hi);
    let py = clamp(p + vec2<i32>(0, 1), vec2<i32>(0), hi);
    let my = clamp(p - vec2<i32>(0, 1), vec2<i32>(0), hi);
    let use_px = abs(textureLoad(rt_depth, px, 0) - d0) <= abs(textureLoad(rt_depth, mx, 0) - d0);
    let use_py = abs(textureLoad(rt_depth, py, 0) - d0) <= abs(textureLoad(rt_depth, my, 0) - d0);
    let dx = select(world - rt_world(mx), rt_world(px) - world, use_px);
    let dy = select(world - rt_world(my), rt_world(py) - world, use_py);
    var n = cross(dx, dy);
    let len = length(n);
    if len < 1e-12 {
        return vec3<f32>(0.0);
    }
    n = n / len;
    if dot(n, rp.eye.xyz - world) < 0.0 {
        n = -n;
    }
    return n;
}

fn rt_material(custom_data: u32) -> HitMaterial {
    // The instance's custom data is its draw's material record + 1 (ADR-3349); 0 and anything
    // past the table take the default grey.
    if custom_data == 0u || custom_data > rp.counts.x {
        return HitMaterial(vec4<f32>(0.8, 0.8, 0.8, 1.0), vec4<f32>(0.0));
    }
    return rt_materials[custom_data - 1u];
}

// Radiance of the flat sky the ambient term stands for: a uniform sky of irradiance E has
// radiance E / pi.
fn rt_sky() -> vec3<f32> {
    return rp.ambient_tint.rgb * (rp.sun_color.w / RT_PI);
}

// Whether the sun is blocked from `o` (opaque casters only).
fn rt_sun_blocked(o: vec3<f32>) -> bool {
    var rq: ray_query;
    let flags = RAY_FLAG_TERMINATE_ON_FIRST_HIT | RAY_FLAG_FORCE_OPAQUE;
    rayQueryInitialize(&rq, rt_tlas, RayDesc(flags, RT_OPAQUE_MASK, 0.0, rp.tune.w, o, rp.to_sun.xyz));
    while rayQueryProceed(&rq) {}
    return rayQueryGetCommittedIntersection(&rq).kind != RAY_QUERY_INTERSECTION_NONE;
}

// The reflected radiance along `dir` from `origin`.
fn rt_trace(origin: vec3<f32>, dir: vec3<f32>) -> vec3<f32> {
    var rq: ray_query;
    rayQueryInitialize(&rq, rt_tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE, RT_OPAQUE_MASK, 0.0, rp.tune.w, origin, dir));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    if hit.kind == RAY_QUERY_INTERSECTION_NONE {
        return rt_sky();
    }
    let attrs = rt_fetch_hit_attributes(
        hit.instance_custom_data,
        hit.primitive_index,
        hit.barycentrics,
        hit.object_to_world,
        hit.world_to_object,
        dir,
    );
    let material = rt_material(attrs.material_index);
    let point = origin + dir * hit.t;
    let n = attrs.shading_normal;
    let geo_n = attrs.geo_normal;
    var irradiance = rp.ambient_tint.rgb * rp.sun_color.w;
    let nol = dot(n, rp.to_sun.xyz);
    if rp.to_sun.w > 0.0 && nol > 0.0 {
        let offset = rp.tune.y + rp.tune.z * distance(point, rp.eye.xyz);
        if !rt_sun_blocked(point + geo_n * offset) {
            irradiance += rp.sun_color.rgb * (rp.to_sun.w * nol);
        }
    }
    let radiance = material.base_color.rgb / RT_PI * irradiance + material.emissive.rgb * material.emissive.w;
    return max(radiance, vec3<f32>(0.0));
}

// The composite's weight over perceptual roughness: 1 below half the cutoff, 0 at and above it,
// a smoothstep between (its slope is zero at the cutoff, so the blend against the forward pass's
// probe/SSR result leaves no seam there; ADR-10185).
fn rt_fade(rough: f32, cutoff: f32) -> f32 {
    return 1.0 - smoothstep(0.5 * cutoff, cutoff, rough);
}

// Two uniform numbers in [0, 1) per texel and frame: the PCG hash (Jarzynski and Olano, "Hash
// Functions for GPU Rendering", JCGT 9(3), 2020) of the texel and the frame seed.
fn rt_pcg(v: u32) -> u32 {
    let state = v * 747796405u + 2891336453u;
    let word = ((state >> ((state >> 28u) + 4u)) ^ state) * 277803737u;
    return (word >> 22u) ^ word;
}

fn rt_seed(p: vec2<i32>, frame: u32) -> vec2<f32> {
    let a = rt_pcg(u32(p.x) ^ rt_pcg(u32(p.y) ^ rt_pcg(frame)));
    let b = rt_pcg(a);
    return vec2<f32>(f32(a >> 8u), f32(b >> 8u)) / 16777216.0;
}

// The reflected direction for view direction `view` (eye to surface) off a surface of normal `n`
// and perceptual roughness `rough`: a GGX microfacet normal sampled from the distribution of
// visible normals (Heitz, "Sampling the GGX Distribution of Visible Normals", JCGT 7(4), 2018),
// alpha = rough^2. A near mirror, or a sample below the surface, takes the mirror direction.
fn rt_sample_direction(view: vec3<f32>, n: vec3<f32>, rough: f32, u: vec2<f32>) -> vec3<f32> {
    let mirror = normalize(view - 2.0 * dot(view, n) * n);
    let alpha = rough * rough;
    if alpha < 1e-4 {
        return mirror;
    }
    // Tangent frame around n (Duff et al., "Building an Orthonormal Basis, Revisited", JCGT 6(1)).
    let sgn = select(-1.0, 1.0, n.z >= 0.0);
    let a = -1.0 / (sgn + n.z);
    let b = n.x * n.y * a;
    let t = vec3<f32>(1.0 + sgn * n.x * n.x * a, sgn * b, -sgn * n.x);
    let bt = vec3<f32>(b, sgn + n.y * n.y * a, -n.y);
    let wo = -view;
    let ve = vec3<f32>(dot(wo, t), dot(wo, bt), dot(wo, n));
    // Stretch, sample the hemisphere's projected disk, unstretch.
    let vh = normalize(vec3<f32>(alpha * ve.x, alpha * ve.y, max(ve.z, 1e-4)));
    let lensq = vh.x * vh.x + vh.y * vh.y;
    let t1 = select(vec3<f32>(1.0, 0.0, 0.0), vec3<f32>(-vh.y, vh.x, 0.0) / sqrt(max(lensq, 1e-12)), lensq > 0.0);
    let t2 = cross(vh, t1);
    let r = sqrt(u.x);
    let phi = 2.0 * RT_PI * u.y;
    let p1 = r * cos(phi);
    let s = 0.5 * (1.0 + vh.z);
    let p2 = (1.0 - s) * sqrt(max(1.0 - p1 * p1, 0.0)) + s * (r * sin(phi));
    let nh = p1 * t1 + p2 * t2 + sqrt(max(0.0, 1.0 - p1 * p1 - p2 * p2)) * vh;
    let hm = normalize(vec3<f32>(alpha * nh.x, alpha * nh.y, max(nh.z, 1e-6)));
    let h = hm.x * t + hm.y * bt + hm.z * n;
    let dir = view - 2.0 * dot(view, h) * h;
    if dot(dir, n) <= 1e-3 {
        return mirror;
    }
    return normalize(dir);
}

@compute @workgroup_size(8, 8)
fn trace_reflections(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= rp.size.z || gid.y >= rp.size.w {
        return;
    }
    let out_p = vec2<i32>(gid.xy);
    let stride = i32(max(rp.counts.y, 1u));
    let p = min(out_p * stride, vec2<i32>(i32(rp.size.x) - 1, i32(rp.size.y) - 1));
    let depth = textureLoad(rt_depth, p, 0);
    let rough = rt_roughness(textureLoad(rt_color, p, 0).a);
    let cutoff = rp.tune.x;
    if depth >= 1.0 || rough >= cutoff {
        textureStore(rt_out, out_p, vec4<f32>(0.0));
        return;
    }
    let world = rt_world(p);
    let n = rt_normal(p, world);
    if dot(n, n) < 0.5 {
        textureStore(rt_out, out_p, vec4<f32>(0.0));
        return;
    }
    let view = normalize(world - rp.eye.xyz);
    let dir = rt_sample_direction(view, n, rough, rt_seed(out_p, rp.counts.z));
    let offset = rp.tune.y + rp.tune.z * distance(world, rp.eye.xyz);
    let radiance = rt_trace(world + n * offset, dir) * rp.eye.w;
    // Full weight below half the cutoff, fading to none at it with zero slope (ADR-10185).
    let weight = rt_fade(rough, cutoff);
    let stored = clamp(radiance * weight, vec3<f32>(0.0), vec3<f32>(65504.0));
    textureStore(rt_out, out_p, vec4<f32>(stored, weight));
}

@compute @workgroup_size(8, 8)
fn composite_reflections(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= rp.size.x || gid.y >= rp.size.y {
        return;
    }
    let p = vec2<i32>(gid.xy);
    let base = textureLoad(rt_color, p, 0);
    let uv = (vec2<f32>(p) + vec2<f32>(0.5)) / vec2<f32>(f32(rp.size.x), f32(rp.size.y));
    let r = textureSampleLevel(rt_reflection, rt_sampler, uv, 0.0);
    if r.a <= 1e-4 {
        textureStore(rt_composited, p, base);
        return;
    }
    let reflected = r.rgb / r.a;
    textureStore(rt_composited, p, vec4<f32>(mix(base.rgb, reflected, RT_BLEND * r.a), base.a));
}

// ---------------------------------------------------------------------------------------------
// Ray-traced reflections, part 2: denoise and composite (ADR-10185).
//
// `temporal_reflections` (output resolution): reprojects each traced texel into the previous
// frame with the previous unjittered view-projection (the matrix the TAA velocity pass reads),
// takes the history bilinearly from the taps whose stored eye distance matches the reprojected
// point's (a disocclusion fails the test and starts over), clamps it to the current frame's 3x3
// neighborhood (mean +- 2 sigma) so a moving reflected object does not ghost, and blends at
// 1 / history length, with a maximum history length that grows with roughness (a mirror keeps
// none: its ray is deterministic). It keeps the first two luminance moments for the variance.
// (Schied et al., "Spatiotemporal Variance-Guided Filtering", HPG 2017, § 4.1-4.2; the
// neighborhood clamp: Karis, "High Quality Temporal Supersampling", SIGGRAPH 2014 Advances.)
//
// `atrous_reflections` (output resolution, three iterations at steps 1, 2, 4): the edge-avoiding
// a-trous wavelet filter (Dammertz et al., "Edge-Avoiding A-Trous Wavelet Transform for fast
// Global Illumination Filtering", HPG 2010) with the variance-guided luminance weight, the
// normal and depth weights and the variance propagation of SVGF § 4.3-4.4. Roughness-aware: the
// non-center taps are scaled by the center's roughness over the cutoff (a mirror is not blurred)
// and by the roughness similarity of the tap.
//
// `upsample_composite` (full resolution): joint bilateral upsampling (Kopf et al., "Joint
// Bilateral Upsampling", SIGGRAPH 2007) of the premultiplied result from the four nearest
// output texels, weighted by eye-distance and roughness similarity, then the blend over the lit
// HDR image with the full-resolution pixel's own roughness fade (`rt_fade`).

struct DenoiseParams {
    world_from_clip: mat4x4<f32>,
    prev_clip_from_world: mat4x4<f32>,
    // xyz = eye, w = history pre-exposure ratio (this frame's over the history's)
    eye: vec4<f32>,
    // xyz = the history's eye, w = 1 when a history exists
    prev_eye: vec4<f32>,
    // roughness cutoff, relative depth tolerance, clamp sigmas, unused
    tune: vec4<f32>,
    // full width, full height, output width, output height
    size: vec4<u32>,
    // output step in full pixels, a-trous step, unused, unused
    step: vec4<u32>,
}

@group(0) @binding(10) var<uniform> dp: DenoiseParams;
@group(0) @binding(11) var dn_depth: texture_depth_2d;
@group(0) @binding(12) var dn_color: texture_2d<f32>;
@group(0) @binding(13) var dn_raw: texture_2d<f32>;
@group(0) @binding(14) var dn_hist_color: texture_2d<f32>;
@group(0) @binding(15) var dn_hist_meta: texture_2d<f32>;
@group(0) @binding(16) var dn_out_color: texture_storage_2d<rgba16float, write>;
@group(0) @binding(17) var dn_out_meta: texture_storage_2d<rgba32float, write>;
@group(0) @binding(18) var dn_out_guide: texture_storage_2d<rgba16float, write>;
@group(0) @binding(19) var dn_out_var: texture_storage_2d<r32float, write>;
@group(0) @binding(20) var dn_in_color: texture_2d<f32>;
@group(0) @binding(21) var dn_in_var: texture_2d<f32>;
@group(0) @binding(22) var dn_guide: texture_2d<f32>;
@group(0) @binding(23) var dn_meta: texture_2d<f32>;
@group(0) @binding(24) var dn_composited: texture_storage_2d<rgba16float, write>;

// Longest history (frames) of a surface at or above a quarter of full roughness.
const DN_MAX_HISTORY: f32 = 32.0;

fn dn_luma(c: vec3<f32>) -> f32 {
    return dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
}

fn dn_full_pixel(out_p: vec2<i32>) -> vec2<i32> {
    let stride = i32(max(dp.step.x, 1u));
    return min(out_p * stride, vec2<i32>(i32(dp.size.x) - 1, i32(dp.size.y) - 1));
}

fn dn_world(p: vec2<i32>) -> vec3<f32> {
    let dims = vec2<f32>(f32(dp.size.x), f32(dp.size.y));
    let uv = (vec2<f32>(p) + vec2<f32>(0.5)) / dims;
    let raw = textureLoad(dn_depth, p, 0);
    let clip = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, raw, 1.0);
    let world = dp.world_from_clip * clip;
    return world.xyz / select(world.w, 1e-6, abs(world.w) < 1e-6);
}

// As `rt_normal`, on the denoiser's bindings.
fn dn_normal(p: vec2<i32>, world: vec3<f32>) -> vec3<f32> {
    let hi = vec2<i32>(i32(dp.size.x) - 1, i32(dp.size.y) - 1);
    let d0 = textureLoad(dn_depth, p, 0);
    let px = clamp(p + vec2<i32>(1, 0), vec2<i32>(0), hi);
    let mx = clamp(p - vec2<i32>(1, 0), vec2<i32>(0), hi);
    let py = clamp(p + vec2<i32>(0, 1), vec2<i32>(0), hi);
    let my = clamp(p - vec2<i32>(0, 1), vec2<i32>(0), hi);
    let use_px = abs(textureLoad(dn_depth, px, 0) - d0) <= abs(textureLoad(dn_depth, mx, 0) - d0);
    let use_py = abs(textureLoad(dn_depth, py, 0) - d0) <= abs(textureLoad(dn_depth, my, 0) - d0);
    let dx = select(world - dn_world(mx), dn_world(px) - world, use_px);
    let dy = select(world - dn_world(my), dn_world(py) - world, use_py);
    var n = cross(dx, dy);
    let len = length(n);
    if len < 1e-12 {
        return vec3<f32>(0.0);
    }
    n = n / len;
    if dot(n, dp.eye.xyz - world) < 0.0 {
        n = -n;
    }
    return n;
}

// Longest history for a surface of this roughness: 1 (none) for a mirror, DN_MAX_HISTORY from a
// quarter of full roughness up.
fn dn_max_history(rough: f32) -> f32 {
    return mix(1.0, DN_MAX_HISTORY, clamp(rough / 0.25, 0.0, 1.0));
}

@compute @workgroup_size(8, 8)
fn temporal_reflections(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= dp.size.z || gid.y >= dp.size.w {
        return;
    }
    let out_p = vec2<i32>(gid.xy);
    let p = dn_full_pixel(out_p);
    let cur = textureLoad(dn_raw, out_p, 0);
    let depth = textureLoad(dn_depth, p, 0);
    if depth >= 1.0 || cur.a <= 0.0 {
        textureStore(dn_out_color, out_p, vec4<f32>(0.0));
        textureStore(dn_out_meta, out_p, vec4<f32>(0.0));
        textureStore(dn_out_guide, out_p, vec4<f32>(0.0, 0.0, 0.0, 1.0));
        textureStore(dn_out_var, out_p, vec4<f32>(0.0));
        return;
    }
    let world = dn_world(p);
    let n = dn_normal(p, world);
    let rough = rt_roughness(textureLoad(dn_color, p, 0).a);
    let dist = distance(world, dp.eye.xyz);

    // The current frame's 3x3 neighborhood of traced texels (premultiplied), and its luminance
    // variance for a young history.
    let hi = vec2<i32>(i32(dp.size.z) - 1, i32(dp.size.w) - 1);
    var m1 = vec4<f32>(0.0);
    var m2 = vec4<f32>(0.0);
    var l1 = 0.0;
    var l2 = 0.0;
    var count = 0.0;
    for (var dy = -1; dy <= 1; dy++) {
        for (var dx = -1; dx <= 1; dx++) {
            let q = clamp(out_p + vec2<i32>(dx, dy), vec2<i32>(0), hi);
            let c = textureLoad(dn_raw, q, 0);
            if c.a > 0.0 {
                m1 += c;
                m2 += c * c;
                let l = dn_luma(c.rgb);
                l1 += l;
                l2 += l * l;
                count += 1.0;
            }
        }
    }
    let mean = m1 / max(count, 1.0);
    let sigma = sqrt(max(m2 / max(count, 1.0) - mean * mean, vec4<f32>(0.0)));
    let spatial_var = max(l2 / max(count, 1.0) - (l1 / max(count, 1.0)) * (l1 / max(count, 1.0)), 0.0);

    // Reprojection into the history.
    var hist = vec4<f32>(0.0);
    var hist_meta = vec4<f32>(0.0);
    var hist_w = 0.0;
    let prev_clip = dp.prev_clip_from_world * vec4<f32>(world, 1.0);
    if dp.prev_eye.w > 0.5 && prev_clip.w > 1e-6 {
        let ndc = prev_clip.xy / prev_clip.w;
        let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
        // History texel t holds the point of full pixel t * stride (its center at t * stride + 0.5).
        let stride = f32(max(dp.step.x, 1u));
        let q = (uv * vec2<f32>(f32(dp.size.x), f32(dp.size.y)) - vec2<f32>(0.5)) / stride;
        let q0 = vec2<i32>(floor(q));
        let f = q - floor(q);
        let expected = distance(world, dp.prev_eye.xyz);
        for (var t = 0; t < 4; t++) {
            let o = vec2<i32>(t & 1, t >> 1u);
            let tap = q0 + o;
            if tap.x < 0 || tap.y < 0 || tap.x > hi.x || tap.y > hi.y {
                continue;
            }
            let m = textureLoad(dn_hist_meta, tap, 0);
            // A tap holds history only if it was traced and saw a surface at the reprojected
            // point's distance: anything else is a disocclusion.
            if m.a < 0.5 || abs(m.r - expected) > dp.tune.y * expected {
                continue;
            }
            let bw = select(1.0 - f.x, f.x, o.x == 1) * select(1.0 - f.y, f.y, o.y == 1);
            hist += textureLoad(dn_hist_color, tap, 0) * bw;
            hist_meta += m * bw;
            hist_w += bw;
        }
    }
    var len = 1.0;
    var color = cur;
    var lum1 = dn_luma(cur.rgb);
    var lum2 = lum1 * lum1;
    if hist_w > 1e-3 {
        hist = hist / hist_w;
        hist_meta = hist_meta / hist_w;
        let ratio = dp.eye.w;
        hist = vec4<f32>(hist.rgb * ratio, hist.a);
        let k = dp.tune.z;
        hist = clamp(hist, mean - k * sigma, mean + k * sigma);
        len = min(floor(hist_meta.a + 0.5) + 1.0, dn_max_history(rough));
        let a = 1.0 / len;
        color = mix(hist, cur, a);
        lum1 = mix(hist_meta.g * ratio, lum1, a);
        lum2 = mix(hist_meta.b * ratio * ratio, lum2, a);
    }
    let variance = select(spatial_var, max(lum2 - lum1 * lum1, 0.0), len >= 4.0);
    textureStore(dn_out_color, out_p, max(color, vec4<f32>(0.0)));
    textureStore(dn_out_meta, out_p, vec4<f32>(dist, lum1, lum2, len));
    textureStore(dn_out_guide, out_p, vec4<f32>(n, rough));
    textureStore(dn_out_var, out_p, vec4<f32>(variance, 0.0, 0.0, 0.0));
}

// The B3 spline kernel (1/16, 1/4, 3/8, 1/4, 1/16) at offset `i` in -2..2. A function, not a
// local array: a laid-out Function variable fails VUID-StandaloneSpirv-None-10684.
fn dn_b3(i: i32) -> f32 {
    let a = abs(i);
    return select(select(0.0625, 0.25, a == 1), 0.375, a == 0);
}

@compute @workgroup_size(8, 8)
fn atrous_reflections(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= dp.size.z || gid.y >= dp.size.w {
        return;
    }
    let p = vec2<i32>(gid.xy);
    let c0 = textureLoad(dn_in_color, p, 0);
    let v0 = textureLoad(dn_in_var, p, 0).r;
    let g0 = textureLoad(dn_guide, p, 0);
    let z0 = textureLoad(dn_meta, p, 0).r;
    if c0.a <= 0.0 || z0 <= 0.0 {
        textureStore(dn_out_color, p, c0);
        textureStore(dn_out_var, p, vec4<f32>(v0, 0.0, 0.0, 0.0));
        return;
    }
    let cutoff = max(dp.tune.x, 1e-3);
    // Roughness-aware footprint: a mirror keeps its texel, a surface at the cutoff takes the
    // whole kernel.
    let spread = clamp(g0.a / cutoff, 0.0, 1.0);
    let l0 = dn_luma(c0.rgb);
    // SVGF's luminance weight: sigma_l = 4 times the variance's standard deviation.
    let lum_scale = 4.0 * sqrt(max(v0, 0.0)) + 1e-4;
    let step = i32(max(dp.step.y, 1u));
    let hi = vec2<i32>(i32(dp.size.z) - 1, i32(dp.size.w) - 1);
    let k0 = dn_b3(0);
    var sum = c0 * k0 * k0;
    var vsum = v0 * k0 * k0 * k0 * k0;
    var wsum = k0 * k0;
    for (var dy = -2; dy <= 2; dy++) {
        for (var dx = -2; dx <= 2; dx++) {
            if dx == 0 && dy == 0 {
                continue;
            }
            let q = p + vec2<i32>(dx, dy) * step;
            if q.x < 0 || q.y < 0 || q.x > hi.x || q.y > hi.y {
                continue;
            }
            let c = textureLoad(dn_in_color, q, 0);
            let z = textureLoad(dn_meta, q, 0).r;
            if c.a <= 0.0 || z <= 0.0 {
                continue;
            }
            let g = textureLoad(dn_guide, q, 0);
            let h = dn_b3(dx) * dn_b3(dy);
            let w_n = pow(max(dot(g0.xyz, g.xyz), 0.0), 128.0);
            let w_z = exp(-abs(z - z0) / (0.04 * z0 * f32(step) * length(vec2<f32>(f32(dx), f32(dy))) + 1e-4));
            let w_l = exp(-abs(dn_luma(c.rgb) - l0) / lum_scale);
            let w_r = exp(-abs(g.a - g0.a) / (0.1 * cutoff));
            let w = h * w_n * w_z * w_l * w_r * spread;
            sum += c * w;
            vsum += textureLoad(dn_in_var, q, 0).r * w * w;
            wsum += w;
        }
    }
    textureStore(dn_out_color, p, sum / wsum);
    textureStore(dn_out_var, p, vec4<f32>(vsum / (wsum * wsum), 0.0, 0.0, 0.0));
}

@compute @workgroup_size(8, 8)
fn upsample_composite(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= dp.size.x || gid.y >= dp.size.y {
        return;
    }
    let p = vec2<i32>(gid.xy);
    let base = textureLoad(dn_color, p, 0);
    let depth = textureLoad(dn_depth, p, 0);
    let cutoff = max(dp.tune.x, 1e-3);
    let rough = rt_roughness(base.a);
    let fade = rt_fade(rough, cutoff);
    if depth >= 1.0 || fade <= 0.0 {
        textureStore(dn_composited, p, base);
        return;
    }
    let dist = distance(dn_world(p), dp.eye.xyz);
    let stride = f32(max(dp.step.x, 1u));
    let hi = vec2<i32>(i32(dp.size.z) - 1, i32(dp.size.w) - 1);
    // Output texel t covers full pixel t * stride (the trace's top-left pixel of each block).
    let q = vec2<f32>(p) / stride;
    let q0 = vec2<i32>(floor(q));
    let f = q - floor(q);
    var acc = vec4<f32>(0.0);
    var wsum = 0.0;
    for (var t = 0; t < 4; t++) {
        let o = vec2<i32>(t & 1, t >> 1u);
        let tap = clamp(q0 + o, vec2<i32>(0), hi);
        let z = textureLoad(dn_meta, tap, 0).r;
        if z <= 0.0 {
            continue;
        }
        let g = textureLoad(dn_guide, tap, 0);
        let bw = select(1.0 - f.x, f.x, o.x == 1) * select(1.0 - f.y, f.y, o.y == 1) + 1e-3;
        let w = bw * exp(-abs(z - dist) / (0.05 * dist + 1e-4)) * exp(-abs(g.a - rough) / (0.1 * cutoff));
        acc += textureLoad(dn_in_color, tap, 0) * w;
        wsum += w;
    }
    if wsum <= 1e-6 || acc.a <= 1e-4 {
        textureStore(dn_composited, p, base);
        return;
    }
    let r = acc / wsum;
    let reflected = r.rgb / r.a;
    // The trace's weight carries the half-resolution roughness; the blend takes this pixel's own.
    textureStore(dn_composited, p, vec4<f32>(mix(base.rgb, reflected, RT_BLEND * fade), base.a));
}
