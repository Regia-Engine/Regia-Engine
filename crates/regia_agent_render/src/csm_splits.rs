// SPDX-License-Identifier: MPL-2.0
//! `render.get_csm_splits` / `render.set_csm_splits` (ADR-14592): set the sun cascades' far planes by hand instead of
//! the automatic practical split scheme, and read back the planes the last frame drew with.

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
        "splits": renderer.0.csm_splits(),
        "far_planes": renderer.0.csm_far_planes(),
        "max_m": FrameRenderer::SUN_SHADOW_RANGE_MAX_M,
    }))
}

/// The `splits` parameter: `null` restores the automatic layout, four numbers set the far planes (the renderer
/// validates them).
fn splits_param(params: &Value) -> Result<Option<[f32; 4]>, RpcError> {
    let shape = "`splits` must be four increasing distances in meters, or null for the automatic layout";
    match params.get("splits") {
        Some(Value::Null) => Ok(None),
        Some(Value::Array(values)) if values.len() == 4 => {
            let mut splits = [0.0f32; 4];
            for (slot, value) in splits.iter_mut().zip(values) {
                *slot = value.as_f64().ok_or_else(|| RpcError::invalid_params(shape))? as f32;
            }
            Ok(Some(splits))
        }
        Some(_) => Err(RpcError::invalid_params(shape)),
        None => Err(RpcError::invalid_params(
            "`splits` (four distances in meters, or null) is required",
        )),
    }
}

/// `render.get_csm_splits`.
#[doc(hidden)]
pub fn get(world: &World) -> Result<Value, RpcError> {
    state(world)
}

/// `render.set_csm_splits { splits }`.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let splits = splits_param(params)?;
    let before = state(world)?;
    world
        .get_resource_mut::<RuntimeRenderer>()
        .ok_or_else(missing)?
        .0
        .set_csm_splits(splits)
        .map_err(|error| RpcError::invalid_params(error.to_string()))?;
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
        let error = set(&mut world, &json!({ "splits": [5, 15, 40, 100] })).expect_err("no renderer");
        assert_ne!(error.code, crate::protocol::INVALID_PARAMS);
    }

    #[test]
    fn splits_must_be_four_numbers_or_null() {
        assert_eq!(splits_param(&json!({ "splits": null })).unwrap(), None);
        assert_eq!(
            splits_param(&json!({ "splits": [5, 15, 40.5, 100] })).unwrap(),
            Some([5.0, 15.0, 40.5, 100.0])
        );
        for bad in [
            json!({}),
            json!({ "splits": "near" }),
            json!({ "splits": [5, 15, 40] }),
            json!({ "splits": [5, 15, 40, 100, 200] }),
            json!({ "splits": [5, "15", 40, 100] }),
        ] {
            let error = splits_param(&bad).expect_err("refused");
            assert_eq!(error.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
    }

    #[test]
    fn the_renderer_refuses_a_bad_layout_and_keeps_the_old_one() {
        let mut world = World::new();
        world.insert_resource(RuntimeRenderer(FrameRenderer::default()));
        let answer = set(&mut world, &json!({ "splits": [5, 15, 40, 100] })).unwrap();
        assert_eq!(answer["before"]["splits"], Value::Null);
        assert_eq!(answer["after"]["splits"], json!([5.0, 15.0, 40.0, 100.0]));
        let error = set(&mut world, &json!({ "splits": [5, 40, 15, 100] })).expect_err("not increasing");
        assert_eq!(error.code, crate::protocol::INVALID_PARAMS);
        assert_eq!(get(&world).unwrap()["splits"], json!([5.0, 15.0, 40.0, 100.0]));
        let answer = set(&mut world, &json!({ "splits": null })).unwrap();
        assert_eq!(answer["after"]["splits"], Value::Null);
    }
}
