// SPDX-License-Identifier: MPL-2.0
//! `ui.os_accessibility`: read the OS accessibility settings the UI follows and simulate a change of
//! them (book `agents/ui-os-accessibility.md`, ADR-16831).
//!
//! The parameters and the settings JSON are shared with the editor's `editor.os_accessibility`,
//! which does the same for the editor's own chrome.

use regia_ecs::prelude::*;
use regia_platform::{MAX_OS_TEXT_SCALE, MIN_OS_TEXT_SCALE};
use regia_platform::{OsAccessibility, OsAccessibilitySettings, simulate_os_accessibility};
use regia_ui::{EffectiveAccessibility, FollowOsAccessibility, UiAccessibility};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};
use crate::schema::ParamSchema;

/// The parameters of both methods.
pub const PARAMS: [ParamSchema; 2] = crate::method_limits::OS_ACCESSIBILITY_PARAMS;

/// The error code of every malformed parameter.
pub const BAD_VALUE: &str = "bad_os_accessibility";

fn bad(message: String) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        BAD_VALUE,
        message,
        "e.g. { \"simulate\": { \"high_contrast\": true, \"text_scale\": 1.25 } }, then { \"clear\": true }",
    )
}

fn flag(settings: &Map<String, Value>, name: &str) -> Result<Option<bool>, RpcError> {
    match settings.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(on)) => Ok(Some(*on)),
        Some(_) => Err(bad(format!("`simulate.{name}` must be true or false"))),
    }
}

fn text_scale(settings: &Map<String, Value>) -> Result<Option<f32>, RpcError> {
    let Some(value) = settings.get("text_scale").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    value
        .as_f64()
        .map(|n| n as f32)
        .filter(|n| (MIN_OS_TEXT_SCALE..=MAX_OS_TEXT_SCALE).contains(n))
        .map(Some)
        .ok_or_else(|| {
            bad(format!(
                "`simulate.text_scale` must be a number from {MIN_OS_TEXT_SCALE} to {MAX_OS_TEXT_SCALE}"
            ))
        })
}

/// Reads `simulate` and `clear`: `None` changes nothing, `Some(Some(settings))` starts or replaces
/// the simulation, `Some(None)` ends it.
///
/// # Errors
/// [`BAD_VALUE`] for a wrong type, an unknown field, a text scale out of range, or both parameters
/// together.
pub fn simulate_param(params: &Value) -> Result<Option<Option<OsAccessibilitySettings>>, RpcError> {
    let clear = match params.get("clear") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err(bad("`clear` must be true or false".to_owned())),
    };
    let settings = match params.get("simulate") {
        None | Some(Value::Null) => return Ok(clear.then_some(None)),
        Some(Value::Object(settings)) => settings,
        Some(_) => return Err(bad("`simulate` must be an object".to_owned())),
    };
    if clear {
        return Err(bad("pass `simulate` or `clear`, not both".to_owned()));
    }
    if let Some(name) = settings
        .keys()
        .find(|name| !["high_contrast", "text_scale", "reduced_motion"].contains(&name.as_str()))
    {
        return Err(bad(format!(
            "`simulate.{name}` is unknown: use high_contrast, text_scale or reduced_motion"
        )));
    }
    Ok(Some(Some(OsAccessibilitySettings {
        high_contrast: flag(settings, "high_contrast")?,
        text_scale: text_scale(settings)?,
        reduced_motion: flag(settings, "reduced_motion")?,
    })))
}

/// OS settings as JSON; `null` for what the OS does not report.
#[must_use]
pub fn settings_json(settings: &OsAccessibilitySettings) -> Value {
    json!({
        "high_contrast": settings.high_contrast,
        "text_scale": settings.text_scale,
        "reduced_motion": settings.reduced_motion,
    })
}

/// `ui.os_accessibility { simulate?, clear? }`: with no parameters it only reports.
#[doc(hidden)]
pub fn os_accessibility(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(next) = simulate_param(params)? {
        simulate_os_accessibility(world, next);
    }
    let os = world
        .get_resource::<OsAccessibility>()
        .copied()
        .unwrap_or_default();
    let follow = world
        .get_resource::<FollowOsAccessibility>()
        .copied()
        .unwrap_or_default();
    let own = world
        .get_resource::<UiAccessibility>()
        .copied()
        .unwrap_or_default();
    let effective = EffectiveAccessibility::of(world);
    Ok(json!({
        "os": settings_json(&os.current()),
        "reported": settings_json(&os.reported()),
        "simulated": os.simulated().is_some(),
        "follow_os": follow.0,
        "player": {
            "high_contrast": own.high_contrast,
            "text_scale": own.effective_text_scale(),
            "reduced_motion": own.reduced_motion,
        },
        "effective": {
            "high_contrast": effective.high_contrast,
            "text_scale": effective.text_scale,
            "reduced_motion": effective.reduced_motion,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_simulated_change_shows_in_the_effective_settings_until_cleared() {
        let mut world = World::new();
        world.insert_resource(UiAccessibility {
            text_scale: 1.5,
            ..Default::default()
        });
        let loud =
            json!({ "simulate": { "high_contrast": true, "text_scale": 2.0, "reduced_motion": true } });
        let out = os_accessibility(&mut world, &loud).expect("simulate");
        assert_eq!(out["simulated"], json!(true));
        assert_eq!(out["player"]["text_scale"], json!(1.5));
        assert_eq!(
            out["effective"],
            json!({ "high_contrast": true, "text_scale": 3.0, "reduced_motion": true })
        );
        assert_eq!(out["reported"]["high_contrast"], Value::Null);
        // A report changes nothing.
        assert_eq!(os_accessibility(&mut world, &json!({})).expect("report"), out);
        let out = os_accessibility(&mut world, &json!({ "clear": true })).expect("clear");
        assert_eq!(out["simulated"], json!(false));
        assert_eq!(
            out["effective"],
            json!({ "high_contrast": false, "text_scale": 1.5, "reduced_motion": false })
        );
    }

    #[test]
    fn a_player_who_does_not_follow_the_os_keeps_their_own_settings() {
        let mut world = World::new();
        world.insert_resource(FollowOsAccessibility(false));
        let out =
            os_accessibility(&mut world, &json!({ "simulate": { "high_contrast": true } })).expect("ok");
        assert_eq!(out["os"]["high_contrast"], json!(true));
        assert_eq!(out["follow_os"], json!(false));
        assert_eq!(out["effective"]["high_contrast"], json!(false));
    }

    #[test]
    fn malformed_parameters_change_nothing() {
        let mut world = World::new();
        for params in [
            json!({ "simulate": true }),
            json!({ "simulate": { "high_contrast": 1 } }),
            json!({ "simulate": { "text_scale": 0 } }),
            json!({ "simulate": { "text_scale": "big" } }),
            json!({ "simulate": { "contrast": true } }),
            json!({ "clear": "yes" }),
            json!({ "simulate": {}, "clear": true }),
        ] {
            let err = os_accessibility(&mut world, &params).expect_err("malformed");
            assert_eq!(err.data.expect("data")["code"], json!(BAD_VALUE), "{params}");
        }
        assert!(world.get_resource::<OsAccessibility>().is_none());
    }
}
