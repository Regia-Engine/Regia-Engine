// SPDX-License-Identifier: MPL-2.0
// Moment-based order-independent transparency (`crate::oit_moments`, ADR-10993; Münstermann,
// Krumpen, Klein and Peters, "Moment-based order-independent transparency", 2018). Our own code
// from the paper's equations; `crate::oit_moments` is the same arithmetic on the CPU.
//
// Three passes over the same translucent fragments, in any order:
// 1. `fs_moments`: optical depth and its depth moments, summed (32-bit float blending).
// 2. `fs_shade`: each fragment once, weighted by the transmittance the moments give in front of
//    it; a fragment behind opaque layers is skipped and counted.
// 3. `fs_through` multiplies the image by the exact total transmittance, `fs_resolve` adds the
//    normalized covered light and the additive light.
//
// The fragments here are screen-space quads (`crate::oit_moments::gpu`); the frame's forward
// variant takes the same functions.

// BEGIN oit moments library: the same text in `lab_forward.wgsl` (test `the_moments_library_is_one_text`).
// `crate::oit_moments` constants.
const OIT_MOMENT_BIAS: f32 = 5.0e-7;
const OIT_BIAS_MOMENTS: vec4<f32> = vec4<f32>(0.0, 1.0 / 3.0, 0.0, 1.0 / 5.0);
const OIT_OVERESTIMATION: f32 = 0.25;
const OIT_EARLY_OUT_TRANSMITTANCE: f32 = 1.0 / 255.0;
const OIT_MIN_TRANSMITTANCE: f32 = 1.0e-6;
const OIT_MIN_OPTICAL_DEPTH: f32 = 1.0e-6;
const OIT_BIG: f32 = 1.0e30;

// The weight of support point `k` of a three-point distribution with points k, m, n and
// normalized moments b1, b2 (the Vandermonde system of the first three moments). A point at
// infinity (|m| or |n| >= OIT_BIG) carries no weight and leaves the two-point limit.
fn oit_point_weight(k: f32, m: f32, n: f32, b1: f32, b2: f32) -> f32 {
    if (abs(m) >= OIT_BIG) {
        return (b1 - n) / (k - n);
    }
    if (abs(n) >= OIT_BIG) {
        return (b1 - m) / (k - m);
    }
    return (m * n - b1 * (m + n) + b2) / ((k - m) * (k - n));
}

// `crate::oit_moments::fraction_in_front`: the share of the optical depth in front of warped
// depth `z`, given the normalized moments b1..b4.
fn oit_fraction_in_front(moments: vec4<f32>, z: f32) -> f32 {
    let b = moments * (1.0 - OIT_MOMENT_BIAS) + OIT_BIAS_MOMENTS * OIT_MOMENT_BIAS;
    // Hankel matrix B = L D L^T.
    let d22 = max(b.y - b.x * b.x, 1.0e-12);
    let l32 = (b.z - b.x * b.y) / d22;
    let d33 = max(b.w - b.y * b.y - l32 * l32 * d22, 1.0e-12);
    let y1 = z - b.x;
    let y2 = z * z - b.y - l32 * y1;
    let c2 = y2 / d33;
    let c1 = y1 / d22 - l32 * c2;
    let c0 = 1.0 - b.x * c1 - b.y * c2;
    var z1: f32;
    var z2: f32;
    if (abs(c2) > 1.0e-20) {
        let half_p = 0.5 * c1 / c2;
        let root = sqrt(max(half_p * half_p - c0 / c2, 0.0));
        z1 = -half_p - root;
        z2 = -half_p + root;
    } else if (abs(c1) > 1.0e-20) {
        z1 = -c0 / c1;
        z2 = OIT_BIG;
    } else {
        return OIT_OVERESTIMATION;
    }
    let w0 = oit_point_weight(z, z1, z2, b.x, b.y);
    var share = OIT_OVERESTIMATION * w0;
    if (z1 < z) {
        share += oit_point_weight(z1, z, z2, b.x, b.y);
    }
    if (z2 < z && abs(z2) < OIT_BIG) {
        share += oit_point_weight(z2, z, z1, b.x, b.y);
    }
    // A NaN fails both comparisons.
    if (!(share >= 0.0 && share <= 1.0)) {
        return select(OIT_OVERESTIMATION, clamp(share, 0.0, 1.0), abs(share) < OIT_BIG);
    }
    return share;
}

// Per-channel transmittance in front of warped depth `z`, from the moments (b1..b4) and the
// optical depth target (per-channel totals in rgb, b0 in alpha).
fn oit_transmittance_at(moments: vec4<f32>, optical: vec4<f32>, z: f32) -> vec3<f32> {
    if (optical.a < OIT_MIN_OPTICAL_DEPTH) {
        return vec3<f32>(1.0);
    }
    let share = oit_fraction_in_front(moments / optical.a, z);
    return exp(-share * optical.rgb);
}

// What a fragment lets through: (1 - alpha) * tint, never below OIT_MIN_TRANSMITTANCE.
fn oit_fragment_transmittance(alpha: f32, tint: vec3<f32>) -> vec3<f32> {
    return max((1.0 - clamp(alpha, 0.0, 1.0)) * clamp(tint, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(OIT_MIN_TRANSMITTANCE));
}
// END oit moments library

// ---- The quad passes (`crate::oit_moments::gpu`).

struct Params {
    // Image width, height, early-out (0 or 1), unused.
    size: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: Params;

struct QuadIn {
    // Pixel rectangle: x0, y0, x1, y1.
    @location(0) rect: vec4<f32>,
    // Straight color and alpha.
    @location(1) color: vec4<f32>,
    // Tint and the additive flag (1 additive).
    @location(2) tint: vec4<f32>,
    // Warped depth.
    @location(3) depth: vec4<f32>,
}

struct QuadOut {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) color: vec4<f32>,
    @location(1) @interpolate(flat) tint: vec4<f32>,
    @location(2) @interpolate(flat) z: f32,
}

@vertex
fn vs_quad(@builtin(vertex_index) index: u32, quad: QuadIn) -> QuadOut {
    // Two triangles: corners 0 1 2, 0 2 3.
    var corner = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0), vec2<f32>(0.0, 1.0),
    );
    let c = corner[index % 6u];
    let pixel = mix(quad.rect.xy, quad.rect.zw, c);
    let ndc = vec2<f32>(pixel.x / params.size.x * 2.0 - 1.0, 1.0 - pixel.y / params.size.y * 2.0);
    var out: QuadOut;
    out.position = vec4<f32>(ndc, 0.5, 1.0);
    out.color = quad.color;
    out.tint = quad.tint;
    out.z = quad.depth.x;
    return out;
}

struct MomentTargets {
    @location(0) moments: vec4<f32>,
    @location(1) optical: vec4<f32>,
}

@fragment
fn fs_moments(in: QuadOut) -> MomentTargets {
    var depth = vec3<f32>(0.0);
    if (in.tint.w < 0.5) {
        depth = -log(oit_fragment_transmittance(in.color.a, in.tint.rgb));
    }
    let mean = (depth.r + depth.g + depth.b) / 3.0;
    let z = in.z;
    let z2 = z * z;
    return MomentTargets(mean * vec4<f32>(z, z2, z2 * z, z2 * z2), vec4<f32>(depth, mean));
}

@group(1) @binding(0) var moments_tex: texture_2d<f32>;
@group(1) @binding(1) var optical_tex: texture_2d<f32>;
// [0]: fragments skipped by the early-out, [1]: fragments shaded.
@group(1) @binding(2) var<storage, read_write> counters: array<atomic<u32>, 2>;

struct ShadeTargets {
    @location(0) light: vec4<f32>,
    @location(1) taken: vec4<f32>,
    @location(2) added: vec4<f32>,
}

@fragment
fn fs_shade(in: QuadOut) -> ShadeTargets {
    let pixel = vec2<i32>(in.position.xy);
    let optical = textureLoad(optical_tex, pixel, 0);
    let front = oit_transmittance_at(textureLoad(moments_tex, pixel, 0), optical, in.z);
    if (params.size.z > 0.5 && all(front < vec3<f32>(OIT_EARLY_OUT_TRANSMITTANCE))) {
        atomicAdd(&counters[0], 1u);
        discard;
    }
    atomicAdd(&counters[1], 1u);
    let color = max(in.color.rgb, vec3<f32>(0.0));
    if (in.tint.w >= 0.5) {
        return ShadeTargets(vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(color * front, 0.0));
    }
    let alpha = clamp(in.color.a, 0.0, 1.0);
    let through = oit_fragment_transmittance(alpha, in.tint.rgb);
    return ShadeTargets(
        vec4<f32>(color * alpha * front, 0.0),
        vec4<f32>((1.0 - through) * front, 0.0),
        vec4<f32>(0.0),
    );
}

// ---- The composite: a full-screen triangle, two draws.

@group(2) @binding(0) var light_tex: texture_2d<f32>;
@group(2) @binding(1) var taken_tex: texture_2d<f32>;
@group(2) @binding(2) var added_tex: texture_2d<f32>;

@vertex
fn vs_full(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let x = f32((index << 1u) & 2u);
    let y = f32(index & 2u);
    return vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

// Blend (zero, source color): the image times the exact total transmittance.
@fragment
fn fs_through(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let optical = textureLoad(optical_tex, vec2<i32>(position.xy), 0);
    return vec4<f32>(exp(-optical.rgb), 1.0);
}

// Blend (one, one): the covered light, scaled so it takes exactly what the layers took, and the
// additive light.
@fragment
fn fs_resolve(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let pixel = vec2<i32>(position.xy);
    let optical = textureLoad(optical_tex, pixel, 0);
    let light = textureLoad(light_tex, pixel, 0).rgb;
    let taken = textureLoad(taken_tex, pixel, 0).rgb;
    let added = textureLoad(added_tex, pixel, 0).rgb;
    let through = exp(-optical.rgb);
    let scale = select(vec3<f32>(0.0), (vec3<f32>(1.0) - through) / max(taken, vec3<f32>(1.0e-7)), taken > vec3<f32>(1.0e-7));
    return vec4<f32>(light * scale + added, 0.0);
}

// ---- The frame's composite (`frame/oit_gpu.rs`): the image and the reactive mask.

// `crate::oit::REACTIVE_SCALE`.
const OIT_REACTIVE_SCALE: f32 = 0.9;

// The frame's moments group (`frame/oit_gpu.rs`): the forward variant's group 3 bindings 20 and 21,
// bound here at group 1.
@group(1) @binding(21) var frame_optical_tex: texture_2d<f32>;

struct FrameCompositeOut {
    @location(0) color: vec4<f32>,
    @location(1) reactive: vec4<f32>,
}

// Blend (zero, source color) on the image; the mask target is not written.
@fragment
fn fs_frame_through(@builtin(position) position: vec4<f32>) -> FrameCompositeOut {
    let optical = textureLoad(frame_optical_tex, vec2<i32>(position.xy), 0);
    return FrameCompositeOut(vec4<f32>(exp(-optical.rgb), 1.0), vec4<f32>(0.0));
}

// Blend (one, one) on the image's color; the mask holds the covered share, scaled.
@fragment
fn fs_frame_resolve(@builtin(position) position: vec4<f32>) -> FrameCompositeOut {
    let pixel = vec2<i32>(position.xy);
    let optical = textureLoad(frame_optical_tex, pixel, 0);
    let light = textureLoad(light_tex, pixel, 0).rgb;
    let taken = textureLoad(taken_tex, pixel, 0).rgb;
    let added = textureLoad(added_tex, pixel, 0).rgb;
    let through = exp(-optical.rgb);
    let scale = select(vec3<f32>(0.0), (vec3<f32>(1.0) - through) / max(taken, vec3<f32>(1.0e-7)), taken > vec3<f32>(1.0e-7));
    let covered = 1.0 - (through.r + through.g + through.b) / 3.0;
    return FrameCompositeOut(
        vec4<f32>(min(light * scale + added, vec3<f32>(6.0e4)), 0.0),
        vec4<f32>(clamp(covered, 0.0, 1.0) * OIT_REACTIVE_SCALE, 0.0, 0.0, 1.0),
    );
}
