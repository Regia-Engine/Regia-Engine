// SPDX-License-Identifier: MIT
// Ported from Swash (https://github.com/Zicore/swash, commit 339d120, MIT),
// src/shaders/foam.wgsl and src/shaders/noise.wgsl.
// Copyright (c) 2026 Zicore.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// Runtime render shader for the shallow-water swash shore strip (ADR-16505, ADR-16528).
// Draws the swash run-up water sheet, bore roller, dual-phase drifting surf foam, and
// receded wet sand over the beach slope, matching `water_body.wgsl` optics and crossfading
// smoothly across all four strip margins so only one shoreline is visible and no strip edge
// appears from any viewing angle.

const PI: f32 = 3.14159265;
const WATER_IOR: f32 = 1.333;
const WATER_F0: f32 = 0.020373;
const SLOPE_RANGE: f32 = 1.0;
const SLOPE_SQ_RANGE: f32 = 0.5;

struct SwashDrawParams {
    view_proj: mat4x4<f32>,
    inv_view_proj: mat4x4<f32>,
    // xyz: eye world pos, w: sim_time
    eye: vec4<f32>,
    // xyz: unit vector toward sun, w: sun illuminance * out_scale
    sun_dir: vec4<f32>,
    // rgb: sun color, w: ambient (sky) illuminance * out_scale
    sun_color: vec4<f32>,
    // rgb: sky zenith radiance * out_scale, w: out_scale
    sky_zenith: vec4<f32>,
    // rgb: sky horizon radiance * out_scale, w: display mode (0 HDR, 1 linear display, 2 sRGB encoded)
    sky_horizon: vec4<f32>,
    // x: origin_x, y: origin_z, z: cell_size, w: drift_mix (weight B)
    strip: vec4<f32>,
    // x: nx, y: nz, z: mesh_step, w: sea_level
    grid: vec4<f32>,
    // x: cos_yaw, y: sin_yaw, z: half_cell_m, w: fade_in (0..1)
    orient: vec4<f32>,
    // x: m_neg_x, y: m_pos_x, z: m_neg_z, w: m_pos_z (effective fade margins in meters)
    margins: vec4<f32>,
    // rgb: water absorption (1/m), w: scattering (1/m)
    absorption: vec4<f32>,
    // rgb: scatter color, w: wet_darkening
    scatter: vec4<f32>,
    // x: normal_strength, y: ripple_scale, z: refraction, w: roughness
    surface: vec4<f32>,
    // x: screen width, y: screen height, z: 1/width, w: 1/height
    screen: vec4<f32>,
    // x: near, y: far, z: tan(fov_y / 2), w: composite (1 if scene_tex bound, 0 blend)
    depth_mode: vec4<f32>,
    // x: flow phase a, y: flow phase b, z: weight a, w: cycle seconds
    flow: vec4<f32>,
    // ripple scroll in tiles: layer a xy, layer b zw
    scroll: vec4<f32>,
    // x: glint strength, y: body foam multiplier, z: width of the owner's hand-over strip (m, 0 none),
    // w: distance from the edge of `owned` to the start of that strip (m)
    optics: vec4<f32>,
    // xy: minimum and zw: maximum of the world area that another surface owns (empty: none)
    owned: vec4<f32>,
}

@group(0) @binding(0) var<uniform> draw: SwashDrawParams;
@group(0) @binding(1) var surf_tex: texture_2d<f32>;
@group(0) @binding(2) var slope_tex: texture_2d<f32>;
@group(0) @binding(3) var foam_tex: texture_2d<f32>;
@group(0) @binding(4) var drift_tex: texture_2d<f32>;
@group(0) @binding(5) var wet_tex: texture_2d<f32>;
@group(0) @binding(6) var state_tex: texture_2d<f32>;

@group(1) @binding(0) var scene_tex: texture_2d<f32>;
@group(1) @binding(1) var depth_tex: texture_depth_2d;
@group(1) @binding(2) var ripple_tex: texture_2d<f32>;
@group(1) @binding(3) var ripple_samp: sampler;
@group(1) @binding(4) var clamp_samp: sampler;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
}

fn load_clamped_4(tex: texture_2d<f32>, i: i32, j: i32) -> vec4<f32> {
    let dim = vec2<i32>(textureDimensions(tex, 0));
    let c = clamp(vec2<i32>(i, j), vec2<i32>(0), dim - vec2<i32>(1));
    return textureLoad(tex, c, 0);
}

fn sample_bilerp_4(tex: texture_2d<f32>, uv: vec2<f32>) -> vec4<f32> {
    let dim = vec2<f32>(textureDimensions(tex, 0));
    let p = uv * dim - 0.5;
    let i0 = i32(floor(p.x));
    let j0 = i32(floor(p.y));
    let f = p - vec2<f32>(f32(i0), f32(j0));
    let t00 = load_clamped_4(tex, i0, j0);
    let t10 = load_clamped_4(tex, i0 + 1, j0);
    let t01 = load_clamped_4(tex, i0, j0 + 1);
    let t11 = load_clamped_4(tex, i0 + 1, j0 + 1);
    return mix(mix(t00, t10, f.x), mix(t01, t11, f.x), f.y);
}

fn swash_smootherstep(t: f32) -> f32 {
    let s = clamp(t, 0.0, 1.0);
    return clamp(s * s * s * (s * (s * 6.0 - 15.0) + 10.0), 0.0, 1.0);
}

// Mirrors `SwashConfig::edge_fade` and `water_body.wgsl::swash_strip_weight` identically.
fn swash_strip_weight(world_xz: vec2<f32>) -> f32 {
    let fade_in = draw.orient.w;
    if (fade_in <= 0.0) {
        return 0.0;
    }
    let span_x = draw.grid.x * draw.strip.z;
    let span_z = draw.grid.y * draw.strip.z;
    let eps = 1.0e-4 * draw.strip.z;
    let hx = 0.5 * span_x - draw.orient.z - eps;
    let hz = 0.5 * span_z - draw.orient.z - eps;
    if (hx <= 0.0 || hz <= 0.0) {
        return 0.0;
    }
    let d = world_xz - draw.strip.xy;
    let c = draw.orient.x;
    let s = draw.orient.y;
    let lx = d.x * c + d.y * s;
    let lz = -d.x * s + d.y * c;
    if (abs(lx) >= hx || abs(lz) >= hz) {
        return 0.0;
    }
    let m = draw.margins;
    let wx = swash_smootherstep((lx + hx) / max(m.x, 1e-4))
           * swash_smootherstep((hx - lx) / max(m.y, 1e-4));
    let wz = swash_smootherstep((lz + hz) / max(m.z, 1e-4))
           * swash_smootherstep((hz - lz) / max(m.w, 1e-4));
    return wx * wz * fade_in;
}

fn hash21(p: vec2<f32>) -> f32 {
    var q = fract(vec3<f32>(p.x, p.y, p.x) * vec3<f32>(0.1031, 0.1030, 0.0973));
    q += dot(q, q.yzx + 33.33);
    return fract((q.x + q.y) * q.z);
}

fn noise_grad(i: vec2<f32>) -> vec2<f32> {
    let a = hash21(i) * 6.2831853;
    return vec2<f32>(cos(a), sin(a));
}

fn gnoise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = p - i;
    let u = f * f * f * (f * (f * 6.0 - 15.0) + 10.0);
    let a = dot(noise_grad(i), f);
    let b = dot(noise_grad(i + vec2<f32>(1.0, 0.0)), f - vec2<f32>(1.0, 0.0));
    let c = dot(noise_grad(i + vec2<f32>(0.0, 1.0)), f - vec2<f32>(0.0, 1.0));
    let d = dot(noise_grad(i + vec2<f32>(1.0, 1.0)), f - vec2<f32>(1.0, 1.0));
    return 1.5 * mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

fn foam_lace(p: vec2<f32>) -> f32 {
    let n0 = gnoise(p * 1.35);
    let n1 = gnoise(p * 3.0 + vec2<f32>(5.2, 1.3));
    let n2 = gnoise(p * 6.8 + vec2<f32>(2.8, 9.1));
    let cellular = abs(n0) * 0.55 + abs(n1) * 0.30 + abs(n2) * 0.15;
    return 1.0 - smoothstep(0.08, 0.48, cellular);
}

fn fresnel_schlick(cos_theta: f32, f0: f32) -> f32 {
    let m = 1.0 - clamp(cos_theta, 0.0, 1.0);
    let m2 = m * m;
    return f0 + (1.0 - f0) * m2 * m2 * m;
}

fn analytic_sky(dir: vec3<f32>) -> vec3<f32> {
    let t = pow(clamp(dir.y, 0.0, 1.0), 0.45);
    return mix(draw.sky_horizon.rgb, draw.sky_zenith.rgb, t);
}

fn linear_depth(d: f32) -> f32 {
    let n = draw.depth_mode.x;
    let f = draw.depth_mode.y;
    return n * f / max(f - d * (f - n), 1.0e-6);
}

fn project(p: vec3<f32>) -> vec4<f32> {
    let c = draw.view_proj * vec4<f32>(p, 1.0);
    if (c.w <= 1.0e-5) {
        return vec4<f32>(0.0);
    }
    let ndc = c.xyz / c.w;
    return vec4<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5, ndc.z, 1.0);
}

fn texel_of(uv: vec2<f32>) -> vec2<i32> {
    let size = vec2<i32>(draw.screen.xy);
    return clamp(vec2<i32>(uv * draw.screen.xy), vec2<i32>(0), size - vec2<i32>(1));
}

fn caustic_gain(bed_xz: vec2<f32>, tile: f32, dist: f32, depth: f32, to_sun: vec3<f32>, sun_vis: f32, sun_e: f32, amb_e: f32) -> f32 {
    let ctile = tile * 0.8;
    let footprint = dist * 2.0 * draw.depth_mode.z * draw.screen.w;
    let lod = log2(max(footprint / (ctile / 256.0), 1.0));
    let fade = (1.0 - smoothstep(1.0, 3.0, lod)) * smoothstep(0.12, 0.36, depth) * (1.0 - smoothstep(1.5, 4.0, depth));
    let sun = sun_vis * clamp(to_sun.y * 2.0, 0.0, 1.0) * sun_e / max(sun_e + amb_e, 1.0e-4);
    if (fade * sun <= 0.0) {
        return 1.0;
    }
    let cuv = bed_xz / ctile;
    let ha = textureSampleLevel(ripple_tex, ripple_samp, cuv + draw.scroll.xy, lod).a;
    let hb = textureSampleLevel(ripple_tex, ripple_samp, cuv + draw.scroll.zw + vec2<f32>(0.37, 0.61), lod).a;
    let h = mix(hb, ha, draw.flow.z);
    let line = pow(max(1.0 - abs(2.0 * h - 1.0), 0.0), 16.0);
    return max(1.0 + 0.75 * (line - 0.08) * fade * sun, 0.0);
}

// Premultiplied finish matching `water_body.wgsl::finish`.
fn finish(rgb: vec3<f32>, alpha: f32) -> vec4<f32> {
    var c = max(rgb, vec3<f32>(0.0));
    if (draw.sky_horizon.w > 0.5) {
        c = vec3<f32>(1.0) - exp(-c);
        if (draw.sky_horizon.w > 1.5) {
            c = pow(c, vec3<f32>(1.0 / 2.2));
        }
    }
    let a = clamp(alpha, 0.0, 1.0);
    return vec4<f32>(c * a, a);
}

@vertex
fn vs_swash(@builtin(vertex_index) vid: u32) -> VsOut {
    let nx = u32(draw.grid.x);
    let nz = u32(draw.grid.y);
    let step_cells = max(u32(draw.grid.z), 1u);
    let cols = (nx - 1u) / step_cells + 1u;
    let rows = (nz - 1u) / step_cells + 1u;
    let quads_x = max(cols - 1u, 1u);
    let quad_id = vid / 6u;
    let corner = vid % 6u;
    let qx = quad_id % quads_x;
    let max_qz = select(0u, rows - 2u, rows >= 2u);
    let qz = min(quad_id / quads_x, max_qz);

    var ox = 0u;
    var oz = 0u;
    if (corner == 1u || corner == 3u || corner == 4u) { ox = 1u; }
    if (corner == 2u || corner == 4u || corner == 5u) { oz = 1u; }

    let ci = min((qx + ox) * step_cells, nx - 1u);
    let cj = min((qz + oz) * step_cells, nz - 1u);
    let uv = vec2<f32>((f32(ci) + 0.5) / f32(nx), (f32(cj) + 0.5) / f32(nz));

    let dx = draw.strip.z;
    let lx = (f32(ci) + 0.5 - 0.5 * f32(nx)) * dx;
    let lz = (f32(cj) + 0.5 - 0.5 * f32(nz)) * dx;
    let cy = draw.orient.x;
    let sy = draw.orient.y;
    let wx = draw.strip.x + lx * cy - lz * sy;
    let wz = draw.strip.y + lx * sy + lz * cy;

    let surf = load_clamped_4(surf_tex, i32(ci), i32(cj));
    let st = load_clamped_4(state_tex, i32(ci), i32(cj));
    let bed = st.w;
    // Blend vertex elevation toward calm base water/bed across the edge margin so no vertical
    // wave fin is visible from low oblique angles, with a slight lift to prevent z-fighting.
    let w_v = swash_strip_weight(vec2<f32>(wx, wz));
    let base_y = max(draw.grid.w, bed);
    let active_y = max(mix(base_y, surf.x, w_v), bed) + 0.012;
    let y = select(bed + 0.010, active_y, surf.y > 0.0004);
    let world_pos = vec3<f32>(wx, y, wz);

    var out: VsOut;
    out.clip = draw.view_proj * vec4<f32>(world_pos, 1.0);
    out.world_pos = world_pos;
    out.uv = uv;
    return out;
}

// Cover of the surface that owns the shore at world (x, z): 0 outside its area. It rises over the same quarter of
// the hand-over strip as that surface's own cover (`shallow_share`), and at once without a strip.
fn owned_share(p: vec2<f32>) -> f32 {
    if (any(p < draw.owned.xy) || any(p >= draw.owned.zw)) {
        return 0.0;
    }
    if (draw.optics.z <= 0.0) {
        return 1.0;
    }
    let lo = p - draw.owned.xy;
    let hi = draw.owned.zw - p;
    let inside = min(min(lo.x, lo.y), min(hi.x, hi.y)) - draw.optics.w;
    return smoothstep(0.0, 0.25, inside / draw.optics.z);
}

@fragment
fn fs_swash(in: VsOut) -> @location(0) vec4<f32> {
    // The shallow-water window draws the shore inside the area it owns.
    let owned = owned_share(in.world_pos.xz);
    if (owned >= 1.0) {
        discard;
    }
    let swash_w = swash_strip_weight(in.world_pos.xz) * (1.0 - owned);
    if (swash_w <= 0.0005) {
        discard;
    }

    let surf = sample_bilerp_4(surf_tex, in.uv);
    let fm = sample_bilerp_4(foam_tex, in.uv);
    let depth = max(surf.y, 0.0);
    let roller = clamp(surf.z, 0.0, 1.0);
    let foam_density = fm.x + roller * 0.75;

    var wet = vec2<f32>(1.0, draw.eye.w);
    if (depth < 0.04) {
        wet = sample_bilerp_4(wet_tex, in.uv).xy;
    }
    let wetness = clamp(wet.x, 0.0, 1.0);

    // Dry sand above sea level with neither active water nor wetness needs no compositing.
    if (depth < 0.0002 && wetness < 0.005 && foam_density < 0.005 && surf.x > draw.grid.w + 0.05) {
        discard;
    }

    let to_eye = draw.eye.xyz - in.world_pos;
    let dist_s = max(length(to_eye), 1.0e-4);
    let v = to_eye / dist_s;
    let to_sun = normalize(draw.sun_dir.xyz);
    let sun_e = draw.sun_dir.w;
    let amb_e = draw.sun_color.w;
    let sun_rgb = draw.sun_color.rgb;
    let tile = max(draw.surface.y, 0.1);
    let screen_uv = in.clip.xy * draw.screen.zw;
    let composite = draw.depth_mode.w > 0.5;
    let sheet_alpha = smoothstep(0.0004, 0.014, depth);

    let static_noise = textureSampleLevel(ripple_tex, ripple_samp, in.world_pos.xz / (tile * 1.7) + vec2<f32>(0.19, 0.83), 0.0).a;

    // Normal from rotated Sobel surface slope plus fine animated ripples matching `water_body.wgsl`.
    var slope = vec2<f32>(0.0);
    var variance = 0.0;
    if (depth > 0.0004) {
        let slp = sample_bilerp_4(slope_tex, in.uv);
        let cy = draw.orient.x;
        let sy = draw.orient.y;
        slope = vec2<f32>(slp.x * cy - slp.y * sy, slp.x * sy + slp.y * cy);

        let ruv = vec2<f32>(-in.world_pos.z, in.world_pos.x) / tile;
        let ra = textureSampleLevel(ripple_tex, ripple_samp, ruv + draw.scroll.xy, 0.0);
        let rb = textureSampleLevel(ripple_tex, ripple_samp, ruv + draw.scroll.zw + vec2<f32>(0.37, 0.61), 0.0);
        let sa = (ra.rg * 2.0 - 1.0) * SLOPE_RANGE;
        let sb = (rb.rg * 2.0 - 1.0) * SLOPE_RANGE;
        let va = max(ra.b * SLOPE_SQ_RANGE - dot(sa, sa), 0.0);
        let vb = max(rb.b * SLOPE_SQ_RANGE - dot(sb, sb), 0.0);
        let wa = draw.flow.z;
        let local_slope = sa * wa + sb * (1.0 - wa);
        let chop = draw.surface.x * sheet_alpha * (1.0 - 0.7 * clamp(foam_density, 0.0, 1.0));
        // Plane tangent = (0, 1), right = (1, 0) in `water_body.wgsl`.
        slope = slope + vec2<f32>(local_slope.y, local_slope.x) * chop;
        variance = (va * wa + vb * (1.0 - wa)) * chop * chop;
    }
    let n = normalize(vec3<f32>(-slope.x, 1.0, -slope.y));
    let cos_v = clamp(dot(n, v), 1.0e-3, 1.0);
    let cos_t = sqrt(max(1.0 - (1.0 - cos_v * cos_v) / (WATER_IOR * WATER_IOR), 0.0));

    // Dual-phase 2.4 s drifting surf foam lace; skipped entirely on clear-water / sand pixels.
    var foam_cov = 0.0;
    if (foam_density > 0.02) {
        let dr = sample_bilerp_4(drift_tex, in.uv);
        let cy = draw.orient.x;
        let sy = draw.orient.y;
        let dra = vec2<f32>(dr.x * cy - dr.y * sy, dr.x * sy + dr.y * cy);
        let drb = vec2<f32>(dr.z * cy - dr.w * sy, dr.z * sy + dr.w * cy);
        let lace_a = foam_lace((in.world_pos.xz - dra) * 0.72);
        let lace_b = foam_lace((in.world_pos.xz - drb) * 0.72);
        let lace = mix(lace_a, lace_b, draw.strip.w);
        let breakup = 0.65 + 0.35 * gnoise(in.world_pos.xz * 0.16 + vec2<f32>(1.7, -3.1));
        let tip_feather = smoothstep(0.0005, 0.018, depth + 0.014 * roller);
        let margin_feather = smoothstep(0.0, 0.25, swash_w);
        foam_cov = clamp(
            smoothstep(0.09, 0.78, foam_density * breakup * (0.48 + 0.78 * lace)) * tip_feather * margin_feather,
            0.0,
            1.0,
        );
    }

    // Reflection matching `water_body.wgsl`.
    let calm_off = max(clamp(4.0 * variance, 0.0, 1.0), smoothstep(40.0, 150.0, dist_s));
    let n_refl = normalize(mix(vec3<f32>(0.0, 1.0, 0.0), n, mix(0.55, 1.0, calm_off)));
    let cos_r = clamp(dot(n_refl, v), 1.0e-3, 1.0);
    let rough = mix(draw.surface.w, 0.24, roller);
    let f = fresnel_schlick(cos_r, WATER_F0) * mix(1.0, 0.7, clamp(rough * 2.0 + 4.0 * variance, 0.0, 1.0));
    var refl_dir = reflect(-v, n_refl);
    refl_dir.y = max(abs(refl_dir.y), 0.02);
    refl_dir = normalize(refl_dir);
    let refl = analytic_sky(refl_dir);

    // GGX sun glint matching `water_body.wgsl`.
    let a2 = clamp(rough * rough * rough * rough + 2.0 * variance, 1.0e-5, 1.0);
    let hv = normalize(to_sun + v);
    let n_l = max(dot(n, to_sun), 0.0);
    let n_h = max(dot(n, hv), 0.0);
    let dd = n_h * n_h * (a2 - 1.0) + 1.0;
    let ggx = a2 / (PI * dd * dd);
    let g1v = 2.0 * cos_v / (cos_v + sqrt(a2 + (1.0 - a2) * cos_v * cos_v));
    let g1l = 2.0 * n_l / (n_l + sqrt(a2 + (1.0 - a2) * n_l * n_l));
    let spec = ggx * g1v * g1l * fresnel_schlick(max(dot(hv, v), 0.0), WATER_F0) / (4.0 * cos_v)
        * sun_e * draw.optics.x;
    let glint = spec * sun_rgb * select(0.0, 1.0, n_l > 0.0);

    // Beer-Lambert transmittance and in-scatter matching `water_body.wgsl`.
    let path = min(depth / max(cos_t, 0.2) + depth, 1.0e4);
    let sigma_t = draw.absorption.rgb + vec3<f32>(draw.absorption.w);
    let trans = exp(-sigma_t * path);
    let light_in = (sun_e * max(to_sun.y, 0.0) * sun_rgb + vec3<f32>(amb_e)) / PI;
    let single = draw.absorption.w / max(sigma_t, vec3<f32>(1.0e-4));
    let silt = clamp(0.25 + 0.3 * static_noise + 0.2 * clamp(depth * 2.0, 0.0, 1.0), 0.0, 0.7);
    let scatter_rgb = mix(draw.scatter.rgb, vec3<f32>(0.30, 0.24, 0.14), silt * 0.6);
    let inscatter = scatter_rgb * light_in * single * (vec3<f32>(1.0) - trans);

    // Multiple-scattering surf foam lit softly with an upward-biased normal (no dark bore crease).
    let foam_n = normalize(mix(vec3<f32>(0.0, 1.0, 0.0), n, 0.22));
    let foam_wrap = 0.78 + 0.22 * max(dot(foam_n, to_sun), 0.0);
    let foam_rgb = vec3<f32>(0.88, 0.90, 0.92) * light_in * foam_wrap;

    // Soft, percolation-feathered wet sand with recency draining (no sharp dark band).
    let age = select(1000.0, max(draw.eye.w - wet.y, 0.0), wet.y >= 0.0);
    let drain = 0.35 + 0.65 * exp(-age * 0.06);
    let wet_soft = smoothstep(0.05, 0.85, wetness * drain + 0.16 * (static_noise - 0.5) * wetness);
    let wet_dark = clamp(draw.scatter.w * 0.68 * wet_soft, 0.0, 0.58);
    let wet_tint = mix(vec3<f32>(1.0), vec3<f32>(0.96, 0.92, 0.86), wet_soft * 0.5);
    let sheen_w = wet_soft * exp(-age * 0.10);
    let wet_sheen = fresnel_schlick(max(v.y, 0.04), WATER_F0)
        * analytic_sky(reflect(-v, vec3<f32>(0.0, 1.0, 0.0))) * 0.42 * sheen_w;

    if (composite) {
        var bed_uv = screen_uv;
        if (depth > 0.02 && foam_cov < 0.95) {
            let t_dir = refract(-v, n, 1.0 / WATER_IOR);
            let bed_point = in.world_pos + t_dir * (depth / max(-t_dir.y, 0.2));
            let q = project(bed_point);
            if (q.w != 0.0 && all(q.xy >= vec2<f32>(0.0)) && all(q.xy <= vec2<f32>(1.0))) {
                let cand = mix(screen_uv, q.xy, draw.surface.z);
                let cd = textureLoad(depth_tex, texel_of(cand), 0);
                if (linear_depth(cd) > linear_depth(in.clip.z)) {
                    bed_uv = cand;
                }
            }
        }
        var bed = textureSampleLevel(scene_tex, clamp_samp, bed_uv, 0.0).rgb;
        if (depth > 0.12 && foam_cov < 0.92) {
            let bed_xz = in.world_pos.xz - v.xz * (depth / max(v.y, 0.2));
            let cg = caustic_gain(bed_xz, tile, dist_s, depth, to_sun, min(draw.surface.x, 1.0), sun_e, amb_e);
            bed = bed * mix(cg, 1.0, foam_cov);
        }
        let wet_sand_rgb = bed * wet_tint * (1.0 - wet_dark) + wet_sheen;
        let shallow_wet = 1.0 - smoothstep(0.08, 0.45, depth);
        let bed_under = bed * mix(vec3<f32>(1.0), wet_tint, shallow_wet) * (1.0 - wet_dark * shallow_wet);
        let water_rgb = f * refl + (1.0 - f) * (bed_under * trans + inscatter) + glint;
        let surface_rgb = mix(wet_sand_rgb, water_rgb, sheet_alpha);
        let final_rgb = mix(surface_rgb, foam_rgb, foam_cov * 0.90);
        return finish(final_rgb, swash_w);
    }

    // Non-composite (Low / display blend) fallback.
    let t_mean = dot(trans, vec3<f32>(0.3333));
    let opacity = 1.0 - (1.0 - f) * t_mean;
    let water_rad = f * refl + (1.0 - f) * inscatter + glint;
    let wet_only = (1.0 - sheet_alpha) * wet_dark;
    let surface_alpha = clamp(max(sheet_alpha * max(opacity, 0.18), foam_cov * 0.90), 0.0, 0.98);
    let total_alpha = clamp(max(surface_alpha, wet_only) * swash_w, 0.0, 0.98);
    let water_and_foam = mix(water_rad / max(surface_alpha, 0.05), foam_rgb, foam_cov);
    let final_rgb = mix(wet_sheen / max(wet_only, 0.05), water_and_foam, smoothstep(0.0, 0.15, surface_alpha));
    return finish(final_rgb, total_alpha);
}
