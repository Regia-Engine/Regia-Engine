// SPDX-License-Identifier: MPL-2.0
//! The presenter in the editor (ADR-16767, `book/agents/presenter.md`): every editor agent method
//! declares where a person does the same thing, a presented call opens that menu, panel or window
//! through its own widget, and showing a call changes nothing about what it does.
//!
//! The shell tests draw the real editor shell without a window. The presenter's clock is stepped
//! by the test, one [`FRAME_S`] per frame, so nothing here waits for real time.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_channel::{Receiver, Sender};
use regia_agent::extension::AgentExtension;
use regia_agent::protocol::{Request, Response};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::a11y_bridge;
use regia_editor::agent_parity::{self, ActionPath};
use regia_editor::command::UndoStack;
use regia_editor::menus::menu_tree;
use regia_editor::selection::Selection;
use regia_editor::shell::{EditorShell, Panel};
use regia_editor::ui_routes::{self, Place, Route, ShellPresenter, WINDOWS};
use regia_presenter::{Admission, Call, Presenter, View};
use regia_scene::spawn::{SnapshotFilter, snapshot_scene};
use serde_json::{Value, json};

/// The pacing time one drawn frame takes.
const FRAME_S: f64 = 0.1;
/// More frames than any route takes at [`FRAME_S`].
const FRAMES_MAX: usize = 400;

// ---------------------------------------------------------------------------------------------
// The declared table
// ---------------------------------------------------------------------------------------------

/// The methods the editor registers on the agent extension.
fn editor_methods() -> BTreeSet<String> {
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    regia_editor::headless::install(&mut world);
    let builtin = regia_agent::builtin_extension_methods();
    world
        .resource::<AgentExtension>()
        .method_names()
        .into_iter()
        .filter(|name| !builtin.contains(name))
        .map(str::to_owned)
        .collect()
}

/// The `lua.*` methods, which the editor hosts through the Lua mods plugin and not through its own
/// installer. A route may name one; none has to be named.
fn lua_methods() -> BTreeSet<String> {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    regia_editor::lua_mods::install(&mut app);
    app.world()
        .resource::<AgentExtension>()
        .method_names()
        .into_iter()
        .filter(|name| name.starts_with("lua."))
        .map(str::to_owned)
        .collect()
}

#[test]
fn every_editor_method_declares_its_route() {
    let methods = editor_methods();
    assert!(methods.len() > 1_000, "the editor registers its methods");
    let missing: Vec<&String> = methods
        .iter()
        .filter(|method| ui_routes::route(method).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "no row in crates/regia_editor/src/ui_routes/table.rs. Declare the menu, panel or window \
         and the control that does it, or `background(\"...\")` with a one-line caption when no \
         control does: {missing:#?}"
    );
    let lua = lua_methods();
    assert!(!lua.is_empty(), "the editor hosts the Lua mods' methods");
    let stale: Vec<&str> = ui_routes::routes()
        .iter()
        .map(|(method, _)| *method)
        .filter(|method| {
            !methods.contains(*method)
                && !lua.contains(*method)
                && !regia_agent::schema::METHODS
                    .iter()
                    .any(|known| known.name == *method)
                && !regia_agent::builtin_extension_methods().contains(method)
        })
        .collect();
    assert!(
        stale.is_empty(),
        "rows for methods that no longer exist: {stale:#?}"
    );
}

#[test]
fn a_background_method_has_a_one_line_caption() {
    for (method, route) in ui_routes::routes() {
        if let Route::Background(caption) = route {
            assert!(!caption.trim().is_empty(), "{method}: no caption");
            assert!(
                !caption.contains(['\n', '/', '\\']) && caption.chars().count() <= 80,
                "{method}: {caption:?} is not one plain line"
            );
        }
    }
}

#[test]
fn every_declared_place_exists() {
    let menus: BTreeSet<&str> = menu_tree().iter().map(|item| item.menu).collect();
    let windows: BTreeSet<&str> = WINDOWS.iter().map(|(opener, _, _)| *opener).collect();
    for (method, route) in ui_routes::routes() {
        let Route::Ui { place, controls } = route else {
            continue;
        };
        match place {
            Place::Menu(title) => {
                assert!(menus.contains(title), "{method}: no menu {title}");
                for control in *controls {
                    assert!(
                        agent_parity::find(control).is_some(),
                        "{method}: {control} in a menu is not a registered action"
                    );
                }
            }
            Place::Panel(id) => assert!(Panel::from_id(id).is_some(), "{method}: no panel {id}"),
            Place::Window(opener) => assert!(windows.contains(opener), "{method}: no window {opener}"),
            Place::Shell => assert!(
                !controls.is_empty(),
                "{method}: the editor window alone says nothing; name the control"
            ),
        }
    }
}

/// Controls that do what the method does through a palette command or a sibling method: the
/// method, the control.
const EQUIVALENT: &[(&str, &str)] = &[
    ("editor.cancel_job", "status.job_cancel"),
    ("editor.camera_to_selection", "view.camera_to_selection"),
    ("editor.keyboard_box", "edit.select_keyboard_box"),
    ("editor.layout_reset", "view.layout_reset"),
    ("editor.layout_save", "view.layout_save"),
    ("editor.layout_save", "view.layout_save_default"),
    ("editor.prefab_apply_override", "prefab_overrides.apply"),
    ("editor.prefab_break_link", "prefab_menu.break_link"),
    ("editor.redo", "edit.redo"),
    ("editor.select_descendants", "edit.select_descendants"),
    ("editor.select_invert", "edit.select_invert"),
    ("editor.selection_to_camera", "view.selection_to_camera"),
    ("editor.undo", "edit.undo"),
    ("editor.undo_to", "history.jump"),
];

/// Methods with controls of their own that a row does not name, because the call's parameters
/// decide the place (a menu path, a panel id) or the call stands for a field or a list row rather
/// than for one of the buttons.
const PLACED_BY_PARAMETERS: &[&str] = &[
    "editor.focus",
    "editor.layout_apply",
    "editor.menu_invoke",
    "editor.open_asset",
    "editor.play_controls",
    "editor.prefs_set",
    "editor.problems_panel",
    "editor.project_settings_set",
    "editor.reference_graph_panel",
    "editor.select",
    "editor.set_property",
];

/// The parity registry (`agent_parity::ACTIONS`) says which method each control runs. A route may
/// only point at a control that runs the call's own method, so the presented control is the one a
/// person would use for the same thing.
#[test]
fn a_routes_control_is_the_one_that_runs_the_method() {
    let mut wrong = Vec::new();
    for (method, route) in ui_routes::routes() {
        let Route::Ui { place, controls } = route else {
            continue;
        };
        for control in *controls {
            let Some(action) = agent_parity::find(control) else {
                continue;
            };
            let runs = match action.path {
                ActionPath::Method(runs) | ActionPath::OsDialog(runs) | ActionPath::Confirm(runs) => {
                    runs == *method
                }
                ActionPath::Command(_) | ActionPath::ViewOnly => false,
            };
            let opens = matches!(place, Place::Window(opener) if opener == control);
            if !runs && !opens && !EQUIVALENT.contains(&(*method, *control)) {
                wrong.push(format!("{method} -> {control} ({:?})", action.path));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "these controls do something else than the method: {wrong:#?}"
    );
}

#[test]
fn a_method_with_controls_is_shown_on_one_of_them() {
    let mut controls_of: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for action in agent_parity::ACTIONS {
        if let ActionPath::Method(method) | ActionPath::OsDialog(method) | ActionPath::Confirm(method) =
            action.path
        {
            controls_of.entry(method).or_default().push(action.id);
        }
    }
    let mut hidden = Vec::new();
    for (method, own) in &controls_of {
        let named = match ui_routes::route(method) {
            Some(Route::Ui { place, controls }) => own
                .iter()
                .any(|id| controls.contains(id) || matches!(place, Place::Window(opener) if opener == id)),
            Some(Route::Background(_)) | None => false,
        };
        if !named && !PLACED_BY_PARAMETERS.contains(method) {
            hidden.push(format!("{method}: {own:?}"));
        }
    }
    assert!(
        hidden.is_empty(),
        "these methods have a control but are not shown on it: {hidden:#?}"
    );
}

// ---------------------------------------------------------------------------------------------
// The real shell
// ---------------------------------------------------------------------------------------------

/// The editor's shell, world and agent dispatcher, drawn without a window.
struct Editor {
    app: App,
    shell: EditorShell,
    ctx: egui::Context,
    /// The presenter's clock, in frames.
    frames: Arc<AtomicU64>,
    inbox: Sender<Inbound>,
    next_id: u64,
    root: PathBuf,
}

fn temp_project(label: &str) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir(&format!("presenter-{label}"));
    std::fs::create_dir_all(dir.join("assets/levels")).expect("assets");
    std::fs::write(
        dir.join("Regia.toml"),
        "[project]\nname = \"Show\"\nid = \"com.example.show\"\n",
    )
    .expect("manifest");
    dir
}

impl Editor {
    fn new(label: &str) -> Self {
        let root = temp_project(label);
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.clone()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        app.insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let open = regia_editor::level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        regia_editor::agent_ext::install(app.world_mut());
        app.world_mut()
            .insert_resource(regia_editor::editor_prefs::EditorConfigPaths::at(
                root.join("config"),
            ));
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        let frames = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&frames);
        ui_routes::mount(
            app.world_mut(),
            Presenter::with_clock(move || clock.load(Ordering::Relaxed) as f64 * FRAME_S),
        );
        let shell = EditorShell::new(None, Some(root.clone()));
        let mut editor = Self {
            app,
            shell,
            ctx: egui::Context::default(),
            frames,
            inbox,
            next_id: 0,
            root,
        };
        // The dock's first frames settle its sizes.
        for _ in 0..3 {
            editor.frame();
        }
        editor
    }

    /// One frame of the editor window, then one update of the dispatcher.
    fn frame(&mut self) {
        let frame = self.frames.fetch_add(1, Ordering::Relaxed);
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 1000.0),
            )),
            time: Some(frame as f64 / 60.0),
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        };
        let (shell, world) = (&mut self.shell, self.app.world_mut());
        a11y_bridge::before_frame(&self.ctx, world, &mut raw);
        let mut output = self.ctx.run_ui(raw, |ui| shell.ui(ui, world, None));
        a11y_bridge::after_frame(&self.ctx, world, &mut output.platform_output);
        shell.frame_effects(&self.ctx, world);
        output.textures_delta.clear();
        self.app.update();
    }

    fn presenter(&self) -> Presenter {
        self.app.world().resource::<ShellPresenter>().presenter().clone()
    }

    fn send(&mut self, method: &str, params: Value) -> Receiver<Response> {
        self.next_id += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(self.next_id)),
            method: method.into(),
            params,
        };
        self.inbox.send(Inbound { request, reply }).expect("inbox open");
        answer
    }

    /// Runs one call through the dispatcher; answers its result, the frames it took and the last
    /// view shown before it ran.
    fn call(&mut self, method: &str, params: &Value) -> (Value, usize, View) {
        let presenter = self.presenter();
        let answer = self.send(method, params.clone());
        let mut view = presenter.view();
        for frames in 1..=FRAMES_MAX {
            self.frame();
            if let Ok(response) = answer.try_recv() {
                if let Some(error) = response.error {
                    panic!("{method} {params}: {error:?}");
                }
                return (response.result.unwrap_or_default(), frames, view);
            }
            view = presenter.view();
        }
        panic!("{method} was never released");
    }

    /// Shows a call without running it, until the presenter releases it; answers the last view.
    fn present(&mut self, seq: u64, method: &str, params: &Value) -> View {
        let shown = ui_routes::resolve(method, params);
        let call = Call {
            seq,
            what: shown.what.unwrap_or_else(|| method.to_owned()),
            why: None,
            route: shown.route,
            keys: shown.keys,
        };
        let presenter = self.presenter();
        for _ in 0..FRAMES_MAX {
            self.frame();
            if presenter.admit(&call) == Admission::Now {
                return presenter.view();
            }
        }
        panic!("{method} was never released: {:?}", call.route);
    }

    /// The undo history without what differs in every run: an entry's number (one counter serves the
    /// whole process) becomes its place, the guid and id of a touched entity the order in which the
    /// history first names them, and the time of an entry is left out.
    fn history(&mut self) -> Value {
        fn order(seen: &mut Vec<Value>, id: &mut Value) {
            if id.is_null() {
                return;
            }
            let place = seen.iter().position(|known| known == id).unwrap_or_else(|| {
                seen.push(id.clone());
                seen.len() - 1
            });
            *id = json!(place);
        }
        let (mut history, _, _) = self.call("editor.history", &json!({}));
        let (mut guids, mut ids) = (Vec::new(), Vec::new());
        let mut last = 0;
        let entries = history["entries"].as_array_mut().expect("entries");
        for (index, entry) in entries.iter_mut().enumerate() {
            let number = entry["entry"].as_u64().expect("an entry number");
            assert!(number > last, "entries are numbered in order");
            last = number;
            entry["entry"] = json!(index);
            let time = entry.as_object_mut().expect("an entry").remove("utc_unix_ms");
            assert!(time.is_some_and(|time| time.is_u64()));
            for touched in entry["touched"].as_array_mut().expect("touched") {
                order(&mut guids, &mut touched["guid"]);
                order(&mut ids, &mut touched["entity"]);
            }
        }
        history
    }

    fn scene(&mut self) -> String {
        let filter = SnapshotFilter {
            level: None,
            resources: vec!["regia_scene::level::LevelSettings".into()],
        };
        let mut file = snapshot_scene(self.app.world_mut(), &filter).expect("snapshot");
        file.entities.sort_by(|a, b| a.name.cmp(&b.name));
        let ids: Vec<String> = file.entities.iter().map(|e| e.guid.to_string()).collect();
        // Ids are random per run: each is written as its entity's place in the name order.
        let mut text = file.to_ron_string().expect("ron");
        for (index, id) in ids.iter().enumerate() {
            text = text.replace(id, &format!("id-{index}"));
        }
        text
    }
}

/// Every menu, panel and window a route names, with one method that is done there.
fn places() -> Vec<(Place, &'static str)> {
    let mut places: Vec<(Place, &'static str)> = Vec::new();
    for (method, route) in ui_routes::routes() {
        if let Route::Ui { place, .. } = route
            && *place != Place::Shell
            && !places.iter().any(|(known, _)| known == place)
        {
            places.push((*place, method));
        }
    }
    places
}

/// For each place a route names: the presented call opens it through its menu, row or tab, and the
/// outline rests on what the shell drew there.
#[test]
fn a_presented_call_opens_the_menu_panel_or_window_a_person_would_use() {
    let mut editor = Editor::new("places");
    // The prefab overrides window opens for the selected entity only.
    let (spawned, _, _) = editor.call("editor.spawn", &json!({ "name": "Lamp" }));
    editor.call("editor.select", &json!({ "entities": [spawned["entity"]] }));
    let presenter = editor.presenter();
    presenter.start(None).expect("start");
    let mut closed_at_first = 0;
    let mut wrong = Vec::new();
    for (seq, (place, method)) in places().into_iter().enumerate() {
        let id = match place {
            Place::Menu(title) => ui_routes::menu_id(title),
            Place::Panel(panel) => ui_routes::panel_id(panel),
            Place::Window(opener) => ui_routes::window_id(opener),
            Place::Shell => continue,
        };
        editor.frame();
        if !presenter.is_drawn(&id) {
            closed_at_first += 1;
        }
        let view = editor.present(seq as u64 + 1, method, &json!({}));
        let background = view.caption.as_ref().is_none_or(|caption| caption.background);
        if !presenter.is_drawn(&id) || background || view.highlight.is_none() {
            wrong.push(format!("{method}: {id} is not on screen ({:?})", view.caption));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(
        closed_at_first > 20,
        "most places start closed, so the calls did open them ({closed_at_first})"
    );
}

/// Every control a menu route names is drawn in that menu once the presenter has opened it.
#[test]
fn a_presented_menu_call_rests_on_the_menus_own_item() {
    let mut editor = Editor::new("menus");
    // File ▸ Recent opens only when it has a level to list.
    editor
        .app
        .world_mut()
        .insert_resource(regia_editor::viewport_ops::RecentLevels {
            paths: vec![editor.root.join("assets/levels/first.level.ron")],
        });
    let presenter = editor.presenter();
    presenter.start(None).expect("start");
    // The dispatcher holds a call for the frame it arrives in, so the presenter always has a drawn
    // frame to find the first call's menu in.
    editor.frame();
    let mut wrong = Vec::new();
    for (seq, item) in menu_tree().into_iter().enumerate() {
        let shown = ui_routes::resolve("editor.menu_invoke", &json!({ "path": item.path() }));
        let last = shown.route.last().cloned().unwrap_or_default();
        let view = editor.present(
            seq as u64 + 1,
            "editor.menu_invoke",
            &json!({ "path": item.path() }),
        );
        let on_item = view.highlight.is_some_and(|target| target.widget.is_some());
        if !presenter.is_drawn(&last) && !last.starts_with("panel:")
            || !on_item && !last.starts_with("panel:")
        {
            wrong.push(format!("{}: {last}", item.path()));
        }
    }
    assert!(wrong.is_empty(), "not found in their menus: {wrong:#?}");
}

/// The edit script of the equivalence test: menus, the Inspector, the Outliner and the history.
fn edit_script() -> Vec<(&'static str, Value)> {
    vec![
        ("editor.spawn", json!({ "name": "Lamp" })),
        (
            "editor.spawn",
            json!({ "name": "Table", "translation": [2.0, 0.0, 0.0] }),
        ),
        ("editor.command", json!({ "run": "create.cuboid" })),
        ("editor.history", json!({})),
        ("editor.undo", json!({})),
        ("editor.redo", json!({})),
        ("editor.undo", json!({})),
    ]
}

/// Runs the script on a fresh editor; answers the scene, the history and the frames it took.
fn run_script(label: &str, presented: bool) -> (String, Value, usize) {
    let mut editor = Editor::new(label);
    if presented {
        let (state, _, _) = editor.call("presenter.start", &json!({}));
        assert_eq!(state["on"], json!(true));
    }
    let mut frames = 0;
    let mut entities = Vec::new();
    for (method, params) in edit_script() {
        let (result, took, _) = editor.call(method, &params);
        frames += took;
        if let Some(entity) = result.get("entity") {
            entities.push(entity.clone());
        }
    }
    for (method, params) in [
        (
            "editor.set_transform",
            json!({ "entity": entities[0], "translation": [0.0, 1.5, 0.0] }),
        ),
        ("editor.select", json!({ "entities": [entities[1]] })),
        (
            "editor.reparent",
            json!({ "entity": entities[0], "parent": entities[1] }),
        ),
        ("editor.undo", json!({})),
        ("editor.redo", json!({})),
    ] {
        frames += editor.call(method, &params).1;
    }
    let history = editor.history();
    let scene = editor.scene();
    let root = editor.root.clone();
    drop(editor);
    let _ = std::fs::remove_dir_all(root);
    (scene, history, frames)
}

#[test]
fn an_edit_script_gives_the_same_scene_and_history_with_the_presenter_on_and_off() {
    let (scene_off, history_off, frames_off) = run_script("script-off", false);
    let (scene_on, history_on, frames_on) = run_script("script-on", true);
    assert!(
        scene_off.contains("Lamp") && scene_off.contains("Table"),
        "{scene_off}"
    );
    assert_eq!(scene_on, scene_off, "the scene");
    assert_eq!(history_on, history_off, "the undo history");
    assert!(
        frames_on > 4 * frames_off,
        "the presented run was shown step by step ({frames_on} frames against {frames_off})"
    );
}

/// The call runs only after its menu was opened and the pointer rested on the item, and the
/// caption says what, never the call's values.
#[test]
fn a_dispatched_call_is_shown_on_its_control_before_it_runs() {
    let mut editor = Editor::new("dispatch");
    editor.call("presenter.start", &json!({}));
    let secret = "assets/levels/hidden_name.level.ron";
    let (_, frames, view) = editor.call(
        "editor.save_level",
        &json!({ "path": secret, "reason": "keep the edit" }),
    );
    assert!(frames > 5, "the call waited for its step ({frames} frames)");
    let caption = view.caption.expect("a caption");
    assert!(!caption.background, "{caption:?}");
    assert!(caption.what.starts_with("File: "), "{caption:?}");
    assert_eq!(caption.why.as_deref(), Some("keep the edit"));
    assert!(!caption.what.contains("hidden_name"));
    assert!(view.highlight.is_some_and(|target| target.widget.is_some()));
    assert!(editor.root.join(secret).is_file(), "the call ran");
}

/// The editor drawn by no one refuses to start presenting instead of holding calls forever.
#[test]
fn a_headless_editor_has_no_presenter() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    regia_editor::agent_ext::install(app.world_mut());
    regia_editor::headless::install(app.world_mut());
    assert!(!app.world().contains_resource::<ShellPresenter>());
    assert!(
        !app.world()
            .contains_resource::<regia_agent::presenter::AgentPresenter>()
    );
}

/// While the presenter is off the shell registers nothing and holds no call.
#[test]
fn an_idle_presenter_costs_the_shell_nothing_it_can_see() {
    let mut editor = Editor::new("idle");
    let presenter = editor.presenter();
    editor.frame();
    assert!(!presenter.is_active());
    assert!(!presenter.is_drawn("menu:File"), "nothing is collected");
    let (_, frames, _) = editor.call("editor.spawn", &json!({ "name": "Lamp" }));
    assert_eq!(frames, 1, "the call runs in the frame it arrives in");
}

/// Replaces every string that is exactly `$name` with the saved value.
fn fill(value: &Value, saved: &BTreeMap<String, Value>) -> Value {
    match value {
        Value::String(text) => match text.strip_prefix('$') {
            Some(name) => saved.get(name).expect("saved by an earlier line").clone(),
            None => value.clone(),
        },
        Value::Array(items) => items.iter().map(|item| fill(item, saved)).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(key, field)| (key.clone(), fill(field, saved)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        _ => value.clone(),
    }
}

/// The recordable demo (`tools/presenter-demo/build_a_scene.jsonl`): every line is a call that
/// succeeds, and with the presenter on every edit is shown on a control.
#[test]
fn the_demo_script_builds_its_scene_visibly() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/presenter-demo/build_a_scene.jsonl");
    let text = std::fs::read_to_string(&path).expect("the demo script");
    let mut editor = Editor::new("demo");
    let mut saved = BTreeMap::new();
    let mut hidden = Vec::new();
    for line in text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
    {
        let call: Value = serde_json::from_str(line).expect("one JSON object per line");
        let method = call["method"].as_str().expect("method").to_owned();
        let (result, _, view) = editor.call(&method, &fill(&call["params"], &saved));
        for (name, pointer) in call["save"].as_object().into_iter().flatten() {
            let value = result
                .pointer(pointer.as_str().expect("a JSON pointer"))
                .expect("the saved value");
            saved.insert(name.clone(), value.clone());
        }
        if !method.starts_with("presenter.") && view.caption.is_none_or(|caption| caption.background) {
            hidden.push(method);
        }
    }
    assert!(hidden.is_empty(), "shown as background steps: {hidden:?}");
    let scene = editor.scene();
    for name in ["Floor", "Table", "Lamp"] {
        assert!(scene.contains(name), "{name} in {scene}");
    }
}
