// SPDX-License-Identifier: MPL-2.0
//! Named layouts, workspaces, maximize, the full-screen viewport, pane changes and feature profiles
//! through the headless shell and the agent methods (ADR-7753, parity rows P-002, P-008, P-010,
//! P-011, P-013, P-017, P-018).

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_editor::editor_layout::{self, LayoutDoc};
use regia_editor::editor_prefs::EditorConfigPaths;
use regia_editor::shell::{EditorShell, Panel};
use regia_editor::workspaces;
use serde_json::{Value, json};

fn unique_dir(label: &str) -> PathBuf {
    regia_test_utils::unique_temp_dir(&format!("workspaces-{label}"))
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

fn edit_app(config: &Path, root: &Path) -> App {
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
    app
}

/// Runs shell frames without a GPU; `events` go into the first one.
fn frames_with(
    shell: &mut EditorShell,
    ctx: &egui::Context,
    world: &mut World,
    frames: u32,
    events: Vec<egui::Event>,
) {
    let mut events = Some(events);
    for frame in 0..frames {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            time: Some(f64::from(frame) / 60.0),
            predicted_dt: 1.0 / 60.0,
            events: events.take().unwrap_or_default(),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| shell.ui(ui, world, None));
        output.textures_delta.clear();
    }
}

fn frames(shell: &mut EditorShell, ctx: &egui::Context, world: &mut World, frames: u32) {
    frames_with(shell, ctx, world, frames, Vec::new());
}

fn key(key: egui::Key, modifiers: egui::Modifiers) -> Vec<egui::Event> {
    vec![
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        },
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers,
        },
    ]
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned)
    })
}

/// The shown layout's file text (the serialized tree).
fn tree(shell: &EditorShell) -> String {
    shell.layout().to_text()
}

#[test]
fn two_named_layouts_survive_a_restart_and_each_restores_its_tree() {
    let config = unique_dir("named-config");
    let root = temp_project("named");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert_eq!(
        call(app.world_mut(), "editor.layout_list", json!({})).expect("list")["layouts"],
        json!([])
    );

    // Layout one: the built-in layout with Preferences opened.
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "open": "preferences" }),
    )
    .expect("open");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let one = tree(&shell);
    call(
        app.world_mut(),
        "editor.layout_save_named",
        json!({ "name": "Prefs open" }),
    )
    .expect("save one");

    // Layout two: a custom split.
    let custom = json!({
        "format_version": 2,
        "root": { "Split": { "axis": "Vertical", "fraction": 0.4,
            "first": { "Tabs": { "tabs": ["viewport", "inspector"], "active": 1 } },
            "second": { "Tabs": { "tabs": ["content", "outliner"], "active": 0 } } } },
        "known_panels": editor_layout::BUILT_IN_PANELS.iter().map(|p| p.id()).collect::<Vec<_>>(),
    });
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "layout": custom }),
    )
    .expect("apply");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let two = tree(&shell);
    assert_ne!(one, two);
    let saved = call(
        app.world_mut(),
        "editor.layout_save_named",
        json!({ "name": "Tall", "workspace": true }),
    )
    .expect("save two");
    assert_eq!(saved["saved"]["workspace"], true);
    // Each file is the layout shape, unchanged.
    let file = workspaces::named_layout_path(&workspaces::named_layout_dir(&config), "Tall", true);
    assert_eq!(std::fs::read_to_string(&file).expect("file"), two);

    // Restart: a new app and shell on the same config and project.
    drop(shell);
    let mut app = edit_app(&config, &root);
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let listed = call(app.world_mut(), "editor.layout_list", json!({})).expect("list");
    let names: Vec<&str> = listed["layouts"]
        .as_array()
        .expect("layouts")
        .iter()
        .filter_map(|l| l["name"].as_str())
        .collect();
    assert_eq!(names, ["Prefs open", "Tall"]);
    for (name, expected) in [("Prefs open", &one), ("tall", &two), ("Prefs open", &one)] {
        call(
            app.world_mut(),
            "editor.layout_apply_named",
            json!({ "name": name }),
        )
        .expect("apply named");
        frames(&mut shell, &ctx, app.world_mut(), 1);
        assert_eq!(&tree(&shell), expected, "{name}");
    }

    // Rename and delete.
    call(
        app.world_mut(),
        "editor.layout_save_named",
        json!({ "name": "Tall view", "rename_from": "Tall" }),
    )
    .expect("rename");
    assert_eq!(
        call(
            app.world_mut(),
            "editor.layout_apply_named",
            json!({ "name": "Tall" })
        )
        .expect_err("the call fails"),
        "layout_not_found"
    );
    assert_eq!(
        call(
            app.world_mut(),
            "editor.layout_save_named",
            json!({ "name": "bad/name" })
        )
        .expect_err("the call fails"),
        "bad_layout_name"
    );
    call(
        app.world_mut(),
        "editor.layout_delete",
        json!({ "name": "Prefs open" }),
    )
    .expect("delete");
    let listed = call(app.world_mut(), "editor.layout_list", json!({})).expect("list");
    assert_eq!(listed["layouts"].as_array().map(Vec::len), Some(1));
    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn switching_workspace_opens_its_panels_and_back_restores_the_tree_byte_equal() {
    let config = unique_dir("ws-config");
    let root = temp_project("ws");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    // A changed Level layout, so "back" proves the parked tree and not the built-in one.
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "open": "preferences" }),
    )
    .expect("open");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let level = tree(&shell);

    let listed = call(app.world_mut(), "editor.workspace_list", json!({})).expect("list");
    assert_eq!(listed["workspace"], "level");
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "animation" }),
    )
    .expect("set");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let doc = shell.layout();
    for id in ["anim_graph", "anim_clip", "anim_skeleton", "montage", "viewport"] {
        assert!(doc.panel_ids().contains(&id), "animation workspace lacks {id}");
    }
    let got = call(app.world_mut(), "editor.workspace_list", json!({})).expect("list");
    assert_eq!(got["workspace"], "animation");

    call(app.world_mut(), "editor.workspace_set", json!({ "id": "level" })).expect("back");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(tree(&shell), level);
    assert_eq!(
        call(app.world_mut(), "editor.workspace_set", json!({ "id": "nope" })).expect_err("the call fails"),
        "unknown_workspace"
    );

    // The palette route runs the same switch.
    let ran = call(
        app.world_mut(),
        "editor.command",
        json!({ "run": "workspace.materials" }),
    )
    .expect("palette");
    assert_eq!(ran["ran"]["id"], "workspace.materials");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(shell.views().workspace(), "materials");

    // A user workspace: a named layout with the workspace flag.
    call(
        app.world_mut(),
        "editor.layout_save_named",
        json!({ "name": "Mats", "workspace": true }),
    )
    .expect("save");
    let mats = tree(&shell);
    call(app.world_mut(), "editor.workspace_set", json!({ "id": "level" })).expect("level");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "user:Mats" }),
    )
    .expect("user");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(tree(&shell), mats);
    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn every_built_in_workspace_opens_its_panels() {
    let config = unique_dir("ws-each-config");
    let root = temp_project("ws-each");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    for workspace in workspaces::BUILT_IN_WORKSPACES {
        call(
            app.world_mut(),
            "editor.workspace_set",
            json!({ "id": workspace.id }),
        )
        .expect("set");
        frames(&mut shell, &ctx, app.world_mut(), 1);
        let doc = shell.layout();
        for panel in workspace.panels() {
            assert!(
                doc.panel_ids().contains(&panel.id()),
                "{} lacks {}",
                workspace.id,
                panel.id()
            );
        }
        if workspace.opens_profiler {
            assert!(
                app.world()
                    .get_resource::<regia_editor::profiler_panel::ProfilerPanel>()
                    .is_some_and(|p| p.open)
            );
        }
    }
    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ctrl_space_maximizes_and_restores_and_f11_hides_the_chrome() {
    let config = unique_dir("max-config");
    let root = temp_project("max");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let before = tree(&shell);

    // The keyboard path: Ctrl+Space with no pointer maximizes the focused tab.
    frames_with(
        &mut shell,
        &ctx,
        app.world_mut(),
        2,
        key(egui::Key::Space, egui::Modifiers::COMMAND),
    );
    assert!(
        shell.views().maximized().is_some(),
        "Ctrl+Space maximized nothing"
    );
    // The saved layout is still the whole dock.
    assert_eq!(tree(&shell), before);
    frames_with(
        &mut shell,
        &ctx,
        app.world_mut(),
        2,
        key(egui::Key::Space, egui::Modifiers::COMMAND),
    );
    assert_eq!(shell.views().maximized(), None);
    assert_eq!(tree(&shell), before);

    // The agent route, by panel.
    call(
        app.world_mut(),
        "editor.maximize_panel",
        json!({ "panel": "content" }),
    )
    .expect("max");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(shell.views().maximized(), Some(Panel::Content));
    let status = call(app.world_mut(), "editor.workspace_list", json!({})).expect("status");
    assert_eq!(status["maximized"], "content");
    call(app.world_mut(), "editor.maximize_panel", json!({})).expect("restore");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(tree(&shell), before);
    assert_eq!(
        call(
            app.world_mut(),
            "editor.maximize_panel",
            json!({ "panel": "nope" })
        )
        .expect_err("the call fails"),
        "unknown_panel"
    );

    // F11: the viewport alone, the chrome hidden; F11 again restores.
    frames_with(
        &mut shell,
        &ctx,
        app.world_mut(),
        2,
        key(egui::Key::F11, egui::Modifiers::NONE),
    );
    assert!(shell.views().chrome_hidden());
    assert!(workspaces::fullscreen_in(app.world()));
    frames_with(
        &mut shell,
        &ctx,
        app.world_mut(),
        2,
        key(egui::Key::F11, egui::Modifiers::NONE),
    );
    assert!(!shell.views().chrome_hidden());
    assert_eq!(tree(&shell), before);

    // Escape's request (what the window host queues when no play runs) leaves full screen.
    call(
        app.world_mut(),
        "editor.maximize_panel",
        json!({ "fullscreen": true }),
    )
    .expect("fs");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(shell.views().chrome_hidden());
    workspaces::ViewRequests::push(app.world_mut(), workspaces::ViewRequest::LeaveFullscreen);
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(!shell.views().chrome_hidden());
    assert_eq!(tree(&shell), before);
    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn add_and_replace_from_the_tab_controls_equal_the_agent_op() {
    let config = unique_dir("pane-config");
    let root = temp_project("pane");
    let ctx_a = egui::Context::default();
    let ctx_b = egui::Context::default();
    let mut gui = edit_app(&config, &root);
    let mut agent = edit_app(&config, &root);
    let mut shell_a = EditorShell::new(None, Some(root.clone()));
    let mut shell_b = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell_a, &ctx_a, gui.world_mut(), 2);
    frames(&mut shell_b, &ctx_b, agent.world_mut(), 2);

    // The add popup's pick and the tab menu's Replace with.
    workspaces::pick_add(gui.world_mut(), Panel::Preferences, Some(Panel::Inspector));
    frames(&mut shell_a, &ctx_a, gui.world_mut(), 1);
    workspaces::pick_replace(gui.world_mut(), Panel::Outliner, Panel::Layers);
    frames(&mut shell_a, &ctx_a, gui.world_mut(), 1);

    call(
        agent.world_mut(),
        "editor.panel_replace",
        json!({ "to": "preferences", "near": "inspector" }),
    )
    .expect("add");
    frames(&mut shell_b, &ctx_b, agent.world_mut(), 1);
    call(
        agent.world_mut(),
        "editor.panel_replace",
        json!({ "from": "outliner", "to": "layers" }),
    )
    .expect("replace");
    frames(&mut shell_b, &ctx_b, agent.world_mut(), 1);

    assert_eq!(tree(&shell_a), tree(&shell_b));
    let doc: LayoutDoc = shell_b.layout();
    assert!(!doc.panel_ids().contains(&"outliner"));
    assert_eq!(doc.panel_ids().iter().filter(|id| **id == "layers").count(), 1);
    assert_eq!(
        call(
            agent.world_mut(),
            "editor.panel_replace",
            json!({ "from": "outliner", "to": "kit" })
        )
        .expect_err("the call fails"),
        "panel_not_open"
    );
    assert_eq!(
        call(
            agent.world_mut(),
            "editor.panel_replace",
            json!({ "from": "viewport", "near": "content", "to": "kit" })
        )
        .expect_err("the call fails"),
        "bad_pane_request"
    );
    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ui_only_profile_hides_panels_from_view_palette_and_create_and_full_brings_them_back() {
    let config = unique_dir("profile-config");
    let root = temp_project("profile");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert!(shell.layout().panel_ids().contains(&"anim_graph"));
    let palette_ids = |world: &mut World| -> Vec<String> {
        let out = call(world, "editor.command", json!({ "query": "", "limit": 200 })).expect("palette");
        out["commands"]
            .as_array()
            .expect("commands")
            .iter()
            .filter_map(|c| c["id"].as_str().map(str::to_owned))
            .collect()
    };
    assert!(palette_ids(app.world_mut()).contains(&"window.open_proc_graph".to_owned()));

    let set = call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({ "name": "UI only" }),
    )
    .expect("set");
    assert_eq!(set["active"]["name"], "UI only");
    assert!(
        root.join(regia_editor::feature_profiles::PROJECT_PROFILE_FILE)
            .is_file()
    );
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let doc = shell.layout();
    assert!(
        !doc.panel_ids().contains(&"anim_graph"),
        "a hidden panel kept its tab"
    );
    assert!(doc.panel_ids().contains(&"ui_designer"));
    assert!(regia_editor::feature_profiles::panel_hidden(
        app.world(),
        Panel::AnimGraph
    ));
    assert!(!regia_editor::feature_profiles::panel_hidden(
        app.world(),
        Panel::UiDesigner
    ));
    assert!(regia_editor::feature_profiles::panel_hidden(
        app.world(),
        Panel::DspGraph
    ));
    let ids = palette_ids(app.world_mut());
    assert!(!ids.contains(&"window.open_dsp_graph".to_owned()));
    assert!(!ids.contains(&"window.open_proc_graph".to_owned()));
    assert!(!ids.iter().any(|id| id.starts_with("create.")));
    assert!(ids.contains(&"window.open_ui_designer".to_owned()));
    assert!(regia_editor::feature_profiles::kind_hidden(app.world(), "cuboid"));
    // The profile is per project: a new session of this project starts with it.
    let mut again = edit_app(&config, &root);
    let got = call(again.world_mut(), "editor.feature_profile_get", json!({})).expect("get");
    assert_eq!(got["active"]["name"], "UI only");

    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({ "name": "Full" }),
    )
    .expect("full");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(shell.layout().panel_ids().contains(&"anim_graph"));
    assert!(palette_ids(app.world_mut()).contains(&"window.open_proc_graph".to_owned()));
    assert!(palette_ids(app.world_mut()).contains(&"window.open_dsp_graph".to_owned()));
    assert!(!regia_editor::feature_profiles::panel_hidden(
        app.world(),
        Panel::DspGraph
    ));
    assert!(!regia_editor::feature_profiles::kind_hidden(
        app.world(),
        "cuboid"
    ));
    assert!(
        !root
            .join(regia_editor::feature_profiles::PROJECT_PROFILE_FILE)
            .exists()
    );

    // A custom profile saved to share, then refused input.
    let saved = call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({ "profile": { "name": "No audio", "hidden_areas": ["audio"] }, "save_as": "No audio" }),
    )
    .expect("custom");
    assert!(saved["saved_to"].as_str().is_some_and(|p| Path::new(p).is_file()));
    assert_eq!(
        saved["hidden_panels"],
        json!(["audio_mixer", "cue_editor", "dsp_graph"])
    );
    assert_eq!(
        call(
            app.world_mut(),
            "editor.feature_profile_set",
            json!({ "name": "nope" })
        )
        .expect_err("the call fails"),
        "unknown_profile"
    );
    assert_eq!(
        call(
            app.world_mut(),
            "editor.feature_profile_set",
            json!({ "profile": { "name": "x", "hidden_areas": ["4d"] } })
        )
        .expect_err("the call fails"),
        "profile_parse"
    );
    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn window_state_level_and_asset_documents_come_back_for_the_same_project() {
    use regia_editor::window_state::{self, MonitorInfo, ObservedWindow};
    let config = unique_dir("window-config");
    let root = temp_project("window");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    // A fake window state from the host, a saved level open, and an animation graph open.
    app.world_mut().insert_resource(ObservedWindow {
        monitor: Some("DP-9".to_owned()),
        position: Some((10, 20)),
        size: (1440, 900),
        fullscreen: true,
        maximized: false,
    });
    let level = root.join("assets/levels/main.level.ron");
    let open = regia_editor::level_io::open_level_file(app.world_mut(), &level).expect("open level");
    app.world_mut().insert_resource(open);
    let graph = root.join("assets/anim/walk.animgraph.ron");
    std::fs::create_dir_all(graph.parent().expect("dir")).expect("anim dir");
    std::fs::write(&graph, "()").expect("graph");
    app.world_mut()
        .get_resource_or_insert_with(regia_editor::anim::AnimEditor::default)
        .graph_path = Some(graph.clone());
    shell.save_layout_on_exit(app.world());

    let record = window_state::read_record(&config, &root).expect("record");
    assert_eq!(record.size, (1440, 900));
    assert_eq!(record.position, Some((10, 20)));
    assert!(record.fullscreen);
    assert_eq!(record.level.as_deref(), Some("assets/levels/main.level.ron"));
    assert_eq!(record.asset_tabs, ["assets/anim/walk.animgraph.ron"]);
    // Another project has no record.
    assert_eq!(window_state::read_record(&config, &unique_dir("other")), None);

    // The host places the window: DP-9 is gone, so the primary display, centered.
    let monitors = [
        MonitorInfo {
            name: Some("HDMI-1".to_owned()),
            position: (0, 0),
            size: (1920, 1080),
            primary: false,
        },
        MonitorInfo {
            name: Some("eDP-1".to_owned()),
            position: (1920, 0),
            size: (2560, 1440),
            primary: true,
        },
    ];
    let placement = window_state::place(&record, &monitors);
    assert_eq!(placement.monitor, Some(1));
    assert_eq!(
        placement.position,
        Some((1920 + (2560 - 1440) / 2, (1440 - 900) / 2))
    );
    assert!(placement.fullscreen);

    // The next start of the project reopens the level and queues the asset document.
    let mut fresh = edit_app(&config, &root);
    let line = window_state::reopen_documents(fresh.world_mut(), &config, &root).expect("reopened");
    assert!(line.contains("reopening 1 asset document"), "{line}");
    assert_eq!(
        fresh.world().resource::<window_state::ReopenQueue>().pending,
        std::slice::from_ref(&graph)
    );
    let opened = fresh.world().resource::<regia_editor::level_io::OpenLevel>();
    assert_eq!(opened.path.as_deref(), Some(level.as_path()));

    // The shell does the same on its first frame and drains the queue one document per frame.
    let mut next = edit_app(&config, &root);
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, next.world_mut(), 2);
    assert_eq!(
        next.world()
            .resource::<regia_editor::level_io::OpenLevel>()
            .path
            .as_deref(),
        Some(level.as_path())
    );
    assert!(
        next.world()
            .get_resource::<window_state::ReopenQueue>()
            .is_some_and(|q| q.pending.is_empty())
    );
    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn opening_a_panel_while_another_is_maximized_restores_the_dock_first() {
    let config = unique_dir("max-open-config");
    let root = temp_project("max-open");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.maximize_panel",
        json!({ "panel": "content" }),
    )
    .expect("max");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(shell.views().maximized(), Some(Panel::Content));
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "open": "preferences" }),
    )
    .expect("open");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(shell.views().maximized(), None);
    let doc = shell.layout();
    assert!(doc.panel_ids().contains(&"preferences"));
    assert!(doc.panel_ids().contains(&"viewport"), "the whole dock came back");
    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_terrain_workspace_turns_on_the_terrain_tools_and_back() {
    let config = unique_dir("terrain-mode-config");
    let root = temp_project("terrain-mode");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id": "terrain"})).expect("terrain workspace");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let state = call(app.world_mut(), "editor.workspace_list", json!({})).expect("state");
    assert_eq!(state["mode"], "terrain");
    assert!(
        app.world()
            .resource::<regia_editor::terrain_tool::TerrainTool>()
            .active
    );
    assert!(!regia_editor::mode2d::is_active(app.world()));
    assert!(shell.layout().panel_ids().contains(&"terrain"));
    call(app.world_mut(), "editor.workspace_set", json!({"id": "level"})).expect("level workspace");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let state = call(app.world_mut(), "editor.workspace_list", json!({})).expect("state");
    assert_eq!(state["mode"], "world");
    assert!(
        !app.world()
            .resource::<regia_editor::terrain_tool::TerrainTool>()
            .active
    );
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
}

fn two_area_app() -> (App, workspaces::DockViews, egui_dock::DockState<Panel>) {
    let mut app = App::new();
    regia_editor::agent_ext::install(app.world_mut());
    let mut dock = egui_dock::DockState::new(vec![Panel::Viewport, Panel::Content]);
    dock.main_surface_mut().split_right(
        egui_dock::NodeIndex::root(),
        0.6,
        vec![Panel::Inspector, Panel::Outliner],
    );
    let doc = LayoutDoc::from_dock(&dock);
    app.world_mut().insert_resource(editor_layout::LayoutSnapshot {
        doc,
        fingerprint: editor_layout::dock_fingerprint(&dock),
        source: editor_layout::LayoutSource::Default,
        report: Default::default(),
    });
    (app, workspaces::DockViews::default(), dock)
}

#[test]
fn join_merges_two_areas_into_one_stack() {
    let (mut app, mut views, mut dock) = two_area_app();
    call(
        app.world_mut(),
        "editor.layout_join",
        json!({"from": "inspector", "into": "viewport"}),
    )
    .expect("join");
    views.apply_requests(&mut dock, app.world_mut());
    let groups = workspaces::DockGroups::of(&dock);
    assert_eq!(groups.groups.len(), 1);
    assert_eq!(
        groups.groups.values().next().expect("one leaf"),
        &vec![Panel::Viewport, Panel::Content, Panel::Inspector, Panel::Outliner]
    );
}

#[test]
fn swap_exchanges_two_panes() {
    let (mut app, mut views, mut dock) = two_area_app();
    let before = workspaces::DockGroups::of(&dock);
    call(
        app.world_mut(),
        "editor.layout_swap",
        json!({"from": "viewport", "with": "inspector"}),
    )
    .expect("swap");
    views.apply_requests(&mut dock, app.world_mut());
    let after = workspaces::DockGroups::of(&dock);
    let keys: Vec<_> = before.groups.keys().copied().collect();
    assert_eq!(after.groups[&keys[0]], before.groups[&keys[1]]);
    assert_eq!(after.groups[&keys[1]], before.groups[&keys[0]]);
}

#[test]
fn add_tab_has_an_accessible_name_and_no_unnamed_widgets() {
    struct Viewer;
    impl egui_dock::TabViewer for Viewer {
        type Tab = Panel;
        fn id(&mut self, tab: &mut Panel) -> egui::Id {
            egui::Id::new(tab.id())
        }
        fn title(&mut self, tab: &mut Panel) -> egui::WidgetText {
            tab.title().into()
        }
        fn ui(&mut self, _ui: &mut egui::Ui, _tab: &mut Panel) {}
    }
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut world = World::new();
    let mut dock = egui_dock::DockState::new(vec![Panel::Viewport]);
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        let mut style = egui_dock::Style::from_egui(ui.style());
        workspaces::reserve_overflow_button(&mut style);
        let height = style.tab_bar.height;
        egui_dock::DockArea::new(&mut dock)
            .style(style)
            .show_inside(ui, &mut Viewer);
        workspaces::tab_overflow_buttons(ui, &mut world, &dock, height);
    });
    output.textures_delta.clear();
    let update = output.platform_output.accesskit_update.expect("accesskit");
    let names = regia_editor::a11y_audit::widget_names(&update);
    assert!(names.iter().any(|(_, name)| name == "Add panel"), "{names:?}");
    assert!(
        regia_editor::a11y_audit::unnamed_widgets(&update).is_empty(),
        "{names:?}"
    );
}

#[test]
fn invalid_area_operations_are_atomic() {
    let (mut app, mut views, mut dock) = two_area_app();
    let before = LayoutDoc::from_dock(&dock);
    for (method, params) in [
        (
            "editor.layout_join",
            json!({"from": "viewport", "into": "content"}),
        ),
        (
            "editor.layout_swap",
            json!({"from": "viewport", "with": "content"}),
        ),
        ("editor.layout_join", json!({"from": "viewport"})),
        ("editor.layout_swap", json!({"from": "viewport", "with": 5})),
    ] {
        assert!(call(app.world_mut(), method, params).is_err(), "{method}");
        views.apply_requests(&mut dock, app.world_mut());
        assert_eq!(LayoutDoc::from_dock(&dock), before);
    }
}

#[test]
fn a_workspace_mode_override_survives_switching_and_rejects_bad_modes() {
    let (mut app, mut views, mut dock) = two_area_app();
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({"id": "world", "mode": "tiles2d"}),
    )
    .expect("mode");
    views.apply_requests(&mut dock, app.world_mut());
    views.publish(app.world_mut());
    assert!(regia_editor::mode2d::is_active(app.world()));
    for id in ["level", "world"] {
        call(app.world_mut(), "editor.workspace_set", json!({"id": id})).expect("switch");
        views.apply_requests(&mut dock, app.world_mut());
        views.publish(app.world_mut());
    }
    assert!(regia_editor::mode2d::is_active(app.world()));
    let before = LayoutDoc::from_dock(&dock);
    for mode in [json!("bad"), json!(42), json!(null)] {
        assert_eq!(
            call(
                app.world_mut(),
                "editor.workspace_set",
                json!({"id": "world", "mode": mode})
            )
            .expect_err("invalid mode"),
            "workspace_mode"
        );
    }
    views.apply_requests(&mut dock, app.world_mut());
    assert_eq!(LayoutDoc::from_dock(&dock), before);
}

#[test]
fn area_addresses_can_join_an_extension_only_pane() {
    let (mut app, mut views, _) = two_area_app();
    let custom = Panel::ExtensionPanel("test.tools", "Test tools");
    let mut dock = egui_dock::DockState::new(vec![custom]);
    dock.main_surface_mut()
        .split_right(egui_dock::NodeIndex::root(), 0.5, vec![Panel::Viewport]);
    workspaces::DockGroups::refresh(app.world_mut(), &dock);
    call(
        app.world_mut(),
        "editor.layout_join",
        json!({"from": "area:0:1", "into": "viewport"}),
    )
    .expect("join extension area");
    views.apply_requests(&mut dock, app.world_mut());
    assert_eq!(dock.iter_leaves().count(), 1);
    assert_eq!(
        dock.iter_all_tabs().map(|(_, tab)| *tab).collect::<Vec<_>>(),
        vec![Panel::Viewport, custom]
    );
}

#[test]
fn panel_move_rejects_invalid_zone() {
    // Left area (60 % of the width): the center. Right area: a column.
    let (mut app, mut views, mut dock) = two_area_app();
    let before = LayoutDoc::from_dock(&dock);
    let targets = call(
        app.world_mut(),
        "editor.dock_targets",
        json!({"panel": "outliner"}),
    )
    .expect("targets");
    assert_eq!(targets["accepted"], json!(["column", "window"]), "{targets}");
    let areas = targets["areas"].as_array().expect("areas");
    let zones: Vec<(&str, bool, bool)> = areas
        .iter()
        .map(|a| {
            (
                a["zone"].as_str().unwrap_or_default(),
                a["own"].as_bool().unwrap_or_default(),
                a["accepts"].as_bool().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        zones,
        [("center", false, false), ("column", true, false)],
        "{targets}"
    );
    assert_eq!(targets["window"], true);
    // The outliner does not dock in the center: refused, nothing queued, the dock unchanged.
    for (params, code) in [
        (
            json!({"panel": "outliner", "to": "viewport"}),
            "drop_target_rejected",
        ),
        (
            json!({"panel": "outliner", "to": "inspector"}),
            "bad_pane_request",
        ),
        (json!({"panel": "material", "to": "viewport"}), "panel_not_open"),
        (json!({"panel": "outliner", "to": "nowhere"}), "unknown_panel"),
        (json!({"panel": "outliner"}), "bad_pane_request"),
    ] {
        assert_eq!(
            call(app.world_mut(), "editor.panel_move", params.clone()).expect_err("refused"),
            code,
            "{params}"
        );
        views.apply_requests(&mut dock, app.world_mut());
        assert_eq!(LayoutDoc::from_dock(&dock), before, "{params}");
    }
    // The content browser docks in a column: it joins the inspector's group, shown.
    let moved = call(
        app.world_mut(),
        "editor.panel_move",
        json!({"panel": "content", "to": "inspector"}),
    )
    .expect("move");
    assert_eq!(moved["zone"], "column", "{moved}");
    views.apply_requests(&mut dock, app.world_mut());
    let groups = workspaces::DockGroups::of(&dock);
    let stacks: Vec<&Vec<Panel>> = groups.groups.values().collect();
    assert_eq!(
        stacks,
        [
            &vec![Panel::Viewport],
            &vec![Panel::Inspector, Panel::Outliner, Panel::Content]
        ]
    );
    assert_eq!(workspaces::focused_tab(&dock), Some(Panel::Content));
    // A new window is a zone of its own.
    call(
        app.world_mut(),
        "editor.panel_move",
        json!({"panel": "outliner", "to": "window"}),
    )
    .expect("to a window");
    views.apply_requests(&mut dock, app.world_mut());
    let path = dock.find_tab(&Panel::Outliner).expect("outliner");
    assert!(!path.surface.is_main());
}

#[test]
fn layout_export_import_round_trips_instances() {
    let here = unique_dir("export-here");
    let there = unique_dir("export-there");
    let root = temp_project("export");
    let doc: LayoutDoc = serde_json::from_value(json!({
        "format_version": editor_layout::EDITOR_LAYOUT_FORMAT_VERSION,
        "root": { "Split": { "axis": "Vertical", "fraction": 0.4,
            "first": { "Tabs": { "tabs": ["viewport", "outliner"], "active": 0 } },
            "second": { "Tabs": { "tabs": ["content", "outliner#1"], "active": 1 } } } },
        "known_panels": editor_layout::BUILT_IN_PANELS.iter().map(|p| p.id()).collect::<Vec<_>>(),
        "instances": {
            "outliner#1": { "filter": "crate" },
            "content": { "folder": "assets/meshes" },
        },
    }))
    .expect("layout");
    let (dock, _) = doc.to_dock().expect("dock");
    assert!(
        dock.find_tab(&Panel::from_id("outliner#1").expect("instance id"))
            .is_some()
    );
    let saved =
        workspaces::save_named_layout(&workspaces::named_layout_dir(&here), "Two outliners", &doc, true)
            .expect("save");

    // Export on this machine.
    let mut app = edit_app(&here, &root);
    let file = unique_dir("export-file").join(workspaces::export_file_name(&saved));
    let exported = call(
        app.world_mut(),
        "editor.layout_export",
        json!({ "name": "two outliners", "path": file.display().to_string() }),
    )
    .expect("export");
    assert_eq!(exported["exported"]["name"], "Two outliners", "{exported}");
    assert_eq!(
        std::fs::read_to_string(&file).expect("exported file"),
        std::fs::read_to_string(&saved.path).expect("saved file")
    );
    assert_eq!(
        call(
            app.world_mut(),
            "editor.layout_export",
            json!({ "name": "Missing", "path": file.display().to_string() })
        )
        .expect_err("no such layout"),
        "layout_not_found"
    );

    // Import on another machine (another user config): the same name, flag, tree and instances.
    drop(app);
    let mut app = edit_app(&there, &root);
    let imported = call(
        app.world_mut(),
        "editor.layout_import",
        json!({ "path": file.display().to_string() }),
    )
    .expect("import");
    assert_eq!(imported["imported"]["name"], "Two outliners", "{imported}");
    assert_eq!(imported["imported"]["workspace"], true, "{imported}");
    let (_, back) = workspaces::read_named_layout(&workspaces::named_layout_dir(&there), "Two outliners")
        .expect("imported layout");
    assert_eq!(back, doc);
    assert_eq!(back.instances["outliner#1"].filter, "crate");
    assert_eq!(back.instances["content"].folder, "assets/meshes");
    // It applies like any named layout.
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.layout_apply_named",
        json!({ "name": "Two outliners" }),
    )
    .expect("apply");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let shown = shell.layout();
    assert_eq!(shown.root, doc.root);

    // A second import keeps the first unless asked; a new name or flag is a new layout.
    assert_eq!(
        call(
            app.world_mut(),
            "editor.layout_import",
            json!({ "path": file.display().to_string() })
        )
        .expect_err("exists"),
        "layout_exists"
    );
    call(
        app.world_mut(),
        "editor.layout_import",
        json!({ "path": file.display().to_string(), "replace": true }),
    )
    .expect("replace");
    let copy = call(
        app.world_mut(),
        "editor.layout_import",
        json!({ "path": file.display().to_string(), "name": "Copy", "workspace": false }),
    )
    .expect("copy");
    assert_eq!(copy["imported"]["workspace"], false, "{copy}");
    assert_eq!(copy["layouts"].as_array().map(Vec::len), Some(2), "{copy}");
    // A broken or missing file never becomes a layout.
    let broken = file.with_file_name("broken.editor_layout.ron");
    std::fs::write(&broken, "( not a layout").expect("broken file");
    assert!(
        call(
            app.world_mut(),
            "editor.layout_import",
            json!({ "path": broken.display().to_string() })
        )
        .is_err()
    );
    assert_eq!(
        call(
            app.world_mut(),
            "editor.layout_import",
            json!({ "path": file.with_file_name("absent.ron").display().to_string() })
        )
        .expect_err("missing"),
        "layout_not_found"
    );
    let listed = call(app.world_mut(), "editor.layout_list", json!({})).expect("list");
    assert_eq!(listed["layouts"].as_array().map(Vec::len), Some(2));
    for dir in [here, there, root] {
        let _ = std::fs::remove_dir_all(dir);
    }
    if let Some(parent) = file.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

#[test]
fn utility_panel_tabs_survive_named_layouts_workspaces_and_restart() {
    use regia_editor::utility_panel::{self, STARTER_ID, UtilityPanels};

    let config = unique_dir("utility-layout-config");
    let root = temp_project("utility-layout");
    let tool_dir = root.join("assets/tools");
    std::fs::create_dir_all(&tool_dir).expect("tools dir");
    std::fs::write(
        tool_dir.join("batch_tag.editorpanel.ron"),
        "(\n    format_version: 1,\n    title: \"Batch Tag\",\n    layout: \"batch_tag.ui.ron\",\n    driver: Lua(\"batch_tag.lua\"),\n    size: (320.0, 180.0),\n)\n",
    )
    .expect("sidecar");
    std::fs::write(
        tool_dir.join("batch_tag.ui.ron"),
        utility_panel::STARTER_FILES[1].1,
    )
    .expect("ui");
    std::fs::write(tool_dir.join("batch_tag.lua"), utility_panel::STARTER_FILES[2].1).expect("lua");
    let project_panel_id = "assets/tools/batch_tag";
    let starter_tab = format!("utility:{STARTER_ID}");
    let project_tab = format!("utility:{project_panel_id}");

    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);

    // Open both the starter utility panel and a project utility panel.
    call(
        app.world_mut(),
        "editor.utility_panels",
        json!({ "op": "open", "id": STARTER_ID }),
    )
    .expect("open starter");
    call(
        app.world_mut(),
        "editor.utility_panels",
        json!({ "op": "open", "id": project_panel_id }),
    )
    .expect("open project panel");
    frames(&mut shell, &ctx, app.world_mut(), 2);

    // Overflow and maximize treat utility tabs like every other panel, by `utility:<id>`.
    let overflow = call(app.world_mut(), "editor.tab_overflow", json!({})).expect("overflow");
    let overflow_tabs: Vec<&str> = overflow["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .flat_map(|g| g["tabs"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    assert!(
        overflow_tabs.contains(&starter_tab.as_str()),
        "tab_overflow should report {starter_tab}, got {overflow_tabs:?}"
    );
    assert!(
        overflow_tabs.contains(&project_tab.as_str()),
        "tab_overflow should report {project_tab}, got {overflow_tabs:?}"
    );

    call(
        app.world_mut(),
        "editor.maximize_panel",
        json!({ "panel": starter_tab }),
    )
    .expect("maximize utility panel");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(
        call(app.world_mut(), "editor.workspace_list", json!({})).expect("list")["maximized"],
        starter_tab
    );
    call(app.world_mut(), "editor.maximize_panel", json!({})).expect("restore");
    frames(&mut shell, &ctx, app.world_mut(), 1);

    // Save both a plain named layout and a user workspace, plus the project layout on exit.
    let saved_tree = tree(&shell);
    assert!(saved_tree.contains(&starter_tab), "{saved_tree}");
    assert!(saved_tree.contains(&project_tab), "{saved_tree}");
    call(
        app.world_mut(),
        "editor.layout_save_named",
        json!({ "name": "With utilities", "workspace": false }),
    )
    .expect("save named");
    call(
        app.world_mut(),
        "editor.layout_save_named",
        json!({ "name": "Utility work", "workspace": true }),
    )
    .expect("save workspace");
    shell.save_layout_on_exit(app.world());

    // Restart into a fresh editor on the same config and project.
    drop(shell);
    let mut app = edit_app(&config, &root);
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert!(
        shell.layout().panel_ids().contains(&starter_tab.as_str()),
        "project layout restored starter utility tab"
    );
    assert!(
        shell.layout().panel_ids().contains(&project_tab.as_str()),
        "project layout restored project utility tab"
    );
    assert!(
        app.world()
            .get_non_send::<UtilityPanels>()
            .is_some_and(|p| p.open.contains_key(STARTER_ID) && p.open.contains_key(project_panel_id)),
        "restored utility panels are loaded"
    );

    // Reset to built-in (no utility tabs), then apply the named layout and confirm restore.
    call(app.world_mut(), "editor.layout_reset", json!({})).expect("reset");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(!shell.layout().panel_ids().contains(&starter_tab.as_str()));
    call(
        app.world_mut(),
        "editor.layout_apply_named",
        json!({ "name": "With utilities" }),
    )
    .expect("apply named");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(tree(&shell), saved_tree);

    // Delete the project utility panel before a second restart, then switch to the saved user
    // workspace: the surviving starter panel must load with its real title and the deleted one
    // must be dropped instead of left as a placeholder tab.
    std::fs::remove_file(tool_dir.join("batch_tag.editorpanel.ron")).expect("remove sidecar");
    drop(shell);
    let mut app = edit_app(&config, &root);
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.layout_reset", json!({})).expect("reset");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "user:Utility work" }),
    )
    .expect("switch to user workspace");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let ws_doc = shell.layout();
    assert!(
        ws_doc.panel_ids().contains(&starter_tab.as_str()),
        "user workspace kept starter utility tab: {:?}",
        ws_doc.panel_ids()
    );
    assert!(
        !ws_doc.panel_ids().contains(&project_tab.as_str()),
        "user workspace dropped deleted utility tab: {:?}",
        ws_doc.panel_ids()
    );
    let state = call(
        app.world_mut(),
        "editor.utility_panels",
        json!({ "op": "state", "id": STARTER_ID }),
    )
    .expect("starter utility panel loaded by user workspace");
    assert_eq!(state["title"], "Rename selection with prefix");

    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn hidden_panel_returns_to_its_exact_old_slot() {
    let config = unique_dir("hidden-slot-config");
    let root = temp_project("hidden-slot");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);

    // 1. Standalone split leaf (Outliner on left, Inspector on right) hidden and shown via
    //    `editor.layout_apply { hide }` / `{ open }` returns to its exact split, side and fraction.
    let before = tree(&shell);
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "hide": "outliner" }),
    )
    .expect("hide outliner");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(!shell.layout().panel_ids().contains(&"outliner"));
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "open": "outliner" }),
    )
    .expect("open outliner");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(
        tree(&shell),
        before,
        "hiding and showing Outliner must restore its exact split slot"
    );

    // 2. Feature profile hides panels from a multi-tab stack (exact tab order) and a dedicated
    //    split leaf holding only AnimGraph; switching back to Full restores every slot verbatim.
    let custom = json!({
        "format_version": 4,
        "root": {
            "Split": {
                "axis": "Horizontal",
                "fraction": 0.25,
                "first": { "Tabs": { "tabs": ["outliner"], "active": 0 } },
                "second": {
                    "Split": {
                        "axis": "Vertical",
                        "fraction": 0.65,
                        "first": {
                            "Split": {
                                "axis": "Horizontal",
                                "fraction": 0.72,
                                "first": { "Tabs": { "tabs": ["viewport"], "active": 0 } },
                                "second": { "Tabs": { "tabs": ["anim_graph"], "active": 0 } }
                            }
                        },
                        "second": {
                            "Tabs": {
                                "tabs": ["content", "audio_mixer", "ui_designer", "terrain", "output_log"],
                                "active": 2
                            }
                        }
                    }
                }
            }
        },
        "known_panels": editor_layout::BUILT_IN_PANELS.iter().map(|p| p.id()).collect::<Vec<_>>(),
    });
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "layout": custom }),
    )
    .expect("apply custom");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let custom_before = tree(&shell);

    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({ "name": "UI only" }),
    )
    .expect("ui only");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let hidden_doc = shell.layout();
    let hidden_ids = hidden_doc.panel_ids();
    assert!(!hidden_ids.contains(&"anim_graph"));
    assert!(!hidden_ids.contains(&"audio_mixer"));
    assert!(!hidden_ids.contains(&"terrain"));

    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({ "name": "Full" }),
    )
    .expect("full");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(
        tree(&shell),
        custom_before,
        "restoring Full profile must put AnimGraph back in its collapsed split and audio_mixer/terrain back at their exact tab indices"
    );

    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn mode_overrides_and_per_mode_layouts_persist_across_restart() {
    let config = unique_dir("mode-persist-config");
    let root = temp_project("mode-persist");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);

    // 1. Override a built-in workspace's mode (`world` -> `tiles2d`) and a user workspace's mode
    //    (`user:Review` -> `animation`).
    call(
        app.world_mut(),
        "editor.layout_save_named",
        json!({ "name": "Review", "workspace": true }),
    )
    .expect("save user workspace");
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "world", "mode": "tiles2d" }),
    )
    .expect("world -> tiles2d");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "user:Review", "mode": "animation" }),
    )
    .expect("review -> animation");
    frames(&mut shell, &ctx, app.world_mut(), 1);

    // 2. Customize the dock layout while in Terrain mode (`terrain` workspace), then switch away.
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "terrain" }),
    )
    .expect("terrain");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "open": "problems" }),
    )
    .expect("customize terrain layout");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let terrain_custom = tree(&shell);
    assert!(shell.layout().panel_ids().contains(&"problems"));
    // Switch back to level (and save on exit).
    call(app.world_mut(), "editor.workspace_set", json!({ "id": "level" })).expect("level");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    shell.save_layout_on_exit(app.world());

    // Restart into a fresh app and shell on the same config and project.
    drop(shell);
    let mut app = edit_app(&config, &root);
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);

    // Workspace mode overrides survived the restart.
    let list = call(app.world_mut(), "editor.workspace_list", json!({})).expect("list");
    let workspaces = list["workspaces"].as_array().expect("workspaces");
    assert!(
        workspaces
            .iter()
            .any(|w| w["id"] == "world" && w["mode"] == "tiles2d"),
        "world mode override should persist across restart: {list}"
    );
    assert!(
        workspaces
            .iter()
            .any(|w| w["id"] == "user:Review" && w["mode"] == "animation"),
        "user:Review mode override should persist across restart: {list}"
    );

    // Switching to `world` without passing `mode` activates its persisted `tiles2d` mode.
    call(app.world_mut(), "editor.workspace_set", json!({ "id": "world" })).expect("switch to world");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(
        regia_editor::mode2d::is_active(app.world()),
        "persisted tiles2d mode override should activate on switch"
    );

    // Switching to `terrain` restores the customized per-mode layout from before the restart.
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "terrain" }),
    )
    .expect("switch to terrain");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(
        tree(&shell),
        terrain_custom,
        "customized terrain mode layout should survive restart"
    );

    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

/// `call`, answering the error's message instead of its code.
fn call_message(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| e.message)
}

/// Every tab id the shown layout names: the main surface's and the floating windows'.
fn tab_ids(shell: &EditorShell) -> Vec<String> {
    let doc = shell.layout();
    let mut ids: Vec<String> = doc.panel_ids().into_iter().map(str::to_owned).collect();
    ids.extend(doc.floating.iter().flat_map(|w| w.tabs.iter().cloned()));
    ids
}

/// The layout saved in `path`.
fn saved_layout(path: &Path) -> LayoutDoc {
    LayoutDoc::from_text(&std::fs::read_to_string(path).expect("the layout file")).expect("a layout file")
}

/// Whether `got` is within `slack` points of `want` on every axis.
fn near(name: &str, got: (f32, f32, f32, f32), want: (f32, f32, f32, f32), slack: f32) {
    assert!(
        [got.0 - want.0, got.1 - want.1, got.2 - want.2, got.3 - want.3]
            .iter()
            .all(|d| d.abs() <= slack),
        "{name}: {got:?} vs {want:?}"
    );
}

/// ADR-14111: a per-mode layout override records an edit and nothing else. On the built-in UI
/// only profile the Terrain workspace loses its panels without anyone editing it, and a clicked
/// tab is not a layout change; a closed or a moved panel is.
#[test]
fn an_unedited_mode_writes_no_layout_override() {
    let config = unique_dir("mode-no-edit-config");
    let root = temp_project("mode-no-edit");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let terrain_file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let mode_layout_overrides = |world: &mut World| {
        call(world, "editor.workspace_list", json!({})).expect("list")["mode_layout_overrides"].clone()
    };
    let switch = |shell: &mut EditorShell, app: &mut App, id: &str| {
        call(app.world_mut(), "editor.workspace_set", json!({ "id": id })).expect("switch");
        frames(shell, &ctx, app.world_mut(), 2);
    };

    // A project on the built-in UI only profile: Terrain, then Level, then exit.
    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({ "name": "UI only" }),
    )
    .expect("ui only");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    switch(&mut shell, &mut app, "terrain");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(
        !shell.layout().panel_ids().contains(&"terrain"),
        "UI only hides the Terrain panel"
    );
    switch(&mut shell, &mut app, "level");
    shell.save_layout_on_exit(app.world());
    assert!(
        !terrain_file.exists(),
        "an unedited Terrain workspace wrote an override"
    );
    assert_eq!(mode_layout_overrides(app.world_mut()), json!([]));
    // Exiting from Terrain writes none either.
    switch(&mut shell, &mut app, "terrain");
    shell.save_layout_on_exit(app.world());
    assert!(
        !terrain_file.exists(),
        "the exit of an unedited Terrain workspace wrote an override"
    );

    // A shown tab is not a layout change: back on Full, Terrain's bottom group brings Layers
    // forward (the tab click's own request; every tab stays where it was).
    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({ "name": "Full" }),
    )
    .expect("full");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    switch(&mut shell, &mut app, "terrain");
    assert!(
        shell.layout().panel_ids().contains(&"terrain"),
        "Full brought the Terrain panel back"
    );
    let before = tab_ids(&shell);
    let shown = tree(&shell);
    call(
        app.world_mut(),
        "editor.panel_replace",
        json!({ "to": "layers", "near": "layers" }),
    )
    .expect("show Layers");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(tab_ids(&shell), before, "no tab moved");
    assert_ne!(tree(&shell), shown, "Layers is the shown tab now");
    switch(&mut shell, &mut app, "level");
    assert!(!terrain_file.exists(), "a shown tab wrote an override");
    assert_eq!(mode_layout_overrides(app.world_mut()), json!([]));

    // A closed panel is an edit; the switch away writes it.
    switch(&mut shell, &mut app, "terrain");
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "hide": "layers" }),
    )
    .expect("hide layers");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(!terrain_file.exists(), "the override waits for the switch away");
    switch(&mut shell, &mut app, "level");
    assert!(
        !saved_layout(&terrain_file).panel_ids().contains(&"layers"),
        "the closed panel is saved as closed"
    );
    assert_eq!(mode_layout_overrides(app.world_mut()), json!(["terrain"]));

    // A moved panel is an edit too.
    std::fs::remove_file(&terrain_file).expect("remove the override");
    switch(&mut shell, &mut app, "terrain");
    let parked = tree(&shell);
    call(
        app.world_mut(),
        "editor.layout_swap",
        json!({ "from": "outliner", "with": "inspector" }),
    )
    .expect("swap");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_ne!(tree(&shell), parked, "Outliner and Inspector traded places");
    switch(&mut shell, &mut app, "level");
    assert!(terrain_file.is_file(), "the moved panels wrote the override");
    assert_ne!(saved_layout(&terrain_file).to_text(), parked);

    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

/// ADR-14111: only the built-in workspace that declares a mode reads and writes the mode's layout
/// override. A user workspace in that mode keeps its own file on both sides of a restart, and the
/// exit save works while a non-World workspace is active.
#[test]
fn only_the_declaring_workspace_writes_its_mode_layout() {
    let config = unique_dir("mode-owner-config");
    let root = temp_project("mode-owner");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let animation_file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Animation);
    let terrain_file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let review_file = workspaces::named_layout_path(&workspaces::named_layout_dir(&config), "Review", true);
    let text_of = |path: &Path| std::fs::read_to_string(path).expect("the file");

    // The mode's own workspace: its edit is saved on the switch away.
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "animation" }),
    )
    .expect("animation");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "hide": "content" }),
    )
    .expect("edit animation");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let animation_tree = tree(&shell);
    call(app.world_mut(), "editor.workspace_set", json!({ "id": "level" })).expect("level");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let animation_text = text_of(&animation_file);
    assert!(!saved_layout(&animation_file).panel_ids().contains(&"content"));

    // A user workspace in Animation mode edits its dock: the mode's own file must not move.
    call(
        app.world_mut(),
        "editor.layout_save_named",
        json!({ "name": "Review", "workspace": true }),
    )
    .expect("save Review");
    let review_text = text_of(&review_file);
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "user:Review", "mode": "animation" }),
    )
    .expect("review");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert_eq!(
        call(app.world_mut(), "editor.workspace_list", json!({})).expect("list")["mode"],
        "animation"
    );
    // A fresh workspace brings its mode's palette forward: the same dock on every fresh load.
    let review_shown = tree(&shell);
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "hide": "content" }),
    )
    .expect("edit Review");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(!tab_ids(&shell).iter().any(|id| id == "content"));
    call(app.world_mut(), "editor.workspace_set", json!({ "id": "level" })).expect("level");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert_eq!(
        text_of(&animation_file),
        animation_text,
        "user:Review replaced the Animation workspace's layout"
    );
    assert_eq!(
        text_of(&review_file),
        review_text,
        "a switch rewrote a user workspace"
    );

    // The exit save while on `user:Review`: the mode override persists, no layout file moves.
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "user:Review" }),
    )
    .expect("review");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "hide": "problems" }),
    )
    .expect("edit Review again");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    shell.save_layout_on_exit(app.world());
    assert_eq!(
        text_of(&animation_file),
        animation_text,
        "the exit on Review moved a mode's file"
    );
    assert_eq!(
        text_of(&review_file),
        review_text,
        "the exit rewrote a user workspace"
    );
    assert_eq!(
        call(app.world_mut(), "editor.workspace_list", json!({})).expect("list")["mode_overrides"],
        json!({ "user:Review": "animation" })
    );

    // Restart: the Animation workspace shows its own override, Review its own file in its mode.
    drop(shell);
    let mut app = edit_app(&config, &root);
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "animation" }),
    )
    .expect("animation");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert_eq!(
        tree(&shell),
        animation_tree,
        "the built-in Animation workspace shows the layout it saved"
    );
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "user:Review" }),
    )
    .expect("review");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert_eq!(
        call(app.world_mut(), "editor.workspace_list", json!({})).expect("list")["mode"],
        "animation"
    );
    assert_eq!(
        tree(&shell),
        review_shown,
        "Review shows its own saved file, not the mode's"
    );

    // The exit path with a non-World workspace active: the exit saves the Terrain edit.
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "terrain" }),
    )
    .expect("terrain");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "hide": "terrain" }),
    )
    .expect("edit terrain");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    shell.save_layout_on_exit(app.world());
    assert!(
        !saved_layout(&terrain_file).panel_ids().contains(&"terrain"),
        "the exit saved the Terrain edit"
    );
    // A per-mode layout saves on exit whether or not the project layout does.
    call(
        app.world_mut(),
        "editor.prefs_set",
        json!({ "values": { "layout.save_on_exit": false } }),
    )
    .expect("pref");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let project_file = editor_layout::project_layout_path(&root);
    let project_text = text_of(&project_file);
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "hide": "layers" }),
    )
    .expect("edit terrain again");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let terrain_tree = tree(&shell);
    std::fs::remove_file(&terrain_file).expect("remove the override");
    shell.save_layout_on_exit(app.world());
    assert!(
        !saved_layout(&terrain_file).panel_ids().contains(&"layers"),
        "the per-mode layout saved on exit"
    );
    assert_eq!(
        text_of(&project_file),
        project_text,
        "the project layout did not save"
    );
    // A restart shows what the exit saved.
    drop(shell);
    let mut app = edit_app(&config, &root);
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "terrain" }),
    )
    .expect("terrain");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert_eq!(
        tree(&shell),
        terrain_tree,
        "Terrain shows the layout the exit saved"
    );

    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

/// ADR-14111: a panel closed by its tab button in a floating window reopens in that window's
/// last rectangle, and an override saved on a switch away keeps its floating windows' rectangles.
#[test]
fn a_closed_floating_panel_reopens_at_its_rectangle() {
    let config = unique_dir("floating-slot-config");
    let root = temp_project("floating-slot");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    // One clock for the whole test, across the restart: egui samples time for its animations and
    // asserts it never moves backwards.
    let mut tick = 0u32;
    let mut frame = |shell: &mut EditorShell, world: &mut World, events: Vec<egui::Event>| {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            time: Some(f64::from(tick) / 60.0),
            predicted_dt: 1.0 / 60.0,
            events,
            ..Default::default()
        };
        tick += 1;
        let mut output = ctx.run_ui(raw, |ui| shell.ui(ui, world, None));
        output.textures_delta.clear();
    };
    fn settle(
        frame: &mut impl FnMut(&mut EditorShell, &mut World, Vec<egui::Event>),
        shell: &mut EditorShell,
        world: &mut World,
    ) {
        for _ in 0..4 {
            frame(shell, world, Vec::new());
        }
    }
    let floated = json!({
        "format_version": 4,
        "root": { "Tabs": { "tabs": ["viewport", "content"], "active": 0 } },
        "known_panels": editor_layout::BUILT_IN_PANELS.iter().map(|p| p.id()).collect::<Vec<_>>(),
        "floating": [{ "tabs": ["outliner"], "active": 0, "rect": [680.0, 0.0, 300.0, 180.0] }],
    });
    let outliner_window = |shell: &EditorShell| -> (f32, f32, f32, f32) {
        let floating = shell.layout().floating;
        assert_eq!(floating.len(), 1, "{floating:?}");
        assert_eq!(floating[0].tabs, ["outliner"]);
        floating[0].rect.expect("drawn")
    };

    // Float the Outliner at a set rectangle, then close it by its tab's button.
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "layout": floated }),
    )
    .expect("float the Outliner");
    settle(&mut frame, &mut shell, app.world_mut());
    let before = outliner_window(&shell);
    // Clear of the viewport's overlay groups, which draw above floating dock windows.
    near("the set rectangle", before, (680.0, 0.0, 300.0, 180.0), 2.0);
    let strips = app.world().resource::<workspaces::TabStrips>().clone();
    let tab = strips.rect(Panel::Outliner).expect("the floating tab drew");
    // egui_dock centers the close button on the tab's trailing end.
    let close = egui::pos2(
        tab.right() - 24.0_f32.min(strips.bar_height) / 2.0,
        tab.center().y,
    );
    let button = |pressed| egui::Event::PointerButton {
        pos: close,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    frame(
        &mut shell,
        app.world_mut(),
        vec![egui::Event::PointerMoved(close)],
    );
    frame(&mut shell, app.world_mut(), vec![button(true), button(false)]);
    frame(&mut shell, app.world_mut(), Vec::new());
    assert!(
        !tab_ids(&shell).iter().any(|id| id == "outliner"),
        "the button closed the tab: {:?}",
        tab_ids(&shell)
    );
    assert!(shell.layout().floating.is_empty());

    // Reopened from View > Panels: the same rectangle.
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "open": "outliner" }),
    )
    .expect("reopen the Outliner");
    settle(&mut frame, &mut shell, app.world_mut());
    near("reopened", outliner_window(&shell), before, 0.5);

    // Saved on a switch away from Terrain: the override keeps the rectangle, and a restart
    // restores the window there.
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "terrain" }),
    )
    .expect("terrain");
    settle(&mut frame, &mut shell, app.world_mut());
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "layout": floated }),
    )
    .expect("float the Outliner in Terrain");
    settle(&mut frame, &mut shell, app.world_mut());
    let drawn = outliner_window(&shell);
    near(
        "the set rectangle in Terrain",
        drawn,
        (680.0, 0.0, 300.0, 180.0),
        2.0,
    );
    call(app.world_mut(), "editor.workspace_set", json!({ "id": "level" })).expect("level");
    settle(&mut frame, &mut shell, app.world_mut());
    let terrain_file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    assert_eq!(
        saved_layout(&terrain_file).floating[0].rect,
        Some(drawn),
        "the switch-away save keeps the rectangle"
    );
    drop(shell);
    let mut app = edit_app(&config, &root);
    let mut shell = EditorShell::new(None, Some(root.clone()));
    settle(&mut frame, &mut shell, app.world_mut());
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "terrain" }),
    )
    .expect("terrain");
    settle(&mut frame, &mut shell, app.world_mut());
    near("restored after the restart", outliner_window(&shell), drawn, 1.5);

    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

/// ADR-14111: `editor.layout_save { scope: "mode" }` writes a file only while the mode's own
/// workspace is active, and `editor.layout_reset` lists the override file its frame deletes.
#[test]
fn mode_scope_saves_only_on_the_mode_workspace_and_reset_lists_what_it_deletes() {
    let config = unique_dir("mode-scope-config");
    let root = temp_project("mode-scope");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let modes_dir = workspaces::mode_layout_dir(&config);
    let terrain_file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let ws_file = modes_dir.join("ws_materials.editor_layout.ron");
    let scope = |world: &mut World| call_message(world, "editor.layout_save", json!({ "scope": "mode" }));

    // World mode has no per-mode layout: on Level, and on a workspace held in World mode.
    assert_eq!(
        scope(app.world_mut()).expect_err("refused on Level"),
        "World mode has no per-mode layout"
    );
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "terrain", "mode": "world" }),
    )
    .expect("terrain in World mode");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert_eq!(
        scope(app.world_mut()).expect_err("refused in World mode"),
        "World mode has no per-mode layout"
    );
    assert!(!modes_dir.join("world.editor_layout.ron").exists());
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "terrain", "mode": "terrain" }),
    )
    .expect("terrain in Terrain mode again");
    frames(&mut shell, &ctx, app.world_mut(), 2);

    // Another workspace of the mode writes nothing either.
    call(
        app.world_mut(),
        "editor.layout_save_named",
        json!({ "name": "Review", "workspace": true }),
    )
    .expect("save Review");
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "user:Review", "mode": "terrain" }),
    )
    .expect("Review in Terrain mode");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let refused = scope(app.world_mut()).expect_err("refused on a user workspace");
    assert!(refused.contains("`terrain` workspace"), "{refused}");
    assert!(!terrain_file.exists());

    // The mode's own workspace saves.
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "terrain" }),
    )
    .expect("terrain");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let saved = scope(app.world_mut()).expect("saved");
    assert_eq!(saved["saved_to"], json!(terrain_file.display().to_string()));
    assert!(saved_layout(&terrain_file).panel_ids().contains(&"terrain"));

    // The reset lists the file its frame deletes; a second reset has nothing left.
    let reset = call(app.world_mut(), "editor.layout_reset", json!({})).expect("reset");
    assert_eq!(reset["queued"], json!(["reset"]));
    assert_eq!(reset["deletes"], json!([terrain_file.display().to_string()]));
    assert!(terrain_file.is_file(), "the reset applies on its frame");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(!terrain_file.exists());
    assert_eq!(
        call(app.world_mut(), "editor.workspace_list", json!({})).expect("list")["mode_layout_overrides"],
        json!([])
    );
    assert_eq!(
        call(app.world_mut(), "editor.layout_reset", json!({})).expect("reset")["deletes"],
        json!([])
    );

    // A built-in World-mode workspace's own file is listed the same way; Level owns none.
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "materials" }),
    )
    .expect("materials");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({ "open": "problems" }),
    )
    .expect("edit materials");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    call(app.world_mut(), "editor.workspace_set", json!({ "id": "level" })).expect("level");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert!(ws_file.is_file(), "the Materials workspace wrote its own file");
    assert_eq!(
        call(app.world_mut(), "editor.layout_reset", json!({})).expect("reset")["deletes"],
        json!([]),
        "Level owns no override file"
    );
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({ "id": "materials" }),
    )
    .expect("materials");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert_eq!(
        call(app.world_mut(), "editor.layout_reset", json!({})).expect("reset")["deletes"],
        json!([ws_file.display().to_string()])
    );
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(!ws_file.exists());
    // A reset dock is unedited: the switch away writes nothing back.
    call(app.world_mut(), "editor.workspace_set", json!({ "id": "level" })).expect("level");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert!(!ws_file.exists(), "the reset layout wrote an override");

    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

/// ADR-14111: the pane operations take `utility:<id>` like a built-in panel id: open, hide,
/// replace, join and swap.
#[test]
fn utility_panel_ids_work_in_pane_operations() {
    use regia_editor::utility_panel::STARTER_ID;

    let config = unique_dir("utility-panes-config");
    let root = temp_project("utility-panes");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let starter = format!("utility:{STARTER_ID}");
    call(
        app.world_mut(),
        "editor.utility_panels",
        json!({ "op": "open", "id": STARTER_ID }),
    )
    .expect("open the starter panel");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert!(tab_ids(&shell).contains(&starter), "{:?}", tab_ids(&shell));

    // Hide and open by id.
    call(app.world_mut(), "editor.layout_apply", json!({ "hide": starter })).expect("hide");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(!tab_ids(&shell).contains(&starter));
    call(app.world_mut(), "editor.layout_apply", json!({ "open": starter })).expect("open");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert!(tab_ids(&shell).contains(&starter));

    // A layout puts the tab in a group of its own, left of the viewport group.
    let panes = json!({
        "format_version": 4,
        "root": {
            "Split": {
                "axis": "Horizontal",
                "fraction": 0.3,
                "first": { "Tabs": { "tabs": [starter], "active": 0 } },
                "second": { "Tabs": { "tabs": ["viewport", "outliner"], "active": 0 } }
            }
        },
        "known_panels": editor_layout::BUILT_IN_PANELS.iter().map(|p| p.id()).collect::<Vec<_>>(),
    });
    call(app.world_mut(), "editor.layout_apply", json!({ "layout": panes })).expect("layout");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert_eq!(tab_ids(&shell), [starter.as_str(), "viewport", "outliner"]);

    // Replace: the Inspector takes the utility tab's place; the tab comes back beside it.
    call(
        app.world_mut(),
        "editor.panel_replace",
        json!({ "to": "inspector", "from": starter }),
    )
    .expect("replace the utility tab");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(tab_ids(&shell), ["inspector", "viewport", "outliner"]);
    call(
        app.world_mut(),
        "editor.panel_replace",
        json!({ "to": starter, "near": "inspector" }),
    )
    .expect("add the utility tab back");
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(
        tab_ids(&shell),
        ["inspector", starter.as_str(), "viewport", "outliner"]
    );

    // Join: the utility tab's whole group merges into the viewport group.
    let joined = call(
        app.world_mut(),
        "editor.layout_join",
        json!({ "from": starter, "into": "viewport" }),
    )
    .expect("join");
    assert_eq!(joined["queued"], json!({ "from": starter, "into": "viewport" }));
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(
        tab_ids(&shell),
        ["viewport", "outliner", "inspector", starter.as_str()]
    );

    // Swap: the two groups trade their tabs.
    call(app.world_mut(), "editor.layout_apply", json!({ "layout": panes })).expect("layout");
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let swapped = call(
        app.world_mut(),
        "editor.layout_swap",
        json!({ "from": starter, "with": "outliner" }),
    )
    .expect("swap");
    assert_eq!(swapped["queued"], json!({ "from": starter, "with": "outliner" }));
    frames(&mut shell, &ctx, app.world_mut(), 1);
    assert_eq!(tab_ids(&shell), ["viewport", "outliner", starter.as_str()]);

    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn reselecting_full_preserves_a_pending_layout_edit() {
    let config = unique_dir("profile-preserve-config");
    let root = temp_project("profile-preserve");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.layout_apply", json!({"hide":"layers"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert!(!tab_ids(&shell).iter().any(|id| id == "layers"));
    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({"name":"Full"}),
    )
    .unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert!(!tab_ids(&shell).iter().any(|id| id == "layers"));
    shell.save_layout_on_exit(app.world());
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let exists = file.is_file();
    let saved = exists.then(|| saved_layout(&file));
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert!(exists, "reselecting Full discarded the pending layout edit");
    assert!(!saved.unwrap().panel_ids().contains(&"layers"));
}

#[test]
fn a_switch_and_swap_in_one_frame_preserves_the_swap() {
    let config = unique_dir("queued-edit-config");
    let root = temp_project("queued-edit");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    call(
        app.world_mut(),
        "editor.layout_swap",
        json!({"from":"outliner", "with":"inspector"}),
    )
    .unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let doc = shell.layout();
    assert_eq!(
        doc.panel_ids().first().copied(),
        Some("inspector"),
        "the swap applied"
    );
    shell.save_layout_on_exit(app.world());
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let exists = file.is_file();
    let saved = exists.then(|| saved_layout(&file));
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert!(exists, "settling the baseline discarded the queued swap");
    assert_eq!(saved.unwrap().root, doc.root);
}

#[test]
fn legacy_modeling_override_is_still_readable() {
    let config = unique_dir("legacy-modeling-config");
    let root = temp_project("legacy-modeling");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Modeling);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let dock = egui_dock::DockState::new(vec![Panel::Viewport, Panel::Outliner]);
    editor_layout::write_layout_file(&file, &LayoutDoc::from_dock(&dock)).unwrap();
    let original_file = std::fs::read_to_string(&file).unwrap();
    call(
        app.world_mut(),
        "editor.workspace_set",
        json!({"id":"materials", "mode":"modeling"}),
    )
    .unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let ids = tab_ids(&shell);
    assert_eq!(
        ids,
        ["viewport", "outliner"],
        "the legacy Modeling file was ignored"
    );
    assert_eq!(
        call(app.world_mut(), "editor.layout_save", json!({"scope":"mode"})).unwrap_err(),
        "bad_scope"
    );
    call(app.world_mut(), "editor.layout_apply", json!({"hide":"outliner"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 1);
    shell.save_layout_on_exit(app.world());
    let after = std::fs::read_to_string(&file).unwrap();
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(after, original_file, "the legacy override was overwritten");
}

#[test]
fn reset_after_a_queued_switch_names_the_file_it_removes() {
    let config = unique_dir("reset-order-config");
    let root = temp_project("reset-order");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.layout_save", json!({"scope":"mode"})).unwrap();
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"materials"})).unwrap();
    let reset = call(app.world_mut(), "editor.layout_reset", json!({})).unwrap();
    assert_eq!(reset["deletes"], json!([file.display().to_string()]));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let exists = file.exists();
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert!(!exists, "the reset must remove the file it named");
}

#[test]
fn rect_only_edits_are_saved() {
    let config = unique_dir("floating-edit-config");
    let root = temp_project("floating-edit");
    let mut app = edit_app(&config, &root);
    let mut dock = editor_layout::default_dock();
    let mut views = workspaces::DockViews::default();
    views.sync_startup_mode(&mut dock, app.world_mut());
    views
        .apply(
            &mut dock,
            app.world_mut(),
            workspaces::ViewRequest::SetWorkspace("terrain".to_owned()),
        )
        .unwrap();
    let _ = dock.remove_tab(dock.find_tab(&Panel::Outliner).unwrap());
    let surface = dock.add_window(vec![Panel::Outliner]);
    let mut rects = editor_layout::WindowRects::new();
    rects.insert(surface.0, (100.0, 100.0, 300.0, 200.0));
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    editor_layout::write_layout_file(&file, &LayoutDoc::from_dock_with(&dock, &rects)).unwrap();
    views.note_baseline(&dock);
    rects.insert(surface.0, (200.0, 150.0, 300.0, 200.0));
    views.save_mode_layout_on_exit(&dock, &rects, app.world());
    let saved = saved_layout(&file).floating[0].rect;
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(
        saved,
        Some((200.0, 150.0, 300.0, 200.0)),
        "rectangle-only move was discarded"
    );
}

#[test]
fn extras_fingerprint_tracks_transient_split_geometry() {
    let mut dock = egui_dock::DockState::new(vec![Panel::Viewport]);
    dock.main_surface_mut().split_right(
        egui_dock::NodeIndex::root(),
        0.3,
        vec![Panel::GameView(regia_editor::pie_process::ProcessRole::Server)],
    );
    let saved = editor_layout::dock_fingerprint(&dock);
    let extra = editor_layout::dock_extras_fingerprint(&dock);
    let doc = LayoutDoc::from_dock(&dock);
    match &mut dock.main_surface_mut()[egui_dock::NodeIndex::root()] {
        egui_dock::Node::Horizontal(split) => split.fraction = 0.6,
        _ => panic!("horizontal split"),
    }
    assert_eq!(
        doc,
        LayoutDoc::from_dock(&dock),
        "a transient split is absent from the saved layout"
    );
    assert_eq!(saved, editor_layout::dock_fingerprint(&dock));
    assert_ne!(
        extra,
        editor_layout::dock_extras_fingerprint(&dock),
        "neither hash detected the resized split"
    );
}

#[test]
fn closing_a_maximized_tab_edits_the_saved_dock() {
    let config = unique_dir("maximize-close-config");
    let root = temp_project("maximize-close");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    let draw = |shell: &mut EditorShell, world: &mut World, events: Vec<egui::Event>| {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                events,
                ..Default::default()
            },
            |ui| shell.ui(ui, world, None),
        );
        output.textures_delta.clear();
    };
    draw(&mut shell, app.world_mut(), vec![]);
    draw(&mut shell, app.world_mut(), vec![]);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    draw(&mut shell, app.world_mut(), vec![]);
    draw(&mut shell, app.world_mut(), vec![]);
    call(
        app.world_mut(),
        "editor.maximize_panel",
        json!({"panel":"outliner"}),
    )
    .unwrap();
    draw(&mut shell, app.world_mut(), vec![]);
    draw(&mut shell, app.world_mut(), vec![]);
    let strips = app.world().resource::<workspaces::TabStrips>().clone();
    let tab = strips.rect(Panel::Outliner).unwrap();
    let close = egui::pos2(
        tab.right() - 24.0_f32.min(strips.bar_height) / 2.0,
        tab.center().y,
    );
    draw(
        &mut shell,
        app.world_mut(),
        vec![egui::Event::PointerMoved(close)],
    );
    draw(
        &mut shell,
        app.world_mut(),
        [true, false]
            .into_iter()
            .map(|pressed| egui::Event::PointerButton {
                pos: close,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            })
            .collect(),
    );
    draw(&mut shell, app.world_mut(), vec![]);
    draw(&mut shell, app.world_mut(), vec![]);
    let overflow = call(app.world_mut(), "editor.tab_overflow", json!({})).unwrap();
    let open: Vec<&str> = overflow["groups"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|group| group["tabs"].as_array().unwrap().iter())
        .filter_map(Value::as_str)
        .collect();
    assert!(
        !open.contains(&"outliner"),
        "the tab's button did not close it: {overflow}"
    );
    let saved_ids = tab_ids(&shell);
    shell.save_layout_on_exit(app.world());
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let exists = file.is_file();
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert!(
        !saved_ids.iter().any(|id| id == "outliner"),
        "the saved dock still contains the closed maximized tab"
    );
    assert!(exists, "closing a maximized tab was not an edit");
}

#[test]
fn maximize_alone_is_not_an_edit_but_hide_after_it_is() {
    let config = unique_dir("maximize-hide-config");
    let root = temp_project("maximize-hide");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.maximize_panel",
        json!({"panel":"outliner"}),
    )
    .unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    shell.save_layout_on_exit(app.world());
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    assert!(!file.exists(), "maximize alone wrote an override");
    call(app.world_mut(), "editor.layout_apply", json!({"hide":"outliner"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    shell.save_layout_on_exit(app.world());
    let doc = saved_layout(&file);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert!(
        !doc.panel_ids().contains(&"outliner"),
        "hiding from maximize was not recorded"
    );
}

#[test]
fn profile_changes_keep_manual_edits_and_restore_temporarily_hidden_panels() {
    let config = unique_dir("profile-edits-config");
    let root = temp_project("profile-edits");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.layout_apply", json!({"hide":"layers"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 1);
    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({"name":"UI only"}),
    )
    .unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert!(!tab_ids(&shell).iter().any(|id| id == "terrain"));
    shell.save_layout_on_exit(app.world());
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let saved = saved_layout(&file);
    assert!(!saved.panel_ids().contains(&"layers"));
    assert!(
        saved.panel_ids().contains(&"terrain"),
        "profile hiding became a saved close"
    );
    drop(shell);
    let mut app = edit_app(&config, &root);
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({"name":"Full"}),
    )
    .unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let ids = tab_ids(&shell);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert!(!ids.iter().any(|id| id == "layers"));
    assert!(ids.iter().any(|id| id == "terrain"));
}

#[test]
fn a_profile_hidden_floating_stack_keeps_its_pending_rectangle() {
    let config = unique_dir("hidden-floating-config");
    let root = temp_project("hidden-floating");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({"layout": {
            "format_version":4,
            "root":{"Tabs":{"tabs":["viewport","outliner"],"active":0}},
            "known_panels":editor_layout::BUILT_IN_PANELS.iter().map(|p| p.id()).collect::<Vec<_>>(),
            "floating":[{"tabs":["terrain","anim_graph"],"active":0,"rect":[680.0,0.0,300.0,180.0]}]
        }}),
    )
    .unwrap();
    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({"name":"UI only"}),
    )
    .unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert!(shell.layout().floating.is_empty());
    shell.save_layout_on_exit(app.world());
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let doc = saved_layout(&file);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(doc.floating.len(), 1);
    assert_eq!(doc.floating[0].tabs, ["terrain", "anim_graph"]);
    assert_eq!(doc.floating[0].rect, Some((680.0, 0.0, 300.0, 180.0)));
}

#[test]
fn explicit_mode_save_keeps_profile_hidden_panels_in_their_slots() {
    let config = unique_dir("mode-save-profile-config");
    let root = temp_project("mode-save-profile");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let original = shell.layout();
    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({"name":"UI only"}),
    )
    .unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    assert!(!shell.layout().panel_ids().contains(&"terrain"));
    call(app.world_mut(), "editor.layout_save", json!({"scope":"mode"})).unwrap();
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let saved = saved_layout(&file);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert!(
        saved.panel_ids().contains(&"terrain"),
        "an explicit save persisted profile hiding"
    );
    let (restored, _) = original.to_dock().unwrap();
    let (saved_dock, _) = saved.to_dock().unwrap();
    assert_eq!(
        editor_layout::dock_fingerprint(&restored),
        editor_layout::dock_fingerprint(&saved_dock)
    );
}

#[test]
fn loading_a_floating_workspace_does_not_write_an_unedited_override() {
    let config = unique_dir("floating-baseline-config");
    let root = temp_project("floating-baseline");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let doc: LayoutDoc = serde_json::from_value(json!({
        "format_version":4,
        "root":{"Tabs":{"tabs":["viewport","content"],"active":0}},
        "known_panels":editor_layout::BUILT_IN_PANELS.iter().map(|p| p.id()).collect::<Vec<_>>(),
        "floating":[{"tabs":["outliner"],"active":0,"rect":[680.0,0.0,300.0,180.0]}]
    }))
    .unwrap();
    editor_layout::write_layout_file(&file, &doc).unwrap();
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 4);
    assert_eq!(shell.layout().floating.len(), 1);
    std::fs::remove_file(&file).unwrap();
    shell.save_layout_on_exit(app.world());
    let written = file.exists();
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert!(
        !written,
        "settling a restored floating window counted as a user edit"
    );
}

#[test]
fn queued_workspace_edits_keep_each_workspaces_floating_rectangles() {
    use workspaces::ViewRequest;
    let config = unique_dir("queued-floating-config");
    let root = temp_project("queued-floating");
    let mut app = edit_app(&config, &root);
    let world = app.world_mut();
    let mut views = workspaces::DockViews::default();
    let mut dock = editor_layout::default_dock();
    views.sync_startup_mode(&mut dock, world);
    let mut rects = editor_layout::WindowRects::new();
    views
        .apply_with_rects(
            &mut dock,
            &rects,
            world,
            ViewRequest::SetWorkspace("terrain".into()),
        )
        .unwrap();
    let _ = dock.remove_tab(dock.find_tab(&Panel::Outliner).unwrap());
    let window = dock.add_window(vec![Panel::Outliner]);
    let terrain_rect = (100.0, 120.0, 300.0, 200.0);
    rects.insert(window.0, terrain_rect);
    views
        .apply_with_rects(
            &mut dock,
            &rects,
            world,
            ViewRequest::SetWorkspace("animation".into()),
        )
        .unwrap();
    let _ = dock.remove_tab(dock.find_tab(&Panel::Outliner).unwrap());
    let window = dock.add_window(vec![Panel::Outliner]);
    rects.clear();
    rects.insert(window.0, (500.0, 300.0, 320.0, 220.0));
    workspaces::ViewRequests::push(world, ViewRequest::SetWorkspace("terrain".into()));
    workspaces::ViewRequests::push(
        world,
        ViewRequest::Replace {
            from: Panel::Outliner,
            to: Panel::Instance(regia_editor::shell::InstancedPanel::Outliner, 1),
        },
    );
    workspaces::ViewRequests::push(world, ViewRequest::SetWorkspace("level".into()));
    views.apply_requests_with_rects(&mut dock, &rects, world);
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let saved = saved_layout(&file);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(saved.floating[0].tabs, ["outliner#1"]);
    assert_eq!(saved.floating[0].rect, Some(terrain_rect));
}

#[test]
fn restoring_a_floating_stack_updates_its_first_tab_placement_key() {
    let seed: LayoutDoc = serde_json::from_value(json!({
        "format_version": 4,
        "root": {"Tabs": {"tabs": ["viewport"], "active": 0}},
        "known_panels": editor_layout::BUILT_IN_PANELS.iter().map(|p| p.id()).collect::<Vec<_>>(),
        "floating": [{"tabs": ["terrain"], "active": 0, "rect": [500.0,300.0,320.0,220.0]}]
    }))
    .unwrap();
    let _ = seed.to_dock().unwrap();
    let mut dock = egui_dock::DockState::new(vec![Panel::Viewport]);
    let window = dock.add_window(vec![Panel::Terrain, Panel::Biome]);
    let rect = (100.0, 120.0, 300.0, 200.0);
    let mut positions = editor_layout::WindowRects::new();
    positions.insert(window.0, rect);
    let first = workspaces::capture_hidden_slot(&dock, &positions, Panel::Terrain).unwrap();
    let _ = dock.remove_tab(dock.find_tab(&Panel::Terrain).unwrap());
    let last = workspaces::capture_hidden_slot(&dock, &positions, Panel::Biome).unwrap();
    let _ = dock.remove_tab(dock.find_tab(&Panel::Biome).unwrap());
    assert!(workspaces::restore_hidden_slot(
        &mut dock,
        Panel::Biome,
        &last,
        false
    ));
    assert!(workspaces::restore_hidden_slot(
        &mut dock,
        Panel::Terrain,
        &first,
        false
    ));
    let restored = editor_layout::take_restored_rect(Panel::Terrain);
    let _ = editor_layout::take_restored_rect(Panel::Biome);
    assert_eq!(
        restored,
        Some(rect),
        "the first tab kept another window's old placement"
    );
}

#[test]
fn utility_title_changes_refresh_extras_without_becoming_layout_edits() {
    let before = egui_dock::DockState::new(vec![Panel::UtilityPanel("test/tool", "Original")]);
    let after = egui_dock::DockState::new(vec![Panel::UtilityPanel("test/tool", "Renamed")]);
    assert_eq!(
        editor_layout::dock_fingerprint(&before),
        editor_layout::dock_fingerprint(&after)
    );
    assert_ne!(
        editor_layout::dock_extras_fingerprint(&before),
        editor_layout::dock_extras_fingerprint(&after)
    );
}

#[test]
fn an_applied_layout_keeps_its_rectangles_on_a_switch_before_draw() {
    let config = unique_dir("applied-rect-config");
    let root = temp_project("applied-rect");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.layout_apply",
        json!({"layout": {
            "format_version":4,
            "root":{"Tabs":{"tabs":["viewport","content"],"active":0}},
            "known_panels":editor_layout::BUILT_IN_PANELS.iter().map(|p| p.id()).collect::<Vec<_>>(),
            "floating":[{"tabs":["outliner"],"active":0,"rect":[680.0,0.0,300.0,180.0]}]
        }}),
    )
    .unwrap();
    call(app.world_mut(), "editor.workspace_set", json!({"id":"level"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 1);
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    let saved = saved_layout(&file);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(saved.floating[0].rect, Some((680.0, 0.0, 300.0, 180.0)));
}

#[test]
fn replacing_a_layout_refreshes_profile_slots_and_hidden_only_mode_saves() {
    let config = unique_dir("replace-hidden-config");
    let root = temp_project("replace-hidden");
    let mut app = edit_app(&config, &root);
    let ctx = egui::Context::default();
    let mut shell = EditorShell::new(None, Some(root.clone()));
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(app.world_mut(), "editor.workspace_set", json!({"id":"terrain"})).unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({"name":"UI only"}),
    )
    .unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let file = workspaces::mode_layout_path(&config, workspaces::EditorMode::Terrain);
    for (panel, rect) in [
        ("terrain", [680.0, 0.0, 300.0, 180.0]),
        ("anim_graph", [700.0, 20.0, 280.0, 160.0]),
    ] {
        call(
            app.world_mut(),
            "editor.layout_apply",
            json!({"layout": {
                "format_version":4,
                "root":{"Tabs":{"tabs":["viewport","outliner"],"active":0}},
                "known_panels":editor_layout::BUILT_IN_PANELS.iter().map(|p| p.id()).collect::<Vec<_>>(),
                "floating":[{"tabs":[panel],"active":0,"rect":rect}]
            }}),
        )
        .unwrap();
        frames(&mut shell, &ctx, app.world_mut(), 2);
        assert!(
            shell.layout().floating.is_empty(),
            "replacement bypassed the active profile"
        );
        call(app.world_mut(), "editor.layout_save", json!({"scope":"mode"})).unwrap();
        let saved = saved_layout(&file);
        assert_eq!(saved.floating.len(), 1);
        assert_eq!(saved.floating[0].tabs, [panel]);
        assert_eq!(saved.floating[0].rect, Some((rect[0], rect[1], rect[2], rect[3])));
    }
    call(
        app.world_mut(),
        "editor.feature_profile_set",
        json!({"name":"Full"}),
    )
    .unwrap();
    frames(&mut shell, &ctx, app.world_mut(), 2);
    let shown = shell.layout();
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(shown.floating.len(), 1);
    assert_eq!(shown.floating[0].tabs, ["anim_graph"]);
}
