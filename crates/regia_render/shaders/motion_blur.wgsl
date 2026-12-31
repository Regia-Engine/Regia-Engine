// SPDX-License-Identifier: MIT OR Apache-2.0
// Per-object, per-pixel motion blur along Regia Engine's velocity target with tile-based
// foreground silhouette reconstruction.
//
// Portions ported from Bevy (https://github.com/bevyengine/bevy, commit fd98063),
// crates/bevy_post_process/src/motion_blur/motion_blur.wesl, translated from WESL to naga_oil WGSL.
// Copyright (c) Bevy contributors, dual-licensed MIT OR Apache-2.0; used here under the MIT
// licence (see docs/ported-sources.toml).
//
// Original Regia Engine additions (ADR-15937):
// - Separable 16-px tile maximum (`fs_tile_max_x`, `fs_tile_max_y`) and distance-gated separable
//   neighborhood maximum (`fs_neighbor_max_x`, `fs_neighbor_max_y`), after McGuire, Hennessy,
//   Bukowski and Osman, "A Reconstruction Filter for Plausible Motion Blur", I3D 2012.
// - Per-pixel tile lookup jitter with Interleaved Gradient Noise (Jimenez, SIGGRAPH 2014) and
//   Riemann-invariant foreground scatter quadrature (`ds / (2 * r_sample)`), after Guertin,
//   McGuire and Nowrouzezahrai, "A Fast and Stable Feature-Aware Motion Blur Filter", HPG 2014.
//   Eliminates tile-boundary seams under high-speed (120-150 m/s) radial and foreground motion
//   while keeping blur radius clamped isotropically in output pixels.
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
// An object can limit its own blur (ADR-16999): its velocity alpha is `1 + code`, and `motion_at`
// scales its motion by row `code - 1` of `object_blurs`, in the tile maximum as in the gather, so a
// sharp object's true motion never picks a tile's direction. With no row in use nothing changes.

struct MotionBlurParams {
    /// Fraction of the frame the shutter is open (0.5 = 180°).
    shutter_angle: f32,
    /// Minimum samples per direction.
    samples: u32,
    /// Frame index, decorrelates the noise between frames.
    frame: u32,
    /// Longest blur (the whole exposure vector), as a fraction of the frame height.
    max_blur: f32,
    /// Near clip plane, metres.
    near: f32,
    /// `near / far`, or 0 for an infinite far plane.
    near_over_far: f32,
    /// Tile dilation reach in 16-px tiles.
    tile_reach: u32,
    /// Output colour width, pixels.
    output_width: f32,
    /// Output colour height, pixels.
    output_height: f32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

/// Output pixels per velocity tile edge (`TILE` in `motion_blur.rs`).
const TILE: i32 = 16;
/// Rows of `ObjectBlurTable` (`object_motion_blur::MAX_OBJECT_BLURS`).
const MAX_OBJECT_BLURS: u32 = 128u;

/// One motion blur limit.
struct ObjectBlurEntry {
    /// Takes a world position of the object back to before this frame's own spin.
    spin: mat4x4<f32>,
    /// Scale, 1 to scale only the object's own motion, blur weight of the spin, 1 with a spin.
    params: vec4<f32>,
}

struct ObjectBlurTable {
    /// Inverse of the jittered matrix the depth was written with.
    inv_view_proj: mat4x4<f32>,
    /// This frame's and last frame's view-projection without jitter.
    unjittered: mat4x4<f32>,
    prev_view_proj: mat4x4<f32>,
    /// x: rows in use, 0 when the velocity target has no tags.
    count: vec4<u32>,
    entries: array<ObjectBlurEntry, MAX_OBJECT_BLURS>,
}

/// Most samples per direction a long blur takes (`MotionBlur::MAX_SAMPLES`).
const MAX_SAMPLES: i32 = 16;
/// Widest gap, pixels, between the taps of a long blur before it takes more samples
/// (`MotionBlur::SAMPLE_SPACING_PX`).
const SAMPLE_SPACING: f32 = 4.0;
/// Largest tile dilation radius supported by the separable neighbor-max passes.
const MAX_TILE_REACH: i32 = 16;
/// View-space depth assigned to sky pixels (raw depth 1.0).
const SKY_DEPTH_M: f32 = 1.0e6;

@group(0) @binding(0) var screen_texture: texture_2d<f32>;
@group(0) @binding(1) var motion_vectors: texture_2d<f32>;
@group(0) @binding(2) var depth: texture_depth_2d;
@group(0) @binding(3) var texture_sampler: sampler;
@group(0) @binding(4) var<uniform> settings: MotionBlurParams;
@group(0) @binding(5) var neighbor_max: texture_2d<f32>;
@group(0) @binding(6) var<uniform> object_blurs: ObjectBlurTable;

struct FullOut {
    @builtin(position) pos: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> FullOut {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return FullOut(vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0));
}

fn interleaved_gradient_noise(pixel: vec2<f32>, frame: u32) -> f32 {
    let xy = pixel + 5.588238 * f32(frame % 64u);
    return fract(52.9829189 * fract(0.06711056 * xy.x + 0.00583715 * xy.y));
}

/// `true` unless a component is NaN or infinite (bit test: the shader may be compiled assuming
/// finite maths, which folds `x != x`).
fn finite2(v: vec2<f32>) -> bool {
    return all((bitcast<vec2<u32>>(v) << vec2<u32>(1u)) < vec2<u32>(0xff000000u));
}

fn finite4(v: vec4<f32>) -> bool {
    return all((bitcast<vec4<u32>>(v) << vec4<u32>(1u)) < vec4<u32>(0xff000000u));
}

fn uv_of(clip: vec4<f32>) -> vec2<f32> {
    let ndc = clip.xy / max(abs(clip.w), 1.0e-6);
    return vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
}

/// The motion an object blurs along, from its true motion `raw` at `uv` and its limit's row.
/// The spin and the camera's part are the motion of the pixel's world position under the spin
/// matrix alone and under the camera alone; what is left is the object's travel.
fn object_motion(raw: vec2<f32>, uv: vec2<f32>, row: u32) -> vec2<f32> {
    if row >= min(object_blurs.count.x, MAX_OBJECT_BLURS) {
        return raw;
    }
    let params = object_blurs.entries[row].params;
    let own_only = params.y > 0.5;
    let has_spin = params.w > 0.5;
    if !own_only && !has_spin {
        return raw * params.x;
    }
    let h = object_blurs.inv_view_proj * vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, depth_at(uv), 1.0);
    let world = vec4<f32>(h.xyz / h.w, 1.0);
    let now = uv_of(object_blurs.unjittered * world);
    var spin = vec2<f32>(0.0);
    if has_spin {
        spin = uv_of(object_blurs.unjittered * (object_blurs.entries[row].spin * world)) - now;
    }
    var camera = vec2<f32>(0.0);
    if own_only {
        camera = uv_of(object_blurs.prev_view_proj * world) - now;
    }
    return camera + (raw - spin - camera) * params.x + spin * params.z;
}

/// Motion vector at `uv`, zero when non-finite. A pixel of an object that limits its blur gives the
/// limited motion of its own texel, unfiltered: a neighbour's motion must not leak into it.
fn motion_at(uv: vec2<f32>) -> vec2<f32> {
    if object_blurs.count.x > 0u {
        let dims = vec2<f32>(textureDimensions(motion_vectors));
        let texel = clamp(vec2<i32>(uv * dims), vec2<i32>(0), vec2<i32>(dims) - vec2<i32>(1));
        let tagged = textureLoad(motion_vectors, texel, 0);
        if tagged.a > 1.5 {
            let limited = object_motion(tagged.rg, (vec2<f32>(texel) + 0.5) / dims, u32(tagged.a + 0.5) - 2u);
            return select(vec2<f32>(0.0), limited, finite2(limited));
        }
    }
    let m = textureSampleLevel(motion_vectors, texture_sampler, uv, 0.0).rg;
    return select(vec2<f32>(0.0), m, finite2(m));
}

/// Exposure vector in output pixels (`shutter_angle * m_uv * size`), clamped isotropically so its
/// length never exceeds `max_blur * size.y`. Returns zero for non-finite inputs without dividing
/// by zero.
fn clamped_exposure_px(m_uv: vec2<f32>, size: vec2<f32>) -> vec2<f32> {
    if !finite2(m_uv) {
        return vec2<f32>(0.0);
    }
    let v_px = settings.shutter_angle * m_uv * size;
    let len = length(v_px);
    let max_px = settings.max_blur * size.y;
    if len > max_px && len > 1.0e-6 {
        return v_px * (max_px / len);
    }
    return v_px;
}

fn depth_at(uv: vec2<f32>) -> f32 {
    let dims = vec2<f32>(textureDimensions(depth));
    let texel = clamp(vec2<i32>(uv * dims), vec2<i32>(0), vec2<i32>(dims) - vec2<i32>(1));
    return textureLoad(depth, texel, 0);
}

/// Linearises Regia Engine's standard-Z perspective depth (near 0, far 1) into metres.
fn linear_depth(raw: f32) -> f32 {
    if raw >= 1.0 {
        return SKY_DEPTH_M;
    }
    let denom = max(1.0 - raw * (1.0 - settings.near_over_far), 1.0e-6);
    return settings.near / denom;
}

/// Separable horizontal tile maximum: reduces 16 output pixels horizontally into one clamped
/// exposure vector (in output pixels) per `(tile_x, y)`.
@fragment
fn fs_tile_max_x(in: FullOut) -> @location(0) vec4<f32> {
    let out_size = vec2<f32>(settings.output_width, settings.output_height);
    let inv_out = 1.0 / max(out_size, vec2<f32>(1.0));
    let out_w = i32(settings.output_width);
    let tile_x = i32(in.pos.x);
    let y = i32(in.pos.y);
    let x0 = tile_x * TILE;
    let x1 = min(x0 + TILE, out_w);
    let uv_y = (f32(y) + 0.5) * inv_out.y;

    var best = vec2<f32>(0.0);
    var best_sq = 0.0;
    for (var x = x0; x < x1; x++) {
        let uv_x = (f32(x) + 0.5) * inv_out.x;
        let v = clamped_exposure_px(motion_at(vec2<f32>(uv_x, uv_y)), out_size);
        let sq = dot(v, v);
        if sq > best_sq {
            best = v;
            best_sq = sq;
        }
    }
    return vec4<f32>(best, 0.0, 0.0);
}

/// Separable vertical tile maximum: reduces 16 rows of `tile_x` (`motion_vectors` binding) into
/// one clamped exposure vector per 16 x 16 tile.
@fragment
fn fs_tile_max_y(in: FullOut) -> @location(0) vec4<f32> {
    let src_dims = vec2<i32>(textureDimensions(motion_vectors));
    let tx = clamp(i32(in.pos.x), 0, src_dims.x - 1);
    let ty = i32(in.pos.y);
    let y0 = ty * TILE;
    let y1 = min(y0 + TILE, src_dims.y);

    var best = vec2<f32>(0.0);
    var best_sq = 0.0;
    for (var y = y0; y < y1; y++) {
        let v = textureLoad(motion_vectors, vec2<i32>(tx, y), 0).xy;
        let sq = dot(v, v);
        if sq > best_sq {
            best = v;
            best_sq = sq;
        }
    }
    return vec4<f32>(best, 0.0, 0.0);
}

/// Separable horizontal neighbor maximum over `[-tile_reach, +tile_reach]`, distance-gated so a
/// tile only propagates into neighbors within its actual half-blur radius (plus one tile margin
/// for tile-lookup jitter).
@fragment
fn fs_neighbor_max_x(in: FullOut) -> @location(0) vec4<f32> {
    let dims = vec2<i32>(textureDimensions(motion_vectors));
    let coord = clamp(vec2<i32>(in.pos.xy), vec2<i32>(0), dims - vec2<i32>(1));
    let reach = clamp(i32(settings.tile_reach), 1, MAX_TILE_REACH);

    var best = vec2<f32>(0.0);
    var best_sq = 0.0;
    for (var dx = -reach; dx <= reach; dx++) {
        let sx = clamp(coord.x + dx, 0, dims.x - 1);
        let v = textureLoad(motion_vectors, vec2<i32>(sx, coord.y), 0).xy;
        let sq = dot(v, v);
        // Distance between the nearest pixels of the two tiles, minus one tile margin for jitter.
        let gap_tiles = max(abs(dx) - 2, 0);
        let min_half_px = f32(gap_tiles * TILE);
        if sq > best_sq && sq >= 4.0 * min_half_px * min_half_px {
            best = v;
            best_sq = sq;
        }
    }
    return vec4<f32>(best, 0.0, 0.0);
}

/// Separable vertical neighbor maximum over `[-tile_reach, +tile_reach]`, matching
/// `fs_neighbor_max_x`.
@fragment
fn fs_neighbor_max_y(in: FullOut) -> @location(0) vec4<f32> {
    let dims = vec2<i32>(textureDimensions(motion_vectors));
    let coord = clamp(vec2<i32>(in.pos.xy), vec2<i32>(0), dims - vec2<i32>(1));
    let reach = clamp(i32(settings.tile_reach), 1, MAX_TILE_REACH);

    var best = vec2<f32>(0.0);
    var best_sq = 0.0;
    for (var dy = -reach; dy <= reach; dy++) {
        let sy = clamp(coord.y + dy, 0, dims.y - 1);
        let v = textureLoad(motion_vectors, vec2<i32>(coord.x, sy), 0).xy;
        let sq = dot(v, v);
        let gap_tiles = max(abs(dy) - 2, 0);
        let min_half_px = f32(gap_tiles * TILE);
        if sq > best_sq && sq >= 4.0 * min_half_px * min_half_px {
            best = v;
            best_sq = sq;
        }
    }
    return vec4<f32>(best, 0.0, 0.0);
}

@fragment
fn fs_main(in: FullOut) -> @location(0) vec4<f32> {
    let texture_size = vec2<f32>(textureDimensions(screen_texture));
    let inv_size = 1.0 / max(texture_size, vec2<f32>(1.0));
    let frag_coords = vec2<i32>(in.pos.xy);
    let uv = in.pos.xy * inv_size;

    // The pixel's own texel, loaded directly so bilinear taps cannot pull in a neighbour's NaN.
    let base_color = textureLoad(screen_texture, frag_coords, 0);
    let raw_motion = motion_at(uv);
    let v_self = clamped_exposure_px(raw_motion, texture_size);
    let h_self = 0.5 * v_self;
    let r_self = length(h_self);
    let raw_motion_px_sq = dot(raw_motion * texture_size, raw_motion * texture_size);

    // Tile-coordinate jitter (+-0.5 tile, Guertin et al. HPG 2014) eliminates discrete tile edges
    // across high-speed radial velocity fields.
    let tile_jitter = vec2<f32>(
        interleaved_gradient_noise(vec2<f32>(frag_coords) + vec2<f32>(19.0, 41.0), settings.frame),
        interleaved_gradient_noise(vec2<f32>(frag_coords) + vec2<f32>(73.0, 11.0), settings.frame),
    ) - vec2<f32>(0.5);
    let tile_dims = vec2<f32>(textureDimensions(neighbor_max));
    let tile_coord = clamp(
        vec2<i32>(floor(in.pos.xy / f32(TILE) + tile_jitter)),
        vec2<i32>(0),
        vec2<i32>(tile_dims) - vec2<i32>(1),
    );
    let v_tile = textureLoad(neighbor_max, tile_coord, 0).xy;
    let v_dom = select(v_tile, v_self, dot(v_self, v_self) > dot(v_tile, v_tile));
    let h_dom = 0.5 * v_dom;
    let r_dom = length(h_dom);

    // Fast path: nothing in this tile's reach moved at least a pixel during the shutter.
    if r_dom < 0.5 && raw_motion_px_sq < 1.0 {
        return base_color;
    }

    let this_depth_raw = depth_at(uv);
    let z_this = linear_depth(this_depth_raw);
    let noise = interleaved_gradient_noise(vec2<f32>(frag_coords), settings.frame);

    // 1. Self / background blur along this pixel's own smooth per-pixel velocity (`h_self`).
    //    Independent of tile quantization, so smooth perspective gradients never show tile seams.
    var c_self = base_color;
    let self_active = raw_motion_px_sq >= 1.0 && r_self > 1.0e-4;
    let same_path = self_active && length(v_dom - v_self) <= 1.0;

    var fg_acc = vec4<f32>(0.0);
    var fg_alpha = 0.0;

    if self_active {
        let wanted = i32(ceil((2.0 * r_self) / (2.0 * SAMPLE_SPACING)));
        let n_self = clamp(wanted, i32(settings.samples), max(i32(settings.samples), MAX_SAMPLES));
        let ds_self = r_self / f32(n_self);
        var accumulator = vec4<f32>(0.0);
        var weight_total = 0.0;

        for (var i = -n_self; i < n_self; i++) {
            let step_px = h_self * ((f32(i) + noise) / f32(n_self));
            let sample_uv = uv + step_px * inv_size;
            if sample_uv.x < 0.0 || sample_uv.x > 1.0 || sample_uv.y < 0.0 || sample_uv.y > 1.0 {
                continue;
            }
            let sample_color = textureSampleLevel(screen_texture, texture_sampler, sample_uv, 0.0);
            if !finite4(sample_color) {
                continue;
            }
            let sample_depth_raw = depth_at(sample_uv);
            let z_sample = linear_depth(sample_depth_raw);
            let h_sample = 0.5 * clamped_exposure_px(motion_at(sample_uv), texture_size);
            let r_sample = length(h_sample);
            let step_len = length(step_px);

            var weight = 1.0;
            // Reject stationary or slower foreground objects that did not sweep over this fragment.
            if sample_depth_raw < 1.0 && z_sample < z_this {
                let cos_angle = abs(dot(step_px, h_sample)) / max(step_len * r_sample, 1.0e-6);
                let motion_similarity = clamp(cos_angle, 0.0, 1.0);
                if r_sample * motion_similarity < step_len {
                    weight = 0.0;
                }
            }
            weight_total += weight;
            accumulator += weight * sample_color;

            // When `v_dom` matches `v_self`, reuse the same taps for foreground scatter.
            if same_path && sample_depth_raw < 1.0 && r_sample >= 0.5 {
                let z_gap = z_this - z_sample;
                let z_bias = max(0.02 * z_sample, 0.03);
                let z_soft = max(0.06 * z_sample, 0.1);
                let fg = clamp((z_gap - z_bias) / z_soft, 0.0, 1.0);
                if fg > 0.0 {
                    let cos_a = abs(dot(step_px, h_sample)) / max(step_len * r_sample, 1.0e-6);
                    let dir_w = smoothstep(0.6, 0.92, cos_a);
                    let cover = clamp((r_sample - step_len) + 0.5, 0.0, 1.0);
                    let dt_w = fg * dir_w * cover * (ds_self / (2.0 * r_sample));
                    fg_acc += dt_w * sample_color;
                    fg_alpha += dt_w;
                }
            }
        }
        if weight_total > 0.0 {
            c_self = accumulator / weight_total;
        }
    }

    // 2. Foreground silhouette scatter along the tile's dominant velocity (`h_dom`).
    //    Uses Riemann-invariant quadrature weights `ds / (2 * r_sample)` so coverage depends only
    //    on the foreground object's true velocity `r_sample` and never jumps across tile edges
    //    even when `r_dom` changes from one tile to the next.
    if !same_path && r_dom >= 0.5 {
        let wanted = i32(ceil((2.0 * r_dom) / (2.0 * SAMPLE_SPACING)));
        let n_fg = clamp(wanted, i32(settings.samples), max(i32(settings.samples), MAX_SAMPLES));
        let ds_fg = r_dom / f32(n_fg);
        let fg_noise = interleaved_gradient_noise(
            vec2<f32>(frag_coords) + vec2<f32>(31.0, 53.0),
            settings.frame,
        );

        for (var i = -n_fg; i < n_fg; i++) {
            let step_px = h_dom * ((f32(i) + fg_noise) / f32(n_fg));
            let sample_uv = uv + step_px * inv_size;
            if sample_uv.x < 0.0 || sample_uv.x > 1.0 || sample_uv.y < 0.0 || sample_uv.y > 1.0 {
                continue;
            }
            let sample_depth_raw = depth_at(sample_uv);
            if sample_depth_raw >= 1.0 {
                continue;
            }
            let z_sample = linear_depth(sample_depth_raw);
            let z_gap = z_this - z_sample;
            let z_bias = max(0.02 * z_sample, 0.03);
            let z_soft = max(0.06 * z_sample, 0.1);
            let fg = clamp((z_gap - z_bias) / z_soft, 0.0, 1.0);
            if fg <= 0.0 {
                continue;
            }
            let h_sample = 0.5 * clamped_exposure_px(motion_at(sample_uv), texture_size);
            let r_sample = length(h_sample);
            if r_sample < 0.5 {
                continue;
            }
            let step_len = length(step_px);
            let cover = clamp((r_sample - step_len) + 0.5, 0.0, 1.0);
            if cover <= 0.0 {
                continue;
            }
            let cos_a = abs(dot(step_px, h_sample)) / max(step_len * r_sample, 1.0e-6);
            let dir_w = smoothstep(0.6, 0.92, cos_a);
            if dir_w <= 0.0 {
                continue;
            }
            let sample_color = textureSampleLevel(screen_texture, texture_sampler, sample_uv, 0.0);
            if !finite4(sample_color) {
                continue;
            }
            let dt_w = fg * dir_w * cover * (ds_fg / (2.0 * r_sample));
            fg_acc += dt_w * sample_color;
            fg_alpha += dt_w;
        }
    }

    if fg_alpha > 1.0e-4 {
        let c_fg = fg_acc / fg_alpha;
        return mix(c_self, c_fg, clamp(fg_alpha, 0.0, 1.0));
    }
    return c_self;
}
