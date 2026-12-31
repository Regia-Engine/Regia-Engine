// SPDX-License-Identifier: MPL-2.0
//! Keyboard and palette behavior end to end, headless (ADR-16754): letter shortcuts by key position,
//! the object jump of the command palette, mouse shortcuts in the keymap file, and the options of the
//! action recorder. Every check goes through the palette's own frame function, the keymap file reader
//! or an agent method.

#![allow(clippy::unwrap_used)]

use regia_agent::{LocalReply, call_local};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::command_palette::{CommandKeymap, CommandPalette, KeyChord, show};
use regia_editor::editor_keymap;
use regia_editor::selection::Selection;
use regia_editor::viewport::{EditorCamera, ViewportSettings};
use regia_scene::prelude::{EntityGuid, Name, Transform};
use serde_json::{Value, json};

const LAMP_GUID: &str = "6f1c2f3e-8a53-4c7b-9f0e-2d4b5a697881";

fn app(root: Option<&std::path::Path>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<regia_editor::command::UndoStack>()
        .init_resource::<Selection>()
        .init_resource::<EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<ViewportSettings>();
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    let world = app.world_mut();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: root.map(std::path::Path::to_path_buf),
    });
    world.insert_resource(regia_agent::AgentPermissions {
        config: regia_agent::AgentConfig::default(),
        source: None,
    });
    regia_editor::agent_ext::install(world);
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: root.map(std::path::Path::to_path_buf),
    });
    app.update();
    app
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    match call_local(world, method, params, Some("keyboard-test")) {
        LocalReply::Done(result) => result.map_err(|e| format!("{e:?}")),
        LocalReply::Pending(_) => panic!("{method} answers at once"),
    }
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params.clone()).unwrap_or_else(|e| panic!("{method} {params}: {e}"))
}

/// One palette frame with `events`; the status line of a command that ran.
fn frame(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>) -> Option<String> {
    let mut status = None;
    let mut output = ctx.run_ui(
        egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            ..Default::default()
        },
        |ui| status = show(ui.ctx(), world, false).or(status.take()),
    );
    output.textures_delta.clear();
    status
}

fn key(key: egui::Key, position: egui::Key, pressed: bool) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: Some(position),
        pressed,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// An AZERTY keyboard prints A on the key at the US Q position: pressing it runs the command bound to
/// Q, and pressing the key that prints Q (at the US A position) does not.
#[test]
fn an_azerty_press_at_the_q_position_runs_the_command_bound_to_q() {
    let mut app = app(None);
    let world = app.world_mut();
    let mut keymap = CommandKeymap::default();
    keymap
        .bind("view.toggle_grid", KeyChord::parse("Q").unwrap())
        .unwrap();
    world.insert_resource(keymap);
    let ctx = egui::Context::default();
    frame(&ctx, world, vec![]);
    let before = world.resource::<ViewportSettings>().grid;
    frame(&ctx, world, vec![key(egui::Key::A, egui::Key::Q, true)]);
    frame(&ctx, world, vec![key(egui::Key::A, egui::Key::Q, false)]);
    assert_ne!(
        world.resource::<ViewportSettings>().grid,
        before,
        "the key at the US Q position runs the command bound to Q"
    );
    frame(&ctx, world, vec![key(egui::Key::Q, egui::Key::A, true)]);
    assert_ne!(
        world.resource::<ViewportSettings>().grid,
        before,
        "the key that prints Q sits at the US A position and does not run it"
    );
}

/// A guid pasted into the palette is the first row, and Enter selects and frames the object.
#[test]
fn a_pasted_object_id_selects_and_frames_the_object() {
    let mut app = app(None);
    let world = app.world_mut();
    let at = Vec3::new(40.0, 3.0, -12.0);
    let lamp = world
        .spawn((
            Name::new("Lamp".to_string()),
            Transform::from_translation(at),
            EntityGuid(LAMP_GUID.parse().unwrap()),
        ))
        .id();
    // One update carries the spawned transform to the world position the camera frames.
    app.update();
    let world = app.world_mut();
    for pasted in [
        LAMP_GUID.to_owned(),
        format!("  `{LAMP_GUID}` "),
        "/Lamp".to_owned(),
        format!("regia://entity/{LAMP_GUID}"),
    ] {
        world.insert_resource(Selection::default());
        world.insert_resource(EditorCamera::default());
        let ctx = egui::Context::default();
        world
            .get_resource_or_insert_with(CommandPalette::default)
            .open_fresh();
        frame(&ctx, world, vec![]);
        frame(&ctx, world, vec![egui::Event::Paste(pasted.clone())]);
        frame(&ctx, world, vec![key(egui::Key::Enter, egui::Key::Enter, true)]);
        assert_eq!(
            world.resource::<Selection>().entities(),
            [lamp],
            "{pasted:?} selects the object"
        );
        assert!(
            (world.resource::<EditorCamera>().target - at).length() < 1e-3,
            "{pasted:?} frames the object"
        );
        assert!(
            !world.resource::<CommandPalette>().open,
            "{pasted:?} closes the palette"
        );
    }
}

/// A mouse shortcut set through the palette's agent method runs its command, next to the key, and
/// survives the keymap file.
#[test]
fn a_mouse_shortcut_runs_its_command_and_round_trips_the_file() {
    let mut app = app(None);
    let world = app.world_mut();
    let bound = ok(
        world,
        "editor.command",
        json!({ "bind": { "id": "view.toggle_grid", "keys": "Ctrl+G", "mouse": "MouseBack" } }),
    );
    assert_eq!(bound["bound"]["keys"], "Ctrl+G");
    assert_eq!(bound["bound"]["mouse"], "MouseBack");
    let press = |pressed: bool| egui::Event::PointerButton {
        pos: egui::pos2(450.0, 600.0),
        button: egui::PointerButton::Extra1,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let ctx = egui::Context::default();
    frame(&ctx, world, vec![]);
    let before = world.resource::<ViewportSettings>().grid;
    frame(&ctx, world, vec![press(true)]);
    frame(&ctx, world, vec![press(false)]);
    assert_ne!(
        world.resource::<ViewportSettings>().grid,
        before,
        "the mouse button runs it"
    );

    let text = editor_keymap::keymap_to_text(world.resource::<CommandKeymap>(), &Default::default());
    let read = editor_keymap::parse_keymap(&text).unwrap();
    assert!(read.problems.is_empty(), "{:?}", read.problems);
    assert_eq!(&read.keymap, world.resource::<CommandKeymap>());
    assert!(text.contains("MouseBack"), "{text}");
}

/// A version 1 file loads as it did, and a version 2 file reads its mouse table.
#[test]
fn an_old_keymap_file_migrates_and_a_new_one_loads() {
    let old =
        editor_keymap::parse_keymap("( format_version: 1, bindings: { \"view.toggle_grid\": \"Ctrl+G\" } )")
            .unwrap();
    assert!(old.problems.is_empty());
    assert_eq!(old.keymap.bindings["view.toggle_grid"].label(), "Ctrl+G");
    let new = editor_keymap::parse_keymap(
        "( format_version: 2, bindings: { \"view.toggle_grid\": \"Ctrl+G\" }, \
         mouse: { \"view.toggle_grid\": \"Alt+MouseForward\" } )",
    )
    .unwrap();
    assert!(new.problems.is_empty(), "{:?}", new.problems);
    let written = editor_keymap::keymap_to_text(&new.keymap, &new.unknown);
    assert!(written.contains("Alt+MouseForward"), "{written}");
}

/// A binding from the keymap file wins over the built-in shortcut that holds the same key.
#[test]
fn a_saved_binding_beats_the_default_that_holds_its_chord() {
    let mut app = app(None);
    let world = app.world_mut();
    let taken = regia_editor::command_palette::find("view.zoom_in").unwrap();
    let read = editor_keymap::parse_keymap(&format!(
        "( format_version: 1, bindings: {{ \"view.toggle_grid\": \"{}\" }} )",
        taken.shortcut
    ))
    .unwrap();
    world.insert_resource(read.keymap);
    world.init_resource::<regia_editor::editor_prefs::EditorPreferences>();
    let chord = KeyChord::parse(taken.shortcut).unwrap();
    let ctx = egui::Context::default();
    frame(&ctx, world, vec![]);
    let before = world.resource::<ViewportSettings>().grid;
    let scale = |world: &World| {
        world
            .resource::<regia_editor::editor_prefs::EditorPreferences>()
            .float("appearance.ui_scale")
    };
    let scale_before = scale(world);
    frame(
        &ctx,
        world,
        vec![egui::Event::Key {
            key: chord.key,
            physical_key: Some(chord.key),
            pressed: true,
            repeat: false,
            modifiers: chord.shortcut().modifiers,
        }],
    );
    assert_ne!(world.resource::<ViewportSettings>().grid, before);
    assert!(
        (scale(world) - scale_before).abs() < 1e-9,
        "the default did not run"
    );
}

/// With the Delete toggle off, a Delete command runs but is not a step of the macro; with it on it is.
#[test]
fn the_recorder_leaves_delete_commands_out_when_its_toggle_is_off() {
    let dir = regia_test_utils::unique_temp_dir("keyboard-recorder");
    for (record_deletes, steps) in [(false, 1), (true, 2)] {
        let mut app = app(Some(&dir));
        let world = app.world_mut();
        let doomed = world
            .spawn((Name::new("Doomed".to_string()), Transform::default()))
            .id();
        let started = ok(
            world,
            "macro.record_start",
            json!({ "name": "tidy", "record_deletes": record_deletes }),
        );
        assert_eq!(started["record_deletes"], record_deletes);
        ok(world, "editor.command", json!({ "run": "view.toggle_grid" }));
        ok(world, "editor.delete", json!({ "entities": [doomed.to_bits()] }));
        assert!(world.get_entity(doomed).is_err(), "the command itself still runs");
        let stopped = ok(world, "macro.record_stop", json!({ "save": false }));
        assert_eq!(stopped["steps"], steps, "record_deletes = {record_deletes}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// `macro.record_stop` saves under a name chosen at the end, as the save dialog does.
#[test]
fn a_recording_saves_under_the_name_chosen_when_it_stops() {
    let dir = regia_test_utils::unique_temp_dir("keyboard-recorder-name");
    let mut app = app(Some(&dir));
    let world = app.world_mut();
    ok(world, "editor.command", json!({ "run": "macro.toggle_record" }));
    ok(world, "editor.command", json!({ "run": "view.toggle_grid" }));
    let refused = call(world, "macro.record_stop", json!({ "name": "../out" }));
    assert!(refused.is_err(), "a name that leaves the folder is refused");
    let stopped = ok(world, "macro.record_stop", json!({ "name": "grid-flip" }));
    assert_eq!(stopped["name"], "grid-flip");
    assert_eq!(ok(world, "macro.list", json!({}))["macros"], json!(["grid-flip"]));
    std::fs::remove_dir_all(&dir).ok();
}

/// The agent's routes to the same features: the layout's labels, and the jump to a referenced object.
#[test]
fn an_agent_reads_the_labels_and_jumps_to_an_object() {
    let mut app = app(None);
    let world = app.world_mut();
    let labels = ok(world, "editor.keyboard_labels", json!({}));
    assert_eq!(labels["letter_positions"], true, "{labels}");
    assert_eq!(labels["physical_keys"], false, "{labels}");
    let at = Vec3::new(-6.0, 1.0, 25.0);
    let lamp = world
        .spawn((
            Name::new("Lamp".to_string()),
            Transform::from_translation(at),
            EntityGuid(LAMP_GUID.parse().unwrap()),
        ))
        .id();
    // One update carries the spawned transform to the world position the camera frames.
    app.update();
    let world = app.world_mut();
    let link = format!("regia://entity/{LAMP_GUID}");
    let reply = ok(world, "editor.goto_object", json!({ "reference": link }));
    assert_eq!(
        reply,
        json!({ "entity": lamp.to_bits(), "name": "Lamp", "framed": true })
    );
    assert_eq!(world.resource::<Selection>().entities(), [lamp]);
    assert_eq!(world.resource::<EditorCamera>().target, at);
    assert!(
        call(world, "editor.goto_object", json!({ "reference": "/Nobody" }))
            .is_err_and(|error| error.contains("reference_not_found"))
    );
}
