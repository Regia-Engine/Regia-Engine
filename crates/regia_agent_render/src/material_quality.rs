// SPDX-License-Identifier: MPL-2.0
//! Material quality levels and the flat ambient's own color (ADR-14655).
//!
//! `render.material_quality` / `render.set_material_quality` / `render.prewarm_material_quality`
//! read and drive the level `MaterialScheme` components draw at; `render.get_ambient_color` /
//! `render.set_ambient_color` read and set `Environment::ambient_color`, the color the flat
//! ambient takes instead of the procedural sky's colors.

use regia_app::prelude::*;
use regia_render::{
    Environment, FrameRenderer, MaterialQualityLevel, MaterialQualityPrewarm, MaterialQualityPrewarmReport,
    MaterialQualityStats, RuntimeRenderer,
};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn missing() -> RpcError {
    RpcError::not_found(
        "no runtime renderer: this app has no RuntimeRenderer",
        "add regia_render::RenderPlugin",
    )
}

fn level_names() -> String {
    MaterialQualityLevel::ALL
        .iter()
        .map(|level| level.name())
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_level(value: &Value, what: &str) -> Result<MaterialQualityLevel, RpcError> {
    value
        .as_str()
        .and_then(MaterialQualityLevel::parse)
        .ok_or_else(|| {
            RpcError::invalid_params(format!("`{what}` must be one of {} (got {value})", level_names()))
        })
}

fn quality_state(world: &World) -> Result<Value, RpcError> {
    let renderer = world.get_resource::<RuntimeRenderer>().ok_or_else(missing)?;
    let stats = world
        .get_resource::<MaterialQualityStats>()
        .cloned()
        .unwrap_or_default();
    let prewarm = world
        .get_resource::<MaterialQualityPrewarmReport>()
        .cloned()
        .unwrap_or_default();
    let pending: Option<Vec<&str>> = world
        .get_resource::<MaterialQualityPrewarm>()
        .map(|request| request.levels.iter().map(|level| level.name()).collect());
    Ok(json!({
        "level": renderer.0.material_scheme_level().name(),
        "follow_shadows": renderer.0.material_scheme_follows_shadows(),
        "drawn_level": stats.level.name(),
        "schemed_entities": stats.schemed_entities,
        "meshes_swapped": stats.meshes_swapped,
        "empty_schemes": stats.empty_schemes,
        "resolutions": {
            "high": stats.resolutions[0],
            "medium": stats.resolutions[1],
            "low": stats.resolutions[2],
            "lowest": stats.resolutions[3],
        },
        "level_changes": stats.level_changes,
        "pipelines_since_level_change": stats.pipelines_since_level_change,
        "view_material_swaps": regia_render::with_texture_view_stats(|views| views.material_swaps),
        "prewarm": {
            "pending": pending,
            "levels": prewarm.levels.iter().map(|level| level.name()).collect::<Vec<_>>(),
            "materials": prewarm.materials,
            "error": prewarm.error,
        },
    }))
}

/// `render.material_quality`.
#[doc(hidden)]
pub fn material_quality(world: &World) -> Result<Value, RpcError> {
    quality_state(world)
}

/// `render.set_material_quality { level?, follow_shadows? }`.
#[doc(hidden)]
pub fn set_material_quality(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let level = match params.get("level") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_level(value, "level")?),
    };
    let follow = match params.get("follow_shadows") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_bool()
                .ok_or_else(|| RpcError::invalid_params("`follow_shadows` must be true or false"))?,
        ),
    };
    if level.is_none() && follow.is_none() {
        return Err(RpcError::invalid_params(format!(
            "give `level` ({}) and/or `follow_shadows` (true or false)",
            level_names()
        )));
    }
    let before = quality_state(world)?;
    {
        let mut renderer = world.get_resource_mut::<RuntimeRenderer>().ok_or_else(missing)?;
        if let Some(level) = level {
            renderer.0.set_material_scheme_level(level);
        }
        if let Some(follow) = follow {
            renderer.0.set_material_scheme_follows_shadows(follow);
        }
    }
    let after = quality_state(world)?;
    Ok(json!({ "before": before, "after": after }))
}

/// `render.prewarm_material_quality { levels }`.
#[doc(hidden)]
pub fn prewarm_material_quality(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let shape = format!("`levels` must be a non-empty array of {}", level_names());
    let values = crate::params::opt_array(params, "levels")?
        .filter(|values| !values.is_empty())
        .ok_or_else(|| RpcError::invalid_params(shape.clone()))?;
    let mut levels = Vec::with_capacity(values.len());
    for value in values {
        let level = parse_level(value, "levels")?;
        if !levels.contains(&level) {
            levels.push(level);
        }
    }
    if world.get_resource::<RuntimeRenderer>().is_none() {
        return Err(missing());
    }
    let names: Vec<&str> = levels.iter().map(|level| level.name()).collect();
    world.insert_resource(MaterialQualityPrewarm { levels });
    Ok(json!({ "queued": names }))
}

fn color_state(world: &World) -> Result<Value, RpcError> {
    let renderer = world.get_resource::<RuntimeRenderer>().ok_or_else(missing)?;
    let scene = world.get_resource::<Environment>().map(|env| env.ambient_color);
    Ok(json!({
        "rgb": scene.flatten(),
        "drawn_rgb": renderer.0.ambient_color(),
        "ibl": world.get_resource::<Environment>().map(|env| env.ibl),
        "max": FrameRenderer::AMBIENT_TINT_MAX,
    }))
}

/// The `rgb` parameter: `null` (the sky's colors) or three numbers of 0 or more.
fn rgb_param(params: &Value) -> Result<Option<[f32; 3]>, RpcError> {
    let shape = "`rgb` must be null or three numbers of 0 or more (linear)";
    let Some(value) = params.get("rgb") else {
        return Err(RpcError::invalid_params(
            "`rgb` (three linear channels, or null for the sky's colors) is required",
        ));
    };
    if value.is_null() {
        return Ok(None);
    }
    let values = value
        .as_array()
        .filter(|values| values.len() == 3)
        .ok_or_else(|| RpcError::invalid_params(shape))?;
    let mut rgb = [0.0f32; 3];
    for (slot, value) in rgb.iter_mut().zip(values) {
        let channel = value.as_f64().ok_or_else(|| RpcError::invalid_params(shape))?;
        if channel < 0.0 {
            return Err(RpcError::invalid_params(format!(
                "`rgb` channels must be 0 or more (got {channel})"
            )));
        }
        // Clamped in f64: a channel past `f32::MAX` would cast to infinity, which the renderer
        // reads as a bad value (1) rather than as a channel over the top.
        *slot = channel.min(f64::from(FrameRenderer::AMBIENT_TINT_MAX)) as f32;
    }
    Ok(Some(rgb))
}

/// `render.get_ambient_color`.
#[doc(hidden)]
pub fn get_ambient_color(world: &World) -> Result<Value, RpcError> {
    color_state(world)
}

/// `render.set_ambient_color { rgb }`: sets the scene's `Environment::ambient_color` (which the
/// extract hands the renderer every frame) and the renderer's copy, so the next frame draws it.
#[doc(hidden)]
pub fn set_ambient_color(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let rgb = rgb_param(params)?;
    let before = color_state(world)?;
    world
        .get_resource_mut::<RuntimeRenderer>()
        .ok_or_else(missing)?
        .0
        .set_ambient_color(rgb);
    let clamped = world
        .get_resource::<RuntimeRenderer>()
        .and_then(|r| r.0.ambient_color());
    match world.get_resource_mut::<Environment>() {
        Some(mut env) => env.ambient_color = clamped,
        None => world.insert_resource(Environment::default().with_ambient_color(clamped)),
    }
    let after = color_state(world)?;
    Ok(json!({ "before": before, "after": after }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn world() -> World {
        let mut world = World::new();
        world.insert_resource(RuntimeRenderer(FrameRenderer::default()));
        world.init_resource::<MaterialQualityStats>();
        world
    }

    #[test]
    fn a_world_without_a_renderer_answers_not_found() {
        let mut world = World::new();
        assert!(material_quality(&world).is_err());
        assert!(get_ambient_color(&world).is_err());
        for error in [
            set_material_quality(&mut world, &json!({ "level": "low" })).expect_err("no renderer"),
            prewarm_material_quality(&mut world, &json!({ "levels": ["low"] })).expect_err("no renderer"),
            set_ambient_color(&mut world, &json!({ "rgb": [0, 0, 1] })).expect_err("no renderer"),
        ] {
            assert_ne!(error.code, crate::protocol::INVALID_PARAMS);
        }
    }

    #[test]
    fn the_level_and_follow_flag_round_trip() {
        let mut world = world();
        let state = material_quality(&world).unwrap();
        assert_eq!(state["level"], "high", "high by default");
        assert_eq!(state["follow_shadows"], false);
        let answer = set_material_quality(&mut world, &json!({ "level": "low" })).unwrap();
        assert_eq!(answer["before"]["level"], "high");
        assert_eq!(answer["after"]["level"], "low");
        let answer = set_material_quality(&mut world, &json!({ "follow_shadows": true })).unwrap();
        assert_eq!(answer["after"]["follow_shadows"], true);
        assert_eq!(answer["after"]["level"], "low", "the held level stays");
    }

    #[test]
    fn bad_levels_are_refused() {
        let mut world = world();
        for bad in [
            json!({}),
            json!({ "level": "ultra" }),
            json!({ "level": 2 }),
            json!({ "follow_shadows": "yes" }),
        ] {
            let error = set_material_quality(&mut world, &bad).expect_err("refused");
            assert_eq!(error.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
        for bad in [
            json!({}),
            json!({ "levels": [] }),
            json!({ "levels": "low" }),
            json!({ "levels": ["low", "ultra"] }),
        ] {
            let error = prewarm_material_quality(&mut world, &bad).expect_err("refused");
            assert_eq!(error.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
    }

    #[test]
    fn a_prewarm_request_is_queued_once_per_level() {
        let mut world = world();
        let answer =
            prewarm_material_quality(&mut world, &json!({ "levels": ["high", "low", "high"] })).unwrap();
        assert_eq!(answer["queued"], json!(["high", "low"]));
        assert_eq!(
            world.resource::<MaterialQualityPrewarm>().levels,
            vec![MaterialQualityLevel::High, MaterialQualityLevel::Low]
        );
        assert_eq!(
            material_quality(&world).unwrap()["prewarm"]["pending"],
            json!(["high", "low"])
        );
    }

    #[test]
    fn the_ambient_color_reaches_the_environment_and_the_renderer() {
        let mut world = world();
        world.insert_resource(Environment::new(false, 18_000.0));
        assert_eq!(
            get_ambient_color(&world).unwrap()["rgb"],
            Value::Null,
            "the sky's colors by default"
        );
        let answer = set_ambient_color(&mut world, &json!({ "rgb": [0, 0, 1] })).unwrap();
        assert_eq!(answer["after"]["rgb"], json!([0.0, 0.0, 1.0]));
        assert_eq!(answer["after"]["drawn_rgb"], json!([0.0, 0.0, 1.0]));
        assert_eq!(
            world.resource::<Environment>().ambient_color,
            Some([0.0, 0.0, 1.0])
        );
        let answer = set_ambient_color(&mut world, &json!({ "rgb": [1.0e9, 0, 0] })).unwrap();
        assert_eq!(
            answer["after"]["rgb"],
            json!([FrameRenderer::AMBIENT_TINT_MAX, 0.0, 0.0])
        );
        let answer = set_ambient_color(&mut world, &json!({ "rgb": [0, 1.0e39, 0] })).unwrap();
        assert_eq!(
            answer["after"]["rgb"],
            json!([0.0, FrameRenderer::AMBIENT_TINT_MAX, 0.0]),
            "a channel past f32::MAX clamps to the top, not to 1"
        );
        let answer = set_ambient_color(&mut world, &json!({ "rgb": null })).unwrap();
        assert_eq!(answer["after"]["rgb"], Value::Null);
        assert_eq!(world.resource::<Environment>().ambient_color, None);
        for bad in [
            json!({}),
            json!({ "rgb": [1, 0] }),
            json!({ "rgb": [1, -1, 0] }),
            json!({ "rgb": "blue" }),
        ] {
            let error = set_ambient_color(&mut world, &bad).expect_err("refused");
            assert_eq!(error.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
    }
}
