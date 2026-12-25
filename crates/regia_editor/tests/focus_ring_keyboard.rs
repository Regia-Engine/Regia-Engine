// SPDX-License-Identifier: MPL-2.0
//! The keyboard focus ring end to end on the whole editor shell, headless: Tab through the project
//! browser and the default dock layout in every built-in look and every focus stop shows the 2 px
//! ring in the look's focus color; a pointer press or a click into a text field shows none; the
//! next Tab brings it back (`book/agents/editor-a11y.md` § Keyboard focus ring).

#![allow(clippy::unwrap_used)]

use egui::Color32;
use egui::epaint::{ClippedShape, Shape};
use regia_app::prelude::*;
use regia_editor::shell::EditorShell;
use regia_editor::theme::{self, FOCUS_RING_WIDTH, ThemeTokens};

/// How far a ring's rectangle may sit from the focused widget's interaction rectangle, points
/// (egui expands a pressed control's frame by its `expansion`).
const RING_SLACK: f32 = 3.0;

fn edit_app() -> App {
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
    app.update();
    app
}

/// A headless editor: the shell, its egui context and a frame counter for the input clock.
struct Editor {
    app: App,
    shell: EditorShell,
    ctx: egui::Context,
    frame: u32,
}

/// A minimal project directory (the shell shows the dock only with a project open).
fn project_dir(tag: &str) -> std::path::PathBuf {
    let dir = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(dir.join("assets/levels")).unwrap();
    std::fs::write(dir.join("Regia.toml"), "[project]\nname = \"T\"\n").unwrap();
    dir
}

/// Points this thread's recent-projects list at a fresh file holding two projects, so the project
/// browser lists them: Tab then also walks the search field and each row's name, path, Pin, Show
/// in file manager and Remove from list. Returns the directory that holds the list and projects.
fn seed_recent_projects(tag: &str) -> std::path::PathBuf {
    let dir = regia_test_utils::unique_temp_dir(tag);
    regia_editor::project::set_recent_file_for_tests(dir.join("config/recent_projects.txt"));
    for name in ["alpha", "beta"] {
        let root = dir.join(name);
        std::fs::create_dir_all(root.join("assets/levels")).unwrap();
        std::fs::write(root.join("Regia.toml"), format!("[project]\nname = \"{name}\"\n")).unwrap();
        regia_editor::project::remember_recent(&root);
    }
    dir
}

impl Editor {
    /// The editor showing the project browser (`project` none) or the dock of `project`.
    fn new(project: Option<std::path::PathBuf>) -> Self {
        let mut editor = Self {
            app: edit_app(),
            shell: EditorShell::new(None, project),
            ctx: egui::Context::default(),
            frame: 0,
        };
        for _ in 0..3 {
            editor.pass(Vec::new());
        }
        editor
    }

    /// One shell pass with `events`; returns the pass's shapes.
    fn pass(&mut self, events: Vec<egui::Event>) -> Vec<ClippedShape> {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 900.0),
            )),
            time: Some(f64::from(self.frame) / 60.0),
            predicted_dt: 1.0 / 60.0,
            events,
            ..Default::default()
        };
        self.frame += 1;
        let Self { app, shell, ctx, .. } = self;
        let mut output = ctx.run_ui(raw, |ui| shell.ui(ui, app.world_mut(), None));
        output.textures_delta.clear();
        output.shapes
    }

    /// The focused widget and its interaction rectangle, if any.
    fn focused(&self) -> Option<(egui::Id, egui::Rect)> {
        let id = self.ctx.memory(|m| m.focused())?;
        let rect = self.ctx.read_response(id)?.interact_rect;
        rect.is_positive().then_some((id, rect))
    }

    fn is_text_field(&self, id: egui::Id) -> bool {
        egui::text_edit::TextEditState::load(&self.ctx, id).is_some()
    }

    /// The `editor.focus_ring` agent method's result, through its registered handler.
    fn focus_ring_method(&mut self) -> serde_json::Value {
        let world = self.app.world_mut();
        let extension = world.resource::<regia_agent::extension::AgentExtension>().clone();
        let (_, handler) = extension
            .method("editor.focus_ring")
            .expect("editor.focus_ring is registered");
        handler(world, &serde_json::json!({})).unwrap()
    }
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

fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

/// The color the focus ring of `tokens` is drawn in: Signal in a look with control outlines, else
/// the pressed outline (`strong`), the pair the contrast audit measures.
fn ring_color(tokens: &ThemeTokens) -> Color32 {
    if tokens.widgets.edge.a() > 0 {
        tokens.signal
    } else {
        tokens.strong
    }
}

fn rects(shapes: &[ClippedShape]) -> Vec<egui::epaint::RectShape> {
    fn walk(shape: &Shape, out: &mut Vec<egui::epaint::RectShape>) {
        match shape {
            Shape::Rect(rect) => out.push(rect.clone()),
            Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

/// Whether `shapes` hold a 2 px stroke in `color` around `target`.
fn ring_around(shapes: &[ClippedShape], target: egui::Rect, color: Color32) -> bool {
    rects(shapes).iter().any(|r| {
        r.stroke.width >= FOCUS_RING_WIDTH - 0.01
            && r.stroke.color == color
            && (r.rect.min - target.min).abs().max_elem() <= RING_SLACK
            && (r.rect.max - target.max).abs().max_elem() <= RING_SLACK
    })
}

/// Whether `shapes` hold any 2 px stroke in `color` around a rectangle near `target`.
fn any_ring_near(shapes: &[ClippedShape], target: egui::Rect, color: Color32) -> bool {
    rects(shapes).iter().any(|r| {
        r.stroke.width >= FOCUS_RING_WIDTH - 0.01
            && r.stroke.color == color
            && r.rect.expand(RING_SLACK).intersects(target)
    })
}

/// Every built-in look (and the classic one without control outlines): Tab through the project
/// browser and through the default dock layout of an open project, and each focus stop (the
/// browser's fields and buttons; the shell's menus and toolbars, the dock's tabs and the visible
/// panels' controls) shows the 2 px ring in the look's focus color around the focused widget.
#[test]
fn keyboard_focus_shows_the_ring_on_every_focus_stop() {
    let project = project_dir("focus-ring-keyboard");
    let recents = seed_recent_projects("focus-ring-keyboard-recents");
    let looks: Vec<(&str, ThemeTokens)> = vec![
        ("piercing graphite", ThemeTokens::piercing_graphite()),
        ("amoled night", ThemeTokens::amoled_night()),
        ("paper", ThemeTokens::paper()),
        ("high contrast", ThemeTokens::high_contrast()),
        ("classic", ThemeTokens::regia_classic()),
        (
            "regia-light",
            theme::builtin_editor_theme("regia-light").unwrap().0,
        ),
    ];
    for ((name, tokens), (screen, root)) in looks.into_iter().flat_map(|look| {
        [
            (look.clone(), ("project browser", None)),
            (look, ("dock", Some(project.clone()))),
        ]
    }) {
        let color = ring_color(&tokens);
        let mut editor = Editor::new(root);
        editor.app.world_mut().insert_resource(tokens);
        // The theme change shows the pass after it is read.
        editor.pass(Vec::new());
        editor.pass(Vec::new());
        let mut stops = std::collections::HashSet::new();
        let mut missing = Vec::new();
        for _ in 0..48 {
            // egui moves focus at the end of the Tab pass; the next pass draws the focused widget.
            editor.pass(vec![key(egui::Key::Tab)]);
            let shapes = editor.pass(Vec::new());
            let Some((id, rect)) = editor.focused() else {
                continue;
            };
            stops.insert(id);
            if !ring_around(&shapes, rect, color) {
                // The published ring state and the 2 px strokes near the widget, for diagnosis.
                let state = editor
                    .app
                    .world()
                    .get_resource::<regia_editor::focus_visible::FocusRing>()
                    .copied();
                let near: Vec<_> = rects(&shapes)
                    .into_iter()
                    .filter(|r| {
                        r.stroke.width >= FOCUS_RING_WIDTH - 0.01
                            && r.rect.expand(RING_SLACK).intersects(rect)
                    })
                    .map(|r| (r.rect, r.stroke.color))
                    .collect();
                missing.push(format!(
                    "{id:?} at {rect:?}: {state:?}; 2 px strokes near: {near:?}"
                ));
            }
        }
        // The empty project browser is a toolbar, the empty-state buttons and the status bar
        // (the new-project form lives in its dialog); the dock has menus, toolbars and panels.
        let floor = if screen == "project browser" { 9 } else { 20 };
        assert!(
            stops.len() >= floor,
            "{name}, {screen}: Tab reached only {} widgets",
            stops.len()
        );
        assert!(
            missing.is_empty(),
            "{name}, {screen}: focus stops with no {color:?} ring: {missing:#?}"
        );
    }
    let _ = std::fs::remove_dir_all(&project);
    let _ = std::fs::remove_dir_all(&recents);
}

/// The ring shows only for keyboard focus: pressing a control with the pointer draws none, a
/// text field clicked into (it takes focus) draws none, and the next Tab brings the ring back.
#[test]
fn pointer_focus_shows_no_ring_and_tab_brings_it_back() {
    let mut editor = Editor::new(None);
    let color = ring_color(&ThemeTokens::piercing_graphite());
    editor
        .app
        .world_mut()
        .insert_resource(ThemeTokens::piercing_graphite());
    editor.pass(Vec::new());
    editor.pass(Vec::new());

    // Find a button and a text field by Tab (the stops differ by layout; both kinds exist in the
    // default one).
    let mut button_rect = None;
    let mut field = None;
    for _ in 0..80 {
        editor.pass(vec![key(egui::Key::Tab)]);
        editor.pass(Vec::new());
        let Some((id, rect)) = editor.focused() else {
            continue;
        };
        if editor.is_text_field(id) {
            field.get_or_insert((id, rect));
        } else {
            button_rect.get_or_insert(rect);
        }
        if button_rect.is_some() && field.is_some() {
            break;
        }
    }
    let button_rect = button_rect.expect("Tab reaches a control that is not a text field");
    let (field_id, field_rect) = field.expect("Tab reaches a text field");

    // A fresh editor so the Tab walk above leaves no keyboard state behind.
    let mut editor = Editor::new(None);
    editor
        .app
        .world_mut()
        .insert_resource(ThemeTokens::piercing_graphite());
    editor.pass(Vec::new());
    editor.pass(Vec::new());

    // Press and hold a control with the pointer: egui draws it pressed, with no focus ring.
    let at = button_rect.center();
    editor.pass(vec![egui::Event::PointerMoved(at)]);
    let held = editor.pass(vec![button(at, true)]);
    let still = editor.pass(Vec::new());
    assert!(
        !any_ring_near(&held, button_rect, color) && !any_ring_near(&still, button_rect, color),
        "a pointer press draws no focus ring"
    );
    let state = editor.focus_ring_method();
    assert_eq!(state["last_input"], "pointer", "{state}");
    assert_eq!(state["visible"], false, "{state}");
    assert!(state["ring"].is_null(), "{state}");
    // Hold past egui's click limit (0.8 s) so the release is not a click: the control is any
    // the Tab walk found, and its action (a native file dialog, say) is out of scope here.
    for _ in 0..60 {
        editor.pass(Vec::new());
    }
    editor.pass(vec![button(at, false)]);
    editor.pass(vec![key(egui::Key::Escape)]);
    editor.pass(Vec::new());

    // Click into the text field: it takes focus, with no ring.
    let at = field_rect.center();
    editor.pass(vec![egui::Event::PointerMoved(at)]);
    editor.pass(vec![button(at, true)]);
    editor.pass(vec![button(at, false)]);
    let shapes = editor.pass(Vec::new());
    assert_eq!(
        editor.focused().map(|(id, _)| id),
        Some(field_id),
        "a click focuses the text field"
    );
    assert!(
        !ring_around(&shapes, field_rect, color),
        "a text field clicked into has no focus ring"
    );

    // Tab: focus moves by keyboard and the ring shows on the new stop.
    editor.pass(vec![key(egui::Key::Tab)]);
    let shapes = editor.pass(Vec::new());
    let (_, rect) = editor.focused().expect("Tab moves focus on");
    assert!(
        ring_around(&shapes, rect, color),
        "Tab after a click shows the ring again"
    );
    // The agent method reports the same ring.
    let state = editor.focus_ring_method();
    assert_eq!(state["last_input"], "keyboard", "{state}");
    assert_eq!(state["visible"], true, "{state}");
    assert_eq!(state["ring"]["width"], FOCUS_RING_WIDTH, "{state}");
    let [r, g, b, a] = color.to_array();
    assert_eq!(
        state["ring"]["color"],
        format!("#{r:02x}{g:02x}{b:02x}{a:02x}"),
        "{state}"
    );
}
