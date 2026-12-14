// SPDX-License-Identifier: MPL-2.0
//! The engine's example extension (`extensions/hello_panel`, ADR-9850 (5)) in a headless editor:
//! discovered under `<engine>/extensions/`, built, and driven through the `editor.extension_*`
//! agent methods (the same functions the menu, toolbar and panel tab call); then overridden by a
//! project copy with the same id (ADR-9850 (a)). No window, no GPU, fixed app steps.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../extensions/hello_panel/src/hello.rs"]
mod hello;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_agent::extension::AgentExtension;
use regia_agent::protocol::RpcError;
use regia_app::prelude::*;
use regia_editor::extension::EditorExtensionPlugin;
use regia_framework::extension::discover::{EXTENSION_OVERRIDDEN, MANIFEST_FILE};
use regia_framework::extension::{ExtensionRegistry, ExtensionState};
use serde_json::{Value, json};

/// The engine checkout (`crates/regia_editor` → workspace root).
fn engine_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, text).expect("write");
}

struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A project that enables and grants the example; with `copy`, it also holds its own copy of the
/// extension's manifest under another display name and version.
fn project(tag: &str, copy: bool) -> Project {
    let dir = regia_test_utils::unique_temp_dir(tag);
    write(
        &dir.join("Regia.toml"),
        "[project]\nname = \"ext\"\n\n[extensions]\nenabled = [\"hello_panel\"]\n\n[extensions.grants]\nhello_panel = [\"editor_panel\"]\n",
    );
    write(&dir.join("assets/data/table.ron"), "(\n    rows: [],\n)\n");
    if copy {
        let engine = std::fs::read_to_string(engine_dir().join("extensions/hello_panel").join(MANIFEST_FILE))
            .expect("engine manifest");
        let text = engine
            .replace("Hello panel (engine example)", "Hello panel (project copy)")
            .replace("version = \"0.1.0\"", "version = \"0.2.0\"");
        assert_ne!(text, engine, "the copy differs");
        write(&dir.join("extensions/hello_panel").join(MANIFEST_FILE), &text);
    }
    Project(dir)
}

/// A headless editor on `project`: the extension host with the engine directory, the example
/// linked in, and the editor's agent methods.
fn editor(project: &Project) -> App {
    editor_linked(project, Arc::new(hello::HelloPanel))
}

fn editor_linked(project: &Project, linked: Arc<dyn regia_framework::extension::RegiaExtension>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(EditorExtensionPlugin {
        project: Some(project.0.clone()),
        target_dir: Some(project.0.join("no-target")),
        engine_dir: Some(engine_dir()),
        linked: vec![linked],
    });
    let world = app.world_mut();
    world.init_resource::<regia_editor::anim::AnimEditor>();
    world.init_resource::<regia_editor::command::UndoStack>();
    regia_editor::agent_ext::install(world);
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(project.0.clone()),
    });
    app.update();
    app
}

fn call(app: &mut App, method: &str, params: Value) -> Result<Value, RpcError> {
    let extension = app.world().resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(app.world_mut(), &params)
}

fn code(result: Result<Value, RpcError>) -> String {
    match result {
        Ok(value) => panic!("expected an error, got {value}"),
        Err(error) => error.data.as_ref().expect("data")["code"]
            .as_str()
            .expect("code")
            .to_owned(),
    }
}

fn panel_text(app: &mut App) -> Vec<String> {
    let answer = call(
        app,
        "editor.extension_panel",
        json!({ "id": "hello_panel.greeting" }),
    )
    .expect("panel");
    assert_eq!(answer["owner"], "hello_panel");
    assert_eq!(answer["dock"], "bottom");
    answer["text"]
        .as_array()
        .expect("text")
        .iter()
        .map(|t| t.as_str().expect("string").to_owned())
        .collect()
}

#[test]
fn the_engine_example_loads_in_a_headless_editor_with_a_panel_an_action_and_a_tool() {
    let p = project("ext-example-engine", false);
    let mut app = editor(&p);
    {
        let registry = app.world().resource::<ExtensionRegistry>();
        assert_eq!(registry.state(hello::ID), Some(ExtensionState::Active));
        let found = registry.discovered(hello::ID).expect("discovered");
        assert!(
            Path::new(&found.path).starts_with(engine_dir().join("extensions")),
            "loaded from the engine: {}",
            found.path
        );
        assert!(
            registry.codes_for(hello::ID).is_empty(),
            "{:?}",
            registry.codes_for(hello::ID)
        );
    }

    let ui = call(&mut app, "editor.extension_ui", json!({})).expect("ui");
    assert_eq!(
        ui["panels"],
        json!([
            { "id": "hello_panel.graph", "title": "Hello graph", "dock": "center", "owner": "hello_panel" },
            { "id": "hello_panel.greeting", "title": "Hello", "dock": "bottom", "owner": "hello_panel" },
        ])
    );
    assert_eq!(
        ui["actions"],
        json!([{
            "id": "hello_panel.say_hello",
            "title": "Say hello",
            "menu": "Hello",
            "toolbar": true,
            "owner": "hello_panel",
            "category": "Hello",
            "shortcut": "",
            "default_shortcut": "",
            "places": [],
            "visible": true,
            "enabled": true,
            "visible_when": null,
            "enabled_when": null,
        }])
    );
    assert_eq!(
        ui["asset_tools"],
        json!([{ "id": "hello_panel.line_count", "title": "Count lines", "suffixes": [".ron"], "owner": "hello_panel" }])
    );

    let text = panel_text(&mut app);
    assert!(
        text.iter()
            .any(|t| t == "Hello from Hello panel (engine example)"),
        "{text:?}"
    );
    assert!(text.iter().any(|t| t == "Said hello 0 times"), "{text:?}");

    let ran = call(
        &mut app,
        "editor.extension_action",
        json!({ "id": "hello_panel.say_hello" }),
    )
    .expect("action");
    assert_eq!(ran["message"], "Hello #1 from Hello panel (engine example)");
    assert_eq!(ran["owner"], "hello_panel");
    // The command palette (and `editor.command { run }`) reaches extension actions by id.
    assert_eq!(
        regia_editor::command_palette::run(app.world_mut(), "hello_panel.say_hello").as_deref(),
        Some("Hello #2 from Hello panel (engine example)")
    );
    assert_eq!(app.world().resource::<hello::HelloCount>().0, 2);
    assert!(panel_text(&mut app).iter().any(|t| t == "Said hello 2 times"));

    let tool = call(
        &mut app,
        "editor.extension_asset_tool",
        json!({ "id": "hello_panel.line_count", "path": "assets/data/table.ron" }),
    )
    .expect("tool");
    assert_eq!(tool["result"], json!({ "lines": 3 }));
    assert_eq!(
        code(call(
            &mut app,
            "editor.extension_asset_tool",
            json!({ "id": "hello_panel.line_count", "path": "Regia.toml" })
        )),
        "asset_tool_wrong_type"
    );
    assert_eq!(
        code(call(
            &mut app,
            "editor.extension_asset_tool",
            json!({ "id": "hello_panel.line_count", "path": "../outside.ron" })
        )),
        "bad_path"
    );
    assert_eq!(
        code(call(
            &mut app,
            "editor.extension_asset_tool",
            json!({ "id": "hello_panel.nope", "path": "assets/data/table.ron" })
        )),
        "asset_tool_not_found"
    );
    assert_eq!(
        code(call(
            &mut app,
            "editor.extension_action",
            json!({ "id": "hello_panel.nope" })
        )),
        "extension_action_not_found"
    );
    assert_eq!(
        code(call(
            &mut app,
            "editor.extension_panel",
            json!({ "id": "hello_panel.nope" })
        )),
        "extension_panel_not_found"
    );

    // `plugin.info` lists the three editor registrations by kind.
    let info = app
        .world()
        .resource::<ExtensionRegistry>()
        .info_json(hello::ID)
        .expect("info");
    assert_eq!(
        info["registrations"]["editor_panel"],
        json!(["hello_panel.graph", "hello_panel.greeting"])
    );
    assert_eq!(
        info["registrations"]["editor_action"],
        json!(["hello_panel.say_hello"])
    );
    assert_eq!(
        info["registrations"]["asset_tool"],
        json!(["hello_panel.line_count"])
    );
}

#[test]
fn a_project_copy_overrides_the_engine_example() {
    let p = project("ext-example-override", true);
    let mut app = editor(&p);
    {
        let registry = app.world().resource::<ExtensionRegistry>();
        assert_eq!(registry.state(hello::ID), Some(ExtensionState::Active));
        let found = registry.discovered(hello::ID).expect("discovered");
        assert!(
            Path::new(&found.path).starts_with(&p.0),
            "the project copy wins: {}",
            found.path
        );
        assert_eq!(found.manifest.version.to_string(), "0.2.0");
        assert_eq!(registry.codes_for(hello::ID), [EXTENSION_OVERRIDDEN]);
        let listed = registry.list_json(None);
        let rows = listed["extensions"].as_array().expect("rows");
        assert_eq!(
            rows.iter().filter(|row| row["id"] == hello::ID).count(),
            1,
            "one hello_panel: {listed}"
        );
    }
    let text = panel_text(&mut app);
    assert!(
        text.iter().any(|t| t == "Hello from Hello panel (project copy)"),
        "{text:?}"
    );
    let ran = call(
        &mut app,
        "editor.extension_action",
        json!({ "id": "hello_panel.say_hello" }),
    )
    .expect("action");
    assert_eq!(ran["message"], "Hello #1 from Hello panel (project copy)");
}

/// KI-ED-116 (ADR-10216): the Content Browser's asset menu lists an asset tool for the files it
/// takes and a real click on its entry runs it; a file the tool does not take shows no entry.
#[test]
fn clicking_an_asset_tool_in_the_asset_menu_runs_it() {
    let p = project("ext-example-asset-menu", false);
    let mut app = editor(&p);
    let ctx = egui::Context::default();
    let mut time = 0.0;
    let mut frame = |app: &mut App,
                     path: &str,
                     events: Vec<egui::Event>|
     -> (Vec<(String, egui::Rect)>, Option<String>) {
        time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 400.0),
            )),
            events,
            time: Some(time),
            ..Default::default()
        };
        let mut status = None;
        let mut output = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                if let Some(line) = regia_editor::extension::actions::asset_menu(ui, app.world_mut(), path) {
                    status = Some(line);
                }
            });
        });
        output.textures_delta.clear();
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    egui::Rect::from_min_size(text.pos, text.galley.size()),
                )),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        (texts, status)
    };
    // A file the tool does not take shows no entry.
    frame(&mut app, "assets/a.png", vec![]);
    let (texts, _) = frame(&mut app, "assets/a.png", vec![]);
    assert!(texts.iter().all(|(t, _)| t != "Count lines"), "{texts:?}");
    // The `.ron` asset shows it; hover, press and release click it.
    frame(&mut app, "assets/data/table.ron", vec![]);
    let (texts, _) = frame(&mut app, "assets/data/table.ron", vec![]);
    let at = texts
        .iter()
        .find(|(t, _)| t == "Count lines")
        .map(|(_, rect)| rect.center())
        .unwrap_or_else(|| panic!("the asset menu lists the tool: {texts:?}"));
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    frame(
        &mut app,
        "assets/data/table.ron",
        vec![egui::Event::PointerMoved(at)],
    );
    frame(&mut app, "assets/data/table.ron", vec![button(true)]);
    let (_, status) = frame(&mut app, "assets/data/table.ron", vec![button(false)]);
    let status = status.expect("the click ran the tool");
    assert!(status.starts_with("hello_panel.line_count: "), "{status}");
    assert!(
        status.contains('3'),
        "the tool counted the file's three lines: {status}"
    );
}

/// The text runs `output` painted, with their rects.
fn painted_texts(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
    fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::Shape::Text(text) => out.push((
                text.galley.text().to_owned(),
                egui::Rect::from_min_size(text.pos, text.galley.size()),
            )),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for clipped in &output.shapes {
        walk(&clipped.shape, &mut texts);
    }
    texts
}

/// A primary-button press or release at `at`.
fn primary(at: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

/// EXT-05 (P-349): the extension toolbar draws the example's button and a real click on it runs
/// its action, as `editor.extension_action` does.
#[test]
fn clicking_the_extension_toolbar_button_runs_its_action() {
    let p = project("ext-example-toolbar", false);
    let mut app = editor(&p);
    let ctx = egui::Context::default();
    let mut time = 0.0;
    let mut frame =
        |app: &mut App, events: Vec<egui::Event>| -> (Vec<(String, egui::Rect)>, Option<String>) {
            time += 0.05;
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 200.0),
                )),
                events,
                time: Some(time),
                ..Default::default()
            };
            let mut status = None;
            let mut output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        status = regia_editor::extension::actions::toolbar(ui, app.world_mut());
                    });
                });
            });
            output.textures_delta.clear();
            (painted_texts(&output), status)
        };
    frame(&mut app, vec![]);
    let (texts, status) = frame(&mut app, vec![]);
    assert_eq!(status, None, "drawing alone runs nothing");
    assert!(
        app.world()
            .get_resource::<hello::HelloCount>()
            .is_none_or(|count| count.0 == 0),
        "not run yet"
    );
    let at = texts
        .iter()
        .find(|(t, _)| t == "Say hello")
        .map(|(_, rect)| rect.center())
        .unwrap_or_else(|| panic!("the toolbar shows the button: {texts:?}"));
    frame(&mut app, vec![egui::Event::PointerMoved(at)]);
    frame(&mut app, vec![primary(at, true)]);
    let (_, status) = frame(&mut app, vec![primary(at, false)]);
    assert_eq!(
        status.as_deref(),
        Some("Hello #1 from Hello panel (engine example)"),
        "the click ran the action"
    );
    assert_eq!(app.world().resource::<hello::HelloCount>().0, 1);
    // A frame without a click runs nothing more.
    let (_, status) = frame(&mut app, vec![]);
    assert_eq!(status, None);
    assert_eq!(app.world().resource::<hello::HelloCount>().0, 1);
}

/// An asset set with one file name holding a space.
const SPACED_SET: &str = r##"#![enable(implicit_some)]
(
    format_version: 2,
    assets: [
        (path: "scenes/main.scene", kind: scene, references: ["textures/my rock.png", "textures/rock.png"], cooked_bytes: 10),
        (path: "textures/my rock.png", kind: texture, cooked_bytes: 100),
        (path: "textures/rock.png", kind: texture, cooked_bytes: 100),
    ],
)"##;

const SPACES: &str = "hello_panel.file_name_spaces";
const SPACES_SWITCH: &str = "hello_panel.validate_file_name_spaces";

/// The Problems rows of the example validator after a run over [`SPACED_SET`].
fn spaces_rows(app: &mut App) -> Vec<Value> {
    let out = call(
        app,
        "editor.problems_panel",
        json!({ "run": true, "set": SPACED_SET }),
    )
    .expect("problems run");
    out["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .filter(|row| row["validator"] == SPACES)
        .cloned()
        .collect()
}

/// The validator names `editor.asset_validate { list }` reports.
fn listed_validators(app: &mut App) -> Vec<String> {
    let out = call(app, "editor.asset_validate", json!({ "list": true })).expect("list");
    out["validators"]
        .as_array()
        .expect("validators")
        .iter()
        .map(|row| row["name"].as_str().expect("name").to_owned())
        .collect()
}

/// The bounds of the Project Settings checkbox whose accessible name contains `name`.
fn checkbox_at(output: &egui::FullOutput, name: &str) -> Option<egui::Pos2> {
    let update = output.platform_output.accesskit_update.as_ref()?;
    update.nodes.iter().find_map(|(_, node)| {
        let named = node.label().is_some_and(|label| label.contains(name));
        (node.role() == egui::accesskit::Role::CheckBox && named)
            .then(|| node.bounds())
            .flatten()
            .map(|b| egui::pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32))
    })
}

/// EXT-03: the example's asset validator reports in Problems (and is listed with the built-ins);
/// clicking its switch off in Project Settings leaves it out of the next run, and
/// `editor.extension_validators` switches it back on.
#[test]
fn the_example_validator_reports_in_problems_until_project_settings_switch_it_off() {
    let p = project("ext-example-validator", false);
    let mut app = editor(&p);

    let rows = spaces_rows(&mut app);
    assert_eq!(rows.len(), 1, "one spaced name: {rows:?}");
    assert_eq!(rows[0]["asset"], "textures/my rock.png");
    assert_eq!(rows[0]["severity"], "warning");
    assert_eq!(rows[0]["code"], "file_name_space");
    assert!(listed_validators(&mut app).iter().any(|name| name == SPACES));
    assert!(
        listed_validators(&mut app)
            .iter()
            .any(|name| name == "missing_references"),
        "the built-ins still run"
    );

    let listed = call(&mut app, "editor.extension_validators", json!({})).expect("validators");
    assert_eq!(
        listed,
        json!({ "validators": [{
            "id": SPACES,
            "description": "Warns about asset file names with a space.",
            "owner": "hello_panel",
            "extension": "Hello panel (engine example)",
            "switch": SPACES_SWITCH,
            "enabled": true,
        }] })
    );
    let info = app
        .world()
        .resource::<ExtensionRegistry>()
        .info_json(hello::ID)
        .expect("info");
    assert_eq!(info["registrations"]["asset_validator"], json!([SPACES]));

    // Project Settings: the switch is a named checkbox under the extension's name; a real click
    // turns it off and writes Regia.toml.
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut time = 0.0;
    let mut frame = |app: &mut App, events: Vec<egui::Event>| -> egui::FullOutput {
        time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 400.0),
            )),
            events,
            time: Some(time),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                regia_editor::extension::settings::settings_section(
                    ui,
                    app.world_mut(),
                    regia_editor::extension::settings::SettingScope::Project,
                    "",
                );
            });
        });
        output.textures_delta.clear();
        output
    };
    frame(&mut app, vec![]);
    let output = frame(&mut app, vec![]);
    let texts: Vec<String> = painted_texts(&output).into_iter().map(|(t, _)| t).collect();
    assert!(
        texts.iter().any(|t| t == "Hello panel (engine example)"),
        "grouped under the extension: {texts:?}"
    );
    let at = checkbox_at(&output, "file_name_spaces")
        .unwrap_or_else(|| panic!("Project Settings shows the switch: {texts:?}"));
    frame(&mut app, vec![egui::Event::PointerMoved(at)]);
    frame(&mut app, vec![primary(at, true)]);
    frame(&mut app, vec![primary(at, false)]);
    assert_eq!(
        regia_editor::extension::settings::get(app.world(), SPACES_SWITCH),
        Some(regia_editor::editor_prefs::PrefValue::Bool(false)),
        "the click switched it off"
    );
    let manifest = std::fs::read_to_string(p.0.join("Regia.toml")).expect("Regia.toml");
    assert!(
        manifest.contains("validate_file_name_spaces = false"),
        "{manifest}"
    );

    assert!(spaces_rows(&mut app).is_empty(), "switched off, it does not run");
    assert!(!listed_validators(&mut app).iter().any(|name| name == SPACES));
    let row = call(&mut app, "editor.extension_validators", json!({ "id": SPACES })).expect("row");
    assert_eq!(row["enabled"], false);

    // The agent method switches it back on.
    let row = call(
        &mut app,
        "editor.extension_validators",
        json!({ "id": SPACES, "enabled": true }),
    )
    .expect("switch on");
    assert_eq!(row["enabled"], true);
    assert_eq!(spaces_rows(&mut app).len(), 1, "on again, it reports again");

    assert_eq!(
        code(call(
            &mut app,
            "editor.extension_validators",
            json!({ "id": "hello_panel.nope" })
        )),
        "extension_validator_not_found"
    );
    assert!(
        call(
            &mut app,
            "editor.extension_validators",
            json!({ "enabled": false })
        )
        .is_err(),
        "enabled needs an id"
    );
    for params in [json!({ "id": 7 }), json!({ "id": SPACES, "enabled": "false" })] {
        let error = call(&mut app, "editor.extension_validators", params).expect_err("wrong type");
        assert_eq!(error.code, regia_agent::protocol::INVALID_PARAMS);
    }
    assert_eq!(
        app.world()
            .resource::<regia_editor::command::UndoStack>()
            .undo_depth(),
        0,
        "project switches stay off the document undo stack"
    );
}

/// Save workers and staged-file checks use the same project switch as on-demand validation.
#[test]
fn the_validator_switch_controls_save_and_pre_commit_checks() {
    use regia_asset::registry::{AssetRegistry, LoadedAssetRegistry, REGISTRY_FILE_NAME, RegistryEntry};
    use regia_editor::save_validation::{finish_save_validation, note_saved};

    let p = project("ext-example-save-commit", false);
    let mut app = editor(&p);
    let asset = "assets/textures/my rock.png";
    let registry = AssetRegistry::from_entries([RegistryEntry {
        id: regia_asset::AssetId::NIL,
        path: asset.into(),
        type_path: "regia_render::texture::TextureAsset".into(),
        dependencies: Vec::new(),
        tags: Default::default(),
        size: 100,
    }]);
    let cache = p.0.join("cache");
    std::fs::create_dir_all(&cache).expect("cache directory");
    registry
        .write_to(&cache.join(REGISTRY_FILE_NAME))
        .expect("registry");
    app.world_mut().insert_resource(
        LoadedAssetRegistry::load(&cache, None)
            .expect("load registry")
            .expect("registry exists"),
    );

    for enabled in [true, false, true] {
        call(
            &mut app,
            "editor.extension_validators",
            json!({ "id": SPACES, "enabled": enabled }),
        )
        .expect("switch");
        note_saved(app.world_mut(), &p.0.join(asset));
        assert!(
            finish_save_validation(app.world_mut()),
            "the worker delivers its report"
        );
        let panels = app.world().resource::<regia_editor::asset_panels::AssetPanels>();
        let findings: Vec<_> = panels
            .problems
            .rows
            .iter()
            .filter(|row| row.validator == SPACES)
            .collect();
        assert_eq!(findings.len(), usize::from(enabled), "save: {findings:?}");
        if enabled {
            assert_eq!(findings[0].code, "file_name_space");
        }
        let check = regia_editor::vcs::agent::check_staged(app.world_mut(), &[asset.into()]);
        let warnings: Vec<_> = check
            .warnings
            .iter()
            .filter(|warning| warning.contains("has a space in its name"))
            .collect();
        assert_eq!(warnings.len(), usize::from(enabled), "pre-commit: {check:?}");
    }
}

/// A rejected validator registration preserves prior descriptor and bare claims.
#[test]
fn a_switch_name_conflict_does_not_partially_register_a_validator() {
    use regia_editor::editor_prefs::PrefValue;
    use regia_editor::extension::ToolExtensionContext;
    use regia_editor::extension::settings::{SettingDesc, SettingScope};
    use regia_editor::extension::validators::{AssetEntry, ValidationContext, Validator, Verdict};
    use regia_framework::extension::registry::RegistrationKind;
    use regia_framework::extension::{ExtensionContext, ExtensionError, RegiaExtension};

    struct Check;
    impl Validator for Check {
        fn name(&self) -> &str {
            SPACES
        }
        fn description(&self) -> &str {
            "Conflicting check"
        }
        fn validate(&self, _: &ValidationContext<'_>, _: &AssetEntry) -> Verdict {
            Verdict::pass()
        }
    }
    struct Collision(bool);
    impl RegiaExtension for Collision {
        fn id(&self) -> &str {
            hello::ID
        }
        fn build(&self, cx: &mut ExtensionContext<'_>) -> Result<(), ExtensionError> {
            let mut editor = ToolExtensionContext::new(cx)?;
            if self.0 {
                editor.claim(RegistrationKind::EditorSetting, SPACES_SWITCH)?;
            } else {
                editor.register_setting(SettingDesc {
                    key: SPACES_SWITCH.into(),
                    title: "Existing switch".into(),
                    description: "Already registered".into(),
                    scope: SettingScope::Project,
                    default: PrefValue::Bool(false),
                    min: None,
                    max: None,
                    choices: Vec::new(),
                })?;
            }
            let error = editor
                .register_asset_validator(Box::new(Check))
                .expect_err("switch conflict");
            assert_eq!(error.code(), "registration_conflict");
            Ok(())
        }
    }
    for raw_claim in [false, true] {
        let p = project("ext-example-switch-conflict", false);
        let mut app = editor_linked(&p, Arc::new(Collision(raw_claim)));
        let registry = app.world().resource::<ExtensionRegistry>();
        assert_eq!(registry.state(hello::ID), Some(ExtensionState::Active));
        assert_eq!(
            registry.owner_of(RegistrationKind::EditorSetting, SPACES_SWITCH),
            Some(hello::ID)
        );
        assert_eq!(registry.owner_of(RegistrationKind::AssetValidator, SPACES), None);
        assert_eq!(
            call(&mut app, "editor.extension_validators", json!({})).expect("validators")["validators"],
            json!([]),
            "a failed registration leaves no validator behind"
        );
        let expected = (!raw_claim).then_some(PrefValue::Bool(false));
        assert_eq!(
            regia_editor::extension::settings::get(app.world(), SPACES_SWITCH),
            expected
        );
    }
}

/// Reload rollback restores validator visibility and preserves its project switch.
#[test]
fn validator_visibility_and_switch_survive_reload_rollback() {
    use regia_editor::extension::EditorExtensions;

    let p = project("ext-example-validator-rollback", false);
    let mut app = editor(&p);
    assert!(listed_validators(&mut app).iter().any(|id| id == SPACES));
    call(
        &mut app,
        "editor.extension_validators",
        json!({ "id": SPACES, "enabled": false }),
    )
    .expect("switch off");

    let registrations = app
        .world_mut()
        .resource_mut::<ExtensionRegistry>()
        .take_registrations(hello::ID);
    assert_eq!(
        call(&mut app, "editor.extension_validators", json!({})).expect("hidden")["validators"],
        json!([]),
        "stale editor descriptors do not keep a released validator live"
    );
    assert_eq!(
        code(call(
            &mut app,
            "editor.extension_validators",
            json!({ "id": SPACES }),
        )),
        "extension_validator_not_found"
    );
    app.world_mut()
        .resource_mut::<ExtensionRegistry>()
        .restore_registrations(registrations);

    let snapshot = app
        .world_mut()
        .resource_mut::<EditorExtensions>()
        .take_owner(hello::ID);
    assert_eq!(
        call(&mut app, "editor.extension_validators", json!({})).expect("hidden")["validators"],
        json!([]),
        "registry claims alone do not keep a removed descriptor live"
    );
    app.world_mut()
        .resource_mut::<EditorExtensions>()
        .restore(hello::ID, snapshot);

    let restored =
        call(&mut app, "editor.extension_validators", json!({ "id": SPACES })).expect("restored validator");
    assert_eq!(restored["enabled"], false);
    assert_eq!(restored["switch"], SPACES_SWITCH);
    assert!(listed_validators(&mut app).iter().all(|id| id != SPACES));
    call(
        &mut app,
        "editor.extension_validators",
        json!({ "id": SPACES, "enabled": true }),
    )
    .expect("switch restored validator on");
    assert!(listed_validators(&mut app).iter().any(|id| id == SPACES));
}

/// LOG-05: the example extension builds a graph editor on the editor's graph toolkit: its panel
/// draws the canvas with the result, a frame and the frame count; the fuzzy menu adds nodes, a
/// frame fits around nodes and a frame's header drag carries the nodes inside it.
#[test]
fn log_05_the_example_extension_builds_a_graph_editor_on_graph_kit() {
    use regia_editor::graph_kit::overlay::LayoutEvent;

    let p = project("ext-example-graph", false);
    let mut app = editor(&p);
    let answer = call(
        &mut app,
        "editor.extension_panel",
        json!({ "id": "hello_panel.graph" }),
    )
    .expect("graph panel");
    assert_eq!(answer["owner"], "hello_panel");
    assert_eq!(answer["dock"], "center");
    let text: Vec<&str> = answer["text"]
        .as_array()
        .expect("text")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for wanted in ["Result: 5", "Frames: 1", "Frame all"] {
        assert!(text.contains(&wanted), "{wanted} in {text:?}");
    }

    {
        let mut graph = app.world_mut().resource_mut::<hello::HelloGraph>();
        assert_eq!(graph.result(), Some(5.0));
        assert_eq!(hello::NODE_KINDS.len(), 3);
        assert_eq!(hello::menu_hits("mlt"), ["Multiply"]);
        assert_eq!(hello::HelloNode::of_kind("Nope"), None);
        // The fuzzy menu adds the best hit; nothing is added for a query nothing matches.
        let multiply = graph.add_by_search("mul", egui::pos2(700.0, 0.0)).expect("added");
        assert_eq!(graph.snarl.get_node(multiply), Some(&hello::HelloNode::Multiply));
        assert_eq!(graph.add_by_search("zzz", egui::pos2(0.0, 0.0)), None);
        // An unwired input leaves no value.
        assert_eq!(graph.value(multiply), None);

        // A frame fits around the node with the toolkit's padding and header room.
        let frame = graph.frame_nodes(&[multiply], "Mul").expect("frame");
        let fitted = graph.layout.frame(frame).expect("fitted").clone();
        assert!(
            fitted.min[0] < 700.0 && fitted.max[0] >= 700.0 + hello::NODE_SIZE[0],
            "{fitted:?}"
        );
        assert_eq!(graph.layout.frames().len(), 2);

        // A header drag carries the nodes inside the frame and leaves the others.
        let before: Vec<_> = graph
            .snarl
            .nodes_pos_ids()
            .map(|(id, pos, _)| (id, pos))
            .collect();
        graph.apply_layout_events(&[
            LayoutEvent::FrameGrabbed(frame),
            LayoutEvent::FrameMoved {
                frame,
                travel: egui::vec2(30.0, -10.0),
            },
        ]);
        for (id, pos) in before {
            let now = graph.snarl.get_node_info(id).expect("node").pos;
            if id == multiply {
                assert_eq!(now, pos + egui::vec2(30.0, -10.0));
            } else {
                assert_eq!(now, pos, "{id:?} stays");
            }
        }
    }
    let text = call(
        &mut app,
        "editor.extension_panel",
        json!({ "id": "hello_panel.graph" }),
    )
    .expect("graph panel");
    assert!(
        text["text"]
            .as_array()
            .expect("text")
            .iter()
            .any(|t| t == "Frames: 2"),
        "{text}"
    );
}
