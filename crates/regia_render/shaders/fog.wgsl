// SPDX-License-Identifier: MPL-2.0
#define_import_path regia::fog

// Exponential height fog (Hoffman & Preetham GDC 2002 / Filament atmospheric notes).
// params = (density, height_falloff, base_height, enabled)
// or, linear distance fog (`FogMode::Linear`, ADR-11442):
// params = (1 / (end - start), start, 0, 2 when enabled)
// color  = (r, g, b, _)

// The linear band's amount `clamp((d - start) / (end - start), 0, 1)`; the CPU mirror is
// `fog::linear_fog_amount_packed`.
fn linear_fog_amount(distance: f32, params: vec4<f32>) -> f32 {
    return clamp((distance - params.y) * params.x, 0.0, 1.0);
}

// True when `params` holds an enabled linear band (`GPU_FOG_LINEAR_FLAG`).
fn fog_is_linear(params: vec4<f32>) -> bool {
    return params.w > 1.5;
}

fn fog_factor(distance: f32, world_y: f32, params: vec4<f32>) -> f32 {
#ifdef FORWARD_TRIM
#ifdef FORWARD_LITE_LOW
    if (params.w < 0.5 || params.x <= 0.0 || distance <= 0.0) {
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
    if (params.w < 0.5 || params.x <= 0.0 || distance <= 0.0) {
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
    // before ADR-11442; a linear band draws no fog there (its terms keep the forward sets that
    // link without them from linking). `w` is exactly 0 (off), 1 (exponential) or 2 (linear)
    // (`FogSettings::params_vec4`), so `w != 1` leaves both off and linear unfogged at the cost of
    // the off test alone.
    if (params.w != 1.0 || params.x <= 0.0 || distance <= 0.0) {
        return 0.0;
    }
    let height_density = params.x * exp(-params.y * (world_y - params.z));
    let optical = max(distance, 0.0) * max(height_density, 0.0);
    return 1.0 - exp(-optical);
#endif
#endif
#else
    if (params.w < 0.5 || params.x <= 0.0 || distance <= 0.0) {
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
    let t = fog_factor(distance, world_pos.y, params);
    return mix(scene_rgb, color.rgb, t);
}
