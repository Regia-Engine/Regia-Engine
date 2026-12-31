// SPDX-License-Identifier: MPL-2.0
//! Ray-traced reflections on the agent protocol (ADR-10115, `book/agents/rt-reflections.md`).
//!
//! `render.get_rt_reflections` reads the switch, its knobs, the device's ray-query offer and the
//! last frame's state. `render.set_rt_reflections` changes `on`, `roughness_cutoff`,
//! `half_res` and `denoise` (ADR-10185). A device without ray queries is a successful answer whose `reason` is
//! `rt_unsupported`, never an RPC error.

use regia_app::prelude::*;
use regia_render::hwrt::last_device_report;
use regia_render::{
    RenderProfilePreset, RenderSettings, RtReflectionsPlacement, RtReflectionsReport, RtReflectionsSettings,
    RuntimeRenderer,
};
use serde_json::{Map, Value, json};

use crate::post_volumes::{check_fields, object};
use crate::protocol::{INVALID_PARAMS, RpcError};

const SET_FIELDS: &[&str] = &["on", "roughness_cutoff", "half_res", "denoise"];

fn missing_renderer() -> RpcError {
    RpcError::not_found(
        "no RuntimeRenderer resource: ray-traced reflections live in the renderer",
        "add regia_render::RenderPlugin",
    )
}

fn settings_json(settings: &RtReflectionsSettings) -> Value {
    json!({
        "on": settings.on,
        "roughness_cutoff": settings.roughness_cutoff,
        "half_res": settings.half_res,
        "denoise": settings.denoise,
    })
}

fn frame_json(report: &RtReflectionsReport) -> Value {
    json!({
        "active": report.active,
        "reason": report.reason.map(|reason| reason.code()),
        "message": report.reason.map(|reason| reason.message()),
        "dispatches": report.dispatches,
        "composites": report.composites,
        "size": { "width": report.size.0, "height": report.size.1 },
        "resource_builds": report.resource_builds,
        "last_error": report.last_error,
        "denoise_dispatches": report.denoise_dispatches,
        "history_frames": report.history_frames,
    })
}

/// The device's offer, and the reason the switch cannot trace on it (`rt_unsupported`).
fn device_json() -> (Value, Option<&'static str>) {
    match last_device_report() {
        Some(report) => {
            let unsupported = (!report.device_ray_query).then_some("rt_unsupported");
            (
                json!({ "probed": true, "ray_query": report.device_ray_query }),
                unsupported,
            )
        }
        None => (Value::Null, None),
    }
}

/// The tier rule (ADR-10233): the profile's preset, its placement, the profile's request and
/// the request the renderer last applied. `null` without a `RenderSettings` resource.
fn tier_json(world: &World, applied: bool) -> Value {
    let Some(settings) = world.get_resource::<RenderSettings>() else {
        return Value::Null;
    };
    let preset = settings.preset();
    json!({
        "preset": preset.map(RenderProfilePreset::name),
        "placement": preset.map(|p| RtReflectionsPlacement::for_preset(p).code()),
        "offered": preset.is_some_and(|p| RtReflectionsPlacement::for_preset(p).offered()),
        "preset_default": preset.is_some_and(|p| RtReflectionsPlacement::for_preset(p).row_default()),
        "profile_request": settings.profile.rt_reflections,
        "applied_request": applied,
    })
}

fn state(world: &World) -> Result<Value, RpcError> {
    let renderer = world
        .get_resource::<RuntimeRenderer>()
        .ok_or_else(missing_renderer)?;
    let settings = renderer.0.rt_reflections();
    let (device, unsupported) = device_json();
    let report = renderer.0.rt_reflections_report();
    // Before a frame, an on switch on a device without ray queries already says why it will not trace.
    let reason = if settings.on {
        report.reason.map(|r| r.code()).or(unsupported)
    } else {
        Some("rt_off")
    };
    Ok(json!({
        "settings": settings_json(&settings),
        "reason": reason,
        "device": device,
        "frame": frame_json(&report),
        "tier": tier_json(world, renderer.0.rt_reflections_profile_request()),
    }))
}

/// `render.get_rt_reflections`: the switch, its knobs, the device and the last frame.
#[doc(hidden)]
pub fn get(world: &World) -> Result<Value, RpcError> {
    state(world)
}

fn boolean(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(RpcError::wrong_type(key, "true or false")),
    }
}

/// `render.set_rt_reflections`: `on`, `roughness_cutoff` (0, 1], `half_res` and/or `denoise`.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, SET_FIELDS)?;
    let on = boolean(map, "on")?;
    let half_res = boolean(map, "half_res")?;
    let denoise = boolean(map, "denoise")?;
    let cutoff = match map.get("roughness_cutoff") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_f64()
                .ok_or_else(|| RpcError::wrong_type("roughness_cutoff", "a number"))? as f32,
        ),
    };
    if on.is_none() && half_res.is_none() && cutoff.is_none() && denoise.is_none() {
        return Err(RpcError::invalid_params(
            "give `on`, `roughness_cutoff`, `half_res` and/or `denoise`",
        ));
    }
    let before = state(world)?;
    let Some(mut renderer) = world.get_resource_mut::<RuntimeRenderer>() else {
        return Err(missing_renderer());
    };
    let mut candidate = renderer.0.rt_reflections();
    if let Some(value) = on {
        candidate.on = value;
    }
    if let Some(value) = half_res {
        candidate.half_res = value;
    }
    if let Some(value) = cutoff {
        candidate.roughness_cutoff = value;
    }
    if let Some(value) = denoise {
        candidate.denoise = value;
    }
    renderer.0.set_rt_reflections(candidate).map_err(|error| {
        RpcError::new(
            INVALID_PARAMS,
            error.code(),
            error.to_string(),
            "roughness_cutoff is a number in (0, 1]; the default is 0.4",
        )
    })?;
    let after = state(world)?;
    Ok(json!({
        "before": before,
        "after": after,
        "note": "applies from the next frame; ray queries must be requested before device creation, \
                 otherwise the switch stays on, nothing is dispatched and reason is rt_unsupported",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> World {
        let mut world = World::new();
        world.insert_resource(RuntimeRenderer::default());
        world
    }

    fn code(err: &RpcError) -> Option<&str> {
        err.data.as_ref()?.get("code")?.as_str()
    }

    #[test]
    fn it_is_off_by_default_and_turns_on_with_its_knobs() {
        let mut w = world();
        let before = get(&w).expect("report");
        assert_eq!(before["settings"]["on"], false);
        assert_eq!(before["settings"]["half_res"], true);
        assert_eq!(before["reason"], "rt_off");
        assert_eq!(before["frame"]["dispatches"], 0);
        let changed = set(
            &mut w,
            &json!({ "on": true, "roughness_cutoff": 0.25, "half_res": false }),
        )
        .expect("set");
        assert_eq!(changed["before"]["settings"]["on"], false);
        let after = &changed["after"]["settings"];
        assert_eq!(after["on"], true);
        assert_eq!(after["roughness_cutoff"], 0.25);
        assert_eq!(after["half_res"], false);
        assert_ne!(changed["after"]["reason"], "rt_off");
    }

    #[test]
    fn the_denoiser_is_on_by_default_and_can_be_switched_off() {
        let mut w = world();
        let before = get(&w).expect("report");
        assert_eq!(before["settings"]["denoise"], true);
        assert_eq!(before["frame"]["denoise_dispatches"], 0);
        assert_eq!(before["frame"]["history_frames"], 0);
        let changed = set(&mut w, &json!({ "on": true, "denoise": false })).expect("set");
        assert_eq!(changed["after"]["settings"]["denoise"], false);
        assert_eq!(changed["after"]["settings"]["on"], true);
        let err = set(&mut w, &json!({ "denoise": "yes" })).expect_err("refused");
        assert_eq!(code(&err), Some("F0002"));
    }

    #[test]
    fn a_bad_cutoff_answers_rt_invalid_cutoff_and_changes_nothing() {
        let mut w = world();
        for bad in [json!(0.0), json!(1.5), json!(-1.0)] {
            let err = set(&mut w, &json!({ "on": true, "roughness_cutoff": bad })).expect_err("refused");
            assert_eq!(code(&err), Some("rt_invalid_cutoff"), "{bad}");
        }
        assert_eq!(get(&w).expect("report")["settings"]["on"], false);
        let err = set(&mut w, &json!({ "roughness_cutoff": "high" })).expect_err("refused");
        assert_eq!(code(&err), Some("F0002"));
        let err = set(&mut w, &json!({})).expect_err("refused");
        assert_eq!(code(&err), Some("F0002"));
        let err = set(&mut w, &json!({ "rays": 2 })).expect_err("refused");
        assert_eq!(code(&err), Some("F0002"));
    }

    #[test]
    fn without_a_renderer_it_answers_f0003() {
        let mut w = World::new();
        assert_eq!(code(&get(&w).expect_err("no renderer")), Some("F0003"));
        let err = set(&mut w, &json!({ "on": true })).expect_err("no renderer");
        assert_eq!(code(&err), Some("F0003"));
    }

    /// ADR-10233: `tier` gives the preset's placement and the profile's request; a High profile's
    /// opt-in keeps the preset (`preset` stays `DesktopHigh`).
    #[test]
    fn the_tier_reports_the_presets_placement_and_the_profiles_request() {
        let mut w = world();
        assert_eq!(get(&w).expect("report")["tier"], Value::Null);
        for (preset, placement, offered) in [
            (RenderProfilePreset::DesktopUltra, "default", true),
            (RenderProfilePreset::DesktopHigh, "opt_in", true),
            (RenderProfilePreset::DesktopLow, "off", false),
            (RenderProfilePreset::Deck, "off", false),
            (RenderProfilePreset::MobileHigh, "off", false),
        ] {
            let mut settings = RenderSettings::from_profile(preset);
            settings.profile.rt_reflections = true;
            w.insert_resource(settings);
            let tier = get(&w).expect("report")["tier"].clone();
            assert_eq!(tier["preset"], preset.name(), "{preset:?}");
            assert_eq!(tier["placement"], placement, "{preset:?}");
            assert_eq!(tier["offered"], offered, "{preset:?}");
            assert_eq!(
                tier["preset_default"],
                RtReflectionsPlacement::for_preset(preset).row_default()
            );
            assert_eq!(tier["profile_request"], true);
            assert_eq!(tier["applied_request"], false, "no frame has synced it yet");
        }
    }
}
