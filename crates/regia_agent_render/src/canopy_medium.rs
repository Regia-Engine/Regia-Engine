// SPDX-License-Identifier: MPL-2.0
//! `render.canopy_medium` and `render.set_canopy_medium` (`book/agents/canopy-medium.md`,
//! ADR-16450): inspect and toggle the far-field canopy density clipmap on `RuntimeRenderer`.

use regia_app::prelude::*;
use regia_render::{CanopyMediumSettings, CanopyMediumState, RuntimeRenderer, canopy_medium_vram_bytes};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn missing_renderer() -> RpcError {
    RpcError::new(
        crate::protocol::NOT_FOUND,
        "canopy_medium_renderer_missing",
        "no RuntimeRenderer resource in this app",
        "add regia_render::RenderPlugin (canopy medium state lives on the runtime renderer)",
    )
}

fn bad_params(message: impl Into<String>) -> RpcError {
    RpcError::new(
        crate::protocol::INVALID_PARAMS,
        "canopy_medium_bad_params",
        message.into(),
        "pass { enabled?: bool, levels?: 0 | 1 | 2 } with at least one field",
    )
}

fn state_json(s: CanopyMediumState) -> Value {
    json!({
        "enabled": s.enabled,
        "levels": s.levels,
        "bytes": s.bytes,
        "slabs_filled_this_frame": s.slabs_filled_this_frame,
        "last_rebuild": s.last_rebuild.as_str(),
        "last_rebuild_frame": s.last_rebuild_frame,
        "rebuild_remaining_frames": s.rebuild_remaining_frames,
        "proxies": s.proxies,
        "fill_ms": s.fill_ms,
        "derive_ms": s.derive_ms,
    })
}

fn settings_json(settings: CanopyMediumSettings) -> Value {
    let levels = settings.active_levels();
    json!({
        "enabled": settings.enabled && levels > 0,
        "levels": settings.levels,
        "active_levels": levels,
        "bytes": canopy_medium_vram_bytes(levels),
    })
}

/// `render.canopy_medium`: reports the active canopy density clipmap state (levels, GPU bytes,
/// slabs filled on the last frame, last rebuild trigger, remaining rebuild frames, registered
/// proxy count, and GPU pass times).
#[doc(hidden)]
pub fn get(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let renderer = world
        .get_resource::<RuntimeRenderer>()
        .ok_or_else(missing_renderer)?;
    Ok(state_json(renderer.0.canopy_medium_state()))
}

/// `render.set_canopy_medium { enabled?, levels? }`: toggles the far-field canopy density
/// clipmap and/or changes its active level count (`0` = off, `1` = 16 m level 1 only / ~3.3 MiB,
/// `2` = 4 m + 16 m / ~6.4 MiB). At least one field is required. Returns `{ before, after }`.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let obj = params
        .as_object()
        .ok_or_else(|| bad_params("params must be an object"))?;
    let enabled_in = match obj.get("enabled") {
        None => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| bad_params("`enabled` must be a boolean"))?,
        ),
    };
    let levels_in = match obj.get("levels") {
        None => None,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| bad_params("`levels` must be an integer 0, 1, or 2"))?;
            if n > 2 {
                return Err(bad_params("`levels` must be 0, 1, or 2"));
            }
            Some(n as u8)
        }
    };
    if enabled_in.is_none() && levels_in.is_none() {
        return Err(bad_params("at least one of `enabled` or `levels` is required"));
    }
    let mut renderer = world
        .get_resource_mut::<RuntimeRenderer>()
        .ok_or_else(missing_renderer)?;
    let before = renderer.0.canopy_medium_settings();
    let mut next = before;
    if let Some(en) = enabled_in {
        next.enabled = en;
        if en && next.levels == 0 && levels_in.is_none() {
            next.levels = 2;
        }
    }
    if let Some(lv) = levels_in {
        next.levels = lv;
        if lv == 0 {
            next.enabled = false;
        }
    }
    renderer.0.set_canopy_medium(next);
    let after = renderer.0.canopy_medium_settings();
    Ok(json!({
        "before": settings_json(before),
        "after": settings_json(after),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::FrameRenderer;

    fn error_code(err: &RpcError) -> Option<&str> {
        err.data.as_ref()?.get("code")?.as_str()
    }

    #[test]
    fn canopy_medium_requires_runtime_renderer() {
        let mut world = World::new();
        let err = get(&mut world, &json!({})).expect_err("missing renderer");
        assert_eq!(error_code(&err), Some("canopy_medium_renderer_missing"));
        let err = set(&mut world, &json!({ "enabled": true })).expect_err("missing renderer");
        assert_eq!(error_code(&err), Some("canopy_medium_renderer_missing"));
    }

    #[test]
    fn canopy_medium_get_and_set_round_trip() {
        let mut world = World::new();
        world.insert_resource(RuntimeRenderer(FrameRenderer::new()));

        let initial = get(&mut world, &json!({})).expect("get");
        assert_eq!(initial["enabled"], false);
        assert_eq!(initial["levels"], 0);
        assert_eq!(initial["bytes"], 0);
        assert_eq!(initial["slabs_filled_this_frame"], 0);
        assert_eq!(initial["last_rebuild"], "none");

        let on2 = set(&mut world, &json!({ "enabled": true, "levels": 2 })).expect("enable 2");
        assert_eq!(on2["before"]["enabled"], false);
        assert_eq!(on2["after"]["enabled"], true);
        assert_eq!(on2["after"]["active_levels"], 2);
        assert!(on2["after"]["bytes"].as_u64().unwrap_or(0) > 6_000_000);

        let on1 = set(&mut world, &json!({ "levels": 1 })).expect("set 1");
        assert_eq!(on1["after"]["enabled"], true);
        assert_eq!(on1["after"]["active_levels"], 1);
        assert!(on1["after"]["bytes"].as_u64().unwrap_or(0) > 3_000_000);
        assert!(on1["after"]["bytes"].as_u64().unwrap_or(0) < 4_000_000);

        let off = set(&mut world, &json!({ "enabled": false })).expect("disable");
        assert_eq!(off["after"]["enabled"], false);
        assert_eq!(off["after"]["bytes"], 0);
    }

    #[test]
    fn canopy_medium_rejects_invalid_params_without_mutating() {
        let mut world = World::new();
        world.insert_resource(RuntimeRenderer(FrameRenderer::new()));
        for bad in [
            json!({}),
            json!({ "enabled": "yes" }),
            json!({ "levels": 3 }),
            json!({ "levels": -1 }),
            json!({ "levels": "2" }),
        ] {
            let err = set(&mut world, &bad).expect_err("must reject");
            assert_eq!(error_code(&err), Some("canopy_medium_bad_params"));
        }
        let s = get(&mut world, &json!({})).expect("unchanged");
        assert_eq!(s["enabled"], false);
    }
}
