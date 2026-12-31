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
// Water on the glass in front of the camera: draining film, running drops (metaballs),
// residual mist and wet-glass sun glare (Swash D1, ADR-16507). Reusable for rain on the lens.

struct LensCameraFrame {
    // xyz eye, w near plane distance.
    eye: vec4<f32>,
    // xyz world ray at uv (0, 0), w far plane distance.
    ray_corner: vec4<f32>,
    // xyz world ray delta per uv.x, w aspect ratio.
    ray_right: vec4<f32>,
    // xyz world ray delta per uv.y, w wrapped time (s).
    ray_down: vec4<f32>,
    // xyz unit vector toward the sun, w meniscus line width in px at 1080p.
    sun: vec4<f32>,
    // rgb pre-exposed sunlight illuminance, w glare strength.
    sunlight: vec4<f32>,
    // xy output size in pixels, zw blurred mip 0 size.
    out_size: vec4<f32>,
};

struct LensFrame {
    // xy gravity unit vector in glass plane (y down), zw random salt shift.
    down_salt: vec4<f32>,
    // x aspect, y dt, z time (s), w fill (+1 flood, -1 clear, 0 step).
    timing: vec4<f32>,
    // x drain coefficient, y opening (picture heights), z probed (0 or 1), w sun_seen (0..1).
    optics: vec4<f32>,
    // x filmy (0..1 fade of film/mist), y max blurred mip level (f32), zw unused.
    misc: vec4<f32>,
};

struct Drop {
    // xy position in picture heights (y down), z radius (picture heights), w stretch (>= 1).
    pos_rad_stretch: vec4<f32>,
    // xy unit tail vector against movement, z seed, w freshness (0..1).
    tail_seed_full: vec4<f32>,
};

const GLASS: f32 = 52.0;    // height of the visible glass in mm
const THICK: f32 = 0.55;    // film right after surfacing in mm
const FASTEST: f32 = 1.7;   // film speed cap in picture heights per second
const REACH: f32 = 1.6;
const LINE_GRID: vec2<f32> = vec2<f32>(64.0, 36.0);

fn hash11(x: f32) -> f32 {
    return fract(sin(x * 127.1) * 43758.5453);
}

fn noise1(x: f32) -> f32 {
    let i = floor(x);
    let f = x - i;
    return mix(hash11(i), hash11(i + 1.0), f * f * (3.0 - 2.0 * f));
}

fn hash12(p: vec2<f32>) -> f32 {
    var q = fract(vec3<f32>(p.x, p.y, p.x) * vec3<f32>(0.1031, 0.1030, 0.0973));
    q = q + dot(q, q.yzx + vec3<f32>(33.33));
    return fract((q.x + q.y) * q.z);
}

// ---------------------------------------------------------------------------
// Bindings (group 0, explicit layouts per pipeline; every binding index unique)
// ---------------------------------------------------------------------------
@group(0) @binding(0) var<uniform> cam: LensCameraFrame;
@group(0) @binding(1) var<uniform> g: LensFrame;
@group(0) @binding(2) var smp: sampler;
@group(0) @binding(3) var rep: sampler;
@group(0) @binding(4) var line_tex: texture_2d<f32>;
@group(0) @binding(5) var film_tex: texture_2d<f32>;
@group(0) @binding(6) var noise_tex: texture_2d<f32>;
@group(0) @binding(7) var field_tex: texture_2d<f32>;
@group(0) @binding(8) var dst_tex: texture_storage_2d<rgba16float, write>;
@group(0) @binding(9) var<storage, read> drops: array<Drop>;
@group(0) @binding(10) var image_tex: texture_2d<f32>;
@group(0) @binding(11) var blurred_tex: texture_2d<f32>;

// Pass 0: cs_make_noise (writes periodic cosine noise into dst_tex)
@compute @workgroup_size(8, 8, 1)
fn cs_make_noise(@builtin(global_invocation_id) id: vec3<u32>) {
    let dims = textureDimensions(dst_tex);
    if (id.x >= dims.x || id.y >= dims.y) {
        return;
    }
    let uv = (vec2<f32>(id.xy) + vec2<f32>(0.5)) / vec2<f32>(dims);
    var sum = vec2<f32>(0.0);
    var n = 0.0;
    for (var i = 0; i < 96; i = i + 1) {
        let s = f32(i);
        let k = round((vec2<f32>(hash12(vec2<f32>(s, 1.7)), hash12(vec2<f32>(s, 9.1))) * 2.0 - vec2<f32>(1.0)) * 9.0);
        let r = length(k);
        if (r < 2.5 || r > 9.0) {
            continue;
        }
        let a = dot(k, uv) * 6.2831853;
        sum = sum + vec2<f32>(
            cos(a + 6.2831853 * hash12(vec2<f32>(s, 4.2))),
            cos(a + 6.2831853 * hash12(vec2<f32>(s, 7.9))),
        );
        n = n + 1.0;
    }
    textureStore(dst_tex, vec2<i32>(id.xy), vec4<f32>(sum / sqrt(0.5 * max(n, 1.0)), 0.0, 1.0));
}

fn along_gravity(p: vec2<f32>) -> vec2<f32> {
    let down = g.down_salt.xy;
    return vec2<f32>(p.x * down.y - p.y * down.x, dot(p, down));
}

fn above_water(uv: vec2<f32>) -> f32 {
    if (g.optics.z < 0.5) {
        return 1.0;
    }
    let n = vec2<f32>(textureDimensions(line_tex));
    return textureSampleLevel(line_tex, smp, (uv * (n - vec2<f32>(3.0)) + vec2<f32>(1.5)) / n, 0.0).x;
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
    let f = p - ip;
    let f2 = f * f;
    let f3 = f2 * f;
    let w0 = (vec2<f32>(1.0) - 3.0 * f + 3.0 * f2 - f3) / 6.0;
    let w1 = (vec2<f32>(4.0) - 6.0 * f2 + 3.0 * f3) / 6.0;
    let w2 = (vec2<f32>(1.0) + 3.0 * f + 3.0 * f2 - 3.0 * f3) / 6.0;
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

struct Waterline {
    x: f32,
    top: f32,
    out_dir: vec2<f32>,
    along: f32,
};

fn eval_waterline(uv: vec2<f32>, rows: f32) -> Waterline {
    var o: Waterline;
    let e = 2.0 / rows;
    let v = line_spline(uv);
    let grad = vec2<f32>(
        line_spline(uv + vec2<f32>(e, 0.0)) - v,
        line_spline(uv + vec2<f32>(0.0, e)) - v,
    ) * 0.5;
    let pixel = cam.eye.w * length(cam.ray_down.xyz) / rows;
    let g_len = length(grad);
    o.x = v / max(g_len, 0.15 * pixel);
    o.out_dir = grad / max(g_len, 1e-9);
    let near_p = cam.eye.xyz + cam.eye.w * (cam.ray_corner.xyz + cam.ray_right.xyz * uv.x + cam.ray_down.xyz * uv.y);
    o.along = dot(near_p.xz, normalize(cam.ray_right.xz + vec2<f32>(1e-5, 0.0)));
    let t = cam.ray_down.w;
    let wave = 0.5
        + 0.22 * sin(o.along * 251.0 + t * 9.2)
        + 0.28 * sin(o.along * 139.0 - t * 6.1 + 1.3)
        + 0.16 * sin(o.along * 487.0 - t * 13.0 + 4.0);
    o.top = cam.sun.w * rows / 1080.0 * (0.55 + 0.9 * max(wave, 0.0) + 0.35 * noise1(o.along * 90.0 + t * 0.7));
    return o;
}

// ---------------------------------------------------------------------------
// Pass 1: cs_film_step
// ---------------------------------------------------------------------------
fn mobility(uv: vec2<f32>) -> f32 {
    let q = along_gravity(uv * vec2<f32>(g.timing.x, 1.0));
    let salt = g.down_salt.zw;
    let wide = textureSampleLevel(noise_tex, rep, vec2<f32>(q.x * 0.62, q.y * 0.085) + salt, 0.0).x;
    let fine = textureSampleLevel(noise_tex, rep, vec2<f32>(q.x * 1.9, q.y * 0.23) - salt, 0.0).y;
    return g.optics.x * exp2(clamp(0.62 * wide + 0.42 * fine, -2.0, 2.0));
}

fn flow(h: f32, k: f32) -> f32 {
    let limit = sqrt(FASTEST / max(3.0 * k, 1e-6));
    return select(k * h * h * h, k * limit * limit * limit + FASTEST * (h - limit), h > limit);
}

fn thickness(i: vec2<i32>, n: vec2<i32>) -> f32 {
    if (i.x < 0 || i.y < 0 || i.x >= n.x || i.y >= n.y) {
        return 0.0;
    }
    return textureLoad(film_tex, i, 0).r;
}

fn sideways(i: vec2<i32>, n: vec2<i32>, tears: f32) -> f32 {
    if (i.x < 0 || i.x >= n.x - 1) {
        return 0.0;
    }
    let a = thickness(i, n);
    let b = thickness(i + vec2<i32>(1, 0), n);
    var left = a;
    var right = b;
    for (var k = 1; k < 4; k = k + 1) {
        left = left + thickness(i - vec2<i32>(k, 0), n);
        right = right + thickness(i + vec2<i32>(k + 1, 0), n);
    }
    let thin = 1.0 - smoothstep(0.6 * tears, 1.15 * tears, 0.125 * (left + right));
    let pull = 0.34 * thin * clamp(1.6 * (right - left) / (left + right + 0.01), -1.0, 1.0);
    return pull * select(b, a, pull > 0.0) + 0.05 * (a - b);
}

@compute @workgroup_size(8, 8, 1)
fn cs_film_step(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = vec2<i32>(textureDimensions(dst_tex));
    let i = vec2<i32>(id.xy);
    if (i.x >= n.x || i.y >= n.y) {
        return;
    }
    let uv = (vec2<f32>(i) + vec2<f32>(0.5)) / vec2<f32>(n);
    if (g.timing.w > 0.5 || above_water(uv) < 0.0003) {
        textureStore(dst_tex, i, vec4<f32>(THICK, 1.0, 0.0, 0.0));
        return;
    }
    if (g.timing.w < -0.5) {
        textureStore(dst_tex, i, vec4<f32>(0.0));
        return;
    }
    let cell = vec2<f32>(g.timing.x, 1.0) / vec2<f32>(n);
    let s = textureLoad(film_tex, i, 0);
    let down = g.down_salt.xy;
    let up = vec2<i32>(sign(down + vec2<f32>(1e-6)));
    let step_uv = vec2<f32>(1.0) / vec2<f32>(n);
    let out_f = flow(s.r, mobility(uv));
    let in_x = flow(thickness(i - vec2<i32>(up.x, 0), n), mobility(uv - vec2<f32>(f32(up.x), 0.0) * step_uv));
    let in_y = flow(thickness(i - vec2<i32>(0, up.y), n), mobility(uv - vec2<f32>(0.0, f32(up.y)) * step_uv));
    let dt = g.timing.y;
    var h = s.r + dt * (abs(down.x) * (in_x - out_f) / cell.x + abs(down.y) * (in_y - out_f) / cell.y);
    let q = along_gravity(uv * vec2<f32>(g.timing.x, 1.0));
    let salt = g.down_salt.zw;
    let tears = 0.15 * exp2(0.45 * textureSampleLevel(noise_tex, rep, vec2<f32>(q.x * 1.1, q.y * 0.31) + 2.7 * salt, 0.0).x);
    h = h + dt / cell.x * (sideways(i - vec2<i32>(1, 0), n, tears) - sideways(i, n, tears));
    h = max(h - dt * mix(0.26, 0.05, smoothstep(0.02, 0.14, h)), 0.0);
    let damp = max(
        s.g - dt * (0.40 + 1.1 * s.g) * exp2(0.5 * textureSampleLevel(noise_tex, rep, vec2<f32>(q.x * 1.4, q.y * 0.19) + salt * 1.3, 0.0).y),
        0.0,
    );
    textureStore(dst_tex, i, vec4<f32>(min(h, 1.2), max(damp, smoothstep(0.0, 0.08, h)), 0.0, 0.0));
}

// ---------------------------------------------------------------------------
// Pass 2: Metaball drop splat (vs_drop / fs_drop)
// ---------------------------------------------------------------------------

struct DropOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) d: vec2<f32>,
    @location(1) glass: vec2<f32>,
    @location(2) @interpolate(flat) id: u32,
};

fn quad_corner(v: u32) -> vec2<f32> {
    switch (v) {
        case 0u: { return vec2<f32>(-1.0, -1.0); }
        case 1u: { return vec2<f32>(1.0, -1.0); }
        case 2u: { return vec2<f32>(-1.0, 1.0); }
        case 3u: { return vec2<f32>(-1.0, 1.0); }
        case 4u: { return vec2<f32>(1.0, -1.0); }
        default: { return vec2<f32>(1.0, 1.0); }
    }
}

@vertex
fn vs_drop(@builtin(vertex_index) v: u32, @builtin(instance_index) i: u32) -> DropOut {
    let d = drops[i];
    let at = d.pos_rad_stretch.xy;
    let radius = d.pos_rad_stretch.z;
    let stretch = d.pos_rad_stretch.w;
    let tail = d.tail_seed_full.xy;
    let q = quad_corner(v) * 1.3;
    let reach = REACH * radius;
    let offset = (q + tail * max(dot(q, tail), 0.0) * (stretch - 1.0)) * reach;
    let p = at + offset;
    var out: DropOut;
    out.pos = vec4<f32>(p.x / g.timing.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
    out.d = offset / max(radius, 1e-6);
    out.glass = p;
    out.id = i;
    return out;
}

@fragment
fn fs_drop(o: DropOut) -> @location(0) vec4<f32> {
    let d = drops[o.id];
    let radius = d.pos_rad_stretch.z;
    let stretch = d.pos_rad_stretch.w;
    let tail = d.tail_seed_full.xy;
    let seed = d.tail_seed_full.z;
    let full = d.tail_seed_full.w;
    let wide = textureSampleLevel(noise_tex, rep, o.glass * 1.5 + vec2<f32>(seed * 0.01), 0.0).xy;
    let fine = textureSampleLevel(noise_tex, rep, o.glass * 5.1, 0.0).xy;
    var e = o.d + wide * 0.11 + fine * 0.04;
    let back = dot(e, tail);
    if (back > 0.0) {
        let side = e - tail * back;
        e = tail * back / stretch + side * (1.0 + 0.55 * (stretch - 1.0) * clamp(back / stretch, 0.0, 1.0));
    }
    let q = dot(e, e) / (REACH * REACH);
    if (q >= 1.0) {
        discard;
    }
    let w = (1.0 - q) * (1.0 - q);
    let rise = 0.30 * full * radius * GLASS / (1.0 + 0.16 * radius * GLASS);
    return vec4<f32>(w, w * rise, 0.0, 0.0);
}

// ---------------------------------------------------------------------------
// Pass 3..6: cs_height, cs_slopes, cs_spread_x, cs_spread_y
// ---------------------------------------------------------------------------
@compute @workgroup_size(8, 8, 1)
fn cs_height(@builtin(global_invocation_id) id: vec3<u32>) {
    let n_u = textureDimensions(dst_tex);
    if (id.x >= n_u.x || id.y >= n_u.y) {
        return;
    }
    let n = vec2<f32>(n_u);
    let uv = (vec2<f32>(id.xy) + vec2<f32>(0.5)) / n;
    let q = along_gravity(uv * vec2<f32>(g.timing.x, 1.0));
    let s = textureSampleLevel(film_tex, smp, uv, 0.0) * g.misc.x;
    var h = 0.0;
    var wet = 0.0;
    let rough = 0.115 * smoothstep(0.10, 0.50, s.r) + 0.012;
    let time = g.timing.z;
    if (s.r > 0.002) {
        let a = textureSampleLevel(noise_tex, rep, vec2<f32>(q.x * 0.95, q.y * 0.36 - time * 0.42), 0.0).x;
        let b = textureSampleLevel(noise_tex, rep, vec2<f32>(q.x * 2.3 + 0.4, q.y * 0.95 - time * 1.15), 0.0).y;
        h = s.r * (1.0 + 0.40 * a + 0.16 * b);
        wet = smoothstep(0.01, 0.07, s.r);
    }
    let f = textureLoad(field_tex, vec2<i32>(id.xy), 0).xy;
    if (f.x > 0.3) {
        let c = clamp((sqrt(min(f.x, 1.0)) - 0.609375) / 0.390625, 0.0, 1.0);
        h = h + f.y / f.x * c;
        wet = max(wet, smoothstep(0.0, 0.08, c));
    }
    textureStore(dst_tex, vec2<i32>(id.xy), vec4<f32>(h, wet, s.g, rough));
}

@compute @workgroup_size(8, 8, 1)
fn cs_slopes(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = vec2<i32>(textureDimensions(dst_tex));
    let i = vec2<i32>(id.xy);
    if (i.x >= n.x || i.y >= n.y) {
        return;
    }
    let mm = GLASS / f32(n.y);
    let m = textureLoad(field_tex, i, 0);
    let l = textureLoad(field_tex, max(i - vec2<i32>(1, 0), vec2<i32>(0)), 0).r;
    let r = textureLoad(field_tex, min(i + vec2<i32>(1, 0), n - vec2<i32>(1)), 0).r;
    let u = textureLoad(field_tex, max(i - vec2<i32>(0, 1), vec2<i32>(0)), 0).r;
    let d = textureLoad(field_tex, min(i + vec2<i32>(0, 1), n - vec2<i32>(1)), 0).r;
    let s = vec2<f32>(r - l, d - u) / (2.0 * mm);
    let mist = 0.34 * m.b * m.b * (1.0 - m.g);
    let w = m.g + mist;
    textureStore(dst_tex, i, vec4<f32>(s * m.g, (dot(s, s) + 2.0 * m.a * m.a) * m.g + mist * 0.012, w));
}

fn spread_pass(id: vec2<u32>, axis: vec2<f32>) -> vec4<f32> {
    let n = vec2<f32>(textureDimensions(dst_tex));
    let uv = (vec2<f32>(id) + vec2<f32>(0.5)) / n;
    let sigma = max(g.optics.y * n.y, 0.5);
    var sum = textureSampleLevel(field_tex, smp, uv, 0.0);
    var weight = 1.0;
    for (var k = 0; k < 4; k = k + 1) {
        let a = f32(k) * 2.0 + 1.0;
        let wa = exp(-0.5 * a * a / (sigma * sigma));
        let wb = exp(-0.5 * (a + 1.0) * (a + 1.0) / (sigma * sigma));
        let w = wa + wb;
        let o = axis * (a + wb / w) / n;
        sum = sum + w * (textureSampleLevel(field_tex, smp, uv + o, 0.0) + textureSampleLevel(field_tex, smp, uv - o, 0.0));
        weight = weight + 2.0 * w;
    }
    return sum / weight;
}

@compute @workgroup_size(8, 8, 1)
fn cs_spread_x(@builtin(global_invocation_id) id: vec3<u32>) {
    let dims = textureDimensions(dst_tex);
    if (id.x >= dims.x || id.y >= dims.y) {
        return;
    }
    textureStore(dst_tex, vec2<i32>(id.xy), spread_pass(id.xy, vec2<f32>(1.0, 0.0)));
}

@compute @workgroup_size(8, 8, 1)
fn cs_spread_y(@builtin(global_invocation_id) id: vec3<u32>) {
    let dims = textureDimensions(dst_tex);
    if (id.x >= dims.x || id.y >= dims.y) {
        return;
    }
    textureStore(dst_tex, vec2<i32>(id.xy), spread_pass(id.xy, vec2<f32>(0.0, 1.0)));
}

// ---------------------------------------------------------------------------
// Pass 7: cs_shrink (mip pyramid) and Pass 8: cs_lens (composition)
// ---------------------------------------------------------------------------

@compute @workgroup_size(8, 8, 1)
fn cs_shrink(@builtin(global_invocation_id) id: vec3<u32>) {
    let n_u = textureDimensions(dst_tex);
    if (id.x >= n_u.x || id.y >= n_u.y) {
        return;
    }
    let uv = (vec2<f32>(id.xy) + vec2<f32>(0.5)) / vec2<f32>(n_u);
    let e = vec2<f32>(0.75) / vec2<f32>(textureDimensions(image_tex));
    var sum = vec3<f32>(0.0);
    for (var k = 0; k < 4; k = k + 1) {
        let off = vec2<f32>(f32(k & 1), f32(k >> 1)) * 2.0 - vec2<f32>(1.0);
        sum = sum + min(textureSampleLevel(image_tex, smp, uv + e * off, 0.0).rgb, vec3<f32>(60.0));
    }
    textureStore(dst_tex, vec2<i32>(id.xy), vec4<f32>(sum * 0.25, 1.0));
}

fn smooth_level(uv: vec2<f32>, level: f32) -> vec3<f32> {
    let n = vec2<f32>(textureDimensions(blurred_tex, i32(level)));
    let p = uv * n - vec2<f32>(0.5);
    let i = floor(p);
    let f = p - i;
    let f2 = f * f;
    let f3 = f2 * f;
    let w0 = (vec2<f32>(1.0) - 3.0 * f + 3.0 * f2 - f3) / 6.0;
    let w1 = (vec2<f32>(4.0) - 6.0 * f2 + 3.0 * f3) / 6.0;
    let w3 = f3 / 6.0;
    let g0 = w0 + w1;
    let g1 = vec2<f32>(1.0) - g0;
    let a = (i - vec2<f32>(0.5) + w1 / g0) / n;
    let b = (i + vec2<f32>(1.5) + w3 / g1) / n;
    let c00 = textureSampleLevel(blurred_tex, smp, a, level).rgb;
    let c10 = textureSampleLevel(blurred_tex, smp, vec2<f32>(b.x, a.y), level).rgb;
    let c01 = textureSampleLevel(blurred_tex, smp, vec2<f32>(a.x, b.y), level).rgb;
    let c11 = textureSampleLevel(blurred_tex, smp, b, level).rgb;
    return (c00 * g0.x + c10 * g1.x) * g0.y + (c01 * g0.x + c11 * g1.x) * g1.y;
}

@compute @workgroup_size(8, 8, 1)
fn cs_lens(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = cam.out_size.xy;
    if (f32(id.x) >= size.x || f32(id.y) >= size.y) {
        return;
    }
    let uv = (vec2<f32>(id.xy) + vec2<f32>(0.5)) / size;
    let clear = textureLoad(image_tex, vec2<i32>(id.xy), 0).rgb;
    let s = textureSampleLevel(field_tex, smp, uv, 0.0);
    var wet = s.w;
    let air = above_water(uv);
    if (wet > 0.003 && air < 0.004 && g.optics.z > 0.5) {
        let l = eval_waterline(uv, size.y);
        wet = wet * smoothstep(l.top, l.top + 0.013 * size.y, l.x);
    }
    if (wet < 0.003) {
        textureStore(dst_tex, vec2<i32>(id.xy), vec4<f32>(clear, 1.0));
        return;
    }

    // Thin prism: the view bends by (n - 1) times the slope toward the thicker side.
    let slope = s.xy / s.w;
    let turn = 0.333 * slope;
    let sigma = 0.333 * sqrt(max(s.z / s.w - dot(slope, slope), 0.0) * 0.5);
    let field_of_view = vec2<f32>(length(cam.ray_right.xyz), length(cam.ray_down.xyz));
    var at = vec2<f32>(1.0) - abs(vec2<f32>(1.0) - abs(uv + turn / max(field_of_view, vec2<f32>(1e-4))));
    if (g.optics.z > 0.5) {
        let there = above_water(at);
        if (there < 0.0016) {
            at = mix(uv, at, clamp((air - 0.0016) / max(air - there, 1e-5), 0.0, 1.0));
        }
    }
    let max_lod = max(g.misc.y, 0.0);
    let lod = clamp(log2(2.0 * sigma / max(field_of_view.y, 1e-4) * size.y + 1.0), 0.0, max_lod);
    var seen = vec3<f32>(0.0);
    if (lod < 1.0) {
        seen = mix(textureSampleLevel(image_tex, smp, at, 0.0).rgb, smooth_level(at, 0.0), lod);
    } else {
        let l = floor(lod - 1.0);
        seen = mix(smooth_level(at, l), smooth_level(at, min(l + 1.0, max_lod)), lod - 1.0 - l);
    }
    seen = seen * (1.0 - 0.25 * smoothstep(0.1, 0.6, s.z / s.w));

    let dir = normalize(
        cam.ray_corner.xyz
            + cam.ray_right.xyz * (uv.x + turn.x / max(field_of_view.x, 1e-4))
            + cam.ray_down.xyz * (uv.y + turn.y / max(field_of_view.y, 1e-4)),
    );
    let wide = sigma * sigma + 0.000018;
    let off = 2.0 * (1.0 - dot(dir, cam.sun.xyz));
    let glare = exp(-0.5 * off / wide) / (6.2831853 * wide);
    let glare_k = cam.sunlight.w;
    seen = seen + cam.sunlight.rgb * (g.optics.w * (glare_k * (1.0 - exp(-glare / max(glare_k * 6.0, 1e-5))) + 0.015 * glare));
    textureStore(dst_tex, vec2<i32>(id.xy), vec4<f32>(mix(clear, seen, min(wet, 1.0)), 1.0));
}
