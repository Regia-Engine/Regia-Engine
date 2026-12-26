// SPDX-License-Identifier: MPL-2.0
//! What the dock does when play starts and stops (ADR-13414, `book/agents/pie-modes.md`).
//!
//! Three preferences, all off the undo stack: `play.tab_on_play` and `play.tab_on_stop` name the
//! dock tab brought forward when a play session starts or ends (`none` leaves the dock alone), and
//! `play.clear_log_on_play` empties the Output Log's kept lines when a session starts. The shell
//! calls [`step`] once per frame; it compares [`crate::pie::PieStatus::mode`] with the last frame's
//! and answers the actions of a start or a stop edge. A frame drawn twice sees no second edge, so
//! the actions run once per transition.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::editor_prefs::{EditorPreferences, PrefValue};
use crate::shell::Panel;
use crate::viewport_agent::Handler;

/// Preference: the dock tab brought forward when a play session starts.
pub const PREF_TAB_ON_PLAY: &str = "play.tab_on_play";
/// Preference: the dock tab brought forward when a play session ends.
pub const PREF_TAB_ON_STOP: &str = "play.tab_on_stop";
/// Preference: empty the Output Log when a play session starts.
pub const PREF_CLEAR_LOG_ON_PLAY: &str = "play.clear_log_on_play";

/// The value of [`PREF_TAB_ON_PLAY`] and [`PREF_TAB_ON_STOP`] that leaves the dock alone.
pub const TAB_NONE: &str = "none";

/// The tab choices: [`TAB_NONE`], then dock panel ids ([`Panel::id`]).
pub const TAB_CHOICES: &[&str] = &[
    TAB_NONE,
    "viewport",
    "output_log",
    "outliner",
    "inspector",
    "content",
    "net",
    "problems",
];

/// What a play edge asks the shell to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DockActions {
    /// The tab to bring forward (re-added when it was closed).
    pub focus: Option<Panel>,
    /// Empty the Output Log's kept lines.
    pub clear_log: bool,
}

/// The edge detector's state and its counters (`editor.play_dock`).
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct PieDockStatus {
    /// Whether a session ran at the last [`step`] (`None` before the first).
    pub was_playing: Option<bool>,
    /// Session starts seen.
    pub starts: u64,
    /// Session ends seen.
    pub stops: u64,
    /// Output Log clears made on a start.
    pub log_clears: u64,
    /// The panel id of the last tab brought forward by an edge.
    pub last_focus: Option<String>,
}

/// The panel a tab preference names: `None` for [`TAB_NONE`] or a value that names no panel.
#[must_use]
pub fn tab_panel(value: &str) -> Option<Panel> {
    if value == TAB_NONE {
        return None;
    }
    Panel::from_id(value)
}

/// The actions of a play transition: a start (`was` false, `now` true) or a stop (`was` true,
/// `now` false). No edge answers no actions.
#[must_use]
pub fn transition(was: bool, now: bool, prefs: &EditorPreferences) -> DockActions {
    match (was, now) {
        (false, true) => DockActions {
            focus: tab_panel(&prefs.text(PREF_TAB_ON_PLAY)),
            clear_log: prefs.bool(PREF_CLEAR_LOG_ON_PLAY),
        },
        (true, false) => DockActions {
            focus: tab_panel(&prefs.text(PREF_TAB_ON_STOP)),
            clear_log: false,
        },
        _ => DockActions::default(),
    }
}

/// One frame of the detector: reads the play state, records the edge in [`PieDockStatus`] and
/// answers its actions. The first call only records the state (an editor that opens during a
/// session does not count a start).
pub fn step(world: &mut World) -> DockActions {
    let now = world
        .get_resource::<crate::pie::PieStatus>()
        .is_some_and(|status| status.mode.is_some());
    let prefs = world
        .get_resource::<EditorPreferences>()
        .cloned()
        .unwrap_or_default();
    let mut status = world.get_resource_or_insert_with(PieDockStatus::default);
    let was = status.was_playing.replace(now);
    let Some(was) = was else {
        return DockActions::default();
    };
    if was == now {
        return DockActions::default();
    }
    let actions = transition(was, now, &prefs);
    if now {
        status.starts += 1;
    } else {
        status.stops += 1;
    }
    if actions.clear_log {
        status.log_clears += 1;
    }
    if let Some(panel) = actions.focus {
        status.last_focus = Some(panel.id().to_owned());
    }
    actions
}

// ---------------------------------------------------------------------------------------------
// Agent surface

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
    let status = world.get_resource::<PieDockStatus>().cloned().unwrap_or_default();
    json!({
        "tab_on_play": prefs.text(PREF_TAB_ON_PLAY),
        "tab_on_stop": prefs.text(PREF_TAB_ON_STOP),
        "clear_log_on_play": prefs.bool(PREF_CLEAR_LOG_ON_PLAY),
        "choices": TAB_CHOICES,
        "playing": status.was_playing.unwrap_or(false),
        "starts": status.starts,
        "stops": status.stops,
        "log_clears": status.log_clears,
        "last_focus": status.last_focus,
    })
}

/// `editor.play_dock { tab_on_play?, tab_on_stop?, clear_log_on_play? }`: sets the given
/// preferences (all or nothing), then answers the settings and the counters.
fn editor_play_dock(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut prefs = world
        .get_resource::<EditorPreferences>()
        .cloned()
        .unwrap_or_default();
    let mut changed = Vec::new();
    for (param, key) in [
        ("tab_on_play", PREF_TAB_ON_PLAY),
        ("tab_on_stop", PREF_TAB_ON_STOP),
    ] {
        match params.get(param) {
            None | Some(Value::Null) => {}
            Some(Value::String(tab)) => {
                if !TAB_CHOICES.contains(&tab.as_str()) {
                    return Err(bad(
                        "play_dock_bad_tab",
                        format!("{param}: no tab choice is called {tab:?}"),
                        format!("one of {}", TAB_CHOICES.join(", ")),
                    ));
                }
                if prefs
                    .set(key, &PrefValue::Text(tab.clone()))
                    .map_err(|e| bad(e.code(), e.to_string(), ""))?
                {
                    changed.push(key);
                }
            }
            Some(_) => return Err(RpcError::wrong_type(param, "a string")),
        }
    }
    match params.get("clear_log_on_play") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(on)) => {
            if prefs
                .set(PREF_CLEAR_LOG_ON_PLAY, &PrefValue::Bool(*on))
                .map_err(|e| bad(e.code(), e.to_string(), ""))?
            {
                changed.push(PREF_CLEAR_LOG_ON_PLAY);
            }
        }
        Some(_) => return Err(RpcError::wrong_type("clear_log_on_play", "a boolean")),
    }
    world.insert_resource(prefs);
    let mut out = reply(world);
    out["changed"] = json!(changed);
    Ok(out)
}

/// The dock-on-play method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.play_dock",
            tool: "play_dock",
            description: "What the dock does when play starts and stops: the tab brought forward on a start \
                (`play.tab_on_play`) and on an end (`play.tab_on_stop`), `none` to leave the dock alone, and \
                whether a start empties the Output Log (`play.clear_log_on_play`). Given values are set as editor \
                preferences (all or nothing, never on the undo stack); the answer also counts the starts, ends and \
                log clears the editor applied. play_dock_bad_tab for a tab outside `choices`.",
            params: &[
                ParamSchema {
                    name: "tab_on_play",
                    kind: "string",
                    required: false,
                    description: "Tab brought forward when play starts: none, viewport, output_log, outliner, \
                        inspector, content, net or problems.",
                },
                ParamSchema {
                    name: "tab_on_stop",
                    kind: "string",
                    required: false,
                    description: "Tab brought forward when play ends (the same choices).",
                },
                ParamSchema {
                    name: "clear_log_on_play",
                    kind: "boolean",
                    required: false,
                    description: "Empty the Output Log when play starts.",
                },
            ],
            result: "{ tab_on_play, tab_on_stop, clear_log_on_play, choices, playing, starts, stops, log_clears, \
                last_focus: string | null, changed }",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_play_dock as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs(on_play: &str, on_stop: &str, clear: bool) -> EditorPreferences {
        let mut prefs = EditorPreferences::default();
        prefs.set(PREF_TAB_ON_PLAY, &PrefValue::Text(on_play.into())).ok();
        prefs.set(PREF_TAB_ON_STOP, &PrefValue::Text(on_stop.into())).ok();
        prefs.set(PREF_CLEAR_LOG_ON_PLAY, &PrefValue::Bool(clear)).ok();
        prefs
    }

    #[test]
    fn every_tab_choice_names_a_dock_panel() {
        for choice in TAB_CHOICES.iter().filter(|c| **c != TAB_NONE) {
            let panel = tab_panel(choice);
            assert!(panel.is_some(), "{choice} names no panel");
            assert_eq!(panel.map(Panel::id), Some(*choice));
        }
        assert_eq!(tab_panel(TAB_NONE), None);
    }

    #[test]
    fn pie13_defaults_leave_the_dock_and_log_alone() {
        let prefs = EditorPreferences::default();
        assert_eq!(prefs.text(PREF_TAB_ON_PLAY), TAB_NONE);
        assert_eq!(prefs.text(PREF_TAB_ON_STOP), TAB_NONE);
        assert!(!prefs.bool(PREF_CLEAR_LOG_ON_PLAY));
        assert_eq!(transition(false, true, &prefs), DockActions::default());
        assert_eq!(transition(true, false, &prefs), DockActions::default());
    }

    #[test]
    fn pie13_start_and_stop_edges_answer_their_own_tab() {
        let prefs = prefs("output_log", "viewport", true);
        assert_eq!(
            transition(false, true, &prefs),
            DockActions {
                focus: Some(Panel::OutputLog),
                clear_log: true
            }
        );
        assert_eq!(
            transition(true, false, &prefs),
            DockActions {
                focus: Some(Panel::Viewport),
                clear_log: false
            }
        );
        assert_eq!(transition(true, true, &prefs), DockActions::default());
        assert_eq!(transition(false, false, &prefs), DockActions::default());
    }

    #[test]
    fn pie13_step_acts_once_per_edge_and_counts() {
        let mut world = World::new();
        world.insert_resource(prefs("net", "outliner", true));
        world.insert_resource(crate::pie::PieStatus::default());
        // The first frame only records the state.
        assert_eq!(step(&mut world), DockActions::default());
        world.resource_mut::<crate::pie::PieStatus>().mode = Some(crate::pie::PlayMode::Playing);
        let start = step(&mut world);
        assert_eq!(start.focus, Some(Panel::Net));
        assert!(start.clear_log);
        // A second pass of the same frame sees no edge.
        assert_eq!(step(&mut world), DockActions::default());
        world.resource_mut::<crate::pie::PieStatus>().mode = None;
        let stop = step(&mut world);
        assert_eq!(stop.focus, Some(Panel::Outliner));
        assert!(!stop.clear_log);
        let status = world.resource::<PieDockStatus>();
        assert_eq!((status.starts, status.stops, status.log_clears), (1, 1, 1));
        assert_eq!(status.last_focus.as_deref(), Some("outliner"));
    }

    #[test]
    fn pie13_an_editor_opened_mid_session_counts_no_start() {
        let mut world = World::new();
        world.insert_resource(prefs("net", "none", true));
        world.insert_resource(crate::pie::PieStatus {
            mode: Some(crate::pie::PlayMode::Playing),
            ..Default::default()
        });
        assert_eq!(step(&mut world), DockActions::default());
        assert_eq!(world.resource::<PieDockStatus>().starts, 0);
    }

    #[test]
    fn pie13_play_dock_method_sets_prefs_and_refuses_unknown_tabs() {
        let mut world = World::new();
        let out = editor_play_dock(
            &mut world,
            &json!({ "tab_on_play": "output_log", "clear_log_on_play": true }),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(out["tab_on_play"], "output_log");
        assert_eq!(out["tab_on_stop"], "none");
        assert_eq!(out["clear_log_on_play"], true);
        assert_eq!(out["changed"].as_array().map(Vec::len), Some(2));
        let err = editor_play_dock(&mut world, &json!({ "tab_on_stop": "nowhere" }));
        assert!(err.is_err_and(|e| format!("{e:?}").contains("play_dock_bad_tab")));
        let err = editor_play_dock(&mut world, &json!({ "clear_log_on_play": "yes" }));
        assert!(err.is_err());
        // A refused call changes nothing.
        assert_eq!(
            world.resource::<EditorPreferences>().text(PREF_TAB_ON_STOP),
            TAB_NONE
        );
    }
}
