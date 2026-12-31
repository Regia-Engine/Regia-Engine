// SPDX-License-Identifier: MPL-2.0
// Polar shadow row rasterizer: projects occluder segments into one row per shadowed light.
// Hardware depth testing (Depth32Float, Less) keeps the nearest normalized distance per column.

const PI: f32 = 3.14159265358979323846;
const TAU: f32 = 6.28318530717958647692;

struct ShadowParams {
    row_count: f32,
    shadow_res: f32,
    _pad0: f32,
    _pad1: f32,
}

@group(0) @binding(0) var<uniform> params: ShadowParams;

struct SegmentIn {
    @location(0) p0: vec2<f32>,
    @location(1) p1: vec2<f32>,
    @location(2) u_range: vec2<f32>,
    @location(3) radius: f32,
    @location(4) row: u32,
}

struct ShadowOut {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) p0: vec2<f32>,
    @location(1) @interpolate(flat) p1: vec2<f32>,
    @location(2) @interpolate(flat) radius: f32,
}

struct ShadowFragOut {
    @location(0) distance: vec4<f32>,
    @builtin(frag_depth) depth: f32,
}

fn corner(index: u32) -> vec2<f32> {
    switch index {
        case 1u: { return vec2<f32>(1.0, 0.0); }
        case 2u, 4u: { return vec2<f32>(1.0, 1.0); }
        case 5u: { return vec2<f32>(0.0, 1.0); }
        default: { return vec2<f32>(0.0, 0.0); }
    }
}

@vertex
fn vs_shadow(@builtin(vertex_index) vertex: u32, seg: SegmentIn) -> ShadowOut {
    let c = corner(vertex);
    // Pad horizontally by 0.75 columns so thin segments cannot slip between column centers;
    // the fragment shader evaluates the exact ray-segment intersection.
    let pad = 0.75 / max(params.shadow_res, 1.0);
    let u0 = clamp(seg.u_range.x - pad, 0.0, 1.0);
    let u1 = clamp(seg.u_range.y + pad, 0.0, 1.0);
    let u = mix(u0, u1, c.x);
    let ndc_x = u * 2.0 - 1.0;

    // Row `row` covers framebuffer y in [row, row + 1]. NDC y = +1 is row 0 (top).
    let rows = max(params.row_count, 1.0);
    let v0 = f32(seg.row) / rows;
    let v1 = f32(seg.row + 1u) / rows;
    let v = mix(v0, v1, c.y);
    let ndc_y = 1.0 - v * 2.0;

    return ShadowOut(
        vec4<f32>(ndc_x, ndc_y, 0.0, 1.0),
        seg.p0,
        seg.p1,
        seg.radius,
    );
}

fn cross2(a: vec2<f32>, b: vec2<f32>) -> f32 {
    return a.x * b.y - a.y * b.x;
}

@fragment
fn fs_shadow(in: ShadowOut) -> ShadowFragOut {
    let u = in.position.x / max(params.shadow_res, 1.0);
    let angle = u * TAU - PI;
    let dir = vec2<f32>(cos(angle), sin(angle));
    let edge = in.p1 - in.p0;
    let denom = cross2(dir, edge);
    if abs(denom) < 1.0e-6 {
        discard;
    }
    let s = cross2(in.p0, dir) / denom;
    if s < -1.0e-4 || s > 1.0 + 1.0e-4 {
        discard;
    }
    let t = cross2(in.p0, edge) / denom;
    if !(in.radius > 0.0) || t <= 0.0 {
        discard;
    }
    let d_norm = t / in.radius;
    if d_norm >= 1.0 {
        discard;
    }
    return ShadowFragOut(vec4<f32>(d_norm, 0.0, 0.0, 1.0), d_norm);
}
