// SPDX-License-Identifier: MPL-2.0
//! `render.headless_draw` (ADR-12512): a headless app draws its window views offscreen every frame,
//! pipelined and without readback, so the renderer's GPU timings measure the frame with the card
//! as busy as a windowed game keeps it.

use regia_app::prelude::*;
use regia_render::headless_draw::HeadlessViewDraw;
use regia_render::{HeadlessRender, RuntimeRenderer};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn state(world: &World) -> Value {
    let draw = world.get_resource::<HeadlessViewDraw>();
    let size = draw.and_then(HeadlessViewDraw::size);
    json!({
        "drawing": size.is_some(),
        "width": size.map(|(w, _)| w),
        "height": size.map(|(_, h)| h),
        "overlay": draw.is_some_and(HeadlessViewDraw::overlay),
        "frames": draw.map_or(0, HeadlessViewDraw::frames),
        "error": draw.and_then(HeadlessViewDraw::error),
    })
}

fn dimension(params: &Value, key: &str, default: u32) -> Result<u32, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be a positive integer"))),
    }
}

/// `render.headless_draw { on?, width?, height?, overlay? }`: starts (`on: true`), stops
/// (`on: false`) or, without `on`, reports the draw.
#[doc(hidden)]
pub fn headless_draw(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world.get_resource::<HeadlessRender>().is_some_and(|h| h.0)
        || !world.contains_resource::<RuntimeRenderer>()
    {
        return Err(RpcError::not_found(
            "no headless renderer: a windowed app draws its views every frame already",
            "run the host headless (RenderPlugin { headless: true })",
        ));
    }
    let on = match params.get("on") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_bool()
                .ok_or_else(|| RpcError::invalid_params("`on` must be a boolean"))?,
        ),
    };
    let before = state(world);
    match on {
        None => return Ok(before),
        Some(true) => {
            let width = dimension(params, "width", 1920)?;
            let height = dimension(params, "height", 1080)?;
            if let Some(device) = world.get_resource::<regia_render::RenderDevice>() {
                let max_side = device.device.limits().max_texture_dimension_2d;
                if width > max_side || height > max_side {
                    return Err(RpcError::invalid_params(format!(
                        "size {width}x{height} exceeds device max_texture_dimension_2d ({max_side})"
                    )));
                }
            }
            let overlay = match params.get("overlay") {
                None | Some(Value::Null) => false,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| RpcError::invalid_params("`overlay` must be a boolean"))?,
            };
            world
                .get_resource_or_insert_with(HeadlessViewDraw::default)
                .start(width, height, overlay)
                .map_err(RpcError::invalid_params)?;
        }
        Some(false) => {
            if let Some(mut draw) = world.get_resource_mut::<HeadlessViewDraw>() {
                draw.stop();
            }
        }
    }
    Ok(json!({ "before": before, "after": state(world) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headless_world() -> World {
        let mut world = World::new();
        world.insert_resource(HeadlessRender(true));
        world.insert_resource(RuntimeRenderer::default());
        world
    }

    #[test]
    fn starts_reports_and_stops_the_draw() {
        let mut world = headless_world();
        let report = headless_draw(&mut world, &json!({})).expect("report");
        assert_eq!(report["drawing"], false);
        let started =
            headless_draw(&mut world, &json!({ "on": true, "width": 2560, "height": 1440 })).expect("start");
        assert_eq!(started["before"]["drawing"], false);
        assert_eq!(
            started["after"],
            json!({ "drawing": true, "width": 2560, "height": 1440, "overlay": false, "frames": 0, "error": null })
        );
        let stopped = headless_draw(&mut world, &json!({ "on": false })).expect("stop");
        assert_eq!(stopped["after"]["drawing"], false);
        assert_eq!(stopped["after"]["width"], Value::Null);
    }

    #[test]
    fn refuses_bad_params_and_windowed_apps() {
        let mut world = headless_world();
        for params in [
            json!({ "on": "yes" }),
            json!({ "on": true, "width": 0 }),
            json!({ "on": true, "height": -4 }),
            json!({ "on": true, "width": 99_999 }),
            json!({ "on": true, "overlay": 1 }),
        ] {
            let error = headless_draw(&mut world, &params).expect_err("refused");
            assert_eq!(error.data.expect("data")["code"], "F0002", "{params}");
        }
        assert_eq!(
            headless_draw(&mut world, &json!({})).expect("report")["drawing"],
            false
        );
        let mut windowed = World::new();
        windowed.insert_resource(HeadlessRender(false));
        windowed.insert_resource(RuntimeRenderer::default());
        let error = headless_draw(&mut windowed, &json!({ "on": true })).expect_err("windowed");
        assert_eq!(error.data.expect("data")["code"], "F0003");
    }
}
