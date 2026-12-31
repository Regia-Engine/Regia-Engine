// SPDX-License-Identifier: MPL-2.0
//! `sky.aurora_get` and `sky.aurora_set` (`book/agents/aurora.md`): read and replace the
//! auroral curtain resource.

use regia_ecs::prelude::*;
use regia_render::AuroraSettings;
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

fn bad_preset(detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "aurora_bad_preset",
        format!("bad aurora preset: {detail}"),
        "preset is \"night\" or \"off\"",
    )
}

fn bad_color(detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "aurora_bad_color",
        format!("bad aurora color_mix: {detail}"),
        "color_mix is three finite numbers, or null to clear the override",
    )
}

fn settings_json(settings: &AuroraSettings) -> Value {
    json!({
        "enabled": settings.enabled,
        "intensity_kr": settings.intensity_kr,
        "band_latitude_deg": settings.band_latitude_deg,
        "direction_deg": settings.direction_deg,
        "speed": settings.speed,
        "color_mix": settings.color_mix,
        "allow_mobile": settings.allow_mobile,
        "time_s": settings.time_s,
        "time_locked": settings.time_locked,
    })
}

fn object_params(params: &Value) -> Result<&Map<String, Value>, RpcError> {
    params
        .as_object()
        .ok_or_else(|| RpcError::wrong_type("params", "an object"))
}

fn take_f32(obj: &Map<String, Value>, key: &str) -> Result<Option<f32>, RpcError> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Number(number)) => {
            let value = number
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| RpcError::wrong_type(key, "a finite number"))?;
            Ok(Some(value as f32))
        }
        Some(_) => Err(RpcError::wrong_type(key, "a number")),
    }
}

fn take_bool(obj: &Map<String, Value>, key: &str) -> Result<Option<bool>, RpcError> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(RpcError::wrong_type(key, "a boolean")),
    }
}

fn parse_mix(value: &Value) -> Result<[f32; 3], RpcError> {
    let Value::Array(items) = value else {
        return Err(bad_color("color_mix must be an array of three numbers"));
    };
    if items.len() != 3 {
        return Err(bad_color("color_mix must hold three numbers"));
    }
    let mut mix = [0.0; 3];
    for (index, item) in items.iter().enumerate() {
        let Some(number) = item.as_f64() else {
            return Err(bad_color("color_mix entries must be numbers"));
        };
        if !number.is_finite() {
            return Err(bad_color("color_mix entries must be finite"));
        }
        mix[index] = number as f32;
    }
    Ok(mix)
}

fn apply_fields(settings: &mut AuroraSettings, obj: &Map<String, Value>) -> Result<(), RpcError> {
    if let Some(enabled) = take_bool(obj, "enabled")? {
        settings.enabled = enabled;
    }
    if let Some(intensity) = take_f32(obj, "intensity_kr")? {
        settings.intensity_kr = intensity;
    }
    if let Some(latitude) = take_f32(obj, "band_latitude_deg")? {
        settings.band_latitude_deg = latitude;
    }
    if let Some(direction) = take_f32(obj, "direction_deg")? {
        settings.direction_deg = direction;
    }
    if let Some(speed) = take_f32(obj, "speed")? {
        settings.speed = speed;
    }
    if let Some(allow) = take_bool(obj, "allow_mobile")? {
        settings.allow_mobile = allow;
    }
    match obj.get("color_mix") {
        None => {}
        Some(Value::Null) => settings.color_mix = None,
        Some(value) => settings.color_mix = Some(parse_mix(value)?),
    }
    let sets_time = obj.contains_key("time_s");
    if let Some(time_s) = take_f32(obj, "time_s")? {
        settings.time_s = time_s;
    }
    if sets_time && !obj.contains_key("time_locked") {
        settings.time_locked = true;
    }
    if let Some(locked) = take_bool(obj, "time_locked")? {
        settings.time_locked = locked;
    }
    Ok(())
}

/// `sky.aurora_get`: the curtain resource, or the defaults when it is absent.
#[doc(hidden)]
pub fn aurora_get(world: &mut World) -> Result<Value, RpcError> {
    let settings = world
        .get_resource::<AuroraSettings>()
        .copied()
        .unwrap_or_default();
    Ok(settings_json(&settings))
}

/// `sky.aurora_set`: start from the current resource, apply `preset` when present, then
/// let each field override that result. Setting `time_s` locks the phase unless `time_locked`
/// is also present.
#[doc(hidden)]
pub fn aurora_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let obj = object_params(params)?;
    let mut settings = world
        .get_resource::<AuroraSettings>()
        .copied()
        .unwrap_or_default();
    if let Some(preset) = obj.get("preset") {
        let Some(name) = preset.as_str() else {
            return Err(bad_preset("preset must be a string"));
        };
        settings = match name {
            "night" => AuroraSettings::night(),
            "off" => AuroraSettings::default(),
            other => return Err(bad_preset(format!("unknown preset `{other}`"))),
        };
    }
    apply_fields(&mut settings, obj)?;
    world.insert_resource(settings);
    Ok(settings_json(&settings))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_of(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(|code| code.as_str())
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn sky_aurora_get_and_sky_aurora_set() {
        let _names = ["sky.aurora_get", "sky.aurora_set"];
        let mut world = World::new();
        let missing = aurora_get(&mut world).expect("defaults");
        assert_eq!(missing["enabled"], json!(false));
        assert!(missing["color_mix"].is_null());

        let night = aurora_set(&mut world, &json!({"preset": "night", "intensity_kr": 40})).expect("night");
        assert_eq!(night["enabled"], json!(true));
        assert_eq!(night["intensity_kr"].as_f64(), Some(40.0));
        assert_eq!(world.resource::<AuroraSettings>().intensity_kr, 40.0);

        let locked = aurora_set(&mut world, &json!({"time_s": 30})).expect("lock");
        assert_eq!(locked["time_s"].as_f64(), Some(30.0));
        assert_eq!(locked["time_locked"], json!(true));
        assert_eq!(locked["enabled"], json!(true));

        let clock = aurora_set(&mut world, &json!({"time_locked": false})).expect("unlock");
        assert_eq!(clock["time_locked"], json!(false));
        assert_eq!(clock["time_s"].as_f64(), Some(30.0));

        let mix = aurora_set(&mut world, &json!({"color_mix": [0.0, 1.0, 0.2]})).expect("mix");
        assert_eq!(mix["color_mix"][1].as_f64(), Some(1.0));

        let err = aurora_set(&mut world, &json!({"preset": "day"})).expect_err("preset");
        assert_eq!(code_of(&err), "aurora_bad_preset");
        let err = aurora_set(&mut world, &json!({"preset": 1})).expect_err("preset type");
        assert_eq!(code_of(&err), "aurora_bad_preset");
        let err = aurora_set(&mut world, &json!({"color_mix": []})).expect_err("mix len");
        assert_eq!(code_of(&err), "aurora_bad_color");
        let err = aurora_set(&mut world, &json!({"enabled": "yes"})).expect_err("bool");
        assert_eq!(code_of(&err), "F0002");

        let off = aurora_set(&mut world, &json!({"preset": "off"})).expect("off");
        assert_eq!(off["enabled"], json!(false));
        assert_eq!(off["intensity_kr"].as_f64(), Some(20.0));
    }
}
