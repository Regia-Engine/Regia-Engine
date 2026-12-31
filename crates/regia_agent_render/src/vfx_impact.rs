// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for high-speed velocity-inheriting VFX, bright far flashes,
//! shock-front rings with distortion edges, coordinated impact effect sets, and persistent
//! distance-LOD fire/smoke (`ADR-15935`, `book/agents/impact-vfx.md`).

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_scene::Transform;
use regia_vfx::fire_light::FireLights;
use regia_vfx::impact_fx::{
    AttachedEmitter, AttachedEmitterLinks, AttachedHeatHaze, FarFlashExposure, FarFlashSpec, FarFlashes,
    HighSpeedTrailSpec, ImpactDebrisSpec, ImpactEffectSetSpec, ImpactEjectaSpec, MAX_FAR_FLASH_RADIANCE,
    MAX_PERSISTENT_FIRE_SEATS, PersistentFireLod, PersistentFireSiteSpec, PersistentFireSites,
    ShockFrontRingSpec, ShockFrontRings, high_speed_trail_def, spawn_impact_effect_set,
};
use regia_vfx::{VfxScene, VfxView};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

fn with_reason(mut err: RpcError, reason: &str) -> RpcError {
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(reason.into()));
    }
    err
}

fn no_vfx() -> RpcError {
    with_reason(
        RpcError::new(
            protocol::UNSUPPORTED,
            "F0016",
            "no VFX scene in this app",
            "add regia_vfx::VfxPlugin so high-speed and impact VFX have a scene",
        ),
        "vfx_not_installed",
    )
}

fn bad_param(reason: &str, message: impl Into<String>) -> RpcError {
    with_reason(RpcError::invalid_params(message), reason)
}

fn required_vec3(params: &Value, field: &str) -> Result<Vec3, RpcError> {
    let value = params
        .get(field)
        .filter(|v| !v.is_null())
        .ok_or_else(|| bad_param("missing_param", format!("`{field}` is required")))?;
    parse_vec3(value, field)
}

fn optional_vec3(params: &Value, field: &str) -> Result<Option<Vec3>, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse_vec3(value, field).map(Some),
    }
}

fn parse_vec3(value: &Value, field: &str) -> Result<Vec3, RpcError> {
    let items = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| bad_param("invalid_param", format!("`{field}` must be [x, y, z]")))?;
    let mut out = [0.0f32; 3];
    for (dst, item) in out.iter_mut().zip(items) {
        let Some(f) = item.as_f64() else {
            return Err(bad_param(
                "invalid_param",
                format!("`{field}` entries must be numbers"),
            ));
        };
        if !(f.is_finite() && (f as f32).is_finite()) {
            return Err(bad_param(
                "non_finite_value",
                format!("`{field}` must hold finite numbers"),
            ));
        }
        *dst = f as f32;
    }
    Ok(Vec3::from_array(out))
}

fn optional_f32(
    params: &Value,
    field: &str,
    default: f32,
    min: f32,
    max: f32,
    range_reason: &str,
) -> Result<f32, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => {
            let Some(f) = v.as_f64() else {
                return Err(bad_param("invalid_param", format!("`{field}` must be a number")));
            };
            if !(f.is_finite() && (f as f32).is_finite()) {
                return Err(bad_param("non_finite_value", format!("`{field}` must be finite")));
            }
            let f = f as f32;
            if !(min..=max).contains(&f) {
                return Err(bad_param(
                    range_reason,
                    format!("`{field}` must be in {min}..={max}"),
                ));
            }
            Ok(f)
        }
    }
}

fn optional_u32(
    params: &Value,
    field: &str,
    default: u32,
    min: u32,
    max: u32,
    range_reason: &str,
) -> Result<u32, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => {
            let Some(n) = v.as_u64() else {
                return Err(bad_param(
                    "invalid_param",
                    format!("`{field}` must be a non-negative integer"),
                ));
            };
            let Ok(n) = u32::try_from(n) else {
                return Err(bad_param(
                    range_reason,
                    format!("`{field}` must be in {min}..={max}"),
                ));
            };
            if !(min..=max).contains(&n) {
                return Err(bad_param(
                    range_reason,
                    format!("`{field}` must be in {min}..={max}"),
                ));
            }
            Ok(n)
        }
    }
}

fn optional_u64(params: &Value, field: &str, default: u64) -> Result<u64, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_u64().ok_or_else(|| {
            bad_param(
                "invalid_param",
                format!("`{field}` must be a non-negative integer"),
            )
        }),
    }
}

fn optional_bool(params: &Value, field: &str, default: bool) -> Result<bool, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad_param("invalid_param", format!("`{field}` must be a boolean"))),
    }
}

/// `vfx.far_flash`: triggers a distant bright HDR flash with bloom and exposure stop-down response.
pub fn far_flash(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world.contains_resource::<FarFlashes>() {
        return Err(no_vfx());
    }
    let position = required_vec3(params, "position")?;
    let defaults = FarFlashSpec::default();
    let physical_radius_m = optional_f32(
        params,
        "physical_radius_m",
        defaults.physical_radius_m,
        0.25,
        50_000.0,
        "radius_out_of_range",
    )?;
    let peak_radiance = optional_f32(
        params,
        "peak_radiance",
        defaults.peak_radiance,
        1.0,
        MAX_FAR_FLASH_RADIANCE,
        "radiance_out_of_range",
    )?;
    let angular_veil_deg = optional_f32(
        params,
        "angular_veil_deg",
        defaults.angular_veil_deg,
        1.0,
        68.0,
        "invalid_param",
    )?;
    let veil_strength = optional_f32(
        params,
        "veil_strength",
        defaults.veil_strength,
        0.0,
        0.25,
        "invalid_param",
    )?;
    let rise_s = optional_f32(params, "rise_s", defaults.rise_s, 0.0, 10.0, "invalid_param")?;
    let hold_s = optional_f32(params, "hold_s", defaults.hold_s, 0.0, 10.0, "invalid_param")?;
    let decay_s = optional_f32(params, "decay_s", defaults.decay_s, 0.01, 30.0, "invalid_param")?;
    let color = optional_vec3(params, "color")?.map_or(defaults.color, |c| c.to_array());
    let max_stop_down_ev = optional_f32(
        params,
        "max_stop_down_ev",
        defaults.max_stop_down_ev,
        0.0,
        8.0,
        "invalid_param",
    )?;
    let attack_s = optional_f32(params, "attack_s", defaults.attack_s, 0.005, 2.0, "invalid_param")?;
    let release_s = optional_f32(
        params,
        "release_s",
        defaults.release_s,
        0.02,
        10.0,
        "invalid_param",
    )?;
    let seed = optional_u64(params, "seed", defaults.seed)?;

    let spec = FarFlashSpec {
        position,
        physical_radius_m,
        peak_radiance,
        angular_veil_deg,
        veil_strength,
        rise_s,
        hold_s,
        decay_s,
        color,
        max_stop_down_ev,
        attack_s,
        release_s,
        seed,
    };
    let duration_s = spec.total_duration_s();
    let id = world.resource_mut::<FarFlashes>().trigger(spec);
    Ok(json!({
        "id": id,
        "position": position.to_array(),
        "peak_radiance": peak_radiance,
        "duration_s": duration_s,
    }))
}

/// `vfx.attached_trail`: spawns an ECS entity with an [`AttachedEmitter`] configured for
/// high-speed velocity inheritance, sub-frame spawning, and optional attached heat haze.
pub fn attached_trail(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world.contains_resource::<VfxScene>() {
        return Err(no_vfx());
    }
    let position = required_vec3(params, "position")?;
    let velocity = optional_vec3(params, "velocity")?;
    if let Some(v) = velocity
        && v.length() > 10_000.0
    {
        return Err(bad_param(
            "speed_out_of_range",
            "`velocity` magnitude must be <= 10000 m/s",
        ));
    }
    let subframe_spawning = optional_bool(params, "subframe_spawning", true)?;
    let scale = optional_f32(params, "scale", 1.0, 0.05, 20.0, "invalid_param")?;
    let intensity = optional_f32(params, "intensity", 1.0, 0.0, 4.0, "invalid_param")?;
    let seed = optional_u64(params, "seed", 1)?;
    let max_distance_m = match params.get("max_distance_m") {
        None | Some(Value::Null) => None,
        Some(_) => Some(optional_f32(
            params,
            "max_distance_m",
            500.0,
            1.0,
            50_000.0,
            "radius_out_of_range",
        )?),
    };

    let effect_name = match params.get("effect") {
        Some(Value::String(name)) if !name.is_empty() => {
            if world.resource::<VfxScene>().library().index(name).is_none() {
                return Err(bad_param(
                    "unknown_effect",
                    format!("effect '{name}' is not loaded in VfxLibrary"),
                ));
            }
            name.clone()
        }
        None | Some(Value::Null) => {
            let defaults = HighSpeedTrailSpec::default();
            let trail_spec = HighSpeedTrailSpec {
                smoke_spacing_m: optional_f32(
                    params,
                    "smoke_spacing_m",
                    defaults.smoke_spacing_m,
                    0.05,
                    10.0,
                    "invalid_param",
                )?,
                fire_rate_hz: optional_f32(
                    params,
                    "fire_rate_hz",
                    defaults.fire_rate_hz,
                    1.0,
                    2000.0,
                    "invalid_param",
                )?,
                fire_velocity_inherit: optional_f32(
                    params,
                    "fire_velocity_inherit",
                    defaults.fire_velocity_inherit,
                    0.0,
                    1.0,
                    "invalid_param",
                )?,
                smoke_velocity_inherit: optional_f32(
                    params,
                    "smoke_velocity_inherit",
                    defaults.smoke_velocity_inherit,
                    0.0,
                    1.0,
                    "invalid_param",
                )?,
                budget: optional_u32(
                    params,
                    "budget",
                    defaults.budget,
                    64,
                    32_768,
                    "budget_out_of_range",
                )?,
                ..defaults
            };
            let name = format!("__agent_high_speed_trail_{seed}");
            let def = high_speed_trail_def(&name, &trail_spec);
            let _ = world.resource_mut::<VfxScene>().library_mut().upsert(def);
            name
        }
        Some(_) => {
            return Err(bad_param("invalid_param", "`effect` must be a non-empty string"));
        }
    };

    let heat_haze_on = optional_bool(params, "heat_haze", true)?;
    let heat_haze = if heat_haze_on {
        let haze_defaults = AttachedHeatHaze::default();
        Some(AttachedHeatHaze {
            strength_px: optional_f32(
                params,
                "haze_strength_px",
                haze_defaults.strength_px,
                0.5,
                64.0,
                "invalid_param",
            )?,
            max_distance_m: optional_f32(
                params,
                "haze_max_distance_m",
                haze_defaults.max_distance_m,
                1.0,
                5_000.0,
                "radius_out_of_range",
            )?,
            subframe_spawning,
            seed: seed.wrapping_add(1),
            ..haze_defaults
        })
    } else {
        None
    };

    let speed_mps = velocity.map_or(0.0, Vec3::length);
    let entity = world
        .spawn((
            Transform::from_translation(position),
            AttachedEmitter {
                effect: effect_name.clone(),
                heat_haze,
                local_offset: Vec3::ZERO,
                subframe_spawning,
                velocity_override: velocity,
                scale,
                intensity,
                max_distance_m,
                active: true,
                seed,
            },
        ))
        .id();

    Ok(json!({
        "entity": entity.to_bits(),
        "effect": effect_name,
        "subframe_spawning": subframe_spawning,
        "speed_mps": speed_mps,
        "heat_haze": heat_haze_on,
    }))
}

/// `charge_kg` of a shock ring: the blast whose decaying front it follows without a `speed_mps`.
fn ring_charge(params: &Value) -> Result<f32, RpcError> {
    optional_f32(params, "charge_kg", 0.0, 0.001, 1.0e7, "charge_out_of_range")
}

/// `vfx.shock_ring`: spawns an expanding shock-front ring with a configured speed, dust and
/// condensation rim, and radial distortion edge.
pub fn shock_ring(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world.contains_resource::<ShockFrontRings>() {
        return Err(no_vfx());
    }
    let center = required_vec3(params, "center")?;
    let defaults = ShockFrontRingSpec::default();
    let normal = optional_vec3(params, "normal")?.unwrap_or(defaults.normal);
    let initial_radius_m = optional_f32(
        params,
        "initial_radius_m",
        defaults.initial_radius_m,
        0.0,
        10_000.0,
        "radius_out_of_range",
    )?;
    let charge_kg = ring_charge(params)?;
    let speed_mps = optional_f32(
        params,
        "speed_mps",
        if charge_kg > 0.0 { 0.0 } else { defaults.speed_mps },
        0.1,
        10_000.0,
        "speed_out_of_range",
    )?;
    let max_radius_m = optional_f32(
        params,
        "max_radius_m",
        defaults.max_radius_m,
        0.5,
        50_000.0,
        "radius_out_of_range",
    )?;
    if max_radius_m <= initial_radius_m {
        return Err(bad_param(
            "radius_out_of_range",
            "`max_radius_m` must be greater than `initial_radius_m`",
        ));
    }
    let ring_thickness_m = optional_f32(
        params,
        "ring_thickness_m",
        defaults.ring_thickness_m,
        0.25,
        200.0,
        "radius_out_of_range",
    )?;
    let distortion_px = optional_f32(
        params,
        "distortion_px",
        defaults.distortion_px,
        0.0,
        96.0,
        "invalid_param",
    )?;
    let condensation = optional_f32(
        params,
        "condensation",
        defaults.condensation,
        0.0,
        1.0,
        "invalid_param",
    )?;
    let dust = optional_f32(params, "dust", defaults.dust, 0.0, 1.0, "invalid_param")?;
    let ring_segments = optional_u32(
        params,
        "ring_segments",
        defaults.ring_segments,
        8,
        64,
        "budget_out_of_range",
    )?;
    let seed = optional_u64(params, "seed", defaults.seed)?;

    let spec = ShockFrontRingSpec {
        center,
        normal,
        initial_radius_m,
        speed_mps,
        charge_kg,
        max_radius_m,
        ring_thickness_m,
        distortion_px,
        condensation,
        dust,
        ring_segments,
        seed,
    };
    let duration_s = spec.duration_s();
    let id = world.resource_mut::<ShockFrontRings>().spawn(spec);
    Ok(json!({
        "id": id,
        "center": center.to_array(),
        "initial_radius_m": initial_radius_m,
        "speed_mps": speed_mps,
        "charge_kg": charge_kg,
        "max_radius_m": max_radius_m,
        "duration_s": duration_s,
        "distortion_px": distortion_px,
    }))
}

/// `vfx.impact_set`: spawns a coordinated impact effect set (shock-front ring, ballistic ejecta,
/// budgeted mesh debris, optional flash, and optional persistent aftermath fire).
pub fn impact_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world.contains_resource::<VfxScene>() || !world.contains_resource::<ShockFrontRings>() {
        return Err(no_vfx());
    }
    let center = required_vec3(params, "center")?;
    let normal = optional_vec3(params, "normal")?.unwrap_or(Vec3::Y);
    let seed = optional_u64(params, "seed", 1)?;

    let shock_on = optional_bool(params, "shock_ring", true)?;
    let shock_ring = if shock_on {
        let d = ShockFrontRingSpec::default();
        let charge_kg = ring_charge(params)?;
        let speed_mps = optional_f32(
            params,
            "speed_mps",
            if charge_kg > 0.0 { 0.0 } else { d.speed_mps },
            0.1,
            10_000.0,
            "speed_out_of_range",
        )?;
        let max_radius_m = optional_f32(
            params,
            "max_radius_m",
            d.max_radius_m,
            1.0,
            50_000.0,
            "radius_out_of_range",
        )?;
        let distortion_px = optional_f32(
            params,
            "distortion_px",
            d.distortion_px,
            0.0,
            96.0,
            "invalid_param",
        )?;
        Some(ShockFrontRingSpec {
            center,
            normal,
            speed_mps,
            charge_kg,
            max_radius_m,
            distortion_px,
            seed,
            ..d
        })
    } else {
        None
    };

    let ejecta_on = optional_bool(params, "ejecta", true)?;
    let ejecta = if ejecta_on {
        let d = ImpactEjectaSpec::default();
        let count = optional_u32(params, "ejecta_count", d.count, 4, 2048, "budget_out_of_range")?;
        Some(ImpactEjectaSpec {
            count,
            seed: seed.wrapping_add(1),
            ..d
        })
    } else {
        None
    };

    let debris_on = optional_bool(params, "debris", true)?;
    let debris = if debris_on {
        let d = ImpactDebrisSpec::default();
        let count = optional_u32(params, "debris_count", d.count, 1, 512, "budget_out_of_range")?;
        let fragment_budget = optional_u32(
            params,
            "debris_budget",
            d.fragment_budget,
            1,
            512,
            "budget_out_of_range",
        )?;
        Some(ImpactDebrisSpec {
            count,
            fragment_budget,
            seed: seed.wrapping_add(2),
            ..d
        })
    } else {
        None
    };

    let flash_on = optional_bool(params, "flash", false)?;
    let flash = if flash_on {
        Some(FarFlashSpec {
            position: center + normal.normalize_or(Vec3::Y) * 4.0,
            physical_radius_m: 16.0,
            seed: seed.wrapping_add(3),
            ..FarFlashSpec::default()
        })
    } else {
        None
    };

    let fire_on = optional_bool(params, "persistent_fire", false)?;
    let persistent_fire = if fire_on {
        let d = PersistentFireSiteSpec::default();
        let fire_count = optional_u32(
            params,
            "fire_count",
            d.fire_count,
            1,
            MAX_PERSISTENT_FIRE_SEATS,
            "budget_out_of_range",
        )?;
        let particle_budget = optional_u32(
            params,
            "fire_budget",
            d.particle_budget,
            fire_count * 16,
            16_384,
            "budget_out_of_range",
        )?;
        Some(PersistentFireSiteSpec {
            center,
            normal,
            fire_count,
            particle_budget,
            seed: seed.wrapping_add(4),
            ..d
        })
    } else {
        None
    };

    let spec = ImpactEffectSetSpec {
        center,
        normal,
        shock_ring,
        ejecta,
        debris,
        flash,
        persistent_fire,
    };
    let handle = spawn_impact_effect_set(world, &spec);
    Ok(json!({
        "shock_ring_id": handle.shock_ring_id,
        "ejecta_instance_id": handle.ejecta_instance_id,
        "debris_burst_id": handle.debris_burst_id,
        "flash_id": handle.flash_id,
        "fire_site_id": handle.fire_site_id,
    }))
}

/// `vfx.persistent_fire`: spawns a long-running aftermath fire and smoke site with distance LOD
/// and strict particle/light budgets.
pub fn persistent_fire(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world.contains_resource::<VfxScene>()
        || !world.contains_resource::<PersistentFireSites>()
        || !world.contains_resource::<FireLights>()
    {
        return Err(no_vfx());
    }
    let center = required_vec3(params, "center")?;
    let d = PersistentFireSiteSpec::default();
    let normal = optional_vec3(params, "normal")?.unwrap_or(d.normal);
    let scatter_radius_m = optional_f32(
        params,
        "scatter_radius_m",
        d.scatter_radius_m,
        0.0,
        500.0,
        "radius_out_of_range",
    )?;
    let fire_count = optional_u32(
        params,
        "fire_count",
        d.fire_count,
        1,
        MAX_PERSISTENT_FIRE_SEATS,
        "budget_out_of_range",
    )?;
    let scale = optional_f32(params, "scale", d.scale, 0.2, 10.0, "invalid_param")?;
    let particle_budget = optional_u32(
        params,
        "particle_budget",
        d.particle_budget,
        fire_count * 16,
        16_384,
        "budget_out_of_range",
    )?;
    let light_budget = optional_u32(
        params,
        "light_budget",
        d.light_budget.min(fire_count),
        0,
        fire_count,
        "budget_out_of_range",
    )?;
    let heat_haze = optional_bool(params, "heat_haze", d.heat_haze)?;
    let haze_strength_px = optional_f32(
        params,
        "haze_strength_px",
        d.haze_strength_px,
        0.0,
        48.0,
        "invalid_param",
    )?;
    let haze_cull_distance_m = optional_f32(
        params,
        "haze_cull_distance_m",
        d.haze_cull_distance_m,
        5.0,
        2_000.0,
        "radius_out_of_range",
    )?;
    let light_cull_distance_m = optional_f32(
        params,
        "light_cull_distance_m",
        d.light_cull_distance_m,
        5.0,
        4_000.0,
        "radius_out_of_range",
    )?;
    let lod = PersistentFireLod {
        near_m: optional_f32(
            params,
            "near_m",
            d.lod.near_m,
            5.0,
            2_000.0,
            "radius_out_of_range",
        )?,
        mid_m: optional_f32(params, "mid_m", d.lod.mid_m, 15.0, 5_000.0, "radius_out_of_range")?,
        far_m: optional_f32(
            params,
            "far_m",
            d.lod.far_m,
            35.0,
            10_000.0,
            "radius_out_of_range",
        )?,
        cull_m: optional_f32(
            params,
            "cull_m",
            d.lod.cull_m,
            55.0,
            20_000.0,
            "radius_out_of_range",
        )?,
    }
    .sanitized();
    let seed = optional_u64(params, "seed", d.seed)?;

    let spec = PersistentFireSiteSpec {
        center,
        normal,
        scatter_radius_m,
        fire_count,
        scale,
        particle_budget,
        light_budget,
        heat_haze,
        haze_strength_px,
        haze_cull_distance_m,
        light_cull_distance_m,
        lod,
        seed,
    };

    let eye = world
        .get_resource::<VfxView>()
        .map_or(Vec3::ZERO, |v| v.camera.eye);
    let id = world.resource_scope(|world, mut sites: Mut<PersistentFireSites>| {
        world.resource_scope(|world, mut scene: Mut<VfxScene>| {
            let mut lights = world.resource_mut::<FireLights>();
            sites.spawn(&mut scene, &mut lights, spec)
        })
    });
    let band = lod.classify((center - eye).length()).name();
    Ok(json!({
        "id": id,
        "center": center.to_array(),
        "fire_count": fire_count,
        "particle_budget": particle_budget,
        "light_budget": light_budget,
        "lod_band": band,
    }))
}

/// `vfx.impact_state`: inspects active far flashes, exposure stop-down, shock-front rings,
/// attached high-speed emitters, persistent fire sites, and bounded scene container counters.
pub fn impact_state(world: &World, _params: &Value) -> Result<Value, RpcError> {
    let Some(scene) = world.get_resource::<VfxScene>() else {
        return Err(no_vfx());
    };
    let eye = world
        .get_resource::<VfxView>()
        .map_or(Vec3::ZERO, |v| v.camera.eye);
    let exp = world
        .get_resource::<FarFlashExposure>()
        .copied()
        .unwrap_or_default();
    let flashes: Vec<Value> = world
        .get_resource::<FarFlashes>()
        .map(|f| {
            f.snapshots()
                .into_iter()
                .map(|s| {
                    json!({
                        "id": s.id,
                        "position": s.position.to_array(),
                        "elapsed_s": s.elapsed_s,
                        "duration_s": s.duration_s,
                        "envelope": s.envelope,
                        "current_radiance": s.current_radiance,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let shock_rings: Vec<Value> = world
        .get_resource::<ShockFrontRings>()
        .map(|r| {
            r.rings()
                .iter()
                .map(|ring| {
                    json!({
                        "id": ring.id(),
                        "center": ring.spec().center.to_array(),
                        "radius_m": ring.radius_m(),
                        "speed_mps": ring.spec().speed_mps,
                        "max_radius_m": ring.spec().max_radius_m,
                        "progress": ring.progress(),
                        "distortion_px": ring.current_distortion_px(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let attached_emitters: Vec<Value> = world
        .get_resource::<AttachedEmitterLinks>()
        .map(|links| {
            links
                .statuses()
                .into_iter()
                .map(|s| {
                    json!({
                        "entity": s.entity_bits,
                        "effect": s.effect,
                        "effect_instance": s.effect_instance,
                        "haze_instance": s.haze_instance,
                        "speed_mps": s.speed_mps,
                        "subframe_spawning": s.subframe_spawning,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let persistent_fires: Vec<Value> = world
        .get_resource::<PersistentFireSites>()
        .zip(world.get_resource::<FireLights>())
        .map(|(sites, lights)| {
            sites
                .reports(scene, lights, eye)
                .into_iter()
                .map(|r| {
                    json!({
                        "id": r.id,
                        "center": r.center.to_array(),
                        "distance_m": r.distance_m,
                        "lod_band": r.lod_band.name(),
                        "live_particles": r.live_particles,
                        "particle_budget": r.particle_budget,
                        "haze_active": r.haze_active,
                        "active_lights": r.active_lights,
                        "seat_count": r.seat_count,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let sizes = scene.container_sizes();
    Ok(json!({
        "exposure_stop_down_ev": exp.stop_down_ev(),
        "exposure_target_ev": exp.target_ev(),
        "far_flashes": flashes,
        "shock_rings": shock_rings,
        "attached_emitters": attached_emitters,
        "persistent_fires": persistent_fires,
        "scene_sizes": {
            "instance_slots": sizes.instance_slots,
            "free_slots": sizes.free_slots,
            "gpu_slots": sizes.gpu_slots,
            "death_records": sizes.death_records,
            "max_death_records": sizes.max_death_records,
            "death_nodes_capacity": sizes.death_nodes_capacity,
            "pending_jobs": sizes.pending_jobs,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_vfx::VfxPlugin;
    use regia_vfx::debris_mesh::DebrisPlugin;

    fn test_app() -> App {
        let mut app = App::new();
        app.add_plugins((VfxPlugin, DebrisPlugin));
        app.update();
        app
    }

    #[test]
    fn methods_return_f0016_without_vfx_plugin() {
        let mut world = World::new();
        let err = far_flash(&mut world, &json!({ "position": [0.0, 100.0, -500.0] }))
            .expect_err("expected rpc error");
        assert_eq!(err.data.as_ref().expect("error data")["code"], "F0016");
        assert_eq!(
            err.data.as_ref().expect("error data")["reason"],
            "vfx_not_installed"
        );
        let err =
            shock_ring(&mut world, &json!({ "center": [0.0, 0.0, 0.0] })).expect_err("expected rpc error");
        assert_eq!(err.data.as_ref().expect("error data")["code"], "F0016");
        let err = impact_state(&world, &json!({})).expect_err("expected rpc error");
        assert_eq!(err.data.as_ref().expect("error data")["code"], "F0016");
    }

    #[test]
    fn invalid_params_report_documented_error_codes() {
        let mut app = test_app();
        let err = far_flash(app.world_mut(), &json!({})).expect_err("expected rpc error");
        assert_eq!(err.data.as_ref().expect("error data")["reason"], "missing_param");

        let err = far_flash(
            app.world_mut(),
            &json!({ "position": [0.0, 100.0, -500.0], "peak_radiance": 999_999.0 }),
        )
        .expect_err("expected rpc error");
        assert_eq!(
            err.data.as_ref().expect("error data")["reason"],
            "radiance_out_of_range"
        );

        let err = shock_ring(
            app.world_mut(),
            &json!({ "center": [0.0, 0.0, 0.0], "speed_mps": -5.0 }),
        )
        .expect_err("expected rpc error");
        assert_eq!(
            err.data.as_ref().expect("error data")["reason"],
            "speed_out_of_range"
        );

        let err = shock_ring(
            app.world_mut(),
            &json!({ "center": [0.0, 0.0, 0.0], "initial_radius_m": 20.0, "max_radius_m": 10.0 }),
        )
        .expect_err("expected rpc error");
        assert_eq!(
            err.data.as_ref().expect("error data")["reason"],
            "radius_out_of_range"
        );

        let err = attached_trail(
            app.world_mut(),
            &json!({ "position": [0.0, 10.0, 0.0], "effect": "does_not_exist" }),
        )
        .expect_err("expected rpc error");
        assert_eq!(err.data.as_ref().expect("error data")["reason"], "unknown_effect");

        let err = persistent_fire(
            app.world_mut(),
            &json!({ "center": [0.0, 0.0, 0.0], "fire_count": 99 }),
        )
        .expect_err("expected rpc error");
        assert_eq!(
            err.data.as_ref().expect("error data")["reason"],
            "budget_out_of_range"
        );
    }

    #[test]
    fn all_impact_vfx_methods_round_trip_through_world_state() {
        let mut app = test_app();

        let f = far_flash(
            app.world_mut(),
            &json!({ "position": [0.0, 2000.0, -8000.0], "peak_radiance": 2500.0 }),
        )
        .expect("far_flash");
        assert!(f["id"].as_u64().expect("flash id") >= 1);

        let t = attached_trail(
            app.world_mut(),
            &json!({ "position": [0.0, 30.0, 0.0], "velocity": [150.0, -20.0, 0.0], "subframe_spawning": true, "heat_haze": true }),
        )
        .expect("attached_trail");
        assert_eq!(t["subframe_spawning"], true);
        assert_eq!(t["heat_haze"], true);

        let r = shock_ring(
            app.world_mut(),
            &json!({ "center": [0.0, 0.0, 0.0], "speed_mps": 343.0, "max_radius_m": 160.0, "distortion_px": 14.0 }),
        )
        .expect("shock_ring");
        assert_eq!(r["speed_mps"], 343.0);

        let s = impact_set(
            app.world_mut(),
            &json!({ "center": [20.0, 0.0, 0.0], "shock_ring": true, "ejecta": true, "debris": true, "debris_budget": 24, "persistent_fire": true }),
        )
        .expect("impact_set");
        assert!(s["shock_ring_id"].is_u64());
        assert!(s["ejecta_instance_id"].is_u64());
        assert!(s["debris_burst_id"].is_u64());
        assert!(s["fire_site_id"].is_u64());

        let pf = persistent_fire(
            app.world_mut(),
            &json!({ "center": [-15.0, 0.0, 5.0], "fire_count": 3, "particle_budget": 256, "light_budget": 2 }),
        )
        .expect("persistent_fire");
        assert_eq!(pf["fire_count"], 3);

        app.world_mut()
            .resource_mut::<Time>()
            .set_step_override(Some(std::time::Duration::from_secs_f32(1.0 / 60.0)));
        app.update();

        let state = impact_state(app.world(), &json!({})).expect("impact_state");
        assert_eq!(state["far_flashes"].as_array().expect("far_flashes").len(), 1);
        assert_eq!(state["shock_rings"].as_array().expect("shock_rings").len(), 2);
        assert_eq!(
            state["attached_emitters"]
                .as_array()
                .expect("attached_emitters")
                .len(),
            1
        );
        assert_eq!(
            state["persistent_fires"]
                .as_array()
                .expect("persistent_fires")
                .len(),
            2
        );
        assert!(
            state["scene_sizes"]["instance_slots"]
                .as_u64()
                .expect("instance_slots")
                > 0
        );
    }
}
