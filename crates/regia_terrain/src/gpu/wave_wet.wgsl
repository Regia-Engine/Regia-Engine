// SPDX-License-Identifier: MIT
// Portions ported from Wicked Engine (https://github.com/turanszkij/WickedEngine, commit d801e9eab2),
// Copyright (c) 2026 Turánszki János, MIT licence.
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
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE
// OR OTHER DEALINGS IN THE SOFTWARE.

// Wetness memory, rewritten from Wicked Engine's wetmap_updateCS.
// One thread per texel. Input xyzw is depth (m), normal.y, precipitation occlusion
// (1 = in the rain, 0 = under a roof), and the previous film. The 3x3 shadow compare
// stays in the precipitation-occlusion pass; this shader reads the resolved fraction.
// While depth is positive the film rises to the waterline fade and rain does not pull
// it back down. Deep water reaches 1 (the fade is divided by smoothstep(0, 1.4, 1)).
// The blend factors are clamped to 0..=1. The CPU twin is `wave_wet::step_point`.

struct Params {
    dt: f32,
    rain: f32,
    weather: f32,
    soften: f32,
}

@group(0) @binding(0) var<storage, read> input_texels: array<vec4<f32>>;
@group(0) @binding(1) var<storage, read_write> output_texels: array<vec4<f32>>;
@group(0) @binding(2) var<uniform> params: Params;

const DRY_BASE: f32 = 0.02;
const SHORE_EDGE: f32 = 1.4;

fn shore_cover(depth: f32, soften: f32) -> f32 {
    if (depth <= 0.0) {
        return 0.0;
    }
    let shore = clamp(exp(-depth / soften), 0.0, 1.0);
    let raw = smoothstep(0.0, SHORE_EDGE, 1.0 - shore);
    let asymptote = smoothstep(0.0, SHORE_EDGE, 1.0);
    return clamp(raw / asymptote, 0.0, 1.0);
}

fn drying_rate(normal_y: f32) -> f32 {
    let ny = clamp(normal_y, 0.0, 1.0);
    let shaped = pow(ny, 8.0);
    return DRY_BASE * (4.0 + (1.0 - 4.0) * shaped);
}

fn film(current: f32, depth: f32, normal_y: f32, occlusion: f32) -> f32 {
    var value = clamp(current, 0.0, 1.0);
    let occ = clamp(occlusion, 0.0, 1.0);
    let soften = max(params.soften, 1e-4);
    let dt = max(params.dt, 0.0);
    if (depth > 0.0) {
        value = max(value, shore_cover(depth, soften));
    } else if (params.rain > 0.0) {
        let rain_raw = smoothstep(0.0, SHORE_EDGE, sqrt(occ));
        let asymptote = smoothstep(0.0, SHORE_EDGE, 1.0);
        let rain_goal = clamp(rain_raw / asymptote, 0.0, 1.0);
        let blend = clamp(dt * 0.5, 0.0, 1.0);
        value = value + (rain_goal - value) * blend;
    } else {
        let blend = clamp(dt * drying_rate(normal_y), 0.0, 1.0);
        value = value * (1.0 - blend);
    }
    value = max(value, clamp(params.weather, 0.0, 1.0) * occ);
    return clamp(value, 0.0, 1.0);
}

@compute @workgroup_size(64)
fn wave_wet_main(@builtin(global_invocation_id) id: vec3<u32>) {
    let count = arrayLength(&output_texels);
    if (id.x >= count) {
        return;
    }
    let sample = input_texels[id.x];
    let wet = film(sample.w, sample.x, sample.y, sample.z);
    output_texels[id.x] = vec4<f32>(wet, 0.0, 0.0, 0.0);
}
