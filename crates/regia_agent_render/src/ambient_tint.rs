// SPDX-License-Identifier: MPL-2.0
//! `render.get_ambient_tint` / `render.set_ambient_tint` (ADR-14592): a linear RGB multiplier on the flat ambient
//! (the light a frame without image-based lighting takes from `ambient_lux`), so a level can give its shadows a hue
//! without an environment map.

use regia_app::prelude::*;
use regia_render::{FrameRenderer, RuntimeRenderer};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn missing() -> RpcError {
    RpcError::not_found(
        "no runtime renderer: this app has no RuntimeRenderer",
        "add regia_render::RenderPlugin",
    )
}

fn state(world: &World) -> Result<Value, RpcError> {
    let renderer = world.get_resource::<RuntimeRenderer>().ok_or_else(missing)?;
    Ok(json!({
        "rgb": renderer.0.ambient_tint(),
        "max": FrameRenderer::AMBIENT_TINT_MAX,
    }))
}

/// The `rgb` parameter: three numbers of 0 or more (the renderer clamps the top to `AMBIENT_TINT_MAX`).
fn rgb_param(params: &Value) -> Result<[f32; 3], RpcError> {
    let shape = "`rgb` must be three numbers of 0 or more (linear; [1, 1, 1] is untinted)";
    let Some(value) = params.get("rgb") else {
        return Err(RpcError::invalid_params(
            "`rgb` (three linear multipliers, [1, 1, 1] untinted) is required",
        ));
    };
    let values = value
        .as_array()
        .filter(|values| values.len() == 3)
        .ok_or_else(|| RpcError::invalid_params(shape))?;
    let mut rgb = [1.0f32; 3];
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
    Ok(rgb)
}

/// `render.get_ambient_tint`.
#[doc(hidden)]
pub fn get(world: &World) -> Result<Value, RpcError> {
    state(world)
}

/// `render.set_ambient_tint { rgb }`.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let rgb = rgb_param(params)?;
    let before = state(world)?;
    world
        .get_resource_mut::<RuntimeRenderer>()
        .ok_or_else(missing)?
        .0
        .set_ambient_tint(rgb);
    let after = state(world)?;
    Ok(json!({ "before": before, "after": after }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn a_world_without_a_renderer_answers_not_found() {
        let mut world = World::new();
        assert!(get(&world).is_err());
        let error = set(&mut world, &json!({ "rgb": [1, 0, 0] })).expect_err("no renderer");
        assert_ne!(error.code, crate::protocol::INVALID_PARAMS);
    }

    #[test]
    fn rgb_must_be_three_non_negative_numbers() {
        assert_eq!(
            rgb_param(&json!({ "rgb": [1, 0.5, 0] })).unwrap(),
            [1.0, 0.5, 0.0]
        );
        for bad in [
            json!({}),
            json!({ "rgb": null }),
            json!({ "rgb": "red" }),
            json!({ "rgb": [1, 0] }),
            json!({ "rgb": [1, 0, 0, 1] }),
            json!({ "rgb": [1, "0", 0] }),
            json!({ "rgb": [1, -0.5, 0] }),
        ] {
            let error = rgb_param(&bad).expect_err("refused");
            assert_eq!(error.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
    }

    #[test]
    fn the_renderer_keeps_and_clamps_the_tint() {
        let mut world = World::new();
        world.insert_resource(RuntimeRenderer(FrameRenderer::default()));
        assert_eq!(
            get(&world).unwrap()["rgb"],
            json!([1.0, 1.0, 1.0]),
            "untinted by default"
        );
        let answer = set(&mut world, &json!({ "rgb": [1, 0, 0] })).unwrap();
        assert_eq!(answer["before"]["rgb"], json!([1.0, 1.0, 1.0]));
        assert_eq!(answer["after"]["rgb"], json!([1.0, 0.0, 0.0]));
        let answer = set(&mut world, &json!({ "rgb": [1.0e9, 1, 1] })).unwrap();
        assert_eq!(
            answer["after"]["rgb"],
            json!([FrameRenderer::AMBIENT_TINT_MAX, 1.0, 1.0])
        );
        set(&mut world, &json!({ "rgb": [1, 1, 1] })).unwrap();
        let answer = set(&mut world, &json!({ "rgb": [1.0e39, 1.0e300, 1] })).unwrap();
        assert_eq!(
            answer["after"]["rgb"],
            json!([
                FrameRenderer::AMBIENT_TINT_MAX,
                FrameRenderer::AMBIENT_TINT_MAX,
                1.0
            ]),
            "channels past f32::MAX clamp to the top, not to untinted"
        );
    }
}
