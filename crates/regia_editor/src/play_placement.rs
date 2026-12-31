// SPDX-License-Identifier: MPL-2.0
//! `editor.play_window_placement`: where the separate play window opens and whether it stays on
//! top (ADR-13414, `book/agents/pie-modes.md`).
//!
//! The settings are editor preferences, off the undo stack: `play.window_placement`
//! (`remembered`, `centered` or `system`, [`crate::play_window::place`]), `play.window_monitor`
//! (the monitor a centered window opens on, `-1` for the editor's) and `play.window_on_top`. The
//! play window reads them when it opens; the on-top setting also applies to an open window on the
//! next frame. The answer reports the monitors the window system gave at the last open and where
//! that window was placed ([`crate::play_window::PlayWindowPlacementStatus`]).

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::editor_prefs::{EditorPreferences, PrefValue};
use crate::play_window::{
    PLACEMENT_CHOICES, PLACEMENT_INVALID, PREF_MONITOR, PREF_ON_TOP, PREF_PLACEMENT,
    PlayWindowPlacementStatus, PlayWindowStatus,
};
use crate::viewport_agent::Handler;

/// An `invalid_params` (F0002) refusal with the stable machine-readable `data.reason`.
fn bad(reason: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    let mut err = RpcError::new(INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(reason.to_owned()));
    }
    err
}

fn reply(world: &World) -> Value {
    let prefs = world
        .get_resource::<EditorPreferences>()
        .cloned()
        .unwrap_or_default();
    let status = world
        .get_resource::<PlayWindowPlacementStatus>()
        .cloned()
        .unwrap_or_default();
    let open = world.get_resource::<PlayWindowStatus>().is_some_and(|s| s.open);
    let monitors: Vec<Value> = status
        .layout
        .monitors
        .iter()
        .enumerate()
        .map(|(index, m)| {
            json!({
                "index": index,
                "position": [m.x, m.y],
                "size": [m.width, m.height],
                "editor": status.layout.editor == Some(index),
            })
        })
        .collect();
    json!({
        "placement": prefs.text(PREF_PLACEMENT),
        "monitor": prefs.int(PREF_MONITOR),
        "on_top": prefs.bool(PREF_ON_TOP),
        "choices": PLACEMENT_CHOICES,
        "open": open,
        "monitors": monitors,
        "last": {
            "placement": status.placement,
            "monitor": status.monitor,
            "position": status.position,
            "on_top": status.on_top,
            "on_top_requests": status.on_top_requests,
        },
    })
}

/// `editor.play_window_placement { placement?, monitor?, on_top? }`: sets the given preferences
/// (all or nothing), then answers the settings and the last window's placement.
fn editor_play_window_placement(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut prefs = world
        .get_resource::<EditorPreferences>()
        .cloned()
        .unwrap_or_default();
    let mut changed = Vec::new();
    let mut set =
        |prefs: &mut EditorPreferences, key: &'static str, value: PrefValue| -> Result<(), RpcError> {
            if prefs
                .set(key, &value)
                .map_err(|e| bad(e.code(), e.to_string(), ""))?
            {
                changed.push(key);
            }
            Ok(())
        };
    match params.get("placement") {
        None | Some(Value::Null) => {}
        Some(Value::String(placement)) => {
            if !PLACEMENT_CHOICES.contains(&placement.as_str()) {
                return Err(bad(
                    PLACEMENT_INVALID,
                    format!("placement: no placement is called {placement:?}"),
                    format!("one of {}", PLACEMENT_CHOICES.join(", ")),
                ));
            }
            set(&mut prefs, PREF_PLACEMENT, PrefValue::Text(placement.clone()))?;
        }
        Some(_) => return Err(RpcError::wrong_type("placement", "a string")),
    }
    match params.get("monitor") {
        None | Some(Value::Null) => {}
        Some(value) => {
            let monitor = value
                .as_i64()
                .ok_or_else(|| RpcError::wrong_type("monitor", "an integer"))?;
            set(&mut prefs, PREF_MONITOR, PrefValue::Int(monitor))?;
        }
    }
    match params.get("on_top") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(on)) => set(&mut prefs, PREF_ON_TOP, PrefValue::Bool(*on))?,
        Some(_) => return Err(RpcError::wrong_type("on_top", "a boolean")),
    }
    world.insert_resource(prefs);
    let mut out = reply(world);
    out["changed"] = json!(changed);
    Ok(out)
}

/// The play-window placement method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.play_window_placement",
            tool: "play_window_placement",
            description: "Where the separate play window opens and whether it stays on top. `placement` is \
                remembered (where it was last closed, centered when that spot is on no monitor now), centered \
                (on `monitor`, -1 for the editor window's monitor) or system (the window manager decides); \
                `on_top` keeps it above other windows and applies to an open window at once. Given values are \
                set as editor preferences (all or nothing, never on the undo stack). The answer lists the \
                monitors the window system reported at the last open (none where it does not report them, \
                as on Wayland) and where that window was placed. play_window_placement_invalid for a placement \
                outside `choices`; bad_pref_value for a monitor outside -1..31.",
            params: &[
                ParamSchema {
                    name: "placement",
                    kind: "string",
                    required: false,
                    description: "remembered, centered or system.",
                },
                ParamSchema {
                    name: "monitor",
                    kind: "integer",
                    required: false,
                    description: "Monitor index from 0 for a centered window; -1 for the editor window's monitor.",
                },
                ParamSchema {
                    name: "on_top",
                    kind: "boolean",
                    required: false,
                    description: "Keep the play window above other windows.",
                },
            ],
            result: "{ placement, monitor, on_top, choices, open, monitors: [{ index, position, size, editor }], \
                last: { placement, monitor, position, on_top, on_top_requests }, changed }",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_play_window_placement as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pie11_placement_method_sets_prefs_and_refuses_bad_values() {
        let mut world = World::new();
        let out = editor_play_window_placement(
            &mut world,
            &json!({ "placement": "centered", "monitor": 1, "on_top": true }),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(out["placement"], "centered");
        assert_eq!(out["monitor"], 1);
        assert_eq!(out["on_top"], true);
        assert_eq!(out["changed"].as_array().map(Vec::len), Some(3));
        assert_eq!(out["monitors"], json!([]), "no window opened yet");
        let err =
            editor_play_window_placement(&mut world, &json!({ "placement": "corner", "on_top": false }));
        assert!(err.is_err_and(|e| format!("{e:?}").contains(PLACEMENT_INVALID)));
        let err = editor_play_window_placement(&mut world, &json!({ "monitor": 99 }));
        assert!(err.is_err());
        let err = editor_play_window_placement(&mut world, &json!({ "monitor": "left" }));
        assert!(err.is_err());
        // A refused call changes nothing.
        let prefs = world.resource::<EditorPreferences>();
        assert!(prefs.bool(PREF_ON_TOP));
        assert_eq!(prefs.int(PREF_MONITOR), 1);
    }
}
