// SPDX-License-Identifier: MPL-2.0
//! Agent methods for order-independent transparency (`book/agents/oit.md`, ADR-2065, ADR-10993):
//! `render.oit` reads what the last frame did, `render.set_oit` switches the profile's knob and
//! its mode (`weighted` or `moments`).

use regia_app::prelude::*;
use regia_render::{OitMode, OitStats, RenderSettings, RuntimeRenderer};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn stats_json(stats: OitStats) -> Value {
    json!({
        "requested": stats.requested,
        "drawn": stats.drawn,
        "fallback": stats.fallback,
        "sorted": stats.sorted,
        "passes": stats.passes,
        "covered_permille": stats.covered_permille,
        "reactive_mask": stats.reactive_mask,
        "reason": stats.reason,
        "mode_requested": stats.mode_requested.as_str(),
        "mode": stats.mode.as_str(),
        "mode_fallback": stats.mode_fallback,
        "moments_capable": stats.moments_capable,
        "skipped_fragments": stats.skipped_fragments,
    })
}

/// `render.oit`: the active profile's knob, its mode and what the last frame did with it.
#[doc(hidden)]
pub fn report(world: &World) -> Value {
    let settings = world.get_resource::<RenderSettings>();
    let requested = settings.is_some_and(|settings| settings.profile.order_independent_transparency);
    let mode = settings.map_or(OitMode::Weighted, |settings| settings.profile.oit_mode);
    json!({
        "enabled": requested,
        "mode": mode.as_str(),
        "frame": world
            .get_resource::<RuntimeRenderer>()
            .map_or(Value::Null, |r| stats_json(r.0.oit_stats())),
    })
}

/// `render.set_oit { enabled, mode? }`: switches the active profile's knob and, when given, its
/// mode. Returns the values before and after.
#[doc(hidden)]
pub fn set_enabled(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(enabled) = crate::params::opt_bool(params, "enabled")? else {
        return Err(RpcError::invalid_params("`enabled` must be true or false"));
    };
    let mode = match crate::params::opt_str(params, "mode")? {
        None => None,
        Some(name) => Some(OitMode::parse(name).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "`mode` must be \"weighted\" or \"moments\", not {name:?}"
            ))
        })?),
    };
    let Some(mut settings) = world.get_resource_mut::<RenderSettings>() else {
        return Err(RpcError::not_found(
            "no RenderSettings resource in this app",
            "add regia_render::RenderPlugin (a host driving FrameRenderer itself sets \
             FrameQuality::order_independent_transparency)",
        ));
    };
    let before = settings.profile.order_independent_transparency;
    if before != enabled {
        settings.profile.order_independent_transparency = enabled;
    }
    let mode_before = settings.profile.oit_mode;
    let mode_after = mode.unwrap_or(mode_before);
    if mode_after != mode_before {
        settings.profile.oit_mode = mode_after;
    }
    Ok(json!({
        "before": before,
        "after": enabled,
        "mode": { "before": mode_before.as_str(), "after": mode_after.as_str() },
        "note": "applies from the next frame; read render.oit. Only alpha-blended and premultiplied meshes \
                 take it (mode moments: additive materials too; material graphs stay sorted); glass stays in the \
                 sorted run. A device without 32-bit float blending runs weighted (render.oit \
                 frame.mode_fallback). A preset change (render.set_profile) replaces the profile and turns both back",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_world_without_settings_reports_off_and_refuses_the_switch() {
        let mut world = World::new();
        let got = report(&world);
        assert_eq!(got["enabled"], false);
        assert_eq!(got["frame"], Value::Null);
        let err = set_enabled(&mut world, &json!({ "enabled": true })).expect_err("no settings");
        assert_eq!(err.code, RpcError::not_found("", "").code);
    }

    #[test]
    fn the_switch_needs_a_boolean_and_reads_back() {
        let mut world = World::new();
        world.insert_resource(RenderSettings::default());
        for bad in [json!({}), json!({ "enabled": 1 }), json!({ "enabled": "yes" })] {
            let err = set_enabled(&mut world, &bad).expect_err("not a boolean");
            assert_eq!(err.code, RpcError::invalid_params("").code);
        }
        let out = set_enabled(&mut world, &json!({ "enabled": true })).expect("on");
        assert_eq!(out["before"], false);
        assert_eq!(out["after"], true);
        assert_eq!(report(&world)["enabled"], true);
        let out = set_enabled(&mut world, &json!({ "enabled": false })).expect("off");
        assert_eq!(out["before"], true);
        assert_eq!(report(&world)["enabled"], false);
    }

    #[test]
    fn the_frame_block_holds_every_field_the_schema_lists() {
        let value = stats_json(OitStats {
            requested: true,
            drawn: 2,
            fallback: 1,
            sorted: 3,
            passes: 9,
            covered_permille: 120,
            reactive_mask: true,
            reason: None,
            mode_requested: OitMode::Moments,
            mode: OitMode::Weighted,
            mode_fallback: Some("moments_unsupported"),
            moments_capable: false,
            skipped_fragments: 0,
        });
        for field in [
            "requested",
            "drawn",
            "fallback",
            "sorted",
            "passes",
            "covered_permille",
            "reactive_mask",
            "reason",
            "mode_requested",
            "mode",
            "mode_fallback",
            "moments_capable",
            "skipped_fragments",
        ] {
            assert!(value.get(field).is_some(), "{field}");
        }
        assert_eq!(value["sorted"], 3);
        assert_eq!(value["reason"], Value::Null);
        assert!(value.get("hair").is_none());
        assert_eq!(value["mode"], "weighted");
        assert_eq!(value["mode_fallback"], "moments_unsupported");
    }

    /// `mode` is optional, takes only the two names, and reads back; leaving it out keeps it.
    #[test]
    fn the_mode_takes_two_names_and_reads_back() {
        let mut world = World::new();
        world.insert_resource(RenderSettings::default());
        assert_eq!(report(&world)["mode"], "weighted");
        for bad in [
            json!({ "enabled": true, "mode": "sorted" }),
            json!({ "enabled": true, "mode": 2 }),
        ] {
            let err = set_enabled(&mut world, &bad).expect_err("not a mode");
            assert_eq!(err.code, RpcError::invalid_params("").code);
        }
        assert_eq!(
            report(&world)["mode"],
            "weighted",
            "a refused call changes nothing"
        );
        assert_eq!(report(&world)["enabled"], false);
        let out = set_enabled(&mut world, &json!({ "enabled": true, "mode": "moments" })).expect("moments");
        assert_eq!(out["mode"]["before"], "weighted");
        assert_eq!(out["mode"]["after"], "moments");
        assert_eq!(report(&world)["mode"], "moments");
        let out = set_enabled(&mut world, &json!({ "enabled": false })).expect("off");
        assert_eq!(out["mode"]["after"], "moments", "no mode keeps the mode");
        let out = set_enabled(&mut world, &json!({ "enabled": true, "mode": "weighted" })).expect("weighted");
        assert_eq!(out["mode"]["before"], "moments");
        assert_eq!(report(&world)["mode"], "weighted");
    }
}
