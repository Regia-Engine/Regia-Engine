// SPDX-License-Identifier: MPL-2.0
//! Pinned Inspector windows as OS windows (INS-11, KI-ED-025 (d), ADR-13234) through the headless
//! shell, `editor.inspector_open_pinned` and egui's multi-viewport output. The helper [`frame`]
//! does what the editor binary's runner does each frame: the root pass, the frame effects, then one
//! pass per child viewport the root pass's `viewport_output` lists, each calling `os_window_ui`.

use std::path::{Path, PathBuf};

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_editor::editor_prefs::EditorConfigPaths;
use regia_editor::inspector::pinned::{self, PinnedInspectors};
use regia_editor::os_windows::OsWindowSupport;
use regia_editor::shell::EditorShell;
use regia_scene::prelude::{Name, Transform};
use serde_json::{Value, json};

fn unique_dir(label: &str) -> PathBuf {
    regia_test_utils::unique_temp_dir(&format!("pinned-os-windows-{label}"))
}

fn temp_project(label: &str) -> PathBuf {
    let dir = unique_dir(label);
    std::fs::create_dir_all(dir.join("assets/levels")).expect("assets");
    std::fs::write(
        dir.join("Regia.toml"),
        "[project]\nname = \"W\"\nid = \"com.example.w\"\n",
    )
    .expect("manifest");
    std::fs::write(
        dir.join("assets/levels/main.level.ron"),
        "( format_version: 1, entities: [] )",
    )
    .expect("level");
    dir
}

fn edit_app(config: &Path, root: &Path, mode: &str) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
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
    // The mode is asked for explicitly: its default differs per platform (`os` on Linux and
    // Windows, single-window elsewhere).
    call(
        app.world_mut(),
        "editor.prefs_set",
        json!({ "values": { "ui.floating_windows": mode } }),
    )
    .expect("floating window mode");
    app.update();
    app
}

/// Calls an agent method; an error answers its `reason` (or `code`) data, else its message.
fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| {
        e.data
            .as_ref()
            .and_then(|d| d.get("reason").or_else(|| d.get("code")))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned)
    })
}

/// The main window's inner rectangle on the desktop (points).
const MAIN: egui::Rect = egui::Rect {
    min: egui::pos2(100.0, 50.0),
    max: egui::pos2(1380.0, 850.0),
};

/// One frame's outputs: the root pass and each OS window's pass.
struct Frame {
    root: egui::FullOutput,
    windows: Vec<(egui::ViewportId, egui::FullOutput)>,
}

impl Frame {
    /// The child viewports egui listed (what the runner opens windows for).
    fn listed(&self) -> Vec<(egui::ViewportId, egui::ViewportBuilder)> {
        let mut out: Vec<_> = self
            .root
            .viewport_output
            .iter()
            .filter(|(id, _)| **id != egui::ViewportId::ROOT)
            .map(|(id, v)| (*id, v.builder.clone()))
            .collect();
        out.sort_by_key(|(id, _)| egui::Id::from(*id).value());
        out
    }

    /// The pass of child viewport `id`.
    fn pass(&self, id: egui::ViewportId) -> Option<&egui::FullOutput> {
        self.windows.iter().find(|(v, _)| *v == id).map(|(_, out)| out)
    }
}

/// One editor frame the way the editor binary runs it (see the module docs). `close` marks a
/// child viewport whose OS window's close button was pressed this frame.
fn frame(
    shell: &mut EditorShell,
    ctx: &egui::Context,
    world: &mut World,
    n: u32,
    close: Option<egui::ViewportId>,
) -> Frame {
    let mut root_raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, MAIN.size())),
        time: Some(f64::from(n) / 60.0),
        predicted_dt: 1.0 / 60.0,
        ..Default::default()
    };
    root_raw.viewports.insert(
        egui::ViewportId::ROOT,
        egui::ViewportInfo {
            inner_rect: Some(MAIN),
            ..Default::default()
        },
    );
    let mut root = ctx.run_ui(root_raw, |ui| shell.ui(ui, world, None));
    shell.frame_effects(ctx, world);
    root.textures_delta.clear();
    let children: Vec<egui::ViewportId> = root
        .viewport_output
        .keys()
        .copied()
        .filter(|id| *id != egui::ViewportId::ROOT)
        .collect();
    let mut windows = Vec::new();
    for id in children {
        let size = egui::vec2(480.0, 360.0);
        let mut raw = egui::RawInput {
            viewport_id: id,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            time: Some(f64::from(n) / 60.0),
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        };
        let mut events = Vec::new();
        if close == Some(id) {
            events.push(egui::ViewportEvent::Close);
        }
        raw.viewports.insert(
            id,
            egui::ViewportInfo {
                parent: Some(egui::ViewportId::ROOT),
                inner_rect: Some(egui::Rect::from_min_size(egui::pos2(1500.0, 120.0), size)),
                events,
                ..Default::default()
            },
        );
        let mut out = ctx.run_ui(raw, |ui| shell.os_window_ui(ui, id, world, None));
        out.textures_delta.clear();
        windows.push((id, out));
    }
    Frame { root, windows }
}

/// Frame numbers keep growing across calls (egui's time never goes back).
static FRAME: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn next_frame() -> u32 {
    FRAME.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn frames(shell: &mut EditorShell, ctx: &egui::Context, world: &mut World, count: u32) -> Frame {
    let mut last = frame(shell, ctx, world, next_frame(), None);
    for _ in 1..count {
        last = frame(shell, ctx, world, next_frame(), None);
    }
    last
}

/// Whether `shapes` hold a text run equal to `needle`.
fn has_text(shapes: &[egui::epaint::ClippedShape], needle: &str) -> bool {
    fn walk(shape: &egui::Shape, needle: &str) -> bool {
        match shape {
            egui::Shape::Text(text) => text.galley.text() == needle,
            egui::Shape::Vec(shapes) => shapes.iter().any(|s| walk(s, needle)),
            _ => false,
        }
    }
    shapes.iter().any(|clipped| walk(&clipped.shape, needle))
}

/// A shell on a project in floating window mode `mode`, egui set up as the editor binary sets it
/// (multi-viewport runner).
fn setup(label: &str, mode: &str) -> (App, EditorShell, egui::Context, PathBuf, PathBuf) {
    let config = unique_dir(&format!("{label}-config"));
    let root = temp_project(label);
    let mut app = edit_app(&config, &root, mode);
    app.world_mut().insert_resource(OsWindowSupport::default());
    let ctx = egui::Context::default();
    ctx.set_embed_viewports(false);
    let shell = EditorShell::new(None, Some(root.clone()));
    (app, shell, ctx, config, root)
}

fn cleanup(config: &Path, root: &Path) {
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
}

fn bits(entities: &[Entity]) -> Vec<u64> {
    entities.iter().map(|e| e.to_bits()).collect()
}

#[test]
fn a_pinned_inspector_opens_its_own_os_window_moves_back_and_closes_from_it() {
    let (mut app, mut shell, ctx, config, root) = setup("os", "os");
    let world = app.world_mut();
    let lamp = world.spawn((Name::new("Lamp"), Transform::default())).id();
    let first = frames(&mut shell, &ctx, world, 3);
    assert!(first.listed().is_empty(), "no pinned window yet");

    // Opening one in OS-window mode gives it its own OS window by default.
    let reply = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits() }),
    )
    .expect("open");
    assert_eq!(reply["opened"], true, "{reply}");
    assert_eq!(reply["os_window"], true, "{reply}");
    assert_eq!(reply["os_windows"], json!([lamp.to_bits()]), "{reply}");
    let out = frames(&mut shell, &ctx, world, 3);
    let listed = out.listed();
    assert_eq!(listed.len(), 1, "one OS window: {listed:?}");
    let (id, builder) = &listed[0];
    assert_eq!(*id, pinned::viewport_id(lamp));
    let title = builder.title.clone().unwrap_or_default();
    assert!(title.starts_with("Inspector: Lamp"), "{title}");
    assert_eq!(builder.app_id.as_deref(), Some("regia.editor-panel"));
    let pass = out.pass(*id).expect("the runner drew the window");
    assert!(
        has_text(&pass.shapes, "Entity: Lamp"),
        "the OS window draws the entity's Inspector"
    );
    assert!(
        !has_text(&out.root.shapes, "Inspector: Lamp"),
        "the main window no longer draws it as a window inside itself"
    );
    assert_eq!(
        call(
            world,
            "editor.inspector_open_pinned",
            json!({ "entity": lamp.to_bits() })
        )
        .expect("status")["os_mode"],
        true
    );

    // os_window: false moves it into the editor window; true moves it out again.
    let reply = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "os_window": false }),
    )
    .expect("inside");
    assert_eq!(reply["opened"], false, "already open: {reply}");
    assert_eq!(reply["os_window"], false, "{reply}");
    assert_eq!(reply["os_windows"], json!([]), "{reply}");
    let out = frames(&mut shell, &ctx, world, 3);
    assert!(out.listed().is_empty(), "back inside: {:?}", out.listed());
    assert!(
        has_text(&out.root.shapes, "Inspector: Lamp"),
        "the main window draws it again"
    );
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "os_window": true }),
    )
    .expect("out again");
    let out = frames(&mut shell, &ctx, world, 3);
    assert_eq!(out.listed().len(), 1, "its own window again");

    // The OS window's close button closes the pinned Inspector.
    let id = pinned::viewport_id(lamp);
    frame(&mut shell, &ctx, world, next_frame(), Some(id));
    let out = frames(&mut shell, &ctx, world, 2);
    assert!(out.listed().is_empty(), "closed: {:?}", out.listed());
    assert!(world.resource::<PinnedInspectors>().windows.is_empty());

    // The runner's close path (a window close request the runner sees first) closes it too.
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits() }),
    )
    .expect("reopen");
    frames(&mut shell, &ctx, world, 2);
    assert!(pinned::close_os_viewport(world, id), "a pinned window's viewport");
    assert!(
        !pinned::close_os_viewport(world, egui::ViewportId::ROOT),
        "the main window is not a pinned window"
    );
    let out = frames(&mut shell, &ctx, world, 2);
    assert!(out.listed().is_empty());

    // Despawning the entity closes its OS window.
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits() }),
    )
    .expect("reopen");
    assert_eq!(frames(&mut shell, &ctx, world, 2).listed().len(), 1);
    world.despawn(lamp);
    let out = frames(&mut shell, &ctx, world, 2);
    assert!(out.listed().is_empty(), "closed with its entity");
    assert!(world.resource::<PinnedInspectors>().windows.is_empty());
    assert!(world.resource::<PinnedInspectors>().in_editor_window.is_empty());
    assert!(
        world
            .resource::<regia_editor::command::UndoStack>()
            .history()
            .is_empty(),
        "view state: nothing on the undo stack"
    );
    cleanup(&config, &root);
}

#[test]
fn several_pinned_inspectors_get_one_os_window_each() {
    let (mut app, mut shell, ctx, config, root) = setup("several", "os");
    let world = app.world_mut();
    let lamp = world.spawn((Name::new("Lamp"), Transform::default())).id();
    let rock = world.spawn((Name::new("Rock"), Transform::default())).id();
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits() }),
    )
    .expect("lamp");
    let reply = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": rock.to_bits() }),
    )
    .expect("rock");
    assert_eq!(reply["windows"], json!(bits(&[lamp, rock])), "{reply}");
    assert_eq!(reply["os_windows"], json!(bits(&[lamp, rock])), "{reply}");
    let out = frames(&mut shell, &ctx, world, 3);
    let listed = out.listed();
    assert_eq!(listed.len(), 2, "{listed:?}");
    for (entity, name) in [(lamp, "Lamp"), (rock, "Rock")] {
        let id = pinned::viewport_id(entity);
        let (_, builder) = listed
            .iter()
            .find(|(v, _)| *v == id)
            .unwrap_or_else(|| panic!("{name} listed"));
        assert!(
            builder
                .title
                .as_deref()
                .is_some_and(|t| t.starts_with(&format!("Inspector: {name}"))),
            "{:?}",
            builder.title
        );
        assert!(builder.position.is_some(), "placed relative to the main window");
        assert!(
            has_text(&out.pass(id).expect("drawn").shapes, &format!("Entity: {name}")),
            "{name}'s window draws {name}"
        );
    }
    let positions: Vec<_> = listed.iter().map(|(_, b)| b.position).collect();
    assert_ne!(positions[0], positions[1], "the windows do not stack exactly");
    // Closing through the agent closes the OS window.
    let reply = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "close": true }),
    )
    .expect("close");
    assert_eq!(reply["os_windows"], json!([rock.to_bits()]), "{reply}");
    let out = frames(&mut shell, &ctx, world, 2);
    assert_eq!(out.listed().len(), 1);
    assert_eq!(out.listed()[0].0, pinned::viewport_id(rock));
    cleanup(&config, &root);
}

#[test]
fn single_window_mode_keeps_pinned_inspectors_inside_and_refuses_an_os_window() {
    let (mut app, mut shell, ctx, config, root) = setup("single", "in_window");
    let world = app.world_mut();
    let lamp = world.spawn((Name::new("Lamp"), Transform::default())).id();
    frames(&mut shell, &ctx, world, 2);
    let reply = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits() }),
    )
    .expect("open");
    assert_eq!(reply["os_mode"], false, "{reply}");
    assert_eq!(reply["os_window"], false, "{reply}");
    assert_eq!(reply["os_windows"], json!([]), "{reply}");
    let out = frames(&mut shell, &ctx, world, 3);
    assert!(out.listed().is_empty(), "single-window mode opens no OS window");
    assert!(has_text(&out.root.shapes, "Inspector: Lamp"), "drawn inside");
    let err = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "os_window": true }),
    )
    .expect_err("no OS windows here");
    assert_eq!(err, "float_mode_mismatch");
    let err = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "os_window": 1 }),
    )
    .expect_err("not a boolean");
    assert_eq!(err, "F0002", "a non-boolean os_window is invalid_params");
    cleanup(&config, &root);
}

/// The builder egui listed for `entity`'s pinned Inspector OS window.
fn builder_of(out: &Frame, entity: Entity) -> egui::ViewportBuilder {
    let id = pinned::viewport_id(entity);
    out.listed()
        .into_iter()
        .find(|(v, _)| *v == id)
        .map(|(_, builder)| builder)
        .unwrap_or_else(|| panic!("no OS window listed for {entity:?}: {:?}", out.listed()))
}

/// The listed window's `[x, y, width, height]` (desktop points).
fn placed(builder: &egui::ViewportBuilder) -> [f32; 4] {
    let pos = builder.position.expect("a position");
    let size = builder.inner_size.expect("a size");
    [pos.x, pos.y, size.x, size.y]
}

/// Where the harness's runner reports every child window ([`frame`]): desktop points.
const CHILD_AT: [f32; 4] = [1500.0, 120.0, 480.0, 360.0];

/// The default cascade place of the first pinned Inspector OS window: 96 points in from the main
/// window's top-left corner, 360 x 520.
const FIRST_CASCADE: [f32; 4] = [196.0, 146.0, 360.0, 520.0];

#[test]
fn a_pinned_os_window_reopens_where_it_was_at_its_size() {
    let (mut app, mut shell, ctx, config, root) = setup("remember", "os");
    let world = app.world_mut();
    let lamp = world.spawn((Name::new("Lamp"), Transform::default())).id();
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits() }),
    )
    .expect("open");
    let out = frames(&mut shell, &ctx, world, 3);
    assert_eq!(
        placed(&builder_of(&out, lamp)),
        FIRST_CASCADE,
        "a new window cascades"
    );
    // The window was moved and resized to CHILD_AT (the runner reports it there); closing and
    // reopening it puts it back there, at that size.
    let reply = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "close": true }),
    )
    .expect("close");
    assert_eq!(
        reply["rect"],
        json!({ "x": 1400.0, "y": 70.0, "width": 480.0, "height": 360.0 }),
        "the place is answered relative to the main window: {reply}"
    );
    assert!(frames(&mut shell, &ctx, world, 2).listed().is_empty());
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits() }),
    )
    .expect("reopen");
    let out = frames(&mut shell, &ctx, world, 2);
    assert_eq!(placed(&builder_of(&out, lamp)), CHILD_AT, "reopened where it was");
    // Moving it into the editor window and out again keeps the place too.
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "os_window": false }),
    )
    .expect("inside");
    assert!(frames(&mut shell, &ctx, world, 2).listed().is_empty());
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "os_window": true }),
    )
    .expect("out");
    let out = frames(&mut shell, &ctx, world, 2);
    assert_eq!(
        placed(&builder_of(&out, lamp)),
        CHILD_AT,
        "out again where it was"
    );
    assert!(
        world
            .resource::<regia_editor::command::UndoStack>()
            .history()
            .is_empty(),
        "view state: nothing on the undo stack"
    );
    cleanup(&config, &root);
}

#[test]
fn pinned_os_windows_stay_on_a_monitor_when_one_is_unplugged() {
    let (mut app, mut shell, ctx, config, root) = setup("monitors", "os");
    let world = app.world_mut();
    // The main window's monitor is 600 pixels tall, so the 520-point cascade window would hang
    // off its bottom; a second monitor to its right holds CHILD_AT. The scale is 1.
    let home = [0, 0, 1400, 600];
    world.insert_resource(OsWindowSupport {
        monitors: vec![home, [1400, 0, 1920, 1080]],
    });
    let lamp = world.spawn((Name::new("Lamp"), Transform::default())).id();
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits() }),
    )
    .expect("open");
    let out = frames(&mut shell, &ctx, world, 3);
    assert_eq!(
        placed(&builder_of(&out, lamp)),
        [196.0, 80.0, 360.0, 520.0],
        "a new window opens wholly inside the main window's monitor"
    );
    // The runner reports the window on the second monitor: it stays where the user put it.
    let out = frames(&mut shell, &ctx, world, 2);
    assert_eq!(
        builder_of(&out, lamp).position,
        Some(egui::pos2(196.0, 80.0)),
        "an open window on a monitor is not moved"
    );
    // Unplugging the second monitor brings the open window back onto the main window's monitor.
    world.insert_resource(OsWindowSupport { monitors: vec![home] });
    let out = frames(&mut shell, &ctx, world, 2);
    assert_eq!(
        placed(&builder_of(&out, lamp)),
        [920.0, 120.0, 480.0, 360.0],
        "the window comes back onto the remaining monitor, at its size"
    );
    // A closed window remembered on the lost monitor reopens on the remaining one.
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "close": true }),
    )
    .expect("close");
    frames(&mut shell, &ctx, world, 2);
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits() }),
    )
    .expect("reopen");
    let out = frames(&mut shell, &ctx, world, 2);
    assert_eq!(
        placed(&builder_of(&out, lamp)),
        [920.0, 120.0, 480.0, 360.0],
        "reopened on a monitor that exists"
    );
    cleanup(&config, &root);
}

#[test]
fn the_agent_places_a_pinned_os_window_by_rect() {
    let (mut app, mut shell, ctx, config, root) = setup("rect", "os");
    let world = app.world_mut();
    let lamp = world.spawn((Name::new("Lamp"), Transform::default())).id();
    let reply = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "rect": [10, 20, 400, 300] }),
    )
    .expect("open at a rect");
    assert_eq!(
        reply["rect"],
        json!({ "x": 10.0, "y": 20.0, "width": 400.0, "height": 300.0 }),
        "{reply}"
    );
    let out = frames(&mut shell, &ctx, world, 1);
    assert_eq!(placed(&builder_of(&out, lamp)), [110.0, 70.0, 400.0, 300.0]);
    // An open window moves to a new rect (the runner follows the changed builder).
    call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "rect": [50, 60, 500, 320] }),
    )
    .expect("move");
    let out = frames(&mut shell, &ctx, world, 3);
    assert_eq!(placed(&builder_of(&out, lamp)), [150.0, 110.0, 500.0, 320.0]);
    // A size too small to grab is raised.
    let reply = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits(), "rect": [0, 0, 10, 10] }),
    )
    .expect("tiny");
    assert_eq!(reply["rect"]["width"], 160.0, "{reply}");
    assert_eq!(reply["rect"]["height"], 120.0, "{reply}");
    for bad in [
        json!([1, 2, 3]),
        json!([0, 0, -5, 10]),
        json!("here"),
        json!([0, 0, "a", 1]),
    ] {
        let err = call(
            world,
            "editor.inspector_open_pinned",
            json!({ "entity": lamp.to_bits(), "rect": bad }),
        )
        .expect_err("a bad rect");
        assert_eq!(err, "bad_rect", "{bad}");
    }
    cleanup(&config, &root);
}

#[test]
fn the_palette_moves_every_pinned_inspector_into_the_editor_window() {
    let (mut app, mut shell, ctx, config, root) = setup("palette", "os");
    let world = app.world_mut();
    let lamp = world.spawn((Name::new("Lamp"), Transform::default())).id();
    let rock = world.spawn((Name::new("Rock"), Transform::default())).id();
    for entity in [lamp, rock] {
        call(
            world,
            "editor.inspector_open_pinned",
            json!({ "entity": entity.to_bits() }),
        )
        .expect("open");
    }
    assert_eq!(frames(&mut shell, &ctx, world, 2).listed().len(), 2);
    let command = regia_editor::command_palette::COMMANDS
        .iter()
        .find(|c| c.id == "view.pinned_inspectors_into_editor")
        .expect("the palette lists the command");
    assert_eq!(command.category, "View");
    let line = regia_editor::command_palette::run(world, "view.pinned_inspectors_into_editor")
        .expect("the command runs");
    assert!(line.ends_with(": 2"), "{line}");
    let out = frames(&mut shell, &ctx, world, 2);
    assert!(out.listed().is_empty(), "no OS window left: {:?}", out.listed());
    for name in ["Lamp", "Rock"] {
        assert!(
            has_text(&out.root.shapes, &format!("Inspector: {name}")),
            "{name} is inside the editor window"
        );
    }
    let reply = call(
        world,
        "editor.inspector_open_pinned",
        json!({ "entity": lamp.to_bits() }),
    )
    .expect("status");
    assert_eq!(reply["os_window"], false, "{reply}");
    assert_eq!(
        reply["windows"],
        json!(bits(&[lamp, rock])),
        "both stay open: {reply}"
    );
    cleanup(&config, &root);
}
