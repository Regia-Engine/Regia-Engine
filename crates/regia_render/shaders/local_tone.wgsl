// SPDX-License-Identifier: MIT OR Apache-2.0
// Half-resolution guided filter on log luminance, then a local highlight, shadow and clarity
// adjustment. The filter is He, Sun and Tang, "Guided Image Filtering", TPAMI 2013.
//
// Ported from LightCraft (https://github.com/storytold/lightcraft, commit bb23c0d718c786d538b6de440dfb9464b9977c8e, MIT OR Apache-2.0),
// crates/gpu/src/wgsl/map.wgsl and crates/gpu/src/wgsl/finish.wgsl.
// Copyright (c) 2026 ArtCraft Team and the LightCraft contributors.
// Dual-licensed MIT OR Apache-2.0; used here under the MIT licence (see docs/ported-sources.toml).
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

struct ToneParams {
    full_size: vec2<u32>,
    half_size: vec2<u32>,
    radius: u32,
    mode: u32,
    square: u32,
    pad: u32,
    highlights: f32,
    shadows: f32,
    clarity: f32,
    eps: f32,
}

@group(0) @binding(0) var<uniform> u: ToneParams;
@group(0) @binding(1) var full_in: texture_2d<f32>;
@group(0) @binding(2) var in_a: texture_storage_2d<r32float, read>;
@group(0) @binding(3) var in_b: texture_storage_2d<r32float, read>;
@group(0) @binding(4) var in_c: texture_storage_2d<r32float, read>;
@group(0) @binding(5) var out_a: texture_storage_2d<r32float, write>;
@group(0) @binding(6) var out_b: texture_storage_2d<r32float, write>;
@group(0) @binding(7) var color_out: texture_storage_2d<rgba16float, write>;

fn luma(rgb: vec3<f32>) -> f32 {
    return dot(max(rgb, vec3<f32>(0.0)), vec3<f32>(0.2126, 0.7152, 0.0722));
}

fn log_luma(rgb: vec3<f32>) -> f32 {
    return log2(max(luma(rgb), 1e-7) / 0.18);
}

fn smooth_step(e0: f32, e1: f32, x: f32) -> f32 {
    let t = clamp((x - e0) / (e1 - e0), 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

// WGSL passes no storage texture as a function argument, so the half-resolution reads pick
// their texture by index: 0 is `in_a`, anything else `in_b`.
//
// Every `textureLoad` coordinate is `vec2<i32>`. Naga's SPIR-V image bounds check builds a
// vector of ones from an i32 constant and types that vector as the coordinate. A `vec2<u32>`
// coordinate becomes `OpConstantComposite %v2uint %int_1 %int_1`, which spirv-val rejects.
fn load_half(which: u32, p: vec2<u32>) -> f32 {
    let q = vec2<i32>(p);
    if which == 0u {
        return textureLoad(in_a, q).x;
    }
    return textureLoad(in_b, q).x;
}

fn sample_half(which: u32, fx: u32, fy: u32) -> f32 {
    let x = f32(fx) * 0.5;
    let y = f32(fy) * 0.5;
    let hw = u.half_size.x;
    let hh = u.half_size.y;
    let x0 = min(u32(floor(x)), hw - 1u);
    let y0 = min(u32(floor(y)), hh - 1u);
    let x1 = min(x0 + 1u, hw - 1u);
    let y1 = min(y0 + 1u, hh - 1u);
    let tx = clamp(x - f32(x0), 0.0, 1.0);
    let ty = clamp(y - f32(y0), 0.0, 1.0);
    let v00 = load_half(which, vec2<u32>(x0, y0));
    let v10 = load_half(which, vec2<u32>(x1, y0));
    let v01 = load_half(which, vec2<u32>(x0, y1));
    let v11 = load_half(which, vec2<u32>(x1, y1));
    let v0 = v00 + (v10 - v00) * tx;
    let v1 = v01 + (v11 - v01) * tx;
    return v0 + (v1 - v0) * ty;
}

@compute @workgroup_size(8, 8, 1)
fn cs_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    if u.mode == 5u {
        if gid.x >= u.full_size.x || gid.y >= u.full_size.y {
            return;
        }
        let rgb = textureLoad(full_in, vec2<i32>(gid.xy), 0).rgb;
        let logl = log_luma(rgb);
        let base = sample_half(0u, gid.x, gid.y);
        var clar = 0.0;
        if u.clarity != 0.0 {
            clar = sample_half(1u, gid.x, gid.y);
        }
        let ws = 1.0 - smooth_step(-4.8, 0.3, base);
        let wh = smooth_step(-1.0, 2.8, base);
        var delta = u.shadows * 1.7 * ws * sqrt(ws) + u.highlights * 1.7 * wh;
        if u.clarity != 0.0 {
            let det = clamp(logl - clar, -2.5, 2.5);
            let mid = exp(-(base / 3.2) * (base / 3.2));
            delta += u.clarity * 0.85 * det * (0.35 + 0.65 * mid);
        }
        let out = rgb * exp2(delta);
        let a = textureLoad(full_in, vec2<i32>(gid.xy), 0).a;
        textureStore(color_out, gid.xy, vec4<f32>(out, a));
        return;
    }

    if gid.x >= u.half_size.x || gid.y >= u.half_size.y {
        return;
    }
    let p = gid.xy;

    if u.mode == 0u {
        var s = 0.0;
        var n = 0.0;
        for (var dy = 0u; dy < 2u; dy++) {
            for (var dx = 0u; dx < 2u; dx++) {
                let fx = min(gid.x * 2u + dx, u.full_size.x - 1u);
                let fy = min(gid.y * 2u + dy, u.full_size.y - 1u);
                s += log_luma(textureLoad(full_in, vec2<i32>(i32(fx), i32(fy)), 0).rgb);
                n += 1.0;
            }
        }
        textureStore(out_a, p, vec4<f32>(s / n, 0.0, 0.0, 0.0));
        return;
    }

    if u.mode == 1u || u.mode == 2u {
        let r = i32(u.radius);
        let horiz = u.mode == 1u;
        let limit = i32(select(u.half_size.y, u.half_size.x, horiz));
        var s = 0.0;
        let inv = 1.0 / f32(2 * r + 1);
        for (var k = -r; k <= r; k++) {
            let base = i32(select(gid.y, gid.x, horiz));
            let c = u32(clamp(base + k, 0, limit - 1));
            let coord = vec2<u32>(select(gid.x, c, horiz), select(c, gid.y, horiz));
            var v = textureLoad(in_a, vec2<i32>(coord)).x;
            if u.square != 0u {
                v = v * v;
            }
            s += v;
        }
        textureStore(out_a, p, vec4<f32>(s * inv, 0.0, 0.0, 0.0));
        return;
    }

    if u.mode == 3u {
        let mean = textureLoad(in_a, vec2<i32>(p)).x;
        let corr = textureLoad(in_b, vec2<i32>(p)).x;
        let v = max(corr - mean * mean, 0.0);
        let a = v / (v + u.eps);
        let b = mean * (1.0 - a);
        textureStore(out_a, p, vec4<f32>(a, 0.0, 0.0, 0.0));
        textureStore(out_b, p, vec4<f32>(b, 0.0, 0.0, 0.0));
        return;
    }

    if u.mode == 4u {
        let a = textureLoad(in_a, vec2<i32>(p)).x;
        let b = textureLoad(in_b, vec2<i32>(p)).x;
        let src = textureLoad(in_c, vec2<i32>(p)).x;
        textureStore(out_a, p, vec4<f32>(a * src + b, 0.0, 0.0, 0.0));
        return;
    }
}
