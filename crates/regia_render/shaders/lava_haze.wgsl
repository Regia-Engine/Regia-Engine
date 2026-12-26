// SPDX-License-Identifier: MPL-2.0
// Screen-space heat haze above lava (ADR-16606). A fullscreen triangle offsets the scene-linear
// colour by a scrolling value noise times the per-pixel heat weight. The weight is non-zero only
// when the view ray meets a hot column strictly before the depth hit, and the hit is not the
// crust. A fragment whose offset is under a quarter pixel is discarded so the loaded texel stays
// byte-identical.

struct Column {
    center_xz_y_r: vec4<f32>,
    height_haze: vec4<f32>,
}

struct Haze {
    inv_view_proj: mat4x4<f32>,
    eye_strength: vec4<f32>,
    screen: vec4<f32>,
    params: vec4<f32>,
    viewport: vec4<f32>,
    columns: array<Column, 32>,
}

@group(0) @binding(0) var scene_copy: texture_2d<f32>;
@group(0) @binding(1) var scene_samp: sampler;
@group(0) @binding(2) var depth_tex: texture_depth_2d;
@group(0) @binding(3) var<uniform> haze: Haze;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
}

const CRUST_EPS: f32 = 0.05;
const T_EPS: f32 = 0.001;
const Y_EPS: f32 = 0.0001;

@vertex
fn vs_main(@builtin(vertex_index) id: u32) -> VsOut {
    let x = select(-1.0, 3.0, id == 1u);
    let y = select(-1.0, 3.0, id == 2u);
    return VsOut(vec4<f32>(x, y, 0.0, 1.0));
}

fn hash_axis(x: i32, y: i32, salt: u32) -> f32 {
    var n = bitcast<u32>(x) * 374761393u ^ bitcast<u32>(y) * 668265263u ^ salt;
    n = n * 1274126177u;
    n = n ^ (n >> 16u);
    return (f32(n >> 8u) / 16777216.0) * 2.0 - 1.0;
}

fn fade(t: f32) -> f32 {
    return t * t * (3.0 - 2.0 * t);
}

fn value_noise(p: vec2<f32>, salt: u32) -> f32 {
    let x0 = i32(floor(p.x));
    let y0 = i32(floor(p.y));
    let tx = p.x - f32(x0);
    let ty = p.y - f32(y0);
    let sx = fade(tx);
    let sy = fade(ty);
    let v00 = hash_axis(x0, y0, salt);
    let v10 = hash_axis(x0 + 1, y0, salt);
    let v01 = hash_axis(x0, y0 + 1, salt);
    let v11 = hash_axis(x0 + 1, y0 + 1, salt);
    let a = v00 + (v10 - v00) * sx;
    let b = v01 + (v11 - v01) * sx;
    return a + (b - a) * sy;
}

fn world_at(uv: vec2<f32>, d: f32) -> vec3<f32> {
    let ndc = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, d, 1.0);
    let w = haze.inv_view_proj * ndc;
    return w.xyz / max(w.w, 1.0e-8);
}

fn intervals_overlap(a0: f32, a1: f32, b0: f32, b1: f32) -> bool {
    return a0 < b1 && b0 < a1;
}

fn column_weight(eye: vec3<f32>, hit: vec3<f32>, col: Column) -> f32 {
    let radius = col.center_xz_y_r.w;
    let haze_w = col.height_haze.y;
    if (haze_w <= 0.0 || radius <= 0.0) {
        return 0.0;
    }
    let center = col.center_xz_y_r.xy;
    let surface_y = col.center_xz_y_r.z;
    let height = col.height_haze.x;
    let dx = hit.x - center.x;
    let dz = hit.z - center.y;
    if (dx * dx + dz * dz <= radius * radius && abs(hit.y - surface_y) <= CRUST_EPS) {
        return 0.0;
    }
    let dir = hit - eye;
    let y0 = surface_y + CRUST_EPS + Y_EPS;
    let y1 = surface_y + height - Y_EPS;
    if (y1 <= y0) {
        return 0.0;
    }
    var yt0 = -1.0e20;
    var yt1 = 1.0e20;
    if (abs(dir.y) < 1.0e-8) {
        if (eye.y <= y0 || eye.y >= y1) {
            return 0.0;
        }
    } else {
        let ta = (y0 - eye.y) / dir.y;
        let tb = (y1 - eye.y) / dir.y;
        yt0 = min(ta, tb);
        yt1 = max(ta, tb);
    }
    let ox = eye.x - center.x;
    let oz = eye.z - center.y;
    let a = dir.x * dir.x + dir.z * dir.z;
    var ct0 = -1.0e20;
    var ct1 = 1.0e20;
    if (a < 1.0e-12) {
        if (ox * ox + oz * oz > radius * radius) {
            return 0.0;
        }
    } else {
        let b = 2.0 * (ox * dir.x + oz * dir.z);
        let c = ox * ox + oz * oz - radius * radius;
        let disc = b * b - 4.0 * a * c;
        if (disc < 0.0) {
            return 0.0;
        }
        let s = sqrt(disc);
        let inv = 0.5 / a;
        let r0 = (-b - s) * inv;
        let r1 = (-b + s) * inv;
        ct0 = min(r0, r1);
        ct1 = max(r0, r1);
    }
    let t0 = max(max(yt0, ct0), T_EPS);
    let t1 = min(min(yt1, ct1), 1.0 - T_EPS);
    if (!intervals_overlap(t0, t1, T_EPS, 1.0 - T_EPS) || t1 <= t0) {
        return 0.0;
    }
    return clamp(haze_w, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let vp = haze.viewport;
    if (frag.x < vp.x || frag.y < vp.y || frag.x >= vp.x + vp.z || frag.y >= vp.y + vp.w) {
        discard;
    }
    let uv = frag.xy * haze.screen.zw;
    let d = textureLoad(depth_tex, vec2<i32>(frag.xy), 0);
    let hit = world_at(uv, min(d, 0.999999));
    let eye = haze.eye_strength.xyz;
    var weight = 0.0;
    let n = min(u32(haze.params.y), 32u);
    for (var i = 0u; i < 32u; i = i + 1u) {
        if (i >= n) {
            break;
        }
        weight = max(weight, column_weight(eye, hit, haze.columns[i]));
    }
    let p = uv * 6.0 + vec2<f32>(haze.params.x * 0.17, haze.params.x * 0.11);
    let nx = value_noise(p, 0xA1u);
    let ny = value_noise(p, 0xB2u);
    let scale = clamp(weight, 0.0, 1.0) * clamp(haze.eye_strength.w, 0.0, 4.0) * haze.params.z;
    let offset = vec2<f32>(nx, ny) * scale;
    if (length(offset) < 0.25) {
        discard;
    }
    let sample_uv = uv + offset * haze.screen.zw;
    return textureSampleLevel(scene_copy, scene_samp, sample_uv, 0.0);
}
