// SPDX-License-Identifier: MPL-2.0
#define_import_path regia::fog

// Exponential height fog (Hoffman & Preetham GDC 2002 / Filament atmospheric notes).
// params = (density, height_falloff, base_height, enabled)
// or, linear distance fog (`FogMode::Linear`, ADR-11442):
// params = (1 / (end - start), start, 0, 2 when enabled, 3 when airless)
// or, underwater Beer-Lambert medium (`UnderwaterFog`, ADR-14253):
// params = (extinction_r, extinction_g, extinction_b, 4 when enabled)
// color  = (r, g, b, sky_inscatter)

// The linear band's amount `clamp((d - start) / (end - start), 0, 1)`; the CPU mirror is
// `fog::linear_fog_amount_packed`.
fn linear_fog_amount(distance: f32, params: vec4<f32>) -> f32 {
    return clamp((distance - params.y) * params.x, 0.0, 1.0);
}

// True when `params` holds an enabled linear band (`GPU_FOG_LINEAR_FLAG` or `GPU_FOG_LINEAR_AIRLESS_FLAG`).
fn fog_is_linear(params: vec4<f32>) -> bool {
    return params.w > 1.5 && params.w < 3.5;
}

// True when `params` holds an enabled linear band that also fogs the sky (`GPU_FOG_LINEAR_FLAG`).
fn fog_linear_fogs_sky(params: vec4<f32>) -> bool {
    return params.w > 1.5 && params.w < 2.5;
}

// True when `params` holds an active underwater medium (`GPU_FOG_UNDERWATER_FLAG`, ADR-14253).
fn fog_is_underwater(params: vec4<f32>) -> bool {
    return params.w > 3.5;
}

// Per-channel Beer-Lambert transmittance `exp(-extinction * d)` for underwater views (ADR-14253).
// CPU mirror: `fog::underwater_transmittance_packed`.
fn underwater_transmittance(distance: f32, params: vec4<f32>) -> vec3<f32> {
    return exp(-max(params.xyz, vec3<f32>(0.0)) * max(distance, 0.0));
}

fn fog_factor(distance: f32, world_y: f32, params: vec4<f32>) -> f32 {
#ifdef FORWARD_TRIM
#ifdef FORWARD_LITE_LOW
    if (params.w < 0.5 || distance <= 0.0) {
        return 0.0;
    }
    if (fog_is_underwater(params)) {
        let t = underwater_transmittance(distance, params);
        return clamp(1.0 - dot(t, vec3<f32>(0.2126, 0.7152, 0.0722)), 0.0, 1.0);
    }
    if (params.x <= 0.0) {
        return 0.0;
    }
    if (fog_is_linear(params)) {
        return linear_fog_amount(distance, params);
    }
    let height_density = params.x * exp(-params.y * (world_y - params.z));
    let optical = max(distance, 0.0) * max(height_density, 0.0);
    return 1.0 - exp(-optical);
#else
#ifdef FORWARD_LITE_HIGH
    if (params.w < 0.5 || distance <= 0.0) {
        return 0.0;
    }
    if (fog_is_underwater(params)) {
        let t = underwater_transmittance(distance, params);
        return clamp(1.0 - dot(t, vec3<f32>(0.2126, 0.7152, 0.0722)), 0.0, 1.0);
    }
    if (params.x <= 0.0) {
        return 0.0;
    }
    if (fog_is_linear(params)) {
        return linear_fog_amount(distance, params);
    }
    let height_density = params.x * exp(-params.y * (world_y - params.z));
    let optical = max(distance, 0.0) * max(height_density, 0.0);
    return 1.0 - exp(-optical);
#else
    // Adreno full forward shader (`FORWARD_TRIM`, not the lite tiers; ADR-12073): exponential fog as
    // before ADR-11442; linear and underwater modes draw no fog there to stay under the link limit.
    // `w` is 0 (off), 1 (exponential), 2 (linear) or 4 (underwater), so `w != 1` leaves all other
    // modes unfogged at the cost of a single test.
    if (params.w != 1.0 || params.x <= 0.0 || distance <= 0.0) {
        return 0.0;
    }
    let height_density = params.x * exp(-params.y * (world_y - params.z));
    let optical = max(distance, 0.0) * max(height_density, 0.0);
    return 1.0 - exp(-optical);
#endif
#endif
#else
    if (params.w < 0.5 || distance <= 0.0) {
        return 0.0;
    }
    if (fog_is_underwater(params)) {
        let t = underwater_transmittance(distance, params);
        return clamp(1.0 - dot(t, vec3<f32>(0.2126, 0.7152, 0.0722)), 0.0, 1.0);
    }
    if (params.x <= 0.0) {
        return 0.0;
    }
    if (fog_is_linear(params)) {
        return linear_fog_amount(distance, params);
    }
    let height_density = params.x * exp(-params.y * (world_y - params.z));
    let optical = max(distance, 0.0) * max(height_density, 0.0);
    return 1.0 - exp(-optical);
#endif
}

fn apply_fog(scene_rgb: vec3<f32>, world_pos: vec3<f32>, camera_pos: vec3<f32>, params: vec4<f32>, color: vec4<f32>) -> vec3<f32> {
    let distance = length(world_pos - camera_pos);
#ifdef FORWARD_TRIM
#ifdef FORWARD_LITE_LOW
    if (fog_is_underwater(params)) {
        let t = underwater_transmittance(distance, params);
        return mix(color.rgb, scene_rgb, t);
    }
    let t = fog_factor(distance, world_pos.y, params);
    return mix(scene_rgb, color.rgb, t);
#else
#ifdef FORWARD_LITE_HIGH
    if (fog_is_underwater(params)) {
        let t = underwater_transmittance(distance, params);
        return mix(color.rgb, scene_rgb, t);
    }
    let t = fog_factor(distance, world_pos.y, params);
    return mix(scene_rgb, color.rgb, t);
#else
    let t = fog_factor(distance, world_pos.y, params);
    return mix(scene_rgb, color.rgb, t);
#endif
#endif
#else
    if (fog_is_underwater(params)) {
        let t = underwater_transmittance(distance, params);
        return mix(color.rgb, scene_rgb, t);
    }
    let t = fog_factor(distance, world_pos.y, params);
    return mix(scene_rgb, color.rgb, t);
#endif
}
