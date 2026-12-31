// SPDX-License-Identifier: MPL-2.0
//! Capsule occlusion by characters on the agent protocol (`book/agents/capsule-occlusion.md`,
//! ADR-11270).
//!
//! `render.capsule_occlusion` reports the profile's column, the preset's, the renderer's tuning
//! and what the last frame uploaded (characters, capsules, drops), plus how many entities carry
//! body capsules. `render.set_capsule_occlusion` writes the column
//! ([`regia_render::RenderProfile::capsule_occlusion`], kept by the preset match) and the
//! renderer's tuning (strength, distance, debug view, capsule wireframes).

use regia_app::prelude::*;
use regia_render::{CapsuleGizmos, CapsuleOcclusionSettings, RenderSettings, RuntimeRenderer};
use regia_scene::character_capsules::CharacterCapsules;
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn missing() -> RpcError {
    RpcError::not_found(
        "no RenderSettings resource: this app has no runtime renderer",
        "add regia_render::RenderPlugin (it inserts RenderSettings)",
    )
}

fn state(world: &mut World) -> Result<Value, RpcError> {
    let (bodies, capsules) = {
        let mut query = world.query::<&CharacterCapsules>();
        query
            .iter(world)
            .filter(|c| !c.capsules.is_empty())
            .fold((0usize, 0usize), |(n, k), c| (n + 1, k + c.capsules.len()))
    };
    let settings = world.get_resource::<RenderSettings>().ok_or_else(missing)?;
    let renderer = world.get_resource::<RuntimeRenderer>().map(|r| {
        let s = r.0.capsule_occlusion();
        let report = r.0.capsule_occlusion_report();
        json!({
            "enabled": report.enabled,
            "strength": s.strength,
            "max_distance": s.max_distance,
            "debug_view": s.debug_view,
            "characters_set": report.characters_set,
            "characters": report.characters,
            "capsules": report.capsules,
            "characters_dropped": report.characters_dropped,
            "frames": report.frames,
        })
    });
    let draw_capsules = world.get_resource::<CapsuleGizmos>().is_some_and(|g| g.0);
    Ok(json!({
        "enabled": settings.profile.capsule_occlusion,
        "preset": settings
            .preset()
            .map(|p| regia_render::RenderProfile::from_preset(p).capsule_occlusion),
        "characters_in_world": bodies,
        "capsules_in_world": capsules,
        "max_characters": regia_render::MAX_OCCLUSION_CHARACTERS,
        "max_capsules": regia_render::MAX_OCCLUSION_CAPSULES,
        "draw_capsules": draw_capsules,
        // Evaluated inside the forward passes, not as a pass of its own: its GPU time is part of
        // the forward pass (`render.frame_timing`), so there is no separate stamp.
        "pass": "forward",
        "pass_ms": Value::Null,
        "renderer": renderer,
    }))
}

/// `render.capsule_occlusion`: the column, the preset's, the tuning and the last frame's upload.
#[doc(hidden)]
pub fn get(world: &mut World) -> Result<Value, RpcError> {
    state(world)
}

fn number(params: &Value, key: &str, min: f64, max: f64) -> Result<Option<f32>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_f64() {
            Some(v) if v.is_finite() && (min..=max).contains(&v) => Ok(Some(v as f32)),
            _ => Err(RpcError::invalid_params(format!(
                "`{key}` must be a number from {min} to {max}, got {value}"
            ))),
        },
    }
}

fn flag(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(on)) => Ok(Some(*on)),
        Some(other) => Err(RpcError::invalid_params(format!(
            "`{key}` must be true or false, got {other}"
        ))),
    }
}

/// `render.set_capsule_occlusion { mode: "off" | "on", strength?, max_distance?, debug_view?,
/// draw_capsules? }`: every field is optional, at least one is required. Returns the state before
/// and after.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mode = match params.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(m)) if m == "on" => Some(true),
        Some(Value::String(m)) if m == "off" => Some(false),
        Some(other) => {
            return Err(RpcError::invalid_params(format!(
                "`mode` must be \"on\" or \"off\", got {other}"
            )));
        }
    };
    let strength = number(params, "strength", 0.0, 1.0)?;
    let max_distance = number(params, "max_distance", 0.0, 10_000.0)?;
    let debug_view = flag(params, "debug_view")?;
    let draw_capsules = flag(params, "draw_capsules")?;
    if mode.is_none()
        && strength.is_none()
        && max_distance.is_none()
        && debug_view.is_none()
        && draw_capsules.is_none()
    {
        return Err(RpcError::invalid_params(
            "give `mode` (\"on\" or \"off\") and/or `strength` (0..1), `max_distance` (metres), \
             `debug_view` or `draw_capsules` (true or false)",
        ));
    }
    let before = state(world)?;
    if (strength.is_some() || max_distance.is_some() || debug_view.is_some())
        && !world.contains_resource::<RuntimeRenderer>()
    {
        return Err(RpcError::not_found(
            "no RuntimeRenderer resource: this app draws no frames",
            "add regia_render::RenderPlugin with a window or a headless renderer",
        ));
    }
    if let Some(on) = mode
        && let Some(mut settings) = world.get_resource_mut::<RenderSettings>()
    {
        settings.profile.capsule_occlusion = on;
    }
    if let Some(mut renderer) = world.get_resource_mut::<RuntimeRenderer>() {
        let current = renderer.0.capsule_occlusion();
        renderer.0.set_capsule_occlusion(CapsuleOcclusionSettings {
            enabled: mode.unwrap_or(current.enabled),
            strength: strength.unwrap_or(current.strength),
            max_distance: max_distance.unwrap_or(current.max_distance),
            debug_view: debug_view.unwrap_or(current.debug_view),
        });
    }
    if let Some(on) = draw_capsules {
        world.insert_resource(CapsuleGizmos(on));
    }
    let after = state(world)?;
    Ok(json!({
        "before": before,
        "after": after,
        "note": "applies from the next extracted frame; characters need body capsules \
                 (regia_scene CharacterCapsules, posed by regia_animation CapsuleRig); a frame \
                 without them is unchanged",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::Vec3;
    use regia_scene::character_capsules::BodyCapsule;

    fn world() -> World {
        let mut w = World::new();
        w.insert_resource(RenderSettings::from_profile(
            regia_render::RenderProfilePreset::DesktopHigh,
        ));
        w
    }

    #[test]
    fn get_reports_the_column_and_the_bodies() {
        let mut w = world();
        let mut body = CharacterCapsules::default();
        body.push(BodyCapsule::new(Vec3::ZERO, Vec3::Y, 0.1));
        body.push(BodyCapsule::new(Vec3::Y, Vec3::Y * 2.0, 0.1));
        w.spawn(body);
        let v = get(&mut w).unwrap_or(Value::Null);
        assert_eq!(v["enabled"], true);
        assert_eq!(v["preset"], true);
        assert_eq!(v["characters_in_world"], 1);
        assert_eq!(v["capsules_in_world"], 2);
        assert_eq!(v["pass"], "forward");
        assert!(v["renderer"].is_null());
    }

    #[test]
    fn set_mode_off_keeps_the_preset() {
        let mut w = world();
        let v = set(&mut w, &json!({ "mode": "off", "draw_capsules": true })).unwrap_or(Value::Null);
        assert_eq!(v["before"]["enabled"], true);
        assert_eq!(v["after"]["enabled"], false);
        // The preset match masks the column: still Desktop High's row.
        assert_eq!(v["after"]["preset"], true);
        assert_eq!(v["after"]["draw_capsules"], true);
    }

    #[test]
    fn set_rejects_bad_params() {
        let mut w = world();
        for bad in [
            json!({}),
            json!({ "mode": "maybe" }),
            json!({ "strength": 2.0 }),
            json!({ "max_distance": -1.0 }),
            json!({ "debug_view": "yes" }),
        ] {
            assert!(set(&mut w, &bad).is_err(), "{bad} was accepted");
        }
        // Tuning needs a renderer.
        assert!(set(&mut w, &json!({ "strength": 0.5 })).is_err());
    }

    #[test]
    fn no_settings_is_not_found() {
        let mut w = World::new();
        assert!(get(&mut w).is_err());
    }

    #[test]
    fn rejected_tuning_does_not_change_the_profile_or_gizmos() {
        let mut w = world();
        let before = get(&mut w).unwrap_or(Value::Null);
        assert!(
            set(
                &mut w,
                &json!({ "mode": "off", "strength": 0.5, "draw_capsules": true })
            )
            .is_err()
        );
        assert_eq!(get(&mut w).unwrap_or(Value::Null), before);
    }

    #[test]
    fn capsule_occlusion_protocol_tunes_renderer_and_preserves_partial_updates() {
        let mut w = world();
        w.init_resource::<regia_app::Time>();
        w.insert_resource(RuntimeRenderer(regia_render::FrameRenderer::new()));
        let call = |world: &mut World, params: Value| match crate::dispatch::call_in_process(
            world,
            "render.set_capsule_occlusion",
            params,
        ) {
            Some(Ok(value)) => value,
            other => panic!("render.set_capsule_occlusion: {other:?}"),
        };
        let tuned = call(
            &mut w,
            json!({ "mode": "off", "strength": 0.35, "max_distance": 12.0,
                    "debug_view": true, "draw_capsules": true }),
        );
        assert_eq!(tuned["after"]["enabled"], false);
        assert_eq!(tuned["after"]["draw_capsules"], true);
        assert_eq!(tuned["after"]["renderer"]["max_distance"], 12.0);
        assert_eq!(tuned["after"]["renderer"]["debug_view"], true);
        let settings = w.resource::<RuntimeRenderer>().0.capsule_occlusion();
        assert_eq!(
            settings,
            CapsuleOcclusionSettings {
                enabled: false,
                strength: 0.35,
                max_distance: 12.0,
                debug_view: true,
            }
        );

        let partial = call(&mut w, json!({ "mode": "on" }));
        assert_eq!(partial["before"], tuned["after"]);
        assert_eq!(partial["after"]["enabled"], true);
        assert_eq!(
            w.resource::<RuntimeRenderer>().0.capsule_occlusion(),
            CapsuleOcclusionSettings {
                enabled: true,
                ..settings
            }
        );
        assert_eq!(partial["after"]["draw_capsules"], true);
        assert_eq!(
            w.resource::<RenderSettings>().preset(),
            Some(regia_render::RenderProfilePreset::DesktopHigh)
        );

        let before = get(&mut w).unwrap_or(Value::Null);
        let result = crate::dispatch::call_in_process(
            &mut w,
            "render.set_capsule_occlusion",
            json!({ "mode": "off", "max_distance": -1.0, "draw_capsules": false }),
        );
        assert!(matches!(result, Some(Err(_))));
        assert_eq!(get(&mut w).unwrap_or(Value::Null), before);
    }

    #[test]
    fn capsule_occlusion_protocol_dispatches_and_preserves_the_tier() {
        let mut w = world();
        w.init_resource::<regia_app::Time>();
        let mut body = CharacterCapsules::default();
        body.push(BodyCapsule::new(Vec3::ZERO, Vec3::Y, 0.1));
        w.spawn(body);
        let call = |world: &mut World, method: &str, params: Value| match crate::dispatch::call_in_process(
            world, method, params,
        ) {
            Some(Ok(value)) => value,
            other => panic!("{method}: {other:?}"),
        };
        let read = call(&mut w, "render.capsule_occlusion", json!({}));
        assert_eq!(read["characters_in_world"], 1);
        assert_eq!(read["capsules_in_world"], 1);
        let set = call(
            &mut w,
            "render.set_capsule_occlusion",
            json!({ "mode": "off", "draw_capsules": true }),
        );
        let read = call(&mut w, "render.capsule_occlusion", json!({}));
        assert_eq!(set["after"], read);
        assert_eq!(read["enabled"], false);
        assert_eq!(read["draw_capsules"], true);
        assert_eq!(
            w.resource::<RenderSettings>().preset(),
            Some(regia_render::RenderProfilePreset::DesktopHigh)
        );
    }
}
