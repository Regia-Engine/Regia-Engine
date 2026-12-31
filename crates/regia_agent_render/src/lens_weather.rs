// SPDX-License-Identifier: MPL-2.0
//! Rain and grit on the lens on the agent protocol (`book/agents/lens-weather.md`, ADR-16458):
//!
//! - `render.lens_weather { entity? }` reads a camera's lens weather: its `LensWeather`
//!   component, what its view resolves to (the project's `PostSettings::lens_weather`, replaced
//!   by the component), the wipe direction and speed droplets run at, the pass's row in the
//!   runtime renderer's graph and its counters.
//! - `render.set_lens_weather { entity?, rain?, grit?, wipe_dir?, remove? }` sets it (inserting
//!   the component), or removes the component with `remove: true`; every value is validated
//!   before anything changes.
//!
//! Error reasons (`data.reason`): `camera_missing`, `not_a_camera`, `unknown_field`,
//! `invalid_value`, `nothing_to_remove`.

use std::sync::atomic::Ordering;

use regia_app::prelude::*;
use regia_render::lens_weather::{
    GRIT_RANGE, LENS_WEATHER_PASS_NAME, MAX_WIPE_SPEED, RAIN_RANGE, lens_weather_counters,
};
use regia_render::{LensWeather, RuntimeRenderer};
use serde_json::{Map, Value, json};

use crate::post_volumes::{base_post, check_fields, error, lens_target, missing, object};
use crate::protocol::{self, RpcError};

/// The fields `render.lens_weather` accepts.
pub(crate) const GET_FIELDS: &[&str] = &["entity"];

/// The fields `render.set_lens_weather` accepts.
pub(crate) const SET_FIELDS: &[&str] = &["entity", "rain", "grit", "wipe_dir", "remove"];

fn invalid(reason: &str, message: impl Into<String>) -> RpcError {
    error(
        protocol::INVALID_PARAMS,
        "F0002",
        reason,
        message,
        "see book/agents/lens-weather.md",
    )
}

/// A finite number in `range` (`None` when absent or null).
fn ranged(map: &Map<String, Value>, key: &str, range: (f32, f32)) -> Result<Option<f32>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_f64() {
            Some(v) if v.is_finite() && (f64::from(range.0)..=f64::from(range.1)).contains(&v) => {
                Ok(Some(v as f32))
            }
            _ => Err(invalid(
                "invalid_value",
                format!("`{key}` must be a number from {} to {}", range.0, range.1),
            )),
        },
    }
}

/// `wipe_dir`: `[x, y]`, finite, at most [`MAX_WIPE_SPEED`] long (`None` when absent or null).
fn wipe_param(map: &Map<String, Value>) -> Result<Option<[f32; 2]>, RpcError> {
    let bad = || {
        invalid(
            "invalid_value",
            format!("`wipe_dir` must be [x, y], finite, at most {MAX_WIPE_SPEED} long"),
        )
    };
    match map.get("wipe_dir") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(xy)) if xy.len() == 2 => {
            let coord = |v: &Value| v.as_f64().filter(|c| c.is_finite());
            match (coord(&xy[0]), coord(&xy[1])) {
                (Some(x), Some(y)) if (x * x + y * y).sqrt() <= f64::from(MAX_WIPE_SPEED) => {
                    Ok(Some([x as f32, y as f32]))
                }
                _ => Err(bad()),
            }
        }
        Some(_) => Err(bad()),
    }
}

fn weather_json(weather: &LensWeather) -> Value {
    let wipe = weather.wipe();
    json!({
        "rain": weather.rain,
        "grit": weather.grit,
        "wipe_dir": weather.wipe_dir,
        "active": weather.is_active(),
        "running": wipe.is_some(),
        "wipe_axis": wipe.map(|(dir, _)| dir),
        "wipe_speed": wipe.map_or(0.0, |(_, speed)| speed),
    })
}

/// The pass's row in the runtime renderer's graph, `null` without a runtime renderer.
fn pass_json(world: &World) -> Value {
    let Some(renderer) = world.get_resource::<RuntimeRenderer>() else {
        return Value::Null;
    };
    let report = renderer.0.graph_report();
    match report
        .extensions
        .iter()
        .find(|p| p.name == LENS_WEATHER_PASS_NAME)
    {
        Some(info) => json!({
            "registered": true,
            "runs": info.runs,
            "failures": info.failures,
            "last_frame": info.last_frame,
            "last_error": info.last_error,
            "last_cpu_ms": info.last_cpu_ms,
        }),
        None => json!({ "registered": false }),
    }
}

/// `render.lens_weather { entity? }`.
#[doc(hidden)]
pub fn get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, GET_FIELDS)?;
    let camera = lens_target(world, map)?;
    let component = world.get::<LensWeather>(camera).copied();
    let mut post = base_post(world);
    let project = post.lens_weather;
    if let Some(weather) = component {
        weather.apply_camera(&mut post);
    }
    let effective = post.lens_weather.map(|weather| weather.sanitized());
    let counters = lens_weather_counters();
    Ok(json!({
        "entity": camera.to_bits(),
        "has_component": component.is_some(),
        "component": component.as_ref().map(weather_json),
        "project": project.as_ref().map(weather_json),
        "effective": effective.as_ref().map(weather_json),
        "draws": effective.is_some_and(|weather| weather.is_active()),
        "pass": pass_json(world),
        "counters": {
            "views_recorded": counters.views_recorded.load(Ordering::Relaxed),
            "views_idle": counters.views_idle.load(Ordering::Relaxed),
            "copy_skipped": counters.copy_skipped.load(Ordering::Relaxed),
            "target_skipped": counters.target_skipped.load(Ordering::Relaxed),
        },
    }))
}

/// `render.set_lens_weather { entity?, rain?, grit?, wipe_dir?, remove? }`: returns `{ entity,
/// created, removed, before, after }`.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, SET_FIELDS)?;
    let camera = lens_target(world, map)?;
    let existing = world.get::<LensWeather>(camera).copied();
    let remove = match map.get("remove") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(invalid("invalid_value", "`remove` must be true or false")),
    };
    if remove {
        if map.keys().any(|k| k != "remove" && k != "entity") {
            return Err(invalid(
                "invalid_value",
                "`remove: true` takes no values; remove, then set",
            ));
        }
        if existing.is_none() {
            return Err(missing(
                "nothing_to_remove",
                format!("camera {} has no LensWeather", camera.to_bits()),
                "the camera already uses the project's lens weather",
            ));
        }
        world.entity_mut(camera).remove::<LensWeather>();
        return Ok(json!({
            "entity": camera.to_bits(),
            "created": false,
            "removed": true,
            "before": existing.as_ref().map(weather_json),
            "after": Value::Null,
        }));
    }
    let rain = ranged(map, "rain", RAIN_RANGE)?;
    let grit = ranged(map, "grit", GRIT_RANGE)?;
    let wipe_dir = wipe_param(map)?;
    let mut weather = existing.unwrap_or_default();
    if let Some(v) = rain {
        weather.rain = v;
    }
    if let Some(v) = grit {
        weather.grit = v;
    }
    if let Some(v) = wipe_dir {
        weather.wipe_dir = v;
    }
    world.entity_mut(camera).insert(weather);
    Ok(json!({
        "entity": camera.to_bits(),
        "created": existing.is_none(),
        "removed": false,
        "before": existing.as_ref().map(weather_json),
        "after": weather_json(&weather),
    }))
}

#[cfg(test)]
mod tests {
    use regia_render::{Camera, PostSettings, RenderSettings};
    use regia_scene::{GlobalTransform, Transform};

    use super::*;

    fn reason(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    fn world_with_camera() -> (World, Entity) {
        let mut world = World::new();
        world.insert_resource(RenderSettings::default());
        let camera = world
            .spawn((
                Camera::default(),
                GlobalTransform(Transform::default().compute_affine()),
            ))
            .id();
        (world, camera)
    }

    #[test]
    fn a_camera_without_weather_resolves_to_none() {
        let (mut world, camera) = world_with_camera();
        let got = get(&mut world, &json!({})).expect("get");
        assert_eq!(got["entity"], camera.to_bits());
        assert_eq!(got["has_component"], false);
        assert_eq!(got["effective"], Value::Null);
        assert_eq!(got["draws"], false);
        assert_eq!(got["pass"], Value::Null, "no runtime renderer in this world");
        assert_eq!(PostSettings::default().lens_weather, None);
    }

    #[test]
    fn set_inserts_merges_and_removes_the_component() {
        let (mut world, camera) = world_with_camera();
        let made = set(
            &mut world,
            &json!({ "rain": 0.6, "grit": 0.0, "wipe_dir": [0.0, -1.0] }),
        )
        .expect("set");
        assert_eq!(made["created"], true);
        assert_eq!(made["after"]["running"], true);
        assert_eq!(made["after"]["wipe_axis"], json!([0.0, -1.0]));
        assert_eq!(
            world.get::<LensWeather>(camera).copied(),
            Some(LensWeather {
                rain: 0.6,
                grit: 0.0,
                wipe_dir: [0.0, -1.0],
            })
        );
        // A later call changes only what it names.
        let merged = set(&mut world, &json!({ "grit": 0.25 })).expect("merge");
        assert_eq!(merged["created"], false);
        let weather = world.get::<LensWeather>(camera).copied().unwrap_or_default();
        assert_eq!((weather.rain, weather.grit), (0.6, 0.25));
        let got = get(&mut world, &json!({ "entity": camera.to_bits() })).expect("get");
        assert_eq!(got["draws"], true);
        assert_eq!(got["effective"]["grit"], 0.25);
        let removed = set(&mut world, &json!({ "remove": true })).expect("remove");
        assert_eq!(removed["removed"], true);
        assert!(world.get::<LensWeather>(camera).is_none());
        let again = set(&mut world, &json!({ "remove": true })).expect_err("nothing left");
        assert_eq!(reason(&again), "nothing_to_remove");
    }

    #[test]
    fn bad_values_change_nothing() {
        let (mut world, camera) = world_with_camera();
        for params in [
            json!({ "rain": 1.5 }),
            json!({ "grit": -0.1 }),
            json!({ "rain": "heavy" }),
            json!({ "wipe_dir": [0.0] }),
            json!({ "wipe_dir": [9.0, 0.0] }),
            json!({ "wipe_dir": "down" }),
            json!({ "remove": "yes" }),
            json!({ "remove": true, "rain": 0.5 }),
        ] {
            let err = set(&mut world, &params).expect_err("rejected");
            assert_eq!(reason(&err), "invalid_value", "{params}");
            assert!(world.get::<LensWeather>(camera).is_none(), "{params}");
        }
        let err = set(&mut world, &json!({ "snow": 1.0 })).expect_err("unknown");
        assert_eq!(reason(&err), "unknown_field");
        let err = get(&mut world, &json!({ "light": [0.0, 0.0] })).expect_err("unknown");
        assert_eq!(reason(&err), "unknown_field");
    }

    #[test]
    fn targets_must_be_cameras() {
        let mut world = World::new();
        let err = get(&mut world, &json!({})).expect_err("no camera");
        assert_eq!(reason(&err), "camera_missing");
        let plain = world.spawn_empty().id();
        let err =
            set(&mut world, &json!({ "entity": plain.to_bits(), "rain": 0.5 })).expect_err("not a camera");
        assert_eq!(reason(&err), "not_a_camera");
    }

    #[test]
    fn book_and_guide_name_every_field_and_reason() {
        let book = include_str!("../../../book/agents/lens-weather.md");
        for name in SET_FIELDS.iter().chain(GET_FIELDS) {
            assert!(book.contains(&format!("`{name}`")), "book lacks `{name}`");
        }
        for reason in [
            "camera_missing",
            "not_a_camera",
            "unknown_field",
            "invalid_value",
            "nothing_to_remove",
        ] {
            assert!(
                book.contains(&format!("`{reason}`")),
                "book lacks reason `{reason}`"
            );
        }
        let guide = crate::discovery::guide(&json!({ "topic": "lens-weather" }))
            .expect("lens-weather topic exists") // invariant: test-only (cfg(test))
            .to_string();
        for method in ["render.lens_weather", "render.set_lens_weather"] {
            assert!(guide.contains(method), "guide lacks {method}");
            assert!(book.contains(method), "book lacks {method}");
        }
    }
}
