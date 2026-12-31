// SPDX-License-Identifier: MPL-2.0
// Auroral curtain (ADR-16556). Standalone: no imports, no function-local struct or array
// variables (ADR-026). The host skips this pass unless the curtain is enabled, so a
// default frame never compiles or runs it.
//
// Emission is a column between two altitude shells. The 557.7 nm line peaks near 130 km,
// the 630.0 nm line near 230 km, and a faint 427.8 nm edge near 108 km. A scrolling
// sheet folds along the band; fine rays ride that sheet. Radiance is cd/m², multiplied
// by analytic Rayleigh transmittance. There is no sun-elevation switch: daylight hides
// the curtain because the sky is brighter, not because this shader turns off.

struct AuroraGpu {
    inv_view_proj: mat4x4<f32>,
    eye_time: vec4<f32>,
    band: vec4<f32>,
    march: vec4<f32>,
    green: vec4<f32>,
    red: vec4<f32>,
    blue: vec4<f32>,
    mix: vec4<f32>,
    planet: vec4<f32>,
    rayleigh: vec4<f32>,
    shells: vec4<f32>,
    peaks: vec4<f32>,
    blue_peak: vec4<f32>,
}

@group(0) @binding(0) var<uniform> u: AuroraGpu;
@group(0) @binding(1) var depth_tex: texture_depth_2d;
@group(0) @binding(2) var low_color: texture_2d<f32>;
@group(0) @binding(3) var low_samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
}

@vertex
fn vs_fullscreen(@builtin(vertex_index) id: u32) -> VsOut {
    let x = select(-1.0, 3.0, id == 1u);
    let y = select(-1.0, 3.0, id == 2u);
    return VsOut(vec4<f32>(x, y, 0.0, 1.0));
}

fn hash01(x: u32, y: u32) -> f32 {
    let n0 = x * 1664525u + y * 1013904223u;
    let n = n0 ^ (n0 >> 16u);
    return f32(n & 65535u) / 65535.0;
}

fn view_from_uv(uv: vec2<f32>) -> vec3<f32> {
    let ndc = vec2<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    let far_h = u.inv_view_proj * vec4<f32>(ndc, 1.0, 1.0);
    let near_h = u.inv_view_proj * vec4<f32>(ndc, 0.0, 1.0);
    return normalize(far_h.xyz / far_h.w - near_h.xyz / near_h.w);
}

fn sphere_far(cam: vec3<f32>, dir: vec3<f32>, radius: f32) -> f32 {
    let b = dot(cam, dir);
    let c = dot(cam, cam) - radius * radius;
    let disc = b * b - c;
    if (disc <= 0.0) {
        return -1.0;
    }
    return -b + sqrt(disc);
}

fn hits_ground(cam: vec3<f32>, dir: vec3<f32>, radius: f32) -> bool {
    let b = dot(cam, dir);
    let c = dot(cam, cam) - radius * radius;
    let disc = b * b - c;
    if (disc <= 0.0) {
        return false;
    }
    return (-b - sqrt(disc)) > 0.0;
}

fn line_density(h: f32, mu: f32, sigma: f32, weight: f32) -> f32 {
    let d = (h - mu) / sigma;
    return weight * exp(-0.5 * d * d);
}

fn emission(h_km: f32) -> vec3<f32> {
    let g = line_density(h_km, u.peaks.x, u.peaks.y, u.green.w);
    let r = line_density(h_km, u.peaks.z, u.peaks.w, u.red.w);
    let b = line_density(h_km, u.blue_peak.x, u.blue_peak.y, u.blue.w);
    return u.green.xyz * g * u.mix.x + u.red.xyz * r * u.mix.y + u.blue.xyz * b * u.mix.z;
}

fn curtain_of(p_m: vec3<f32>, time_s: f32) -> f32 {
    let horiz = p_m.xz / 1000.0;
    let dir = u.band.w;
    let to_band = vec2<f32>(sin(dir), cos(dir));
    let along_axis = vec2<f32>(cos(dir), -sin(dir));
    let center = (90.0 - abs(u.band.z)) / 90.0 * 2800.0;
    let across = dot(horiz, to_band) - center;
    let along = dot(horiz, along_axis);
    let phase = time_s * u.march.x;
    let fold = sin(along * 0.015 + phase) * 40.0;
    let delta = (across - fold) / 35.0;
    let sheet = exp(-0.5 * delta * delta);
    let rays = 0.65 + 0.35 * pow(abs(sin(along * 0.12 + phase * 2.0)), 8.0);
    return sheet * rays;
}

fn transmittance(dir: vec3<f32>) -> vec3<f32> {
    let mu = max(dir.y, u.rayleigh.w);
    let tau = u.rayleigh.xyz * u.planet.y / mu;
    return exp(-tau);
}

fn march(dir: vec3<f32>, px: vec2<u32>) -> vec3<f32> {
    let bottom_m = u.planet.x * 1000.0;
    let eye = u.eye_time.xyz;
    let cam = vec3<f32>(eye.x, bottom_m + max(eye.y, 0.0), eye.z);
    if (hits_ground(cam, dir, bottom_m)) {
        return vec3<f32>(0.0);
    }
    let t_enter = sphere_far(cam, dir, bottom_m + u.planet.z * 1000.0);
    let t_exit = sphere_far(cam, dir, bottom_m + u.planet.w * 1000.0);
    if (t_enter < 0.0 || t_exit <= t_enter) {
        return vec3<f32>(0.0);
    }
    let steps = clamp(u.march.y, 1.0, 8.0);
    let step = (t_exit - t_enter) / steps;
    let t0 = t_enter + hash01(px.x, px.y) * step;
    let trans = transmittance(dir);
    let cloud = 1.0 - clamp(u.march.z, 0.0, 1.0);
    let intensity = u.band.y;
    let dt_km = step / 1000.0;
    var rad = vec3<f32>(0.0);
    for (var i: u32 = 0u; i < 8u; i = i + 1u) {
        if (f32(i) < steps) {
            let t = t0 + f32(i) * step;
            let p = cam + dir * t;
            let alt_km = (length(p) - bottom_m) / 1000.0;
            rad = rad + emission(alt_km) * curtain_of(p, u.eye_time.w) * trans * cloud * intensity * dt_km;
        }
    }
    return max(rad, vec3<f32>(0.0)) * u.shells.x;
}

@fragment
fn fs_aurora(in: VsOut) -> @location(0) vec4<f32> {
    let div = max(u.march.w, 1.0);
    let dims_i = vec2<i32>(textureDimensions(depth_tex));
    let full_px = vec2<i32>(floor(in.pos.xy * div));
    let px = clamp(full_px, vec2<i32>(0), dims_i - vec2<i32>(1));
    // Clear is exactly 1. Geometry, including a sky dome inside the far plane, keeps
    // the colour already written. The curtain adds only on still-clear sky pixels.
    if (textureLoad(depth_tex, px, 0) < 1.0) {
        return vec4<f32>(0.0);
    }
    let low = max(vec2<f32>(u.shells.y, u.shells.z) / div, vec2<f32>(1.0));
    let dir = view_from_uv(in.pos.xy / low);
    return vec4<f32>(march(dir, vec2<u32>(px)), 1.0);
}

@fragment
fn fs_upsample(in: VsOut) -> @location(0) vec4<f32> {
    let full = max(vec2<f32>(u.shells.y, u.shells.z), vec2<f32>(1.0));
    let c = textureSample(low_color, low_samp, in.pos.xy / full);
    return vec4<f32>(c.rgb, 0.0);
}
