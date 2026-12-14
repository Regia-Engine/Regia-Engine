// SPDX-License-Identifier: MPL-2.0
//! The Play button's mode (ADR-13366): the button repeats the last way a session was started
//! (in the viewport, in a separate window, or as Simulate), and before any start it uses the
//! `play.default_mode` preference, which Quick settings chooses.
//!
//! The last mode is session view state ([`PlayMemory`]): it is not a document edit, so it stays off
//! the undo stack, and it is not saved. The default is an editor preference (a key of the existing
//! `editor_prefs.ron` map, so the file format is unchanged).
//!
//! The agent surface is `editor.play_mode { default?, play? }` (`book/agents/pie-modes.md`).

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::editor_prefs::{EditorPreferences, PrefValue};
use crate::pie::{PieRequest, PlayKind, PlayOptions};
use crate::viewport_agent::Handler;

/// The preference holding the Play button's mode before any session starts.
pub const DEFAULT_MODE_PREF: &str = "play.default_mode";

/// The ids of [`PlayLaunch`], in menu order (the preference's choices).
pub const PLAY_LAUNCH_CHOICES: &[&str] = &["viewport", "window", "simulate"];

/// The error reason of an unknown `editor.play_mode { default }`.
pub const PLAY_DEFAULT_UNKNOWN: &str = "play_default_unknown";

/// How the Play button starts a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayLaunch {
    /// Play in the editor viewport.
    #[default]
    Viewport,
    /// Play in a separate window (where the host has a window system).
    Window,
    /// Simulate: the world runs with no local player.
    Simulate,
}

impl PlayLaunch {
    /// The stable id (`viewport`, `window`, `simulate`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewport => "viewport",
            Self::Window => "window",
            Self::Simulate => "simulate",
        }
    }

    /// Parses [`PlayLaunch::as_str`].
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "viewport" => Some(Self::Viewport),
            "window" => Some(Self::Window),
            "simulate" => Some(Self::Simulate),
            _ => None,
        }
    }

    /// Every mode, in [`PLAY_LAUNCH_CHOICES`] order.
    pub const ALL: [Self; 3] = [Self::Viewport, Self::Window, Self::Simulate];

    /// The mode a session started with `options` was launched in.
    #[must_use]
    pub fn of(options: &PlayOptions) -> Self {
        if options.kind == PlayKind::Simulate {
            Self::Simulate
        } else if options.window {
            Self::Window
        } else {
            Self::Viewport
        }
    }

    /// The request the Play button queues in this mode: the plain request for the viewport (what
    /// the button always queued), otherwise the options of that mode.
    #[must_use]
    pub fn request(self) -> PieRequest {
        match self {
            Self::Viewport => PieRequest::Play,
            Self::Window => PieRequest::PlayWith(PlayOptions {
                window: true,
                ..PlayOptions::default()
            }),
            Self::Simulate => PieRequest::PlayWith(PlayOptions {
                kind: PlayKind::Simulate,
                ..PlayOptions::default()
            }),
        }
    }

    /// The mode's name in the editor's language.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Viewport => tr!("ed-play-memory-in-viewport", "In viewport"),
            Self::Window => tr!("ed-play-memory-in-window", "In window"),
            Self::Simulate => tr!("ed-play-memory-simulate", "Simulate"),
        }
    }
}

/// The remembered mode for this editor run (`None`: use the default). A successful session start
/// or an explicit default choice updates it. View state: never on the undo stack, never saved.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayMemory {
    /// The remembered launch mode.
    pub last: Option<PlayLaunch>,
}

/// Records how a session that just started was launched ([`crate::pie::apply_request`] calls this
/// once the session exists, so a refused start leaves the memory as it was).
pub fn note_started(world: &mut World, options: &PlayOptions) {
    let launch = PlayLaunch::of(options);
    let mut memory = world.get_resource_or_insert_with(PlayMemory::default);
    if memory.last != Some(launch) {
        memory.last = Some(launch);
    }
}

/// The `play.default_mode` preference (the viewport when no preferences exist).
#[must_use]
pub fn default_mode(world: &World) -> PlayLaunch {
    world
        .get_resource::<EditorPreferences>()
        .and_then(|prefs| PlayLaunch::parse(prefs.text_ref(DEFAULT_MODE_PREF)))
        .unwrap_or_default()
}

/// The mode the Play button repeats: the last session's, else the default.
#[must_use]
pub fn button_mode(world: &World) -> PlayLaunch {
    world
        .get_resource::<PlayMemory>()
        .and_then(|memory| memory.last)
        .unwrap_or_else(|| default_mode(world))
}

/// [`button_mode`] as this host can start it: a separate window needs a window system, so without
/// one the button plays in the viewport.
#[must_use]
pub fn button_launch(world: &World) -> PlayLaunch {
    match button_mode(world) {
        PlayLaunch::Window if !world.contains_resource::<crate::play_window::PlayWindowSupport>() => {
            PlayLaunch::Viewport
        }
        launch => launch,
    }
}

/// The request the Play button (and its shortcut and menu item) queues now.
#[must_use]
pub fn button_request(world: &World) -> PieRequest {
    button_launch(world).request()
}

/// Queues [`button_request`].
pub fn queue_button_play(world: &mut World) {
    let request = button_request(world);
    world
        .get_resource_or_insert_with::<crate::pie::PieRequests>(Default::default)
        .push(request);
}

/// Chooses `launch` as the default mode (Quick settings, `editor.play_mode { default }`). The Play
/// button follows the choice at once: the last-mode memory is set to it too. Returns whether the
/// preference changed.
pub fn set_default(world: &mut World, launch: PlayLaunch) -> bool {
    let changed = {
        let mut prefs = world.get_resource_or_insert_with(EditorPreferences::default);
        match prefs.set(DEFAULT_MODE_PREF, &PrefValue::Text(launch.as_str().to_owned())) {
            Ok(changed) => changed,
            Err(err) => {
                tracing::warn!(target: "regia_editor", "play default mode: {err}");
                false
            }
        }
    };
    let mut memory = world.get_resource_or_insert_with(PlayMemory::default);
    if memory.last != Some(launch) {
        memory.last = Some(launch);
    }
    changed
}

/// The Quick settings row: the default mode, one selectable choice per mode.
pub fn quick_settings_row(ui: &mut egui::Ui, world: &mut World) {
    let current = default_mode(world);
    let window = world.contains_resource::<crate::play_window::PlayWindowSupport>();
    ui.label(tr!("ed-play-memory-play-button-default", "Play button default"));
    ui.horizontal_wrapped(|ui| {
        for launch in PlayLaunch::ALL {
            let text = launch.label();
            let response = ui
                .add_enabled_ui(launch != PlayLaunch::Window || window, |ui| {
                    crate::agent_parity::action_selectable(
                        ui,
                        &crate::agent_parity::QUICK_PLAY_DEFAULT,
                        &text,
                        current == launch,
                    )
                })
                .inner;
            if response.clicked() {
                set_default(world, launch);
            }
        }
    });
}

/// The Play button's hover text when it repeats a mode other than the viewport (`None` for the
/// viewport: the button keeps its plain hover text).
#[must_use]
pub fn button_hover(launch: PlayLaunch) -> Option<String> {
    match launch {
        PlayLaunch::Viewport => None,
        PlayLaunch::Window => Some(tr!(
            "ed-play-memory-play-in-a-separate-window",
            "Play the level in a separate window, as last time (Alt+P)"
        )),
        PlayLaunch::Simulate => Some(tr!(
            "ed-play-memory-simulate-as-last-time",
            "Simulate the level with no player, as last time (Alt+P)"
        )),
    }
}

// ---------------------------------------------------------------------------------------------
// Agent method

/// `editor.play_mode`.
fn play_mode_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(value) = params.get("default").filter(|v| !v.is_null()) {
        let launch = value.as_str().and_then(PlayLaunch::parse).ok_or_else(|| {
            crate::agent_ext::play_option_error(
                PLAY_DEFAULT_UNKNOWN,
                format!("`default` must be \"viewport\", \"window\" or \"simulate\", not {value}"),
            )
        })?;
        set_default(world, launch);
    }
    let play = params.get("play").and_then(Value::as_bool).unwrap_or(false);
    let request = button_request(world);
    if play {
        world
            .get_resource_or_insert_with::<crate::pie::PieRequests>(Default::default)
            .push(request);
    }
    Ok(json!({
        "default": default_mode(world).as_str(),
        "last": world.get_resource::<PlayMemory>().and_then(|m| m.last).map(PlayLaunch::as_str),
        "button": button_launch(world).as_str(),
        "window_available": world.contains_resource::<crate::play_window::PlayWindowSupport>(),
        "queued": play,
    }))
}

/// The Play button mode's agent method, installed by `agent_ext::all_methods`.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.play_mode",
            tool: "editor_play_mode",
            description: "The Play button's mode: it repeats how the last session started (`viewport`, `window` or \
                `simulate`), and before any start it uses the `play.default_mode` preference that Quick settings \
                chooses. `default` sets that preference (the button follows it at once); `play: true` queues what the \
                button would start now. Without a window system a `window` mode plays in the viewport.",
            params: &[
                ParamSchema {
                    name: "default",
                    kind: "string",
                    required: false,
                    description: "`viewport`, `window` or `simulate`: the new default mode. Unknown is \
                        `play_default_unknown`.",
                },
                ParamSchema {
                    name: "play",
                    kind: "boolean",
                    required: false,
                    description: "Queue the Play button's request (applied on the next editor frame; poll \
                        editor.play_state).",
                },
            ],
            result: "{ default, last, button, window_available, queued }",
            mutating: true,
            permission: Permission::Play,
        },
        play_mode_method as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> World {
        let mut world = World::new();
        world.init_resource::<EditorPreferences>();
        world.init_resource::<crate::command::UndoStack>();
        world
    }

    fn queued(world: &World) -> Vec<PieRequest> {
        world
            .get_resource::<crate::pie::PieRequests>()
            .map(|q| q.queue.clone())
            .unwrap_or_default()
    }

    #[test]
    fn keyboard_selects_the_quick_settings_default_at_two_scales() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        for scale in [1.0, 1.75] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let mut world = world();
            let size = [900.0, 500.0];
            let mut draw = |ui: &mut egui::Ui| {
                egui::CentralPanel::default().show(ui, |ui| quick_settings_row(ui, &mut world));
            };
            frame(&ctx, size, vec![], &mut draw);
            tab_to(&ctx, size, "Simulate", false, 12, &mut draw);
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                &mut draw,
            );
            assert_eq!(default_mode(&world), PlayLaunch::Simulate);
            assert_eq!(button_mode(&world), PlayLaunch::Simulate);
            assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        }
    }

    #[test]
    fn reselecting_the_default_restores_it_as_the_button_mode() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        let ctx = egui::Context::default();
        let mut world = world();
        world.insert_resource(PlayMemory {
            last: Some(PlayLaunch::Simulate),
        });
        assert_eq!(default_mode(&world), PlayLaunch::Viewport);
        assert_eq!(button_mode(&world), PlayLaunch::Simulate);
        let size = [900.0, 500.0];
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| quick_settings_row(ui, &mut world));
        };
        frame(&ctx, size, vec![], &mut draw);
        tab_to(&ctx, size, "In viewport", false, 12, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        assert_eq!(button_mode(&world), PlayLaunch::Viewport);
        assert_eq!(default_mode(&world), PlayLaunch::Viewport);
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
    }

    #[test]
    fn the_play_button_repeats_the_last_play_mode() {
        let mut world = world();
        world.insert_resource(crate::play_window::PlayWindowSupport);
        // Nothing started yet: the default (the viewport).
        assert_eq!(button_request(&world), PieRequest::Play);
        // A session started in a separate window: the button repeats it.
        let window = PlayOptions {
            window: true,
            ..PlayOptions::default()
        };
        note_started(&mut world, &window);
        assert_eq!(button_mode(&world), PlayLaunch::Window);
        assert_eq!(button_request(&world), PieRequest::PlayWith(window));
        // Then Simulate from its own button: Play repeats Simulate.
        let simulate = PlayOptions {
            kind: PlayKind::Simulate,
            ..PlayOptions::default()
        };
        note_started(&mut world, &simulate);
        queue_button_play(&mut world);
        assert_eq!(queued(&world), vec![PieRequest::PlayWith(simulate)]);
        // None of it is a document edit.
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
    }

    #[test]
    fn the_play_button_plays_in_the_viewport_without_a_window_system() {
        let mut world = world();
        note_started(
            &mut world,
            &PlayOptions {
                window: true,
                ..PlayOptions::default()
            },
        );
        assert_eq!(button_mode(&world), PlayLaunch::Window);
        assert_eq!(button_launch(&world), PlayLaunch::Viewport);
        assert_eq!(button_request(&world), PieRequest::Play);
    }

    #[test]
    fn the_default_play_mode_is_a_preference_the_button_follows() {
        let mut world = world();
        assert_eq!(default_mode(&world), PlayLaunch::Viewport);
        assert!(set_default(&mut world, PlayLaunch::Simulate));
        assert_eq!(
            world.resource::<EditorPreferences>().text(DEFAULT_MODE_PREF),
            "simulate"
        );
        assert_eq!(button_mode(&world), PlayLaunch::Simulate);
        // A fresh editor run (no memory) starts from the saved default.
        world.remove_resource::<PlayMemory>();
        assert_eq!(button_mode(&world), PlayLaunch::Simulate);
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        // Every mode round-trips through its id and the preference accepts each.
        for launch in PlayLaunch::ALL {
            assert_eq!(PlayLaunch::parse(launch.as_str()), Some(launch));
            set_default(&mut world, launch);
            assert_eq!(default_mode(&world), launch);
        }
        assert_eq!(
            PLAY_LAUNCH_CHOICES,
            PlayLaunch::ALL.map(PlayLaunch::as_str).as_slice()
        );
    }

    #[test]
    fn play_mode_method_sets_the_default_and_plays_like_the_button() {
        let mut world = world();
        let answer = play_mode_method(&mut world, &json!({})).expect("valid play mode request");
        assert_eq!(answer["default"], "viewport");
        assert_eq!(answer["last"], Value::Null);
        assert_eq!(answer["button"], "viewport");
        assert_eq!(answer["window_available"], false);
        assert!(queued(&world).is_empty());
        let answer = play_mode_method(&mut world, &json!({ "default": "simulate", "play": true }))
            .expect("valid play mode request");
        assert_eq!(answer["default"], "simulate");
        assert_eq!(answer["last"], "simulate");
        assert_eq!(answer["button"], "simulate");
        assert_eq!(answer["queued"], true);
        assert_eq!(queued(&world), vec![PlayLaunch::Simulate.request()]);
        let err = play_mode_method(&mut world, &json!({ "default": "elsewhere" }))
            .expect_err("unknown default mode is refused");
        let reason = err
            .data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str);
        assert_eq!(reason, Some(PLAY_DEFAULT_UNKNOWN));
        // Refused: the default is unchanged.
        assert_eq!(default_mode(&world), PlayLaunch::Simulate);
    }
}
