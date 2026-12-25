// SPDX-License-Identifier: MPL-2.0
#define_import_path regia::canopy_medium

// Far-field canopy density clipmap lookup (ADR-16450, ADR-16526): reads baked Beer-Lambert
// sun transmittance T and sky visibility V from the toroidal 3D clipmap via single-tap
// hardware trilinear filtering (coarse 16 m level 1 density is leaf-area-conserving
// prefiltered in XZ during fill to remove clearing-border voxel stair-stepping) and reads
// the per-column mean leaf albedo and canopy-top sun transmittance from the 2D array, then
// evaluates the one-bounce canopy-tinted indirect term.
//
// Outer rim fade and level 0->1 blend use Euclidean XZ distance from the continuous
// (unsnapped) camera eye (`origin.xz`) with C^2 quintic smootherstep so neither the rim nor
// the level seam pops when the toroidal clipmap grid snaps by one cell while sliding.
//
// Shared by `lab_forward.wgsl` (via `#import regia::canopy_medium`) and `terrain.wgsl` /
// `grass.wgsl` / `impostor.wgsl` (spliced verbatim via `regia_render::canopy_medium_wgsl()`).
// Mirrors `regia_render::canopy_medium::CanopyMediumCpu`.

struct CanopyMediumUniform {
    // x = active levels (0, 1, or 2), y = total Y slices (32 or 64),
    // z = 1.0 when slot 0 is 4 m (two-level mode), w = 1.0 when enabled.
    ctrl: vec4<f32>,
    // Slot 0: xyz = world center (m), w = 1.0 / cell_m.
    slot0_center_inv: vec4<f32>,
    // Slot 0: x = wrap_origin_x (multiple of 128 * cell_m), y = origin_y (m),
    // z = wrap_origin_z (multiple of 128 * cell_m), w = half_xz (64 * cell_m).
    slot0_wrap_half: vec4<f32>,
    // Slot 1 (active only when ctrl.x > 1.5): xyz = world center (m), w = 1.0 / cell_m.
    slot1_center_inv: vec4<f32>,
    // Slot 1: x = wrap_origin_x, y = origin_y, z = wrap_origin_z, w = half_xz.
    slot1_wrap_half: vec4<f32>,
    // xyz = continuous (unsnapped) camera eye in local space (m), w = 1.0 when valid.
    origin: vec4<f32>,
}

struct CanopySample {
    sun_t: f32,
    sky_v: f32,
    top_t: f32,
    weight: f32,
    albedo: vec3<f32>,
}

fn canopy_sample_default() -> CanopySample {
    return CanopySample(1.0, 1.0, 1.0, 0.0, vec3<f32>(0.12, 0.22, 0.06));
}

// C^2 quintic smootherstep with e0 < e1 (avoids reversed-edge WGSL smoothstep UB).
fn canopy_smootherstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = clamp((x - e0) / max(e1 - e0, 1e-6), 0.0, 1.0);
    return t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
}

fn canopy_sample_slot(
    tv_tex: texture_3d<f32>,
    col_tex: texture_2d_array<f32>,
    samp: sampler,
    p: vec3<f32>,
    eye_xz: vec2<f32>,
    center_inv: vec4<f32>,
    wrap_half: vec4<f32>,
    slice_base: f32,
    total_slices: f32,
    layer_idx: i32,
    fade_outer: bool,
) -> CanopySample {
    let inv_cell = center_inv.w;
    if (inv_cell <= 0.0) {
        return canopy_sample_default();
    }
    let cell_m = 1.0 / inv_cell;
    let half_xz = wrap_half.w;
    let off_xz = abs(p.xz - center_inv.xz);
    let d_xz = max(off_xz.x, off_xz.y);
    let ly = (p.y - wrap_half.y) * inv_cell;
    let r_eye = length(p.xz - eye_xz);
    let r_hi = max(half_xz - 4.0 * cell_m, half_xz * 0.75);
    let r_lo = half_xz * 0.60;
    if (ly >= 31.0 || d_xz >= half_xz - 2.0 * cell_m || (fade_outer && r_eye >= r_hi)) {
        return canopy_sample_default();
    }
    let span_xz = 2.0 * half_xz;
    let u = (p.x - wrap_half.x) / span_xz;
    let w = (p.z - wrap_half.z) / span_xz;
    let v = (slice_base + clamp(ly, 0.5, 31.5)) / max(total_slices, 32.0);
    let tv = textureSampleLevel(tv_tex, samp, vec3<f32>(u, v, w), 0.0).rg;
    var fade = 0.0;
    if (fade_outer) {
        let edge_xz = canopy_smootherstep(r_lo, r_hi, r_eye);
        let edge_y = canopy_smootherstep(27.0, 30.5, ly);
        fade = 1.0 - (1.0 - edge_xz) * (1.0 - edge_y);
    }
    let sun_t = mix(tv.x, 1.0, fade);
    let sky_v = mix(tv.y, 1.0, fade);
    var col = vec4<f32>(0.12, 0.22, 0.06, 1.0);
    if (sky_v < 0.999) {
        col = textureSampleLevel(col_tex, samp, vec2<f32>(u, w), layer_idx, 0.0);
    }
    return CanopySample(sun_t, sky_v, col.a, 1.0 - fade, col.rgb);
}

// Samples the active canopy medium clipmap at `p` (local space). Returns open-sky identity
// when disabled or outside the clipmap bounds.
fn canopy_medium_sample(
    tv_tex: texture_3d<f32>,
    col_tex: texture_2d_array<f32>,
    samp: sampler,
    u: CanopyMediumUniform,
    p: vec3<f32>,
) -> CanopySample {
    if (!(u.ctrl.w > 0.5)) {
        return canopy_sample_default();
    }
    let total_slices = max(u.ctrl.y, 32.0);
    let levels = u.ctrl.x;
    let eye_xz = select(u.slot0_center_inv.xz, u.origin.xz, u.origin.w > 0.5);
    if (levels < 1.5) {
        return canopy_sample_slot(
            tv_tex,
            col_tex,
            samp,
            p,
            eye_xz,
            u.slot0_center_inv,
            u.slot0_wrap_half,
            0.0,
            total_slices,
            0,
            true,
        );
    }
    // Two levels: slot 0 is 4 m (512 m span), slot 1 is 16 m (2048 m span).
    // Blend from 60% to 85% of slot 0's half-extent (153.6..217.6 m) using continuous eye
    // distance so level 0->1 transitions never pop when the toroidal grid snaps by 4 m.
    let half0 = u.slot0_wrap_half.w;
    let inv0 = u.slot0_center_inv.w;
    let blend_lo = half0 * 0.60;
    let blend_hi = half0 * 0.85;
    let r_eye = length(p.xz - eye_xz);
    let ly0 = (p.y - u.slot0_wrap_half.y) * inv0;
    let t_xz = canopy_smootherstep(blend_lo, blend_hi, r_eye);
    let t_hi = canopy_smootherstep(27.0, 30.5, ly0);
    let t_lo = 1.0 - canopy_smootherstep(0.5, 4.5, ly0);
    let blend = 1.0 - (1.0 - t_xz) * (1.0 - t_hi) * (1.0 - t_lo);
    if (blend <= 0.0) {
        return canopy_sample_slot(
            tv_tex,
            col_tex,
            samp,
            p,
            eye_xz,
            u.slot0_center_inv,
            u.slot0_wrap_half,
            0.0,
            total_slices,
            0,
            false,
        );
    }
    let s1 = canopy_sample_slot(
        tv_tex,
        col_tex,
        samp,
        p,
        eye_xz,
        u.slot1_center_inv,
        u.slot1_wrap_half,
        32.0,
        total_slices,
        1,
        true,
    );
    if (blend >= 1.0) {
        return s1;
    }
    let s0 = canopy_sample_slot(
        tv_tex,
        col_tex,
        samp,
        p,
        eye_xz,
        u.slot0_center_inv,
        u.slot0_wrap_half,
        0.0,
        total_slices,
        0,
        false,
    );
    return CanopySample(
        mix(s0.sun_t, s1.sun_t, blend),
        mix(s0.sky_v, s1.sky_v, blend),
        mix(s0.top_t, s1.top_t, blend),
        mix(s0.weight, s1.weight, blend),
        mix(s0.albedo, s1.albedo, blend),
    );
}

// Applies sky visibility V and one-bounce canopy-tinted light to analytic sky radiance
// `sky_rad` (E_sky / pi, cd/m^2). `sun_rad` is direct sun illuminance (color * lux) and
// `sun_sin_el` is max(to_sun.y, 0.0).
fn canopy_medium_indirect(
    sky_rad: vec3<f32>,
    sun_rad: vec3<f32>,
    sun_sin_el: f32,
    s: CanopySample,
) -> vec3<f32> {
    if (s.weight <= 0.0 || s.sky_v >= 0.999) {
        return sky_rad;
    }
    let inv_pi = 0.31830988618;
    let canopy_irr_over_pi = sun_rad * (sun_sin_el * s.top_t * inv_pi) + sky_rad;
    let bounce = s.albedo * canopy_irr_over_pi;
    return mix(bounce, sky_rad, s.sky_v);
}
