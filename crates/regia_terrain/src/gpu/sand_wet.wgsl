// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/Zicore/swash, commit 339d120f44c268ef43c3d9b30b94b7cc63fcadc8), MIT.
// src/shaders/sand.wgsl ripple profile, flavour and Hapke moist albedo, and
// src/world/rocks/rock.wgsl wet band. Copyright (c) 2026 Zicore.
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
// Analytic two-wave ripple (wind along X at 0.08 m, wave along Z at 0.28 m).
// The multi-domain phasor blend needs a baked ripple map, which this shader does not sample.

@group(0) @binding(0) var<storage, read> input_texels: array<f32>;
@group(0) @binding(1) var<storage, read_write> output_texels: array<vec4<f32>>;

const WIND_WAVELENGTH: f32 = 0.08;
const WAVE_WAVELENGTH: f32 = 0.28;
const WIND_HEIGHT: f32 = 0.0023;
const WAVE_HEIGHT: f32 = 0.019;
const WIND_LEAN: f32 = 0.74;
const WAVE_LEAN: f32 = 0.55;
const CORAL_DRY: vec3<f32> = vec3<f32>(0.58, 0.52, 0.42);
const ROCK_DRY: vec3<f32> = vec3<f32>(0.22, 0.20, 0.18);
const ROCK_BLACK: vec3<f32> = vec3<f32>(0.02, 0.018, 0.016);
const ROCK_GREEN: vec3<f32> = vec3<f32>(0.04, 0.07, 0.03);
const ROCK_BAND_M: f32 = 0.25;

fn moist_channel(dry: f32, path: f32) -> f32 {
    let g = (1.0 - dry) / (1.0 + dry);
    let base = max(1.0 - g * g, 1e-6);
    let w = pow(base, path);
    let h = sqrt(1.0 - w);
    return (1.0 - h) / (1.0 + h);
}

fn moist(dry: vec3<f32>, path: f32) -> vec3<f32> {
    return vec3<f32>(
        moist_channel(dry.x, path),
        moist_channel(dry.y, path),
        moist_channel(dry.z, path),
    );
}

fn moist_path(wetness: f32) -> f32 {
    let w = clamp(wetness, 0.0, 1.0);
    if (w <= 0.5) {
        return 1.0 + 0.8 * (w / 0.5);
    }
    return 1.8 + 1.7 * ((w - 0.5) / 0.5);
}

fn ripple_profile(phase: f32, sharp: f32, flavour: f32) -> vec2<f32> {
    let lean = mix(WIND_LEAN, WAVE_LEAN, clamp(flavour, 0.0, 1.0));
    let a = -lean * sharp;
    let q = phase + a * cos(phase);
    let height = 0.5 * cos(q);
    let slope = -0.5 * sin(q) * (1.0 - a * sin(phase));
    return vec2<f32>(height, slope);
}

fn ripple_flavour(y: f32, sea_level: f32) -> f32 {
    let depth = sea_level + 0.06 - y;
    if (depth <= 0.0) {
        return 0.0;
    }
    return 0.51 + 0.49 * smoothstep(0.0, 0.7, depth);
}

fn wave_slope(x: f32, z: f32, dir: vec2<f32>, wavelength: f32, height: f32, flavour: f32) -> vec2<f32> {
    let k = 6.2831855 / wavelength;
    let phase = k * dot(vec2<f32>(x, z), dir);
    let dh = ripple_profile(phase, 1.0, flavour).y;
    let scale = height * dh * k;
    return dir * scale;
}

fn ripple_normal(x: f32, z: f32, y: f32, sea_level: f32) -> vec3<f32> {
    let flavour = ripple_flavour(y, sea_level);
    let wind = wave_slope(x, z, vec2<f32>(1.0, 0.0), WIND_WAVELENGTH, WIND_HEIGHT, 0.0);
    let wave = wave_slope(x, z, vec2<f32>(0.0, 1.0), WAVE_WAVELENGTH, WAVE_HEIGHT, 1.0);
    let slope = mix(wind, wave, flavour);
    return normalize(vec3<f32>(-slope.x, 1.0, -slope.y));
}

fn rock_color(dry: vec3<f32>, wetness: f32, y: f32, water_y: f32) -> vec3<f32> {
    let w = clamp(wetness, 0.0, 1.0);
    let soaked = mix(dry, ROCK_BLACK, w);
    let band = (1.0 - smoothstep(0.0, ROCK_BAND_M, abs(y - water_y))) * w;
    return mix(soaked, ROCK_GREEN, band);
}

fn shade_texel(x: f32, z: f32, y: f32, wet: f32, water_y: f32, kind: f32) -> vec4<f32> {
    if (kind < 0.5) {
        let alb = moist(CORAL_DRY, moist_path(wet));
        let n = ripple_normal(x, z, y, water_y);
        return vec4<f32>(alb, n.y);
    }
    return vec4<f32>(rock_color(ROCK_DRY, wet, y, water_y), wet);
}

@compute @workgroup_size(64)
fn sand_wet_main(@builtin(global_invocation_id) id: vec3<u32>) {
    let count = arrayLength(&output_texels);
    if (id.x >= count) {
        return;
    }
    let base = id.x * 6u;
    if (base + 5u >= arrayLength(&input_texels)) {
        return;
    }
    let x = input_texels[base];
    let z = input_texels[base + 1u];
    let y = input_texels[base + 2u];
    let wet = input_texels[base + 3u];
    let water_y = input_texels[base + 4u];
    let kind = input_texels[base + 5u];
    output_texels[id.x] = shade_texel(x, z, y, wet, water_y, kind);
}
