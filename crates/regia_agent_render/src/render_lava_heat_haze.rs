// SPDX-License-Identifier: MPL-2.0
//! Lava heat-haze strength on the agent protocol (`book/agents/lava-haze.md`, ADR-16606).
//!
//! `render.lava_heat_haze` reads [`regia_render::RenderProfile::lava_heat_haze`].
//! `render.set_lava_heat_haze { strength }` sets it. The pass records nothing at strength 0.
//! Low, mobile and Deck presets are 0. Desktop High and Ultra are 1. [`regia_render::RenderSettings::preset`]
//! ignores the field.

use regia_app::prelude::*;
use regia_render::RenderSettings;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

fn missing() -> RpcError {
    RpcError::not_found(
        "no render settings: this app has no RenderSettings resource",
        "add regia_render::RenderPlugin",
    )
}

fn state(settings: &RenderSettings) -> Value {
    let strength = settings.profile.lava_heat_haze;
    json!({
        "strength": strength,
        "preset": settings.preset().map(|p| p.name()),
        "records_pass": strength > 0.0,
    })
}

/// `render.lava_heat_haze`: `{ strength, preset, records_pass }`.
#[doc(hidden)]
pub fn get(world: &mut World) -> Result<Value, RpcError> {
    let settings = world.get_resource::<RenderSettings>().ok_or_else(missing)?;
    Ok(state(settings))
}

/// `render.set_lava_heat_haze { strength }`: sets the profile field and answers the new state.
///
/// `strength` is a finite number in 0..=4. The preset is still reported.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let strength = params
        .get("strength")
        .and_then(Value::as_f64)
        .ok_or_else(bad_strength)?;
    let strength = strength as f32;
    if !strength.is_finite() || !(0.0..=4.0).contains(&strength) {
        return Err(bad_strength());
    }
    let mut settings = world.get_resource_mut::<RenderSettings>().ok_or_else(missing)?;
    settings.profile.lava_heat_haze = strength;
    Ok(state(&settings))
}

fn bad_strength() -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "lava_haze_bad_strength",
        "`strength` must be a finite number from 0 to 4",
        "use { \"strength\": 1.0 } for the desktop default, or 0 to record no pass",
    )
}

#[cfg(test)]
mod tests {
    use regia_render::RenderProfilePreset;

    use super::*;

    fn code(err: &RpcError) -> Option<&str> {
        err.data.as_ref()?.get("code")?.as_str()
    }

    #[test]
    fn reads_sets_and_keeps_the_preset() {
        let mut world = World::new();
        assert!(get(&mut world).is_err(), "no RenderSettings");
        world.insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopHigh));
        let on = get(&mut world).expect("read");
        assert_eq!(on["strength"], 1.0, "{on}");
        assert_eq!(on["records_pass"], true, "{on}");
        let half = set(&mut world, &json!({ "strength": 0.5 })).expect("set");
        assert_eq!(half["strength"], 0.5, "{half}");
        assert_eq!(
            half["preset"], on["preset"],
            "a runtime strength keeps the preset"
        );
        assert_eq!(half["records_pass"], true, "{half}");
        let off = set(&mut world, &json!({ "strength": 0.0 })).expect("off");
        assert_eq!(off["records_pass"], false, "{off}");
        assert_eq!(world.resource::<RenderSettings>().profile.lava_heat_haze, 0.0);
        for bad in [
            json!({}),
            json!({ "strength": "hot" }),
            json!({ "strength": -0.1 }),
            json!({ "strength": 4.1 }),
        ] {
            let err = set(&mut world, &bad).expect_err("bad strength");
            assert_eq!(code(&err), Some("lava_haze_bad_strength"), "{bad}");
        }
        assert_eq!(
            world.resource::<RenderSettings>().profile.lava_heat_haze,
            0.0,
            "an error changes nothing"
        );
        world.insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopLow));
        let low = get(&mut world).expect("low");
        assert_eq!(low["strength"], 0.0, "{low}");
        assert_eq!(low["records_pass"], false, "{low}");
    }
}
