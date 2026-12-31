// SPDX-License-Identifier: MPL-2.0
//! Shell dialogs and docking through the headless shell (ADR-16010): stacked dialogs answer
//! from the top under one veil, toasts draw under dialogs, Escape in a dialog's text field only
//! releases the focus, and a narrow main window shows its docked columns as one tab strip.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_editor::editor_prefs::EditorConfigPaths;
use regia_editor::extension::ui_kit::{self, ConfirmRequest};
use regia_editor::notifications::{self, NotificationLevel, Notifications};
use regia_editor::save_all_dialog::{self, SaveAllDialog, SavePurpose};
use regia_editor::shell::{EditorShell, Panel};
use regia_scene::prelude::{EntityGuid, Name, Transform};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

fn temp_project(label: &str) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir(&format!("shell-dialogs-{label}"));
    std::fs::create_dir_all(dir.join("assets/levels")).expect("assets");
    std::fs::write(
        dir.join("Regia.toml"),
        "[project]\nname = \"P\"\nid = \"com.example.p\"\n",
    )
    .expect("manifest");
    std::fs::write(
        dir.join("assets/levels/main.level.ron"),
        "( format_version: 1, entities: [] )",
    )
    .expect("level");
    dir
}

/// The form a text-field dialog edits.
#[derive(Reflect, Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
struct NameForm {
    name: String,
}

fn edit_app(config: &Path, root: &Path) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.register_type::<NameForm>();
    app.init_resource::<regia_editor::command::UndoStack>()
        .init_resource::<regia_editor::selection::Selection>()
        .init_resource::<regia_editor::viewport::EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>();
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app.world_mut().insert_resource(EditorConfigPaths::at(config));
    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
    app.update();
    app
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| e.message.clone())
}

/// Frame numbers keep growing across calls (egui's time never goes back).
static FRAME: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

const WIDE: egui::Vec2 = egui::vec2(1600.0, 1000.0);

/// One editor frame of `size` (the root pass and the frame effects) with `events`.
fn frame_sized(
    shell: &mut EditorShell,
    ctx: &egui::Context,
    world: &mut World,
    size: egui::Vec2,
    events: Vec<egui::Event>,
) -> egui::FullOutput {
    let n = FRAME.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
        time: Some(f64::from(n) / 60.0),
        predicted_dt: 1.0 / 60.0,
        events,
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| shell.ui(ui, world, None));
    shell.frame_effects(ctx, world);
    out.textures_delta.clear();
    out
}

fn frame(
    shell: &mut EditorShell,
    ctx: &egui::Context,
    world: &mut World,
    events: Vec<egui::Event>,
) -> egui::FullOutput {
    frame_sized(shell, ctx, world, WIDE, events)
}

fn frames(shell: &mut EditorShell, ctx: &egui::Context, world: &mut World, count: u32) -> egui::FullOutput {
    let mut last = frame(shell, ctx, world, Vec::new());
    for _ in 1..count {
        last = frame(shell, ctx, world, Vec::new());
    }
    last
}

fn key(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// Presses `k` for one frame, then lets two frames settle; the extension host's ui-kit sync
/// runs after each, as it does in `Last`.
fn press(shell: &mut EditorShell, ctx: &egui::Context, world: &mut World, k: egui::Key) {
    frame(shell, ctx, world, vec![key(k)]);
    ui_kit::sync(world);
    frames(shell, ctx, world, 2);
    ui_kit::sync(world);
}

/// A primary click at `pos`: press in one frame, release in the next.
fn click(shell: &mut EditorShell, ctx: &egui::Context, world: &mut World, pos: egui::Pos2) {
    let button = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    frame(shell, ctx, world, vec![egui::Event::PointerMoved(pos)]);
    frame(shell, ctx, world, vec![button(true)]);
    frame(shell, ctx, world, vec![button(false)]);
    frames(shell, ctx, world, 2);
}

/// Every text run in paint order: (index, screen rectangle, text).
fn texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<(usize, egui::Rect, String)> {
    fn walk(index: usize, shape: &egui::Shape, out: &mut Vec<(usize, egui::Rect, String)>) {
        match shape {
            egui::Shape::Text(text) => out.push((
                index,
                text.galley.rect.translate(text.pos.to_vec2()),
                text.galley.text().to_owned(),
            )),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(index, s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (index, clipped) in shapes.iter().enumerate() {
        walk(index, &clipped.shape, &mut out);
    }
    out
}

/// The paint index and rectangle of the last text run equal to `needle`.
fn last_text(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<(usize, egui::Rect)> {
    texts(shapes)
        .into_iter()
        .filter(|(_, _, text)| text == needle)
        .map(|(index, rect, _)| (index, rect))
        .next_back()
}

/// A shell on a project (a fresh egui context: a new editor process).
fn start(label: &str) -> (App, EditorShell, egui::Context) {
    let root = temp_project(label);
    let config = regia_test_utils::unique_temp_dir(&format!("shell-dialogs-config-{label}"));
    let app = edit_app(&config, &root);
    let shell = EditorShell::new(None, Some(root));
    (app, shell, egui::Context::default())
}

/// A Yes / No box whose answer lands in the returned slot.
fn ask(world: &mut World, id: &str) -> Arc<Mutex<Option<String>>> {
    let answer = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&answer);
    ui_kit::confirm(
        world,
        ConfirmRequest::yes_no(id, "Keep going?", "A box under test.", true),
        move |_, key| {
            if let Ok(mut slot) = slot.lock() {
                *slot = Some(key.to_owned());
            }
        },
    )
    .expect("confirm opens");
    answer
}

fn answered(answer: &Arc<Mutex<Option<String>>>) -> Option<String> {
    answer.lock().ok().and_then(|slot| slot.clone())
}

fn save_all_open(world: &World) -> bool {
    world
        .get_resource::<SaveAllDialog>()
        .is_some_and(|dialog| dialog.purpose.is_some())
}

/// Two stacked dialogs: Escape and Enter go to the top one only, whichever opened first.
#[test]
fn enter_and_escape_go_to_the_top_dialog_only() {
    // A box first, Save all on top: Escape closes Save all and leaves the box open.
    let (mut app, mut shell, ctx) = start("escape-top");
    let world = app.world_mut();
    frames(&mut shell, &ctx, world, 3);
    let answer = ask(world, "test.lower");
    frames(&mut shell, &ctx, world, 3);
    save_all_dialog::open_dialog(world, SavePurpose::SaveAll);
    frames(&mut shell, &ctx, world, 3);
    ui_kit::sync(world);
    assert!(save_all_open(world) && ui_kit::dialog_open(world, "test.lower"));
    press(&mut shell, &ctx, world, egui::Key::Escape);
    assert!(!save_all_open(world), "Escape closes the top dialog (Save all)");
    assert!(
        ui_kit::dialog_open(world, "test.lower"),
        "the box under it stays open"
    );
    assert_eq!(answered(&answer), None, "the box under it got no answer");
    // The box is the top dialog now: the next Escape answers it.
    press(&mut shell, &ctx, world, egui::Key::Escape);
    assert_eq!(answered(&answer).as_deref(), Some("no"));

    // Save all first, a box on top: Enter answers the box and leaves Save all open.
    let (mut app, mut shell, ctx) = start("enter-top");
    let world = app.world_mut();
    frames(&mut shell, &ctx, world, 3);
    save_all_dialog::open_dialog(world, SavePurpose::SaveAll);
    frames(&mut shell, &ctx, world, 3);
    let answer = ask(world, "test.upper");
    frames(&mut shell, &ctx, world, 3);
    press(&mut shell, &ctx, world, egui::Key::Enter);
    assert_eq!(
        answered(&answer).as_deref(),
        Some("yes"),
        "Enter picks the top box's default"
    );
    assert!(save_all_open(world), "Save all under it stays open");
    let listed = call(world, "editor.dialogs", json!({})).expect("editor.dialogs");
    assert_eq!(listed["top"], json!("save_all"), "{listed}");
}

/// A toast draws under an open dialog, and a click on it (under the veil) does nothing.
#[test]
fn toasts_draw_under_dialogs_and_clicks_under_the_veil_do_nothing() {
    let (mut app, mut shell, ctx) = start("veil");
    let world = app.world_mut();
    frames(&mut shell, &ctx, world, 3);
    notifications::post(world, NotificationLevel::Info, "test", "A toast under the dialog");
    let out = frames(&mut shell, &ctx, world, 2);
    let (_, dismiss) = last_text(&out.shapes, "Dismiss").expect("the toast's Dismiss button");
    save_all_dialog::open_dialog(world, SavePurpose::SaveAll);
    let out = frames(&mut shell, &ctx, world, 3);
    let (toast, _) = last_text(&out.shapes, "A toast under the dialog").expect("the toast still draws");
    let (title, _) = last_text(&out.shapes, "Save all").expect("the dialog title");
    assert!(
        toast < title,
        "the toast paints under the dialog (toast {toast}, dialog title {title})"
    );
    click(&mut shell, &ctx, world, dismiss.center());
    assert_eq!(
        world.resource::<Notifications>().visible_toasts().count(),
        1,
        "a click under the veil does not dismiss the toast"
    );
    assert!(
        save_all_open(world),
        "a click on the veil does not close the dialog"
    );
    let listed = call(world, "editor.dialogs", json!({})).expect("editor.dialogs");
    assert_eq!(listed["veil"], json!(true), "{listed}");
}

/// Escape in a dialog's text field releases the focus and keeps the dialog; a second Escape
/// closes it.
#[test]
fn escape_in_a_dialog_text_field_releases_focus_first() {
    let (mut app, mut shell, ctx) = start("text-escape");
    let world = app.world_mut();
    frames(&mut shell, &ctx, world, 3);
    let submitted = Arc::new(Mutex::new(None::<Option<NameForm>>));
    let slot = Arc::clone(&submitted);
    ui_kit::form(
        world,
        "test.rename",
        "Rename",
        NameForm {
            name: "Lantern".into(),
        },
        move |_, value| {
            if let Ok(mut slot) = slot.lock() {
                *slot = Some(value);
            }
        },
    )
    .expect("form opens");
    let out = frames(&mut shell, &ctx, world, 3);
    let (_, field) = last_text(&out.shapes, "Lantern").expect("the text field");
    click(&mut shell, &ctx, world, field.center());
    assert!(ctx.text_edit_focused(), "the click focuses the text field");
    press(&mut shell, &ctx, world, egui::Key::Escape);
    assert!(!ctx.text_edit_focused(), "Escape releases the text focus");
    assert!(
        ui_kit::dialog_open(world, "test.rename"),
        "the same Escape does not also close the dialog"
    );
    press(&mut shell, &ctx, world, egui::Key::Escape);
    assert!(
        !ui_kit::dialog_open(world, "test.rename"),
        "a second Escape closes it"
    );
    assert!(
        matches!(submitted.lock().ok().and_then(|s| s.clone()), Some(None)),
        "closed as a Cancel"
    );
}

/// The tab groups of a reported layout node, depth first.
fn tab_groups(node: &Value, out: &mut Vec<Vec<String>>) {
    if let Some(tabs) = node.pointer("/Tabs/tabs").and_then(Value::as_array) {
        out.push(tabs.iter().filter_map(Value::as_str).map(str::to_owned).collect());
    }
    if let Some(split) = node.get("Split") {
        tab_groups(&split["first"], out);
        tab_groups(&split["second"], out);
    }
}

/// A narrow main window shows its docked columns as one tab strip; widening restores the
/// columns, and the saved layout keeps them throughout.
#[test]
fn a_narrow_window_shows_tabs_and_widening_restores_the_columns() {
    let (mut app, mut shell, ctx) = start("narrow");
    let world = app.world_mut();
    frames(&mut shell, &ctx, world, 3);
    let wide = call(world, "editor.dock_narrow", json!({})).expect("editor.dock_narrow");
    assert_eq!(wide["narrow"], json!(false), "{wide}");
    let columns = wide["groups"].as_u64().unwrap_or(0);
    assert!(columns >= 3, "the default layout has columns: {wide}");
    let narrow_size = egui::vec2(420.0, 700.0);
    for _ in 0..3 {
        frame_sized(&mut shell, &ctx, world, narrow_size, Vec::new());
    }
    let narrow = call(world, "editor.dock_narrow", json!({})).expect("editor.dock_narrow");
    assert_eq!(narrow["narrow"], json!(true), "{narrow}");
    assert_eq!(narrow["groups"], json!(1), "one tab strip: {narrow}");
    let shown: Vec<String> = narrow["tabs"]
        .as_array()
        .map(|tabs| tabs.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    for panel in ["viewport", "outliner", "inspector"] {
        assert!(shown.iter().any(|t| t == panel), "{panel} is a tab: {narrow}");
    }
    // The saved layout is still the wide one.
    let layout = call(world, "editor.layout_get", json!({})).expect("layout_get")["layout"].clone();
    let mut groups = Vec::new();
    tab_groups(&layout["root"], &mut groups);
    assert!(groups.len() >= 3, "the layout keeps its columns: {layout}");
    // Widening restores the columns.
    frames(&mut shell, &ctx, world, 3);
    let restored = call(world, "editor.dock_narrow", json!({})).expect("editor.dock_narrow");
    assert_eq!(restored["narrow"], json!(false), "{restored}");
    assert_eq!(restored["groups"].as_u64(), Some(columns), "{restored}");
}

/// Opening a panel while the dock is narrow shows it in the strip: one already docked in a column,
/// again after another tab was shown, and one that was closed. Widening keeps the columns.
#[test]
fn a_panel_opened_while_narrow_shows_in_the_strip() {
    let (mut app, mut shell, ctx) = start("narrow-open");
    let world = app.world_mut();
    let columns = {
        frames(&mut shell, &ctx, world, 3);
        call(world, "editor.dock_narrow", json!({})).expect("editor.dock_narrow")["groups"].clone()
    };
    let shown = |shell: &mut EditorShell, world: &mut World| {
        for _ in 0..2 {
            frame_sized(shell, &ctx, world, egui::vec2(420.0, 700.0), Vec::new());
        }
        call(world, "editor.dock_narrow", json!({})).expect("editor.dock_narrow")
    };
    let first = shown(&mut shell, world);
    assert_eq!(first["narrow"], json!(true), "{first}");
    // Twice round, so each panel is also already the active tab of its own column when asked for.
    for panel in [
        Panel::Inspector,
        Panel::Outliner,
        Panel::Viewport,
        Panel::Inspector,
        Panel::Outliner,
    ] {
        shell.open_panel(panel);
        let state = shown(&mut shell, world);
        assert_eq!(state["active"], json!(panel.id()), "{state}");
    }
    assert!(
        !first["tabs"]
            .as_array()
            .is_some_and(|tabs| tabs.contains(&json!(Panel::UndoHistory.id()))),
        "the Undo History starts closed: {first}"
    );
    shell.open_panel(Panel::UndoHistory);
    let state = shown(&mut shell, world);
    assert_eq!(state["active"], json!(Panel::UndoHistory.id()), "{state}");
    frames(&mut shell, &ctx, world, 3);
    let wide = call(world, "editor.dock_narrow", json!({})).expect("editor.dock_narrow");
    assert_eq!(wide["groups"], columns, "{wide}");
}

/// `editor.outliner_find` answers the matches and puts the search in the docked Outliner's search
/// box, which then lists the match alone; an empty query gives every row back.
#[test]
fn outliner_find_searches_the_docked_outliner() {
    let (mut app, mut shell, ctx) = start("outliner-find");
    let world = app.world_mut();
    let [lamp, _] = ["Street lamp", "Barrel"].map(|name| {
        world
            .spawn((Name::new(name), Transform::default(), EntityGuid::new_random()))
            .id()
    });
    let shows = |out: &egui::FullOutput, needle: &str| last_text(&out.shapes, needle).is_some();
    let out = frames(&mut shell, &ctx, world, 3);
    assert!(shows(&out, "Street lamp") && shows(&out, "Barrel"));

    let found = call(world, "editor.outliner_find", json!({ "query": "lamp" })).expect("find");
    assert_eq!(found["matches"], json!(1), "{found}");
    assert_eq!(found["first"], json!(lamp.to_bits()), "{found}");
    assert_eq!(found["first_index"], json!(0), "{found}");
    assert_eq!(found["listed"], json!(1), "{found}");
    assert!(found["filter_error"].is_null(), "{found}");
    let out = frames(&mut shell, &ctx, world, 2);
    assert!(shows(&out, "lamp"), "the search box shows the query");
    assert!(shows(&out, "Street lamp") && !shows(&out, "Barrel"));

    let none = call(world, "editor.outliner_find", json!({ "query": "no such thing" })).expect("find");
    assert_eq!(none["matches"], json!(0), "{none}");
    assert!(none["first"].is_null() && none["first_index"].is_null(), "{none}");

    let cleared = call(world, "editor.outliner_find", json!({ "query": "" })).expect("clear");
    assert_eq!(cleared["query"], json!(""), "{cleared}");
    let out = frames(&mut shell, &ctx, world, 2);
    assert!(shows(&out, "Street lamp") && shows(&out, "Barrel"));

    assert!(
        call(world, "editor.outliner_find", json!({})).is_err(),
        "the query is required"
    );
}
