// SPDX-License-Identifier: MPL-2.0
//! Far-field horizon panorama on the agent protocol (ADR-16492,
//! `book/agents/horizon-backdrop.md`).

use regia_app::prelude::World;
use regia_terrain::{HorizonRuntime, cell_center, horizon_enabled};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// `world.horizon_status`: the bake the runtime is showing.
///
/// The same keys come back when no [`HorizonRuntime`] is installed, with
/// `enabled` false and `state` `"absent"`.
pub fn horizon_status(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let Some(runtime) = world.get_resource::<HorizonRuntime>() else {
        return Ok(absent_status());
    };
    Ok(status_value(runtime))
}

/// `world.horizon_rebake`: queue a bake and, when `camera` is set, step one tick.
///
/// `generation` is the generation the request will publish, not the strip on screen.
///
/// # Errors
///
/// `F0003` when no runtime is installed. `F0002` when `camera` is the wrong shape
/// or holds a non-finite number.
pub fn horizon_rebake(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let camera = parse_camera(params)?;
    let Some(mut runtime) = world.get_resource_mut::<HorizonRuntime>() else {
        return Err(RpcError::not_found(
            "no horizon runtime is installed",
            "add TerrainPlugin",
        ));
    };
    let queued = runtime.request_rebake();
    let state = if let Some(eye) = camera {
        runtime.tick(eye).state
    } else {
        runtime.baker().state()
    };
    Ok(json!({
        "generation": queued,
        "state": state.as_str(),
    }))
}

fn absent_status() -> Value {
    let settings = regia_terrain::HorizonSettings::default();
    let eye = [0.0, 10.0, 0.0];
    json!({
        "enabled": false,
        "mode": settings.mode.as_str(),
        "tier": "Medium",
        "state": "absent",
        "cell": settings.cell_m,
        "center": cell_center(eye, settings.cell_m),
        "generation": 0,
        "columns": settings.columns,
        "rows": settings.rows,
        "baked_texels": 0,
        "rays_per_step": settings.rays_per_step,
        "radius_m": settings.radius_m,
        "seam_band_m": settings.seam_band_m,
        "measured_cheap": settings.measured_cheap,
    })
}

fn status_value(runtime: &HorizonRuntime) -> Value {
    let baker = runtime.baker();
    let settings = baker.settings();
    let center = baker
        .shown()
        .map(|strip| strip.center)
        .unwrap_or_else(|| cell_center(runtime.eye(), settings.cell_m));
    json!({
        "enabled": horizon_enabled(runtime.tier(), &settings),
        "mode": settings.mode.as_str(),
        "tier": runtime.tier().name(),
        "state": baker.state().as_str(),
        "cell": settings.cell_m,
        "center": center,
        "generation": baker.generation(),
        "columns": settings.columns,
        "rows": settings.rows,
        "baked_texels": baker.baked_texels(),
        "rays_per_step": settings.rays_per_step,
        "radius_m": settings.radius_m,
        "seam_band_m": settings.seam_band_m,
        "measured_cheap": settings.measured_cheap,
    })
}

fn parse_camera(params: &Value) -> Result<Option<[f32; 3]>, RpcError> {
    let Some(object) = params.as_object() else {
        if params.is_null() {
            return Ok(None);
        }
        return Err(RpcError::invalid_params("parameters must be an object"));
    };
    let Some(camera) = object.get("camera") else {
        return Ok(None);
    };
    let Some(items) = camera.as_array() else {
        return Err(RpcError::wrong_type("camera", "an array of 3 numbers"));
    };
    if items.len() != 3 {
        return Err(RpcError::invalid_params("camera must hold 3 numbers"));
    }
    let mut eye = [0.0_f32; 3];
    for (slot, item) in eye.iter_mut().zip(items) {
        let Some(value) = item.as_f64() else {
            return Err(RpcError::wrong_type("camera", "an array of 3 numbers"));
        };
        if !value.is_finite() {
            return Err(RpcError::invalid_params("camera values must be finite"));
        }
        *slot = value as f32;
    }
    Ok(Some(eye))
}
