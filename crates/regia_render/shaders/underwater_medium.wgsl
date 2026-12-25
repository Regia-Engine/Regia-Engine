// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/Zicore/swash, commit 339d120),
// Copyright (c) 2026 Zicore, MIT license.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//
// Waterline split-screen meniscus and in-water optical medium pass (Swash D2 + D3, ADR-16507).
// Uses Regia's standard-Z depth buffer (0 at near, 1 at far). Underwater sun shafts remain in
// `regia_terrain::water_body` (`caustics_gpu.rs`) so there is no duplicate shaft march.

struct MediumFrame {
    // xyz eye, w near plane distance.
    eye: vec4<f32>,
    // xyz world ray at uv (0, 0), w far plane distance.
    ray_corner: vec4<f32>,
    // xyz world ray delta per uv.x, w aspect ratio.
    ray_right: vec4<f32>,
    // xyz world ray delta per uv.y, w wrapped animation time (s).
    ray_down: vec4<f32>,
    // xyz unit vector toward the sun in air, w meniscus height in px at 1080p.
    sun: vec4<f32>,
    // rgb pre-exposed sunlight illuminance across rays, w sea level (m).
    sunlight: vec4<f32>,
    // rgb pre-exposed skylight illuminance on a horizontal plane, w water depth at eye (m).
    skylight: vec4<f32>,
    // rgb absorption per metre, w wave amplitude on glass (m).
    absorb: vec4<f32>,
    // rgb scattering per metre, w wave frequency (rad/m).
    scatter: vec4<f32>,
    // rgb mean bed reflectance, w unused.
    bed: vec4<f32>,
    // xy viewport size in pixels, zw surface slope (dh/dx, dh/dz) at eye.
    size_slope: vec4<f32>,
};

struct MediumStateGpu {
    // x water level at eye, y eye depth below level, z submerged share (0..1), w water depth.
    submersion: vec4<f32>,
    // x lowest near-plane height above water, y highest near-plane height above water, zw unused.
    bounds: vec4<f32>,
};

const UNDER_PI: f32 = 3.14159265359;
const UNDER_IOR: f32 = 1.333;
const LINE_GRID: vec2<f32> = vec2<f32>(64.0, 36.0);

@group(0) @binding(0) var<uniform> f: MediumFrame;
@group(0) @binding(1) var smp: sampler;
@group(0) @binding(2) var color_tex: texture_2d<f32>;
@group(0) @binding(3) var depth_tex: texture_depth_2d;
@group(0) @binding(4) var line_tex: texture_2d<f32>;
@group(0) @binding(5) var<storage, read> state_in: MediumStateGpu;
@group(0) @binding(6) var line_out: texture_storage_2d<rgba16float, write>;
@group(0) @binding(7) var<storage, read_write> state_out: MediumStateGpu;
@group(0) @binding(8) var dst_tex: texture_storage_2d<rgba16float, write>;

struct UnderMedium {
    absorb: vec3<f32>,
    scatter: vec3<f32>,
    sun: vec3<f32>,
    beam: vec3<f32>,
    sky: vec3<f32>,
    bed: vec3<f32>,
};

struct UnderHaze {
    light: vec3<f32>,
    keep: vec3<f32>,
};

fn ray_at(uv: vec2<f32>) -> vec3<f32> {
    return f.ray_corner.xyz + f.ray_right.xyz * uv.x + f.ray_down.xyz * uv.y;
}

// Regia standard-Z depth buffer: 0 at near, 1 at far.
fn linear_view_depth(d: f32) -> f32 {
    let near = f.eye.w;
    let far = f.ray_corner.w;
    return near * far / max(far - d * (far - near), 1e-6);
}

fn surface_height_at(xz: vec2<f32>) -> f32 {
    let rel = xz - f.eye.xz;
    let base = f.sunlight.w + dot(f.size_slope.zw, rel);
    let amp = f.absorb.w;
    if (amp <= 0.0) {
        return base;
    }
    let freq = f.scatter.w;
    let t = f.ray_down.w;
    let w1 = sin(xz.x * freq + xz.y * freq * 0.45 + t * 2.1);
    let w2 = sin(xz.x * freq * -0.63 + xz.y * freq * 1.17 - t * 1.6 + 1.4);
    return base + amp * (0.6 * w1 + 0.4 * w2);
}

// ---------------------------------------------------------------------------
// Optics (ported from Swash optics.wgsl)
// ---------------------------------------------------------------------------
fn under_fresnel_down(cosine: f32) -> f32 {
    let c = clamp(cosine, 0.0, 1.0);
    let g = sqrt(UNDER_IOR * UNDER_IOR - 1.0 + c * c);
    let a = (g - c) / (g + c);
    let b = (c * (g + c) - 1.0) / (c * (g - c) + 1.0);
    return 0.5 * a * a * (1.0 + b * b);
}

fn under_sun_below(sun: vec3<f32>) -> vec3<f32> {
    let h = sun.xz / UNDER_IOR;
    return vec3<f32>(h.x, sqrt(max(1.0 - dot(h, h), 0.0)), h.y);
}

fn build_medium() -> UnderMedium {
    let below = under_sun_below(f.sun.xyz);
    let into = max(f.sun.y, 0.0) * (1.0 - under_fresnel_down(f.sun.y)) / max(below.y, 1e-4);
    var m: UnderMedium;
    m.absorb = f.absorb.rgb;
    m.scatter = f.scatter.rgb;
    m.sun = below;
    m.beam = f.sunlight.rgb * into;
    m.sky = f.skylight.rgb * 0.934;
    m.bed = f.bed.rgb;
    return m;
}

fn under_fade(m: UnderMedium) -> vec3<f32> {
    return m.absorb + 0.35 * m.scatter;
}

fn under_henyey(cosine: f32, g_val: f32) -> f32 {
    let d = max(1.0 + g_val * g_val - 2.0 * g_val * cosine, 1e-4);
    return (1.0 - g_val * g_val) / (4.0 * UNDER_PI * d * sqrt(d));
}

fn under_glow(scatter: vec3<f32>, cosine: f32) -> vec3<f32> {
    let grey = (scatter.r + scatter.g + scatter.b) / 3.0;
    return scatter * (0.66 * under_henyey(cosine, 0.22))
        + vec3<f32>(grey * (0.26 * under_henyey(cosine, 0.74) + 0.14 * under_henyey(cosine, 0.93)));
}

fn under_sky_phase(up: f32) -> f32 {
    let s = 0.5 + 0.5 * up;
    return (0.35 + 1.95 * s * s) / (4.0 * UNDER_PI);
}

fn under_path(rate: vec3<f32>, reach: f32) -> vec3<f32> {
    let x = rate * reach;
    let series = reach * (vec3<f32>(1.0) - 0.5 * x * (vec3<f32>(1.0) - x / 3.0));
    let safe_rate = select(rate, vec3<f32>(1.0), abs(x) < vec3<f32>(0.02));
    return select((vec3<f32>(1.0) - exp(-x)) / safe_rate, series, abs(x) < vec3<f32>(0.02));
}

fn under_haze(m: UnderMedium, dir: vec3<f32>, depth: f32, reach: f32) -> UnderHaze {
    let loss = m.absorb + m.scatter;
    let fade = under_fade(m);
    let d = max(depth, 0.0);
    let sun_rate = fade / max(m.sun.y, 1e-4);
    let sky_rate = fade * 1.25;
    let sunward = exp(-sun_rate * d) * under_path(loss - sun_rate * dir.y, reach);
    let diffuse = exp(-sky_rate * d) * under_path(loss - sky_rate * dir.y, reach);
    let bounce = m.bed * (m.beam * m.sun.y + m.sky) * under_sky_phase(-dir.y);
    let light = m.beam * under_glow(m.scatter, dot(dir, m.sun)) * sunward
        + m.scatter * (m.sky * under_sky_phase(dir.y) + bounce) * diffuse;
    var out: UnderHaze;
    out.light = max(light, vec3<f32>(0.0));
    out.keep = exp(-loss * reach);
    return out;
}

// ---------------------------------------------------------------------------
// Waterline cubic B-spline (ported from Swash waterline.wgsl)
// ---------------------------------------------------------------------------
struct Waterline {
    x: f32,
    top: f32,
    out_dir: vec2<f32>,
    along: f32,
};

fn hash11(x: f32) -> f32 {
    return fract(sin(x * 127.1) * 43758.5453);
}

fn noise1(x: f32) -> f32 {
    let i = floor(x);
    let fr = x - i;
    return mix(hash11(i), hash11(i + 1.0), fr * fr * (3.0 - 2.0 * fr));
}

fn line_spline_row(iy: i32, ix: i32, wx0: f32, wx1: f32, wx2: f32, wx3: f32, lim: vec2<i32>) -> f32 {
    let y = clamp(iy, 0, lim.y);
    let s0 = textureLoad(line_tex, vec2<i32>(clamp(ix - 1, 0, lim.x), y), 0).x;
    let s1 = textureLoad(line_tex, vec2<i32>(clamp(ix, 0, lim.x), y), 0).x;
    let s2 = textureLoad(line_tex, vec2<i32>(clamp(ix + 1, 0, lim.x), y), 0).x;
    let s3 = textureLoad(line_tex, vec2<i32>(clamp(ix + 2, 0, lim.x), y), 0).x;
    return wx0 * s0 + wx1 * s1 + wx2 * s2 + wx3 * s3;
}

fn line_spline(uv: vec2<f32>) -> f32 {
    let p = uv * (LINE_GRID - vec2<f32>(3.0)) + vec2<f32>(1.0);
    let ip = floor(p);
    let fr = p - ip;
    let f2 = fr * fr;
    let f3 = f2 * fr;
    let w0 = (vec2<f32>(1.0) - 3.0 * fr + 3.0 * f2 - f3) / 6.0;
    let w1 = (vec2<f32>(4.0) - 6.0 * f2 + 3.0 * f3) / 6.0;
    let w2 = (vec2<f32>(1.0) + 3.0 * fr + 3.0 * f2 - 3.0 * f3) / 6.0;
    let w3 = f3 / 6.0;
    let ix = i32(ip.x);
    let iy = i32(ip.y);
    let lim = vec2<i32>(i32(LINE_GRID.x) - 1, i32(LINE_GRID.y) - 1);
    let r0 = line_spline_row(iy - 1, ix, w0.x, w1.x, w2.x, w3.x, lim);
    let r1 = line_spline_row(iy, ix, w0.x, w1.x, w2.x, w3.x, lim);
    let r2 = line_spline_row(iy + 1, ix, w0.x, w1.x, w2.x, w3.x, lim);
    let r3 = line_spline_row(iy + 2, ix, w0.x, w1.x, w2.x, w3.x, lim);
    return w0.y * r0 + w1.y * r1 + w2.y * r2 + w3.y * r3;
}

fn eval_waterline(uv: vec2<f32>, rows: f32) -> Waterline {
    var o: Waterline;
    let e = 2.0 / rows;
    let v = line_spline(uv);
    let grad = vec2<f32>(
        line_spline(uv + vec2<f32>(e, 0.0)) - v,
        line_spline(uv + vec2<f32>(0.0, e)) - v,
    ) * 0.5;
    let pixel = f.eye.w * length(f.ray_down.xyz) / rows;
    let g_len = length(grad);
    o.x = v / max(g_len, 0.15 * pixel);
    o.out_dir = grad / max(g_len, 1e-9);
    let near_p = f.eye.xyz + f.eye.w * ray_at(uv);
    o.along = dot(near_p.xz, normalize(f.ray_right.xz + vec2<f32>(1e-5, 0.0)));
    let t = f.ray_down.w;
    let wave = 0.5
        + 0.22 * sin(o.along * 251.0 + t * 9.2)
        + 0.28 * sin(o.along * 139.0 - t * 6.1 + 1.3)
        + 0.16 * sin(o.along * 487.0 - t * 13.0 + 4.0);
    o.top = f.sun.w * rows / 1080.0 * (0.55 + 0.9 * max(wave, 0.0) + 0.35 * noise1(o.along * 90.0 + t * 0.7));
    return o;
}

// ---------------------------------------------------------------------------
// Pass 1: cs_line (64 x 36 near-plane height above water)
// ---------------------------------------------------------------------------
@compute @workgroup_size(8, 8, 1)
fn cs_line(@builtin(global_invocation_id) id: vec3<u32>) {
    if (f32(id.x) >= LINE_GRID.x || f32(id.y) >= LINE_GRID.y) {
        return;
    }
    let uv = (vec2<f32>(id.xy) - vec2<f32>(1.0)) / (LINE_GRID - vec2<f32>(3.0));
    let p = f.eye.xyz + ray_at(uv) * f.eye.w;
    let surf_y = surface_height_at(p.xz);
    let water_depth = f.skylight.w;
    // Dry land: offset above surface so dry areas never trigger a waterline.
    let height = p.y - surf_y + 0.05 * (1.0 - smoothstep(0.002, 0.02, water_depth));
    textureStore(line_out, vec2<i32>(id.xy), vec4<f32>(height, water_depth, 0.0, 0.0));
}

// ---------------------------------------------------------------------------
// Pass 2: cs_measure (submerged share and near-plane bounds)
// ---------------------------------------------------------------------------
@compute @workgroup_size(1, 1, 1)
fn cs_measure() {
    var under = 0.0;
    var lo = 1e9;
    var hi = -1e9;
    for (var y = 1; y < i32(LINE_GRID.y) - 1; y = y + 1) {
        for (var x = 1; x < i32(LINE_GRID.x) - 1; x = x + 1) {
            let v = textureLoad(line_tex, vec2<i32>(x, y), 0).x;
            lo = min(lo, v);
            hi = max(hi, v);
            under = under + clamp(0.5 - v / 0.002, 0.0, 1.0);
        }
    }
    let level = surface_height_at(f.eye.xz);
    let water_depth = f.skylight.w;
    let eye_depth = select(-1.0, level - f.eye.y, water_depth > 0.003);
    let share = under / ((LINE_GRID.x - 2.0) * (LINE_GRID.y - 2.0));
    state_out.submersion = vec4<f32>(level, eye_depth, share, water_depth);
    state_out.bounds = vec4<f32>(lo, hi, 0.0, 0.0);
}

// ---------------------------------------------------------------------------
// Pass 3: cs_compose (split waterline meniscus + in-water absorption & haze)
// ---------------------------------------------------------------------------
fn haze_at(pixel: vec2<f32>, at: vec2<i32>, m: UnderMedium) -> UnderHaze {
    let size = f.size_slope.xy;
    let uv = pixel / size;
    let r = ray_at(uv);
    let long_r = length(r);
    let dir = r / max(long_r, 1e-6);
    let d_dims = vec2<i32>(textureDimensions(depth_tex));
    let d_at = clamp(at, vec2<i32>(0), d_dims - vec2<i32>(1));
    let d = textureLoad(depth_tex, d_at, 0);
    var reach = select(linear_view_depth(d) * long_r, 400.0, d >= 1.0 - 1e-6);
    let depth = max(state_in.submersion.y, 0.0);
    if (dir.y > 0.0) {
        reach = min(reach, (depth + 0.3) / dir.y);
    }
    return under_haze(m, dir, depth, reach);
}

@compute @workgroup_size(8, 8, 1)
fn cs_compose(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = f.size_slope.xy;
    if (f32(id.x) >= size.x || f32(id.y) >= size.y) {
        return;
    }
    let at = vec2<i32>(id.xy);
    let pixel = vec2<f32>(id.xy) + vec2<f32>(0.5);
    let here = textureLoad(color_tex, at, 0).rgb;
    let m = build_medium();

    let lo = state_in.bounds.x;
    let hi = state_in.bounds.y;

    // Fully submerged: apply in-water Beer-Lambert absorption and scatter across the whole frame.
    if (hi < -0.004) {
        let h = haze_at(pixel, at, m);
        textureStore(dst_tex, at, vec4<f32>(here * h.keep + h.light, 1.0));
        return;
    }
    // Fully in air: leave the scene untouched.
    if (lo > 0.008) {
        textureStore(dst_tex, at, vec4<f32>(here, 1.0));
        return;
    }

    // Split image: the near plane cuts the water surface.
    let l = eval_waterline(pixel / size, size.y);
    let unit = size.y / 1080.0;
    if (l.x > l.top + 2.0 * unit) {
        textureStore(dst_tex, at, vec4<f32>(here, 1.0));
        return;
    }
    let x = l.x + f.sun.w * 0.8 * unit;
    let top = l.top + f.sun.w * 0.8 * unit;
    if (x < 0.0) {
        let edge = smoothstep(-0.9 * top - 4.0 * unit, 0.0, x);
        let h = haze_at(pixel, at, m);
        textureStore(dst_tex, at, vec4<f32>((here * h.keep + h.light) * mix(1.0, 0.42, edge * edge), 1.0));
        return;
    }

    // Capillary meniscus band: strong prism folding the underwater image over itself with a
    // bright rim catching the sky and forward sun.
    let s = clamp(x / max(top, 1e-4), 0.0, 1.0);
    let reach = 1.5 * unit + x + top * 1.5 * s * s * s;
    let wide = 1.0 + 4.5 * s * s;
    var seen = vec3<f32>(0.0);
    for (var k = 0; k < 5; k = k + 1) {
        let look = clamp(
            pixel - l.out_dir * (x + reach + (f32(k) - 2.0) * 0.45 * wide),
            vec2<f32>(0.5),
            size - vec2<f32>(0.5),
        );
        seen = seen + textureSampleLevel(color_tex, smp, look / size, 0.0).rgb * 0.2;
    }
    let middle = clamp(pixel - l.out_dir * (x + reach), vec2<f32>(0.5), size - vec2<f32>(0.5));
    let h = haze_at(middle, vec2<i32>(middle), m);
    var c = (seen * h.keep + h.light)
        * mix(0.42, 0.26, smoothstep(0.0, 0.5, s))
        * (1.0 + 1.2 * smoothstep(0.55, 1.0, s));
    let over = clamp(pixel + l.out_dir * (l.top - l.x + 10.0 * unit), vec2<f32>(0.5), size - vec2<f32>(0.5));
    let sky = min(textureSampleLevel(color_tex, smp, over / size, 0.0).rgb, vec3<f32>(6.0));
    let rim = exp(-pow((l.x - l.top + 0.8 * unit) / (1.1 * unit + 0.4), 2.0))
        * (0.35 + 0.65 * noise1(l.along * 170.0 + f.ray_down.w * 1.3));
    let facing = max(dot(normalize(ray_at(pixel / size)), f.sun.xyz), 0.0);
    c = mix(c, here, smoothstep(-0.8, 0.8, l.x - l.top))
        + rim * (0.70 * sky + 0.08 * m.sky + 0.10 * pow(facing, 12.0) * f.sunlight.rgb);
    textureStore(dst_tex, at, vec4<f32>(c, 1.0));
}
