// SPDX-License-Identifier: MPL-2.0
//! Extension localization gather sources, the New extension form and extension setting presets
//! (ADR-13147). One linked test extension in a headless editor; no window, no GPU.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_agent::extension::AgentExtension;
use regia_agent::extension_scaffold::{ScaffoldKind, ScaffoldRequest};
use regia_agent::protocol::RpcError;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::command::UndoStack;
use regia_editor::editor_prefs::{self, EditorConfigPaths, PrefValue};
use regia_editor::extension::loc_sources::LocGatherSourceDesc;
use regia_editor::extension::new_dialog::{self, NewExtensionForm};
use regia_editor::extension::panel::{ExtensionsPanelState, extensions_panel};
use regia_editor::extension::settings::{self, SettingDesc, SettingScope};
use regia_editor::extension::viewport_tools::{ToolDrag, ViewportToolDesc};
use regia_editor::extension::{EditorExtensionPlugin, ToolExtensionContext};
use regia_editor::handles::Handle;
use regia_framework::extension::discover::MANIFEST_FILE;
use regia_framework::extension::{
    ExtensionContext, ExtensionError, ExtensionRegistry, ExtensionState, RegiaExtension,
};
use serde_json::{Value, json};

const ID: &str = "quests";

/// A quest script line is `<verb> <key>`: the second word is a localization key.
fn scan_quest(text: &str) -> Vec<(String, u32)> {
    text.lines()
        .zip(1u32..)
        .filter_map(|(line, no)| line.split_whitespace().nth(1).map(|key| (key.to_owned(), no)))
        .collect()
}

#[derive(Default)]
struct Quests;

impl RegiaExtension for Quests {
    fn id(&self) -> &str {
        ID
    }

    fn build(&self, cx: &mut ExtensionContext<'_>) -> Result<(), ExtensionError> {
        let mut editor = ToolExtensionContext::new(cx)?;
        editor.register_loc_gather_source(LocGatherSourceDesc {
            id: format!("{ID}.quest_files"),
            title: "Quest scripts".into(),
            suffixes: vec![".Quest".into()],
            scan: Arc::new(scan_quest),
        })?;
        // The settings of the extension's viewport tool.
        editor.register_setting(SettingDesc {
            key: format!("{ID}.brush_size"),
            title: "Brush size".into(),
            description: "The paint tool's radius in meters.".into(),
            scope: SettingScope::User,
            default: PrefValue::Float(1.0),
            min: Some(0.1),
            max: Some(50.0),
            choices: Vec::new(),
        })?;
        editor.register_setting(SettingDesc {
            key: format!("{ID}.falloff"),
            title: "Falloff".into(),
            description: "How the paint tool fades at its edge.".into(),
            scope: SettingScope::User,
            default: PrefValue::Text("smooth".into()),
            min: None,
            max: None,
            choices: vec!["smooth".into(), "hard".into()],
        })?;
        editor.register_setting(SettingDesc {
            key: format!("{ID}.marker_layer"),
            title: "Marker layer".into(),
            description: "The layer quest markers are painted on.".into(),
            scope: SettingScope::Project,
            default: PrefValue::Int(0),
            min: Some(0.0),
            max: Some(15.0),
            choices: Vec::new(),
        })?;
        editor.register_viewport_tool(ViewportToolDesc {
            id: format!("{ID}.paint"),
            title: "Paint markers".into(),
            icon: "•".into(),
            handles: Arc::new(|_: &World| vec![Handle::Point { pos: Vec3::ZERO }]),
            drag: Arc::new(|_: &mut World, _: &ToolDrag| None),
        })?;
        Ok(())
    }
}

struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, text).expect("write");
}

fn project(tag: &str) -> Project {
    let dir = regia_test_utils::unique_temp_dir(tag);
    write(
        &dir.join("Regia.toml"),
        "[project]\nname = \"quests\"\n\n[extensions]\nenabled = [\"quests\"]\n\n[extensions.grants]\nquests = [\"editor_panel\"]\n",
    );
    write(
        &dir.join("extensions/quests").join(MANIFEST_FILE),
        "format_version = 1\nid = \"quests\"\nname = \"Quest tools\"\nversion = \"0.1.0\"\ncapabilities = [\"editor_panel\"]\n\n[[code]]\ncrate = \"regia_ext_quests\"\naudience = [\"editor\"]\n",
    );
    Project(dir)
}

/// A headless editor on `project`, reading and writing its preferences in `config` when given.
fn editor(project: &Project, config: Option<&Path>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(EditorExtensionPlugin {
        project: Some(project.0.clone()),
        target_dir: Some(project.0.join("no-target")),
        engine_dir: None,
        linked: vec![Arc::new(Quests)],
    });
    let world = app.world_mut();
    if let Some(config) = config {
        world.insert_resource(EditorConfigPaths::at(config));
        editor_prefs::load_prefs(world);
    }
    world.init_resource::<regia_editor::anim::AnimEditor>();
    world.init_resource::<UndoStack>();
    regia_editor::agent_ext::install(world);
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(project.0.clone()),
    });
    app.update();
    assert_eq!(
        app.world().resource::<ExtensionRegistry>().state(ID),
        Some(ExtensionState::Active),
        "{}",
        app.world().resource::<ExtensionRegistry>().list_json(None)
    );
    app
}

fn call(app: &mut App, method: &str, params: Value) -> Result<Value, RpcError> {
    let extension = app.world().resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(app.world_mut(), &params)
}

fn ok(app: &mut App, method: &str, params: Value) -> Value {
    call(app, method, params).unwrap_or_else(|error| panic!("{method}: {error:?}"))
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

/// The texts one frame of `draw` paints.
fn texts(world: &mut World, mut draw: impl FnMut(&mut egui::Ui, &mut World)) -> Vec<String> {
    let context = egui::Context::default();
    let mut output = context.run_ui(egui::RawInput::default(), |ui| draw(ui, world));
    output.textures_delta.clear();
    output
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::epaint::Shape::Text(text) => Some(text.galley.text().to_string()),
            _ => None,
        })
        .collect()
}

fn list_state(app: &App, id: &str) -> String {
    let list = app.world().resource::<ExtensionRegistry>().list_json(None);
    list["extensions"]
        .as_array()
        .expect("extensions")
        .iter()
        .find(|row| row["id"] == id)
        .and_then(|row| row["state"].as_str())
        .unwrap_or("absent")
        .to_owned()
}

/// EXT-08: an extension's own file format contributes its keys to each locale's `gathered.ftl`.
#[test]
fn an_extension_format_contributes_keys_to_gathered_ftl() {
    let p = project("ext-loc-gather");
    write(
        &p.0.join("assets/quests/intro.quest"),
        "title quest-intro-title\nsay quest-intro-greeting\n",
    );
    write(
        &p.0.join("assets/localization/en/main.ftl"),
        "menu-start = Start\n",
    );
    write(&p.0.join("assets/ui/menu.ron"), "(text: Loc(\"menu-start\"))\n");
    let mut app = editor(&p, None);

    let listed = ok(&mut app, "editor.extension_loc_sources", json!({}));
    assert_eq!(listed["sources"][0]["id"], "quests.quest_files", "{listed}");
    assert_eq!(listed["sources"][0]["suffixes"], json!([".quest"]), "{listed}");
    assert_eq!(listed["sources"][0]["extension"], "Quest tools", "{listed}");

    let gathered = ok(&mut app, "editor.loc_gather", json!({}));
    assert_eq!(gathered["written"], true, "{gathered}");
    let text =
        std::fs::read_to_string(p.0.join("assets/localization/en/gathered.ftl")).expect("gathered.ftl");
    assert!(text.contains("quest-intro-title"), "{text}");
    assert!(text.contains("quest-intro-greeting"), "{text}");
    // A key the locale already has is not gathered again.
    assert!(!text.contains("menu-start"), "{text}");

    let usages = ok(
        &mut app,
        "editor.loc_usages",
        json!({ "key": "quest-intro-greeting" }),
    );
    assert!(
        usages.to_string().contains("assets/quests/intro.quest"),
        "{usages}"
    );

    // A refused suffix is an error for the extension, not a silent drop.
    let refused = regia_editor::extension::loc_sources::check_suffix(".ron");
    assert!(refused.is_err(), "{refused:?}");
}

/// EXT-09: the New extension form checks its fields, and Create makes an extension that lists as
/// available and enables without a terminal.
#[test]
fn the_new_extension_dialog_creates_a_loadable_extension() {
    let p = project("ext-new-dialog");
    let mut app = editor(&p, None);

    // The form open with a bad id and a folder outside the extension roots: each field's problem
    // shows under it, and nothing is written.
    let bad = ScaffoldRequest {
        id: "9tide".into(),
        name: String::new(),
        kind: ScaffoldKind::Content,
        folder: "assets".into(),
    };
    app.world_mut()
        .insert_resource(NewExtensionForm::opened(bad.clone()));
    let shown = texts(app.world_mut(), extensions_panel);
    assert!(shown.iter().any(|t| t.contains("lowercase letters")), "{shown:?}");
    assert!(
        shown.iter().any(|t| t.contains("extensions are found in")),
        "{shown:?}"
    );
    let problems = new_dialog::check(app.world(), &bad);
    assert_eq!(
        problems.iter().map(|p| p.code).collect::<Vec<_>>(),
        ["extension_new_bad_id", "extension_new_bad_folder"]
    );
    // The id the linked extension has is taken.
    let taken = ok(
        &mut app,
        "editor.extension_new",
        json!({ "id": "quests", "kind": "content", "check": true }),
    );
    assert_eq!(taken["ok"], false, "{taken}");
    assert_eq!(taken["problems"][0]["code"], "extension_new_taken_id", "{taken}");
    assert_eq!(taken["problems"][0]["field"], "id", "{taken}");
    assert!(!p.0.join("extensions/quests/content").exists());

    // A valid request: no problem, and Create (the function the button runs) makes it.
    let good = ScaffoldRequest {
        id: "tide_tables".into(),
        name: "Tide \"tables\"".into(),
        kind: ScaffoldKind::Content,
        folder: "extensions/tools".into(),
    };
    assert!(new_dialog::check(app.world(), &good).is_empty());
    app.world_mut().resource_mut::<NewExtensionForm>().request = good.clone();
    let shown = texts(app.world_mut(), extensions_panel);
    assert!(
        !shown.iter().any(|t| t.contains("lowercase letters")),
        "{shown:?}"
    );
    let message = new_dialog::apply_create(app.world_mut(), &good);
    assert!(message.starts_with("Created"), "{message}");
    let dir = p.0.join("extensions/tools/tide_tables");
    assert!(dir.join(MANIFEST_FILE).is_file());
    assert!(dir.join("content").is_dir());
    assert!(!app.world().resource::<NewExtensionForm>().open);
    assert_eq!(
        app.world().resource::<ExtensionsPanelState>().selected.as_deref(),
        Some("tide_tables")
    );
    let found = app
        .world()
        .resource::<ExtensionRegistry>()
        .discovered("tide_tables")
        .cloned()
        .expect("discovered");
    assert_eq!(found.manifest.name, "Tide \"tables\"");
    assert_eq!(list_state(&app, "tide_tables"), "available");

    // Loadable: the panel's Enable mounts it with no restart.
    let enabled =
        regia_agent::plugins::enable(app.world_mut(), &json!({ "id": "tide_tables" })).expect("enable");
    assert_eq!(enabled["restart_required"], false, "{enabled}");
    assert_eq!(enabled["state_after_restart"], "active", "{enabled}");
    assert_eq!(enabled["mount_errors"], json!([]), "{enabled}");
    assert_eq!(
        enabled["mounted"].as_array().map(Vec::len),
        Some(1),
        "its content root mounts live: {enabled}"
    );

    // The agent method makes a code extension the same way.
    let made = ok(
        &mut app,
        "editor.extension_new",
        json!({ "id": "wave_tool", "name": "Wave tool" }),
    );
    assert_eq!(made["state"], "available", "{made}");
    assert_eq!(made["kind"], "code", "{made}");
    assert!(p.0.join("extensions/wave_tool/Cargo.toml").is_file());
    assert!(p.0.join("extensions/wave_tool/src/lib.rs").is_file());
    assert_eq!(list_state(&app, "wave_tool"), "available");
    assert_eq!(
        code(call(
            &mut app,
            "editor.extension_new",
            json!({ "id": "wave_tool" })
        )),
        "extension_new_taken_id"
    );
    assert_eq!(
        code(call(&mut app, "editor.extension_new", json!({ "id": "regia" }))),
        "extension_new_reserved_id"
    );
}

/// EXT-10: a viewport tool's settings save as named presets (user and project) and restore after
/// a restart.
#[test]
fn a_viewport_tool_setting_preset_restores_after_a_restart() {
    let p = project("ext-presets");
    let config = regia_test_utils::unique_temp_dir("ext-presets-config");
    {
        let mut app = editor(&p, Some(&config));
        ok(
            &mut app,
            "editor.extension_settings",
            json!({ "key": "quests.brush_size", "value": 7.5 }),
        );
        ok(
            &mut app,
            "editor.extension_settings",
            json!({ "key": "quests.falloff", "value": "hard" }),
        );
        ok(
            &mut app,
            "editor.extension_settings",
            json!({ "key": "quests.marker_layer", "value": 3 }),
        );
        let saved = ok(
            &mut app,
            "editor.extension_presets",
            json!({ "extension": "quests", "save": " Fine detail " }),
        );
        assert_eq!(saved["saved"]["name"], "Fine detail", "{saved}");
        assert_eq!(saved["saved"]["values"]["brush_size"], 7.5, "{saved}");
        assert_eq!(saved["saved"]["values"]["falloff"], "hard", "{saved}");
        // A user preset keeps the user settings only.
        assert!(saved["saved"]["values"].get("marker_layer").is_none(), "{saved}");
        ok(
            &mut app,
            "editor.extension_presets",
            json!({ "extension": "quests", "scope": "project", "save": "Markers" }),
        );
        assert_eq!(
            code(call(
                &mut app,
                "editor.extension_presets",
                json!({ "extension": "quests", "save": "a.b" })
            )),
            "extension_preset_bad_name"
        );
        // Back to the defaults before the restart.
        for key in ["quests.brush_size", "quests.falloff", "quests.marker_layer"] {
            ok(
                &mut app,
                "editor.extension_settings",
                json!({ "key": key, "reset": true }),
            );
        }
        // The Presets row draws under the extension in Preferences.
        let shown = texts(app.world_mut(), |ui, world| {
            settings::settings_section(ui, world, SettingScope::User, "");
        });
        assert!(shown.iter().any(|t| t == "Presets"), "{shown:?}");
        assert!(editor_prefs::persist_prefs(app.world_mut()));
    }

    // A new editor session on the same preferences directory.
    let mut app = editor(&p, Some(&config));
    assert_eq!(
        settings::get(app.world(), "quests.brush_size"),
        Some(PrefValue::Float(1.0))
    );
    assert_eq!(
        settings::get(app.world(), "quests.marker_layer"),
        Some(PrefValue::Int(0))
    );
    let listed = ok(
        &mut app,
        "editor.extension_presets",
        json!({ "extension": "quests" }),
    );
    assert_eq!(listed["presets"][0]["name"], "Fine detail", "{listed}");
    let applied = ok(
        &mut app,
        "editor.extension_presets",
        json!({ "extension": "quests", "apply": "Fine detail" }),
    );
    assert_eq!(
        applied["applied"],
        json!(["quests.brush_size", "quests.falloff"]),
        "{applied}"
    );
    assert_eq!(applied["skipped"], json!([]), "{applied}");
    assert_eq!(
        settings::get(app.world(), "quests.brush_size"),
        Some(PrefValue::Float(7.5))
    );
    assert_eq!(
        settings::get(app.world(), "quests.falloff"),
        Some(PrefValue::Text("hard".into()))
    );
    ok(
        &mut app,
        "editor.extension_presets",
        json!({ "extension": "quests", "scope": "project", "apply": "Markers" }),
    );
    assert_eq!(
        settings::get(app.world(), "quests.marker_layer"),
        Some(PrefValue::Int(3))
    );

    // Deleting removes it for good; a missing preset is reported.
    ok(
        &mut app,
        "editor.extension_presets",
        json!({ "extension": "quests", "delete": "Fine detail" }),
    );
    assert_eq!(
        code(call(
            &mut app,
            "editor.extension_presets",
            json!({ "extension": "quests", "apply": "Fine detail" })
        )),
        "extension_preset_not_found"
    );
    // Presets are settings, not document edits: none is on the undo stack.
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), 0);
    let _ = std::fs::remove_dir_all(&config);
}
