// SPDX-License-Identifier: MPL-2.0
//! `render.get_fog` / `render.set_fog` (ADR-11442, book/agents/fog.md): the view's analytic fog
//! (`RenderSettings.fog`, `regia_render::FogSettings`), its mode (exponential height fog or a
//! linear distance band) and the CPU amount at chosen distances, the same formula the shaders
//! use.

use regia_app::prelude::*;
use regia_render::{FogMode, FogSettings, RenderSettings, fog_factor};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn missing() -> RpcError {
    RpcError::not_found(
        "no RenderSettings resource: this app has no runtime renderer",
        "add regia_render::RenderPlugin",
    )
}

/// The JSON view of `fog`; `amounts` holds `[distance, amount]` at each of `distances` for a
/// point at height `height`.
fn describe(fog: &FogSettings, distances: &[f32], height: f32) -> Value {
    let band = fog.mode.linear_band();
    let amounts: Vec<Value> = distances
        .iter()
        .map(|&d| json!([d, fog_factor(d, height, fog)]))
        .collect();
    json!({
        "enabled": fog.enabled,
        "mode": fog.mode.as_str(),
        "start": band.map(|(s, _)| s),
        "end": band.map(|(_, e)| e),
        "density": fog.density,
        "height_falloff": fog.height_falloff,
        "base_height": fog.base_height,
        "color": fog.color,
        "sky_inscatter": fog.sky_inscatter,
        "amounts": amounts,
    })
}

/// `v` as a finite `f32`: a finite JSON number past the `f32` range would become infinity.
fn finite_f32(v: &Value) -> Option<f32> {
    v.as_f64().map(|x| x as f32).filter(|x| x.is_finite())
}

fn f32_param(params: &Value, name: &str) -> Result<Option<f32>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match finite_f32(v) {
            Some(x) => Ok(Some(x)),
            _ => Err(RpcError::wrong_type(name, "a finite number")),
        },
    }
}

fn bool_param(params: &Value, name: &str) -> Result<Option<bool>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| RpcError::wrong_type(name, "a boolean")),
    }
}

fn distances_param(params: &Value) -> Result<Vec<f32>, RpcError> {
    match params.get("distances") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) if items.len() <= 64 => items
            .iter()
            .map(|v| match finite_f32(v) {
                Some(x) if x >= 0.0 => Ok(x),
                _ => Err(RpcError::wrong_type(
                    "distances",
                    "an array of up to 64 distances >= 0",
                )),
            })
            .collect(),
        Some(_) => Err(RpcError::wrong_type(
            "distances",
            "an array of up to 64 distances >= 0",
        )),
    }
}

/// `render.get_fog { distances?, height? }`.
pub(crate) fn get_fog(world: &World, params: &Value) -> Result<Value, RpcError> {
    let distances = distances_param(params)?;
    let height = f32_param(params, "height")?.unwrap_or(0.0);
    let settings = world.get_resource::<RenderSettings>().ok_or_else(missing)?;
    Ok(describe(&settings.fog, &distances, height))
}

/// The settings `params` asks for on top of `fog`.
fn apply(mut fog: FogSettings, params: &Value) -> Result<FogSettings, RpcError> {
    if let Some(on) = bool_param(params, "enabled")? {
        fog.enabled = on;
    }
    let start = f32_param(params, "start")?;
    let end = f32_param(params, "end")?;
    match params.get("mode") {
        None | Some(Value::Null) => {
            if let FogMode::Linear { start: s, end: e } = fog.mode {
                fog.mode = FogMode::Linear {
                    start: start.unwrap_or(s),
                    end: end.unwrap_or(e),
                };
            } else if start.is_some() || end.is_some() {
                return Err(RpcError::invalid_params(
                    "`start` / `end` need `mode: \"linear\"` (the fog is exponential)",
                ));
            }
        }
        Some(Value::String(name)) if name == "exponential" => {
            fog.mode = FogMode::Exponential;
        }
        Some(Value::String(name)) if name == "linear" => {
            let (s, e) = fog.mode.linear_band().unwrap_or((0.0, 0.0));
            let (Some(start), Some(end)) = (start.or((e > 0.0).then_some(s)), end.or((e > 0.0).then_some(e)))
            else {
                return Err(RpcError::invalid_params(
                    "`mode: \"linear\"` needs `start` and `end` (metres from the eye)",
                ));
            };
            fog.mode = FogMode::Linear { start, end };
        }
        Some(_) => return Err(RpcError::wrong_type("mode", "\"exponential\" or \"linear\"")),
    }
    if let FogMode::Linear { start, end } = fog.mode
        && (start < 0.0 || end <= start)
    {
        return Err(RpcError::invalid_params(format!(
            "linear fog needs 0 <= start < end (got start {start}, end {end})"
        )));
    }
    if let Some(d) = f32_param(params, "density")? {
        fog.density = d.max(0.0);
    }
    if let Some(k) = f32_param(params, "height_falloff")? {
        fog.height_falloff = k.max(0.0);
    }
    if let Some(h) = f32_param(params, "base_height")? {
        fog.base_height = h;
    }
    if let Some(sky) = bool_param(params, "sky_inscatter")? {
        fog.sky_inscatter = sky;
    }
    match params.get("color") {
        None | Some(Value::Null) => {}
        Some(Value::Array(c)) if c.len() == 3 => {
            let mut rgb = [0.0f32; 3];
            for (slot, v) in rgb.iter_mut().zip(c) {
                match finite_f32(v) {
                    Some(x) if x >= 0.0 => *slot = x,
                    _ => return Err(RpcError::wrong_type("color", "[r, g, b] (linear, >= 0)")),
                }
            }
            fog.color = rgb;
        }
        Some(_) => return Err(RpcError::wrong_type("color", "[r, g, b] (linear, >= 0)")),
    }
    Ok(fog)
}

/// `render.set_fog { enabled?, mode?, start?, end?, color?, density?, height_falloff?,
/// base_height?, sky_inscatter? }`: answers `{ before, after }`.
pub(crate) fn set_fog(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut settings = world.get_resource_mut::<RenderSettings>().ok_or_else(missing)?;
    let before = settings.fog;
    let after = apply(before, params)?;
    settings.fog = after;
    Ok(json!({ "before": describe(&before, &[], 0.0), "after": describe(&after, &[], 0.0) }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn world() -> World {
        let mut world = World::new();
        world.insert_resource(RenderSettings::default());
        world
    }

    #[test]
    fn linear_band_round_trips_and_reports_amounts() {
        let mut world = world();
        let reply = set_fog(
            &mut world,
            &json!({ "enabled": true, "mode": "linear", "start": 50.0, "end": 175.0, "color": [0.212, 0.06, 0.006] }),
        )
        .unwrap();
        assert_eq!(reply["after"]["mode"], "linear");
        assert_eq!(reply["before"]["mode"], "exponential");
        let got = get_fog(&world, &json!({ "distances": [10.0, 112.5, 400.0] })).unwrap();
        assert_eq!(got["start"], 50.0);
        assert_eq!(got["end"], 175.0);
        let amounts = got["amounts"].as_array().unwrap();
        assert_eq!(amounts[0][1], 0.0);
        assert!((amounts[1][1].as_f64().unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(amounts[2][1], 1.0);
        // Moving only the end keeps the mode and the start.
        set_fog(&mut world, &json!({ "end": 300.0 })).unwrap();
        let got = get_fog(&world, &json!({})).unwrap();
        assert_eq!(
            (got["start"].as_f64(), got["end"].as_f64()),
            (Some(50.0), Some(300.0))
        );
        set_fog(&mut world, &json!({ "mode": "exponential" })).unwrap();
        assert_eq!(get_fog(&world, &json!({})).unwrap()["start"], Value::Null);
    }

    #[test]
    fn bad_input_is_refused_and_leaves_the_fog_alone() {
        let mut world = world();
        let before = world.resource::<RenderSettings>().fog;
        for bad in [
            json!({ "mode": "linear" }),
            json!({ "mode": "linear", "start": 80.0, "end": 20.0 }),
            json!({ "mode": "cubic" }),
            json!({ "start": 10.0 }),
            json!({ "color": [1.0, 0.0] }),
            json!({ "enabled": "yes" }),
        ] {
            let err = set_fog(&mut world, &bad).expect_err("refused");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
        assert_eq!(world.resource::<RenderSettings>().fog, before);
        assert!(get_fog(&world, &json!({ "distances": [-1.0] })).is_err());
        assert!(get_fog(&World::new(), &json!({})).is_err());
    }

    /// A finite JSON number past the f32 range becomes infinity when it is stored as f32: the
    /// colour reaches the fog shader's `mix` (NaN where the fog amount is 0) and a linear end of
    /// 1e39 is stored as `Linear { 0, inf }`, which the renderer treats as exponential while the
    /// reply says linear. Each is refused, as a non-finite number is.
    #[test]
    fn review_b_numbers_past_the_f32_range_are_refused() {
        let mut world = world();
        let before = world.resource::<RenderSettings>().fog;
        for bad in [
            json!({ "color": [1e39, 0.0, 0.0] }),
            json!({ "density": 1e39 }),
            json!({ "height_falloff": 1e39 }),
            json!({ "base_height": -1e39 }),
            json!({ "enabled": true, "mode": "linear", "start": 0.0, "end": 1e39 }),
        ] {
            assert!(set_fog(&mut world, &bad).is_err(), "{bad} was accepted");
            assert_eq!(world.resource::<RenderSettings>().fog, before, "{bad}");
        }
        assert!(get_fog(&world, &json!({ "distances": [1e39] })).is_err());
    }
}
