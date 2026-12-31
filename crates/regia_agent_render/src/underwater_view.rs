// SPDX-License-Identifier: MPL-2.0
//! Underwater agent protocol (ADR-14838, ADR-16507, `book/agents/underwater.md`):
//!
//! - `render.get_underwater` / `render.set_underwater`: camera underwater state (`WaterCamera`),
//!   marine snow particulates, fitted optics preset, map-wide surface height, tier and layer
//!   counters.
//! - `water.underwater_state`: combined read of preset, fitted RGB absorption/scattering,
//!   visibility, camera submersion, D3 waterline/medium state, D1 wet-lens state (including rain)
//!   and marine snow.
//! - `water.underwater_set_preset`: selects a fitted water-optics preset (`lagoon`, `atlantic`,
//!   `emerald`, `tropical` or `null`) and clarity (`0..=1`), optionally applying it to non-lava
//!   `WaterBody` looks and `RenderSettings.fog.underwater`.
//! - `water.underwater_set_lens`: controls the D1 wet-lens settings (`enabled`, `rain_rate`,
//!   `film_life_secs`, `drain`, `opening`, `glare_strength`, `clear_on_cut`) and queues one-shot
//!   `spray` or `clear`.
//! - `water.underwater_set_medium`: controls the D3 waterline meniscus and medium pass
//!   (`enabled`, `line_width_px`, `bed_reflectance`, `wave_amplitude`, `wave_frequency`,
//!   `surface_height`, `custom_optics`).

use regia_app::prelude::*;
use regia_render::underwater_optics::UnderwaterOpticsState;
use regia_render::{
    RenderSettings, UnderwaterMediumSettings, UnderwaterMediumState, UnderwaterOptics, UnderwaterOpticsTier,
    WaterCamera, WaterLensSettings, WaterLensState, WaterOptics, WaterOpticsPreset, visibility_m,
    water_optics,
};
use regia_terrain::WaterBody;
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

fn missing() -> RpcError {
    RpcError::not_found(
        "no UnderwaterOptics resource: this app has no runtime renderer",
        "add regia_render::RenderPlugin (it adds UnderwaterOpticsPlugin)",
    )
}

fn tier_name(tier: UnderwaterOpticsTier) -> &'static str {
    match tier {
        UnderwaterOpticsTier::Full => "full",
        UnderwaterOpticsTier::Reduced => "reduced",
        UnderwaterOpticsTier::NoShafts => "no_shafts",
        UnderwaterOpticsTier::FogOnly => "fog_only",
    }
}

const TIER_NAMES: &str = "\"auto\", \"full\", \"reduced\", \"no_shafts\" or \"fog_only\"";
const PRESET_NAMES: &str = "\"lagoon\", \"atlantic\", \"emerald\", \"tropical\" or null";

fn tier_from(name: &str) -> Option<Option<UnderwaterOpticsTier>> {
    Some(match name {
        "auto" => None,
        "full" => Some(UnderwaterOpticsTier::Full),
        "reduced" => Some(UnderwaterOpticsTier::Reduced),
        "no_shafts" => Some(UnderwaterOpticsTier::NoShafts),
        "fog_only" => Some(UnderwaterOpticsTier::FogOnly),
        _ => return None,
    })
}

fn describe_optics(o: WaterOptics) -> Value {
    json!({
        "absorption": o.absorption,
        "scattering": o.scattering,
        "extinction": o.extinction(),
        "visibility_m": visibility_m(o),
    })
}

fn describe_settings(optics: &UnderwaterOptics, render: Option<&RenderSettings>) -> Value {
    let p = &optics.particulates;
    let resolved = optics.resolved_optics();
    json!({
        "preset": optics.preset.map(WaterOpticsPreset::name),
        "clarity": optics.clarity,
        "optics": resolved.map(describe_optics),
        "particulates": {
            "enabled": p.enabled,
            "count": p.count,
            "size": p.size,
            "radius": p.radius,
            "drift": p.drift,
            "albedo": p.albedo,
            "seed": p.seed,
        },
        "surface_height": optics.surface_height,
        "tier": optics.tier.map_or("auto", tier_name),
        "effective_tier": tier_name(optics.effective_tier(render)),
    })
}

fn describe_camera(water: &WaterCamera) -> Value {
    json!({
        "underwater": water.is_underwater(),
        "just_changed": water.just_changed(),
        "just_entered": water.just_entered(),
        "just_exited": water.just_exited(),
        "depth_m": water.depth_m(),
        "surface_height": water.surface_height(),
        "eye": water.eye(),
        "extinction": water.extinction(),
        "medium_color": water.medium_color(),
        "crossings": water.crossings(),
    })
}

fn describe_lens(settings: &WaterLensSettings, state: &WaterLensState) -> Value {
    json!({
        "enabled": settings.enabled,
        "wet": state.wet,
        "age_secs": state.age_secs,
        "drop_count": state.drop_count,
        "visible_drops": state.visible_drops,
        "submerged_share": state.submerged_share,
        "crossing": state.crossing,
        "film_active": state.film_active,
        "film_life_secs": settings.film_life_secs,
        "drain": settings.drain,
        "opening": settings.opening,
        "glare_strength": settings.glare_strength,
        "rain_rate": settings.rain_rate,
        "clear_on_cut": settings.clear_on_cut,
        "frames_rendered": state.frames_rendered,
    })
}

fn describe_medium(settings: &UnderwaterMediumSettings, state: &UnderwaterMediumState) -> Value {
    json!({
        "enabled": settings.enabled,
        "mode": state.mode.name(),
        "surface_height": state.surface_height,
        "eye_depth_m": state.eye_depth_m,
        "submerged_share": state.submerged_share,
        "lowest_m": state.lowest_m,
        "highest_m": state.highest_m,
        "line_width_px": settings.line_width_px,
        "bed_reflectance": settings.bed_reflectance,
        "wave_amplitude": settings.wave_amplitude,
        "wave_frequency": settings.wave_frequency,
        "custom_optics": settings.custom_optics.map(describe_optics),
        "frames_composed": state.frames_composed,
    })
}

/// `render.get_underwater {}`: `{ camera, preset, clarity, optics, particulates, surface_height,
/// tier, effective_tier, layer }`.
#[doc(hidden)]
pub fn get_underwater(world: &World) -> Result<Value, RpcError> {
    let optics = world.get_resource::<UnderwaterOptics>().ok_or_else(missing)?;
    let mut out = describe_settings(optics, world.get_resource::<RenderSettings>());
    let camera = world
        .get_resource::<WaterCamera>()
        .map_or(Value::Null, describe_camera);
    let layer = world
        .get_resource::<UnderwaterOpticsState>()
        .map_or(Value::Null, |state| {
            let stats = state.layer.stats();
            json!({
                "particulates_drawn": stats.particulates_drawn,
            })
        });
    if let Value::Object(map) = &mut out {
        map.insert("camera".into(), camera);
        map.insert("layer".into(), layer);
    }
    Ok(out)
}

/// `water.underwater_state {}`: full underwater preset, optics, camera, D3 medium and D1 lens state.
#[doc(hidden)]
pub fn water_underwater_state(world: &World) -> Result<Value, RpcError> {
    let optics = world.get_resource::<UnderwaterOptics>().ok_or_else(missing)?;
    let render = world.get_resource::<RenderSettings>();
    let camera = world.get_resource::<WaterCamera>().copied().unwrap_or_default();
    let lens_settings = world
        .get_resource::<WaterLensSettings>()
        .copied()
        .unwrap_or_default();
    let lens_state = world
        .get_resource::<WaterLensState>()
        .copied()
        .unwrap_or_default();
    let medium_settings = world
        .get_resource::<UnderwaterMediumSettings>()
        .copied()
        .unwrap_or_default();
    let medium_state = world
        .get_resource::<UnderwaterMediumState>()
        .copied()
        .unwrap_or_default();
    let effective_optics = medium_settings
        .custom_optics
        .or_else(|| optics.resolved_optics())
        .unwrap_or_else(|| water_optics(WaterOpticsPreset::Lagoon, optics.clarity));
    Ok(json!({
        "preset": optics.preset.map(WaterOpticsPreset::name),
        "clarity": optics.clarity,
        "optics": describe_optics(effective_optics),
        "visibility_m": visibility_m(effective_optics),
        "surface_height": optics.surface_height,
        "tier": optics.tier.map_or("auto", tier_name),
        "effective_tier": tier_name(optics.effective_tier(render)),
        "camera": describe_camera(&camera),
        "medium": describe_medium(&medium_settings, &medium_state),
        "lens": describe_lens(&lens_settings, &lens_state),
        "particulates": {
            "enabled": optics.particulates.enabled,
            "count": optics.particulates.count,
            "size": optics.particulates.size,
            "radius": optics.particulates.radius,
            "drift": optics.particulates.drift,
            "albedo": optics.particulates.albedo,
            "seed": optics.particulates.seed,
        },
    }))
}

/// `v` as a finite `f32`: a finite JSON number past the `f32` range would become infinity.
fn finite_f32(v: &Value) -> Option<f32> {
    v.as_f64().map(|x| x as f32).filter(|x| x.is_finite())
}

fn number_in(v: &Value, name: &str, lo: f32, hi: f32) -> Result<f32, RpcError> {
    match finite_f32(v) {
        Some(x) if (lo..=hi).contains(&x) => Ok(x),
        _ => Err(RpcError::wrong_type(name, &format!("a number in {lo}..={hi}"))),
    }
}

fn count_in(v: &Value, name: &str, lo: u32, hi: u32) -> Result<u32, RpcError> {
    match v.as_u64().and_then(|x| u32::try_from(x).ok()) {
        Some(x) if (lo..=hi).contains(&x) => Ok(x),
        _ => Err(RpcError::wrong_type(name, &format!("an integer in {lo}..={hi}"))),
    }
}

fn flag(v: &Value, name: &str) -> Result<bool, RpcError> {
    v.as_bool().ok_or_else(|| RpcError::wrong_type(name, "a boolean"))
}

fn rgb_in(v: &Value, name: &str, lo: f32, hi: f32) -> Result<[f32; 3], RpcError> {
    let Some(items) = v.as_array().filter(|a| a.len() == 3) else {
        return Err(RpcError::wrong_type(name, &format!("[r, g, b] in {lo}..={hi}")));
    };
    let mut out = [0.0f32; 3];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = number_in(item, name, lo, hi)?;
    }
    Ok(out)
}

fn check_allowed_keys(params: &Value, context: &str, allowed: &[&str]) -> Result<(), RpcError> {
    if let Some(obj) = params.as_object() {
        for key in obj.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(RpcError::invalid_params(format!(
                    "unknown `{context}` field `{key}` (expected {})",
                    allowed.join(", ")
                )));
            }
        }
    } else if !params.is_null() {
        return Err(RpcError::wrong_type(context, "an object"));
    }
    Ok(())
}

/// The object at `params[name]` with only `allowed` keys, or `None` when absent.
fn section<'a>(
    params: &'a Value,
    name: &str,
    allowed: &[&str],
) -> Result<Option<&'a Map<String, Value>>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(obj)) => {
            for key in obj.keys() {
                if !allowed.contains(&key.as_str()) {
                    return Err(RpcError::invalid_params(format!(
                        "unknown `{name}` field `{key}` (expected {})",
                        allowed.join(", ")
                    )));
                }
            }
            Ok(Some(obj))
        }
        Some(_) => Err(RpcError::wrong_type(name, "an object")),
    }
}

fn apply_optics(mut optics: UnderwaterOptics, params: &Value) -> Result<UnderwaterOptics, RpcError> {
    check_allowed_keys(
        params,
        "render.set_underwater",
        &["preset", "clarity", "particulates", "surface_height", "tier"],
    )?;
    let mut explicit_clarity = false;
    if let Some(v) = params.get("clarity")
        && !v.is_null()
    {
        optics.clarity = number_in(v, "clarity", 0.0, 1.0)?;
        explicit_clarity = true;
    }
    match params.get("preset") {
        None => {}
        Some(Value::Null) => optics.preset = None,
        Some(Value::String(name)) => {
            let preset = WaterOpticsPreset::from_name(name)
                .ok_or_else(|| RpcError::wrong_type("preset", PRESET_NAMES))?;
            optics.preset = Some(preset);
            if !explicit_clarity {
                optics.clarity = preset.default_clarity();
            }
        }
        Some(_) => return Err(RpcError::wrong_type("preset", PRESET_NAMES)),
    }
    if let Some(obj) = section(
        params,
        "particulates",
        &["enabled", "count", "size", "radius", "drift", "albedo", "seed"],
    )? {
        let p = &mut optics.particulates;
        for (key, v) in obj.iter().filter(|(_, v)| !v.is_null()) {
            let name = format!("particulates.{key}");
            match key.as_str() {
                "enabled" => p.enabled = flag(v, &name)?,
                "count" => {
                    p.count = count_in(v, &name, 0, regia_render::underwater_optics::MAX_PARTICULATES)?;
                }
                "size" => p.size = number_in(v, &name, 0.001, 1.0)?,
                "radius" => p.radius = number_in(v, &name, 0.5, 200.0)?,
                "drift" => {
                    p.drift = rgb_in(v, &name, -100.0, 100.0)?;
                }
                "albedo" => p.albedo = number_in(v, &name, 0.0, 1.0)?,
                _ => p.seed = count_in(v, &name, 0, u32::MAX)?,
            }
        }
    }
    match params.get("surface_height") {
        None => {}
        Some(Value::Null) => optics.surface_height = None,
        Some(v) => {
            optics.surface_height = Some(number_in(v, "surface_height", -1.0e6, 1.0e6)?);
        }
    }
    match params.get("tier") {
        None | Some(Value::Null) => {}
        Some(Value::String(name)) => {
            optics.tier = tier_from(name).ok_or_else(|| RpcError::wrong_type("tier", TIER_NAMES))?;
        }
        Some(_) => return Err(RpcError::wrong_type("tier", TIER_NAMES)),
    }
    Ok(optics)
}

/// `render.set_underwater { preset?, clarity?, particulates?, surface_height?, tier? }`:
/// answers `{ before, after }` (settings only).
#[doc(hidden)]
pub fn set_underwater(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let before = *world.get_resource::<UnderwaterOptics>().ok_or_else(missing)?;
    let after = apply_optics(before, params)?;
    world.insert_resource(after);
    let render = world.get_resource::<RenderSettings>();
    Ok(json!({
        "before": describe_settings(&before, render),
        "after": describe_settings(&after, render),
    }))
}

/// `water.underwater_set_preset { preset?, clarity?, apply_bodies?, apply_fog? }`:
/// switches the fitted water-optics preset (`lagoon`, `atlantic`, `emerald`, `tropical` or `null`)
/// and clarity (`0..=1`), optionally updating non-lava `WaterBody` looks and `fog.underwater`.
#[doc(hidden)]
pub fn water_underwater_set_preset(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let before = *world.get_resource::<UnderwaterOptics>().ok_or_else(missing)?;
    check_allowed_keys(
        params,
        "water.underwater_set_preset",
        &["preset", "clarity", "apply_bodies", "apply_fog"],
    )?;
    let mut after = before;
    let mut explicit_clarity = false;
    if let Some(v) = params.get("clarity")
        && !v.is_null()
    {
        after.clarity = number_in(v, "clarity", 0.0, 1.0)?;
        explicit_clarity = true;
    }
    match params.get("preset") {
        None => {}
        Some(Value::Null) => after.preset = None,
        Some(Value::String(name)) => {
            let preset = WaterOpticsPreset::from_name(name)
                .ok_or_else(|| RpcError::wrong_type("preset", PRESET_NAMES))?;
            after.preset = Some(preset);
            if !explicit_clarity {
                after.clarity = preset.default_clarity();
            }
        }
        Some(_) => return Err(RpcError::wrong_type("preset", PRESET_NAMES)),
    }
    let apply_bodies = match params.get("apply_bodies") {
        None | Some(Value::Null) => true,
        Some(v) => flag(v, "apply_bodies")?,
    };
    let apply_fog = match params.get("apply_fog") {
        None | Some(Value::Null) => false,
        Some(v) => flag(v, "apply_fog")?,
    };

    let before_json = water_underwater_state(world)?;
    world.insert_resource(after);
    if let Some(mut med) = world.get_resource_mut::<UnderwaterMediumSettings>() {
        med.custom_optics = None;
    }
    if let Some(resolved) = after.resolved_optics() {
        if apply_bodies {
            let mut q = world.query::<&mut WaterBody>();
            for mut body in q.iter_mut(world) {
                if !body.look.is_lava() {
                    body.look.apply_optics(resolved);
                }
            }
        }
        if apply_fog && let Some(mut render) = world.get_resource_mut::<RenderSettings>() {
            render.fog.underwater = resolved.to_underwater_fog();
        }
    }
    let after_json = water_underwater_state(world)?;
    Ok(json!({ "before": before_json, "after": after_json }))
}

/// `water.underwater_set_lens { enabled?, rain_rate?, spray?, clear?, film_life_secs?, drain?,
/// opening?, glare_strength?, clear_on_cut? }`: updates the D1 wet lens and rain-on-lens state.
#[doc(hidden)]
pub fn water_underwater_set_lens(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if world.get_resource::<UnderwaterOptics>().is_none() {
        return Err(missing());
    }
    check_allowed_keys(
        params,
        "water.underwater_set_lens",
        &[
            "enabled",
            "rain_rate",
            "spray",
            "clear",
            "film_life_secs",
            "drain",
            "opening",
            "glare_strength",
            "clear_on_cut",
        ],
    )?;
    let before_settings = world
        .get_resource::<WaterLensSettings>()
        .copied()
        .unwrap_or_default();
    let before_state = world
        .get_resource::<WaterLensState>()
        .copied()
        .unwrap_or_default();
    let mut after = before_settings;
    let mut after_state = before_state;

    if let Some(v) = params.get("enabled")
        && !v.is_null()
    {
        after.enabled = flag(v, "enabled")?;
    }
    if let Some(v) = params.get("rain_rate")
        && !v.is_null()
    {
        after.rain_rate = number_in(v, "rain_rate", 0.0, 1.0)?;
        after_state.rain_rate = after.rain_rate;
        if after.rain_rate > 0.0 && after.enabled {
            after_state.wet = true;
        }
    }
    if let Some(v) = params.get("spray")
        && !v.is_null()
    {
        let spray = number_in(v, "spray", 0.0, 1.0)?;
        after.pending_spray = after.pending_spray.max(spray);
        if spray > 0.0 && after.enabled {
            after_state.wet = true;
        }
    }
    if let Some(v) = params.get("clear")
        && !v.is_null()
        && flag(v, "clear")?
    {
        after.pending_clear = true;
        after.pending_spray = 0.0;
        after_state.wet = false;
        after_state.drop_count = 0;
        after_state.visible_drops = 0;
        after_state.age_secs = 1000.0;
        after_state.film_active = false;
    }
    if let Some(v) = params.get("film_life_secs")
        && !v.is_null()
    {
        after.film_life_secs = number_in(v, "film_life_secs", 0.1, 30.0)?;
    }
    if let Some(v) = params.get("drain")
        && !v.is_null()
    {
        after.drain = number_in(v, "drain", 0.5, 60.0)?;
    }
    if let Some(v) = params.get("opening")
        && !v.is_null()
    {
        after.opening = number_in(v, "opening", 0.001, 0.05)?;
    }
    if let Some(v) = params.get("glare_strength")
        && !v.is_null()
    {
        after.glare_strength = number_in(v, "glare_strength", 0.0, 2.0)?;
    }
    if let Some(v) = params.get("clear_on_cut")
        && !v.is_null()
    {
        after.clear_on_cut = flag(v, "clear_on_cut")?;
    }

    world.insert_resource(after);
    world.insert_resource(after_state);
    Ok(json!({
        "before": describe_lens(&before_settings, &before_state),
        "after": describe_lens(&after, &after_state),
    }))
}

/// `water.underwater_set_medium { enabled?, line_width_px?, bed_reflectance?, wave_amplitude?,
/// wave_frequency?, surface_height?, custom_optics? }`: configures the D3 waterline & medium pass.
#[doc(hidden)]
pub fn water_underwater_set_medium(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut optics = *world.get_resource::<UnderwaterOptics>().ok_or_else(missing)?;
    check_allowed_keys(
        params,
        "water.underwater_set_medium",
        &[
            "enabled",
            "line_width_px",
            "bed_reflectance",
            "wave_amplitude",
            "wave_frequency",
            "surface_height",
            "custom_optics",
        ],
    )?;
    let before_settings = world
        .get_resource::<UnderwaterMediumSettings>()
        .copied()
        .unwrap_or_default();
    let state = world
        .get_resource::<UnderwaterMediumState>()
        .copied()
        .unwrap_or_default();
    let mut after = before_settings;

    if let Some(v) = params.get("enabled")
        && !v.is_null()
    {
        after.enabled = flag(v, "enabled")?;
    }
    if let Some(v) = params.get("line_width_px")
        && !v.is_null()
    {
        after.line_width_px = number_in(v, "line_width_px", 0.0, 64.0)?;
    }
    if let Some(v) = params.get("bed_reflectance")
        && !v.is_null()
    {
        after.bed_reflectance = rgb_in(v, "bed_reflectance", 0.0, 1.0)?;
    }
    if let Some(v) = params.get("wave_amplitude")
        && !v.is_null()
    {
        after.wave_amplitude = number_in(v, "wave_amplitude", 0.0, 0.5)?;
    }
    if let Some(v) = params.get("wave_frequency")
        && !v.is_null()
    {
        after.wave_frequency = number_in(v, "wave_frequency", 0.1, 40.0)?;
    }
    match params.get("surface_height") {
        None => {}
        Some(Value::Null) => optics.surface_height = None,
        Some(v) => {
            optics.surface_height = Some(number_in(v, "surface_height", -1.0e6, 1.0e6)?);
        }
    }
    match params.get("custom_optics") {
        None => {}
        Some(Value::Null) => after.custom_optics = None,
        Some(_) => {
            let obj = section(params, "custom_optics", &["absorption", "scattering"])?
                .ok_or_else(|| RpcError::wrong_type("custom_optics", "an object or null"))?;
            let base = after.custom_optics.unwrap_or_default();
            let absorption = match obj.get("absorption") {
                Some(v) => rgb_in(v, "custom_optics.absorption", 0.0, 10.0)?,
                None => base.absorption,
            };
            let scattering = match obj.get("scattering") {
                Some(v) => rgb_in(v, "custom_optics.scattering", 0.0, 10.0)?,
                None => base.scattering,
            };
            after.custom_optics = Some(WaterOptics {
                absorption,
                scattering,
            });
        }
    }

    world.insert_resource(optics);
    world.insert_resource(after);
    Ok(json!({
        "before": describe_medium(&before_settings, &state),
        "after": describe_medium(&after, &state),
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn world() -> World {
        let mut world = World::new();
        world.insert_resource(UnderwaterOptics::default());
        world.insert_resource(WaterCamera::default());
        world.insert_resource(WaterLensSettings::default());
        world.insert_resource(WaterLensState::default());
        world.insert_resource(UnderwaterMediumSettings::default());
        world.insert_resource(UnderwaterMediumState::default());
        world
    }

    #[test]
    fn settings_round_trip_and_the_camera_reads_back() {
        let mut world = world();
        let got = get_underwater(&world).unwrap();
        assert_eq!(got["camera"]["underwater"], json!(false));
        assert_eq!(got["tier"], json!("auto"));
        assert_eq!(got["effective_tier"], json!("full"));
        assert_eq!(got["preset"], Value::Null);
        assert_eq!(got["layer"], Value::Null);

        let reply = set_underwater(
            &mut world,
            &json!({
                "preset": "tropical",
                "particulates": { "count": 1500, "drift": [0.0, -0.1, 0.0] },
                "surface_height": 4.5,
                "tier": "no_shafts"
            }),
        )
        .unwrap();
        assert_eq!(reply["before"]["tier"], json!("auto"));
        assert_eq!(reply["after"]["tier"], json!("no_shafts"));
        assert_eq!(reply["after"]["preset"], json!("tropical"));
        let optics = *world.resource::<UnderwaterOptics>();
        assert_eq!(optics.preset, Some(WaterOpticsPreset::Tropical));
        assert_eq!(optics.clarity, WaterOpticsPreset::Tropical.default_clarity());
        assert_eq!(optics.particulates.count, 1500);
        assert_eq!(optics.particulates.drift, [0.0, -0.1, 0.0]);
        assert_eq!(optics.surface_height, Some(4.5));
        assert_eq!(optics.tier, Some(UnderwaterOpticsTier::NoShafts));

        set_underwater(
            &mut world,
            &json!({ "preset": null, "surface_height": null, "tier": "auto" }),
        )
        .unwrap();
        let optics = *world.resource::<UnderwaterOptics>();
        assert_eq!(
            (optics.preset, optics.surface_height, optics.tier),
            (None, None, None)
        );

        let mut water = WaterCamera::default();
        water.record(
            [0.0, -3.0, 0.0],
            Some((
                Some(0.0),
                regia_render::UnderwaterFog::new([0.3, 0.05, 0.03], [0.0, 0.1, 0.2]),
            )),
        );
        world.insert_resource(water);
        let got = get_underwater(&world).unwrap();
        assert_eq!(got["camera"]["underwater"], json!(true));
        assert_eq!(got["camera"]["just_changed"], json!(true));
        assert_eq!(got["camera"]["depth_m"], json!(3.0));
        assert_eq!(got["camera"]["crossings"], json!(1));
    }

    #[test]
    fn water_underwater_methods_control_presets_lens_and_medium() {
        let mut world = world();
        world.spawn(WaterBody::plane(
            [0.0, 0.0, 0.0],
            [50.0, 50.0],
            regia_terrain::WaterLook::default(),
        ));

        let st = water_underwater_state(&world).unwrap();
        assert_eq!(st["preset"], Value::Null);
        assert_eq!(st["lens"]["wet"], json!(false));
        assert_eq!(st["medium"]["enabled"], json!(false));

        let res = water_underwater_set_preset(
            &mut world,
            &json!({ "preset": "tropical", "clarity": 0.9, "apply_bodies": true }),
        )
        .unwrap();
        assert_eq!(res["after"]["preset"], json!("tropical"));
        assert!(res["after"]["visibility_m"].as_f64().unwrap() > 100.0);

        let body_look = world.query::<&WaterBody>().single(&world).unwrap().look;
        let expected = water_optics(WaterOpticsPreset::Tropical, 0.9);
        assert_eq!(body_look.absorption, expected.absorption);

        let lens_res = water_underwater_set_lens(
            &mut world,
            &json!({ "rain_rate": 0.6, "spray": 0.8, "glare_strength": 0.5 }),
        )
        .unwrap();
        assert_eq!(lens_res["after"]["wet"], json!(true));
        assert!((lens_res["after"]["rain_rate"].as_f64().unwrap() - 0.6).abs() < 1e-6);
        assert_eq!(lens_res["after"]["glare_strength"], json!(0.5));

        let cleared = water_underwater_set_lens(&mut world, &json!({ "clear": true })).unwrap();
        assert_eq!(cleared["after"]["wet"], json!(false));

        let med_res = water_underwater_set_medium(
            &mut world,
            &json!({
                "enabled": true,
                "line_width_px": 14.0,
                "bed_reflectance": [0.72, 0.68, 0.56],
                "wave_amplitude": 0.02,
                "surface_height": 0.5
            }),
        )
        .unwrap();
        assert_eq!(med_res["after"]["enabled"], json!(true));
        assert_eq!(med_res["after"]["line_width_px"], json!(14.0));
        assert_eq!(world.resource::<UnderwaterOptics>().surface_height, Some(0.5));
    }

    #[test]
    fn bad_input_is_refused_and_leaves_the_settings_alone() {
        let mut world = world();
        let before = *world.resource::<UnderwaterOptics>();
        for bad in [
            json!({ "preset": "arctic" }),
            json!({ "clarity": 1.5 }),
            json!({ "shafts": { "range": 120.0 } }),
            json!({ "particulates": { "count": -5 } }),
            json!({ "particulates": { "count": 10_000_000 } }),
            json!({ "particulates": { "drift": [0.0, 1.0] } }),
            json!({ "particulates": { "size": 0.0 } }),
            json!({ "surface_height": "sea" }),
            json!({ "tier": "ultra" }),
            json!({ "tier": 2 }),
            json!({ "preset": "tropical", "tier": "ultra" }),
        ] {
            let err = set_underwater(&mut world, &bad).expect_err("refused");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{bad}");
            assert_eq!(*world.resource::<UnderwaterOptics>(), before, "{bad}");
        }
        assert!(water_underwater_set_preset(&mut world, &json!({ "preset": "bogus" })).is_err());
        assert!(water_underwater_set_lens(&mut world, &json!({ "rain_rate": 2.0 })).is_err());
        assert!(water_underwater_set_medium(&mut world, &json!({ "line_width_px": -1.0 })).is_err());
        assert!(get_underwater(&World::new()).is_err());
        assert!(water_underwater_state(&World::new()).is_err());
    }
}
