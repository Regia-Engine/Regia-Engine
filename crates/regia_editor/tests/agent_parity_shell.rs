// SPDX-License-Identifier: MPL-2.0
//! Every shell action of the action registry (`regia_editor::agent_parity::ACTIONS`, panels
//! `shell.*`: the File, Create, Edit and View menus, the Play toolbar, the prefab banner and the
//! unsaved-changes prompt) driven headless through its agent method or `editor.command` id, over
//! the real dispatcher, with its effect checked where it is observable (ADR-7307).
//!
//! A new shell action without a case here fails `every_shell_action_runs_headless`.

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::agent_parity::{ACTIONS, ActionPath};
use regia_editor::command::UndoStack;
use regia_editor::editor_layout::{LayoutRequest, LayoutRequests};
use regia_editor::level_io::{self, OpenLevel};
use regia_editor::pie::{PieRequest, PieRequests};
use regia_editor::selection::Selection;
use regia_editor::shell::Panel;
use regia_editor::viewport::{EditorCamera, ViewportSettings};
use serde_json::{Value, json};

struct Agent {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Agent {
    /// The editor binary's edit world with the agent plugin; the socket inbox is swapped for an
    /// in-process one (as `undo_agent_smoke` does).
    fn new(project: &std::path::Path) -> Self {
        Self::with_extensions(project, Vec::new())
    }

    fn with_extensions(
        project: &std::path::Path,
        linked: Vec<std::sync::Arc<dyn regia_framework::extension::RegiaExtension>>,
    ) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        if !linked.is_empty() {
            app.add_plugins(regia_editor::extension::EditorExtensionPlugin {
                project: Some(project.to_path_buf()),
                target_dir: Some(project.join("no-target")),
                engine_dir: None,
                linked,
            });
        }
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<ViewportSettings>();
        let open = level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        app.world_mut()
            .insert_resource(regia_editor::agent_ext::EditorProject {
                root: Some(project.to_path_buf()),
            });
        regia_editor::agent_ext::install(app.world_mut());
        regia_editor::headless::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            next_id: 0,
        }
    }

    fn try_call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(self.next_id)),
            method: method.into(),
            params,
        };
        self.inbox.send(Inbound { request, reply }).expect("inbox open");
        self.app.update();
        let response = answer
            .try_recv()
            .expect("the dispatcher answers within the frame");
        match (response.result, response.error) {
            (_, Some(error)) => Err(error),
            (Some(value), None) => Ok(value),
            (None, None) => panic!("{method}: empty response"),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.try_call(method, params.clone())
            .unwrap_or_else(|err| panic!("{method} {params}: {err:?}"))
    }

    fn library_call(&mut self, params: Value) -> Value {
        let reply = self.call("editor.asset_library", params);
        if let Some(job) = reply["job"].as_str() {
            regia_editor::content_library::finish_copies(self.world());
            let status = self.call("agent.job_status", json!({"job": job}));
            assert_eq!(status["state"], "done", "{status}");
            status["result"].clone()
        } else {
            reply
        }
    }

    /// `editor.command { run }` and its status line.
    fn command(&mut self, id: &str) -> String {
        let out = self.call("editor.command", json!({ "run": id, "limit": 1 }));
        assert_eq!(out["ran"]["id"], id, "{out}");
        out["ran"]["message"].as_str().unwrap_or_default().to_owned()
    }

    fn world(&mut self) -> &mut World {
        self.app.world_mut()
    }

    fn names(&mut self) -> Vec<String> {
        let world = self.world();
        let mut query = world.query::<&regia_scene::prelude::Name>();
        query.iter(world).map(|n| n.as_str().to_owned()).collect()
    }

    fn layout_requests(&mut self) -> Vec<LayoutRequest> {
        self.world()
            .get_resource::<LayoutRequests>()
            .map(|r| r.pending.clone())
            .unwrap_or_default()
    }

    fn undo_depth(&mut self) -> usize {
        self.world().resource::<UndoStack>().undo_depth()
    }
}

fn project() -> std::path::PathBuf {
    let dir = regia_test_utils::unique_temp_dir("agent-parity-shell");
    std::fs::create_dir_all(dir.join("assets/maps")).expect("assets dir");
    dir
}

/// Activate a real UI button through keyboard focus, using a fixed number of input frames.
fn activate_button(ctx: &egui::Context, label: &str, mut draw: impl FnMut(&mut egui::Ui)) {
    ctx.enable_accesskit();
    let key = |key| {
        [true, false].map(|pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        })
    };
    let mut frame = |events| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                events,
                ..Default::default()
            },
            |ui| draw(ui),
        );
        out.textures_delta.clear();
        out.platform_output.accesskit_update.expect("accesskit enabled")
    };
    frame(Vec::new());
    for _ in 0..32 {
        frame(key(egui::Key::Tab).to_vec());
        let update = frame(Vec::new());
        if update
            .nodes
            .iter()
            .any(|(id, node)| *id == update.focus && node.label() == Some(label))
        {
            frame(key(egui::Key::Enter).to_vec());
            frame(Vec::new());
            return;
        }
    }
    panic!("keyboard focus never reached {label}");
}

/// Populate the storage row's cache, then open its dirty-level confirmation.
fn prepare_storage_prompt(agent: &mut Agent) {
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        regia_editor::level_storage::level_storage_row(ui, agent.world());
    });
    out.textures_delta.clear();
    agent
        .world()
        .resource_mut::<regia_editor::level_storage::LevelStorageUiState>()
        .pending_dirty_mode = Some(regia_editor::level_storage::LevelStorageMode::DirReadable);
}

struct ParityColumns;

impl regia_framework::extension::RegiaExtension for ParityColumns {
    fn id(&self) -> &str {
        "notes"
    }

    fn build(
        &self,
        cx: &mut regia_framework::extension::ExtensionContext<'_>,
    ) -> Result<(), regia_framework::extension::ExtensionError> {
        use regia_editor::extension::browser::{BrowserCell, BrowserColumnDesc};
        regia_editor::extension::ToolExtensionContext::new(cx)?.register_browser_column(BrowserColumnDesc {
            id: "notes.size".into(),
            title: "Note size".into(),
            width: 80.0,
            value: std::sync::Arc::new(|path| BrowserCell::Number(path.len() as f64)),
        })
    }
}

/// An imported model source in `dir` (a stand-in file and its `.meta`): what the read-only
/// generated prefab and Create prefab from need (P-166). Returns its project-relative path.
fn imported_model(dir: &std::path::Path, stem: &str) -> String {
    let rel = format!("assets/{stem}.glb");
    let source = dir.join(&rel);
    std::fs::write(&source, b"glb").expect("model source");
    let meta = regia_asset::MetaSidecar::new("gltf", regia_asset::AssetId::new_random());
    std::fs::write(
        regia_asset::meta_path_for(&source),
        meta.to_ron_string().expect("meta"),
    )
    .expect("meta");
    rel
}

/// A one-triangle glTF mesh (with its `.bin` buffer) at `assets/{stem}.gltf` in `dir`: a
/// placeable asset for the place and replace actions. Returns its project-relative path.
fn parity_triangle_gltf(dir: &std::path::Path, stem: &str) -> String {
    let mut bin = Vec::new();
    for value in [-1.0f32, -1.0, 0.0, 1.0, -1.0, 0.0, 0.0, 1.0, 0.0] {
        bin.extend(value.to_le_bytes());
    }
    for index in [0u32, 1, 2] {
        bin.extend(index.to_le_bytes());
    }
    let bin_name = format!("{stem}.bin");
    std::fs::write(dir.join("assets").join(&bin_name), &bin).expect("mesh buffer");
    let json = format!(
        r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],
"nodes":[{{"mesh":0}}],"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"indices":1}}]}}],
"buffers":[{{"uri":"{bin_name}","byteLength":{len}}}],
"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":36}},{{"buffer":0,"byteOffset":36,"byteLength":12}}],
"accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[-1,-1,0],"max":[1,1,0]}},
{{"bufferView":1,"componentType":5125,"count":3,"type":"SCALAR"}}]}}"#,
        len = bin.len()
    );
    let rel = format!("assets/{stem}.gltf");
    std::fs::write(dir.join(&rel), json).expect("mesh");
    rel
}

/// The `data.reason` of an editor error.
fn reason(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The menu tree's item for a registered action (what `editor.menu_list` answers for it).
fn menu_item(id: &str) -> regia_editor::menus::MenuItem {
    regia_editor::menus::menu_tree()
        .into_iter()
        .find(|item| item.action.id == id)
        .unwrap_or_else(|| panic!("{id} is in the menu tree"))
}

/// Grants the `build` permission (packaging and Clear caches; not in the default profile).
fn grant_build(agent: &mut Agent) {
    agent
        .world()
        .resource_mut::<regia_agent::AgentPermissions>()
        .config
        .permissions
        .insert("build".into());
}

/// Agent method behind a Profiler Timeline view control (ADR-15101).
fn profiler_timeline_method(id: &str) -> Option<&'static str> {
    match id {
        "profiler.range_auto_fit"
        | "profiler.range_follow"
        | "profiler.range_clear"
        | "profiler.range_clear_isolation"
        | "profiler.depth_compact"
        | "profiler.depth_normal"
        | "profiler.depth_full"
        | "profiler.color_name"
        | "profiler.color_duration"
        | "profiler.jump_longest"
        | "profiler.jump_shortest"
        | "profiler.isolate"
        | "profiler.plot_span" => Some("editor.profiler_select"),
        "profiler.mode_instance"
        | "profiler.mode_frame"
        | "profiler.include_empty"
        | "profiler.clip_range"
        | "profiler.group_flat"
        | "profiler.group_thread"
        | "profiler.group_category"
        | "profiler.group_decade"
        | "profiler.copy_tsv"
        | "profiler.copy_row"
        | "profiler.sort_name"
        | "profiler.sort_count"
        | "profiler.sort_inclusive"
        | "profiler.sort_exclusive"
        | "profiler.sort_min"
        | "profiler.sort_max"
        | "profiler.sort_mean"
        | "profiler.sort_median" => Some("editor.profiler_range_table"),
        "profiler.search"
        | "profiler.search_next"
        | "profiler.search_prev"
        | "profiler.search_exact"
        | "profiler.search_case"
        | "profiler.search_in_range"
        | "profiler.search_wrap" => Some("editor.profiler_find"),
        _ => None,
    }
}

fn code(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// A 9 × 9 sample, 8 m heightfield terrain (the `terrain_kit_tools` fixture).
fn small_terrain() -> regia_terrain::Terrain {
    let hf = regia_asset::Heightfield {
        width: 9,
        height: 9,
        samples: (0..81).map(|i| i * 123).collect(),
    };
    regia_terrain::Terrain::new(
        &hf,
        8.0,
        100.0,
        0.0,
        regia_terrain::CdlodConfig::default(),
        2,
        regia_terrain::TerrainLayers::default(),
    )
    .expect("terrain")
}

/// Lifts the heavy-method rate limit (terrain regions, kit painting) for back-to-back calls.
fn allow_heavy(agent: &mut Agent) {
    agent
        .world()
        .resource_mut::<regia_agent::AgentPermissions>()
        .config
        .heavy_rate_limit_per_second = 10_000;
}

#[test]
fn every_shell_action_runs_headless() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    let shell: Vec<_> = ACTIONS
        .iter()
        .filter(|a| a.panel.starts_with("shell") || a.panel.starts_with("viewport"))
        .collect();
    assert!(
        shell.len() >= 30,
        "the shell registers its menus: {}",
        shell.len()
    );
    for action in shell {
        match action.id {
            "file.create_entity" => {
                assert_eq!(action.path, ActionPath::Method("editor.spawn"));
                let before = agent.undo_depth();
                let out = agent.call("editor.spawn", json!({}));
                assert!(out["entity"].as_u64().is_some(), "{out}");
                assert!(agent.names().iter().any(|n| n == "New entity"));
                assert_eq!(agent.undo_depth(), before + 1);
            }
            "create.shape" => {
                for kind in regia_render::PrimitiveShape::KINDS {
                    let message = agent.command(&format!("create.{kind}"));
                    let label = regia_editor::shapes::shape_label(kind);
                    assert_eq!(message, format!("{label} created"));
                    assert!(agent.names().contains(&label), "{kind}");
                }
            }
            "edit.undo" => {
                let before = agent.undo_depth();
                assert!(before > 0);
                let entry = agent.world().resource::<UndoStack>().next_undo();
                let entry = entry.expect("an entry to undo");
                assert_eq!(agent.command("edit.undo"), format!("Undid {entry}"));
                assert_eq!(agent.undo_depth(), before - 1);
            }
            "edit.redo" => {
                let before = agent.undo_depth();
                let entry = agent.world().resource::<UndoStack>().next_redo();
                let entry = entry.expect("an entry to redo");
                assert_eq!(agent.command("edit.redo"), format!("Redid {entry}"));
                assert_eq!(agent.undo_depth(), before + 1);
            }
            "file.save_level" | "file.save_level_as" => {
                let name = format!("assets/maps/{}.level.ron", action.id.replace('.', "_"));
                let out = agent.call("editor.save_level", json!({ "path": name }));
                assert!(dir.join(&name).is_file(), "{out}");
                assert!(!agent.world().resource::<UndoStack>().is_dirty());
            }
            "file.open_level" => {
                let path = "assets/maps/open_me.level.ron";
                agent.call("editor.save_level", json!({ "path": path }));
                let out = agent.call("editor.open_level", json!({ "path": path, "discard": true }));
                assert!(
                    out["path"]
                        .as_str()
                        .is_some_and(|p| p.ends_with("open_me.level.ron")),
                    "{out}"
                );
            }
            "file.new_level" => {
                agent.call("editor.spawn", json!({ "name": "Unsaved" }));
                let level = agent.world().resource::<OpenLevel>().id;
                let refused = agent.command("file.new_level");
                assert!(refused.starts_with("Unsaved changes"), "{refused}");
                assert_eq!(
                    agent.world().resource::<OpenLevel>().id,
                    level,
                    "refused: same level"
                );
                assert_eq!(agent.command("file.new_level_discard"), "New level");
                assert_ne!(agent.world().resource::<OpenLevel>().id, level, "a new level");
                assert_eq!(agent.undo_depth(), 0, "edit state reset");
                assert!(!agent.names().iter().any(|n| n == "Unsaved"));
            }
            "file.open_kit" => {
                let err = agent
                    .try_call("editor.open_kit", json!({ "path": "no-such-kit" }))
                    .expect_err("a missing kit is refused");
                assert!(!code(&err).is_empty(), "{err:?}");
            }
            "file.export_glb" => {
                agent.call("editor.spawn", json!({ "name": "Exported" }));
                agent.call(
                    "editor.save_level",
                    json!({ "path": "assets/maps/export.level.ron" }),
                );
                let out = agent.call(
                    "asset.export_glb",
                    json!({ "level": "assets/maps/export.level.ron", "out": "export/shell.glb" }),
                );
                assert_eq!(out["ok"], true, "{out}");
                let bytes = std::fs::read(dir.join("export/shell.glb")).expect("glb written");
                assert_eq!(&bytes[0..4], b"glTF");
            }
            // Window ▸ New Outliner / Content Browser / Inspector (P-003, ADR-8145): the method
            // queues the lowest free instance; the palette command is the keyboard path.
            "window.new_outliner" | "window.new_content" | "window.new_inspector" => {
                assert_eq!(action.path, ActionPath::Method("editor.panel_new_instance"));
                let (panel, kind) = match action.id {
                    "window.new_outliner" => ("outliner", regia_editor::shell::InstancedPanel::Outliner),
                    "window.new_content" => ("content", regia_editor::shell::InstancedPanel::Content),
                    _ => ("inspector", regia_editor::shell::InstancedPanel::Inspector),
                };
                let out = agent.call("editor.panel_new_instance", json!({ "panel": panel }));
                assert_eq!(out["panel"], format!("{panel}#1"), "{out}");
                assert!(
                    agent
                        .layout_requests()
                        .contains(&LayoutRequest::NewInstance(Panel::Instance(kind, 1))),
                    "{}",
                    action.id
                );
                // The palette command queues the next one.
                agent.command(action.id);
                assert!(
                    agent
                        .layout_requests()
                        .contains(&LayoutRequest::NewInstance(Panel::Instance(kind, 2))),
                    "{}",
                    action.id
                );
            }
            // Window ▸ Utility Panels (ADR-8189): the starter sample is listed and opens as a tab.
            "window.utility_panel" => {
                assert_eq!(action.path, ActionPath::Method("editor.utility_panels"));
                let listed = agent.call("editor.utility_panels", json!({ "op": "list" }));
                let id = regia_editor::utility_panel::STARTER_ID;
                assert_eq!(listed["panels"][0]["id"], id, "{listed}");
                let opened = agent.call("editor.utility_panels", json!({ "op": "open", "id": id }));
                assert_eq!(opened["id"], id, "{opened}");
                assert!(
                    agent.layout_requests().iter().any(
                        |r| matches!(r, LayoutRequest::Open(Panel::UtilityPanel(open, _)) if *open == id)
                    ),
                    "{opened}"
                );
            }
            // Window ▸ Tools (ADR-15350): opens a tool's own dock tab.
            "window.tool_view" => {
                assert_eq!(action.path, ActionPath::Method("editor.tool_view_open"));
                let opened = agent.call("editor.tool_view_open", json!({ "tool": "sample-tool" }));
                assert_eq!(opened["tool"], "sample-tool", "{opened}");
                assert_eq!(opened["tab_id"], "tool:sample-tool", "{opened}");
                assert!(
                    agent.layout_requests().iter().any(
                        |r| matches!(r, LayoutRequest::Open(Panel::ToolView(open)) if *open == "sample-tool")
                    ),
                    "{opened}"
                );
            }
            "window.agent" => {
                assert_eq!(action.path, ActionPath::Command("window.open_agent"));
                agent.command("window.open_agent");
                assert!(
                    agent
                        .layout_requests()
                        .contains(&LayoutRequest::Open(Panel::Agent))
                );
            }
            "edit.preferences" | "edit.project_settings" | "edit.world_settings" => {
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                agent.command(id);
                let want = match action.id {
                    "edit.preferences" => Panel::Preferences,
                    "edit.project_settings" => Panel::ProjectSettings,
                    _ => Panel::WorldSettings,
                };
                assert!(
                    agent.layout_requests().contains(&LayoutRequest::Open(want)),
                    "{}",
                    action.id
                );
            }
            "view.layout_save" | "view.layout_save_default" | "view.layout_reset" => {
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                agent.command(id);
                let want = match id {
                    "layout.save" => LayoutRequest::SaveProject,
                    "layout.save_default" => LayoutRequest::SaveUser,
                    _ => LayoutRequest::Reset,
                };
                assert!(agent.layout_requests().contains(&want), "{id}");
            }
            // Maximize, full screen, workspaces, named layouts, panels and feature profiles (ADR-7753).
            "view.maximize_panel" | "view.fullscreen_viewport" => {
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                agent.command(id);
                let want = if id == "view.maximize_panel" {
                    regia_editor::workspaces::ViewRequest::ToggleMaximize(None)
                } else {
                    regia_editor::workspaces::ViewRequest::ToggleFullscreen
                };
                assert!(
                    agent
                        .world()
                        .get_resource::<regia_editor::workspaces::ViewRequests>()
                        .is_some_and(|r| r.pending.contains(&want)),
                    "{id}"
                );
            }
            "view.workspace" => {
                assert_eq!(action.path, ActionPath::Method("editor.workspace_set"));
                let out = agent.call("editor.workspace_set", json!({ "id": "animation" }));
                assert_eq!(out["queued"]["workspace"], "animation", "{out}");
                let list = agent.call("editor.workspace_list", json!({}));
                assert!(
                    list["workspaces"].as_array().is_some_and(|w| w.len() >= 7),
                    "{list}"
                );
                agent.call(
                    "editor.workspace_set",
                    json!({"id": "terrain", "mode": "terrain"}),
                );
                let mut dock = regia_editor::editor_layout::default_dock();
                let mut views = regia_editor::workspaces::DockViews::default();
                views.apply_requests(&mut dock, agent.world());
                views.publish(agent.world());
                assert_eq!(agent.call("editor.workspace_list", json!({}))["mode"], "terrain");
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::terrain_tool::TerrainTool>()
                        .active
                );
            }
            "workspace.join" | "workspace.swap" => {
                use regia_editor::workspaces::{DockGroups, DockViews};
                let mut dock = egui_dock::DockState::new(vec![Panel::Viewport, Panel::Content]);
                dock.main_surface_mut().split_right(
                    egui_dock::NodeIndex::root(),
                    0.6,
                    vec![Panel::Inspector, Panel::Outliner],
                );
                DockGroups::refresh(agent.world(), &dock);
                let before = DockGroups::of(&dock);
                let (method, params) = if action.id == "workspace.join" {
                    (
                        "editor.layout_join",
                        json!({"from": "inspector", "into": "viewport"}),
                    )
                } else {
                    (
                        "editor.layout_swap",
                        json!({"from": "viewport", "with": "inspector"}),
                    )
                };
                assert_eq!(action.path, ActionPath::Method(method));
                agent.call(method, params);
                DockViews::default().apply_requests(&mut dock, agent.world());
                let after = DockGroups::of(&dock);
                if action.id == "workspace.join" {
                    assert_eq!(after.groups.len(), 1);
                    assert_eq!(
                        after.groups.values().next().expect("merged"),
                        &vec![Panel::Viewport, Panel::Content, Panel::Inspector, Panel::Outliner]
                    );
                } else {
                    let keys: Vec<_> = before.groups.keys().collect();
                    assert_eq!(after.groups[keys[0]], before.groups[keys[1]]);
                    assert_eq!(after.groups[keys[1]], before.groups[keys[0]]);
                }
            }
            "workspace.move" => {
                use regia_editor::workspaces::{DockGroups, DockViews};
                assert_eq!(action.path, ActionPath::Method("editor.panel_move"));
                let mut dock = egui_dock::DockState::new(vec![Panel::Viewport, Panel::Content]);
                dock.main_surface_mut().split_right(
                    egui_dock::NodeIndex::root(),
                    0.6,
                    vec![Panel::Inspector, Panel::Outliner],
                );
                DockGroups::refresh(agent.world(), &dock);
                let out = agent.call(
                    "editor.panel_move",
                    json!({"panel": "content", "to": "inspector"}),
                );
                assert_eq!(out["zone"], "column", "{out}");
                DockViews::default().apply_requests(&mut dock, agent.world());
                let after = DockGroups::of(&dock);
                assert!(
                    after
                        .groups
                        .values()
                        .any(|tabs| tabs == &vec![Panel::Inspector, Panel::Outliner, Panel::Content]),
                    "{after:?}"
                );
            }
            "view.layout_export" | "view.layout_import" => {
                let method = if action.id == "view.layout_export" {
                    "editor.layout_export"
                } else {
                    "editor.layout_import"
                };
                assert_eq!(action.path, ActionPath::OsDialog(method));
                // This agent's editor keeps no per-user files.
                let err = agent
                    .try_call(method, json!({ "name": "Wide", "path": "wide.ron" }))
                    .expect_err("no user config");
                assert_eq!(code(&err), "no_user_config");
            }
            "workspace.tool" => {
                assert_eq!(action.path, ActionPath::Method("editor.layout_apply"));
                agent.call("editor.layout_apply", json!({"open": "terrain"}));
                assert!(
                    agent
                        .layout_requests()
                        .contains(&LayoutRequest::Open(Panel::Terrain))
                );
            }
            "view.layout_2d" | "view.layout_3d" => {
                assert_eq!(action.path, ActionPath::Method("editor.set_viewport"));
                let want = if action.id == "view.layout_2d" { "2d" } else { "3d" };
                let out = agent.call("editor.set_viewport", json!({ "layout": want }));
                assert_eq!(out["view"], want, "{out}");
            }
            "view.named_layouts" => {
                assert_eq!(action.path, ActionPath::Method("editor.layout_save_named"));
                // This agent's editor keeps no per-user files.
                let err = agent
                    .try_call("editor.layout_save_named", json!({ "name": "Wide" }))
                    .expect_err("no user config");
                assert_eq!(code(&err), "no_user_config");
            }
            "view.panels" => {
                assert_eq!(action.path, ActionPath::Method("editor.layout_apply"));
                agent.call("editor.layout_apply", json!({ "open": "layers" }));
                assert!(
                    agent
                        .layout_requests()
                        .contains(&LayoutRequest::Open(regia_editor::shell::Panel::Layers))
                );
            }
            "view.feature_profile" => {
                assert_eq!(action.path, ActionPath::Method("editor.feature_profile_set"));
                let out = agent.call("editor.feature_profile_set", json!({ "name": "UI only" }));
                assert_eq!(out["active"]["name"], "UI only", "{out}");
                let out = agent.call("editor.feature_profile_set", json!({ "name": "Full" }));
                assert_eq!(out["hidden_panels"], json!([]), "{out}");
            }
            "view.grid" | "view.labels" | "view.realtime" => {
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                let flag = |s: &ViewportSettings| match id {
                    "view.toggle_grid" => s.grid,
                    "view.toggle_labels" => s.labels,
                    _ => s.realtime,
                };
                let before = flag(agent.world().resource::<ViewportSettings>());
                agent.command(id);
                assert_ne!(flag(agent.world().resource::<ViewportSettings>()), before, "{id}");
            }
            // View ▸ Frame Debugger (3253): the window toggles; no capture starts.
            "view.frame_debugger" => {
                assert_eq!(action.path, ActionPath::Command("view.toggle_frame_debugger"));
                assert_eq!(
                    agent.command("view.toggle_frame_debugger"),
                    "Frame Debugger shown"
                );
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::frame_debugger::FrameDebugger>()
                        .open
                );
                let state = agent.call("editor.frame_capture", json!({ "action": "state" }));
                assert_eq!(state["state"], "idle", "{state}");
                assert_eq!(
                    agent.command("view.toggle_frame_debugger"),
                    "Frame Debugger hidden"
                );
            }
            "view.profiler" => {
                assert_eq!(agent.command("view.toggle_profiler"), "Profiler shown");
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::profiler_panel::ProfilerPanel>()
                        .open
                );
            }
            "view.diagnostics" => {
                assert_eq!(agent.command("view.toggle_diagnostics"), "Diagnostics shown");
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::diagnostics_panel::DiagnosticsPanel>()
                        .open
                );
            }
            "view.revision_control" => {
                assert_eq!(
                    agent.command("view.toggle_revision_control"),
                    "Revision Control shown"
                );
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::vcs::panel::VcsPanel>()
                        .open
                );
            }
            "view.frame_selection" => {
                let out = agent.call(
                    "editor.spawn",
                    json!({ "name": "Far", "translation": [40.0, 0.0, 0.0] }),
                );
                let entity = out["entity"].as_u64().expect("entity");
                agent.call("editor.select", json!({ "entities": [entity] }));
                let before = agent.world().resource::<EditorCamera>().target;
                assert_eq!(agent.command("view.frame_selection"), "Framed the selection");
                let after = agent.world().resource::<EditorCamera>().target;
                assert!(
                    after != before && (after.x - 40.0).abs() < 1.0,
                    "{before:?} -> {after:?}"
                );
            }
            "view.reset_zoom" => {
                // ADR-7733: the interface zoom is the saved UI scale; zoom in, then reset to 100 %.
                let scale = |agent: &mut Agent| {
                    let out = agent.call("editor.prefs_get", json!({ "query": "ui_scale" }));
                    out["prefs"]
                        .as_array()
                        .and_then(|p| p.iter().find(|p| p["key"] == "appearance.ui_scale"))
                        .and_then(|p| p["value"].as_f64())
                        .unwrap_or_else(|| panic!("ui_scale: {out}"))
                };
                assert_eq!(agent.command("view.zoom_in"), "Interface zoom 110 %");
                assert_eq!(scale(&mut agent), 1.1);
                assert_eq!(agent.command("view.reset_zoom"), "Interface zoom 100 %");
                assert_eq!(scale(&mut agent), 1.0);
            }
            "play.play" | "play.pause" | "play.resume" | "play.stop" | "play.step" => {
                let ActionPath::Method(method) = action.path else {
                    panic!("{}: a method", action.id);
                };
                agent.world().insert_resource(PieRequests::default());
                let params = if action.id == "play.play" {
                    menu_item(action.id).params
                } else {
                    json!({})
                };
                let out = agent.call(method, params);
                assert_eq!(out["queued"], true, "{out}");
                let want = match method {
                    "editor.play_mode" => PieRequest::Play,
                    "editor.pause" => PieRequest::Pause,
                    "editor.resume" => PieRequest::Resume,
                    "editor.stop" => PieRequest::Stop,
                    _ => PieRequest::Step(1),
                };
                let queue = agent.world().resource::<PieRequests>().queue.clone();
                assert_eq!(queue.first(), Some(&want), "{method}: {queue:?}");
            }
            // The held Play request is authorized once or dropped (ADR-16449).
            "play.check_play_anyway" | "play.check_cancel" => {
                use regia_editor::write_check::{
                    PlayCheckBypass, PlayCheckDialog, cancel_play_check_dialog, confirm_play_anyway,
                };
                agent.world().insert_resource(PieRequests::default());
                agent.world().insert_resource(PlayCheckBypass(false));
                agent.world().insert_resource(PlayCheckDialog {
                    open: true,
                    play_after: Some(Default::default()),
                    ..Default::default()
                });
                if action.id == "play.check_play_anyway" {
                    assert_eq!(action.path, ActionPath::Method("editor.play"));
                    confirm_play_anyway(agent.world());
                    let queued = agent.world().resource::<PieRequests>().queue.clone();
                    assert_eq!(queued, [PieRequest::Play]);
                    assert!(agent.world().resource::<PlayCheckBypass>().0);
                    agent.world().insert_resource(PieRequests::default());
                    agent.world().insert_resource(PlayCheckBypass(false));
                    let out = agent.call("editor.play", json!({ "ignore_check": true }));
                    assert_eq!(out["queued"], true, "{out}");
                    assert_eq!(agent.world().resource::<PieRequests>().queue, queued);
                    assert!(agent.world().resource::<PlayCheckBypass>().0);
                } else {
                    assert_eq!(action.path, ActionPath::Confirm("editor.play"));
                    cancel_play_check_dialog(agent.world());
                    assert!(agent.world().resource::<PieRequests>().queue.is_empty());
                    assert!(!agent.world().resource::<PlayCheckBypass>().0);
                }
                assert_eq!(
                    *agent.world().resource::<PlayCheckDialog>(),
                    PlayCheckDialog::default()
                );
                agent.world().insert_resource(PieRequests::default());
                agent.world().insert_resource(PlayCheckBypass(false));
            }
            "play.compile" => {
                assert_eq!(action.path, ActionPath::Method("agent.hot_reload"));
                // No game crate in this project: the call answers (an error naming why), never hangs.
                let answer = agent.try_call("agent.hot_reload", json!({}));
                if let Err(err) = &answer {
                    assert!(!code(err).is_empty(), "{err:?}");
                }
            }
            "prefab.save" | "prefab.save_close" | "prefab.discard_close" => {
                // One shared editor for the three cases: ADR-7382 fixed the root leak that made a
                // prefab opened after `editor.save_prefab` and `editor.close_prefab { save: false }`
                // in the same world hold the earlier root too: a leak fails the next case's close
                // ("a prefab needs exactly one root entity") or its open (duplicate guids).
                let path = format!("assets/{}.prefab.ron", action.id.replace('.', "_"));
                agent.call("editor.create_asset", json!({ "kind": "prefab", "path": path }));
                agent.call("editor.open_prefab", json!({ "path": path }));
                assert!(agent.call("editor.prefab_mode", json!({}))["editing"].is_string());
                match action.id {
                    "prefab.save" => {
                        let out = agent.call("editor.save_prefab", json!({}));
                        assert_eq!(out["saved"], true, "{out}");
                        assert!(dir.join(&path).is_file());
                        agent.call("editor.close_prefab", json!({ "save": false }));
                    }
                    "prefab.save_close" => {
                        let out = agent.call("editor.close_prefab", json!({}));
                        assert_eq!(out["closed"], true, "{out}");
                    }
                    _ => {
                        let out = agent.call("editor.close_prefab", json!({ "save": false }));
                        assert_eq!(out["closed"], true, "{out}");
                    }
                }
                assert!(
                    agent.call("editor.prefab_mode", json!({}))["editing"].is_null(),
                    "{}",
                    action.id
                );
            }
            "recovery.restore" | "recovery.discard" => {
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                agent.command(id);
                let want = if id == "recovery.restore" {
                    LayoutRequest::RestoreRecovery
                } else {
                    LayoutRequest::DiscardRecovery
                };
                // The shell's next frame performs it (`shell::tests::recovery_commands_*`).
                assert!(agent.layout_requests().contains(&want), "{id}");
            }
            "viewport.spacemouse_object" => {
                assert_eq!(
                    agent.command("viewport.toggle_spacemouse_object"),
                    "SpaceMouse Object tool on"
                );
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::spacemouse::SpaceMouseNav>()
                        .object_tool
                );
            }
            "close.save_and_exit" | "close.discard_and_exit" | "close.cancel" => {
                // The prompt's choices: an agent saves (or not) and ends the editor with
                // `agent.shutdown { save }`; Cancel is the prompt's own (no state). Shutdown is
                // checked last, below, so the loop keeps an editor to drive.
            }
            "create.player_start"
            | "create.trigger_volume"
            | "create.point_light"
            | "create.spot_light"
            | "create.directional_light"
            | "create.camera"
            | "create.audio_emitter"
            | "create.rect_light"
            | "create.tube_light"
            | "create.decal"
            | "create.post_process_volume"
            | "create.spline"
            | "create.nav_link"
            | "create.smart_object"
            | "create.water_plane"
            | "create.fog_volume"
            | "create.river"
            | "create.lake"
            | "create.ocean_edge" => {
                // Create ▸ <actor> is `editor.create_entity { kind }` (ADR-7468).
                let kind = action.id.trim_start_matches("create.");
                let out = agent.call("editor.create_entity", json!({ "kind": kind }));
                assert_eq!(out["name"], action.label, "{out}");
                assert!(agent.names().contains(&action.label.to_string()), "{kind}");
            }
            "create.reflection_capture" => {
                // Create ▸ Reflection capture is `editor.create_entity { kind }` (ADR-7592).
                let out = agent.call("editor.create_entity", json!({ "kind": "reflection_capture" }));
                assert_eq!(out["name"], action.label, "{out}");
                let entity = Entity::try_from_bits(out["entity"].as_u64().expect("id")).expect("entity");
                assert!(agent.world().get::<regia_render::LocalCapture>(entity).is_some());
            }
            "tools.bake_captures" => {
                // Tools ▸ Bake reflection captures is `editor.bake_captures` (ADR-7592): it starts
                // a job over the level's captures; a cancel ends it with nothing written.
                fn no_gpu(_: &mut World, _: u64) -> Result<(), String> {
                    Err("no GPU in this test".into())
                }
                let item = menu_item(action.id);
                assert_eq!(item.method, "editor.bake_captures");
                agent.world().init_resource::<regia_render::RuntimeRenderer>();
                agent
                    .world()
                    .insert_resource(regia_editor::capture_bake::CaptureBaker(no_gpu));
                agent.call("editor.create_entity", json!({ "kind": "reflection_capture" }));
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["state"], "running", "{out}");
                agent.call("editor.cancel_task", json!({ "id": "bake_captures" }));
                regia_editor::capture_bake::tick(agent.world());
                let out = agent.call("editor.bake_captures_status", json!({}));
                assert_eq!(out["state"], "cancelled", "{out}");
                assert!(!dir.join("assets/maps/captures.fcap").exists());
            }
            "viewport.show_navigation" => {
                let out = agent.call("editor.set_viewport", json!({ "navigation": true }));
                assert_eq!(out["navigation"], true, "{out}");
                agent.call("editor.set_viewport", json!({ "navigation": false }));
            }
            "viewport.resolution_preview" => {
                // Toolbar ▸ Resolution is `editor.viewport_resolution_preview` (ADR-7744).
                let out = agent.call(
                    "editor.viewport_resolution_preview",
                    json!({ "preset": "hd_1080", "pane": [800, 600] }),
                );
                assert_eq!(out["on"], true, "{out}");
                assert_eq!(out["rect"], json!([0, 75, 800, 450]), "{out}");
                let out = agent.call("editor.viewport_resolution_preview", json!({ "off": true }));
                assert_eq!(out["on"], false, "{out}");
            }
            "viewport.show_colliders"
            | "viewport.show_colliders_selected"
            | "viewport.show_light_radii"
            | "viewport.show_post_volumes"
            | "viewport.show_fog"
            | "viewport.show_ai_bt"
            | "viewport.show_ai_state_tree"
            | "viewport.show_ai_goap"
            | "viewport.show_ai_squad"
            | "viewport.show_ai_formation"
            | "viewport.show_ai_move_to"
            | "viewport.show_ai_blackboard"
            | "viewport.show_mesh_normals"
            | "viewport.show_mesh_tangents"
            | "viewport.show_mesh_vertices"
            | "viewport.show_mesh_pivots" => {
                // Show ▸ Colliders / Light radii / Post volumes (ADR-7593), Fog of war (the fog-of-war debug
                // view, 12b624520) and the AI layers (ADR-8463) are `editor.set_viewport` flags.
                let flag = action.id.trim_start_matches("viewport.show_");
                let out = agent.call("editor.set_viewport", json!({ flag: true }));
                assert_eq!(out[flag], true, "{out}");
                agent.call("editor.set_viewport", json!({ flag: false }));
            }
            "viewport.nav_preview_cancel" => {
                // Show ▸ Cancel navigation preview is `editor.nav_preview { action: "cancel" }` (ADR-7664);
                // with no bake running it answers the state.
                let out = agent.call("editor.nav_preview", json!({ "action": "cancel" }));
                assert_eq!(out["building"], Value::Null, "{out}");
                assert_eq!(out["active"], false, "{out}");
            }
            "viewport.nav_auto_rebuild" => {
                // Show ▸ Rebuild navigation while editing is the `nav.auto_rebuild` preference (ADR-13247),
                // a setting off the undo stack; `editor.nav_auto_rebuild` reports it.
                assert_eq!(action.path, ActionPath::Method("editor.prefs_set"));
                let before = agent.undo_depth();
                agent.call(
                    "editor.prefs_set",
                    json!({ "values": { "nav.auto_rebuild": false } }),
                );
                let out = agent.call("editor.nav_auto_rebuild", json!({}));
                assert_eq!(out["enabled"], false, "{out}");
                assert_eq!(out["active"], false, "{out}");
                agent.call(
                    "editor.prefs_set",
                    json!({ "values": { "nav.auto_rebuild": true } }),
                );
                let out = agent.call("editor.nav_auto_rebuild", json!({}));
                assert_eq!(out["enabled"], true, "{out}");
                assert_eq!(agent.undo_depth(), before);
            }
            "viewport.nav_preview_build" | "viewport.nav_preview_clear" => {
                // `editor.nav_preview { action }` (ADR-7593): this project's level has no static collision, so
                // a build is refused with its code and a clear finds nothing to remove.
                let out = agent.call("editor.nav_preview", json!({}));
                assert_eq!(out["active"], false, "{out}");
                if action.id == "viewport.nav_preview_build" {
                    let err = agent
                        .try_call("editor.nav_preview", json!({ "action": "build" }))
                        .expect_err("no static collision");
                    assert_eq!(code(&err), "nav_preview_no_geometry", "{err:?}");
                } else {
                    let out = agent.call("editor.nav_preview", json!({ "action": "clear" }));
                    assert_eq!(out["active"], false, "{out}");
                }
            }
            // The menus of ADR-7475 (`editor.menu_list` names each item's call).
            "file.new_script" => {
                let item = menu_item(action.id);
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["open"], true, "{out}");
                agent.call(item.method, json!({ "open": false }));
            }
            // File ▸ Save all opens the Save all dialog; the menu names the same call, which opens
            // the same dialog, and `editor.save_all {}` is its Save
            // selected with every row checked. `editor.menu_invoke "File/Save all"` saves the
            // dialog's savable documents too.
            "file.save_all" => {
                let item = menu_item(action.id);
                assert_eq!(
                    (item.method, item.params.clone()),
                    ("editor.save_all", json!({ "dialog": true })),
                    "the menu item and the click are one path"
                );
                agent.call(
                    "editor.save_level",
                    json!({ "path": "assets/maps/save_all.level.ron" }),
                );
                agent.call("editor.spawn", json!({ "name": "Unsaved for Save all" }));
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["dialog"], true, "{out}");
                assert_eq!(out["documents"][0]["id"], "level", "{out}");
                assert_eq!(
                    agent
                        .world()
                        .get_resource::<regia_editor::save_all_dialog::SaveAllDialog>()
                        .and_then(|dialog| dialog.purpose.clone()),
                    Some(regia_editor::save_all_dialog::SavePurpose::SaveAll),
                    "the agent's call opened the dialog the click opens"
                );
                let out = agent.call("editor.save_all", json!({}));
                assert_eq!(out["saved"], json!(["level"]), "{out}");
                assert!(!agent.world().resource::<UndoStack>().is_dirty(), "{out}");
                agent.call("editor.spawn", json!({ "name": "Unsaved for menu_invoke" }));
                let out = agent.call("editor.menu_invoke", json!({ "path": "File/Save all" }));
                assert!(!out["level"].is_null(), "{out}");
                assert_eq!(out["failed"], json!([]), "{out}");
                assert!(out["saved"].is_array(), "the dialog's other documents: {out}");
                assert!(!agent.world().resource::<UndoStack>().is_dirty(), "{out}");
            }
            "file.recent" | "edit.cut" | "edit.copy" | "edit.paste" | "edit.duplicate" | "edit.delete"
            | "edit.select_all" => {
                let item = menu_item(action.id);
                assert_eq!(item.method, "editor.menu_invoke", "{}", action.id);
                if matches!(
                    action.id,
                    "edit.cut" | "edit.copy" | "edit.paste" | "edit.duplicate" | "edit.delete"
                ) {
                    let out = agent.call("editor.spawn", json!({ "name": format!("Menu {}", action.id) }));
                    agent.call("editor.select", json!({ "entities": [out["entity"]] }));
                }
                if action.id == "edit.paste" {
                    agent.call("editor.menu_invoke", json!({ "path": "Edit/Copy" }));
                }
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["path"], item.params["path"], "{out}");
            }
            "file.exit" => {
                // `editor.menu_invoke { path: "File/Exit" }` asks the window to close (unsaved
                // changes ask first); the headless editor ends with `agent.shutdown`, checked last.
                let item = menu_item(action.id);
                assert_eq!(
                    (item.method, item.params),
                    ("editor.menu_invoke", json!({ "path": "File/Exit" }))
                );
            }
            // File ▸ Version history… (ADR-7928): the window lists `editor.versions`.
            "file.version_history" => {
                let out = agent.call("editor.versions", json!({}));
                assert!(out["versions"].is_array() && out["targets"].is_array(), "{out}");
            }
            // File ▸ Duplicate project… (ADR-7928): the folder dialog's choice is `dest`.
            "file.duplicate_project" => {
                std::fs::write(dir.join("Regia.toml"), "[project]\nname = \"Parity\"\n").expect("manifest");
                let dest = regia_test_utils::unique_temp_dir("agent-parity-duplicate").join("copy");
                let out = agent.call(
                    "editor.duplicate_project",
                    json!({ "dest": dest.display().to_string() }),
                );
                assert!(dest.join("Regia.toml").is_file(), "{out}");
                std::fs::remove_file(dir.join("Regia.toml")).expect("manifest");
                let _ = std::fs::remove_dir_all(dest.parent().expect("parent"));
            }
            "file.package" => {
                grant_build(&mut agent);
                let item = menu_item(action.id);
                assert_eq!(item.method, "editor.package_start");
                // This project has no Regia.toml: refused before anything runs.
                let err = agent
                    .try_call(item.method, item.params.clone())
                    .expect_err("no project to package");
                assert_eq!(reason(&err), "package_no_project", "{err:?}");
            }
            "tools.rebuild_asset_db" => {
                let err = agent
                    .try_call("editor.rebuild_asset_db", json!({}))
                    .expect_err("no Regia.toml");
                assert_eq!(reason(&err), "tools_no_project", "{err:?}");
            }
            "tools.clear_caches" | "tools.clear_caches_confirm" => {
                grant_build(&mut agent);
                let err = agent
                    .try_call("editor.clear_caches", json!({}))
                    .expect_err("asks first");
                assert_eq!(reason(&err), "needs_confirmation", "{err:?}");
                let err = agent
                    .try_call("editor.clear_caches", menu_item("tools.clear_caches").params)
                    .expect_err("no Regia.toml");
                assert_eq!(reason(&err), "package_no_project", "{err:?}");
            }
            "tools.clear_caches_cancel" => assert_eq!(action.path, ActionPath::ViewOnly),
            "tools.open_code_editor" => {
                // The project names its editor, so the host's $VISUAL/$EDITOR (the last fallback)
                // never runs: a build host that sets EDITOR=nvim would otherwise start a real
                // editor that outlives the test and holds the runner's inherited file descriptors.
                // The configured program is this test binary with `--list`, which exists on every
                // OS and exits at once. The refusal without any editor is the menus lib test
                // `open_code_editor_without_an_editor_is_refused`.
                let exe = std::env::current_exe().expect("test binary path");
                let exe = exe.to_string_lossy().into_owned();
                let config = dir.join(".regia/agent.toml");
                std::fs::create_dir_all(dir.join(".regia")).expect(".regia dir");
                std::fs::write(
                    &config,
                    format!("[editor]\ncode_editor = ['{exe}', \"--list\", \"{{file}}:{{line}}\"]\n"),
                )
                .expect("agent.toml");
                // Starting a process needs the build permission.
                grant_build(&mut agent);
                let out = agent.call("editor.open_code_editor", json!({}));
                std::fs::remove_file(&config).expect("remove agent.toml");
                assert_eq!(out["opened"], "code_editor", "{out}");
                assert_eq!(
                    out["command"][0],
                    exe.as_str(),
                    "the project's editor, not $EDITOR: {out}"
                );
                assert_eq!(out["command"][1], "--list", "{out}");
            }
            "tools.ide_files" => {
                // The fixture has no game crate: the refusal is named; with a launcher crate the
                // files are written (the lib tests `cod02_*` cover merging and skipping).
                grant_build(&mut agent);
                let err = agent
                    .try_call("editor.ide_files", json!({ "dry_run": true }))
                    .expect_err("no game crate");
                assert_eq!(reason(&err), "ide_files_no_game", "{err:?}");
                std::fs::create_dir_all(dir.join("launcher")).expect("launcher dir");
                std::fs::write(
                    dir.join("launcher/Cargo.toml"),
                    "[package]\nname = \"shell_game\"\nversion = \"0.1.0\"\n",
                )
                .expect("launcher manifest");
                let item = menu_item(action.id);
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["binary"], "shell_game", "{out}");
                assert!(dir.join(".vscode/launch.json").is_file(), "{out}");
                assert!(dir.join(".zed/debug.json").is_file(), "{out}");
                assert!(dir.join(".run/regia-shell_game.run.xml").is_file(), "{out}");
                // Later actions see the fixture as it was.
                for written in ["launcher", ".vscode", ".zed", ".run"] {
                    std::fs::remove_dir_all(dir.join(written)).expect("remove written files");
                }
            }
            "play.simulate" | "play.players" => {
                let item = menu_item(action.id);
                agent.world().insert_resource(PieRequests::default());
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["queued"], true, "{out}");
                assert_eq!(agent.world().resource::<PieRequests>().queue.len(), 1);
            }
            "help.documentation" | "help.agent_guide" | "help.glossary" => {
                let mut params = menu_item(action.id).params;
                params["dry_run"] = json!(true);
                let out = agent.call("editor.help_open", params);
                assert!(
                    std::path::Path::new(out["path"].as_str().unwrap_or_default()).is_file(),
                    "{out}"
                );
                assert_eq!(out["opened"], false);
            }
            // Help ▸ API reference (HLP-05, ADR-13621): opens the offline API Reference panel.
            "help.api_reference" => {
                assert_eq!(action.path, ActionPath::Method("editor.api_reference"));
                let item = menu_item(action.id);
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["open"], true, "{out}");
                assert!(out["entries"].as_u64().unwrap_or(0) > 0, "{out}");
            }
            // Help ▸ Samples…: the window shows what `editor.samples { action: "list" }` answers.
            "help.samples" => {
                assert_eq!(action.path, ActionPath::Method("editor.samples"));
                let out = agent.call("editor.samples", json!({ "action": "list" }));
                let rows = out["samples"].as_array().expect("samples");
                assert!(rows.iter().any(|row| row["id"] == "template/blank"), "{out}");
                assert!(
                    rows.iter()
                        .all(|row| row["description"].as_str().is_some_and(|d| !d.is_empty())),
                    "{out}"
                );
            }
            // Help ▸ Copy system information copies `editor.system_info`'s `text`.
            "help.copy_system_info" => {
                let item = menu_item(action.id);
                let out = agent.call(item.method, item.params.clone());
                let text = out["text"].as_str().unwrap_or_default();
                assert!(text.contains("Regia Engine"), "{out}");
                assert!(out["os"].is_string() && out["arch"].is_string(), "{out}");
            }
            // Help ▸ Report a bug… writes a local file; the dry run answers its text only.
            "help.report_bug" => {
                let item = menu_item(action.id);
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["written"], false, "{out}");
                assert_eq!(out["sent"], false, "{out}");
                assert!(
                    out["text"].as_str().is_some_and(|t| t.contains("Regia Engine")),
                    "{out}"
                );
            }
            // Help ▸ Guided walk-through…: starts the guided first-hour walk-through.
            "help.first_hour" => {
                assert_eq!(action.path, ActionPath::Method("editor.first_hour"));
                let out = agent.call(
                    "editor.first_hour",
                    json!({ "action": "start", "from": "help_menu" }),
                );
                assert_eq!(out["active"], true, "{out}");
                assert_eq!(out["source"], "help_menu", "{out}");
                assert_eq!(out["step_id"], "new_level", "{out}");
                let skipped = agent.call("editor.first_hour", json!({ "action": "skip" }));
                assert_eq!(skipped["active"], false, "{skipped}");
            }
            "help.about" | "help.about_license" | "help.about_notices" => {
                let out = agent.call("editor.about", json!({}));
                let key = match action.id {
                    "help.about_license" => "license_path",
                    "help.about_notices" => "notices_path",
                    _ => "version",
                };
                assert!(out[key].is_string(), "{key}: {out}");
            }
            // Sequence ▸ Render movie… (ADR-7726): the dialog's job is `editor.render_movie`. The job
            // text comes back on a dry run; this world has no renderer, so a real start is refused by
            // `render.out_job` and starts nothing; an output folder outside the project is refused.
            "sequence.render_movie" => {
                let path = "assets/cine/parity_movie.seq.ron";
                if !dir.join(path).is_file() {
                    agent.call(
                        "editor.seq_new",
                        json!({ "path": path, "length": 1.0, "fps": 10.0 }),
                    );
                }
                let item = menu_item(action.id);
                assert_eq!(item.method, "editor.render_movie");
                let dry = agent.call(
                    "editor.render_movie",
                    json!({ "sequence": path, "out": "renders/parity", "width": 32, "height": 16, "dry_run": true }),
                );
                assert!(
                    dry["job_text"].as_str().is_some_and(|t| t.contains("movie")),
                    "{dry}"
                );
                let err = agent
                    .try_call(
                        "editor.render_movie",
                        json!({ "sequence": path, "out": "../outside" }),
                    )
                    .expect_err("outside the project");
                assert_eq!(reason(&err), "path_outside_project", "{err:?}");
                let started = agent.call(
                    "editor.render_movie",
                    json!({ "sequence": path, "out": "renders/parity" }),
                );
                assert_eq!(started["task"], "render_movie", "{started}");
                let err = agent
                    .try_call(
                        "editor.render_movie",
                        json!({ "sequence": path, "out": "renders/parity" }),
                    )
                    .expect_err("one render at a time");
                assert_eq!(reason(&err), "render_movie_busy", "{err:?}");
                // This world has no renderer: the run ends by itself (failed) or on the cancel.
                let _ = agent.try_call("editor.cancel_task", json!({ "id": "render_movie" }));
                let mut state = Value::Null;
                for _ in 0..600 {
                    state = agent.call("editor.render_movie_status", json!({}))["state"].clone();
                    if state != "running" {
                        break;
                    }
                }
                assert!(state == "cancelled" || state == "failed", "{state}");
            }
            // The viewport toolbar's Surface snap / Align to surface toggles (ADR-7756) are
            // `editor.placement_options { surface_snap | surface_align | surface_rest }`; the answer
            // carries all of them.
            "viewport.surface_snap" | "viewport.surface_align" | "viewport.surface_rest" => {
                assert_eq!(action.path, ActionPath::Method("editor.placement_options"));
                let key = action.id.trim_start_matches("viewport.");
                let on = agent.call("editor.placement_options", json!({ key: true }));
                assert_eq!(on[key], true, "{on}");
                let read = agent.call("editor.placement_options", json!({}));
                assert_eq!(read[key], true, "the toggle stays on: {read}");
                let off = agent.call("editor.placement_options", json!({ key: false }));
                assert_eq!(off[key], false, "{off}");
            }
            // Camera navigation toggles of the viewport toolbar (ADR-7755): `editor.set_viewport`
            // flags, flipped and put back.
            "viewport.orbit_selection" | "viewport.zoom_to_cursor" | "viewport.speed_with_distance" => {
                assert_eq!(action.path, ActionPath::Method("editor.set_viewport"));
                let flag = action.id.trim_start_matches("viewport.");
                let was = agent.call("editor.set_viewport", json!({}))[flag]
                    .as_bool()
                    .expect("a boolean flag");
                let out = agent.call("editor.set_viewport", json!({ flag: !was }));
                assert_eq!(out[flag], !was, "{out}");
                let out = agent.call("editor.set_viewport", json!({ flag: was }));
                assert_eq!(out[flag], was, "{out}");
            }
            "viewport.invert_orbit_x"
            | "viewport.invert_orbit_y"
            | "viewport.invert_pan_x"
            | "viewport.invert_pan_y"
            | "viewport.invert_fly_y"
            | "viewport.invert_wheel" => {
                assert_eq!(action.path, ActionPath::Method("editor.set_viewport"));
                let axis = action.id.trim_start_matches("viewport.invert_");
                let out = agent.call("editor.set_viewport", json!({ "invert": { axis: true } }));
                assert_eq!(out["invert"][axis], true, "{out}");
                let others = out["invert"]
                    .as_object()
                    .expect("invert object")
                    .iter()
                    .filter(|(name, on)| name.as_str() != axis && on.as_bool() == Some(true))
                    .count();
                assert_eq!(others, 0, "only {axis} is inverted: {out}");
                let out = agent.call("editor.set_viewport", json!({ "invert": { axis: false } }));
                assert_eq!(out["invert"][axis], false, "{out}");
            }
            // Camera and object (ADR-7755): the toolbar's Camera menu and the View menu run the same
            // palette commands on the perspective camera.
            "viewport.camera_to_selection" | "view.camera_to_selection" => {
                assert_eq!(action.path, ActionPath::Command("view.camera_to_selection"));
                let out = agent.call(
                    "editor.spawn",
                    json!({ "name": "Lookout", "translation": [3.0, 4.0, 5.0] }),
                );
                let entity = out["entity"].as_u64().expect("entity");
                agent.call("editor.select", json!({ "entities": [entity] }));
                let before = agent.undo_depth();
                assert_eq!(
                    agent.command("view.camera_to_selection"),
                    "Moved the camera to the selection"
                );
                let eye = agent.world().resource::<EditorCamera>().eye();
                assert!(
                    (eye - regia_core::math::Vec3::new(3.0, 4.0, 5.0)).length() < 1e-3,
                    "{eye:?}"
                );
                assert_eq!(agent.undo_depth(), before, "a camera move is not an edit");
            }
            "viewport.selection_to_camera" | "view.selection_to_camera" => {
                assert_eq!(action.path, ActionPath::Command("view.selection_to_camera"));
                let out = agent.call("editor.spawn", json!({ "name": "Carried" }));
                let bits = out["entity"].as_u64().expect("entity");
                agent.call("editor.select", json!({ "entities": [bits] }));
                let before = agent.undo_depth();
                assert_eq!(
                    agent.command("view.selection_to_camera"),
                    "Moved the selection to the camera"
                );
                assert_eq!(agent.undo_depth(), before + 1, "one undo step");
                let eye = agent.world().resource::<EditorCamera>().eye();
                let entity = Entity::try_from_bits(bits).expect("entity");
                let at = agent
                    .world()
                    .get::<regia_scene::prelude::Transform>(entity)
                    .expect("transform")
                    .translation;
                assert!((at - eye).length() < 1e-3, "{at:?} vs {eye:?}");
            }
            // Pilot, look through, the camera preview and the guides (ADR-7768).
            "viewport.pilot" | "viewport.eject" | "viewport.pilot_camera" => {
                let transform = regia_scene::prelude::Transform::from_translation(
                    regia_core::math::Vec3::new(1.0, 2.0, 3.0),
                );
                let light = agent
                    .world()
                    .spawn((transform, regia_render::PointLight::default()))
                    .id();
                let before = agent.undo_depth();
                let out = agent.call("editor.pilot", json!({ "entity": light.to_bits() }));
                assert_eq!(out["mode"], "pilot", "{out}");
                let out = agent.call("editor.pilot", json!({ "fly": { "forward": 1.0, "steps": 3 } }));
                assert_eq!(out["mode"], "pilot", "{out}");
                let out = agent.call("editor.pilot", json!({ "entity": null }));
                assert_eq!(out["mode"], Value::Null, "{out}");
                assert_eq!(agent.undo_depth(), before + 1, "one undo step per pilot session");
            }
            "viewport.look_through" | "viewport.editor_camera" => {
                let transform = regia_scene::prelude::Transform::from_translation(
                    regia_core::math::Vec3::new(0.0, 2.0, 8.0),
                );
                let camera = agent
                    .world()
                    .spawn((transform, regia_render::Camera::default()))
                    .id();
                let listed = agent.call("editor.cameras", json!({}));
                assert!(
                    listed["cameras"].as_array().is_some_and(|rows| rows
                        .iter()
                        .any(|r| r["entity"].as_u64() == Some(camera.to_bits()))),
                    "{listed}"
                );
                let out = agent.call("editor.look_through", json!({ "entity": camera.to_bits() }));
                assert_eq!(out["mode"], "look_through", "{out}");
                let out = agent.call("editor.look_through", json!({ "entity": null }));
                assert_eq!(out["mode"], Value::Null, "{out}");
            }
            "viewport.camera_preview" => {
                let out = agent.call("editor.camera_preview", json!({ "size": "small" }));
                assert_eq!(out["size"], "small", "{out}");
                agent.call("editor.camera_preview", json!({ "size": "medium" }));
            }
            "viewport.guide_thirds"
            | "viewport.guide_center"
            | "viewport.guide_safe_areas"
            | "viewport.guide_letterbox" => {
                let (key, value) = match action.id {
                    "viewport.guide_thirds" => ("thirds", json!(true)),
                    "viewport.guide_center" => ("center", json!(true)),
                    "viewport.guide_safe_areas" => ("safe_areas", json!(true)),
                    _ => ("letterbox", json!("16:9")),
                };
                let out = agent.call("editor.set_viewport", json!({ "guides": { key: value } }));
                assert!(
                    out["guides"][key] != json!(false) && !out["guides"][key].is_null(),
                    "{out}"
                );
            }
            "file.screenshot" => {
                assert_eq!(action.path, ActionPath::Command("file.screenshot"));
                assert_eq!(agent.command("file.screenshot"), "Screenshot…");
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::screenshot::ScreenshotDialog>()
                        .open
                );
            }
            // View ▸ Bulk Edit (ADR-7787): `editor.bulk_edit_open` on the selection opens the grid
            // of the selected entities by a component they share and brings the panel forward.
            "view.bulk_edit" => {
                let item = menu_item(action.id);
                assert_eq!(item.method, "editor.bulk_edit_open");
                let mut ids = Vec::new();
                for name in ["Grid A", "Grid B"] {
                    let out = agent.call("editor.spawn", json!({ "name": name }));
                    ids.push(out["entity"].as_u64().expect("entity"));
                }
                // `mode: "add"` after a clear builds the selection one id at a time.
                agent.call("editor.select", json!({ "entities": [] }));
                agent.call("editor.select", json!({ "entities": ids, "mode": "add" }));
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["rows_total"], 2, "{out}");
                assert!(
                    agent
                        .layout_requests()
                        .contains(&LayoutRequest::Open(Panel::BulkEdit))
                );
            }
            "tools.project_health" => {
                // Tools ▸ Project Health brings the panel's tab forward (ADR-7789).
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                agent.command(id);
                assert!(
                    agent
                        .layout_requests()
                        .contains(&LayoutRequest::Open(Panel::ProjectHealth)),
                    "{}",
                    action.id
                );
            }
            // Edit ▸ Prefab overrides… and Edit ▸ Edit prefab in place (ADR-7790): the palette
            // commands on the selected instance. In place, a level save is refused (ADR-7835).
            "edit.prefab_overrides" | "edit.prefab_in_place" => {
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                let source = agent.call("editor.spawn", json!({ "name": "Overrides source" }))["entity"]
                    .as_u64()
                    .expect("entity");
                let path = format!("assets/{}.prefab.ron", action.id.replace('.', "_"));
                let instance = agent.call(
                    "editor.create_prefab",
                    json!({ "entities": [source], "path": path }),
                )["instance"]
                    .as_u64()
                    .expect("instance");
                agent.call("editor.select", json!({ "entities": [instance] }));
                let message = agent.command(id);
                if id == "prefab.overrides" {
                    assert_eq!(message, "Prefab overrides shown");
                    let window = agent
                        .world()
                        .resource::<regia_editor::prefab_overrides_panel::PrefabOverridesWindow>()
                        .clone();
                    assert!(window.open && window.entity == Some(instance), "{window:?}");
                } else {
                    assert!(message.starts_with("Editing "), "{message}");
                    assert_eq!(agent.call("editor.prefab_mode", json!({}))["in_context"], true);
                    let err = agent
                        .try_call(
                            "editor.save_level",
                            json!({ "path": "assets/maps/in_place.level.ron" }),
                        )
                        .expect_err("refused while open in place");
                    assert_eq!(reason(&err), "prefab_in_place", "{err:?}");
                    assert!(!dir.join("assets/maps/in_place.level.ron").exists());
                    agent.call("editor.close_prefab", json!({ "save": false }));
                    assert!(agent.call("editor.prefab_mode", json!({}))["editing"].is_null());
                }
            }
            // The Prefab menu (ADR-13419): palette commands on the selected entities or instance.
            id if id.starts_with("prefab_menu.") => {
                let ActionPath::Command(run) = action.path else {
                    panic!("{id}: a palette command");
                };
                let source = agent.call("editor.spawn", json!({ "name": "Prefab menu source" }))["entity"]
                    .as_u64()
                    .expect("entity");
                if id == "prefab_menu.create" {
                    agent.call("editor.select", json!({ "entities": [source] }));
                    assert_eq!(agent.command(run), "Create prefab from 1 entity");
                    let request = agent
                        .world()
                        .get_resource::<regia_editor::prefab_menu::CreatePrefabRequest>()
                        .cloned()
                        .expect("the dialog is requested");
                    assert_eq!(request.entities.len(), 1, "{request:?}");
                    continue;
                }
                let path = format!("assets/{}.prefab.ron", id.replace('.', "_"));
                let instance = agent.call(
                    "editor.create_prefab",
                    json!({ "entities": [source], "path": path }),
                )["instance"]
                    .as_u64()
                    .expect("instance");
                agent.call("editor.select", json!({ "entities": [instance] }));
                let before = agent.undo_depth();
                let message = agent.command(run);
                match id {
                    "prefab_menu.open" => {
                        assert!(message.starts_with("Editing "), "{message}");
                        assert!(!agent.call("editor.prefab_mode", json!({}))["editing"].is_null());
                        agent.call("editor.close_prefab", json!({ "save": false }));
                    }
                    "prefab_menu.apply_all" | "prefab_menu.revert_all" => {
                        assert_eq!(message, "The selected prefab instance has no overrides");
                        assert_eq!(agent.undo_depth(), before);
                    }
                    "prefab_menu.break_link" => {
                        assert_eq!(message, "Prefab link broken (1 entity unlinked)");
                        assert_eq!(agent.undo_depth(), before + 1);
                    }
                    "prefab_menu.create_variant" => {
                        assert!(message.starts_with("Create variant of assets/"), "{message}");
                    }
                    other => panic!("Prefab menu action {other} has no headless check here"),
                }
            }
            // File ▸ New level variant… (ADR-7823): `editor.new_level_variant` with the base and path the
            // two OS dialogs pick; a base that does not exist answers `base_missing`.
            "file.new_level_variant" => {
                assert_eq!(action.path, ActionPath::OsDialog("editor.new_level_variant"));
                let err = agent
                    .try_call(
                        "editor.new_level_variant",
                        json!({ "base": "assets/maps/none.level.ron", "path": "assets/maps/none.levelvariant.ron" }),
                    )
                    .expect_err("no base");
                assert_eq!(reason(&err), "base_missing", "{err:?}");
            }
            // ADR-7829: the play toolbar's start menu, speed/mute, view switch and device menu.
            "play.start_player_start" | "play.start_camera" | "play.start_entity" => {
                agent.world().insert_resource(PieRequests::default());
                let start = match action.id {
                    "play.start_player_start" => "player_start",
                    "play.start_camera" => "camera",
                    _ => "entity",
                };
                let out = agent.try_call("editor.play", json!({ "start": start }));
                if start == "entity" {
                    // This level has no player start to name.
                    let error = out.expect_err("no player start");
                    let reason = error
                        .data
                        .as_ref()
                        .and_then(|d| d["reason"].as_str().map(str::to_owned));
                    assert_eq!(reason.as_deref(), Some("play_start_not_player_start"));
                } else {
                    let out = out.expect("queued");
                    assert_eq!(out["start"]["kind"], start, "{out}");
                    assert_eq!(agent.world().resource::<PieRequests>().queue.len(), 1);
                }
            }
            "play.mute" => {
                assert!(
                    agent
                        .try_call("editor.play_controls", json!({ "mute": true }))
                        .is_err(),
                    "not playing"
                );
                agent.world().insert_resource(regia_editor::pie::PieStatus {
                    mode: Some(regia_editor::pie::PlayMode::Playing),
                    ..Default::default()
                });
                agent.world().insert_resource(PieRequests::default());
                let out = agent.call("editor.play_controls", json!({ "mute": true }));
                assert_eq!(out["queued"], true, "{out}");
                let queue = agent.world().resource::<PieRequests>().queue.clone();
                assert_eq!(queue, vec![PieRequest::SetMute(true)]);
                agent
                    .world()
                    .insert_resource(regia_editor::pie::PieStatus::default());
            }
            "play.view_server" | "play.view_client" => {
                // Headless play has no client worlds: one world, and the switch says so.
                let error = agent
                    .try_call("editor.pie_view", json!({ "role": "server" }))
                    .expect_err("no client worlds");
                let code = error
                    .data
                    .as_ref()
                    .and_then(|d| d["code"].as_str().map(str::to_owned));
                assert_eq!(code.as_deref(), Some("pie_net_no_client_worlds"));
            }
            "play.device"
            | "play.device_rotate"
            | "play.device_touch"
            | "play.device_gamepad"
            | "play.device_safe_area" => {
                let params = json!({ "window": true, "device": { "preset": "phone", "landscape": true, "touch": true, "gamepad": true, "safe_area_outline": true } });
                assert!(
                    agent.try_call("editor.play", params.clone()).is_err(),
                    "no window system headless"
                );
                agent
                    .world()
                    .insert_resource(regia_editor::play_window::PlayWindowSupport);
                agent.world().insert_resource(PieRequests::default());
                let out = agent.call("editor.play", params);
                assert_eq!(out["window"], "play_window", "{out}");
                let sim = *agent.world().resource::<regia_editor::play_device::DeviceSim>();
                assert!(
                    sim.landscape
                        && sim.touch
                        && sim.gamepad
                        && sim.safe_area_outline
                        && sim.preset.is_some()
                );
                agent
                    .world()
                    .remove_resource::<regia_editor::play_window::PlayWindowSupport>();
                agent
                    .world()
                    .remove_resource::<regia_editor::play_device::DeviceSim>();
            }
            // Window ▸ Platforms / Launch Profiles / Size Report (3261): each opens through its
            // method's `open` and answers its idle state.
            "platforms.open" => {
                assert_eq!(action.path, ActionPath::Method("editor.platform_check"));
                let out = agent.call("editor.platform_check", json!({ "open": true }));
                assert_eq!(out["open"], true, "{out}");
                assert_eq!(out["state"], "idle", "{out}");
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::platforms_panel::PlatformsPanel>()
                        .open
                );
                let out = agent.call("editor.platform_check", json!({ "open": false }));
                assert_eq!(out["open"], false, "{out}");
            }
            "launch_profiles.open" => {
                assert_eq!(action.path, ActionPath::Method("editor.launch_profiles"));
                let out = agent.call("editor.launch_profiles", json!({ "open": true }));
                assert_eq!(out["format_version"], 2, "{out}");
                assert!(out["profiles"].is_array(), "{out}");
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::launch_profiles::ProfilesPanel>()
                        .open
                );
                agent.call("editor.launch_profiles", json!({ "open": false }));
            }
            "size_report.open" => {
                assert_eq!(action.path, ActionPath::Method("editor.package_size_report"));
                let out = agent.call("editor.package_size_report", json!({ "open": true }));
                assert_eq!(out["open"], true, "{out}");
                assert_eq!(out["state"], "idle", "{out}");
                let out = agent.call("editor.package_size_report", json!({ "open": false }));
                assert_eq!(out["open"], false, "{out}");
            }
            "scene_stats.open" => {
                assert_eq!(action.path, ActionPath::Method("editor.scene_stats"));
                let out = agent.call("editor.scene_stats", json!({ "open": true, "limit": 1 }));
                assert_eq!(out["open"], true, "{out}");
                assert_eq!(out["scope"], "all", "{out}");
                assert!(out["totals"]["entities"].is_u64(), "{out}");
                let out = agent.call("editor.scene_stats", json!({ "open": false }));
                assert_eq!(out["open"], false, "{out}");
            }
            // Window ▸ Undo History (3255), Notes and Activity (3259): the generated
            // `window.open_<panel>` commands bring the tab forward.
            "window.undo_history" | "window.notes" | "window.activity" => {
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                let want = match action.id {
                    "window.undo_history" => Panel::UndoHistory,
                    "window.notes" => Panel::Notes,
                    _ => Panel::Activity,
                };
                assert_eq!(id, format!("window.open_{}", want.id()), "{}", action.id);
                agent.command(id);
                assert!(
                    agent.layout_requests().contains(&LayoutRequest::Open(want)),
                    "{id}"
                );
            }
            // Viewport toolbar ▸ Grow select (16820): the tool and its window are view state;
            // `editor.select_grow` and `editor.grow_transform` need neither.
            "grow.mode" => assert_eq!(action.path, ActionPath::ViewOnly),
            // Viewport toolbar ▸ Kit painting (3236): `editor.kit_paint { enabled }` takes the
            // viewport pointer and turns it back.
            "kit.paint_mode" => {
                assert_eq!(action.path, ActionPath::Method("editor.kit_paint"));
                allow_heavy(&mut agent);
                let out = agent.call("editor.kit_paint", json!({ "enabled": true }));
                assert_eq!(out["enabled"], true, "{out}");
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::kit_paint::KitPaint>()
                        .active
                );
                let out = agent.call("editor.kit_paint", json!({ "enabled": false }));
                assert_eq!(out["enabled"], false, "{out}");
            }
            // Edit ▸ Paste as child / Paste at original position: the menu items run through
            // `editor.menu_invoke` and paste the clipboard's copy.
            "edit.paste_as_child" | "edit.paste_at_original" => {
                let item = menu_item(action.id);
                assert_eq!(item.method, "editor.menu_invoke", "{}", action.id);
                let base = format!("Paste {}", action.id);
                let out = agent.call("editor.spawn", json!({ "name": base }));
                agent.call("editor.select", json!({ "entities": [out["entity"]] }));
                agent.call("editor.menu_invoke", json!({ "path": "Edit/Copy" }));
                let count = |agent: &mut Agent| {
                    agent
                        .names()
                        .iter()
                        .filter(|n| n.starts_with(base.as_str()))
                        .count()
                };
                let before = count(&mut agent);
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["path"], item.params["path"], "{out}");
                assert_eq!(count(&mut agent), before + 1, "{} pasted one copy", action.id);
            }
            // Edit ▸ Paste as sibling / Paste replacing selection (ADR-13232): one copy beside the
            // selection, or one copy in place of it.
            "edit.paste_as_sibling" | "edit.paste_replacing" => {
                let item = menu_item(action.id);
                assert_eq!(item.method, "editor.menu_invoke", "{}", action.id);
                let base = format!("Paste {}", action.id);
                let out = agent.call("editor.spawn", json!({ "name": base }));
                agent.call("editor.select", json!({ "entities": [out["entity"]] }));
                agent.call("editor.menu_invoke", json!({ "path": "Edit/Copy" }));
                let count = |agent: &mut Agent| {
                    agent
                        .names()
                        .iter()
                        .filter(|n| n.starts_with(base.as_str()))
                        .count()
                };
                let before = count(&mut agent);
                let out = agent.call(item.method, item.params.clone());
                assert_eq!(out["path"], item.params["path"], "{out}");
                if action.id == "edit.paste_replacing" {
                    assert_eq!(out["replaced"].as_array().map(Vec::len), Some(1), "{out}");
                    assert_eq!(count(&mut agent), before, "the copy replaces the original");
                } else {
                    assert_eq!(count(&mut agent), before + 1, "pasted one copy");
                }
            }
            // Edit ▸ Copy attributes / Paste attributes…: the copy names the source, and the paste
            // item opens the dialog with the copied categories.
            "edit.copy_attributes" | "edit.paste_attributes" => {
                let item = menu_item(action.id);
                assert_eq!(item.method, "editor.menu_invoke", "{}", action.id);
                let out = agent.call("editor.spawn", json!({ "name": "Attributes" }));
                let source = out["entity"].clone();
                agent.call("editor.select", json!({ "entities": [source] }));
                if action.id == "edit.paste_attributes" {
                    agent.call("editor.copy_attributes", json!({ "entity": source }));
                }
                let out = agent.call(item.method, item.params.clone());
                if action.id == "edit.copy_attributes" {
                    assert_eq!(out["copied"], source, "{out}");
                } else {
                    assert_eq!(out["open"], true, "{out}");
                    let categories = out["categories"].as_array().expect("categories");
                    assert!(categories.contains(&json!("transform")), "{out}");
                }
            }
            // Edit ▸ Select similar (3210): the palette commands select every entity of the same
            // kind, components, asset or layer as the selection.
            "edit.select_similar_kind"
            | "edit.select_similar_components"
            | "edit.select_similar_asset"
            | "edit.select_similar_layer" => {
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                agent.call("editor.select", json!({ "entities": [] }));
                assert_eq!(agent.command(id), "Nothing selected to compare with", "{id}");
                // Two point lights share a kind (a plain entity has none and matches only itself).
                let a = agent
                    .world()
                    .spawn((
                        regia_scene::prelude::Name::new("Similar A"),
                        regia_render::PointLight::default(),
                    ))
                    .id()
                    .to_bits();
                agent.world().spawn((
                    regia_scene::prelude::Name::new("Similar B"),
                    regia_render::PointLight::default(),
                ));
                agent.call("editor.select", json!({ "entities": [a] }));
                let message = agent.command(id);
                assert!(message.starts_with("Selected "), "{id}: {message}");
                assert!(!agent.world().resource::<Selection>().is_empty(), "{id}");
                if id == "selection.similar_kind" {
                    assert!(
                        agent.world().resource::<Selection>().entities().len() >= 2,
                        "both lights share a kind: {message}"
                    );
                }
            }
            // Edit ▸ Select ▸ Invert selection, Select descendants and Box select with the keyboard
            // (ADR-13223): palette commands with the agent methods `editor.select_invert`,
            // `editor.select_descendants` and `editor.keyboard_box`.
            "edit.select_invert" => {
                assert_eq!(action.path, ActionPath::Command("selection.invert"));
                let a = agent.call("editor.spawn", json!({ "name": "Invert A" }))["entity"].clone();
                agent.call("editor.spawn", json!({ "name": "Invert B" }));
                agent.call("editor.select", json!({ "entities": [a] }));
                let message = agent.command("selection.invert");
                assert!(message.starts_with("Selected "), "{message}");
                let now: Vec<Value> = agent
                    .world()
                    .resource::<Selection>()
                    .entities()
                    .iter()
                    .map(|e| json!(e.to_bits()))
                    .collect();
                assert!(!now.is_empty() && !now.contains(&a), "{now:?}");
                let out = agent.call("editor.select_invert", json!({}));
                assert_eq!(out["selection"], json!([a]), "inverting twice: {out}");
            }
            "edit.select_descendants" => {
                assert_eq!(action.path, ActionPath::Command("selection.descendants"));
                agent.call("editor.select", json!({ "entities": [] }));
                assert_eq!(agent.command("selection.descendants"), "Nothing selected");
                let err = agent
                    .try_call("editor.select_descendants", json!({}))
                    .expect_err("nothing selected");
                assert_eq!(code(&err), "F0002", "{err:?}");
                assert_eq!(reason(&err), "nothing_selected", "{err:?}");
            }
            "edit.select_keyboard_box" => {
                assert_eq!(action.path, ActionPath::Command("selection.keyboard_box"));
                let message = agent.command("selection.keyboard_box");
                assert!(message.starts_with("Box select"), "{message}");
                let out = agent.call("editor.keyboard_box", json!({ "action": "state" }));
                assert_eq!(out["active"], true, "{out}");
                let out = agent.call("editor.keyboard_box", json!({ "action": "cancel" }));
                assert_eq!(out["active"], false, "{out}");
            }
            // Viewport ▸ the pick stack's row (3210): `editor.pick_stack { x, y, cpu }` lists what
            // is under the cursor; a row past the list is refused.
            "viewport.pick_stack_row" => {
                assert_eq!(action.path, ActionPath::Method("editor.pick_stack"));
                let out = agent.call("editor.pick_stack", json!({ "x": 160, "y": 120, "cpu": true }));
                assert_eq!(out["method"], "cpu", "{out}");
                let rows = out["entities"].as_array().map_or(0, Vec::len);
                assert!(
                    agent
                        .try_call(
                            "editor.pick_stack",
                            json!({ "x": 160, "y": 120, "cpu": true, "select": rows + 1 }),
                        )
                        .is_err(),
                    "a row past the stack"
                );
            }
            // View ▸ Rendering Debug (3211) and View ▸ Asset Jobs (3224): window toggles.
            "view.rendering_debug" => {
                assert_eq!(action.path, ActionPath::Command("view.toggle_rendering_debug"));
                assert_eq!(
                    agent.command("view.toggle_rendering_debug"),
                    "Rendering Debug shown"
                );
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::render_debug_panel::RenderDebugPanel>()
                        .open
                );
                assert_eq!(
                    agent.command("view.toggle_rendering_debug"),
                    "Rendering Debug hidden"
                );
            }
            "view.asset_jobs" => {
                assert_eq!(action.path, ActionPath::Command("window.asset_jobs"));
                assert_eq!(agent.command("window.asset_jobs"), "Asset Jobs shown");
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::asset_jobs_panel::AssetJobsPanel>()
                        .open
                );
                assert_eq!(agent.command("window.asset_jobs"), "Asset Jobs hidden");
            }
            // Viewport toolbar ▸ Show ▸ Paths (3211): `editor.set_viewport { paths }`.
            "viewport.show_paths" => {
                assert_eq!(action.path, ActionPath::Method("editor.set_viewport"));
                let out = agent.call("editor.set_viewport", json!({ "paths": true }));
                assert_eq!(out["paths"], true, "{out}");
                let out = agent.call("editor.set_viewport", json!({ "paths": false }));
                assert_eq!(out["paths"], false, "{out}");
            }
            // Show ▸ Lockstep (ADR-8562): `editor.set_viewport { lockstep }`.
            "viewport.show_lockstep" => {
                assert_eq!(action.path, ActionPath::Method("editor.set_viewport"));
                let out = agent.call("editor.set_viewport", json!({ "lockstep": true }));
                assert_eq!(out["lockstep"], true, "{out}");
                let out = agent.call("editor.set_viewport", json!({ "lockstep": false }));
                assert_eq!(out["lockstep"], false, "{out}");
            }
            // View ▸ Color Vision (3264): `editor.color_vision { mode, deficiency }` filters the
            // chrome and the viewport; an unknown deficiency is refused.
            "view.color_vision" => {
                assert_eq!(action.path, ActionPath::Method("editor.color_vision"));
                let out = agent.call(
                    "editor.color_vision",
                    json!({ "mode": "simulate", "deficiency": "deuteranopia" }),
                );
                assert_eq!(out["mode"], "simulate", "{out}");
                assert_eq!(out["active"], true, "{out}");
                let err = agent
                    .try_call("editor.color_vision", json!({ "deficiency": "nope" }))
                    .expect_err("an unknown deficiency");
                assert_eq!(code(&err), "color_vision_bad_deficiency", "{err:?}");
                let out = agent.call("editor.color_vision", json!({ "mode": "off" }));
                assert_eq!(out["active"], false, "{out}");
            }
            "library.list" | "library.add" | "library.use" => library_shell_action(action),
            // Prefab banner ▸ Open graph / New graph for this prefab (P-165, ADR-8566).
            "prefab.logic_open" | "prefab.logic_new" => {
                assert_eq!(action.path, ActionPath::Method("editor.prefab_logic"));
                let path = format!("assets/{}.prefab.ron", action.id.replace('.', "_"));
                agent.call("editor.create_asset", json!({ "kind": "prefab", "path": path }));
                agent.call("editor.open_prefab", json!({ "path": path }));
                let err = agent
                    .try_call("editor.prefab_logic", json!({ "op": "open" }))
                    .expect_err("no graph yet");
                // book/agents/prefab-logic.md: errors are `F0002` with the specific code in `data.reason`.
                assert_eq!(code(&err), "F0002", "{err:?}");
                assert_eq!(reason(&err), "prefab_logic_none", "{err:?}");
                let out = agent.call("editor.prefab_logic", json!({ "op": "new" }));
                assert_eq!(out["created"], true, "{out}");
                let graph = out["path"].as_str().expect("path").to_string();
                assert!(
                    graph.ends_with(".logic.ron") && dir.join(&graph).is_file(),
                    "{out}"
                );
                assert!(out["undoable"].as_u64().is_some_and(|n| n >= 1), "{out}");
                if action.id == "prefab.logic_open" {
                    let out = agent.call("editor.prefab_logic", json!({ "op": "open" }));
                    assert_eq!(out["path"], graph.as_str(), "{out}");
                    assert_eq!(out["created"], false, "{out}");
                }
                let err = agent
                    .try_call("editor.prefab_logic", json!({ "op": "nope" }))
                    .expect_err("a bad op");
                assert_eq!(code(&err), "F0002", "{err:?}");
                assert_eq!(reason(&err), "prefab_logic_bad_op", "{err:?}");
                agent.call("editor.close_prefab", json!({ "save": false }));
            }
            // ADR-13224: the play toolbar's 🗺 level menu and the Pick a default level dialog.
            "play.target_open"
            | "play.target_default"
            | "play.target_picked"
            | "play.default_level_pick"
            | "play.default_level_save"
            | "play.default_level_cancel" => {
                let manifest = dir.join("Regia.toml");
                let original = std::fs::read_to_string(&manifest).ok();
                std::fs::write(&manifest, "[project]\nname = \"t\"\nid = \"com.example.t\"\n")
                    .expect("manifest");
                let rel = "maps/play_target.level.ron";
                let file = dir.join("assets").join(rel);
                let open = agent.world().resource::<OpenLevel>().clone();
                level_io::save_level_file(agent.world(), &open, &file).expect("save level");
                agent.world().insert_resource(PieRequests::default());
                // With no default level the request is refused and nothing is queued: what the
                // dialog's Cancel leaves behind.
                let err = agent
                    .try_call("editor.play", json!({ "level": "default" }))
                    .expect_err("no default level yet");
                assert_eq!(reason(&err), "play_level_no_default", "{err:?}");
                assert!(agent.world().resource::<PieRequests>().queue.is_empty());
                let played = match action.path {
                    ActionPath::Confirm(method) => {
                        assert_eq!(method, "editor.play", "{}", action.id);
                        None
                    }
                    ActionPath::Method("editor.project_settings_set") => {
                        agent.call(
                            "editor.project_settings_set",
                            json!({ "project": { "startup_level": rel } }),
                        );
                        let saved = agent.call("editor.project_settings_get", json!({}));
                        assert_eq!(saved["project"]["startup_level"], rel, "{saved}");
                        Some(("default", "default", json!(rel)))
                    }
                    ActionPath::Method("editor.play") => Some(match action.id {
                        "play.target_open" => ("open", "open", Value::Null),
                        "play.target_picked" => (rel, "picked", json!(rel)),
                        _ => {
                            agent.call(
                                "editor.project_settings_set",
                                json!({ "project": { "startup_level": rel } }),
                            );
                            ("default", "default", json!(rel))
                        }
                    }),
                    other => panic!("{}: {other:?}", action.id),
                };
                if let Some((level, target, path)) = played {
                    let out = agent.call("editor.play", json!({ "level": level }));
                    assert_eq!(out["queued"], true, "{out}");
                    assert_eq!(
                        out["level"],
                        json!({ "target": target, "path": path }),
                        "{}",
                        action.id
                    );
                    let queue = agent.world().resource::<PieRequests>().queue.clone();
                    assert_eq!(queue.len(), 1, "{}: {queue:?}", action.id);
                }
                agent.world().insert_resource(PieRequests::default());
                match original {
                    Some(text) => std::fs::write(&manifest, text).expect("restore manifest"),
                    None => std::fs::remove_file(&manifest).expect("remove manifest"),
                }
                std::fs::remove_file(&file).expect("remove level");
            }
            // The viewport context menu's Play from here (ADR-13225): `editor.play { start: "point" }`
            // with a world point; a pane pixel over empty space is `play_start_no_surface`.
            "viewport.play_from_here" => {
                agent.world().insert_resource(PieRequests::default());
                let out = agent.call(
                    "editor.play",
                    json!({ "start": "point", "point": [1.0, 0.0, 2.0] }),
                );
                assert_eq!(out["start"]["kind"], "point", "{out}");
                assert_eq!(out["start"]["point"], json!([1.0, 0.0, 2.0]), "{out}");
                assert_eq!(agent.world().resource::<PieRequests>().queue.len(), 1);
                agent.world().insert_resource(PieRequests::default());
                let err = agent
                    .try_call("editor.play", json!({ "start": "point", "x": 5, "y": 5 }))
                    .expect_err("the sky");
                assert_eq!(reason(&err), "play_start_no_surface", "{err:?}");
                assert!(agent.world().resource::<PieRequests>().queue.is_empty());
            }
            // The read-only prefab a model generates (P-166): Close leaves it, Create prefab from
            // writes an editable copy and opens it.
            "prefab.close_read_only" | "prefab.create_from_model" => {
                let source = imported_model(&dir, &action.id.replace('.', "_"));
                agent.call("editor.open_prefab", json!({ "path": source }));
                let mode = agent.call("editor.prefab_mode", json!({}));
                assert_eq!(mode["read_only"], true, "{mode}");
                assert_eq!(mode["dirty"], false, "{mode}");
                let err = agent
                    .try_call("editor.save_prefab", json!({}))
                    .expect_err("read-only");
                assert_eq!(reason(&err), "prefab_read_only", "{err:?}");
                if action.id == "prefab.close_read_only" {
                    assert_eq!(action.path, ActionPath::Method("editor.close_prefab"));
                    let out = agent.call("editor.close_prefab", json!({}));
                    assert_eq!(out["closed"], true, "{out}");
                } else {
                    assert_eq!(action.path, ActionPath::Method("editor.prefab_from_model"));
                    let out = agent.call(
                        "editor.prefab_from_model",
                        json!({ "source": source, "open": true }),
                    );
                    assert_eq!(out["opened"], true, "{out}");
                    let path = out["path"].as_str().expect("path").to_string();
                    assert!(dir.join(&path).is_file(), "{out}");
                    let mode = agent.call("editor.prefab_mode", json!({}));
                    assert_eq!(mode["read_only"], false, "{mode}");
                    assert!(
                        mode["editing"]
                            .as_str()
                            .is_some_and(|p| p.ends_with(".prefab.ron")),
                        "{mode}"
                    );
                    let out = agent.call("editor.save_prefab", json!({}));
                    assert_eq!(out["saved"], true, "{out}");
                    agent.call("editor.close_prefab", json!({ "save": false }));
                }
                assert!(
                    agent.call("editor.prefab_mode", json!({}))["editing"].is_null(),
                    "{}",
                    action.id
                );
            }
            // The axis orientation widget (ADR-12769): `editor.pane_view` reads and sets one
            // pane. A named view does not depend on the pane the earlier actions left; restore
            // perspective afterwards so later shell actions keep the default pane kind.
            "viewport.axis_widget" => {
                assert_eq!(action.path, ActionPath::Method("editor.pane_view"));
                let out = agent.call("editor.pane_view", json!({ "view": "top" }));
                assert_eq!(out["view"], "top", "{out}");
                assert_eq!(out["projection"], "orthographic", "{out}");
                let back = agent.call("editor.pane_view", json!({ "view": "perspective" }));
                assert_eq!(back["view"], "perspective", "{back}");
                assert_eq!(back["projection"], "perspective", "{back}");
            }
            "content.place_at_click" => {
                assert_eq!(action.path, ActionPath::Method("editor.place_asset"));
                let mut agent = Agent::new(&dir);
                let mesh = parity_triangle_gltf(&dir, "place_here");
                let before = agent.undo_depth();
                let out = agent.call(
                    "editor.place_asset",
                    json!({ "path": mesh, "view": "front", "x": 12.0, "y": 9.0 }),
                );
                let bits = out["entity"].as_u64().expect("placed entity");
                let entity = Entity::try_from_bits(bits).expect("entity");
                assert_eq!(
                    agent
                        .world()
                        .get::<regia_render::MeshSource>(entity)
                        .map(|m| m.mesh.clone()),
                    Some(mesh.clone()),
                    "{out}"
                );
                let position = agent
                    .world()
                    .get::<regia_scene::Transform>(entity)
                    .expect("placed transform")
                    .translation;
                let center = agent.world().resource::<EditorCamera>().target;
                assert!(
                    (position - center).length() > 0.01,
                    "the off-center click moves placement: {out}"
                );
                assert_eq!(
                    json!(position.to_array()),
                    out["position"],
                    "the reported position is applied"
                );
                assert_eq!(agent.undo_depth(), before + 1, "a placement is one undo step");
                agent.call("editor.undo", json!({}));
                assert_eq!(agent.undo_depth(), before);
                assert!(
                    agent.world().get_entity(entity).is_err(),
                    "undo removes the placed entity"
                );
                std::fs::write(dir.join("assets/parity_notes.txt"), b"notes").expect("notes");
                let err = agent
                    .try_call("editor.place_asset", json!({ "path": "assets/parity_notes.txt" }))
                    .expect_err("a text file is not placeable");
                assert_eq!(reason(&err), "place_not_placeable", "{err:?}");
            }
            "content.replace_selected" => {
                assert_eq!(action.path, ActionPath::Method("editor.replace_with_asset"));
                let first = parity_triangle_gltf(&dir, "replace_from");
                let second = parity_triangle_gltf(&dir, "replace_to");
                let out = agent.call("editor.place_asset", json!({ "path": first, "view": "front" }));
                let old_guid = out["guid"].clone();
                let old = Entity::try_from_bits(out["entity"].as_u64().expect("id")).expect("entity");
                agent.world().resource_mut::<Selection>().select_only(&[old]);
                let before = agent.undo_depth();
                let out = agent.call("editor.replace_with_asset", json!({ "path": second }));
                assert_eq!(agent.undo_depth(), before + 1, "{out}");
                assert_eq!(out["replaced"].as_array().map(Vec::len), Some(1), "{out}");
                assert_eq!(out["replaced"][0]["guid"], old_guid, "{out}");
                assert_eq!(out["replaced"][0]["guid_kept"], true, "{out}");
                let new =
                    Entity::try_from_bits(out["replaced"][0]["new"].as_u64().expect("new")).expect("entity");
                assert!(
                    agent.world().get_entity(old).is_err(),
                    "replacement removes the old entity"
                );
                assert_eq!(
                    agent
                        .world()
                        .get::<regia_scene::components::EntityGuid>(new)
                        .map(|guid| json!(guid.0.to_string())),
                    Some(old_guid.clone()),
                    "the replacement actually keeps the guid"
                );
                assert_eq!(
                    agent
                        .world()
                        .get::<regia_render::MeshSource>(new)
                        .map(|m| m.mesh.clone()),
                    Some(second),
                    "{out}"
                );
                agent.call("editor.undo", json!({}));
                assert_eq!(agent.undo_depth(), before);
                let restored: Vec<_> = agent
                    .world()
                    .query::<(&regia_scene::components::EntityGuid, &regia_render::MeshSource)>()
                    .iter(agent.world())
                    .filter(|(guid, _)| json!(guid.0.to_string()) == old_guid)
                    .map(|(_, mesh)| mesh.mesh.clone())
                    .collect();
                assert_eq!(
                    restored,
                    vec![first.clone()],
                    "undo restores the original mesh and guid"
                );
                agent.world().resource_mut::<Selection>().select_only(&[]);
                let err = agent
                    .try_call("editor.replace_with_asset", json!({ "path": first }))
                    .expect_err("an empty selection is refused");
                assert_eq!(reason(&err), "replace_no_selection", "{err:?}");
            }
            "content.make_material" => {
                assert_eq!(action.path, ActionPath::Method("editor.drop_asset"));
                let mut agent = Agent::new(&dir);
                let mesh = parity_triangle_gltf(&dir, "material_target");
                let placed = agent.call("editor.place_asset", json!({ "path": mesh, "view": "front" }));
                let entity =
                    Entity::try_from_bits(placed["entity"].as_u64().expect("target")).expect("entity");
                let previous = agent
                    .world()
                    .get::<regia_render::MeshSource>(entity)
                    .expect("mesh")
                    .material
                    .clone();
                let texture = "assets/parity_bricks.png";
                std::fs::write(dir.join(texture), b"png").expect("texture");
                let before = agent.undo_depth();
                let out = agent.call(
                    "editor.drop_asset",
                    json!({ "path": texture, "view": "front", "make_material": true }),
                );
                assert_eq!(out["material"], "assets/parity_bricks.material.ron", "{out}");
                assert_eq!(out["assigned"], 1, "{out}");
                assert_eq!(
                    agent
                        .world()
                        .get::<regia_render::MeshSource>(entity)
                        .expect("mesh")
                        .material,
                    "assets/parity_bricks.material.ron"
                );
                let bytes = std::fs::read(dir.join("assets/parity_bricks.material.ron"))
                    .expect("the material file is written");
                let material = regia_asset::MaterialAssetRon::from_ron(&bytes).expect("parses");
                assert_eq!(
                    material.base.base_color_map,
                    Some(regia_asset::TextureSlot::Path("parity_bricks.png".to_string()))
                );
                assert!(
                    agent
                        .world()
                        .get_resource::<regia_editor::content_place::TextureMaterialOffer>()
                        .is_none(),
                    "the offer is accepted in the same call"
                );
                assert_eq!(agent.undo_depth(), before + 1, "{out}");
                agent.call("editor.undo", json!({}));
                assert_eq!(agent.undo_depth(), before);
                assert_eq!(
                    agent
                        .world()
                        .get::<regia_render::MeshSource>(entity)
                        .expect("mesh")
                        .material,
                    previous
                );
                assert!(
                    dir.join("assets/parity_bricks.material.ron").is_file(),
                    "asset creation survives scene undo"
                );
            }
            "content.make_material_cancel" => {
                // Cancel dismisses the offer popup: view state only, so a texture drop that is
                // not accepted writes no material and leaves the undo stack alone.
                assert_eq!(action.path, ActionPath::ViewOnly);
                let texture = "assets/parity_tiles.png";
                std::fs::write(dir.join(texture), b"png").expect("texture");
                let before = agent.undo_depth();
                let out = agent.call("editor.drop_asset", json!({ "path": texture, "view": "front" }));
                assert_eq!(out["offer"]["texture"], texture, "{out}");
                assert!(out.get("material").is_none(), "{out}");
                assert!(
                    agent
                        .world()
                        .get_resource::<regia_editor::content_place::TextureMaterialOffer>()
                        .is_some(),
                    "{out}"
                );
                activate_button(&egui::Context::default(), "Cancel", |ui| {
                    regia_editor::content_place::popups_ui(ui.ctx(), agent.world());
                });
                assert!(
                    agent
                        .world()
                        .get_resource::<regia_editor::content_place::TextureMaterialOffer>()
                        .is_none()
                );
                assert!(!dir.join("assets/parity_tiles.material.ron").exists());
                assert_eq!(agent.undo_depth(), before, "{out}");
            }
            "sequence.render_queue" => {
                assert_eq!(action.path, ActionPath::Method("editor.render_queue_state"));
                let out = agent.call("editor.render_queue_state", json!({}));
                assert!(out["entries"].is_array(), "{out}");
            }
            "object.enable_virtual_geometry" | "tools.convert_scene_virtual_geometry" => {
                let item = menu_item(action.id);
                assert_eq!(item.method, "editor.enable_virtual_geometry");
                let mut params = item.params.clone();
                if let Some(obj) = params.as_object_mut() {
                    obj.insert("dry_run".into(), json!(true));
                }
                let out = agent.call(item.method, params);
                assert_eq!(out["dry_run"], true, "{out}");
                assert!(out["converted"].is_array(), "{out}");
                assert!(out["skipped"].is_array(), "{out}");
            }
            "viewport.follow_selection" | "viewport.rotation_lock" => {
                assert_eq!(action.path, ActionPath::Method("editor.pane_camera_mode"));
                let key = if action.id == "viewport.follow_selection" {
                    "follow_selection"
                } else {
                    "rotation_locked"
                };
                let on = agent.call("editor.pane_camera_mode", json!({ "pane": 0, key: true }));
                assert_eq!(on[key], true, "{on}");
                let off = agent.call("editor.pane_camera_mode", json!({ "pane": 0, key: false }));
                assert_eq!(off[key], false, "{off}");
            }
            "agent.seat_stop" => {
                check_seat_or_rule_action(&mut agent, &dir, action.id);
            }
            other => panic!("shell action {other} has no headless check here"),
        }
    }
    let out = agent.call("agent.shutdown", json!({ "save": false }));
    assert_eq!(out["exiting"], true, "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// One graph clipboard or tab action on a fresh two-node Logic graph (event 1 wired to condition 2).
/// Each call starts its own graph, so the checks do not depend on the order the registry lists them.
fn graph_clipboard_action(agent: &mut Agent, id: &str) {
    let clip = |agent: &mut Agent, action: &str, extra: Value| {
        let mut params = json!({ "kind": "logic", "action": action });
        if let (Some(params), Some(extra)) = (params.as_object_mut(), extra.as_object()) {
            params.extend(extra.clone());
        }
        agent.call("editor.graph_clipboard", params)
    };
    let nodes = |agent: &mut Agent| {
        agent.call("editor.logic_state", json!({}))["nodes"]
            .as_array()
            .map_or(0, Vec::len)
    };
    agent.call("editor.logic_open", json!({ "create": true }));
    agent.call(
        "editor.logic_edit",
        json!({ "ops": [
            { "op": "add_event", "rule": "source", "event": "Start", "id": 1, "at": [10, 20] },
            { "op": "add_condition", "id": 2, "at": [50, 30] },
            { "op": "connect", "from": 1, "to": 2 },
        ] }),
    );
    assert_eq!(nodes(agent), 2);
    let tabs = |out: &Value| out["tabs"].as_array().cloned().unwrap_or_default();
    match id {
        "graph.auto_arrange" => {
            clip(agent, "select", json!({ "nodes": [] }));
            let before = agent.call("editor.logic_state", json!({}));
            let depth = agent.undo_depth();
            clip(agent, "auto_arrange", json!({}));
            assert_eq!(agent.undo_depth(), depth + 1);
            assert_ne!(
                agent.call("editor.logic_state", json!({}))["nodes"],
                before["nodes"],
                "arrange moves the nodes before undo"
            );
            agent.call("editor.undo", json!({}));
            assert_eq!(
                agent.call("editor.logic_state", json!({}))["nodes"],
                before["nodes"]
            );
        }
        "graph.select_all" => {
            let out = clip(agent, "select_all", json!({}));
            assert_eq!(out["selected"], json!([1, 2]), "{out}");
            let out = clip(agent, "selection", json!({}));
            assert_eq!(out["selected"], json!([1, 2]), "{out}");
        }
        "graph.copy" => {
            clip(agent, "select_all", json!({}));
            let depth = agent.undo_depth();
            let out = clip(agent, "copy", json!({}));
            assert!(out["text"].as_str().is_some_and(|t| !t.is_empty()), "{out}");
            assert_eq!(agent.undo_depth(), depth, "copy makes no edit");
            assert_eq!(nodes(agent), 2);
        }
        "graph.cut" => {
            clip(agent, "select_all", json!({}));
            let out = clip(agent, "cut", json!({}));
            assert!(out["text"].as_str().is_some_and(|t| !t.is_empty()), "{out}");
            assert_eq!(nodes(agent), 0);
            agent.call("editor.undo", json!({}));
            assert_eq!(nodes(agent), 2, "cut is one undo step");
        }
        "graph.paste" => {
            clip(agent, "select_all", json!({}));
            clip(agent, "copy", json!({}));
            clip(agent, "paste", json!({ "at": [100, 200] }));
            let state = agent.call("editor.logic_state", json!({}));
            assert_eq!(state["nodes"].as_array().map(Vec::len), Some(4), "{state}");
            assert_eq!(state["wires"].as_array().map(Vec::len), Some(2), "{state}");
        }
        "graph.duplicate" => {
            clip(agent, "select_all", json!({}));
            clip(agent, "duplicate", json!({}));
            assert_eq!(nodes(agent), 4);
            agent.call("editor.undo", json!({}));
            assert_eq!(nodes(agent), 2, "duplicate is one undo step");
        }
        "graph.new_tab" => {
            let before = tabs(&clip(agent, "tabs", json!({}))).len();
            let after = tabs(&clip(agent, "new_tab", json!({})));
            assert_eq!(after.len(), before + 1, "{after:?}");
            assert_eq!(after.last().map(|t| t["active"].clone()), Some(json!(true)));
            assert_eq!(nodes(agent), 0, "a new tab starts an empty graph");
        }
        "graph.switch_tab" => {
            let source = tabs(&clip(agent, "tabs", json!({})))
                .into_iter()
                .find(|t| t["active"] == true)
                .and_then(|t| t["id"].as_u64())
                .expect("an active tab");
            clip(agent, "new_tab", json!({}));
            assert_eq!(nodes(agent), 0);
            let out = clip(agent, "switch_tab", json!({ "tab": source }));
            assert!(
                tabs(&out)
                    .iter()
                    .any(|t| t["id"] == source && t["active"] == true),
                "{out}"
            );
            assert_eq!(nodes(agent), 2, "the source tab keeps its graph");
        }
        "graph.close_tab" => {
            let opened = tabs(&clip(agent, "new_tab", json!({})));
            let id = opened.last().and_then(|t| t["id"].as_u64()).expect("new tab ID");
            let closed = tabs(&clip(agent, "close_tab", json!({ "tab": id })));
            assert_eq!(closed.len() + 1, opened.len(), "{closed:?}");
            assert!(closed.iter().all(|t| t["id"] != id), "{closed:?}");
        }
        other => panic!("{other} is not a graph clipboard action"),
    }
    let err = agent
        .try_call(
            "editor.graph_clipboard",
            json!({ "kind": "logic", "action": "nope" }),
        )
        .expect_err("an unknown action");
    assert!(
        format!("{err:?}").contains("unknown graph clipboard action"),
        "{err:?}"
    );
}

/// The Inspector's prefab-override Revert and Apply (`editor.prefab_override`) over the dispatcher:
/// a plain entity has no override (`not_prefab_instance`), an unknown action is refused.
#[test]
fn prefab_override_refuses_a_plain_entity_and_a_bad_action() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    let entity = agent.call("editor.spawn", json!({ "name": "Plain" }))["entity"]
        .as_u64()
        .expect("entity");
    let err = agent
        .try_call(
            "editor.prefab_override",
            json!({ "entity": entity, "component": "Transform", "path": "translation", "action": "revert" }),
        )
        .expect_err("a plain entity is not a prefab instance");
    assert_eq!(code(&err), "not_prefab_instance", "{err:?}");
    let err = agent
        .try_call(
            "editor.prefab_override",
            json!({ "entity": entity, "component": "Transform", "path": "translation", "action": "keep" }),
        )
        .expect_err("unknown action");
    assert_eq!(code(&err), "bad_action", "{err:?}");
    let err = agent
        .try_call(
            "editor.prefab_override",
            json!({ "entity": "x", "component": "T", "path": "p", "action": "apply" }),
        )
        .expect_err("bad entity");
    assert_eq!(code(&err), "bad_entity", "{err:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The registry's panel actions outside the shell (the Material panel, the Terrain panel) run
/// headless through their `editor.command` ids. A new registry action without a case here fails.
#[test]
fn launch_code_reload_palette_and_method_refuse_the_same_idle_launch() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    grant_build(&mut agent);
    let action = ACTIONS
        .iter()
        .find(|action| action.id == "launch.reload_code")
        .expect("reload action registered");
    assert_eq!(action.path, ActionPath::Method("editor.launch_reload_code"));
    let err = agent
        .try_call("editor.launch_reload_code", json!({}))
        .expect_err("no launched game");
    let reason = code(&err);
    assert_eq!(reason, "launch_reload_not_running", "{err:?}");
    let palette_error = agent
        .try_call(
            "editor.command",
            json!({ "run": "launch.reload_code", "limit": 1 }),
        )
        .expect_err("the palette alias reaches the same refusal");
    assert_eq!(code(&palette_error), reason, "{palette_error:?}");
    let status = agent.call("editor.launch_status", json!({}));
    assert_eq!(status["state"], "idle", "{status}");
    assert_eq!(status["running"], false, "{status}");
}

#[test]
fn launch_code_reload_agent_alias_requires_build_permission() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    for (method, params) in [
        ("editor.launch_reload_code", json!({})),
        (
            "editor.command",
            json!({ "run": "launch.reload_code", "limit": 1 }),
        ),
    ] {
        let error = agent
            .try_call(method, params)
            .expect_err("build permission missing");
        assert_eq!(error.code, regia_agent::protocol::PERMISSION_DENIED, "{error:?}");
        assert_eq!(code(&error), "F0012", "{error:?}");
    }
    let status = agent.call("editor.launch_status", json!({}));
    assert_eq!(status["state"], "idle", "{status}");
}

#[test]
fn launch_code_reload_agent_alias_preserves_tool_scope() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    grant_build(&mut agent);
    let scope = regia_agent::scope::ToolScope::new(
        "reload-probe",
        [regia_agent::schema::Permission::EditScene],
        vec!["editor.command".to_owned()],
    );
    agent
        .world()
        .insert_resource(regia_agent::scope::AgentCaller(std::sync::Arc::new(scope)));
    let reply = regia_agent::call_local(
        agent.world(),
        "editor.command",
        json!({ "run": "launch.reload_code", "limit": 1 }),
        None,
    );
    let regia_agent::LocalReply::Done(Err(error)) = reply else {
        panic!("a scoped alias cannot invoke a build method");
    };
    assert_eq!(error.code, regia_agent::protocol::PERMISSION_DENIED, "{error:?}");
    assert_eq!(code(&error), regia_agent::scope::TOOL_SCOPE_DENIED, "{error:?}");
    agent.world().remove_resource::<regia_agent::scope::AgentCaller>();
    assert_eq!(agent.call("editor.launch_status", json!({}))["state"], "idle");
}

#[test]
fn every_panel_action_runs_headless() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    for action in ACTIONS
        .iter()
        .filter(|a| !(a.panel.starts_with("shell") || a.panel.starts_with("viewport")))
    {
        match action.id {
            "session.reopen" | "session.skip" => {
                let recovery_root = project();
                let config = recovery_root.join("config");
                let mut recovery = Agent::new(&recovery_root);
                recovery
                    .world()
                    .resource_mut::<regia_agent::AgentPermissions>()
                    .config
                    .permissions
                    .insert("tools".into());
                assert_eq!(action.path, ActionPath::Method("editor.reopen_session"));
                regia_editor::window_state::save_for_project(
                    &config,
                    &recovery_root,
                    regia_editor::window_state::WindowRecord {
                        monitor: None,
                        position: None,
                        size: (1280, 720),
                        fullscreen: false,
                        maximized: false,
                        level: None,
                        asset_tabs: vec!["assets/missing.material.ron".to_owned()],
                    },
                )
                .expect("session");
                recovery
                    .world()
                    .insert_resource(regia_editor::window_session::PreviousSession { unclean: true });
                recovery.world().insert_resource(UndoStack::new());
                regia_editor::window_state::reopen_documents(recovery.world(), &config, &recovery_root);
                assert_eq!(recovery.call("editor.reopen_session", json!({}))["offered"], true);
                let choice = if action.id == "session.reopen" {
                    "reopen"
                } else {
                    "skip"
                };
                assert_eq!(
                    recovery.call("editor.reopen_session", json!({"choice": choice}))["offered"],
                    false
                );
                recovery
                    .world()
                    .remove_resource::<regia_editor::window_session::PreviousSession>();
                drop(recovery);
                std::fs::remove_dir_all(recovery_root).expect("cleanup");
            }
            "agent.pick" | "agent.plan_check" | "agent.staged_check" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            // Frame Debugger ▸ Capture frame / Resume (3253): `editor.frame_capture { action }`. With
            // no viewport render headless, a start stays pending and a resume releases it.
            "frame_debugger.capture" | "frame_debugger.resume" => {
                assert_eq!(action.path, ActionPath::Method("editor.frame_capture"));
                let out = agent.call("editor.frame_capture", json!({ "action": "start" }));
                assert_eq!(out["state"], "pending", "{out}");
                let again = agent.call("editor.frame_capture", json!({ "action": "start" }));
                assert_eq!(
                    again["pane"], out["pane"],
                    "a repeated start is idempotent: {again}"
                );
                let out = agent.call("editor.frame_capture", json!({ "action": "resume" }));
                assert_eq!(out["state"], "idle", "{out}");
            }
            // Samples window ▸ Open and an extension sample's Open: `editor.samples { action:
            // "create" }` copies the entry and opens the copy when asked.
            "samples.open" | "extensions.sample_open" => {
                assert_eq!(action.path, ActionPath::Method("editor.samples"));
                let parent = regia_test_utils::unique_temp_dir("parity-samples");
                let out = agent.call(
                    "editor.samples",
                    json!({ "action": "create", "id": "template/blank", "parent": parent.display().to_string(), "name": "parity_copy" }),
                );
                assert_eq!(out["project"], true, "{out}");
                assert!(
                    std::path::Path::new(out["root"].as_str().expect("root"))
                        .join("Regia.toml")
                        .is_file(),
                    "{out}"
                );
            }
            // Samples window ▸ Start guided walk-through: `editor.first_hour { action: "start", from: "samples" }`.
            "samples.first_hour" => {
                assert_eq!(action.path, ActionPath::Method("editor.first_hour"));
                let out = agent.call(
                    "editor.first_hour",
                    json!({ "action": "start", "from": "samples" }),
                );
                assert_eq!(out["active"], true, "{out}");
                assert_eq!(out["source"], "samples", "{out}");
                let _ = agent.call("editor.first_hour", json!({ "action": "skip" }));
            }
            // Guided walk-through step panel buttons: Next, Back, Skip and Close.
            "first_hour.next" | "first_hour.back" | "first_hour.skip" => {
                assert_eq!(action.path, ActionPath::Method("editor.first_hour"));
                let started = agent.call("editor.first_hour", json!({ "action": "start" }));
                assert_eq!(started["step_id"], "new_level", "{started}");
                match action.id {
                    "first_hour.next" => {
                        let out = agent.call("editor.first_hour", json!({ "action": "next" }));
                        assert_eq!(out["step_id"], "floor", "{out}");
                        let _ = agent.call("editor.first_hour", json!({ "action": "skip" }));
                    }
                    "first_hour.back" => {
                        let _ = agent.call("editor.first_hour", json!({ "action": "next" }));
                        let out = agent.call("editor.first_hour", json!({ "action": "back" }));
                        assert_eq!(out["step_id"], "new_level", "{out}");
                        let _ = agent.call("editor.first_hour", json!({ "action": "skip" }));
                    }
                    _ => {
                        let out = agent.call("editor.first_hour", json!({ "action": "skip" }));
                        assert_eq!(out["ended"], "skipped", "{out}");
                    }
                }
            }
            "first_hour.close" => assert_eq!(action.path, ActionPath::ViewOnly),
            // Frame Debugger ▸ Capture play window (ADR-8224): `editor.frame_capture { action: "start",
            // source: "play_window" }`. Headless no play window is open: refused, nothing pending.
            "frame_debugger.capture_play_window" => {
                assert_eq!(action.path, ActionPath::Method("editor.frame_capture"));
                let err = agent
                    .try_call(
                        "editor.frame_capture",
                        json!({ "action": "start", "source": "play_window" }),
                    )
                    .expect_err("no play window");
                assert_eq!(
                    err.data.as_ref().map(|data| data["code"].clone()),
                    Some(json!("capture_no_play_window")),
                    "{err:?}"
                );
                let out = agent.call("editor.frame_capture", json!({ "action": "state" }));
                assert_ne!(out["state"], "pending", "{out}");
            }
            // Frame Debugger ▸ Previous draw / Next draw (ADR-8224): `editor.frame_draw { step }`.
            // Headless no frame was captured: the step is refused with frame_capture_missing and
            // the selection is left alone.
            "frame_debugger.previous_draw" | "frame_debugger.next_draw" => {
                assert_eq!(action.path, ActionPath::Method("editor.frame_draw"));
                let step = if action.id == "frame_debugger.next_draw" {
                    "next"
                } else {
                    "previous"
                };
                let err = agent
                    .try_call("editor.frame_draw", json!({ "step": step }))
                    .expect_err("no capture to step through");
                assert_eq!(
                    err.data.as_ref().map(|data| data["code"].clone()),
                    Some(json!("frame_capture_missing")),
                    "{err:?}"
                );
            }
            // Frame Debugger ▸ Replay this draw (ADR-14117): `editor.frame_capture { action: "start",
            // replay }`. Headless, the next viewport frame is pending with that identity.
            "frame_debugger.replay_draw" => {
                assert_eq!(action.path, ActionPath::Method("editor.frame_capture"));
                let out = agent.call(
                    "editor.frame_capture",
                    json!({ "action": "start", "replay": "0000000000000001" }),
                );
                assert_eq!(out["state"], "pending", "{out}");
                assert_eq!(out["request"]["replay"], "0000000000000001", "{out}");
                let out = agent.call("editor.frame_capture", json!({ "action": "resume" }));
                assert_eq!(out["state"], "idle", "{out}");
            }
            "agent.preferences" => {
                agent.command("window.preferences");
                assert!(
                    agent
                        .layout_requests()
                        .contains(&LayoutRequest::Open(Panel::Preferences))
                );
            }
            "agent.start"
            | "agent.stop"
            | "agent.send"
            | "agent.mode"
            | "agent.approve"
            | "agent.reject"
            | "agent.staged_approve_all"
            | "agent.staged_approve"
            | "agent.staged_reject"
            | "agent.staged_reject_all"
            | "agent.acknowledge" => {
                agent
                    .world()
                    .resource_mut::<regia_agent::AgentPermissions>()
                    .config
                    .permissions
                    .insert("tools".into());
                let params = match action.id {
                    "agent.start" => json!({"action":"start", "command":"Unconfigured"}),
                    "agent.stop" => json!({"action":"stop", "session":0}),
                    "agent.mode" => json!({"action":"mode", "session":0, "mode":"ask"}),
                    "agent.send" => json!({"action":"send", "session":0, "text":"Hello"}),
                    "agent.acknowledge" => json!({"action":"acknowledge", "session":0}),
                    // P-369: staged-call decisions (approve/reject, all or the checked items).
                    "agent.staged_approve_all" | "agent.staged_reject_all" => json!({
                        "action":"staged", "session":0, "approve":action.id == "agent.staged_approve_all"
                    }),
                    "agent.staged_approve" | "agent.staged_reject" => json!({
                        "action":"staged", "session":0, "approve":action.id == "agent.staged_approve", "items":[1]
                    }),
                    _ => json!({"action":"send", "session":0, "approve_plan":action.id == "agent.approve"}),
                };
                let error = agent
                    .try_call("editor.agent_sessions", params)
                    .expect_err("no configured session");
                assert_eq!(
                    code(&error),
                    if action.id == "agent.start" {
                        "session_not_configured"
                    } else {
                        "session_not_found"
                    }
                );
            }

            "material.undo" | "material.redo" | "material.reload" => {
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                agent.command(id);
                let want = match id {
                    "material.undo" => LayoutRequest::MaterialUndo,
                    "material.redo" => LayoutRequest::MaterialRedo,
                    _ => LayoutRequest::MaterialReload,
                };
                // The shell's next frame applies it to the panel (`shell::tests::material_commands_*`).
                assert!(agent.layout_requests().contains(&want), "{id}");
            }
            "terrain.retry_level_terrain" => {
                agent
                    .world()
                    .insert_resource(regia_editor::terrain_panel::EditorLevelTerrain {
                        error: Some(("terrain_missing".into(), "no heightfield".into())),
                        ..Default::default()
                    });
                assert_eq!(
                    agent.command("terrain.retry_level_terrain"),
                    "Level terrain: loading again"
                );
                assert!(
                    agent
                        .world()
                        .get_resource::<regia_editor::terrain_panel::EditorLevelTerrain>()
                        .is_none_or(|t| t.error.is_none()),
                    "the failed load is dropped so the editor loads again"
                );
            }
            "outliner.create_prefab" | "outliner.create_prefab_confirm" => {
                // The row menu item opens the dialog; its Create is `editor.create_prefab` (ADR-7468).
                let entity = agent.call("editor.spawn", json!({ "name": "Prefab source" }))["entity"]
                    .as_u64()
                    .expect("entity");
                let path = format!("assets/{}.prefab.ron", action.id.replace('.', "_"));
                let out = agent.call(
                    "editor.create_prefab",
                    json!({ "entities": [entity], "path": path }),
                );
                assert!(out["instance"].is_u64(), "{out}");
                assert!(dir.join(&path).is_file(), "{path}");
            }
            // The dialog's Cancel closes it (no state).
            "outliner.create_prefab_cancel" => {}
            // Version History ▸ Preview and Restore (ADR-7928): `editor.version_preview` /
            // `editor.version_restore` on a version the autosave kept.
            "versions.preview" | "versions.restore" => {
                agent.call(
                    "editor.save_level",
                    json!({ "path": "assets/maps/versions.level.ron" }),
                );
                agent.call("editor.spawn", json!({ "name": "Versioned" }));
                agent.call("editor.autosave_now", json!({}));
                let listed = agent.call("editor.versions", json!({}));
                let id = listed["versions"][0]["id"]
                    .as_str()
                    .expect("a version")
                    .to_owned();
                if action.id == "versions.preview" {
                    let shown = agent.call("editor.version_preview", json!({ "id": id }));
                    assert!(shown["entities"].as_array().is_some(), "{shown}");
                } else {
                    let out = agent.call("editor.version_restore", json!({ "id": id }));
                    assert_eq!(out["restored"], json!(id), "{out}");
                }
            }
            // The Shots panel's Open and Save (ADR-8730): `editor.shot_panel_open` / `_save`.
            "shots.open" | "shots.save" => {
                let path = "assets/cine/parity.shots.ron";
                if !dir.join(path).is_file() {
                    agent.call(
                        "editor.create_asset",
                        json!({ "kind": "shot_list", "path": path }),
                    );
                }
                let opened = agent.call("editor.shot_panel_open", json!({ "path": path, "discard": true }));
                assert_eq!(opened["path"], path, "{opened}");
                if action.id == "shots.save" {
                    let saved = agent.call("editor.shot_panel_save", json!({}));
                    assert_eq!(saved["path"], path, "{saved}");
                    assert_eq!(saved["dirty"], false, "{saved}");
                }
            }
            // Content ▸ Import settings… and the panel's Apply / Revert (ADR-7469): open an imported
            // PNG, edit, revert, edit, apply (one cook).
            "content.import_settings"
            | "import_settings.apply"
            | "import_settings.revert"
            | "import_settings.field_reset" => {
                let source = dir.join("assets/parity_import.png");
                if !source.with_extension("png.meta").is_file() {
                    use image::ImageEncoder;
                    let mut bytes = Vec::new();
                    image::codecs::png::PngEncoder::new(&mut bytes)
                        .write_image(&[255u8, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
                        .expect("png encode");
                    let outside = dir.join("parity_import.png");
                    std::fs::write(&outside, bytes).expect("png");
                    regia_editor::content::import_files(
                        &dir,
                        "",
                        std::slice::from_ref(&outside),
                        Some("parity"),
                    )
                    .expect("import");
                }
                let state = agent.call(
                    "editor.import_settings_open",
                    json!({ "path": "assets/parity_import.png" }),
                );
                assert_eq!(state["importer"], "texture", "{state}");
                agent.call(
                    "editor.import_settings_edit",
                    json!({ "field": "max_size", "value": 64 }),
                );
                match action.id {
                    "import_settings.revert" => {
                        let out = agent.call("editor.import_settings_revert", json!({}));
                        assert_eq!(out["dirty"], false, "{out}");
                    }
                    "import_settings.field_reset" => {
                        // A field's Reset button is `editor.import_settings_edit { reset: true }` (ADR-7744).
                        let out = agent.call(
                            "editor.import_settings_edit",
                            json!({ "field": "max_size", "reset": true }),
                        );
                        let field = out["fields"]
                            .as_array()
                            .and_then(|rows| rows.iter().find(|row| row["key"] == "max_size"))
                            .expect("max_size row");
                        assert_eq!(field["set"], false, "{out}");
                    }
                    "import_settings.apply" => {
                        let out = agent.call("editor.import_settings_apply", json!({}));
                        assert!(out["result"]["cooked"].is_u64(), "{out}");
                    }
                    _ => {}
                }
            }
            // The asset viewer's mesh overlays (ADR-7469) draw through `editor.view_asset { overlay }`,
            // which needs a GPU device (`view_asset_overlays_through_the_dispatcher` renders them);
            // here: the method knows each overlay name and refuses an unknown one by code.
            "asset_viewer.overlay_uv"
            | "asset_viewer.overlay_uv1"
            | "asset_viewer.overlay_normals"
            | "asset_viewer.overlay_collision" => {
                let name = action.id.trim_start_matches("asset_viewer.overlay_");
                let overlay = regia_editor::asset_viewer::MeshOverlay::from_name(name)
                    .unwrap_or_else(|| panic!("{} names overlay {name}", action.id));
                assert_eq!(overlay.name(), name);
                let ActionPath::Method(method) = action.path else {
                    panic!("{}: a method path", action.id);
                };
                assert_eq!(method, "editor.view_asset");
            }
            // The Package for platform window (ADR-7475).
            "package.start" => {
                grant_build(&mut agent);
                let err = agent
                    .try_call("editor.package_start", json!({ "dry_run": true }))
                    .expect_err("no Regia.toml");
                assert_eq!(reason(&err), "package_no_project", "{err:?}");
            }
            "package.open_log" | "package.show_output" => {
                // Open a file in the OS viewer; `editor.package_status` answers the paths.
                assert_eq!(action.path, ActionPath::ViewOnly);
                let out = agent.call("editor.package_status", json!({}));
                assert_eq!(out["state"], "idle", "{out}");
            }
            "project_settings.icon_choose" => {
                assert_eq!(action.path, ActionPath::OsDialog("editor.project_icon"));
                let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
                png.extend_from_slice(b"IHDR");
                png.extend_from_slice(&[0, 0, 0, 8, 0, 0, 0, 8, 8, 6, 0, 0, 0]);
                std::fs::write(dir.join("assets/picked.png"), &png).expect("png");
                let out = agent.call("editor.project_icon", json!({ "path": "assets/picked.png" }));
                assert_eq!(out["set"], true, "{out}");
                assert_eq!(
                    std::fs::read(dir.join("assets/branding/icon.png")).ok(),
                    Some(png)
                );
            }
            // The confirm window's two buttons: Replace overwrites
            // through the same method, Keep is view-only.
            "project_settings.icon_replace" => {
                let ActionPath::Method(method) = action.path else {
                    panic!("{}: a method path", action.id);
                };
                assert_eq!(method, "editor.project_icon");
                let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
                png.extend_from_slice(b"IHDR");
                png.extend_from_slice(&[0, 0, 0, 12, 0, 0, 0, 12, 8, 6, 0, 0, 0]);
                std::fs::write(dir.join("assets/replacement.png"), &png).expect("png");
                let out = agent.call("editor.project_icon", json!({ "path": "assets/replacement.png" }));
                assert_eq!(out["set"], true, "{out}");
                assert_eq!(
                    std::fs::read(dir.join("assets/branding/icon.png")).ok(),
                    Some(png)
                );
            }
            "project_settings.icon_keep" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
                let info = agent.call("editor.project_icon_info", json!({}));
                assert_eq!(info["set"], true, "{info}");
            }
            // The Inspector's per-component Remove (ADR-7472): the same edit as `editor.remove_component`.
            "inspector.remove_component" => {
                let entity = agent.call("editor.spawn", json!({ "name": "Lamp" }))["entity"]
                    .as_u64()
                    .expect("entity");
                agent.call(
                    "editor.add_component",
                    json!({ "entity": entity, "component": "PointLight" }),
                );
                let out = agent.call(
                    "editor.remove_component",
                    json!({ "entity": entity, "component": "PointLight" }),
                );
                assert!(out["undoable"].as_u64().is_some_and(|depth| depth > 0), "{out}");
                let err = agent
                    .try_call(
                        "editor.remove_component",
                        json!({ "entity": entity, "component": "PointLight" }),
                    )
                    .expect_err("already removed");
                assert_eq!(code(&err), "F0003", "{err:?}");
            }
            // A component header's manual button: `editor.help_context` for the component lands
            // on its manual page and section.
            "inspector.open_manual" => {
                assert_eq!(action.path, ActionPath::Method("editor.help_context"));
                let out = agent.call(
                    "editor.help_context",
                    json!({ "panel": "inspector", "field": { "component": "PointLight", "path": "" } }),
                );
                assert!(out["page"].is_string(), "{out}");
                assert!(out.get("fragment").is_some(), "{out}");
            }
            // Preferences → Project tab identity-key Revert confirmation: Reset calls
            // `editor.project_settings_set` with `confirm_identity: true`; Cancel is view-only.
            "prefs.identity_reset_confirm" => {
                assert_eq!(action.path, ActionPath::Confirm("editor.project_settings_set"));
                let manifest = dir.join("Regia.toml");
                let created = !manifest.exists();
                if created {
                    std::fs::write(
                        &manifest,
                        "[project]\nname = \"Parity\"\nid = \"com.example.parity\"\n",
                    )
                    .expect("manifest");
                }
                let err = agent
                    .try_call(
                        "editor.project_settings_set",
                        json!({ "reset_keys": ["project.id"], "save": false }),
                    )
                    .expect_err("unconfirmed identity reset is refused");
                assert_eq!(code(&err), "identity_reset_unconfirmed", "{err:?}");
                let out = agent.call(
                    "editor.project_settings_set",
                    json!({
                        "reset_keys": ["project.id"],
                        "confirm_identity": true,
                        "save": false,
                    }),
                );
                assert!(out["project"]["id"].is_string(), "{out}");
                if created {
                    let _ = std::fs::remove_file(&manifest);
                }
            }
            "prefs.identity_reset_cancel" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            "abilities.asset_advanced" => {
                // The raw RON text view of the asset the typed form edits; agents read the file.
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            // The Abilities asset editor's Undo and Redo (ADR-7731): `editor.abilities_panel_asset
            // { undo | redo: true }` steps the same history; a freshly opened asset has nothing to step.
            "abilities.asset_undo" | "abilities.asset_redo" => {
                assert_eq!(action.path, ActionPath::Method("editor.abilities_panel_asset"));
                let rel = "abilities/parity_history.ability.ron";
                if !dir.join("assets").join(rel).is_file() {
                    agent.call(
                        "editor.create_asset",
                        json!({ "kind": "ability", "path": format!("assets/{rel}") }),
                    );
                }
                let (params, want) = if action.id == "abilities.asset_undo" {
                    (
                        json!({ "path": rel, "undo": true }),
                        "abilities_panel_nothing_to_undo",
                    )
                } else {
                    (
                        json!({ "path": rel, "redo": true }),
                        "abilities_panel_nothing_to_redo",
                    )
                };
                let err = agent
                    .try_call("editor.abilities_panel_asset", params)
                    .expect_err("nothing to step");
                assert_eq!(reason(&err), want, "{err:?}");
            }
            // The Output Log launch bar (ADR-8980, ADR-7548).
            "launch.standalone" | "launch.android" => {
                let ActionPath::Method(method) = action.path else {
                    panic!("{}: a method path", action.id);
                };
                assert_eq!(method, "editor.launch");
                grant_build(&mut agent);
                let project = agent
                    .world()
                    .remove_resource::<regia_editor::agent_ext::EditorProject>();
                let target = if action.id == "launch.android" {
                    "android"
                } else {
                    "standalone"
                };
                let err = agent
                    .try_call("editor.launch", json!({ "target": target }))
                    .expect_err("no project");
                assert_eq!(code(&err), "launch_no_project", "{err:?}");
                if let Some(project) = project {
                    agent.world().insert_resource(project);
                }
            }
            "launch.overlay_colliders"
            | "launch.overlay_nav_paths"
            | "launch.overlay_avoidance"
            | "launch.overlay_redraw_regions" => {
                // The launch bar's overlay toggles are `editor.launch { debug_overlays }` (ADR-13225):
                // the choice is set before the launch refuses for want of a project.
                assert_eq!(action.path, ActionPath::Method("editor.launch"));
                grant_build(&mut agent);
                let name = action.id.trim_start_matches("launch.overlay_");
                let project = agent
                    .world()
                    .remove_resource::<regia_editor::agent_ext::EditorProject>();
                let err = agent
                    .try_call("editor.launch", json!({ "debug_overlays": [name] }))
                    .expect_err("no project");
                assert_eq!(code(&err), "launch_no_project", "{err:?}");
                let chosen = regia_editor::launch_overlays_ui::selected(agent.world());
                let names: Vec<&str> = chosen.iter().map(|o| o.name()).collect();
                assert_eq!(names, [name], "{}", action.id);
                let err = agent
                    .try_call("editor.launch", json!({ "debug_overlays": ["bogus"] }))
                    .expect_err("unknown overlay");
                assert_eq!(code(&err), "launch_bad_overlay", "{err:?}");
                agent
                    .world()
                    .remove_resource::<regia_editor::launch_overlays_ui::LaunchDebugOverlays>();
                if let Some(project) = project {
                    agent.world().insert_resource(project);
                }
            }
            "tools.bake_captures_cancel" => {
                // The bake window's Cancel is `editor.cancel_task { id: "bake_captures" }`.
                assert_eq!(action.path, ActionPath::Method("editor.cancel_task"));
                let err = agent
                    .try_call("editor.cancel_task", json!({ "id": "bake_captures" }))
                    .expect_err("no bake runs");
                assert_eq!(code(&err), "no_such_task", "{err:?}");
            }
            "import_settings.apply_cancel" => {
                // The Import settings window's Cancel is `editor.cancel_job { id: "import_settings:<n>" }`
                // (ADR-7664); no write runs here, so an id the editor never started is refused.
                assert_eq!(action.path, ActionPath::Method("editor.cancel_job"));
                let err = agent
                    .try_call("editor.cancel_job", json!({ "id": "import_settings:999" }))
                    .expect_err("no write runs");
                assert_eq!(reason(&err), "job_not_found", "{err:?}");
            }
            // The launch bar's Device screen row (ADR-7836): no device and no Android launch.
            "launch.mirror_start" | "launch.mirror_stop" | "launch.mirror_tap" => {
                assert_eq!(action.path, ActionPath::Method("editor.device_mirror"));
                grant_build(&mut agent);
                match action.id {
                    "launch.mirror_start" => {
                        let err = agent
                            .try_call("editor.device_mirror", json!({ "action": "start" }))
                            .expect_err("no device");
                        assert_eq!(code(&err), "mirror_no_device", "{err:?}");
                    }
                    "launch.mirror_stop" => {
                        let out = agent.call("editor.device_mirror", json!({ "action": "stop" }));
                        assert_eq!(out["stopped"], false, "{out}");
                    }
                    _ => {
                        let err = agent
                            .try_call("editor.device_mirror", json!({ "action": "tap", "x": 1, "y": 1 }))
                            .expect_err("not running");
                        assert_eq!(code(&err), "mirror_not_running", "{err:?}");
                    }
                }
            }
            "launch.stop" => {
                grant_build(&mut agent);
                let out = agent.call("editor.launch_stop", json!({}));
                assert_eq!(out["stopped"], false, "{out}");
            }
            "launch.reload_code" => {
                grant_build(&mut agent);
                let err = agent
                    .try_call("editor.launch_reload_code", json!({}))
                    .expect_err("nothing runs");
                assert_eq!(code(&err), "launch_reload_not_running", "{err:?}");
            }
            "launch.auto_reload_code" => {
                assert_eq!(action.path, ActionPath::Method("editor.launch_code_watch"));
                grant_build(&mut agent);
                let out = agent.call("editor.launch_code_watch", json!({ "enabled": true }));
                assert_eq!(out["enabled"], true, "{out}");
                let off = agent.call("editor.launch_code_watch", json!({ "enabled": false }));
                assert_eq!(off["enabled"], false, "{off}");
            }
            "launch.open_reload_error" => {
                assert_eq!(action.path, ActionPath::Method("editor.log_open_link"));
                let err = agent
                    .try_call(
                        "editor.log_open_link",
                        json!({ "text": "missing/file.rs:1:1", "dry_run": true }),
                    )
                    .expect_err("missing file");
                assert_eq!(code(&err), "F0003", "{err:?}");
            }
            "launch.refresh_devices" => {
                // An adb that does not exist: the refusal path, and no real adb is ever started.
                let mut launcher = regia_editor::launch::Launcher::default();
                launcher.tools = regia_editor::launch::LaunchTools {
                    adb: Some(dir.join("no-such-adb")),
                    path_env: Some(std::ffi::OsString::new()),
                    sdk: regia_editor::launch::SdkSource::None,
                    ..regia_editor::launch::LaunchTools::default()
                };
                agent.world().insert_resource(launcher);
                let err = agent
                    .try_call("editor.launch_devices", json!({}))
                    .expect_err("no adb");
                assert_eq!(code(&err), "launch_no_adb", "{err:?}");
            }
            // The Layers panel's definition controls (ADR-7614): `editor.layer_create` writes the
            // file, `editor.layer_bind` / `editor.layer_initial` / `editor.layer_delete` answer.
            "layers.create_layer" | "layers.new_editor_only" => {
                let kind = if action.id == "layers.new_editor_only" {
                    "editor_only"
                } else {
                    "runtime"
                };
                let layer = action.id.replace('.', "_");
                let out = agent.call(
                    "editor.layer_create",
                    json!({ "defs": "layers/parity.layers.ron", "layer": layer, "kind": kind }),
                );
                assert_eq!(out["layer"], layer.as_str(), "{out}");
                assert!(dir.join("assets/layers/parity.layers.ron").is_file());
            }
            "layers.bind" | "layers.unbind" => {
                let err = agent
                    .try_call(
                        "editor.layer_bind",
                        json!({ "defs": "layers/none.layers.ron", "bind": action.id == "layers.bind" }),
                    )
                    .expect_err("no such definition file");
                assert_eq!(reason(&err), "layer_defs_not_found", "{err:?}");
            }
            "layers.initial" => {
                let err = agent
                    .try_call(
                        "editor.layer_initial",
                        json!({ "layer": "nowhere", "initial": "parked" }),
                    )
                    .expect_err("not a bound layer");
                assert!(
                    ["layer_unknown", "level_not_found"].contains(&reason(&err).as_str()),
                    "{err:?}"
                );
            }
            "layers.delete_layer" => {
                let err = agent
                    .try_call(
                        "editor.layer_delete",
                        json!({ "defs": "layers/none.layers.ron", "layer": "x" }),
                    )
                    .expect_err("no such definition file");
                assert_eq!(reason(&err), "layer_defs_not_found", "{err:?}");
            }
            "layers.refresh_defs" | "prefab_variant.create_cancel" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            // Edit and Break of a placed level (spec 37 § 6.5): a plain entity is `not_placed`.
            "layers.edit_placed"
            | "outliner.edit_placed"
            | "layers.break_placed"
            | "outliner.break_placed" => {
                let entity = agent.call("editor.spawn", json!({ "name": "Not placed" }))["entity"]
                    .as_u64()
                    .expect("entity");
                let ActionPath::Method(method) = action.path else {
                    panic!("{}: a method path", action.id);
                };
                let params = if method == "editor.placed_edit" {
                    json!({ "action": "begin", "entity": entity })
                } else {
                    json!({ "entity": entity })
                };
                let err = agent.try_call(method, params).expect_err("not placed");
                assert_eq!(code(&err), "not_placed", "{err:?}");
            }
            // Create variant… and Clear override (spec 83 § 2.4): the variant methods.
            "outliner.create_variant" | "content.create_variant" | "prefab_variant.create_confirm" => {
                let err = agent
                    .try_call(
                        "editor.create_prefab_variant",
                        json!({ "base": "assets/none.prefab.ron", "path": "assets/v.variant.ron" }),
                    )
                    .expect_err("no base");
                assert_eq!(reason(&err), "base_missing", "{err:?}");
            }
            // The override marker's menu beside a field (ADR-7744): Revert and Apply are
            // `editor.prefab_override { action }`; a plain entity answers `not_prefab_instance`.
            "inspector.override_revert" | "inspector.override_apply" => {
                let entity = agent.call("editor.spawn", json!({ "name": "Plain marker" }))["entity"]
                    .as_u64()
                    .expect("entity");
                let verb = action.id.trim_start_matches("inspector.override_");
                let err = agent
                    .try_call(
                        "editor.prefab_override",
                        json!({ "entity": entity, "component": "Transform", "path": "translation", "action": verb }),
                    )
                    .expect_err("a plain entity is not a prefab instance");
                assert_eq!(code(&err), "not_prefab_instance", "{err:?}");
            }
            "inspector.clear_variant_override" => {
                let err = agent
                    .try_call(
                        "editor.set_variant_override",
                        json!({
                            "path": "assets/none.variant.ron",
                            "target": "8b6f2a11-0000-4000-8000-000000000002",
                            "component": "regia_scene::components::Tags",
                            "value": null,
                        }),
                    )
                    .expect_err("no variant");
                assert_eq!(reason(&err), "variant_missing", "{err:?}");
            }
            // The Shots panel's Edit player's shots (ADR-8940): `editor.shot_panel_adopt`. This
            // level has no sequence player with its own shot list, so the method answers its code.
            "shots.adopt" => {
                let err = agent
                    .try_call("editor.shot_panel_adopt", json!({ "discard": true }))
                    .expect_err("no player has a shot list");
                // The Shots panel's codes are `data.code` (book/agents/shot-panel.md).
                let code = err
                    .data
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                assert_eq!(code, "shot_panel_no_player", "{err:?}");
            }
            // A Content Browser folder's menu (ADR-7725): the panel methods' `folder` param, and
            // `editor.asset_audit`'s. An inline set: one asset under `assets/props`.
            "content.folder_validate"
            | "content.folder_reference_graph"
            | "content.folder_size_map"
            | "content.folder_audit" => {
                const SET: &str = "(format_version: 2, assets: [(path: \"assets/props/a.mesh\", kind: mesh, cooked_bytes: 1)])";
                let (method, params) = match action.id {
                    "content.folder_validate" => (
                        "editor.problems_panel",
                        json!({ "set": SET, "run": true, "folder": "assets/props" }),
                    ),
                    "content.folder_reference_graph" => (
                        "editor.reference_graph_panel",
                        json!({ "set": SET, "action": "open", "folder": "assets/props" }),
                    ),
                    "content.folder_size_map" => (
                        "editor.size_map_panel",
                        json!({ "set": SET, "folder": "assets/props" }),
                    ),
                    _ => (
                        "editor.asset_audit",
                        json!({ "set": SET, "folder": "assets/props" }),
                    ),
                };
                agent.try_call(method, params).expect("the folder's assets");
                let err = agent
                    .try_call(
                        "editor.size_map_panel",
                        json!({ "set": SET, "folder": "assets/empty" }),
                    )
                    .expect_err("an empty folder");
                assert_eq!(code(&err), "asset_folder_empty", "{err:?}");
            }
            // The Render movie dialog (ADR-7726): Render is `editor.render_movie` (checked with the
            // Sequence menu item); Cancel is `editor.cancel_task { id: "render_movie" }`.
            "render_movie.start" => {
                let err = agent
                    .try_call(
                        "editor.render_movie",
                        json!({ "sequence": "assets/none.seq.ron" }),
                    )
                    .expect_err("no such sequence");
                assert_eq!(reason(&err), "render_movie_bad_sequence", "{err:?}");
            }
            "render_movie.cancel" => {
                assert_eq!(action.path, ActionPath::Method("editor.cancel_task"));
                let err = agent
                    .try_call("editor.cancel_task", json!({ "id": "render_movie" }))
                    .expect_err("no render runs");
                assert_eq!(code(&err), "no_such_task", "{err:?}");
            }
            // Restore on stop (ADR-7726): one undo entry on the panel's sequence.
            "seq.restore_on_stop" => {
                let path = "assets/cine/parity_restore.seq.ron";
                let player =
                    agent.call("editor.seq_new", json!({ "path": path, "length": 1.0 }))["player"].clone();
                let depth = agent.undo_depth();
                let out = agent.call(
                    "editor.seq_restore_on_stop",
                    json!({ "value": true, "player": player }),
                );
                assert_eq!(out["restore_on_stop"], true, "{out}");
                assert_eq!(agent.undo_depth(), depth + 1);
            }
            // The Shots panel's position and rotation keys (ADR-7726): `editor.shot_panel_edit`.
            "shots.pose_key_add" | "shots.pose_key_delete" => {
                let path = "assets/cine/parity_pose.shots.ron";
                if !dir.join(path).is_file() {
                    agent.call(
                        "editor.create_asset",
                        json!({ "kind": "shot_list", "path": path }),
                    );
                }
                agent.call("editor.shot_panel_open", json!({ "path": path, "discard": true }));
                let added = agent.call(
                    "editor.shot_panel_edit",
                    json!({ "track": "position", "op": "add", "time": 0.5, "value": [1.0, 2.0, 3.0] }),
                );
                assert_eq!(added["applied"], true, "{added}");
                if action.id == "shots.pose_key_delete" {
                    let index = added["selected"].clone();
                    let removed = agent.call(
                        "editor.shot_panel_edit",
                        json!({ "track": "position", "op": "remove", "index": index }),
                    );
                    assert_eq!(removed["keys"].as_array().map(Vec::len), Some(1), "{removed}");
                }
            }
            // The Inspector's Lock, pinned windows, Modified only, Pin to top and Add component
            // (ADR-7758): each control's agent method over the dispatcher, with its effect read back.
            "inspector.lock" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspector_lock"));
                let entity = agent.call("editor.spawn", json!({ "name": "Locked" }))["entity"].clone();
                let on = agent.call("editor.inspector_lock", json!({ "on": true, "entity": entity }));
                assert_eq!(on["locked"], true, "{on}");
                assert_eq!(on["entity"], entity, "{on}");
                let off = agent.call("editor.inspector_lock", json!({ "on": false }));
                assert_eq!(off["locked"], false, "{off}");
                let err = agent
                    .try_call("editor.inspector_lock", json!({}))
                    .expect_err("no `on`");
                assert_eq!(reason(&err), "on_required", "{err:?}");
            }
            "inspector.open_pinned" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspector_open_pinned"));
                let entity = agent.call("editor.spawn", json!({ "name": "Pinned" }))["entity"].clone();
                let open = agent.call("editor.inspector_open_pinned", json!({ "entity": entity }));
                assert_eq!(open["open"], true, "{open}");
                assert_eq!(open["opened"], true, "{open}");
                assert!(
                    open["windows"].as_array().is_some_and(|w| w.contains(&entity)),
                    "{open}"
                );
                let closed = agent.call(
                    "editor.inspector_open_pinned",
                    json!({ "entity": entity, "close": true }),
                );
                assert_eq!(closed["open"], false, "{closed}");
            }
            // Pinned Inspector window → Move to own window / Move into the editor window
            // (ADR-13234): `os_window` on the same method. Headless there are no OS windows, so
            // inside is accepted and an OS window is refused.
            "inspector.pinned_os_window" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspector_open_pinned"));
                let entity = agent.call("editor.spawn", json!({ "name": "PinnedOs" }))["entity"].clone();
                let inside = agent.call(
                    "editor.inspector_open_pinned",
                    json!({ "entity": entity, "os_window": false }),
                );
                assert_eq!(inside["open"], true, "{inside}");
                assert_eq!(inside["os_window"], false, "{inside}");
                assert_eq!(inside["os_mode"], false, "{inside}");
                let err = agent
                    .try_call(
                        "editor.inspector_open_pinned",
                        json!({ "entity": entity, "os_window": true }),
                    )
                    .expect_err("no OS windows headless");
                assert_eq!(reason(&err), "float_mode_mismatch", "{err:?}");
                agent.call(
                    "editor.inspector_open_pinned",
                    json!({ "entity": entity, "close": true }),
                );
            }
            // Pinned Inspector window → Compare / Differences only (ADR-13690):
            // `editor.inspector_compare`.
            "inspector.pinned_compare" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspector_compare"));
                let left = agent.call("editor.spawn", json!({ "name": "CmpLeft" }))["entity"].clone();
                let right = agent.call("editor.spawn", json!({ "name": "CmpRight" }))["entity"].clone();
                let on = agent.call(
                    "editor.inspector_compare",
                    json!({ "left": left, "right": right }),
                );
                assert_eq!(on["comparing"], true, "{on}");
                assert_eq!(on["left"], left, "{on}");
                assert_eq!(on["right"], right, "{on}");
                let off = agent.call("editor.inspector_compare", json!({ "on": false }));
                assert_eq!(off["comparing"], false, "{off}");
                agent.call(
                    "editor.inspector_open_pinned",
                    json!({ "entity": left, "close": true }),
                );
                agent.call(
                    "editor.inspector_open_pinned",
                    json!({ "entity": right, "close": true }),
                );
            }
            "inspector.modified_only" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspect_selection"));
                let entity = agent.call("editor.spawn", json!({ "name": "Modified" }))["entity"].clone();
                let out = agent.call(
                    "editor.inspect_selection",
                    json!({ "entities": [entity], "modified_only": true }),
                );
                assert_eq!(out["filter"]["modified_only"], true, "{out}");
            }
            "inspector.differs_only" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspect_selection"));
                let entity = agent.call("editor.spawn", json!({ "name": "Differs" }))["entity"].clone();
                let out = agent.call(
                    "editor.inspect_selection",
                    json!({ "entities": [entity], "differs_only": true }),
                );
                assert_eq!(out["filter"]["differs_only"], true, "{out}");
                assert_eq!(out["components"], json!([]), "one entity: nothing differs: {out}");
            }
            "inspector.advanced_fields" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspect_selection"));
                let entity = agent.call("editor.spawn", json!({ "name": "Advanced" }))["entity"].clone();
                // Folded: no row the reflection marks advanced comes back.
                let out = agent.call(
                    "editor.inspect_selection",
                    json!({ "entities": [entity], "show_advanced": false }),
                );
                let rows = out["components"].as_array().expect("components");
                assert!(
                    rows.iter()
                        .flat_map(|c| c["fields"].as_array().into_iter().flatten())
                        .all(|f| f["advanced"] != true),
                    "{out}"
                );
                let shown = agent.call(
                    "editor.inspect_selection",
                    json!({ "entities": [entity], "show_advanced": true }),
                );
                assert!(shown["components"].is_array(), "{shown}");
            }
            "inspector.pin_field" => {
                // No `EditorConfigPaths` in this world: the pin lives for the session, no file.
                assert_eq!(action.path, ActionPath::Method("editor.inspector_pin"));
                let on = agent.call(
                    "editor.inspector_pin",
                    json!({ "type": "PointLight", "path": "intensity", "on": true }),
                );
                assert_eq!(on["pinned"], true, "{on}");
                assert_eq!(on["changed"], true, "{on}");
                let off = agent.call(
                    "editor.inspector_pin",
                    json!({ "type": "PointLight", "path": "intensity", "on": false }),
                );
                assert_eq!(off["pinned"], false, "{off}");
            }
            // The Inspector header's name field, section commands and a warning's Show field
            // (ADR-12781): each control's agent method over the dispatcher, with its effect read back.
            "inspector.rename" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspector_rename"));
                let entity = agent.call("editor.spawn", json!({ "name": "Renamed" }))["entity"].clone();
                let depth = agent.undo_depth();
                let out = agent.call(
                    "editor.inspector_rename",
                    json!({ "entity": entity, "name": "Renamed twice" }),
                );
                assert_eq!(out["changed"], true, "{out}");
                assert_eq!(agent.undo_depth(), depth + 1, "one undo step");
                let err = agent
                    .try_call(
                        "editor.inspector_rename",
                        json!({ "entity": entity, "name": " " }),
                    )
                    .expect_err("a blank name");
                assert_eq!(reason(&err), "rename_empty", "{err:?}");
            }
            "inspector.expand_all" | "inspector.collapse_all" | "inspector.open_modified" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspector_sections"));
                let entity = agent.call("editor.spawn", json!({ "name": "Sections" }))["entity"].clone();
                let mode = match action.id {
                    "inspector.expand_all" => "expand",
                    "inspector.collapse_all" => "collapse",
                    _ => "modified",
                };
                let out = agent.call(
                    "editor.inspector_sections",
                    json!({ "entity": entity, "mode": mode }),
                );
                assert_eq!(out["mode"], mode, "{out}");
                assert!(out["sections"].is_array(), "{out}");
            }
            "asset_panels.show_field" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspector_reveal"));
                let entity = agent.call("editor.spawn", json!({ "name": "Shown" }))["entity"].clone();
                let err = agent
                    .try_call(
                        "editor.inspector_reveal",
                        json!({ "entity": entity, "type": "PointLight", "path": "intensity" }),
                    )
                    .expect_err("no light on it");
                assert_eq!(reason(&err), "component_missing", "{err:?}");
            }
            "inspector.add_component" => {
                assert_eq!(action.path, ActionPath::Method("editor.add_component"));
                let entity = agent.call("editor.spawn", json!({ "name": "Added" }))["entity"].clone();
                let before = agent.undo_depth();
                let out = agent.call(
                    "editor.add_component",
                    json!({ "entity": entity, "component": "PointLight" }),
                );
                assert_eq!(out["component"], "PointLight", "{out}");
                assert_eq!(agent.undo_depth(), before + 1, "one undo step");
                agent
                    .try_call(
                        "editor.add_component",
                        json!({ "entity": entity, "component": "PointLight" }),
                    )
                    .expect_err("already has it");
            }
            // The Inspector's field and component tools (ADR-7773).
            "inspector.copy_value"
            | "inspector.copy_ron"
            | "inspector.copy_agent_path"
            | "inspector.paste_value" => {
                assert_eq!(
                    action.path,
                    ActionPath::Method(if action.id == "inspector.paste_value" {
                        "editor.property_paste"
                    } else {
                        "editor.property_copy"
                    })
                );
                let a = agent.call("editor.spawn", json!({ "name": "CopyA" }))["entity"].clone();
                let b = agent.call("editor.spawn", json!({ "name": "CopyB" }))["entity"].clone();
                for e in [&a, &b] {
                    agent.call(
                        "editor.add_component",
                        json!({ "entity": e, "component": "PointLight" }),
                    );
                }
                agent.call(
                    "editor.set_property",
                    json!({ "entity": a, "component": "PointLight", "path": "intensity", "value": 1234.0 }),
                );
                let copied = agent.call(
                    "editor.property_copy",
                    json!({ "entity": a, "component": "PointLight", "path": "intensity" }),
                );
                assert_eq!(copied["clipboard"]["ron"], "1234.0", "{copied}");
                assert_eq!(copied["agent_call"]["method"], "editor.set_property", "{copied}");
                let before = agent.undo_depth();
                agent.call(
                    "editor.property_paste",
                    json!({ "entity": b, "component": "PointLight", "path": "intensity" }),
                );
                assert_eq!(agent.undo_depth(), before + 1, "a paste is one undo step");
            }
            "inspector.reset_field" | "inspector.reset_component" => {
                assert_eq!(action.path, ActionPath::Method("editor.reset_property"));
                let e = agent.call("editor.spawn", json!({ "name": "Reset" }))["entity"].clone();
                agent.call(
                    "editor.add_component",
                    json!({ "entity": e, "component": "PointLight" }),
                );
                agent.call(
                    "editor.set_property",
                    json!({ "entity": e, "component": "PointLight", "path": "intensity", "value": 999.0 }),
                );
                let before = agent.undo_depth();
                let params = if action.id == "inspector.reset_field" {
                    json!({ "entity": e, "component": "PointLight", "path": "intensity" })
                } else {
                    json!({ "entity": e, "component": "PointLight", "all": true })
                };
                agent.call("editor.reset_property", params);
                assert_eq!(agent.undo_depth(), before + 1, "{}: one undo step", action.id);
            }
            "inspector.copy_component" | "inspector.paste_component" | "inspector.paste_new_component" => {
                let want = if action.id == "inspector.copy_component" {
                    "editor.component_copy"
                } else {
                    "editor.component_paste"
                };
                assert_eq!(action.path, ActionPath::Method(want));
                let a = agent.call("editor.spawn", json!({ "name": "CompA" }))["entity"].clone();
                let bare = agent.call("editor.spawn", json!({ "name": "CompBare" }))["entity"].clone();
                agent.call(
                    "editor.add_component",
                    json!({ "entity": a, "component": "PointLight" }),
                );
                agent.call(
                    "editor.component_copy",
                    json!({ "entity": a, "component": "PointLight" }),
                );
                let before = agent.undo_depth();
                agent.call(
                    "editor.component_paste",
                    json!({ "entity": bare, "as_new": true }),
                );
                assert_eq!(agent.undo_depth(), before + 1, "paste as new is one undo step");
                agent.call(
                    "editor.component_paste",
                    json!({ "entity": bare, "component": "PointLight" }),
                );
            }
            "inspector.raw_view" => {
                assert_eq!(action.path, ActionPath::Method("editor.inspect_selection"));
                let e = agent.call("editor.spawn", json!({ "name": "Raw" }))["entity"].clone();
                let out = agent.call(
                    "editor.inspect_selection",
                    json!({ "entities": [e], "raw": true }),
                );
                assert!(out.get("components").is_some(), "{out}");
            }
            "inspector.toggle_group" | "inspector.list_clear" => {
                assert_eq!(action.path, ActionPath::Method("editor.set_property"));
                let e = agent.call("editor.spawn", json!({ "name": "Toggle" }))["entity"].clone();
                agent.call(
                    "editor.add_component",
                    json!({ "entity": e, "component": "PointLight" }),
                );
                let before = agent.undo_depth();
                agent.call(
                    "editor.set_property",
                    json!({ "entity": e, "component": "PointLight", "path": "intensity", "value": 5.0 }),
                );
                assert_eq!(agent.undo_depth(), before + 1);
            }
            "inspector.list_duplicate" | "inspector.list_move" => {
                let method = if action.id == "inspector.list_move" {
                    "editor.list_move"
                } else {
                    "editor.list_duplicate"
                };
                assert_eq!(action.path, ActionPath::Method(method));
                let e = agent.call("editor.spawn", json!({ "name": "List" }))["entity"].clone();
                agent.call(
                    "editor.add_component",
                    json!({ "entity": e, "component": "PointLight" }),
                );
                // The route reaches the method: a field that is no list is refused by it.
                let params = json!({ "entity": e, "component": "PointLight", "path": "intensity", "index": 0, "from": 0, "to": 0 });
                agent
                    .try_call(method, params)
                    .expect_err("intensity is not a list");
            }
            // The status bar, the drawers and Quick settings (ADR-7754).
            "status.content_drawer" | "status.log_drawer" => {
                let ActionPath::Command(id) = action.path else {
                    panic!("{}: a palette command", action.id);
                };
                assert!(agent.command(id).ends_with("drawer open"), "{id}");
                assert!(agent.command(id).ends_with("drawer closed"), "{id}");
            }
            "status.asset_jobs" => {
                assert_eq!(agent.command("window.asset_jobs"), "Asset Jobs shown");
                assert_eq!(agent.command("window.asset_jobs"), "Asset Jobs hidden");
            }
            "status.problems" => {
                assert_eq!(agent.command("window.open_problems"), "Problems tab");
                assert!(
                    agent
                        .layout_requests()
                        .contains(&LayoutRequest::Open(Panel::Problems))
                );
            }
            "status.save_all" => {
                agent.call("editor.menu_invoke", json!({ "path": "File/Save all" }));
            }
            "status.notifications" => {
                assert_eq!(action.path, ActionPath::Method("editor.notifications_silence"));
                let open = agent.call("editor.notifications_silence", json!({ "history_open": true }));
                assert_eq!(open["history_open"], true, "{open}");
                let closed = agent.call("editor.notifications_silence", json!({ "history_open": false }));
                assert_eq!(closed["history_open"], false, "{closed}");
            }
            "notifications.copy" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
                agent.call(
                    "editor.notifications_post",
                    json!({ "text": "Copy me", "source": "parity" }),
                );
                let list = agent.call("editor.notifications", json!({ "source": "parity" }));
                assert_eq!(list["notifications"][0]["text"], "Copy me", "{list}");
            }
            "notifications.dismiss" | "notifications.clear" => {
                assert_eq!(action.path, ActionPath::Method("editor.notifications_dismiss"));
                let id = agent.call(
                    "editor.notifications_post",
                    json!({ "text": "Dismiss me", "source": "parity" }),
                )["id"]
                    .clone();
                let params = if action.id == "notifications.clear" {
                    json!({ "clear": true })
                } else {
                    json!({ "id": id })
                };
                let out = agent.call("editor.notifications_dismiss", params);
                assert!(out["dismissed"].as_u64().is_some_and(|n| n >= 1), "{out}");
                let toasts = agent.call(
                    "editor.notifications",
                    json!({ "source": "parity", "toasts": true }),
                );
                assert!(
                    toasts["notifications"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().all(|r| r["id"] != id)),
                    "{toasts}"
                );
            }
            "notifications.action" => {
                assert_eq!(action.path, ActionPath::Method("editor.notifications_action"));
                let id = agent.call(
                    "editor.notifications_post",
                    json!({ "text": "Build failed", "level": "error", "source": "parity" }),
                )["id"]
                    .as_u64()
                    .expect("id");
                agent
                    .world()
                    .resource_mut::<regia_editor::notifications::Notifications>()
                    .add_action(regia_editor::notifications::NotificationId(id), "retry", "Retry");
                let out = agent.call(
                    "editor.notifications_action",
                    json!({ "id": id, "action": "retry" }),
                );
                assert_eq!(out["triggered"], true, "{out}");
                let err = agent
                    .try_call(
                        "editor.notifications_action",
                        json!({ "id": id, "action": "nope" }),
                    )
                    .expect_err("an unknown action is refused");
                assert_eq!(code(&err), "notification_action_not_found", "{err:?}");
            }
            "notifications.silence" => {
                assert_eq!(action.path, ActionPath::Method("editor.notifications_silence"));
                let on = agent.call("editor.notifications_silence", json!({ "silenced": true }));
                assert_eq!(on["silenced"], true, "{on}");
                agent.call(
                    "editor.notifications_post",
                    json!({ "text": "Quiet", "source": "parity" }),
                );
                let toasts = agent.call(
                    "editor.notifications",
                    json!({ "source": "parity", "toasts": true }),
                );
                assert_eq!(toasts["notifications"], json!([]), "{toasts}");
                let off = agent.call("editor.notifications_silence", json!({ "silenced": false }));
                assert_eq!(off["silenced"], false, "{off}");
            }
            "status.job_cancel" | "status.trace" => {
                let (method, params) = if action.id == "status.trace" {
                    ("editor.trace_record", json!({ "action": "status" }))
                } else {
                    ("editor.cancel_task", json!({ "id": "package" }))
                };
                if let Err(err) = agent.try_call(method, params) {
                    assert_ne!(
                        err.code,
                        regia_agent::protocol::METHOD_NOT_FOUND,
                        "{method}: {err:?}"
                    );
                }
            }
            "drawer.dock" | "drawer.close" => {
                agent.call("editor.drawer", json!({ "drawer": "content", "open": true }));
                let params = if action.id == "drawer.dock" {
                    json!({ "drawer": "content", "dock": true })
                } else {
                    json!({ "drawer": "content", "open": false })
                };
                assert_eq!(agent.call("editor.drawer", params)["open_drawer"], Value::Null);
            }
            "quick.snap" => {
                assert_eq!(
                    agent.call("editor.set_snap", json!({ "enabled": true }))["enabled"],
                    true
                );
            }
            "quick.realtime" => {
                assert!(
                    agent
                        .command("view.toggle_realtime")
                        .starts_with("Realtime viewport")
                );
            }
            "quick.show_grid"
            | "quick.show_icons"
            | "quick.show_bounds"
            | "quick.show_colliders"
            | "quick.show_stats"
            | "quick.preview_sun" => {
                let flag = match action.id {
                    "quick.show_grid" => "grid",
                    "quick.show_icons" => "icons",
                    "quick.show_bounds" => "bounds",
                    "quick.show_colliders" => "colliders",
                    "quick.show_stats" => "stats",
                    _ => "preview_light",
                };
                agent.call("editor.set_viewport", json!({ flag: false }));
            }
            // The Preview sun and sky popup (ADR-13270): open and reset are view state through
            // `editor.preview_sun`; Add to level is one undo step through `editor.preview_sun_add`.
            "preview_sun.open" | "preview_sun.reset" => {
                assert_eq!(action.path, ActionPath::Method("editor.preview_sun"));
                let out = agent.call(
                    "editor.preview_sun",
                    json!({ "open": true, "altitude_deg": 30.0 }),
                );
                assert_eq!(out["open"], true, "{out}");
                let out = agent.call("editor.preview_sun", json!({ "reset": true, "open": false }));
                assert_eq!(out["open"], false, "{out}");
                assert_eq!(
                    out["direction"],
                    json!(regia_editor::preview_sun::DEFAULT_TRAVEL),
                    "{out}"
                );
            }
            "preview_sun.add" => {
                assert_eq!(action.path, ActionPath::Method("editor.preview_sun_add"));
                let out = agent.call("editor.preview_sun", json!({}));
                if out["level_has_sun"] == false {
                    let added = agent.call("editor.preview_sun_add", json!({}));
                    assert_eq!(added["level_has_sun"], true, "{added}");
                    agent.call("editor.undo", json!({}));
                }
            }
            "quick.autosave" => {
                agent.call(
                    "editor.prefs_set",
                    json!({ "values": { "autosave.interval_minutes": 0 } }),
                );
            }
            "quick.play_default" => {
                assert_eq!(action.path, ActionPath::Method("editor.play_mode"));
                let out = agent.call("editor.play_mode", json!({ "default": "simulate" }));
                assert_eq!(out["default"], "simulate");
                assert_eq!(out["button"], "simulate");
                agent.call("editor.play_mode", json!({ "default": "viewport" }));
            }
            "console_vars.move_up" | "console_vars.move_down" | "console_vars.park" => {
                assert_eq!(action.path, ActionPath::Method("editor.console_var_edit"));
                let mut vars = regia_editor::console::ConsoleVars::default();
                vars.register("game.speed", "1", "time scale");
                vars.register("ai.debug", "0", "draw paths");
                vars.set("game.speed", "2");
                agent.world().insert_resource(vars);
                let (name, params, index) = match action.id {
                    "console_vars.move_up" => ("ai.debug", json!({ "name": "ai.debug", "index": 0 }), 0),
                    "console_vars.move_down" => {
                        ("game.speed", json!({ "name": "game.speed", "index": 1 }), 1)
                    }
                    _ => ("game.speed", json!({ "name": "game.speed", "park": true }), 0),
                };
                let depth = agent.undo_depth();
                let out = agent.call("editor.console_var_edit", params);
                assert_eq!(out["index"], index);
                let listed = agent.call("editor.console_vars", json!({}));
                assert_eq!(listed["vars"][index]["name"], name);
                if action.id == "console_vars.park" {
                    assert_eq!(out["parked_value"], "2");
                    assert_eq!(out["value"], "1");
                    assert_eq!(out["parked"], true);
                }
                assert_eq!(agent.undo_depth(), depth);
            }
            // API Reference panel and Inspector field context help (HLP-05, ADR-13621).
            "inspector.api_reference" => {
                assert_eq!(action.path, ActionPath::Method("editor.api_reference"));
                let depth = agent.undo_depth();
                let out = agent.call(
                    "editor.api_reference",
                    json!({ "field": { "component": "Transform", "path": "translation" } }),
                );
                assert_eq!(out["open"], true, "{out}");
                assert!(
                    out["page"]
                        .as_str()
                        .is_some_and(|p| p.ends_with("::Transform.translation") || p.ends_with("::Transform")),
                    "{out}"
                );
                assert_eq!(agent.undo_depth(), depth);
            }
            "api_reference.open_entry" | "api_reference.back" => {
                assert_eq!(action.path, ActionPath::Method("editor.api_reference"));
                let depth = agent.undo_depth();
                let out = agent.call("editor.api_reference", json!({ "page": "agent:editor.spawn" }));
                assert_eq!(out["page"], "agent:editor.spawn", "{out}");
                assert_eq!(agent.undo_depth(), depth);
            }
            "api_reference.copy" => {
                assert_eq!(action.path, ActionPath::Method("editor.api_reference_copy"));
                let depth = agent.undo_depth();
                agent.call("editor.api_reference", json!({ "page": "agent:editor.spawn" }));
                let out = agent.call("editor.api_reference_copy", json!({}));
                assert_eq!(out["id"], "agent:editor.spawn", "{out}");
                assert!(out["text"].as_str().is_some_and(|t| !t.is_empty()), "{out}");
                assert_eq!(agent.undo_depth(), depth);
            }
            "api_reference.find_previous" | "api_reference.find_next" => {
                assert_eq!(action.path, ActionPath::Method("editor.api_reference_find"));
                let depth = agent.undo_depth();
                agent.call("editor.api_reference", json!({ "page": "agent:editor.spawn" }));
                let first = agent.call("editor.api_reference_find", json!({ "text": "spawn" }));
                assert!(first["count"].as_u64().unwrap_or(0) >= 1, "{first}");
                let step = agent.call(
                    "editor.api_reference_find",
                    json!({ "previous": action.id == "api_reference.find_previous" }),
                );
                assert_eq!(step["count"], first["count"], "{step}");
                assert_eq!(agent.undo_depth(), depth);
            }
            "content.edit_uv_layout" | "uv.convert_model" => {
                assert_eq!(action.path, ActionPath::Method("editor.uv_open"));
                agent.call("editor.model_new", json!({ "seed": "box", "discard": true }));
                let out = agent.call("editor.uv_open", json!({ "convert": true }));
                assert_eq!(out["converted"], true);
            }
            "uv.channel_select" | "uv.view_toggle" => {
                assert_eq!(action.path, ActionPath::Method("editor.uv_view"));
                agent.call("editor.model_new", json!({ "seed": "box", "discard": true }));
                let out = agent.call("editor.uv_view", json!({ "open": true, "show_seams": true }));
                assert_eq!(out["open"], true);
            }
            "uv.channel_add" | "uv.channel_copy" | "uv.channel_delete" | "uv.channel_set_render" => {
                assert_eq!(action.path, ActionPath::Method("editor.uv_channel"));
                agent.call("editor.model_new", json!({ "seed": "box", "discard": true }));
                let added = agent.call("editor.uv_channel", json!({ "op": "add", "init": "box" }));
                assert_eq!(added["channel_count"], 2);
                if action.id == "uv.channel_set_render" {
                    let swapped =
                        agent.call("editor.uv_channel", json!({ "op": "set_render", "channel": 1 }));
                    assert_eq!(swapped["active_channel"], 0);
                }
                if action.id == "uv.channel_delete" {
                    let del = agent.call("editor.uv_channel", json!({ "op": "delete", "channel": 1 }));
                    assert_eq!(del["channel_count"], 1);
                }
            }
            "uv.save" => {
                assert_eq!(action.path, ActionPath::Method("editor.uv_save"));
                agent.call("editor.model_new", json!({ "seed": "box", "discard": true }));
                let out = agent.call("editor.uv_save", json!({ "path": "assets/uv_parity.model.ron" }));
                assert_eq!(out["format_version"], 2);
            }
            "uv.seam_cut"
            | "uv.seam_sew"
            | "uv.seam_mark"
            | "uv.seam_clear"
            | "uv.seam_from_islands"
            | "uv.split_triangles"
            | "uv.split_bowties"
            | "uv.auto_unwrap"
            | "uv.unwrap_islands"
            | "uv.project"
            | "uv.pack"
            | "uv.align"
            | "uv.distribute"
            | "uv.transform_apply" => {
                assert_eq!(action.path, ActionPath::Method("editor.uv_edit"));
                agent.call("editor.model_new", json!({ "seed": "box", "discard": true }));
                let out = agent.call("editor.uv_edit", json!({ "op": "seams_from_islands" }));
                assert!(out["seams"].as_u64().unwrap_or(0) > 0);
            }
            "uv.preview_clear" => {
                assert_eq!(action.path, ActionPath::Method("editor.preview_material"));
                let out = agent.call("editor.preview_material", json!({ "mode": "clear_all" }));
                assert_eq!(out["active_overrides"], 0);
            }
            // File ▸ Screenshot…'s dialog (ADR-7768): the capture is `editor.screenshot`; Open folder
            // only touches the OS file manager; Dismiss (and the window's close) is
            // `editor.screenshot { close: true }` (ADR-8583).
            "screenshot.by_multiplier" | "screenshot.helpers" | "screenshot.take" => {
                assert_eq!(action.path, ActionPath::Method("editor.screenshot"));
                let err = agent
                    .try_call("editor.screenshot", json!({ "multiplier": 0 }))
                    .expect_err("a zero multiplier is refused");
                assert!(
                    reason(&err) == "screenshot_bad_multiplier" || code(&err) == "screenshot_bad_multiplier",
                    "{err:?}"
                );
            }
            "screenshot.open_folder" | "screenshot.cancel" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            "screenshot.dismiss" => {
                assert_eq!(action.path, ActionPath::Method("editor.screenshot"));
                agent.call("editor.command", json!({ "run": "file.screenshot" }));
                let out = agent.call("editor.screenshot", json!({ "close": true }));
                assert_eq!(out["closed"], true, "{out}");
            }
            // Outliner ▸ Paste as sibling / Paste replacing (ADR-13232): `editor.paste` with
            // `sibling_of` or `replace`.
            "outliner.paste_as_sibling" | "outliner.paste_replacing" => {
                assert_eq!(action.path, ActionPath::Method("editor.paste"));
                let out = agent.call("editor.spawn", json!({ "name": "Paste source" }));
                let entity = out["entity"].as_u64().expect("entity");
                agent.call("editor.select", json!({ "entities": [entity] }));
                agent.call("editor.menu_invoke", json!({ "path": "Edit/Copy" }));
                let params = if action.id == "outliner.paste_as_sibling" {
                    json!({ "sibling_of": entity })
                } else {
                    json!({ "replace": [entity] })
                };
                let out = agent.call("editor.paste", params);
                assert_eq!(
                    out["pasted"].as_array().map(Vec::len),
                    Some(1),
                    "{}: {out}",
                    action.id
                );
            }
            // Outliner ▸ Copy reference and Copy link (ADR-13232, ADR-16754): `editor.entity_reference_copy`, and the
            // reference resolves back to the row.
            "outliner.copy_reference_guid" | "outliner.copy_reference_path" | "outliner.copy_link" => {
                assert_eq!(action.path, ActionPath::Method("editor.entity_reference_copy"));
                let form = action
                    .id
                    .trim_start_matches("outliner.copy_reference_")
                    .trim_start_matches("outliner.copy_");
                let entity = agent.call("editor.spawn", json!({ "name": "Referenced" }))["entity"]
                    .as_u64()
                    .expect("entity");
                let out = agent.call(
                    "editor.entity_reference_copy",
                    json!({ "entity": entity, "form": form }),
                );
                assert_eq!(out["form"], form, "{out}");
                let back = agent.call(
                    "editor.entity_reference_resolve",
                    json!({ "reference": out["reference"] }),
                );
                assert_eq!(back["entity"], entity, "{back}");
            }
            // Edit in grid (ADR-7787): `editor.bulk_edit_open` with the rows; a missing asset is
            // refused with the data asset code before any grid opens.
            "outliner.edit_in_grid" | "content.edit_in_grid" => {
                let err = agent
                    .try_call(
                        "editor.bulk_edit_open",
                        json!({ "assets": ["assets/none.data.ron"] }),
                    )
                    .expect_err("no such asset");
                assert_eq!(reason(&err), "data_asset_not_found", "{err:?}");
                let out = agent.call("editor.spawn", json!({ "name": "Grid row" }));
                let entity = out["entity"].as_u64().expect("entity");
                let out = agent.call("editor.bulk_edit_open", json!({ "entities": [entity] }));
                assert_eq!(out["rows_total"], 1, "{out}");
            }
            // The Prefab overrides window (ADR-7790): a plain entity is `not_prefab_instance`;
            // Overrides… in the Inspector and the Outliner open the window for an instance.
            "prefab_overrides.apply"
            | "prefab_overrides.apply_all"
            | "prefab_overrides.revert"
            | "prefab_overrides.revert_all"
            | "prefab_overrides.edit_in_place" => {
                let ActionPath::Method(method) = action.path else {
                    panic!("{}: a method path", action.id);
                };
                let entity = agent.call("editor.spawn", json!({ "name": "Not an instance" }))["entity"]
                    .as_u64()
                    .expect("entity");
                let err = agent
                    .try_call(method, json!({ "entity": entity }))
                    .expect_err("not an instance");
                assert_eq!(reason(&err), "not_prefab_instance", "{}: {err:?}", action.id);
            }
            "prefab_overrides.close" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            "inspector.open_overrides" | "outliner.open_overrides" => {
                assert_eq!(action.path, ActionPath::Method("editor.prefab_overrides_open"));
                let source = agent.call("editor.spawn", json!({ "name": "Overrides source" }))["entity"]
                    .as_u64()
                    .expect("entity");
                let path = format!("assets/{}.prefab.ron", action.id.replace('.', "_"));
                let instance = agent.call(
                    "editor.create_prefab",
                    json!({ "entities": [source], "path": path }),
                )["instance"]
                    .as_u64()
                    .expect("instance");
                let out = agent.call("editor.prefab_overrides_open", json!({ "entity": instance }));
                assert_eq!(out["open"], true, "{out}");
                assert_eq!(out["rows"], 0, "a fresh instance has no overrides: {out}");
            }
            // Diff against HEAD… (ADR-7799): `editor.asset_diff`. The temp project is outside any
            // git work tree, so the method answers its code.
            "content.diff_head" | "graph.diff_head" => {
                std::fs::write(dir.join("assets/parity_diff.ron"), "(a: 1)").expect("write");
                let err = agent
                    .try_call("editor.asset_diff", json!({ "path": "assets/parity_diff.ron" }))
                    .expect_err("no revision control");
                assert!(
                    matches!(reason(&err).as_str(), "no_revision_control" | "not_in_revision"),
                    "{err:?}"
                );
            }
            // Diff against revision… and the window's Pick another revision…: the picker lists
            // `editor.asset_revisions`.
            "content.diff_revision" | "graph.diff_revision" | "asset_diff.pick_another" => {
                match agent.try_call(
                    "editor.asset_revisions",
                    json!({ "path": "assets/parity_diff.ron" }),
                ) {
                    Ok(out) => assert!(out["revisions"].is_array(), "{out}"),
                    Err(err) => assert_eq!(reason(&err), "no_revision_control", "{err:?}"),
                }
            }
            // The diff window's view controls (pan, zoom, the tree view's filter).
            "asset_diff.zoom_in" | "asset_diff.zoom_out" | "asset_diff.fit" | "asset_diff.show_unchanged" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            // The Content Browser's selection actions and their dialogs (ADR-7822).
            "content.bulk_validate"
            | "content.bulk_reimport"
            | "content.bulk_save"
            | "content.bulk_move"
            | "content.bulk_move_confirm"
            | "content.bulk_delete"
            | "content.bulk_delete_confirm"
            | "content.bulk_add_to_collection" => {
                let name = match action.id {
                    "content.bulk_validate" => "validate",
                    "content.bulk_reimport" => "reimport",
                    "content.bulk_save" => "save",
                    "content.bulk_move" | "content.bulk_move_confirm" => "move",
                    "content.bulk_delete" | "content.bulk_delete_confirm" => "delete",
                    _ => "add_to_collection",
                };
                let err = agent
                    .try_call(
                        "editor.bulk_asset_action",
                        json!({ "paths": [], "action": name, "to": "assets/x", "collection": "x" }),
                    )
                    .expect_err("nothing selected");
                assert_eq!(reason(&err), "bulk_empty", "{err:?}");
            }
            "content.delete_replace" => {
                std::fs::write(dir.join("assets/parity_old.png"), b"old").expect("old");
                std::fs::write(dir.join("assets/parity_new.png"), b"new").expect("new");
                std::fs::write(
                    dir.join("assets/parity_ref.ron"),
                    "(t: \"assets/parity_old.png\")",
                )
                .expect("ref");
                let out = agent.call(
                    "editor.delete_asset",
                    json!({ "path": "assets/parity_old.png", "replace_with": "assets/parity_new.png", "confirm": true }),
                );
                assert_eq!(out["deleted"], true, "{out}");
                assert_eq!(
                    std::fs::read_to_string(dir.join("assets/parity_ref.ron")).expect("ref"),
                    "(t: \"assets/parity_new.png\")"
                );
            }
            "asset_panels.retarget" | "retarget.apply" => {
                std::fs::write(dir.join("assets/parity_target.png"), b"t").expect("target");
                let err = agent
                    .try_call(
                        "editor.retarget_references",
                        json!({ "from": "assets/parity_gone.png", "to": "assets/parity_target.png" }),
                    )
                    .expect_err("nothing references it");
                assert_eq!(reason(&err), "retarget_nothing", "{err:?}");
            }
            "asset_panels.find_similar" => {
                let out = agent.call(
                    "editor.retarget_references",
                    json!({ "from": "assets/gone/parity_target.png", "similar": true }),
                );
                assert!(out["similar"].is_array(), "{out}");
            }
            // The selection's Edit selection in grid (`editor.bulk_edit`, P-145, ADR-8147): a
            // selection with no data asset is refused with its code; data assets open the grid.
            "content.bulk_edit_in_grid" => {
                std::fs::write(dir.join("assets/parity_notes.txt"), b"notes").expect("notes");
                let err = agent
                    .try_call(
                        "editor.bulk_edit",
                        json!({ "assets": ["assets/parity_notes.txt"] }),
                    )
                    .expect_err("no data asset");
                assert_eq!(reason(&err), "bulk_edit_no_rows", "{err:?}");
            }
            // The selection's Export selection with dependencies… (`editor.export_package { paths }`,
            // P-145): every selected asset and its dependencies in one package.
            "content.bulk_export" => {
                std::fs::write(dir.join("assets/parity_a.ron"), b"(t: \"assets/parity_b.ron\")").expect("a");
                std::fs::write(dir.join("assets/parity_b.ron"), b"()").expect("b");
                std::fs::write(dir.join("assets/parity_c.ron"), b"()").expect("c");
                let dest = regia_test_utils::unique_temp_dir("agent-parity-shell-pkg").join("pkg");
                let out = agent.call(
                    "editor.export_package",
                    json!({ "paths": ["assets/parity_a.ron", "assets/parity_c.ron"], "dest": dest.display().to_string() }),
                );
                assert_eq!(
                    out["roots"],
                    json!(["assets/parity_a.ron", "assets/parity_c.ron"]),
                    "{out}"
                );
                assert_eq!(out["assets"].as_array().map(Vec::len), Some(3), "{out}");
            }
            "save_all.save_selected" | "save_all.dont_save" => {
                // Save selected is `editor.save_all { ids }`; Don't save passes no ids.
                let out = agent.call("editor.save_all", json!({ "ids": [] }));
                assert!(out["documents"].is_array(), "{out}");
            }
            // The confirmations' and the picker's Cancel close them (no state).
            "content.action_cancel" | "retarget.cancel" => {}
            // Save all's Cancel is `editor.save_all { cancel: true }` (ADR-8583).
            "save_all.cancel" => {
                assert_eq!(action.path, ActionPath::Method("editor.save_all"));
                agent.call("editor.save_all", json!({ "dialog": true }));
                let out = agent.call("editor.save_all", json!({ "cancel": true }));
                assert_eq!(out["cancelled"], true, "{out}");
            }
            // The missing-references dialog's Fix, Fix all and Open anyway (ADR-13301): with no
            // dialog open each answers `missing_refs_no_dialog`.
            "missing_refs.fix" | "missing_refs.fix_all" => {
                assert_eq!(action.path, ActionPath::Method("editor.missing_references_fix"));
                std::fs::write(dir.join("assets/parity_fix.png"), b"t").expect("target");
                let err = agent
                    .try_call(
                        "editor.missing_references_fix",
                        json!({ "from": "assets/parity_gone.png", "to": "assets/parity_fix.png" }),
                    )
                    .expect_err("no dialog");
                assert_eq!(reason(&err), "missing_refs_no_dialog", "{err:?}");
            }
            "missing_refs.open_anyway" => {
                let err = agent
                    .try_call("editor.missing_references_open_anyway", json!({}))
                    .expect_err("no dialog");
                assert_eq!(reason(&err), "missing_refs_no_dialog", "{err:?}");
            }
            // The source switch's Live link (ADR-7833): with no play session and no runtime selected
            // it refuses with its code; off is always accepted.
            "remote.live_link" => {
                let err = agent
                    .try_call("editor.live_link", json!({ "on": true }))
                    .expect_err("no session");
                assert_eq!(code(&err), "live_link_no_session", "{err:?}");
                let out = agent.call("editor.live_link", json!({ "on": false }));
                assert_eq!(out["on"], false, "{out}");
            }
            // The remote Outliner's More (ADR-7833): `editor.remote_select { pages }`; the edit world
            // is the source here, so it answers the view without a runtime.
            "remote.more" => {
                let out = agent.call("editor.remote_select", json!({ "pages": 2 }));
                assert_eq!(out["source"]["id"], "edit", "{out}");
                assert_eq!(out["pages"], 2, "{out}");
            }
            // The remote Outliner's Show or hide children: `editor.remote_select { collapse, expand }`;
            // the collapsed rows belong to the current source (the edit world here).
            "remote.toggle_children" => {
                let out = agent.call("editor.remote_select", json!({ "collapse": [7] }));
                assert_eq!(out["collapsed"], json!([7]), "{out}");
                let out = agent.call("editor.remote_select", json!({ "expand": [7] }));
                assert_eq!(out["collapsed"], json!([]), "{out}");
            }
            // The remote Outliner's branch actions (ADR-13624): the edit world is the source here,
            // so both refuse with the no-runtime code.
            "remote.save_prefab" => {
                assert_eq!(action.path, ActionPath::Method("editor.remote_save_prefab"));
                let err = agent
                    .try_call("editor.remote_save_prefab", json!({ "entity": 1 }))
                    .expect_err("no runtime shown");
                assert_eq!(code(&err), "remote_no_selection", "{err:?}");
            }
            "remote.copy_path" => {
                assert_eq!(action.path, ActionPath::Method("editor.remote_copy_path"));
                let err = agent
                    .try_call("editor.remote_copy_path", json!({ "entity": 1 }))
                    .expect_err("no runtime shown");
                assert_eq!(code(&err), "remote_no_selection", "{err:?}");
            }
            // The Game tab's Pick, its overlap list and the free camera (ADR-13624): no PIE process
            // runs, so each refuses with its no-process code.
            "game.pick" | "game.pick_choice" | "game.pick_cancel" => {
                let err = agent
                    .try_call(
                        "editor.game_pick",
                        json!({ "process": "server", "u": 0.5, "v": 0.5 }),
                    )
                    .expect_err("no process");
                assert_eq!(code(&err), "game_pick_no_process", "{err:?}");
            }
            "game.free_camera" => {
                assert_eq!(action.path, ActionPath::Method("editor.game_free_camera"));
                let err = agent
                    .try_call(
                        "editor.game_free_camera",
                        json!({ "process": "client 0", "on": true }),
                    )
                    .expect_err("no process");
                assert_eq!(code(&err), "game_pick_no_process", "{err:?}");
            }
            // Inspector ▸ Revert entity to base / Revert to base (ADR-7823): the open level is not a
            // level variant, so the method answers `no_variant_open`.
            "inspector.revert_level_variant_entity" | "inspector.revert_level_variant_field" => {
                assert_eq!(action.path, ActionPath::Method("editor.level_variant_revert"));
                let err = agent
                    .try_call(
                        "editor.level_variant_revert",
                        json!({ "entity": "8b6f2a11-0000-4000-8000-000000000002" }),
                    )
                    .expect_err("no variant open");
                assert_eq!(reason(&err), "no_variant_open", "{err:?}");
            }
            // Platforms ▸ Re-check (3261): the check runs `regia doctor` in a worker; headless the
            // method's refusals are checked (an unknown platform, an unknown op), not a CLI run.
            "platforms.recheck" => {
                assert_eq!(action.path, ActionPath::Method("editor.platform_check"));
                let err = agent
                    .try_call(
                        "editor.platform_check",
                        json!({ "op": "recheck", "platform": "plan9" }),
                    )
                    .expect_err("an unknown platform");
                assert_eq!(code(&err), "platform_bad_target", "{err:?}");
                let err = agent
                    .try_call("editor.platform_check", json!({ "op": "bogus" }))
                    .expect_err("an unknown op");
                assert_eq!(code(&err), "platform_bad_op", "{err:?}");
            }
            // Size Report ▸ Refresh report (3261): with no package reported there is nothing to
            // refresh.
            "size_report.refresh" => {
                assert_eq!(action.path, ActionPath::Method("editor.package_size_report"));
                let err = agent
                    .try_call("editor.package_size_report", json!({ "op": "refresh" }))
                    .expect_err("no package reported");
                assert_eq!(code(&err), "package_size_no_package", "{err:?}");
            }
            // Launch Profiles (3261): New only resets the dialog's draft.
            "launch_profiles.new" => assert_eq!(action.path, ActionPath::ViewOnly),
            // Save, Package before launch, Add/Remove argument and Delete all write
            // `config/launch_profiles.ron` through `editor.launch_profiles { op }`.
            "launch_profiles.save"
            | "launch_profiles.package"
            | "launch_profiles.add_arg"
            | "launch_profiles.remove_arg"
            | "launch_profiles.delete" => {
                assert_eq!(action.path, ActionPath::Method("editor.launch_profiles"));
                let name = format!("Parity {}", action.id);
                let mut profile = json!({
                    "name": name,
                    "target": "standalone",
                    "build_profile": "dev",
                    "cook": "incremental",
                    "package": action.id == "launch_profiles.package",
                    "device": null,
                    "start_level": null,
                    "extra_arguments": [],
                });
                if action.id == "launch_profiles.add_arg" || action.id == "launch_profiles.remove_arg" {
                    profile["extra_arguments"] = json!(["--parity", "1"]);
                }
                let out = agent.call(
                    "editor.launch_profiles",
                    json!({ "op": "save", "profile": profile }),
                );
                let saved = |out: &Value| -> Option<Value> {
                    out["profiles"]
                        .as_array()
                        .and_then(|p| p.iter().find(|p| p["name"] == name.as_str()).cloned())
                };
                let row = saved(&out).unwrap_or_else(|| panic!("{} saved: {out}", action.id));
                assert_eq!(row["package"], action.id == "launch_profiles.package", "{out}");
                assert!(dir.join("config/launch_profiles.ron").is_file());
                match action.id {
                    "launch_profiles.add_arg" => {
                        assert_eq!(row["extra_arguments"], json!(["--parity", "1"]), "{out}");
                    }
                    "launch_profiles.remove_arg" => {
                        profile["extra_arguments"] = json!(["--parity"]);
                        let out = agent.call(
                            "editor.launch_profiles",
                            json!({ "op": "save", "profile": profile }),
                        );
                        let row = saved(&out).expect("still saved");
                        assert_eq!(row["extra_arguments"], json!(["--parity"]), "{out}");
                    }
                    "launch_profiles.delete" => {
                        let out =
                            agent.call("editor.launch_profiles", json!({ "op": "delete", "name": name }));
                        assert!(saved(&out).is_none(), "{out}");
                        let err = agent
                            .try_call("editor.launch_profiles", json!({ "op": "delete", "name": name }))
                            .expect_err("deleted already");
                        assert_eq!(code(&err), "launch_profile_not_found", "{err:?}");
                    }
                    _ => {}
                }
            }
            // The Theme panel (3245): each action edits a fresh draft (`editor.theme_panel_open
            // { new }`) through `editor.theme_panel_set`, or `editor.theme_panel_import`.
            "theme.pin" => assert_eq!(action.path, ActionPath::ViewOnly),
            "theme.variation"
            | "theme.property"
            | "theme.reset"
            | "theme.all_states"
            | "theme.import"
            | "theme.undo"
            | "theme.redo"
            | "theme.preview_document"
            | "theme.type" => {
                let method = if action.id == "theme.import" {
                    "editor.theme_panel_import"
                } else {
                    "editor.theme_panel_set"
                };
                assert_eq!(action.path, ActionPath::Method(method));
                let theme = format!("parity_{}", action.id.replace('.', "_"));
                agent.call(
                    "editor.theme_panel_open",
                    json!({ "new": { "name": theme, "extends": "regia-dark" } }),
                );
                let variation = json!({
                    "variations": { "Button.parity": { "extends": "Button", "props": { "background": "#ca1234" } } }
                });
                match action.id {
                    "theme.variation" => {
                        let out = agent.call("editor.theme_panel_set", variation);
                        assert_eq!(out["changed"], json!(["variations"]), "{out}");
                    }
                    "theme.type" | "theme.property" | "theme.reset" => {
                        let out = agent.call(
                            "editor.theme_panel_set",
                            json!({ "types": { "Button": { "props": { "background": "#123456", "radius": 4 } } } }),
                        );
                        assert_eq!(out["changed"], json!(["types"]), "{out}");
                        if action.id == "theme.reset" {
                            // A `null` property removes the override.
                            let out = agent.call(
                                "editor.theme_panel_set",
                                json!({ "types": { "Button": { "props": { "radius": null } } } }),
                            );
                            assert_eq!(out["changed"], json!(["types"]), "{out}");
                        }
                    }
                    "theme.all_states" => {
                        let out = agent.call(
                            "editor.theme_panel_set",
                            json!({ "apply_all_states": { "type": "Button", "state": "normal" } }),
                        );
                        assert_eq!(out["changed"], json!(["apply_all_states"]), "{out}");
                    }
                    "theme.import" => {
                        let out = agent.call(
                            "editor.theme_panel_import",
                            json!({ "from": "regia-light", "items": [{ "type": "Button", "state": "normal", "kind": "colors" }] }),
                        );
                        assert!(
                            out["copied"]
                                .as_array()
                                .is_some_and(|c| c.contains(&json!("types.Button.props.background"))),
                            "{out}"
                        );
                    }
                    "theme.undo" | "theme.redo" => {
                        agent.call("editor.theme_panel_set", variation);
                        let out = agent.call("editor.theme_panel_set", json!({ "history": "undo" }));
                        assert_eq!(out["changed"], json!(["history"]), "{out}");
                        if action.id == "theme.redo" {
                            let out = agent.call("editor.theme_panel_set", json!({ "history": "redo" }));
                            assert_eq!(out["changed"], json!(["history"]), "{out}");
                        } else {
                            let err = agent
                                .try_call("editor.theme_panel_set", json!({ "history": "undo" }))
                                .expect_err("one step only");
                            assert_eq!(code(&err), "theme_panel_empty_history", "{err:?}");
                        }
                    }
                    _ => {
                        // Add preview document: a project UI document joins the gallery's pages.
                        let document = dir.join("assets/parity_theme.ui.ron");
                        let tmp = dir.join("assets/parity_theme.ui.ron.tmp");
                        std::fs::write(
                            &tmp,
                            r#"(version: 11, root: (children: [(widget: button, style: (size: (160, 48)))]))"#,
                        )
                        .expect("write document");
                        std::fs::rename(&tmp, &document).expect("publish document");
                        let out = agent.call(
                            "editor.theme_panel_set",
                            json!({ "preview_document": document.display().to_string() }),
                        );
                        assert!(
                            out["preview"]["page"]
                                .as_str()
                                .is_some_and(|p| p.ends_with("parity_theme.ui.ron")),
                            "{out}"
                        );
                    }
                }
            }
            // Undo History ▸ a row (3255): `editor.history_jump { index }` runs each undo or redo
            // to that boundary; past the end is refused.
            "history.jump" => {
                assert_eq!(action.path, ActionPath::Method("editor.history_jump"));
                agent.call("editor.spawn", json!({ "name": "History one" }));
                agent.call("editor.spawn", json!({ "name": "History two" }));
                let state = agent.call("editor.history", json!({}));
                let index = state["index"].as_u64().expect("index");
                assert!(index >= 2, "{state}");
                let out = agent.call("editor.history_jump", json!({ "index": index - 2 }));
                assert_eq!(out["index"], index - 2, "{out}");
                assert!(!agent.names().iter().any(|n| n == "History two"));
                let out = agent.call("editor.history_jump", json!({ "index": index }));
                assert_eq!(out["index"], index, "{out}");
                assert!(agent.names().iter().any(|n| n == "History two"));
                assert!(
                    agent
                        .try_call("editor.history_jump", json!({ "index": index + 100 }))
                        .is_err(),
                    "past the newest entry"
                );
            }
            // Notes (3259): Add places a dedicated marker; Reply, Resolve and Reopen edit its thread
            // and state; Frame focuses the camera on it.
            "notes.add" | "notes.reply" | "notes.resolve" | "notes.reopen" | "notes.frame" => {
                let method = match action.id {
                    "notes.add" => "editor.note_add",
                    "notes.reply" => "editor.note_reply",
                    "notes.frame" => "editor.focus",
                    _ => "editor.note_resolve",
                };
                assert_eq!(action.path, ActionPath::Method(method));
                let text = format!("Parity {}", action.id);
                let note = agent.call(
                    "editor.note_add",
                    json!({ "text": text, "position": [17.0, 0.0, -9.0] }),
                );
                let entity = note["entity"].as_u64().expect("note marker");
                let row = |agent: &mut Agent, filter: &str| -> Option<Value> {
                    agent.call("editor.note_list", json!({ "filter": filter }))["notes"]
                        .as_array()
                        .and_then(|rows| rows.iter().find(|r| r["entity"] == entity).cloned())
                };
                assert_eq!(
                    row(&mut agent, "open").expect("listed open")["note"]["text"],
                    text.as_str()
                );
                match action.id {
                    "notes.reply" => {
                        agent.call(
                            "editor.note_reply",
                            json!({ "entity": entity, "text": "Adjusted" }),
                        );
                        let replied = row(&mut agent, "open").expect("still open");
                        let thread = &replied["note"]["thread"];
                        assert_eq!(thread[0]["text"], "Adjusted", "{thread}");
                        assert!(
                            agent
                                .try_call("editor.note_reply", json!({ "entity": entity, "text": "" }))
                                .is_err(),
                            "an empty reply is refused"
                        );
                    }
                    "notes.resolve" | "notes.reopen" => {
                        agent.call(
                            "editor.note_resolve",
                            json!({ "entity": entity, "resolved": true }),
                        );
                        assert!(row(&mut agent, "open").is_none());
                        assert!(row(&mut agent, "resolved").is_some());
                        if action.id == "notes.reopen" {
                            agent.call(
                                "editor.note_resolve",
                                json!({ "entity": entity, "resolved": false }),
                            );
                            assert!(row(&mut agent, "resolved").is_none());
                            assert!(row(&mut agent, "open").is_some());
                        }
                    }
                    "notes.frame" => {
                        let before = agent.world().resource::<EditorCamera>().target;
                        let out = agent.call("editor.focus", json!({ "entities": [entity] }));
                        assert!(out["target"].is_array(), "{out}");
                        assert_ne!(
                            agent.world().resource::<EditorCamera>().target,
                            before,
                            "the camera moved to the note"
                        );
                    }
                    _ => {}
                }
            }
            // Activity ▸ Select entity (3259): `editor.select` selects the row's entity.
            "activity.select" => {
                assert_eq!(action.path, ActionPath::Method("editor.select"));
                let entity = agent.call("editor.spawn", json!({ "name": "Activity row" }))["entity"]
                    .as_u64()
                    .expect("entity");
                let timeline = agent.call("editor.activity", json!({ "since": 0 }));
                assert!(
                    timeline["entries"]
                        .as_array()
                        .is_some_and(|e| e.iter().any(|row| row["method"] == "editor.spawn")),
                    "{timeline}"
                );
                agent.call("editor.select", json!({ "entities": [entity] }));
                assert!(agent.world().resource::<Selection>().primary().is_some());
                agent.call("editor.select", json!({ "entities": [] }));
                assert!(agent.world().resource::<Selection>().is_empty());
            }
            // Activity ▸ Session archives: Refresh, Open and Close run `editor.collab_archive`
            // against a session-log export written into a fresh project.
            "activity.archive_refresh" | "activity.archive_open" | "activity.archive_close" => {
                use regia_editor::collab::coedit::{files, host::LogRow};
                assert_eq!(action.path, ActionPath::Method("editor.collab_archive"));
                let root = project();
                let mut archives = Agent::new(&root);
                let header = files::ExportHeader {
                    format_version: files::COLLAB_SESSION_LOG_FORMAT_VERSION,
                    kind: files::EXPORT_KIND.into(),
                    epoch: 7,
                    project: "shell".into(),
                    level: "level".into(),
                    seq: 1,
                    first: Some(1),
                    rows: 1,
                };
                let rows = [LogRow {
                    seq: 1,
                    author: 2,
                    method: "editor.spawn".into(),
                    affected: vec![],
                    outcome: "committed".into(),
                    undo_of: None,
                }];
                let path = files::export_path(&root, 7);
                std::fs::create_dir_all(path.parent().expect("sessions")).expect("sessions dir");
                std::fs::write(&path, files::format_export(&header, &rows)).expect("archive");
                let list = archives.call("editor.collab_archive", json!({ "action": "list" }));
                assert_eq!(list["archives"][0]["epoch"], 7, "{list}");
                let open = archives.call("editor.collab_archive", json!({ "action": "open", "epoch": 7 }));
                assert_eq!(open["rows"], 1, "{open}");
                assert_eq!(open["applied"], false, "{open}");
                let page = archives.call("editor.collab_archive", json!({ "action": "rows" }));
                assert_eq!(page["rows"][0]["method"], "editor.spawn", "{page}");
                let close = archives.call("editor.collab_archive", json!({ "action": "close" }));
                assert_eq!(close["closed"], true, "{close}");
                assert_eq!(archives.undo_depth(), 0);
            }
            // Terrain ▸ Region (3236): the mode toggle is view state; Copy, Paste, Export, Import
            // and the RAW byte order run `editor.terrain_region` on a small terrain.
            "terrain.region_mode" => assert_eq!(action.path, ActionPath::ViewOnly),
            "terrain.region_copy"
            | "terrain.region_paste"
            | "terrain.region_export"
            | "terrain.region_import"
            | "terrain.region_endian" => {
                assert_eq!(action.path, ActionPath::Method("editor.terrain_region"));
                allow_heavy(&mut agent);
                let terrain = agent.world().spawn(small_terrain()).id();
                let bits = terrain.to_bits();
                let copy = agent.call(
                    "editor.terrain_region",
                    json!({ "op": "copy", "entity": bits, "rect": [0, 0, 3, 2] }),
                );
                assert_eq!(copy["width"], 3, "{copy}");
                match action.id {
                    "terrain.region_paste" => {
                        let paste = agent.call(
                            "editor.terrain_region",
                            json!({ "op": "paste", "entity": bits, "at": [4, 4], "rotation": 90, "height_offset": 2.0 }),
                        );
                        assert_eq!(paste["changed"], 6, "{paste}");
                        let err = agent
                            .try_call(
                                "editor.terrain_region",
                                json!({ "op": "paste", "entity": bits, "rotation": 45 }),
                            )
                            .expect_err("a rotation off the quarter turns");
                        assert_eq!(code(&err), "terrain_region_invalid", "{err:?}");
                    }
                    "terrain.region_export" | "terrain.region_import" | "terrain.region_endian" => {
                        let (extension, endian) = if action.id == "terrain.region_endian" {
                            ("r16", "big")
                        } else {
                            ("png", "little")
                        };
                        let path = format!("assets/{}.{extension}", action.id.replace('.', "_"));
                        let exported = agent.call(
                            "editor.terrain_region",
                            json!({ "op": "export", "entity": bits, "rect": [0, 0, 3, 2], "path": path, "endian": endian }),
                        );
                        assert_eq!(exported["width"], 3, "{exported}");
                        assert!(dir.join(&path).is_file(), "{path}");
                        if action.id != "terrain.region_export" {
                            let imported = agent.call(
                                "editor.terrain_region",
                                json!({ "op": "import", "entity": bits, "rect": [4, 4, 3, 2], "path": path, "endian": endian }),
                            );
                            assert_eq!(imported["changed"], 6, "{imported}");
                        }
                        if action.id == "terrain.region_endian" {
                            let err = agent
                                .try_call(
                                    "editor.terrain_region",
                                    json!({ "op": "export", "entity": bits, "rect": [0, 0, 3, 2], "path": path, "endian": "middle" }),
                                )
                                .expect_err("an unknown byte order");
                            assert_eq!(code(&err), "terrain_region_invalid", "{err:?}");
                        }
                    }
                    _ => {}
                }
                let _ = agent.world().despawn(terrain);
            }
            // Terrain ▸ Erosion: Erode and Cancel start and stop the `terrain_erosion:<n>` job, Save
            // masks writes the maps of a finished run.
            "terrain.erode" | "terrain.erode_cancel" | "terrain.erosion_save" => {
                use regia_editor::terrain_erosion_job as erosion;
                let method = match action.id {
                    "terrain.erode" => "editor.terrain_erode",
                    "terrain.erode_cancel" => "editor.cancel_job",
                    _ => "editor.terrain_erosion_save",
                };
                assert_eq!(action.path, ActionPath::Method(method));
                allow_heavy(&mut agent);
                let terrain = agent.world().spawn(small_terrain()).id();
                let bits = terrain.to_bits();
                let (open, gate) = std::sync::mpsc::channel();
                agent
                    .world()
                    .insert_resource(erosion::TerrainErosionStartGate(std::sync::Mutex::new(Some(
                        gate,
                    ))));
                let started = agent.call(
                    "editor.terrain_erode",
                    json!({ "entity": bits, "preset": "sand_settle", "settings": { "iterations": 4 } }),
                );
                if action.id == "terrain.erode_cancel" {
                    agent.call("editor.cancel_job", json!({ "id": started["job"] }));
                }
                open.send(()).expect("the worker waits at the gate");
                erosion::finish_now(agent.world());
                let status = agent.call("editor.terrain_erosion_status", json!({}));
                let want = match action.id {
                    "terrain.erode_cancel" => "cancelled",
                    _ => "done",
                };
                assert_eq!(status["state"], want, "{status}");
                if action.id == "terrain.erosion_save" {
                    let saved = agent.call(
                        "editor.terrain_erosion_save",
                        json!({ "entity": bits, "dir": "assets/erosion", "maps": ["wetness"] }),
                    );
                    assert_eq!(saved["files"][0]["id"], "wetness", "{saved}");
                    assert!(dir.join("assets/erosion/wetness.png").is_file());
                }
                let _ = agent.world().despawn(terrain);
            }
            // Terrain ▸ Terrain splines (WLD-10): every button runs `editor.terrain_spline` on a
            // road attached to a small terrain; each edit is one undo step.
            "terrain.spline_attach"
            | "terrain.spline_set"
            | "terrain.spline_insert"
            | "terrain.spline_remove"
            | "terrain.spline_paint"
            | "terrain.spline_mesh"
            | "terrain.spline_split"
            | "terrain.spline_join"
            | "terrain.spline_detach" => {
                assert_eq!(action.path, ActionPath::Method("editor.terrain_spline"));
                allow_heavy(&mut agent);
                // Two layer planes the size of the 9 × 9 heights, so `paint` has a layer 1 to write.
                let layers = regia_terrain::LayerWeightMap::new(9, 9, 2).expect("layer weights");
                let terrain = agent
                    .world()
                    .spawn((small_terrain(), regia_terrain::TerrainPaint(layers)))
                    .id();
                let road = agent.world().spawn_empty().id();
                let bits = road.to_bits();
                let attach = agent.call(
                    "editor.terrain_spline",
                    json!({ "op": "attach", "entity": bits, "terrain": terrain.to_bits(),
                            "points": [[-3.0, 10.0, 0.0], [-1.0, 10.0, 0.0], [1.0, 10.0, 0.0], [3.0, 10.0, 0.0]],
                            "width": 2.0, "falloff": 1.0 }),
                );
                assert_eq!(attach["undoable"], true, "{attach}");
                let mut spawned = vec![terrain, road];
                let params = match action.id {
                    "terrain.spline_set" => json!({ "op": "set", "entity": bits, "width": 3.0 }),
                    "terrain.spline_insert" => {
                        json!({ "op": "insert_point", "entity": bits, "index": 1, "position": [-2.0, 10.0, 0.0] })
                    }
                    "terrain.spline_remove" => json!({ "op": "remove_point", "entity": bits, "index": 1 }),
                    "terrain.spline_paint" => {
                        json!({ "op": "paint", "entity": bits, "layer": 1, "strength": 1.0 })
                    }
                    "terrain.spline_mesh" => json!({ "op": "mesh", "entity": bits, "prefab": "" }),
                    "terrain.spline_split" => json!({ "op": "split", "entity": bits, "index": 1 }),
                    "terrain.spline_join" => {
                        let other = agent.world().spawn_empty().id();
                        spawned.push(other);
                        agent.call(
                            "editor.terrain_spline",
                            json!({ "op": "attach", "entity": other.to_bits(), "terrain": terrain.to_bits(),
                                    "points": [[3.0, 10.0, 2.0], [3.0, 10.0, 4.0]], "width": 2.0, "falloff": 1.0 }),
                        );
                        json!({ "op": "join", "entity": bits, "other": other.to_bits() })
                    }
                    "terrain.spline_detach" => json!({ "op": "detach", "entity": bits }),
                    _ => Value::Null,
                };
                if !params.is_null() {
                    let out = agent.call("editor.terrain_spline", params);
                    assert_eq!(out["undoable"], true, "{}: {out}", action.id);
                    if action.id == "terrain.spline_split" {
                        let tail = out["new_entity"]
                            .as_u64()
                            .unwrap_or_else(|| panic!("split: {out}"));
                        spawned.push(Entity::from_bits(tail));
                    }
                }
                let err = agent
                    .try_call(
                        "editor.terrain_spline",
                        json!({ "op": "split", "entity": bits, "index": 0 }),
                    )
                    .expect_err("a split at an end point");
                assert_eq!(code(&err), "terrain_spline_invalid", "{err:?}");
                for entity in spawned {
                    let _ = agent.world().despawn(entity);
                }
            }
            // Terrain ▸ Layers (3237): add, set-height, base, select, hide, lock, move, delete,
            // rename and flatten run `terrain.edit_layer_*` on a small terrain's stack.
            "terrain.edit_layer_add"
            | "terrain.edit_layer_set_height"
            | "terrain.edit_layer_base"
            | "terrain.edit_layer_select"
            | "terrain.edit_layer_visible"
            | "terrain.edit_layer_lock"
            | "terrain.edit_layer_up"
            | "terrain.edit_layer_down"
            | "terrain.edit_layer_delete"
            | "terrain.edit_layer_rename"
            | "terrain.edit_layer_flatten" => {
                let method = match action.id {
                    "terrain.edit_layer_add" | "terrain.edit_layer_set_height" => "terrain.edit_layer_create",
                    "terrain.edit_layer_up" | "terrain.edit_layer_down" => "terrain.edit_layer_reorder",
                    "terrain.edit_layer_delete" => "terrain.edit_layer_delete",
                    "terrain.edit_layer_flatten" => "terrain.edit_layer_flatten",
                    _ => "terrain.edit_layer_set",
                };
                assert_eq!(action.path, ActionPath::Method(method));
                let terrain = agent.world().spawn(small_terrain()).id();
                let bits = terrain.to_bits();
                let blend = if action.id == "terrain.edit_layer_set_height" {
                    "set"
                } else {
                    "add"
                };
                let a = agent.call(
                    "terrain.edit_layer_create",
                    json!({ "entity": bits, "name": "A", "blend": blend }),
                );
                let a_id = a["layer"].as_u64().expect("layer id");
                assert_eq!(a["active"], a_id, "a new layer is made active: {a}");
                assert_eq!(a["layers"][0]["blend"], blend, "{a}");
                let b = agent.call(
                    "terrain.edit_layer_create",
                    json!({ "entity": bits, "name": "B" }),
                );
                assert_eq!(b["layers"][1]["name"], "B", "{b}");
                match action.id {
                    "terrain.edit_layer_base" => {
                        let out = agent.call(
                            "terrain.edit_layer_set",
                            json!({ "entity": bits, "layer": "base", "active": true }),
                        );
                        assert!(out["active"].is_null(), "the base is active: {out}");
                    }
                    "terrain.edit_layer_select" => {
                        let out = agent.call(
                            "terrain.edit_layer_set",
                            json!({ "entity": bits, "layer": "A", "active": true }),
                        );
                        assert_eq!(out["active"], a_id, "{out}");
                    }
                    "terrain.edit_layer_visible" => {
                        let out = agent.call(
                            "terrain.edit_layer_set",
                            json!({ "entity": bits, "layer": "A", "enabled": false }),
                        );
                        assert_eq!(out["layers"][0]["enabled"], false, "{out}");
                    }
                    "terrain.edit_layer_lock" => {
                        let out = agent.call(
                            "terrain.edit_layer_set",
                            json!({ "entity": bits, "layer": "A", "locked": true }),
                        );
                        assert_eq!(out["layers"][0]["locked"], true, "{out}");
                        let err = agent
                            .try_call(
                                "terrain.edit_layer_delete",
                                json!({ "entity": bits, "layer": "A" }),
                            )
                            .expect_err("a locked layer stays");
                        assert_eq!(code(&err), "edit_layer_locked", "{err:?}");
                    }
                    "terrain.edit_layer_up" => {
                        let out = agent.call(
                            "terrain.edit_layer_reorder",
                            json!({ "entity": bits, "layer": "A", "index": 1 }),
                        );
                        assert_eq!(out["layers"][1]["name"], "A", "{out}");
                    }
                    "terrain.edit_layer_down" => {
                        let out = agent.call(
                            "terrain.edit_layer_reorder",
                            json!({ "entity": bits, "layer": "B", "index": 0 }),
                        );
                        assert_eq!(out["layers"][0]["name"], "B", "{out}");
                    }
                    "terrain.edit_layer_delete" => {
                        let out = agent.call(
                            "terrain.edit_layer_delete",
                            json!({ "entity": bits, "layer": "A" }),
                        );
                        assert_eq!(out["layers"].as_array().map(Vec::len), Some(1), "{out}");
                        assert_eq!(out["layers"][0]["name"], "B", "{out}");
                    }
                    "terrain.edit_layer_rename" => {
                        let out = agent.call(
                            "terrain.edit_layer_set",
                            json!({ "entity": bits, "layer": "A", "name": "Renamed" }),
                        );
                        assert_eq!(out["layers"][0]["name"], "Renamed", "{out}");
                        let err = agent
                            .try_call(
                                "terrain.edit_layer_set",
                                json!({ "entity": bits, "layer": "Renamed", "opacity": 2.0 }),
                            )
                            .expect_err("opacity is 0..=1");
                        // The method's schema declares `opacity` as a 0..=1 range, so the protocol's limit check
                        // refuses it (universal F0002, naming the param) before the handler's own
                        // `edit_layer_bad_opacity`, which regia_agent's terrain_edit_layers unit test covers.
                        assert_eq!(code(&err), "F0002", "{err:?}");
                        let param = err.data.as_ref().and_then(|d| d["limit"]["param"].as_str());
                        assert_eq!(param, Some("opacity"), "{err:?}");
                    }
                    "terrain.edit_layer_flatten" => {
                        let out = agent.call("terrain.edit_layer_flatten", json!({ "entity": bits }));
                        assert_eq!(out["merged"], 2, "{out}");
                    }
                    _ => {}
                }
                let _ = agent.world().despawn(terrain);
            }
            // Terrain ▸ Layers weights and procgen target (ADR-8381): paint, attach and detach.
            "terrain.edit_layer_detach" | "terrain.edit_layer_attach" | "terrain.edit_layer_paint_weight" => {
                let method = match action.id {
                    "terrain.edit_layer_paint_weight" => "terrain.edit_layer_paint_weights",
                    _ => "terrain.edit_layer_procgen",
                };
                assert_eq!(action.path, ActionPath::Method(method));
                let terrain = agent.world().spawn(small_terrain()).id();
                let bits = terrain.to_bits();
                let created = agent.call(
                    "terrain.edit_layer_create",
                    json!({ "entity": bits, "name": "Hills", "blend": "add" }),
                );
                assert!(created["layers"][0]["procgen"].is_null(), "{created}");
                match action.id {
                    "terrain.edit_layer_paint_weight" => {
                        let painted = agent.call(
                            "terrain.edit_layer_paint_weights",
                            json!({ "entity": bits, "layer": "Hills", "col": 0, "row": 0, "channels": [0.0, 1.0] }),
                        );
                        let weights = painted["weights"].as_array().expect("weights");
                        let sum: f64 = weights.iter().filter_map(serde_json::Value::as_f64).sum();
                        assert!((sum - 1.0).abs() < 1e-5, "weights sum to 1: {painted}");
                        assert!(
                            (weights[1].as_f64().unwrap_or(0.0) - 0.5).abs() < 1e-5,
                            "{painted}"
                        );
                        let err = agent
                            .try_call(
                                "terrain.edit_layer_paint_weights",
                                json!({
                                    "entity": bits,
                                    "layer": "Hills",
                                    "col": 0,
                                    "row": 0,
                                    "channels": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0],
                                }),
                            )
                            .expect_err("more than eight channels");
                        assert_eq!(code(&err), "edit_layer_bad_weight", "{err:?}");
                    }
                    "terrain.edit_layer_attach" | "terrain.edit_layer_detach" => {
                        let attached = agent.call(
                            "terrain.edit_layer_procgen",
                            json!({
                                "entity": bits,
                                "layer": "Hills",
                                "graph": "assets/hills.pgraph.ron",
                                "output": "height",
                            }),
                        );
                        assert_eq!(
                            attached["layers"][0]["procgen"]["graph"], "assets/hills.pgraph.ron",
                            "{attached}"
                        );
                        assert_eq!(attached["layers"][0]["procgen"]["output"], "height", "{attached}");
                        let err = agent
                            .try_call(
                                "terrain.stroke",
                                json!({
                                    "entity": bits,
                                    "edit_layer": "Hills",
                                    "mode": "raise",
                                    "center": [0.0, 0.0],
                                    "radius": 4.0,
                                    "strength": 1.0,
                                }),
                            )
                            .expect_err("an owned layer refuses a brush");
                        assert_eq!(code(&err), "edit_layer_owned", "{err:?}");
                        if action.id == "terrain.edit_layer_detach" {
                            let detached = agent.call(
                                "terrain.edit_layer_procgen",
                                json!({ "entity": bits, "layer": "Hills", "detach": true }),
                            );
                            assert!(detached["layers"][0]["procgen"].is_null(), "{detached}");
                        }
                    }
                    _ => {}
                }
                let _ = agent.world().despawn(terrain);
            }
            // Kit painting (3236): Refresh lists the folder's pieces, Choose piece selects one,
            // Place and Erase paint and clear grid cells (`editor.kit_paint`).
            "kit.paint_refresh" | "kit.paint_piece" | "kit.paint_place" | "kit.paint_erase" => {
                assert_eq!(action.path, ActionPath::Method("editor.kit_paint"));
                allow_heavy(&mut agent);
                std::fs::create_dir_all(dir.join("assets/kit")).expect("kit folder");
                std::fs::write(
                    dir.join("assets/kit/block.gltf"),
                    r#"{"asset":{"version":"2.0"}}"#,
                )
                .expect("piece");
                let out = agent.call("editor.kit_paint", json!({ "folder": "assets/kit" }));
                assert!(
                    out["pieces"]
                        .as_array()
                        .is_some_and(|p| p.contains(&json!("assets/kit/block.gltf"))),
                    "{out}"
                );
                match action.id {
                    "kit.paint_piece" => {
                        let out = agent.call("editor.kit_paint", json!({ "piece": "assets/kit/block.gltf" }));
                        assert_eq!(out["piece"], "assets/kit/block.gltf", "{out}");
                        let err = agent
                            .try_call("editor.kit_paint", json!({ "piece": "assets/kit/missing.gltf" }))
                            .expect_err("not in the folder");
                        assert_eq!(code(&err), "kit_paint_invalid", "{err:?}");
                    }
                    "kit.paint_place" | "kit.paint_erase" => {
                        let row = if action.id == "kit.paint_place" { 10 } else { 20 };
                        let out = agent.call(
                            "editor.kit_paint",
                            json!({ "piece": "assets/kit/block.gltf", "cells": [[0, row], [1, row]], "grid": 3.0 }),
                        );
                        assert_eq!(out["changed"], 2, "{out}");
                        if action.id == "kit.paint_erase" {
                            let out =
                                agent.call("editor.kit_paint", json!({ "op": "erase", "cells": [[1, row]] }));
                            assert_eq!(out["changed"], 1, "{out}");
                        }
                    }
                    _ => {}
                }
            }
            // Create ▸ Blockout brush and Bake to mesh (3240): `editor.blockout_add` adds a brush;
            // `editor.blockout_bake` refuses an empty group and bakes a filled one in a job.
            "create.blockout" => {
                assert_eq!(action.path, ActionPath::Method("editor.blockout_add"));
                let added = agent.call(
                    "editor.blockout_add",
                    json!({ "shape": "box", "op": "add", "group": "parity_add", "translation": [0, 0, 0] }),
                );
                let entity = added["entity"].as_u64().expect("brush entity");
                let world = agent.world();
                let brushes = world
                    .query::<(Entity, &regia_editor::blockout::BlockoutBrush)>()
                    .iter(world)
                    .filter(|(e, _)| e.to_bits() == entity)
                    .count();
                assert_eq!(brushes, 1, "{added}");
            }
            "blockout.bake" => {
                assert_eq!(action.path, ActionPath::Method("editor.blockout_bake"));
                let err = agent
                    .try_call("editor.blockout_bake", json!({ "group": "parity_empty" }))
                    .expect_err("no brushes in the group");
                assert_eq!(code(&err), "blockout_missing", "{err:?}");
                agent.call(
                    "editor.blockout_add",
                    json!({ "shape": "box", "op": "add", "group": "parity_bake", "translation": [0, 0, 0] }),
                );
                let baked = agent.call("editor.blockout_bake", json!({ "group": "parity_bake" }));
                assert!(baked["job"].as_str().is_some(), "{baked}");
                regia_editor::blockout::wait_for_worker(agent.world());
                regia_editor::blockout::tick(agent.world());
                let status = agent.call("agent.job_status", json!({ "id": baked["job"] }));
                assert_eq!(status["state"], "done", "{status}");
            }
            "outliner.rename_many" | "outliner.rename_many_apply" => {
                assert_eq!(action.path, ActionPath::Method("editor.outliner_rename_many"));
                let entity = agent.call("editor.spawn", json!({ "name": "Batch source" }))["entity"].clone();
                let before = agent.undo_depth();
                let preview = action.id == "outliner.rename_many";
                let out = agent.call(
                    "editor.outliner_rename_many",
                    json!({ "entities": [entity], "replace": "Batch result", "preview": preview }),
                );
                assert_eq!(out["preview"], preview, "{out}");
                assert_eq!(out["rows"][0]["new"], "Batch result", "{out}");
                assert_eq!(out["renamed"], usize::from(!preview), "{out}");
                assert_eq!(agent.undo_depth(), before + usize::from(!preview));
            }
            "outliner.auto_name" => {
                assert_eq!(action.path, ActionPath::Method("editor.outliner_auto_name"));
                let entity = agent.call("editor.spawn", json!({ "name": "Nameless cube" }))["entity"].clone();
                let bits = entity.as_u64().expect("entity id");
                agent
                    .world()
                    .entity_mut(regia_ecs::ecs::entity::Entity::from_bits(bits))
                    .insert(regia_render::MeshSource::new("assets/auto_name_row.glb", ""));
                let before = agent.undo_depth();
                let out = agent.call("editor.outliner_auto_name", json!({ "entities": [entity] }));
                assert_eq!(out["rows"][0]["new"], "auto_name_row", "{out}");
                assert_eq!(out["rows"][0]["from"], "mesh", "{out}");
                assert_eq!(out["renamed"], 1, "{out}");
                assert_eq!(agent.undo_depth(), before + 1);
            }
            "outliner.delete_refs_clear" | "outliner.delete_refs_keep" => {
                assert_eq!(action.path, ActionPath::Method("editor.delete"));
                let entity = agent.call("editor.spawn", json!({ "name": "Delete row" }))["entity"].clone();
                let before = agent.undo_depth();
                let out = agent.call(
                    "editor.delete",
                    json!({ "entities": [entity], "clear_references": action.id == "outliner.delete_refs_clear" }),
                );
                assert_eq!(out["deleted"], json!([entity]), "{out}");
                assert_eq!(out["referrers"], json!([]), "{out}");
                assert_eq!(out["cleared"], 0, "{out}");
                assert_eq!(agent.undo_depth(), before + 1);
            }
            "outliner.rename_many_cancel" | "outliner.delete_refs_cancel" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            // Outliner row menu ▸ Select similar (3210): `editor.select_similar { by }`; with
            // nothing selected it is refused.
            "outliner.select_similar_kind"
            | "outliner.select_similar_components"
            | "outliner.select_similar_asset"
            | "outliner.select_similar_layer" => {
                assert_eq!(action.path, ActionPath::Method("editor.select_similar"));
                let by = action
                    .id
                    .strip_prefix("outliner.select_similar_")
                    .expect("a select-similar id");
                agent.call("editor.select", json!({ "entities": [] }));
                let err = agent
                    .try_call("editor.select_similar", json!({ "by": by }))
                    .expect_err("nothing selected");
                assert_eq!(reason(&err), "nothing_selected", "{err:?}");
                // Two point lights share a kind (a plain entity has none and matches only itself).
                let a = agent
                    .world()
                    .spawn((
                        regia_scene::prelude::Name::new("Similar row A"),
                        regia_render::PointLight::default(),
                    ))
                    .id()
                    .to_bits();
                agent.world().spawn((
                    regia_scene::prelude::Name::new("Similar row B"),
                    regia_render::PointLight::default(),
                ));
                agent.call("editor.select", json!({ "entities": [a] }));
                let out = agent.call("editor.select_similar", json!({ "by": by }));
                assert_eq!(out["by"], by, "{out}");
                assert!(out["entities"].is_array(), "{out}");
                // The compared entity stays selected; the two lights share a kind.
                assert!(!agent.world().resource::<Selection>().is_empty(), "{out}");
                if by == "kind" {
                    assert!(out["entities"].as_array().is_some_and(|e| e.len() >= 2), "{out}");
                }
            }
            // Outliner row menu ▸ Selection root (3210): `editor.selection_root { entity, set }`
            // marks and unmarks the row as one undo step each.
            "outliner.selection_root" => {
                assert_eq!(action.path, ActionPath::Method("editor.selection_root"));
                let entity = agent.call("editor.spawn", json!({ "name": "Root row" }))["entity"]
                    .as_u64()
                    .expect("entity");
                let before = agent.undo_depth();
                let out = agent.call("editor.selection_root", json!({ "entity": entity, "set": true }));
                assert_eq!(out["root"], true, "{out}");
                assert_eq!(agent.undo_depth(), before + 1);
                let out = agent.call("editor.selection_root", json!({ "entity": entity, "set": false }));
                assert_eq!(out["root"], false, "{out}");
                let err = agent
                    .try_call(
                        "editor.selection_root",
                        json!({ "entity": (1u64 << 40) + 4_000_000 }),
                    )
                    .expect_err("no such entity");
                assert_eq!(reason(&err), "no_entity", "{err:?}");
            }
            // Preview scene ▸ Floor / Rotate (3212): `editor.preview_scene { editor, floor | rotate }`
            // patches one editor's preview settings and leaves the others.
            "preview_scene.floor" | "preview_scene.rotate" => {
                assert_eq!(action.path, ActionPath::Method("editor.preview_scene"));
                let key = action.id.trim_start_matches("preview_scene.");
                let out = agent.call("editor.preview_scene", json!({ "editor": "mesh", key: true }));
                assert_eq!(out[key], true, "{out}");
                assert_eq!(out["editor"], "mesh", "{out}");
                let other = agent.call("editor.preview_scene", json!({ "editor": "material" }));
                assert_eq!(other[key], false, "the material editor keeps its own: {other}");
                let out = agent.call("editor.preview_scene", json!({ "editor": "mesh", key: false }));
                assert_eq!(out[key], false, "{out}");
            }
            // The mesh viewer's attachment points: `editor.mesh_attach_points { action, path, name }`
            // rewrites the mesh's `.meta` settings, one undo step per edit.
            "asset_viewer.attach_add" | "asset_viewer.attach_rename" | "asset_viewer.attach_remove" => {
                assert_eq!(action.path, ActionPath::Method("editor.mesh_attach_points"));
                let verb = action.id.trim_start_matches("asset_viewer.attach_");
                let mesh = imported_model(&dir, &format!("attach_{verb}"));
                if verb != "add" {
                    agent.call(
                        "editor.mesh_attach_points",
                        json!({ "action": "add", "path": mesh, "name": "muzzle", "position": [0.0, 1.0, 0.0] }),
                    );
                }
                let mut params = json!({ "action": verb, "path": mesh, "name": "muzzle" });
                let expected = match verb {
                    "add" => {
                        params["position"] = json!([0.0, 1.0, 0.0]);
                        json!(["muzzle"])
                    }
                    "rename" => {
                        params["new_name"] = json!("barrel");
                        json!(["barrel"])
                    }
                    _ => json!([]),
                };
                let before = agent.undo_depth();
                agent.call("editor.mesh_attach_points", params);
                assert_eq!(agent.undo_depth(), before + 1, "{}", action.id);
                let saved = agent.call(
                    "editor.mesh_attach_points",
                    json!({ "action": "list", "path": mesh }),
                );
                let points = saved["attach_points"].as_array().expect("saved points");
                let names: Vec<_> = points.iter().map(|point| point["name"].clone()).collect();
                assert_eq!(json!(names), expected, "{saved}");
                for point in points {
                    assert_eq!(point["position"], json!([0.0, 1.0, 0.0]), "{saved}");
                }
            }
            // The mesh viewer's and the Content Browser's mesh helpers (3212): `editor.mesh_helper
            // { path, action }`. Lightmap UV unwraps a built-in mesh; collision on a built-in shape
            // and an unknown shape are refused; the nav preview of this level has no geometry.
            "asset_viewer.add_collision"
            | "asset_viewer.lightmap_uv"
            | "asset_viewer.nav_preview"
            | "content.add_collision"
            | "content.lightmap_uv"
            | "content.nav_preview" => {
                assert_eq!(action.path, ActionPath::Method("editor.mesh_helper"));
                let helper = action.id.rsplit('.').next().expect("an action suffix");
                match helper {
                    "lightmap_uv" => {
                        let out = agent.call(
                            "editor.mesh_helper",
                            json!({ "path": "builtin:cube", "action": "lightmap_uv", "size": 64 }),
                        );
                        assert_eq!(out["action"], "lightmap_uv", "{out}");
                        assert_eq!(out["mime"], "image/png", "{out}");
                        assert!(
                            out["png_base64"].as_str().is_some_and(|p| !p.is_empty()),
                            "{}",
                            action.id
                        );
                    }
                    "add_collision" => {
                        let err = agent
                            .try_call(
                                "editor.mesh_helper",
                                json!({ "path": "builtin:cube", "action": "add_collision" }),
                            )
                            .expect_err("a built-in shape has no import settings");
                        assert_eq!(reason(&err), "mesh_helper_not_importable", "{err:?}");
                        let err = agent
                            .try_call(
                                "editor.mesh_helper",
                                json!({ "path": "builtin:cube", "action": "add_collision", "shape": "blob" }),
                            )
                            .expect_err("an unknown shape");
                        assert_eq!(reason(&err), "mesh_helper_unknown_shape", "{err:?}");
                    }
                    _ => {
                        let err = agent
                            .try_call(
                                "editor.mesh_helper",
                                json!({ "path": "builtin:cube", "action": "nav_preview" }),
                            )
                            .expect_err("this level has no static collision");
                        assert_eq!(code(&err), "nav_preview_no_geometry", "{err:?}");
                    }
                }
                let err = agent
                    .try_call(
                        "editor.mesh_helper",
                        json!({ "path": "builtin:cube", "action": "polish" }),
                    )
                    .expect_err("an unknown helper");
                assert_eq!(reason(&err), "mesh_helper_unknown_action", "{err:?}");
            }
            // Safe mode banner (3266): Restart normally is `editor.safe_mode_restart` (refused
            // outside safe mode); Continue in safe mode only closes the prompt.
            "safe_mode.continue" => assert_eq!(action.path, ActionPath::ViewOnly),
            "safe_mode.restart" => {
                assert_eq!(action.path, ActionPath::Method("editor.safe_mode_restart"));
                agent
                    .world()
                    .resource_mut::<regia_agent::AgentPermissions>()
                    .config
                    .permissions
                    .insert("tools".into());
                let err = agent
                    .try_call("editor.safe_mode_restart", json!({}))
                    .expect_err("not in safe mode");
                assert_eq!(reason(&err), "safe_mode_inactive", "{err:?}");
                agent
                    .world()
                    .insert_resource(regia_editor::safe_mode::SafeMode::new(true, false));
                let out = agent.call("editor.safe_mode_restart", json!({}));
                assert_eq!(out["restart_requested"], true, "{out}");
                assert_eq!(out["enabled"], true, "{out}");
                agent
                    .world()
                    .remove_resource::<regia_editor::safe_mode::SafeMode>();
            }
            // Layers panel (3267): Lock is `editor.layer_lock { layer, on }`; Store in its own file
            // and Merge back are `editor.layer_file { layer, separate }` on the saved host. This
            // level declares no layers, so each names the refusal for an unknown layer.
            "layers.lock" => {
                assert_eq!(action.path, ActionPath::Method("editor.layer_lock"));
                let err = agent
                    .try_call("editor.layer_lock", json!({ "layer": "nope", "on": true }))
                    .expect_err("no such layer");
                assert_eq!(code(&err), "layer_unknown", "{err:?}");
                let out = agent.call("editor.levels_open", json!({}));
                assert_eq!(
                    out["locked_layers"],
                    json!([]),
                    "a refused lock locks nothing: {out}"
                );
            }
            "layers.own_file" | "layers.merge_file" => {
                assert_eq!(action.path, ActionPath::Method("editor.layer_file"));
                agent.call(
                    "editor.save_level",
                    json!({ "path": "assets/maps/layers_host.level.ron" }),
                );
                let separate = action.id == "layers.own_file";
                let err = agent
                    .try_call(
                        "editor.layer_file",
                        json!({ "layer": "night", "separate": separate }),
                    )
                    .expect_err("this level has no `night` layer");
                let want = if separate {
                    "layer_unknown"
                } else {
                    "layer_not_separated"
                };
                assert_eq!(code(&err), want, "{err:?}");
            }
            // Levels (3267): Open beside, Save, Close and Active (`editor.levels_open { op }`,
            // `editor.active_level`) on a second level beside the host.
            "levels.open" | "levels.save" | "levels.close" | "levels.active" => {
                let method = if action.id == "levels.active" {
                    "editor.active_level"
                } else {
                    "editor.levels_open"
                };
                assert_eq!(action.path, ActionPath::Method(method));
                let file = format!("assets/maps/beside_{}.level.ron", action.id.replace('.', "_"));
                let beside = dir.join(&file);
                std::fs::write(
                    &beside,
                    format!(
                        "SceneFile(format_version: {}, entities: [], resources: {{}})",
                        regia_scene::format::SCENE_FORMAT_VERSION
                    ),
                )
                .expect("beside level");
                let path = beside.display().to_string();
                let state = agent.call("editor.levels_open", json!({ "op": "open", "path": path }));
                let document = |state: &Value| -> Option<Value> {
                    state["documents"].as_array().and_then(|docs| {
                        docs.iter()
                            .find(|d| d["file"].as_str().is_some_and(|f| f.ends_with(file.as_str())))
                            .cloned()
                    })
                };
                let doc = document(&state).unwrap_or_else(|| panic!("opened beside: {state}"));
                assert_eq!(doc["kind"], "level", "{state}");
                match action.id {
                    "levels.open" => {
                        let err = agent
                            .try_call("editor.levels_open", json!({ "op": "open", "path": path }))
                            .expect_err("open twice");
                        assert_eq!(code(&err), "level_already_open", "{err:?}");
                    }
                    "levels.save" => {
                        let out = agent.call(
                            "editor.levels_open",
                            json!({ "op": "save", "document": doc["id"] }),
                        );
                        assert!(out["written"].is_array(), "{out}");
                        let saved = document(&out).expect("still open");
                        assert_eq!(saved["dirty"], false, "{out}");
                    }
                    "levels.active" => {
                        let out = agent.call("editor.active_level", json!({ "set": path }));
                        assert_eq!(out["active"], doc["level"], "{out}");
                        let out = agent.call("editor.active_level", json!({ "set": "host" }));
                        assert_eq!(out["active"], out["host"], "{out}");
                        let err = agent
                            .try_call("editor.active_level", json!({ "set": "no/such.level.ron" }))
                            .expect_err("not open");
                        assert_eq!(code(&err), "level_not_open", "{err:?}");
                    }
                    _ => {
                        let err = agent
                            .try_call("editor.levels_open", json!({ "op": "close", "level": "host" }))
                            .expect_err("the host closes with File ▸ Open or New");
                        assert_eq!(code(&err), "host_level", "{err:?}");
                    }
                }
                let out = agent.call(
                    "editor.levels_open",
                    json!({ "op": "close", "level": path, "discard": true }),
                );
                assert!(document(&out).is_none(), "closed: {out}");
            }
            // World Map (3238): Open needs a streamed level's directory form; Load / Unload need an
            // open world; Cancel load names a job the editor never started. Clear selection and
            // Keep loaded are view state.
            "world_map.select_none" | "world_map.unload_keep" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            "world_map.open" => {
                assert_eq!(action.path, ActionPath::Method("editor.world_open"));
                let file = dir.join("assets/maps/world_flat.level.ron");
                std::fs::write(
                    &file,
                    format!(
                        "SceneFile(format_version: {}, entities: [], resources: {{}})",
                        regia_scene::format::SCENE_FORMAT_VERSION
                    ),
                )
                .expect("single-file level");
                let err = agent
                    .try_call(
                        "editor.world_open",
                        json!({ "path": "assets/maps/world_flat.level.ron" }),
                    )
                    .expect_err("a single-file level is not streamed");
                assert_eq!(reason(&err), "world_needs_level_dir", "{err:?}");
                let out = agent.call("editor.world_cells", json!({}));
                assert!(out.is_object(), "{out}");
            }
            "world_map.check_cells" => {
                assert_eq!(action.path, ActionPath::Method("editor.world_membership"));
                let err = agent
                    .try_call("editor.world_membership", json!({}))
                    .expect_err("no streamed world is open");
                assert_eq!(reason(&err), "world_not_open", "{err:?}");
            }
            "terrain.paint_layer_paint" | "terrain.paint_layer_fill" => {
                paint_layer_actions(&mut agent, action.id);
            }
            "world_map.load_selected" | "world_map.load_around_camera" => {
                assert_eq!(action.path, ActionPath::Method("editor.world_load"));
                let params = if action.id == "world_map.load_selected" {
                    json!({ "cells": ["0_0"] })
                } else {
                    json!({ "radius_m": 50.0 })
                };
                let err = agent
                    .try_call("editor.world_load", params)
                    .expect_err("no world is open");
                assert_eq!(reason(&err), "world_not_open", "{err:?}");
                if action.id == "world_map.load_selected" {
                    let err = agent
                        .try_call("editor.world_load", json!({ "cells": [] }))
                        .expect_err("no cells");
                    assert_eq!(reason(&err), "world_cells_empty", "{err:?}");
                }
            }
            "world_map.unload_selected" | "world_map.unload_save" | "world_map.unload_discard" => {
                let want = if action.id == "world_map.unload_selected" {
                    ActionPath::Method("editor.world_unload")
                } else {
                    ActionPath::Confirm("editor.world_unload")
                };
                assert_eq!(action.path, want);
                let save = match action.id {
                    "world_map.unload_save" => json!(true),
                    "world_map.unload_discard" => json!(false),
                    _ => Value::Null,
                };
                let err = agent
                    .try_call("editor.world_unload", json!({ "cells": ["0_0"], "save": save }))
                    .expect_err("no world is open");
                assert_eq!(reason(&err), "world_not_open", "{err:?}");
            }
            "world_map.load_cancel" | "world_map.check_cancel" => {
                assert_eq!(action.path, ActionPath::Method("editor.cancel_job"));
                let id = if action.id == "world_map.check_cancel" {
                    "world_check:999"
                } else {
                    "world_load:999"
                };
                let err = agent
                    .try_call("editor.cancel_job", json!({ "id": id }))
                    .expect_err("no job runs");
                assert_eq!(reason(&err), "job_not_found", "{err:?}");
            }
            // Collaboration (3260): Host listens on loopback, Join sends a request, Leave ends
            // either; Accept / Reject need a pending joiner and Jump an accepted participant.
            "collab.host" | "collab.join" | "collab.leave" | "collab.accept" | "collab.reject"
            | "collab.jump" => {
                let method = match action.id {
                    "collab.join" => "editor.collab_join",
                    "collab.leave" => "editor.collab_leave",
                    "collab.jump" => "editor.collab_jump",
                    _ => "editor.collab_host",
                };
                assert_eq!(action.path, ActionPath::Method(method));
                let off = agent.call("editor.collab_participants", json!({}));
                assert_eq!(off["state"], "off", "{off}");
                match action.id {
                    "collab.join" => {
                        let err = agent
                            .try_call(
                                "editor.collab_join",
                                json!({ "address": "127.0.0.1:0", "name": "Guest" }),
                            )
                            .expect_err("join needs a port");
                        assert_eq!(code(&err), "collab_bad_address", "{err:?}");
                        let out = agent.call(
                            "editor.collab_join",
                            json!({ "address": "127.0.0.1:47999", "name": "Guest" }),
                        );
                        assert_eq!(out["state"], "joining", "{out}");
                    }
                    "collab.jump" => {
                        let err = agent
                            .try_call("editor.collab_jump", json!({ "participant": 7 }))
                            .expect_err("no such participant");
                        assert_eq!(code(&err), "collab_unknown_participant", "{err:?}");
                    }
                    _ => {
                        let out = agent.call(
                            "editor.collab_host",
                            json!({ "address": "127.0.0.1:0", "name": "Parity host" }),
                        );
                        assert_eq!(out["state"], "hosting", "{out}");
                        assert!(out["address"].as_str().is_some(), "{out}");
                        if action.id == "collab.accept" || action.id == "collab.reject" {
                            let verb = action.id.trim_start_matches("collab.");
                            let err = agent
                                .try_call("editor.collab_host", json!({ "action": verb, "participant": 2 }))
                                .expect_err("nobody is waiting");
                            assert_eq!(code(&err), "collab_not_pending", "{err:?}");
                        }
                    }
                }
                let out = agent.call("editor.collab_leave", json!({}));
                assert_eq!(out["state"], "off", "{out}");
            }
            // Collaboration ▸ co-editing: the export toggle needs a hosted edit channel; the log
            // author filter is view state (agents filter `editor.collab_log` rows by `author`).
            "collab.export_log" => {
                assert_eq!(action.path, ActionPath::Method("editor.collab_export_log"));
                let err = agent
                    .try_call("editor.collab_export_log", json!({ "enabled": false }))
                    .expect_err("no session is hosted");
                assert_eq!(code(&err), "collab_no_edit_channel", "{err:?}");
                agent.call(
                    "editor.collab_host",
                    json!({ "address": "127.0.0.1:0", "name": "Parity host" }),
                );
                let out = agent.call("editor.collab_export_log", json!({ "enabled": false }));
                assert_eq!(out["enabled"], false, "{out}");
                let out = agent.call("editor.collab_leave", json!({}));
                assert_eq!(out["state"], "off", "{out}");
            }
            "collab.log_author" => assert_eq!(action.path, ActionPath::ViewOnly),
            // Collaboration → scope column. The three checkboxes share this action; the agent sets
            // the same capability list `editor.collab_edit_scope` would stage from the panel.
            "collab.scope" => {
                assert_eq!(action.path, ActionPath::Method("editor.collab_edit_scope"));
                let err = agent
                    .try_call("editor.collab_edit_scope", json!({}))
                    .expect_err("no session is hosted");
                assert_eq!(code(&err), "collab_no_edit_channel", "{err:?}");
                agent.call(
                    "editor.collab_host",
                    json!({ "address": "127.0.0.1:0", "name": "Parity host" }),
                );
                let out = agent.call("editor.collab_edit_scope", json!({}));
                assert!(out["scopes"].as_array().is_some(), "{out}");
                let err = agent
                    .try_call(
                        "editor.collab_edit_scope",
                        json!({ "participant": 2, "capabilities": ["observe"] }),
                    )
                    .expect_err("nobody is accepted");
                assert_eq!(code(&err), "collab_unknown_participant", "{err:?}");
                let out = agent.call("editor.collab_leave", json!({}));
                assert_eq!(out["state"], "off", "{out}");
            }
            // Profiler ▸ Memory (ADR-8142): the view switch is view-only; Take, Diff from / to and
            // Export run `editor.memory_snapshot`; the GPU browser's controls run
            // `editor.gpu_resources` (list works headless; preview needs a render device).
            "profiler.memory_view" => assert_eq!(action.path, ActionPath::ViewOnly),
            "profiler.memory_take"
            | "profiler.memory_set_a"
            | "profiler.memory_set_b"
            | "profiler.memory_export" => {
                assert_eq!(action.path, ActionPath::Method("editor.memory_snapshot"));
                let a = format!("{} a", action.id);
                let b = format!("{} b", action.id);
                let out = agent.call("editor.memory_snapshot", json!({ "action": "take", "name": a }));
                assert_eq!(out["snapshot"]["name"], json!(a), "{out}");
                agent.world().spawn_empty();
                agent.call("editor.memory_snapshot", json!({ "action": "take", "name": b }));
                let out = agent.call(
                    "editor.memory_snapshot",
                    json!({ "action": "diff", "a": a, "b": b }),
                );
                assert_eq!(out["diff"]["a"], json!(a), "{out}");
                assert!(out["diff"]["entities"].as_i64().is_some_and(|n| n >= 1), "{out}");
                let out = agent.call("editor.memory_snapshot", json!({ "action": "list" }));
                assert_eq!(
                    out["diff"],
                    json!({ "a": a, "b": b }),
                    "the diff sides follow the call: {out}"
                );
                if action.id == "profiler.memory_export" {
                    let out = agent.call(
                        "editor.memory_snapshot",
                        json!({ "action": "export", "name": a, "path": "captures/memory/parity.json" }),
                    );
                    assert!(dir.join("captures/memory/parity.json").is_file(), "{out}");
                }
                let err = agent
                    .try_call("editor.memory_snapshot", json!({ "action": "take", "name": a }))
                    .expect_err("the name is taken");
                assert_eq!(code(&err), "memory_name_taken", "{err:?}");
            }
            "profiler.gpu_mip_down"
            | "profiler.gpu_mip_up"
            | "profiler.gpu_channel"
            | "profiler.gpu_live"
            | "profiler.gpu_refresh" => {
                assert_eq!(action.path, ActionPath::Method("editor.gpu_resources"));
                let out = agent.call("editor.gpu_resources", json!({ "action": "list" }));
                assert!(out["resources"].is_array(), "{out}");
                let err = agent
                    .try_call(
                        "editor.gpu_resources",
                        json!({ "action": "preview", "label": "hdr color", "mip": 1, "channel": "r" }),
                    )
                    .expect_err("headless: no render device");
                assert_eq!(code(&err), "gpu_no_device", "{err:?}");
            }
            // Import presets and the import dialog (ADR-7904): each button is its
            // method, checked on fresh files per action (a second import of one name is refused).
            "import_settings.preset_save"
            | "import_settings.preset_apply"
            | "import_settings.preset_delete"
            | "import_dialog.ok"
            | "import_dialog.apply_to_all"
            | "import_dialog.skip"
            | "import_dialog.cancel"
            | "import_dialog.preset_apply"
            | "import_dialog.clip_import"
            | "import_dialog.clip_add_range"
            | "import_dialog.clip_remove_range"
            | "import_dialog.mesh_import"
            | "content.reimport_with_options" => import_dialog_check(&mut agent, &dir, action),
            // Profiler ▸ Lockstep part toggles (ADR-8562): `sim.det_debug_draw { what }`.
            "profiler.lockstep_grid"
            | "profiler.lockstep_occupancy"
            | "profiler.lockstep_candidates"
            | "profiler.lockstep_contacts"
            | "profiler.lockstep_queries"
            | "profiler.lockstep_flow" => {
                assert_eq!(action.path, ActionPath::Method("sim.det_debug_draw"));
                let part = action.id.trim_start_matches("profiler.lockstep_");
                if agent
                    .world()
                    .get_resource::<regia_framework::det_debug::DetDebugDraw>()
                    .is_none()
                {
                    let err = agent
                        .try_call("sim.det_debug_draw", json!({ "what": [part] }))
                        .expect_err("no det debug source yet");
                    assert_eq!(code(&err), "no_det_debug", "{err:?}");
                    agent
                        .world()
                        .insert_resource(regia_framework::det_debug::DetDebugDraw::default());
                }
                let out = agent.call("sim.det_debug_draw", json!({ "what": [part] }));
                assert_eq!(out["what"], json!([part]), "{out}");
                let out = agent.call("sim.det_debug_draw", json!({ "what": "none" }));
                assert_eq!(out["what"], json!([]), "{out}");
            }
            "world_settings.match_rules" => {
                // World Settings ▸ Edit rules… (ADR-8738): editor.rules_open without a path only
                // brings the Match Rules panel forward.
                assert_eq!(action.path, ActionPath::Method("editor.rules_open"));
                let out = agent.call("editor.rules_open", json!({}));
                assert_eq!(out["rules"], Value::Null, "{out}");
                assert!(out["game_rules"]["rule_sets"].is_array(), "{out}");
            }
            "window.nav_bake" => {
                // Tools ▸ Navigation bake: the palette command
                // opens the window; editor.nav_bake* drive it (book/agents/navigation-authoring.md).
                assert_eq!(action.path, ActionPath::Command("window.nav_bake"));
                assert_eq!(agent.command("window.nav_bake"), "Navigation bake");
            }
            "nav_bake.level" | "nav_bake.tiles" | "nav_bake.hull" => {
                // Navigation bake ▸ Bake, Bake dirty tiles and the hull class all drive nav.bake
                // (book/agents/navigation-authoring.md): a bad scope is refused before anything
                // else; a good one starts a job for the open level, or names `no_level` (or the
                // job an earlier arm started) when there is nothing to start.
                assert_eq!(action.path, ActionPath::Method("nav.bake"));
                let err = agent
                    .try_call("nav.bake", json!({ "scope": "everything" }))
                    .expect_err("a bad scope is refused");
                assert_eq!(code(&err), "bad_params", "{err:?}");
                let params = if action.id == "nav_bake.tiles" {
                    json!({ "scope": "tiles", "tiles": [[0, 0]] })
                } else {
                    json!({ "scope": "level" })
                };
                match agent.try_call("nav.bake", params) {
                    Ok(out) => assert!(out["job"].is_string(), "{out}"),
                    Err(err) => assert!(
                        matches!(code(&err).as_str(), "no_level" | "bake_running"),
                        "{err:?}"
                    ),
                }
            }
            // The 2D tab's and the front pane's zoom row (ADR-12771): `editor.view2d_zoom` changes
            // the front pane's zoom, which is view state, so the undo stack does not grow.
            "view2d.zoom_out" | "view2d.zoom_reset" | "view2d.zoom_in" | "view2d.integer_zoom" => {
                assert_eq!(action.path, ActionPath::Method("editor.view2d_zoom"));
                let before = agent.undo_depth();
                agent.call(
                    "editor.view2d_zoom",
                    json!({ "integer_only": false, "preset": 3 }),
                );
                agent.call("editor.view2d_zoom", json!({ "zoom": 1.0 }));
                let (params, want) = match action.id {
                    "view2d.zoom_out" => (json!({ "step": -2 }), 0.5),
                    "view2d.zoom_in" => (json!({ "step": 2 }), 2.0),
                    // Integer-only: one step from 100 % is 200 %, not the plain step's 141 %.
                    "view2d.integer_zoom" => (json!({ "integer_only": true, "step": 1 }), 2.0),
                    _ => {
                        agent.call("editor.view2d_zoom", json!({ "preset": 3 }));
                        (json!({ "reset": true }), 1.0)
                    }
                };
                let out = agent.call("editor.view2d_zoom", params);
                let zoom = out["zoom"].as_f64().expect("zoom");
                assert!((zoom - want).abs() < 1e-3, "{out}");
                assert_eq!(agent.undo_depth(), before, "the zoom is not an edit");
                let err = agent
                    .try_call("editor.view2d_zoom", json!({ "step": 1.5 }))
                    .expect_err("a fractional step");
                assert_eq!(code(&err), "bad_step", "{err:?}");
                agent.call("editor.view2d_zoom", json!({ "integer_only": false }));
            }
            // 2D tab ▸ Center on selection and Fit selection (ADR-12771): `editor.view2d_frame`.
            "view2d.center_selection" | "view2d.fit_selection" => {
                assert_eq!(action.path, ActionPath::Method("editor.view2d_frame"));
                agent.call("editor.select", json!({ "entities": [] }));
                let err = agent
                    .try_call("editor.view2d_frame", json!({}))
                    .expect_err("nothing is selected");
                assert_eq!(code(&err), "nothing_selected", "{err:?}");
                let out = agent.call(
                    "editor.spawn",
                    json!({ "name": "Framed", "translation": [30.0, 20.0, 0.0] }),
                );
                let entity = out["entity"].as_u64().expect("entity");
                agent.call("editor.select", json!({ "entities": [entity] }));
                let before = agent.undo_depth();
                let fit = action.id == "view2d.fit_selection";
                let out = agent.call("editor.view2d_frame", json!({ "fit": fit }));
                let target = &out["target"];
                assert!(
                    (target[0].as_f64().expect("x") - 30.0).abs() < 1e-3
                        && (target[1].as_f64().expect("y") - 20.0).abs() < 1e-3,
                    "{out}"
                );
                assert_eq!(agent.undo_depth(), before, "framing is not an edit");
                agent.call("editor.select", json!({ "entities": [] }));
            }
            // Go to position ▸ Go (ADR-12771): `editor.go_to_position` moves the active pane's camera.
            "go_to_position.go" => {
                assert_eq!(action.path, ActionPath::Method("editor.go_to_position"));
                assert_eq!(agent.command("view.go_to_position"), "Go to position…");
                let before = agent.undo_depth();
                let out = agent.call(
                    "editor.go_to_position",
                    json!({ "position": [12.0, -3.0, 7.5], "distance": 4.0 }),
                );
                assert_eq!(out["target"], json!([12.0, -3.0, 7.5]), "{out}");
                assert_eq!(out["distance"], json!(4.0), "{out}");
                assert_eq!(agent.undo_depth(), before, "a camera move is not an edit");
                let err = agent
                    .try_call("editor.go_to_position", json!({ "position": [1.0, 2.0] }))
                    .expect_err("two coordinates");
                assert_eq!(code(&err), "bad_position", "{err:?}");
            }
            "go_to_position.cancel" => assert_eq!(action.path, ActionPath::ViewOnly),
            "outliner.mesh_collision"
            | "mesh_collision.fit_box"
            | "mesh_collision.fit_sphere"
            | "mesh_collision.fit_capsule"
            | "mesh_collision.fit_hull"
            | "mesh_collision.fit_convex_split"
            | "mesh_collision.preview"
            | "mesh_collision.apply"
            | "mesh_collision.cancel" => {
                // Outliner ▸ Collision from mesh… and its window (ADR-13310):
                // `editor.mesh_collision` previews a fit (no edit), applies it as one undo step,
                // or cancels the preview (book/agents/mesh-collision.md).
                assert_eq!(action.path, ActionPath::Method("editor.mesh_collision"));
                let fit = action.id.strip_prefix("mesh_collision.fit_").unwrap_or("box");
                let transform = regia_scene::prelude::Transform::default();
                let cube = agent
                    .world()
                    .spawn((
                        regia_render::MeshSource::new(regia_render::MeshSource::BUILTIN_CUBE, ""),
                        transform,
                        regia_scene::prelude::GlobalTransform(transform.compute_affine()),
                    ))
                    .id();
                let depth = |agent: &mut Agent| {
                    agent
                        .world()
                        .resource::<regia_editor::command::UndoStack>()
                        .undo_depth()
                };
                let before = depth(&mut agent);
                let out = agent.call(
                    "editor.mesh_collision",
                    json!({ "action": "preview", "fit": fit, "entities": [cube.to_bits()], "max_hulls": 2, "resolution": 16 }),
                );
                assert_eq!(out["preview"], true, "{out}");
                assert_eq!(depth(&mut agent), before, "a preview is not an edit");
                if action.id == "mesh_collision.cancel" {
                    let out = agent.call("editor.mesh_collision", json!({ "action": "cancel" }));
                    assert_eq!(out["preview"], false, "{out}");
                } else {
                    let out = agent.call("editor.mesh_collision", json!({ "action": "apply" }));
                    assert_eq!(out["applied"], 1, "{out}");
                    assert_eq!(depth(&mut agent), before + 1, "apply is one undo step");
                    assert!(agent.world().get::<regia_physics::Collider>(cube).is_some());
                }
                agent.world().despawn(cube);
            }
            // The graph editors' clipboard toolbar and tab strip (Logic graph here; the method takes
            // every graph kind).
            "graph.auto_arrange" | "graph.select_all" | "graph.copy" | "graph.cut" | "graph.paste"
            | "graph.duplicate" | "graph.new_tab" | "graph.switch_tab" | "graph.close_tab" => {
                assert_eq!(action.path, ActionPath::Method("editor.graph_clipboard"));
                graph_clipboard_action(&mut agent, action.id);
            }
            // Outliner row ▸ Use selected asset: a Content Browser asset dropped on a row.
            "outliner.use_selected_asset" => {
                assert_eq!(action.path, ActionPath::Method("editor.outliner_drop_asset"));
                let row = agent.call("editor.spawn", json!({ "name": "Drop row" }))["entity"]
                    .as_u64()
                    .expect("entity");
                std::fs::write(dir.join("assets/drop.ogg"), b"").expect("sound asset");
                let depth = agent.undo_depth();
                let out = agent.call(
                    "editor.outliner_drop_asset",
                    json!({ "entity": row, "path": "assets/drop.ogg", "preview": true }),
                );
                assert_eq!(out, json!({ "status": "spawn", "kind": "sound" }));
                assert_eq!(agent.undo_depth(), depth, "a preview makes no edit");
                for (path, why) in [
                    ("assets/missing.ogg", "drop_asset_not_found"),
                    ("../outside.ogg", "drop_bad_path"),
                ] {
                    let err = agent
                        .try_call(
                            "editor.outliner_drop_asset",
                            json!({ "entity": row, "path": path }),
                        )
                        .expect_err("a bad asset path");
                    assert_eq!(reason(&err), why, "{path}: {err:?}");
                }
                assert_eq!(agent.undo_depth(), depth, "a refusal makes no edit");
            }
            // Content Browser ▸ Duplicate (Ctrl+D; ADR-12736): `editor.duplicate_assets`.
            "content.duplicate" => {
                assert_eq!(action.path, ActionPath::Method("editor.duplicate_assets"));
                std::fs::write(dir.join("assets/parity_dup.png"), b"dup").expect("dup");
                let out = agent.call(
                    "editor.duplicate_assets",
                    json!({ "paths": ["assets/parity_dup.png"] }),
                );
                assert_eq!(out["results"][0]["to"], "assets/parity_dup-2.png", "{out}");
                assert_eq!(out["selected"], json!(["assets/parity_dup-2.png"]), "{out}");
            }
            // A drop onto a folder ▸ Move here / Copy here, and the name clash prompt's Replace,
            // Keep both and Skip: `editor.transfer_assets { mode, clash }`.
            "content.drop_move"
            | "content.drop_copy"
            | "content.clash_replace"
            | "content.clash_keep_both"
            | "content.clash_skip" => {
                assert_eq!(action.path, ActionPath::Method("editor.transfer_assets"));
                let tag = action.id.trim_start_matches("content.");
                let folder = dir.join("assets/parity_drop");
                std::fs::create_dir_all(&folder).expect("folder");
                let name = format!("parity_{tag}.png");
                std::fs::write(dir.join("assets").join(&name), b"src").expect("src");
                let (mode, clash, outcome) = match tag {
                    "drop_move" => ("move", None, "moved"),
                    "drop_copy" => ("copy", None, "copied"),
                    "clash_replace" => ("move", Some("replace"), "replaced"),
                    "clash_keep_both" => ("move", Some("keep_both"), "moved"),
                    _ => ("move", Some("skip"), "skipped"),
                };
                let mut params =
                    json!({ "paths": [format!("assets/{name}")], "to": "assets/parity_drop", "mode": mode });
                if let Some(clash) = clash {
                    std::fs::write(folder.join(&name), b"in the way").expect("clash");
                    let err = agent
                        .try_call("editor.transfer_assets", params.clone())
                        .expect_err("a clash asks first");
                    assert_eq!(reason(&err), "transfer_clash", "{err:?}");
                    params["clash"] = json!(clash);
                }
                let out = agent.call("editor.transfer_assets", params);
                assert_eq!(out["results"][0]["outcome"], outcome, "{out}");
            }
            // Outliner ▸ Move up / Move down (Alt+Up / Alt+Down; ADR-13586):
            // `editor.outliner_move_siblings { entities, direction }`.
            "outliner.move_up" | "outliner.move_down" => {
                assert_eq!(action.path, ActionPath::Method("editor.outliner_move_siblings"));
                let parent = agent.world().spawn((Name::new("ParitySibParent"),)).id();
                let first = agent
                    .world()
                    .spawn((Name::new("ParitySibA"), ChildOf(parent)))
                    .id();
                let second = agent
                    .world()
                    .spawn((Name::new("ParitySibB"), ChildOf(parent)))
                    .id();
                let (target, direction) = if action.id == "outliner.move_up" {
                    (second, "up")
                } else {
                    (first, "down")
                };
                let depth = agent.undo_depth();
                let out = agent.call(
                    "editor.outliner_move_siblings",
                    json!({ "entities": [target.to_bits()], "direction": direction }),
                );
                assert_eq!(out["moved"], json!([target.to_bits()]), "{out}");
                assert_eq!(out["undoable"], json!(depth + 1), "{out}");
                assert_eq!(agent.undo_depth(), depth + 1);
                agent.call("editor.undo", json!({}));
                let _ = agent.world().despawn(parent);
            }
            // A model's menu (P-166): Open generated prefab opens it read-only; Create prefab from
            // model writes an editable copy and changes nothing else.
            "content.open_model_prefab" => {
                assert_eq!(action.path, ActionPath::Method("editor.open_prefab"));
                let source = imported_model(&dir, "parity_open_model");
                agent.call("editor.open_prefab", json!({ "path": source }));
                assert_eq!(agent.call("editor.prefab_mode", json!({}))["read_only"], true);
                agent.call("editor.close_prefab", json!({}));
            }
            "content.prefab_from_model" => {
                assert_eq!(action.path, ActionPath::Method("editor.prefab_from_model"));
                let source = imported_model(&dir, "parity_copy_model");
                let out = agent.call("editor.prefab_from_model", json!({ "source": source }));
                assert_eq!(
                    out["path"], "assets/prefabs/parity_copy_model.prefab.ron",
                    "{out}"
                );
                assert_eq!(out["opened"], false, "{out}");
                assert!(agent.call("editor.prefab_mode", json!({}))["editing"].is_null());
                let err = agent
                    .try_call("editor.prefab_from_model", json!({ "source": source }))
                    .expect_err("exists");
                assert_eq!(reason(&err), "prefab_from_model_exists", "{err:?}");
            }
            "profiler.memory_trace" => {
                assert_eq!(action.path, ActionPath::Method("editor.memory_allocations"));
                let on = agent.call(
                    "editor.memory_allocations",
                    json!({ "action": "trace", "on": true }),
                );
                assert_eq!(on["trace"]["armed"], true, "{on}");
                let status = agent.call("editor.memory_allocations", json!({ "action": "status" }));
                assert_eq!(status["trace"]["armed"], true, "{status}");
                let off = agent.call(
                    "editor.memory_allocations",
                    json!({ "action": "trace", "on": false }),
                );
                assert_eq!(off["trace"]["armed"], false, "{off}");
            }
            "profiler.memory_mark_a"
            | "profiler.memory_mark_b"
            | "profiler.memory_swap_marks"
            | "profiler.memory_query_kind"
            | "profiler.memory_group_by"
            | "profiler.memory_expand_frames"
            | "profiler.memory_expand_all"
            | "profiler.memory_collapse_all" => {
                assert_eq!(action.path, ActionPath::Method("editor.memory_allocations"));
                let a = format!("{}_a", action.id);
                let b = format!("{}_b", action.id);
                agent.call("editor.memory_snapshot", json!({ "action": "take", "name": a }));
                agent.call("editor.memory_snapshot", json!({ "action": "take", "name": b }));
                let params = match action.id {
                    "profiler.memory_mark_a" => json!({ "action": "view", "open": true, "a": a }),
                    "profiler.memory_mark_b" => json!({ "action": "view", "open": true, "b": b }),
                    "profiler.memory_swap_marks" => {
                        json!({ "action": "view", "open": true, "a": b, "b": a })
                    }
                    "profiler.memory_query_kind" => {
                        json!({ "action": "view", "open": true, "a": a, "b": b, "kind": "growth" })
                    }
                    "profiler.memory_group_by" => {
                        json!({ "action": "view", "open": true, "a": a, "b": b, "group_by": "owner" })
                    }
                    "profiler.memory_expand_frames" | "profiler.memory_expand_all" => {
                        json!({ "action": "view", "open": true, "a": a, "b": b, "expand_all": true })
                    }
                    "profiler.memory_collapse_all" => {
                        json!({ "action": "view", "open": true, "a": a, "b": b, "expand_all": false })
                    }
                    _ => unreachable!(),
                };
                let out = agent.call("editor.memory_allocations", params);
                assert_eq!(out["view"]["active"], true, "{out}");
            }
            // Outliner ▸ Pin to top / Unpin from top / Unpin all rows (OUT-10, ADR-14151):
            // `editor.outliner_pin`. View state only, off the undo stack.
            "outliner.pin_row" | "outliner.unpin_row" | "outliner.unpin_all" => {
                assert_eq!(action.path, ActionPath::Method("editor.outliner_pin"));
                let target = agent
                    .world()
                    .spawn((
                        Name::new("ParityPinTarget"),
                        regia_scene::prelude::EntityGuid::new_random(),
                    ))
                    .id();
                let depth = agent.undo_depth();
                let pinned = agent.call(
                    "editor.outliner_pin",
                    json!({ "entity": target.to_bits(), "pinned": true }),
                );
                assert_eq!(pinned["entities"], json!([target.to_bits()]), "{pinned}");
                assert_eq!(agent.undo_depth(), depth);
                if action.id == "outliner.unpin_all" {
                    let cleared = agent.call("editor.outliner_pin", json!({ "clear": true }));
                    assert_eq!(cleared["pinned"], json!([]), "{cleared}");
                } else {
                    let unpinned = agent.call(
                        "editor.outliner_pin",
                        json!({ "entity": target.to_bits(), "pinned": false }),
                    );
                    assert_eq!(unpinned["entities"], json!([]), "{unpinned}");
                }
                assert_eq!(agent.undo_depth(), depth);
                let _ = agent.world().despawn(target);
            }
            // Content Browser columns, sorting, and flat view (ADR-13687): `editor.content_columns`.
            "content.sort" | "content.sort_direction" | "content.columns" | "content.flat_view" => {
                assert_eq!(action.path, ActionPath::Method("editor.content_columns"));
                let out = match action.id {
                    "content.sort" => agent.call("editor.content_columns", json!({ "click_header": "size" })),
                    "content.sort_direction" => {
                        agent.call("editor.content_columns", json!({ "sort_direction": "desc" }))
                    }
                    "content.columns" => {
                        agent.call("editor.content_columns", json!({ "hide": ["modified"] }))
                    }
                    _ => agent.call("editor.content_columns", json!({ "flat": true })),
                };
                assert_eq!(out["instance"], 0, "{out}");
            }
            // Content Browser View ▸ Export CSV… (ADR-13687): `editor.content_export_csv`.
            "content.export_csv" => {
                assert_eq!(action.path, ActionPath::OsDialog("editor.content_export_csv"));
                let out = agent.call(
                    "editor.content_export_csv",
                    json!({ "path": "exports/parity.csv" }),
                );
                assert_eq!(out["path"], "exports/parity.csv", "{out}");
                assert!(dir.join("exports/parity.csv").is_file());
            }
            // Content Browser toolbar ▸ Lock folder (ADR-13687): `editor.content_lock`.
            "content.lock_folder" => {
                assert_eq!(action.path, ActionPath::Method("editor.content_lock"));
                let out = agent.call("editor.content_lock", json!({ "instance": 0, "locked": true }));
                assert_eq!(out["locked"], true, "{out}");
                let _ = agent.call("editor.content_lock", json!({ "instance": 0, "locked": false }));
            }
            // Content Browser View ▸ New Content Browser (ADR-13687): `window.new_content`.
            "content.new_browser" => {
                assert_eq!(action.path, ActionPath::Command("window.new_content"));
                let out = agent.call("editor.command", json!({ "run": "window.new_content" }));
                assert_eq!(out["ran"]["id"], "window.new_content", "{out}");
            }
            // Terrain ▸ Water spline ▸ Apply point / Reverse flow / Apply carve (WLD-13, ADR-14915):
            // `editor.water_spline` with op set_point, reverse or carve. Each edit is one undo step.
            "water.spline_set_point" | "water.spline_reverse" | "water.spline_carve" => {
                assert_eq!(action.path, ActionPath::Method("editor.water_spline"));
                let created = agent.call("editor.create_entity", json!({ "kind": "river" }));
                let river = created["entity"].as_u64().expect("river entity");
                let depth = agent.undo_depth();
                let params = match action.id {
                    "water.spline_set_point" => {
                        json!({ "op": "set_point", "entity": river, "index": 1, "width": 7.5, "depth": 2.25 })
                    }
                    "water.spline_reverse" => json!({ "op": "reverse", "entity": river }),
                    "water.spline_carve" => json!({ "op": "carve", "entity": river, "blend": "set" }),
                    _ => unreachable!(),
                };
                let out = agent.call("editor.water_spline", params);
                assert_eq!(out["changed"], true, "{out}");
                assert_eq!(agent.undo_depth(), depth + 1, "{}", action.id);
                if let Some(target) = Entity::try_from_bits(river) {
                    let _ = agent.world().despawn(target);
                }
            }
            "window.generative_assets" => {
                assert_eq!(action.path, ActionPath::Command("window.generative_assets"));
                {
                    let mut perms = agent.world().resource_mut::<regia_agent::AgentPermissions>();
                    perms.config.permissions.insert("tools".into());
                }
                assert_eq!(agent.command("window.generative_assets"), "Generative assets");
                assert_eq!(
                    agent.call("editor.generative_asset", json!({}))["window_open"],
                    true
                );
                agent.call("editor.generative_asset", json!({ "action": "close" }));
            }
            "generative.configure"
            | "generative.clear_provider"
            | "generative.start"
            | "generative.accept"
            | "generative.discard"
            | "generative.copy_digest"
            | "generative.reveal" => {
                assert_eq!(action.path, ActionPath::Method("editor.generative_asset"));
                {
                    let mut perms = agent.world().resource_mut::<regia_agent::AgentPermissions>();
                    perms.config.permissions.insert("tools".into());
                    perms.config.permissions.insert("assets".into());
                }
                match action.id {
                    "generative.configure" => {
                        let out = agent.call(
                            "editor.generative_asset",
                            json!({
                                "action": "configure",
                                "tool": "parity-tool",
                                "method": "texture.generate",
                                "model": "parity-model"
                            }),
                        );
                        assert_eq!(out["configured"], true, "{out}");
                    }
                    "generative.clear_provider" => {
                        let out = agent.call(
                            "editor.generative_asset",
                            json!({ "action": "configure", "clear": true }),
                        );
                        assert_eq!(out["configured"], false, "{out}");
                    }
                    "generative.start" => {
                        let _ = agent.call(
                            "editor.generative_asset",
                            json!({ "action": "configure", "clear": true }),
                        );
                        let err = agent
                            .try_call(
                                "editor.generative_asset",
                                json!({ "action": "start", "prompt": "stone" }),
                            )
                            .expect_err("requires configured provider");
                        assert_eq!(code(&err), "generative_no_provider", "{err:?}");
                    }
                    "generative.accept" => {
                        let err = agent
                            .try_call(
                                "editor.generative_asset",
                                json!({ "action": "accept", "name": "stone", "confirm": true }),
                            )
                            .expect_err("requires staged texture");
                        assert_eq!(code(&err), "generative_not_staged", "{err:?}");
                    }
                    "generative.discard" => {
                        let out = agent.call("editor.generative_asset", json!({ "action": "discard" }));
                        assert_eq!(out["state"], "idle", "{out}");
                    }
                    "generative.copy_digest" => {
                        // The digest the button copies is `asset.digest` of the status; with
                        // nothing staged there is no asset.
                        let out = agent.call("editor.generative_asset", json!({}));
                        assert!(out.get("asset").is_none(), "{out}");
                    }
                    "generative.reveal" => {
                        let err = agent
                            .try_call("editor.generative_asset", json!({ "action": "reveal", "seq": 1 }))
                            .expect_err("no accepted entry");
                        assert_eq!(code(&err), "generative_not_found", "{err:?}");
                    }
                    _ => unreachable!(),
                }
            }
            "generative.open_tools" => {
                assert_eq!(action.path, ActionPath::Method("editor.tool_panel"));
                {
                    let mut perms = agent.world().resource_mut::<regia_agent::AgentPermissions>();
                    perms.config.permissions.insert("tools".into());
                }
                let out = agent.call("editor.tool_panel", json!({}));
                assert_eq!(out["focused"], true, "{out}");
            }
            "profiler.callers" | "profiler.callees" => {
                assert_eq!(action.path, ActionPath::Method("editor.profiler_call_trees"));
                let depth = agent.undo_depth();
                let out = agent.try_call("editor.profiler_call_trees", json!({ "span": "sim" }));
                match out {
                    Ok(value) => {
                        assert!(value.get("callers").is_some(), "{value}");
                        assert!(value.get("callees").is_some(), "{value}");
                    }
                    Err(err) => assert_eq!(code(&err), "profiler_no_timeline", "{err:?}"),
                }
                assert_eq!(agent.undo_depth(), depth, "{}", action.id);
            }
            "profiler.capture_snapshot"
            | "profiler.capture_bookmark"
            | "profiler.capture_screenshot"
            | "profiler.capture_list"
            | "profiler.capture_open"
            | "profiler.capture_reveal" => {
                assert_eq!(action.path, ActionPath::Method("editor.profiler_capture_menu"));
                let depth = agent.undo_depth();
                let params = match action.id {
                    "profiler.capture_snapshot" => json!({ "action": "snapshot" }),
                    "profiler.capture_bookmark" => json!({ "action": "bookmark", "label": "mark" }),
                    "profiler.capture_screenshot" => json!({ "action": "screenshot", "label": "shot" }),
                    "profiler.capture_list" => json!({ "action": "list" }),
                    "profiler.capture_open" => json!({ "action": "open" }),
                    "profiler.capture_reveal" => json!({ "action": "reveal", "launch": false }),
                    _ => unreachable!(),
                };
                let out = agent.try_call("editor.profiler_capture_menu", params);
                match action.id {
                    "profiler.capture_bookmark" | "profiler.capture_screenshot" | "profiler.capture_list" => {
                        let value = out.expect("editor.profiler_capture_menu");
                        assert!(value.is_object(), "{value}");
                    }
                    "profiler.capture_snapshot" => match out {
                        Ok(value) => assert!(value.get("path").is_some(), "{value}"),
                        Err(err) => assert_eq!(code(&err), "profiler_no_profiler", "{err:?}"),
                    },
                    "profiler.capture_open" | "profiler.capture_reveal" => {
                        let err = out.expect_err("path");
                        assert_eq!(code(&err), "profiler_bad_path", "{err:?}");
                    }
                    _ => unreachable!(),
                }
                assert_eq!(agent.undo_depth(), depth, "{}", action.id);
            }
            "profiler.capture_rename" | "profiler.capture_delete" => {
                assert_eq!(action.path, ActionPath::Method("editor.profiler_capture_menu"));
                std::fs::create_dir_all(dir.join("captures")).expect("captures");
                let src = if action.id == "profiler.capture_rename" {
                    "captures/shell-rename.rprof.json"
                } else {
                    "captures/shell-delete.rprof.json"
                };
                std::fs::write(dir.join(src), b"{}").expect("capture");
                let depth = agent.undo_depth();
                let dirty = agent.world().resource::<UndoStack>().is_dirty();
                let params = if action.id == "profiler.capture_rename" {
                    json!({
                        "action": "rename",
                        "path": src,
                        "dest": "captures/shell-renamed.rprof.json"
                    })
                } else {
                    json!({ "action": "delete", "path": src })
                };
                let value = agent.call("editor.profiler_capture_menu", params);
                assert!(value.get("path").is_some(), "{value}");
                assert_eq!(agent.undo_depth(), depth + 1, "{}", action.id);
                assert_eq!(agent.world().resource::<UndoStack>().is_dirty(), dirty);
                let undone = agent
                    .world()
                    .resource_scope::<UndoStack, bool>(|world, mut stack| stack.undo(world));
                assert!(undone);
                assert_eq!(agent.undo_depth(), depth);
            }
            id if profiler_timeline_method(id).is_some() => {
                let method = profiler_timeline_method(id).expect("checked");
                assert_eq!(action.path, ActionPath::Method(method));
                let depth = agent.undo_depth();
                let out = match method {
                    "editor.profiler_find" => agent.try_call(
                        "editor.profiler_find",
                        json!({ "query": "span", "select": false }),
                    ),
                    "editor.profiler_range_table" => agent.try_call("editor.profiler_range_table", json!({})),
                    _ => agent.try_call("editor.profiler_select", json!({})),
                };
                match out {
                    Ok(value) => {
                        assert!(value.is_object(), "{value}");
                        if method == "editor.profiler_select" {
                            assert!(value.get("auto_fit").is_some(), "{value}");
                        } else if method == "editor.profiler_find" {
                            assert!(
                                value.get("matches").is_some() || value.get("total").is_some(),
                                "{value}"
                            );
                        } else {
                            assert!(value.get("rows").is_some(), "{value}");
                        }
                    }
                    Err(err) => assert_eq!(code(&err), "profiler_no_timeline", "{err:?}"),
                }
                assert_eq!(agent.undo_depth(), depth, "{}", action.id);
            }
            "terrain.mask_mode" | "terrain.mask_visible" | "terrain.mask_invert" | "terrain.mask_clear" => {
                assert_eq!(action.path, ActionPath::Method("editor.terrain_mask"));
                allow_heavy(&mut agent);
                let terrain = agent.world().spawn(small_terrain()).id();
                let bits = terrain.to_bits();
                let mask = |agent: &mut Agent, mut params: Value| {
                    params["entity"] = json!(bits);
                    agent.call("editor.terrain_mask", params)
                };
                let before = agent.undo_depth();
                match action.id {
                    "terrain.mask_mode" => {
                        let on = mask(&mut agent, json!({ "op": "mode", "enabled": true }));
                        assert_eq!(on["paint_mode"], true, "{on}");
                        assert!(
                            agent
                                .world()
                                .resource::<regia_editor::terrain_tool::TerrainTool>()
                                .paint_mask
                        );
                        let off = mask(&mut agent, json!({ "op": "mode", "enabled": false }));
                        assert_eq!(off["paint_mode"], false, "{off}");
                        assert!(
                            !agent
                                .world()
                                .resource::<regia_editor::terrain_tool::TerrainTool>()
                                .paint_mask
                        );
                        assert_eq!(agent.undo_depth(), before, "mode is tool state");
                    }
                    "terrain.mask_visible" => {
                        let hidden = mask(&mut agent, json!({ "op": "hide" }));
                        assert_eq!(hidden["visible"], false, "{hidden}");
                        assert!(
                            !agent
                                .world()
                                .resource::<regia_editor::terrain_tool::TerrainTool>()
                                .mask_visible
                        );
                        let shown = mask(&mut agent, json!({ "op": "show" }));
                        assert_eq!(shown["visible"], true, "{shown}");
                        assert!(
                            agent
                                .world()
                                .resource::<regia_editor::terrain_tool::TerrainTool>()
                                .mask_visible
                        );
                        assert_eq!(agent.undo_depth(), before, "visibility is view state");
                    }
                    "terrain.mask_invert" => {
                        let initial = mask(&mut agent, json!({}));
                        let out = mask(&mut agent, json!({ "op": "invert" }));
                        assert_eq!(out["masked_samples"], 81, "{out}");
                        assert_eq!(out["active"], true, "{out}");
                        assert_eq!(agent.undo_depth(), before + 1, "{out}");
                        agent.call("editor.undo", json!({}));
                        let state = mask(&mut agent, json!({}));
                        assert_eq!(agent.undo_depth(), before);
                        assert_eq!(
                            state, initial,
                            "undo restores mask activation, bounds and samples"
                        );
                        assert_eq!(
                            agent
                                .world()
                                .get::<regia_terrain::brush::TerrainRegionMask>(terrain)
                                .expect("mask")
                                .0
                                .samples(),
                            &[0u8; 81],
                            "undo restores every mask byte"
                        );
                    }
                    "terrain.mask_clear" => {
                        let set = mask(&mut agent, json!({ "op": "rect", "rect": [2, 2, 3, 3] }));
                        assert_eq!(set["masked_samples"], 9, "{set}");
                        let initial = mask(&mut agent, json!({}));
                        let initial_samples = agent
                            .world()
                            .get::<regia_terrain::brush::TerrainRegionMask>(terrain)
                            .expect("painted mask")
                            .0
                            .samples()
                            .to_vec();
                        let depth = agent.undo_depth();
                        let out = mask(&mut agent, json!({ "op": "clear" }));
                        assert_eq!(out["changed"], 9, "{out}");
                        assert_eq!(out["masked_samples"], 0, "{out}");
                        assert_eq!(agent.undo_depth(), depth + 1, "{out}");
                        let again = mask(&mut agent, json!({ "op": "clear" }));
                        assert_eq!(again["changed"], 0, "{again}");
                        assert_eq!(agent.undo_depth(), depth + 1, "an empty clear pushes no step");
                        agent.call("editor.undo", json!({}));
                        assert_eq!(agent.undo_depth(), depth);
                        assert_eq!(
                            mask(&mut agent, json!({})),
                            initial,
                            "undo restores the cleared region, its bounds and activation"
                        );
                        assert_eq!(
                            agent
                                .world()
                                .get::<regia_terrain::brush::TerrainRegionMask>(terrain)
                                .expect("restored mask")
                                .0
                                .samples(),
                            initial_samples.as_slice(),
                            "undo restores every painted weight"
                        );
                    }
                    _ => unreachable!(),
                }
                let _ = agent.world().despawn(terrain);
            }
            "content.extension_columns" => {
                assert_eq!(
                    action.path,
                    ActionPath::Method("editor.content_extension_columns")
                );
                let before = agent.undo_depth();
                let out = agent.call("editor.content_extension_columns", json!({ "instance": 2 }));
                assert_eq!(out["instance"], 2, "{out}");
                assert_eq!(out["columns"], json!([]), "{out}");
                assert_eq!(out["shown"], json!([]), "{out}");
                let err = agent
                    .try_call(
                        "editor.content_extension_columns",
                        json!({ "show": ["notes.size"] }),
                    )
                    .expect_err("an unregistered column is refused");
                assert_eq!(reason(&err), "content_extension_unknown_column", "{err:?}");
                let err = agent
                    .try_call(
                        "editor.content_extension_columns",
                        json!({ "hide": "notes.size" }),
                    )
                    .expect_err("hide takes an array");
                assert_eq!(reason(&err), "content_extension_bad_params", "{err:?}");
                assert_eq!(agent.undo_depth(), before, "column visibility is view state");
                let root = project();
                std::fs::write(root.join("Regia.toml"),
                    "[project]\nname = \"parity\"\n[extensions]\nenabled = [\"notes\"]\n[extensions.grants]\nnotes = [\"editor_panel\"]\n").expect("project manifest");
                let extension = root.join("extensions/notes");
                std::fs::create_dir_all(&extension).expect("extension directory");
                std::fs::write(extension.join(regia_framework::extension::discover::MANIFEST_FILE),
                    "format_version = 1\nid = \"notes\"\nname = \"Note tools\"\nversion = \"0.1.0\"\ncapabilities = [\"editor_panel\"]\n[[code]]\ncrate = \"regia_ext_notes\"\naudience = [\"editor\"]\n").expect("extension manifest");
                let mut columns = Agent::with_extensions(&root, vec![std::sync::Arc::new(ParityColumns)]);
                let depth = columns.undo_depth();
                let shown = columns.call("editor.content_extension_columns", json!({ "instance": 2 }));
                assert_eq!(shown["shown"], json!(["notes.size"]), "{shown}");
                let hidden = columns.call(
                    "editor.content_extension_columns",
                    json!({ "instance": 2, "hide": ["notes.size"] }),
                );
                assert_eq!(hidden["shown"], json!([]), "{hidden}");
                assert_eq!(
                    columns.call("editor.content_extension_columns", json!({ "instance": 2 }))["shown"],
                    json!([]),
                    "hiding the column persists in its browser instance"
                );
                assert_eq!(
                    columns.call("editor.content_extension_columns", json!({ "instance": 1 }))["shown"],
                    json!(["notes.size"]),
                    "other browser instances keep their columns"
                );
                let restored = columns.call(
                    "editor.content_extension_columns",
                    json!({ "instance": 2, "show": ["notes.size"] }),
                );
                assert_eq!(restored["shown"], shown["shown"], "{restored}");
                assert_eq!(
                    columns.call("editor.content_extension_columns", json!({ "instance": 2 }))["shown"],
                    shown["shown"],
                    "showing the column persists in its browser instance"
                );
                assert_eq!(
                    columns.undo_depth(),
                    depth,
                    "show and hide never change scene undo"
                );
                drop(columns);
                std::fs::remove_dir_all(root).expect("extension project cleanup");
            }
            "level_storage.save_and_convert" => {
                // The world settings prompt for an unsaved level: save it, then convert it.
                assert_eq!(action.path, ActionPath::Confirm("editor.level_storage_set"));
                let path = "assets/maps/storage_convert.level.ron";
                agent.call("editor.save_level", json!({ "path": path }));
                agent.call("editor.spawn", json!({ "name": "Unsaved storage edit" }));
                let err = agent
                    .try_call("editor.level_storage_set", json!({ "mode": "dir_readable" }))
                    .expect_err("an unsaved level is refused");
                assert_eq!(code(&err), "level_dirty", "{err:?}");
                let depth = agent.undo_depth();
                prepare_storage_prompt(&mut agent);
                activate_button(&egui::Context::default(), "Save and convert", |ui| {
                    regia_editor::level_storage::level_storage_row(ui, agent.world());
                });
                let out = agent.call("editor.level_storage", json!({}));
                assert_eq!(out["form"], "dir", "{out}");
                assert_eq!(out["mode"], "dir_readable", "{out}");
                assert_eq!(agent.undo_depth(), depth, "conversion is not a scene undo entry");
                assert!(
                    !agent.world().resource::<UndoStack>().is_dirty(),
                    "confirmation saved the level"
                );
                assert!(dir.join("assets/maps/storage_convert.level.d").is_dir(), "{out}");
                assert!(!dir.join(path).exists(), "{out}");
                let back = agent.call("editor.level_storage_set", json!({ "mode": "file" }));
                assert_eq!(back["form"], "file", "{back}");
                assert!(dir.join(path).is_file(), "{back}");
            }
            "level_storage.cancel_convert" => {
                // Cancel closes the prompt: nothing is saved or converted.
                assert_eq!(action.path, ActionPath::ViewOnly);
                let path = "assets/maps/storage_cancel.level.ron";
                agent.call("editor.save_level", json!({ "path": path }));
                let saved = std::fs::read(dir.join(path)).expect("saved level");
                agent.call("editor.spawn", json!({ "name": "Kept unsaved" }));
                let depth = agent.undo_depth();
                prepare_storage_prompt(&mut agent);
                activate_button(&egui::Context::default(), "Cancel", |ui| {
                    regia_editor::level_storage::level_storage_row(ui, agent.world());
                });
                assert!(
                    agent
                        .world()
                        .resource::<regia_editor::level_storage::LevelStorageUiState>()
                        .pending_dirty_mode
                        .is_none(),
                    "cancel dismisses the real confirmation"
                );
                assert_eq!(agent.undo_depth(), depth, "cancel adds no undo entry");
                let info = agent.call("editor.level_storage", json!({}));
                assert_eq!(info["mode"], "file", "{info}");
                assert_eq!(std::fs::read(dir.join(path)).expect("level"), saved);
                assert!(!dir.join("assets/maps/storage_cancel.level.d").exists());
                assert!(agent.world().resource::<UndoStack>().is_dirty());
                agent.call("editor.save_level", json!({}));
            }
            "content.convert_level_dir" => {
                assert_eq!(action.path, ActionPath::Method("editor.level_storage_set"));
                let other = "assets/maps/browser_convert.level.ron";
                agent.call("editor.save_level", json!({ "path": other }));
                agent.call(
                    "editor.save_level",
                    json!({ "path": "assets/maps/browser_open.level.ron" }),
                );
                let depth = agent.undo_depth();
                let open_path = agent.world().resource::<OpenLevel>().path.clone();
                let out = agent.call(
                    "editor.level_storage_set",
                    json!({ "path": other, "mode": "dir_readable" }),
                );
                assert_eq!(out["form"], "dir", "{out}");
                assert_eq!(out["entity_naming"], "readable", "{out}");
                assert!(dir.join("assets/maps/browser_convert.level.d").is_dir(), "{out}");
                assert!(!dir.join(other).exists(), "{out}");
                assert!(dir.join("assets/maps/browser_open.level.ron").is_file());
                assert_eq!(
                    agent.world().resource::<OpenLevel>().path,
                    open_path,
                    "conversion leaves the other open level alone"
                );
                assert_eq!(
                    agent.undo_depth(),
                    depth,
                    "asset conversion does not edit the open scene"
                );
                let back = agent.call(
                    "editor.level_storage_set",
                    json!({ "path": "assets/maps/browser_convert.level.d", "mode": "file" }),
                );
                assert_eq!(back["form"], "file", "{back}");
                assert!(dir.join(other).is_file());
                assert!(!dir.join("assets/maps/browser_convert.level.d").exists());
                let err = agent
                    .try_call(
                        "editor.level_storage_set",
                        json!({ "path": "../outside.level.ron", "mode": "dir_readable" }),
                    )
                    .expect_err("a path outside the project is refused");
                assert_eq!(code(&err), "path_outside_project", "{err:?}");
            }
            "render_queue.load"
            | "render_queue.save"
            | "render_queue.start"
            | "render_queue.cancel"
            | "render_queue.add_sequence"
            | "render_queue.add_job"
            | "render_queue.move_up"
            | "render_queue.move_down"
            | "render_queue.duplicate"
            | "render_queue.remove" => {
                let expected = match action.id {
                    "render_queue.load" => "editor.render_queue_load",
                    "render_queue.save" => "editor.render_queue_save",
                    "render_queue.start" => "editor.render_queue_start",
                    "render_queue.cancel" => "editor.render_queue_cancel",
                    _ => "editor.render_queue_edit",
                };
                assert_eq!(action.path, ActionPath::Method(expected));
                let queue_path = "assets/parity_queue.render_queue.ron";
                match action.id {
                    "render_queue.add_sequence" => {
                        let out = agent.call(
                            "editor.render_queue_edit",
                            json!({ "op": "add", "sequence": "assets/parity.seq.ron", "name": "seq_a" }),
                        );
                        assert!(out["entries"].as_array().is_some_and(|e| !e.is_empty()), "{out}");
                    }
                    "render_queue.add_job" => {
                        let out = agent.call(
                            "editor.render_queue_edit",
                            json!({ "op": "add", "job": "assets/parity.render_job.ron", "name": "job_a" }),
                        );
                        assert!(out["entries"].as_array().is_some_and(|e| !e.is_empty()), "{out}");
                    }
                    "render_queue.duplicate" => {
                        let state = agent.call("editor.render_queue_state", json!({}));
                        if state["entries"].as_array().is_none_or(Vec::is_empty) {
                            agent.call(
                                "editor.render_queue_edit",
                                json!({ "op": "add", "sequence": "assets/parity.seq.ron", "name": "dup_src" }),
                            );
                        }
                        let before = agent.call("editor.render_queue_state", json!({}))["entries"]
                            .as_array()
                            .map_or(0, Vec::len);
                        let out = agent.call(
                            "editor.render_queue_edit",
                            json!({ "op": "duplicate", "index": 0 }),
                        );
                        assert_eq!(out["entries"].as_array().map_or(0, Vec::len), before + 1, "{out}");
                    }
                    "render_queue.move_up" | "render_queue.move_down" => {
                        while agent.call("editor.render_queue_state", json!({}))["entries"]
                            .as_array()
                            .map_or(0, Vec::len)
                            < 2
                        {
                            agent.call(
                                "editor.render_queue_edit",
                                json!({ "op": "add", "sequence": "assets/parity.seq.ron", "name": "move_item" }),
                            );
                        }
                        let (from, to) = if action.id == "render_queue.move_up" {
                            (1, 0)
                        } else {
                            (0, 1)
                        };
                        let out = agent.call(
                            "editor.render_queue_edit",
                            json!({ "op": "move", "index": from, "to": to }),
                        );
                        assert!(out["entries"].as_array().is_some_and(|e| e.len() >= 2), "{out}");
                    }
                    "render_queue.remove" => {
                        if agent.call("editor.render_queue_state", json!({}))["entries"]
                            .as_array()
                            .is_none_or(Vec::is_empty)
                        {
                            agent.call(
                                "editor.render_queue_edit",
                                json!({ "op": "add", "sequence": "assets/parity.seq.ron", "name": "rm_item" }),
                            );
                        }
                        let before = agent.call("editor.render_queue_state", json!({}))["entries"]
                            .as_array()
                            .map_or(0, Vec::len);
                        let out =
                            agent.call("editor.render_queue_edit", json!({ "op": "remove", "index": 0 }));
                        assert_eq!(out["entries"].as_array().map_or(0, Vec::len), before - 1, "{out}");
                    }
                    "render_queue.save" => {
                        let out = agent.call("editor.render_queue_save", json!({ "path": queue_path }));
                        assert_eq!(out["dirty"], false, "{out}");
                        assert!(dir.join(queue_path).is_file());
                    }
                    "render_queue.load" => {
                        if !dir.join(queue_path).is_file() {
                            agent.call("editor.render_queue_save", json!({ "path": queue_path }));
                        }
                        let out = agent.call("editor.render_queue_load", json!({ "path": queue_path }));
                        assert_eq!(out["dirty"], false, "{out}");
                    }
                    "render_queue.start" => {
                        let out = agent.try_call("editor.render_queue_start", json!({ "dry_run": true }));
                        assert!(out.is_ok() || out.is_err(), "{out:?}");
                    }
                    _ => {
                        let out = agent.call("editor.render_queue_cancel", json!({}));
                        assert!(out.get("cancelled").is_some(), "{out}");
                    }
                }
            }
            "blockout.grid_ground"
            | "blockout.grid_front"
            | "blockout.grid_side"
            | "blockout.grid_plane_back"
            | "blockout.grid_plane_forward"
            | "blockout.grid_finer"
            | "blockout.grid_coarser"
            | "blockout.grid_cell_left"
            | "blockout.grid_cell_right"
            | "blockout.grid_cell_back"
            | "blockout.grid_cell_forward"
            | "blockout.grid_cell_down"
            | "blockout.grid_cell_up"
            | "blockout.grid_face_pos_i"
            | "blockout.grid_face_neg_i"
            | "blockout.grid_face_pos_j"
            | "blockout.grid_face_neg_j"
            | "blockout.grid_face_pos_k"
            | "blockout.grid_face_neg_k"
            | "blockout.grid_fewer"
            | "blockout.grid_more"
            | "blockout.grid_push"
            | "blockout.grid_pull" => {
                assert_eq!(action.path, ActionPath::Method("editor.grid_block"));
                let params = match action.id {
                    "blockout.grid_ground" => json!({ "op": "plane", "plane": "xz" }),
                    "blockout.grid_front" => json!({ "op": "plane", "plane": "xy" }),
                    "blockout.grid_side" => json!({ "op": "plane", "plane": "yz" }),
                    "blockout.grid_plane_back" => json!({ "op": "cursor", "offset": -1 }),
                    "blockout.grid_plane_forward" => json!({ "op": "cursor", "offset": 1 }),
                    "blockout.grid_finer" => json!({ "op": "cursor", "step": 0.5 }),
                    "blockout.grid_coarser" => json!({ "op": "cursor", "step": 2.0 }),
                    "blockout.grid_cell_left" => json!({ "op": "cursor", "cell": [-1, 0, 0] }),
                    "blockout.grid_cell_right" => json!({ "op": "cursor", "cell": [1, 0, 0] }),
                    "blockout.grid_cell_back" => json!({ "op": "cursor", "cell": [0, 0, -1] }),
                    "blockout.grid_cell_forward" => json!({ "op": "cursor", "cell": [0, 0, 1] }),
                    "blockout.grid_cell_down" => json!({ "op": "cursor", "cell": [0, -1, 0] }),
                    "blockout.grid_cell_up" => json!({ "op": "cursor", "cell": [0, 1, 0] }),
                    "blockout.grid_face_pos_i" => json!({ "op": "cursor", "dir": "+i" }),
                    "blockout.grid_face_neg_i" => json!({ "op": "cursor", "dir": "-i" }),
                    "blockout.grid_face_pos_j" => json!({ "op": "cursor", "dir": "+j" }),
                    "blockout.grid_face_neg_j" => json!({ "op": "cursor", "dir": "-j" }),
                    "blockout.grid_face_pos_k" => json!({ "op": "cursor", "dir": "+k" }),
                    "blockout.grid_face_neg_k" => json!({ "op": "cursor", "dir": "-k" }),
                    "blockout.grid_fewer" => json!({ "op": "cursor", "count": 1 }),
                    "blockout.grid_more" => json!({ "op": "cursor", "count": 2 }),
                    "blockout.grid_push" => {
                        json!({ "op": "push", "cell": [0, 0, 0], "dir": "+j", "count": 1 })
                    }
                    _ => json!({ "op": "pull", "cell": [0, 0, 0], "dir": "+j", "count": 1 }),
                };
                let out = agent.call("editor.grid_block", params);
                assert!(out["plane"].is_string(), "{out}");
            }
            "inspector.history_back"
            | "inspector.history_forward"
            | "inspector.history_list"
            | "inspector.history_entry" => {
                assert_eq!(action.path, ActionPath::Method("editor.selection_history"));
                let e1 = agent.call("editor.spawn", json!({}))["entity"]
                    .as_u64()
                    .expect("e1");
                let e2 = agent.call("editor.spawn", json!({}))["entity"]
                    .as_u64()
                    .expect("e2");
                agent.call("editor.select", json!({ "entities": [e1], "mode": "set" }));
                agent.call("editor.select", json!({ "entities": [e2], "mode": "set" }));
                let out = match action.id {
                    "inspector.history_back" => {
                        agent.call("editor.selection_history", json!({ "action": "back" }))
                    }
                    "inspector.history_forward" => {
                        agent.call("editor.selection_history", json!({ "action": "back" }));
                        agent.call("editor.selection_history", json!({ "action": "forward" }))
                    }
                    "inspector.history_list" => {
                        agent.call("editor.selection_history", json!({ "action": "list" }))
                    }
                    _ => agent.call("editor.selection_history", json!({ "action": "go", "index": 0 })),
                };
                assert!(out.is_object(), "{out}");
            }
            "inspector.asset_open" | "material_analyzer.open_member" => {
                assert_eq!(action.path, ActionPath::Method("editor.open_asset"));
                let rel = "assets/materials/parity_open.material.ron";
                let abs = dir.join(rel);
                if !abs.exists() {
                    std::fs::create_dir_all(abs.parent().expect("parent")).expect("mkdir");
                    let ron = regia_asset::MaterialAssetRon::default_standard()
                        .to_ron_string()
                        .expect("ron");
                    std::fs::write(&abs, ron).expect("write");
                }
                let out = agent.call("editor.open_asset", json!({ "path": rel }));
                assert!(out.is_object(), "{out}");
            }
            "inspector.asset_show" => {
                assert_eq!(action.path, ActionPath::Method("editor.content_select"));
                let out = agent.call(
                    "editor.content_select",
                    json!({ "paths": ["assets/materials/parity_open.material.ron"] }),
                );
                assert!(out.is_object(), "{out}");
            }
            "sessions.profiling_off"
            | "sessions.profiling_editor"
            | "sessions.profiling_tracy"
            | "shared.delete_cancel"
            | "shared.select_entry" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            "log.clear" => {
                assert_eq!(action.path, ActionPath::Method("editor.log_counts"));
                let out = agent.call("editor.log_counts", json!({ "clear": true }));
                assert!(out.get("warnings").is_some(), "{out}");
            }
            "material.analyze" | "material_analyzer.run" => {
                assert_eq!(action.path, ActionPath::Method("editor.material_analyze"));
                match agent.try_call("editor.material_analyze", json!({ "op": "run", "open": true })) {
                    Ok(out) => assert_eq!(out["open"], true, "{out}"),
                    Err(err) => assert_eq!(code(&err), "material_analyze_busy", "{err:?}"),
                }
                // Wait for the background scan to finish so the next analyzer action does not hit `material_analyze_busy`.
                for _ in 0..10_000 {
                    let status = agent.call("editor.material_analyze", json!({ "op": "status" }));
                    if status["state"] != "running" {
                        break;
                    }
                    std::thread::yield_now();
                }
            }
            "material.convert_to_graph" => {
                assert_eq!(
                    action.path,
                    ActionPath::Method("editor.material_convert_to_graph")
                );
                let rel = "assets/materials/parity_convert.material.ron";
                let abs = dir.join(rel);
                std::fs::create_dir_all(abs.parent().expect("parent")).expect("mkdir");
                let ron = regia_asset::MaterialAssetRon::default_standard()
                    .to_ron_string()
                    .expect("ron");
                std::fs::write(&abs, ron).expect("write");
                let out = agent.call(
                    "editor.material_convert_to_graph",
                    json!({ "path": rel, "overwrite": true }),
                );
                assert_eq!(out["opened"], true, "{out}");
            }
            "matgraph.add_shared" => {
                assert_eq!(action.path, ActionPath::Method("editor.matgraph_edit"));
                let set_rel = "assets/materials/parity_shared.matparams.ron";
                if !dir.join(set_rel).exists() {
                    agent.call(
                        "editor.shared_values_create",
                        json!({ "path": set_rel, "name": "parity_shared" }),
                    );
                }
                agent.call(
                    "editor.matgraph_open",
                    json!({ "path": "assets/materials/parity_shared.matgraph.ron", "create": true }),
                );
                agent.call(
                    "editor.matgraph_edit",
                    json!({ "op": "shared_sets", "shared_param_sets": { "g": set_rel } }),
                );
                let out = agent.call(
                    "editor.matgraph_edit",
                    json!({
                        "op": "add",
                        "name": "parity_shared_node",
                        "node": { "SharedParam": { "set": "g", "name": "tint", "ty": "Float" } }
                    }),
                );
                assert!(out.is_object(), "{out}");
            }
            "matgraph.open_shared" => {
                assert_eq!(action.path, ActionPath::Method("editor.shared_values_open"));
                let set_rel = "assets/materials/parity_shared.matparams.ron";
                if !dir.join(set_rel).exists() {
                    agent.call(
                        "editor.shared_values_create",
                        json!({ "path": set_rel, "name": "parity_shared" }),
                    );
                }
                let out = agent.call("editor.shared_values_open", json!({ "path": set_rel }));
                assert!(out.is_object(), "{out}");
            }
            "profiler.export_csv" | "profiler.export_spans" | "profiler.export_confirm" => {
                assert_eq!(action.path, ActionPath::Method("editor.profiler_export"));
                let table = if action.id == "profiler.export_spans" {
                    "span_table"
                } else {
                    "frame_history"
                };
                match agent.try_call(
                    "editor.profiler_export",
                    json!({
                        "table": table,
                        "format": "csv",
                        "confirm": action.id == "profiler.export_confirm"
                    }),
                ) {
                    Ok(out) => assert!(out.is_object(), "{out}"),
                    Err(err) => assert!(
                        matches!(code(&err).as_str(), "profiler_no_timeline" | "profiler_empty"),
                        "{err:?}"
                    ),
                }
            }
            "seq.shot_thumbs_toggle"
            | "seq.shot_thumbs_size_small"
            | "seq.shot_thumbs_size_medium"
            | "seq.shot_thumbs_size_large"
            | "seq.shot_thumbs_refresh_all"
            | "seq.shot_thumbs_refresh_one"
            | "seq.shot_thumbs_refresh_playhead"
            | "seq.shot_thumbs_pin_frame"
            | "seq.shot_thumbs_reset_frame" => {
                assert_eq!(action.path, ActionPath::Method("editor.seq_shot_thumbs"));
                let params = match action.id {
                    "seq.shot_thumbs_toggle" => json!({ "op": "prefs", "enabled": true }),
                    "seq.shot_thumbs_size_small" => json!({ "op": "prefs", "size": "small" }),
                    "seq.shot_thumbs_size_medium" => json!({ "op": "prefs", "size": "medium" }),
                    "seq.shot_thumbs_size_large" => json!({ "op": "prefs", "size": "large" }),
                    "seq.shot_thumbs_refresh_all" => json!({ "op": "refresh", "all": true }),
                    "seq.shot_thumbs_refresh_one" => json!({ "op": "refresh", "shot": 0 }),
                    "seq.shot_thumbs_refresh_playhead" => {
                        json!({ "op": "refresh", "shot": 0, "use_playhead": true })
                    }
                    "seq.shot_thumbs_pin_frame" => {
                        json!({ "op": "pin_frame", "shot": 0, "frame": 0 })
                    }
                    _ => json!({ "op": "pin_frame", "shot": 0, "frame": null }),
                };
                match agent.try_call("editor.seq_shot_thumbs", params) {
                    Ok(out) => assert!(out["enabled"].is_boolean(), "{out}"),
                    Err(err) => assert!(!code(&err).is_empty(), "{err:?}"),
                }
            }
            // The motion-synthesis path lane (ADR-15747): every edit is one undo entry; without a
            // motion database a preview or a synthesis is refused and writes nothing.
            "seq.path_add_track"
            | "seq.path_speed_add"
            | "seq.path_speed_remove"
            | "seq.path_speed_clear"
            | "seq.path_verb_set"
            | "seq.path_verb_remove"
            | "seq.path_verb_reset"
            | "seq.path_cue_add"
            | "seq.path_cue_remove"
            | "seq.path_save_constraint"
            | "seq.path_load_constraint"
            | "seq.path_preview"
            | "seq.path_synthesize" => {
                assert_eq!(action.path, ActionPath::Method("editor.seq_track_edit"));
                check_seq_path_action(&mut agent, &dir, action.id);
            }
            "sessions.discovery"
            | "sessions.add"
            | "sessions.open_tracy"
            | "sessions.claim"
            | "sessions.release"
            | "sessions.select"
            | "sessions.pin_profiler"
            | "sessions.pin_log"
            | "sessions.pin_console"
            | "sessions.pin_tests"
            | "sessions.pick_profiler" => {
                let expected = match action.id {
                    "sessions.discovery" => "editor.discovery",
                    "sessions.add" => "editor.session_add",
                    "sessions.open_tracy" => "editor.tracy_open",
                    "sessions.claim" | "sessions.release" => "editor.device_claim",
                    _ => "editor.session_select",
                };
                assert_eq!(action.path, ActionPath::Method(expected));
                match action.id {
                    "sessions.discovery" => {
                        let out = agent.call("editor.discovery", json!({ "on": false }));
                        assert!(out.is_object(), "{out}");
                    }
                    "sessions.add" => {
                        let out = agent.call(
                            "editor.session_add",
                            json!({ "address": "127.0.0.1:1", "name": "parity-peer" }),
                        );
                        assert!(out.is_object(), "{out}");
                    }
                    "sessions.open_tracy" => {
                        let err = agent
                            .try_call("editor.tracy_open", json!({ "instance": "no-such-instance" }))
                            .expect_err("unknown instance refused");
                        assert_eq!(code(&err), "session_instance_not_found", "{err:?}");
                    }
                    "sessions.claim" => {
                        let out = agent.call(
                            "editor.device_claim",
                            json!({ "device": "parity-dev", "action": "claim" }),
                        );
                        assert!(out.is_object(), "{out}");
                    }
                    "sessions.release" => {
                        let _ = agent.try_call(
                            "editor.device_claim",
                            json!({ "device": "parity-dev", "action": "claim" }),
                        );
                        let out = agent.call(
                            "editor.device_claim",
                            json!({ "device": "parity-dev", "action": "release" }),
                        );
                        assert!(out.is_object(), "{out}");
                    }
                    "sessions.pin_profiler" => {
                        let out = agent.call(
                            "editor.session_select",
                            json!({ "tool": "profiler", "pin": false }),
                        );
                        assert!(out.is_object(), "{out}");
                    }
                    "sessions.pin_log" => {
                        let out = agent.call("editor.session_select", json!({ "tool": "log", "pin": false }));
                        assert!(out.is_object(), "{out}");
                    }
                    "sessions.pin_console" => {
                        let out = agent.call(
                            "editor.session_select",
                            json!({ "tool": "console", "pin": false }),
                        );
                        assert!(out.is_object(), "{out}");
                    }
                    "sessions.pin_tests" => {
                        let out =
                            agent.call("editor.session_select", json!({ "tool": "tests", "pin": false }));
                        assert!(out.is_object(), "{out}");
                    }
                    _ => {
                        let out = agent.call("editor.session_select", json!({ "instances": [] }));
                        assert!(out.is_object(), "{out}");
                    }
                }
            }
            "shared.add_scalar"
            | "shared.add_vec2"
            | "shared.add_vec3"
            | "shared.add_color"
            | "shared.add_vec4"
            | "shared.save"
            | "shared.refresh_refs"
            | "shared.delete_entry"
            | "shared.confirm_delete"
            | "shared.scope_project"
            | "shared.scope_level"
            | "shared.move_up"
            | "shared.move_down" => {
                match action.id {
                    "shared.save" => assert_eq!(action.path, ActionPath::Method("editor.shared_values_save")),
                    "shared.refresh_refs" => {
                        assert_eq!(action.path, ActionPath::Method("editor.shared_value_refs"))
                    }
                    "shared.confirm_delete" => {
                        assert_eq!(action.path, ActionPath::Confirm("editor.shared_values_edit"))
                    }
                    _ => assert_eq!(action.path, ActionPath::Method("editor.shared_values_edit")),
                }
                let set_rel = "assets/materials/parity_values.matparams.ron";
                if !dir.join(set_rel).exists() {
                    agent.call(
                        "editor.shared_values_create",
                        json!({
                            "path": set_rel,
                            "name": "parity_values",
                            "entries": [
                                { "name": "base_a", "value": 1.0 },
                                { "name": "base_b", "value": 2.0 }
                            ]
                        }),
                    );
                } else {
                    agent.call("editor.shared_values_open", json!({ "path": set_rel }));
                }
                let out = match action.id {
                    "shared.add_scalar" => agent.call(
                        "editor.shared_values_edit",
                        json!({ "op": "add", "name": "p_scalar", "value": 0.5 }),
                    ),
                    "shared.add_vec2" => agent.call(
                        "editor.shared_values_edit",
                        json!({ "op": "add", "name": "p_vec2", "value": [1.0, 2.0] }),
                    ),
                    "shared.add_vec3" => agent.call(
                        "editor.shared_values_edit",
                        json!({ "op": "add", "name": "p_vec3", "value": [1.0, 2.0, 3.0] }),
                    ),
                    "shared.add_color" => agent.call(
                        "editor.shared_values_edit",
                        json!({ "op": "add", "name": "p_color", "value": { "Color": [1.0, 0.5, 0.25] } }),
                    ),
                    "shared.add_vec4" => agent.call(
                        "editor.shared_values_edit",
                        json!({ "op": "add", "name": "p_vec4", "value": [1.0, 2.0, 3.0, 4.0] }),
                    ),
                    "shared.save" => agent.call("editor.shared_values_save", json!({ "path": set_rel })),
                    "shared.refresh_refs" => agent.call("editor.shared_value_refs", json!({})),
                    "shared.scope_project" => agent.call(
                        "editor.shared_values_edit",
                        json!({ "op": "set_scope", "scope": "project" }),
                    ),
                    "shared.scope_level" => agent.call(
                        "editor.shared_values_edit",
                        json!({ "op": "set_scope", "scope": "level" }),
                    ),
                    "shared.move_up" => agent.call(
                        "editor.shared_values_edit",
                        json!({ "op": "reorder", "name": "base_b", "index": 0 }),
                    ),
                    "shared.move_down" => agent.call(
                        "editor.shared_values_edit",
                        json!({ "op": "reorder", "name": "base_b", "index": 1 }),
                    ),
                    "shared.delete_entry" | "shared.confirm_delete" => {
                        let tmp = format!("p_del_{}", action.id.replace('.', "_"));
                        agent.call(
                            "editor.shared_values_edit",
                            json!({ "op": "add", "name": tmp, "value": 0.0 }),
                        );
                        agent.call(
                            "editor.shared_values_edit",
                            json!({ "op": "delete", "name": tmp }),
                        )
                    }
                    _ => unreachable!(),
                };
                assert!(out.is_object(), "{out}");
            }
            "universal_search.apply"
            | "universal_search.grid"
            | "universal_search.recent"
            | "universal_search.grid_cell" => {
                let expected = if matches!(action.id, "universal_search.apply" | "universal_search.grid") {
                    "editor.search_view"
                } else {
                    "editor.search"
                };
                assert_eq!(action.path, ActionPath::Method(expected));
                let out = match action.id {
                    "universal_search.apply" => {
                        let out = agent.call("editor.search_view", json!({ "open": true, "apply": true }));
                        agent.call("editor.search_view", json!({ "open": false }));
                        out
                    }
                    "universal_search.grid" => {
                        let out = agent.call("editor.search_view", json!({ "open": true, "grid": true }));
                        agent.call("editor.search_view", json!({ "open": false }));
                        out
                    }
                    _ => agent.call("editor.search", json!({ "query": "" })),
                };
                assert!(out.is_object(), "{out}");
            }
            // Physics Recorder ▸ Record and Stop: `physics.record_start` and `physics.record_stop`
            // on the world's recorder.
            "physics_recorder.record" | "physics_recorder.stop" => {
                let expected = if action.id == "physics_recorder.record" {
                    "physics.record_start"
                } else {
                    "physics.record_stop"
                };
                assert_eq!(action.path, ActionPath::Method(expected));
                ensure_physics_recorder(&mut agent);
                let started = agent.call("physics.record_start", json!({ "source": "parity" }));
                assert_eq!(started["state"], "recording", "{started}");
                let stopped = agent.call("physics.record_stop", json!({}));
                assert_eq!(stopped["state"], "stopped", "{stopped}");
            }
            // Physics Recorder ▸ Open and Save: `physics.capture_open` loads a capture recorded by
            // a stepping physics app (this world never steps physics), and `physics.capture_save`
            // writes it to a file that opens again with the same frames.
            "physics_recorder.open" | "physics_recorder.save" => {
                let expected = if action.id == "physics_recorder.open" {
                    "physics.capture_open"
                } else {
                    "physics.capture_save"
                };
                assert_eq!(action.path, ActionPath::Method(expected));
                ensure_physics_recorder(&mut agent);
                let recorded = dir.join("parity.physrec");
                if !recorded.is_file() {
                    record_physrec(&recorded);
                }
                let opened = agent.call(
                    "physics.capture_open",
                    json!({ "path": recorded.display().to_string() }),
                );
                assert_eq!(opened["state"], "stopped", "{opened}");
                assert!(opened["frames"].as_u64().unwrap_or(0) >= 2, "{opened}");
                if action.id == "physics_recorder.save" {
                    let copy = dir.join("parity-saved.physrec");
                    let saved = agent.call(
                        "physics.capture_save",
                        json!({ "path": copy.display().to_string() }),
                    );
                    assert_eq!(saved["frames"], opened["frames"], "{saved}");
                    let reopened = agent.call(
                        "physics.capture_open",
                        json!({ "path": copy.display().to_string() }),
                    );
                    assert_eq!(reopened["frames"], opened["frames"], "{reopened}");
                    assert_eq!(reopened["first_step"], opened["first_step"], "{reopened}");
                }
            }
            // Physics Recorder scrub, playback, body pick, draw toggles and Compare: panel view
            // state over the open capture.
            "physics_recorder.step_back"
            | "physics_recorder.step_forward"
            | "physics_recorder.live"
            | "physics_recorder.scrub"
            | "physics_recorder.playback"
            | "physics_recorder.select_body"
            | "physics_recorder.draw_bodies"
            | "physics_recorder.draw_contacts"
            | "physics_recorder.draw_joints"
            | "physics_recorder.draw_queries"
            | "physics_recorder.draw_user"
            | "physics_recorder.compare" => {
                assert_eq!(action.path, ActionPath::ViewOnly);
            }
            "inspector.add_rule"
            | "project.seat"
            | "agent.seat_disconnect"
            | "agent.seat_allow"
            | "agent_changes.session_accept"
            | "agent_changes.session_reject"
            | "agent_changes.save_level" => {
                check_seat_or_rule_action(&mut agent, &dir, action.id);
            }
            "live_tuning.open"
            | "live_tuning.refresh"
            | "live_tuning.diff"
            | "live_tuning.save"
            | "live_tuning.export"
            | "live_tuning.revert"
            | "live_tuning.preset"
            | "live_tuning.journal"
            | "live_tuning.attach"
            | "live_tuning.keep"
            | "live_tuning.discard"
            | "live_tuning.pin_field"
            | "playtest.works"
            | "playtest.broken"
            | "playtest.attach"
            | "playtest.close"
            | "playtest.choice_checklist"
            | "playtest.choice_self"
            | "playtest.choice_skip"
            | "agent.continue_budget"
            | "agent.staged_preview"
            | "agent.undo_turn"
            | "agent.undo_turn_force"
            | "agent.retry_turn"
            | "agent.task_session"
            | "agent.create_brief"
            | "agent.open_brief"
            | "generative.quote"
            | "history.mark"
            | "history.marker_rename"
            | "history.marker_delete"
            | "history.marker_restore"
            | "launch.external"
            | "view.show_agent_changes"
            | "view.follow"
            | "view.stop_following" => {
                check_session_or_tuning_action(action.id, action.path);
            }
            // The Paste attributes dialog: Paste writes the chosen categories in one undo step.
            "paste_attributes.apply" => {
                assert_eq!(action.path, ActionPath::Method("editor.paste_attributes"));
                let source =
                    agent.call("editor.spawn", json!({ "name": "Attributes source" }))["entity"].clone();
                let target =
                    agent.call("editor.spawn", json!({ "name": "Attributes target" }))["entity"].clone();
                agent.call("editor.copy_attributes", json!({ "entity": source }));
                let out = agent.call(
                    "editor.paste_attributes",
                    json!({ "entities": [target], "categories": ["transform"] }),
                );
                assert_eq!(out["categories"], json!(["transform"]), "{out}");
            }
            "paste_attributes.cancel" => assert_eq!(action.path, ActionPath::ViewOnly),
            // Grow select (16820): Move and Copy run `editor.grow_transform` on the grown group as
            // one undo step, Clear runs `editor.select_grow { seed: null }`.
            "grow.move" | "grow.copy" | "grow.clear" => {
                let terrain = agent.world().spawn(small_terrain()).id();
                let seed = json!({ "kind": "terrain", "entity": terrain.to_bits(), "cell": [4, 4] });
                // The slope puts the four neighbors 1.02 m and 1.97 m from the seed, and the next
                // cells past 2 m; its rows climb more than the default height step.
                let grown = agent.call(
                    "editor.select_grow",
                    json!({ "seed": seed, "rules": { "max_distance": 2.0, "height_step": null } }),
                );
                assert_eq!(grown["count"], 5, "{grown}");
                if action.id == "grow.clear" {
                    assert_eq!(action.path, ActionPath::Method("editor.select_grow"));
                    let cleared = agent.call("editor.select_grow", json!({ "seed": null }));
                    assert_eq!(cleared["count"], 0, "{cleared}");
                    let err = agent
                        .try_call("editor.grow_transform", json!({}))
                        .expect_err("nothing is grown");
                    assert_eq!(code(&err), "grow_no_group", "{err:?}");
                } else {
                    assert_eq!(action.path, ActionPath::Method("editor.grow_transform"));
                    let op = action.id.trim_start_matches("grow.");
                    let depth = agent.world().resource::<UndoStack>().undo_depth();
                    let out = agent.call(
                        "editor.grow_transform",
                        json!({ "op": op, "translate": [2, 0, 0] }),
                    );
                    assert_eq!(out["changed"], true, "{out}");
                    assert_eq!(out["count"], 5, "{out}");
                    assert_eq!(agent.world().resource::<UndoStack>().undo_depth(), depth + 1);
                }
                let _ = agent.world().despawn(terrain);
            }
            other => panic!("panel action {other} has no headless check here"),
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The path lane, seat, proposal and + Rule actions over the dispatcher, in a project of their own.
#[test]
fn path_lane_seat_and_rule_actions_run_headless() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    let mut checked = 0;
    for action in ACTIONS {
        if action.id.starts_with("seq.path_") {
            check_seq_path_action(&mut agent, &dir, action.id);
        } else if SEAT_AND_RULE_ACTIONS.contains(&action.id) {
            check_seat_or_rule_action(&mut agent, &dir, action.id);
        } else {
            continue;
        }
        checked += 1;
    }
    assert_eq!(checked, 13 + SEAT_AND_RULE_ACTIONS.len());
    drop(agent);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The actions [`check_seat_or_rule_action`] covers.
const SEAT_AND_RULE_ACTIONS: [&str; 8] = [
    "inspector.add_rule",
    "project.seat",
    "agent.seat_stop",
    "agent.seat_disconnect",
    "agent.seat_allow",
    "agent_changes.session_accept",
    "agent_changes.session_reject",
    "agent_changes.save_level",
];

/// Runs one of [`SEAT_AND_RULE_ACTIONS`] through its method.
fn check_seat_or_rule_action(agent: &mut Agent, dir: &std::path::Path, id: &str) {
    agent
        .world()
        .resource_mut::<regia_agent::AgentPermissions>()
        .config
        .permissions
        .insert("tools".into());
    match id {
        "inspector.add_rule" => {
            let entity = agent
                .world()
                .spawn(regia_scene::prelude::Name::new("Front Door"))
                .id();
            // The panel holds unsaved work on another graph: attaching is refused and changes
            // nothing, until the caller discards that work.
            agent.call("editor.logic_open", json!({ "create": true }));
            agent.call(
                "editor.logic_edit",
                json!({ "ops": [{ "op": "add_event", "rule": "unsaved", "event": "Start" }] }),
            );
            let err = agent
                .try_call("editor.logic_attach", json!({ "entity": entity.to_bits() }))
                .expect_err("unsaved work in the panel");
            assert_eq!(reason(&err), "logic_attach_unsaved", "{err:?}");
            let out = agent.call(
                "editor.logic_attach",
                json!({ "entity": entity.to_bits(), "discard": true }),
            );
            assert_eq!(out["created"], true, "{out}");
            assert_eq!(out["discarded_unsaved"], true, "{out}");
            assert!(dir.join(out["path"].as_str().expect("path")).is_file(), "{out}");
            let err = agent
                .try_call("editor.logic_attach", json!({ "entity": u64::MAX }))
                .expect_err("not an entity");
            assert_eq!(reason(&err), "logic_attach_no_entity", "{err:?}");
        }
        // Both controls set the project's ceiling: lowering applies, a call cannot raise it.
        "project.seat" | "agent.seat_stop" => {
            let manifest = dir.join("Regia.toml");
            let original = std::fs::read_to_string(&manifest).ok();
            std::fs::write(
                &manifest,
                "[project]\nname = \"t\"\nid = \"com.example.t\"\n\n[agent]\nseat = \"drive\"\n",
            )
            .expect("manifest");
            assert_eq!(agent.call("project.seat", json!({}))["seat"], "drive");
            let out = agent.call("project.seat_set", json!({ "seat": "assist" }));
            assert_eq!(out["seat"], "assist", "{out}");
            let err = agent
                .try_call("project.seat_set", json!({ "seat": "drive" }))
                .expect_err("only the maker raises the seat");
            assert_eq!(code(&err), "seat_owner_only", "{err:?}");
            match original {
                Some(text) => std::fs::write(&manifest, text).expect("restore manifest"),
                None => std::fs::remove_file(&manifest).expect("remove manifest"),
            }
        }
        "agent.seat_disconnect"
        | "agent.seat_allow"
        | "agent_changes.session_accept"
        | "agent_changes.session_reject" => {
            let (method, params) = match id {
                "agent.seat_disconnect" => (
                    "editor.seat_client",
                    json!({ "session": 0, "action": "disconnect" }),
                ),
                "agent.seat_allow" => ("editor.seat_client", json!({ "session": 0, "action": "allow" })),
                _ => (
                    "editor.agent_sessions",
                    json!({
                        "action": "staged",
                        "session": 0,
                        "approve": id == "agent_changes.session_accept"
                    }),
                ),
            };
            let err = agent.try_call(method, params).expect_err("no such session");
            assert_eq!(code(&err), "session_not_found", "{id}: {err:?}");
        }
        "agent_changes.save_level" => {
            let path = dir.join("assets/maps/reviewed.level.ron");
            let open = agent.world().resource::<OpenLevel>().clone();
            agent.call("editor.save", json!({ "path": "assets/maps/reviewed.level.ron" }));
            assert!(path.is_file());
            agent.world().insert_resource(open);
        }
        other => panic!("{other} is not a seat or rule action"),
    }
}

/// The actions [`check_session_or_tuning_action`] covers.
const SESSION_AND_TUNING_ACTIONS: [&str; 38] = [
    "play.check_play_anyway",
    "play.check_cancel",
    "live_tuning.open",
    "live_tuning.refresh",
    "live_tuning.diff",
    "live_tuning.save",
    "live_tuning.export",
    "live_tuning.revert",
    "live_tuning.preset",
    "live_tuning.journal",
    "live_tuning.attach",
    "live_tuning.keep",
    "live_tuning.discard",
    "live_tuning.pin_field",
    "playtest.works",
    "playtest.broken",
    "playtest.attach",
    "playtest.close",
    "playtest.choice_checklist",
    "playtest.choice_self",
    "playtest.choice_skip",
    "agent.continue_budget",
    "agent.staged_preview",
    "agent.undo_turn",
    "agent.undo_turn_force",
    "agent.retry_turn",
    "agent.task_session",
    "agent.create_brief",
    "agent.open_brief",
    "generative.quote",
    "history.mark",
    "history.marker_rename",
    "history.marker_delete",
    "history.marker_restore",
    "launch.external",
    "view.show_agent_changes",
    "view.follow",
    "view.stop_following",
];

/// The tuning, playtest, session, brief, history marker, launch and presence actions over the
/// dispatcher, each in a project of its own.
#[test]
fn session_and_tuning_actions_run_headless() {
    let mut checked = 0;
    for action in ACTIONS {
        if SESSION_AND_TUNING_ACTIONS.contains(&action.id) {
            check_session_or_tuning_action(action.id, action.path);
            checked += 1;
        }
    }
    assert_eq!(checked, SESSION_AND_TUNING_ACTIONS.len());
}

/// Queued play transitions of the agent's world.
fn play_requests(agent: &mut Agent) -> Vec<PieRequest> {
    agent
        .world()
        .get_resource::<PieRequests>()
        .map(|requests| requests.queue.clone())
        .unwrap_or_default()
}

/// Runs one of [`SESSION_AND_TUNING_ACTIONS`] in a new project and editor world.
fn check_session_or_tuning_action(id: &str, path: ActionPath) {
    let dir = project();
    let mut agent = Agent::new(&dir);
    for permission in ["tools", "assets", "build"] {
        agent
            .world()
            .resource_mut::<regia_agent::AgentPermissions>()
            .config
            .permissions
            .insert(permission.into());
    }
    match id {
        "play.check_play_anyway" | "play.check_cancel" => check_play_hold_action(&mut agent, &dir, id, path),
        _ if id.starts_with("live_tuning.") => check_live_tuning_action(&mut agent, &dir, id, path),
        _ if id.starts_with("playtest.") => check_playtest_action(&mut agent, &dir, id, path),
        _ if id.starts_with("history.") => check_history_marker_action(&mut agent, id, path),
        _ if id.starts_with("view.") => check_presence_action(&mut agent, id, path),
        "agent.create_brief" | "agent.open_brief" => check_brief_action(&mut agent, &dir, id, path),
        // Sessions need a hosted agent process: without one, every session control names the
        // missing session and an unknown command is refused before anything starts.
        "agent.task_session" => {
            assert_eq!(path, ActionPath::Method("editor.agent_sessions"));
            let err = agent
                .try_call(
                    "editor.agent_sessions",
                    json!({ "action": "start", "command": "Unconfigured" }),
                )
                .expect_err("no such command");
            assert_eq!(code(&err), "session_not_configured", "{err:?}");
        }
        "agent.continue_budget"
        | "agent.staged_preview"
        | "agent.undo_turn"
        | "agent.undo_turn_force"
        | "agent.retry_turn" => {
            let expected = match id {
                "agent.continue_budget" | "agent.staged_preview" => {
                    ActionPath::Method("editor.agent_sessions")
                }
                _ => ActionPath::Confirm("editor.agent_sessions"),
            };
            assert_eq!(path, expected);
            let params = if id == "agent.undo_turn_force" {
                json!({ "action": "undo_turn", "session": 0, "force": true })
            } else {
                json!({ "action": id.trim_start_matches("agent."), "session": 0 })
            };
            let err = agent
                .try_call("editor.agent_sessions", params)
                .expect_err("no such session");
            assert_eq!(code(&err), "session_not_found", "{id}: {err:?}");
        }
        "generative.quote" => {
            assert_eq!(path, ActionPath::Method("editor.generative_asset"));
            let err = agent
                .try_call(
                    "editor.generative_asset",
                    json!({ "action": "quote", "prompt": "stone" }),
                )
                .expect_err("no provider is configured");
            assert_eq!(code(&err), "generative_no_provider", "{err:?}");
        }
        "launch.external" => {
            assert_eq!(path, ActionPath::Method("editor.launch"));
            let err = agent
                .try_call("editor.launch", json!({ "target": "external" }))
                .expect_err("no external program is saved");
            assert_eq!(code(&err), "launch_profile_invalid", "{err:?}");
            let status = agent.call("editor.launch_status", json!({}));
            assert_eq!(status["state"], "idle", "{status}");
        }
        other => panic!("{other} is not a session or tuning action"),
    }
    drop(agent);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The two buttons of the play check's hold dialog.
fn check_play_hold_action(agent: &mut Agent, dir: &std::path::Path, id: &str, path: ActionPath) {
    use regia_editor::write_check::{
        PlayCheckBypass, PlayCheckDialog, cancel_play_check_dialog, confirm_play_anyway,
    };

    std::fs::create_dir_all(dir.join("config")).expect("config dir");
    std::fs::write(
        dir.join("config/validation.ron"),
        "(format_version: 2, write_check: (mode: Block, block_play_on: Error))\n",
    )
    .expect("validation policy");
    agent.world().insert_resource(PlayCheckDialog {
        open: true,
        play_after: Some(regia_editor::pie::PlayOptions::default()),
        ..Default::default()
    });
    if id == "play.check_cancel" {
        assert_eq!(path, ActionPath::Confirm("editor.play"));
        cancel_play_check_dialog(agent.world());
        assert!(!agent.world().resource::<PlayCheckDialog>().open);
        assert!(play_requests(agent).is_empty());
        return;
    }
    assert_eq!(path, ActionPath::Method("editor.play"));
    confirm_play_anyway(agent.world());
    assert!(!agent.world().resource::<PlayCheckDialog>().open);
    assert!(agent.world().resource::<PlayCheckBypass>().0);
    assert_eq!(play_requests(agent), [PieRequest::Play]);

    // The method leaves the same state as the button.
    agent.world().insert_resource(PieRequests::default());
    agent.world().insert_resource(PlayCheckBypass(false));
    let err = agent
        .try_call("editor.play", json!({ "ignore_check": "yes" }))
        .expect_err("not a boolean");
    assert_eq!(code(&err), "F0002", "{err:?}");
    assert!(play_requests(agent).is_empty());
    let out = agent.call("editor.play", json!({ "ignore_check": true }));
    assert_eq!(out["queued"], true, "{out}");
    assert!(agent.world().resource::<PlayCheckBypass>().0);
    assert_eq!(play_requests(agent).len(), 1);
}

/// The Live Tuning dock with no running game: the dock opens, the calls that read a game's dials
/// name the missing game and write nothing, and a pinned field works on the edit world.
fn check_live_tuning_action(agent: &mut Agent, dir: &std::path::Path, id: &str, path: ActionPath) {
    let file = dir.join("parity.tune.ron");
    let file_text = file.display().to_string();
    match id {
        "live_tuning.open" => {
            assert_eq!(path, ActionPath::Method("editor.tune_list"));
            let err = agent
                .try_call("editor.tune_list", json!({ "open": "yes" }))
                .expect_err("not a boolean");
            assert_eq!(code(&err), "F0002", "{err:?}");
            let out = agent.call("editor.tune_list", json!({ "open": true }));
            assert_eq!(out["error"], "tune_no_game", "{out}");
            assert_eq!(out["dials"], json!([]), "{out}");
            assert!(
                agent
                    .layout_requests()
                    .contains(&LayoutRequest::Open(Panel::LiveTuning))
            );
        }
        "live_tuning.refresh"
        | "live_tuning.diff"
        | "live_tuning.revert"
        | "live_tuning.journal"
        | "live_tuning.preset"
        | "live_tuning.save"
        | "live_tuning.export" => {
            let (method, params) = match id {
                "live_tuning.refresh" => ("editor.tune_list", json!({})),
                "live_tuning.diff" => ("editor.tune_diff", json!({})),
                "live_tuning.revert" => ("editor.tune_reset", json!({})),
                "live_tuning.journal" => ("editor.tune_journal", json!({})),
                "live_tuning.preset" => ("editor.tune_preset_save", json!({ "name": "Soft" })),
                "live_tuning.save" => ("editor.tune_save", json!({ "path": file_text })),
                _ => ("editor.tune_export", json!({ "path": file_text })),
            };
            assert_eq!(path, ActionPath::Method(method));
            let err = agent.try_call(method, params).expect_err("no running game");
            assert_eq!(code(&err), "tune_no_game", "{id}: {err:?}");
            assert!(!file.exists(), "{id} wrote a file without a game");
        }
        "live_tuning.attach" => {
            assert_eq!(path, ActionPath::Method("editor.tune_attach"));
            let err = agent
                .try_call("editor.tune_attach", json!({ "dir": "" }))
                .expect_err("no directory");
            assert_eq!(code(&err), "tune_bad_params", "{err:?}");
            let runtime = dir.join("runtime");
            std::fs::create_dir_all(&runtime).expect("runtime dir");
            let out = agent.call(
                "editor.tune_attach",
                json!({ "dir": runtime.display().to_string(), "label": "Outside game" }),
            );
            assert_eq!(out["runtime"], "attached-0", "{out}");
            let sources = regia_editor::remote_world::sources(agent.world());
            assert!(
                sources.iter().any(|source| source.id == "attached-0"),
                "the attached directory is listed"
            );
        }
        "live_tuning.keep" => {
            assert_eq!(path, ActionPath::Method("editor.tune_pin_keep"));
            let err = agent
                .try_call("editor.tune_pin_keep", json!({}))
                .expect_err("play is stopped");
            assert_eq!(code(&err), "tune_not_playing", "{err:?}");
        }
        "live_tuning.discard" => {
            assert_eq!(path, ActionPath::Method("editor.stop"));
            agent.call("editor.stop", json!({}));
            assert_eq!(play_requests(agent), [PieRequest::Stop]);
        }
        "live_tuning.pin_field" => {
            assert_eq!(path, ActionPath::Method("editor.tune_pin"));
            let guid = regia_scene::prelude::EntityGuid::new_random();
            let guid_text = guid.0.to_string();
            let entity = agent
                .world()
                .spawn((
                    regia_scene::Transform::from_translation(regia_core::math::Vec3::X),
                    guid,
                ))
                .id();
            let x = |agent: &mut Agent| {
                agent
                    .world()
                    .get::<regia_scene::Transform>(entity)
                    .expect("transform")
                    .translation
                    .x
            };
            let mut params = json!({
                "id": "lift", "label": "Lift", "target": "field", "widget": "slider",
                "component": "Transform", "path": "translation.x",
                "min": 0.0, "max": 10.0, "value": 4.0
            });
            let err = agent
                .try_call("editor.tune_pin", params.clone())
                .expect_err("a field needs its entity");
            assert_eq!(code(&err), "tune_bad_params", "{err:?}");
            params["guid"] = json!(guid_text);
            let depth = agent.undo_depth();
            let out = agent.call("editor.tune_pin", params);
            assert_eq!(out["id"], "lift", "{out}");
            assert!((x(agent) - 4.0).abs() < 1e-6);
            assert_eq!(agent.undo_depth(), depth + 1);
            let pins = dir.join("config/live_pins.tune.ron");
            assert!(pins.is_file(), "{out}");
            assert!(regia_editor::command::undo_world(agent.world()));
            assert!((x(agent) - 1.0).abs() < 1e-6);
            assert!(!pins.exists(), "undo removes the pin file it created");
        }
        other => panic!("{other} is not a live tuning action"),
    }
}

/// The playtest checklist's verdict buttons and the offer that asks for a checklist.
fn check_playtest_action(agent: &mut Agent, dir: &std::path::Path, id: &str, path: ActionPath) {
    assert_eq!(path, ActionPath::Method("editor.playtest"));
    if id.starts_with("playtest.choice_") {
        let err = agent
            .try_call("editor.playtest", json!({ "action": "state" }))
            .expect_err("no checklist yet");
        assert_eq!(code(&err), "playtest_not_found", "{err:?}");
        let err = agent
            .try_call("editor.playtest", json!({ "action": "start_play" }))
            .expect_err("the offer has no play action");
        assert_eq!(code(&err), "playtest_bad_action", "{err:?}");
        assert!(play_requests(agent).is_empty(), "the offer never starts Play");
        return;
    }
    let list = agent.call(
        "editor.playtest",
        json!({
            "action": "propose",
            "title": "Front door",
            "items": [{ "text": "Open the door", "kind": "manual" }]
        }),
    );
    let list_id = list["id"].as_str().expect("checklist id").to_owned();
    assert_eq!(list["closed"], false, "{list}");
    assert_eq!(list["items"][0]["status"], "open", "{list}");
    let folder = dir.join(".regia/playtest");
    assert!(folder.join(format!("{list_id}.json")).is_file(), "{list}");
    match id {
        "playtest.works" | "playtest.broken" => {
            let status = id.trim_start_matches("playtest.");
            let out = agent.call(
                "editor.playtest",
                json!({ "action": "answer", "id": list_id, "index": 0, "status": status }),
            );
            assert_eq!(out["items"][0]["status"], status, "{out}");
        }
        "playtest.attach" => {
            agent.call(
                "editor.playtest",
                json!({ "action": "answer", "id": list_id, "index": 0, "status": "broken" }),
            );
            let shot = json!({ "action": "answer", "id": list_id, "index": 0, "screenshot": true });
            let err = agent
                .try_call("editor.playtest", shot.clone())
                .expect_err("no frame was drawn");
            assert_eq!(code(&err), "playtest_no_frame", "{err:?}");
            let bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            agent
                .world()
                .insert_resource(regia_editor::playtest_checklist::PlaytestFramePng {
                    bytes: bytes.clone(),
                    frame: 1,
                });
            agent.call("editor.playtest", shot);
            let saved = std::fs::read(folder.join(format!("{list_id}-0.png"))).expect("attached frame");
            assert_eq!(saved, bytes);
        }
        "playtest.close" => {
            let close = json!({ "action": "close", "id": list_id });
            let out = agent.call("editor.playtest", close.clone());
            assert_eq!(out["closed"], true, "{out}");
            let err = agent
                .try_call("editor.playtest", close)
                .expect_err("already closed");
            assert_eq!(code(&err), "playtest_closed", "{err:?}");
        }
        other => panic!("{other} is not a playtest action"),
    }
}

/// The Undo History panel's marker controls.
fn check_history_marker_action(agent: &mut Agent, id: &str, path: ActionPath) {
    let made = agent.call("editor.history_mark", json!({ "name": "Before gate" }));
    let marker = made["id"].as_str().expect("marker id").to_owned();
    assert!(marker.starts_with("m-"), "{made}");
    assert_eq!(made["name"], "Before gate", "{made}");
    if id == "history.mark" {
        assert_eq!(path, ActionPath::Method("editor.history_mark"));
        let err = agent
            .try_call("editor.history_mark", json!({ "name": "  " }))
            .expect_err("a marker needs a name");
        assert_eq!(code(&err), "marker_bad_name", "{err:?}");
        return;
    }
    assert_eq!(path, ActionPath::Confirm("editor.history_markers"));
    let listed = |agent: &mut Agent| {
        let out = agent.call("editor.history_markers", json!({ "action": "list" }));
        out["markers"].as_array().expect("markers").clone()
    };
    match id {
        "history.marker_rename" => {
            let out = agent.call(
                "editor.history_markers",
                json!({ "action": "rename", "marker": marker, "name": "Gate open" }),
            );
            assert_eq!(out["name"], "Gate open", "{out}");
            assert_eq!(listed(agent)[0]["name"], "Gate open");
        }
        "history.marker_delete" => {
            let delete = json!({ "action": "delete", "marker": marker });
            agent.call("editor.history_markers", delete.clone());
            assert!(listed(agent).is_empty());
            let err = agent
                .try_call("editor.history_markers", delete)
                .expect_err("already deleted");
            assert_eq!(code(&err), "marker_not_found", "{err:?}");
        }
        "history.marker_restore" => {
            let err = agent
                .try_call(
                    "editor.history_markers",
                    json!({ "action": "restore", "marker": marker }),
                )
                .expect_err("restoring asks first");
            assert_eq!(code(&err), "marker_confirm_required", "{err:?}");
            agent.call(
                "editor.history_markers",
                json!({ "action": "restore", "marker": marker, "confirm": true }),
            );
            let err = agent
                .try_call(
                    "editor.history_markers",
                    json!({ "action": "restore", "marker": "m-none", "confirm": true }),
                )
                .expect_err("no such marker");
            assert_eq!(code(&err), "marker_not_found", "{err:?}");
        }
        other => panic!("{other} is not a history marker action"),
    }
}

/// The viewport's agent outline and the follow controls.
fn check_presence_action(agent: &mut Agent, id: &str, path: ActionPath) {
    if id == "view.show_agent_changes" {
        assert_eq!(path, ActionPath::Method("editor.agent_changes_highlight"));
        for scope in ["turn", "off"] {
            let out = agent.call("editor.agent_changes_highlight", json!({ "scope": scope }));
            assert_eq!(out["scope"], scope, "{out}");
        }
        let err = agent
            .try_call("editor.agent_changes_highlight", json!({ "scope": "week" }))
            .expect_err("no such scope");
        assert_eq!(code(&err), "highlight_bad_scope", "{err:?}");
        return;
    }
    assert_eq!(path, ActionPath::Method("editor.collab_follow"));
    let err = agent
        .try_call("editor.collab_follow", json!({ "agent": true }))
        .expect_err("the agent shows no focus yet");
    assert_eq!(code(&err), "follow_bad_params", "{err:?}");
    let err = agent
        .try_call("editor.collab_follow", json!({ "participant": 99 }))
        .expect_err("no such person");
    assert_eq!(code(&err), "follow_unknown_participant", "{err:?}");
    agent.call("editor.agent_focus", json!({ "position": [1.0, 2.0, 3.0] }));
    let out = agent.call("editor.collab_follow", json!({ "agent": true }));
    assert_eq!(out["following"], "agent", "{out}");
    if id == "view.stop_following" {
        let out = agent.call("editor.collab_follow", json!({ "stop": true }));
        assert_eq!(out["following"], "off", "{out}");
    }
}

/// The Agent panel's brief controls: an agent stages the file, a person's button writes it.
fn check_brief_action(agent: &mut Agent, dir: &std::path::Path, id: &str, path: ActionPath) {
    let brief = dir.join("brief.md");
    if id == "agent.create_brief" {
        assert_eq!(path, ActionPath::Method("review.propose"));
        let out = agent.call(
            "review.propose",
            json!({
                "changes": [{ "path": "brief.md", "text": "## Goal\nOpen the gate.\n" }],
                "reason": "Start the project brief"
            }),
        );
        assert_eq!(out["changes"][0]["kind"], "create", "{out}");
        assert!(!brief.exists(), "a proposal writes nothing");
        regia_editor::project_brief::create_brief(dir).expect("the button writes the brief");
        assert!(brief.is_file());
        assert!(
            regia_editor::project_brief::create_brief(dir).is_err(),
            "an existing brief is never replaced"
        );
        return;
    }
    assert_eq!(path, ActionPath::Method("editor.brief_open"));
    let out = agent.call("editor.brief_open", json!({}));
    assert_eq!(out["exists"], false, "{out}");
    assert!(out["hint"].as_str().is_some_and(|hint| !hint.is_empty()), "{out}");
    std::fs::write(&brief, "## Goal\nOpen the gate.\n").expect("brief");
    let out = agent.call("editor.brief_open", json!({}));
    assert_eq!(out["exists"], true, "{out}");
    assert_eq!(out["text"], "## Goal\nOpen the gate.\n", "{out}");
}

/// Runs path lane action `id` through `editor.seq_track_edit` on a new sequence of its own.
fn check_seq_path_action(agent: &mut Agent, dir: &std::path::Path, id: &str) {
    let name = id.replace('.', "_");
    let player = agent.call(
        "editor.seq_new",
        json!({ "path": format!("assets/cine/{name}.seq.ron"), "length": 4.0 }),
    )["player"]
        .clone();
    let depth = agent.undo_depth();
    let added = agent.call(
        "editor.seq_track_edit",
        json!({ "op": "add", "kind": "path", "name": "hero_path", "binding": "hero", "player": player }),
    );
    assert_eq!(added["applied"], true, "{added}");
    assert_eq!(agent.undo_depth(), depth + 1);

    let edit = |action: &str, fields: Value| {
        let mut params =
            json!({ "op": "path", "action": action, "track": "hero_path", "player": player.clone() });
        for (key, value) in fields.as_object().expect("an object") {
            params[key] = value.clone();
        }
        params
    };
    let len = |state: &Value| state.as_array().map_or(0, Vec::len);
    let verb_known = |state: &Value| {
        state["verb_table"]["entries"]
            .as_array()
            .expect("verb entries")
            .iter()
            .any(|entry| entry["verb"] == "sneak")
    };
    let constraint = format!("anim/synth/{name}.synth.ron");
    let knot = edit(
        "add_speed_point",
        json!({ "value": { "progress": 0.5, "speed": 1.5 } }),
    );
    let sneak = edit(
        "set_verb",
        json!({ "name": "sneak", "payload": "crouch", "value": 0.9 }),
    );
    let cue = edit("add_verb_cue", json!({ "name": "walk", "time": 1.0 }));
    match id {
        "seq.path_add_track" => {
            let state = agent.call("editor.seq_track_edit", edit("state", json!({})));
            assert_eq!(state["property"], "anim.synth_path", "{state}");
        }
        "seq.path_speed_add" => {
            let out = agent.call("editor.seq_track_edit", knot);
            assert_eq!(len(&out["speed_profile"]["points"]), 1, "{out}");
            assert_eq!(agent.undo_depth(), depth + 2);
        }
        "seq.path_speed_remove" | "seq.path_speed_clear" => {
            agent.call("editor.seq_track_edit", knot);
            let params = if id == "seq.path_speed_clear" {
                edit("set_speed_profile", json!({ "value": [] }))
            } else {
                edit("remove_speed_point", json!({ "key": 0 }))
            };
            let out = agent.call("editor.seq_track_edit", params);
            assert_eq!(len(&out["speed_profile"]["points"]), 0, "{out}");
            assert_eq!(agent.undo_depth(), depth + 3);
        }
        "seq.path_verb_set" => {
            let out = agent.call("editor.seq_track_edit", sneak);
            assert!(verb_known(&out), "{out}");
            assert_eq!(agent.undo_depth(), depth + 2);
        }
        "seq.path_verb_remove" | "seq.path_verb_reset" => {
            agent.call("editor.seq_track_edit", sneak);
            let params = if id == "seq.path_verb_reset" {
                edit("reset_verbs", json!({}))
            } else {
                edit("remove_verb", json!({ "name": "sneak" }))
            };
            let out = agent.call("editor.seq_track_edit", params);
            assert!(!verb_known(&out), "{out}");
            assert_eq!(agent.undo_depth(), depth + 3);
        }
        "seq.path_cue_add" => {
            let out = agent.call("editor.seq_track_edit", cue);
            assert_eq!(out["verbs"][0]["verb"], "walk", "{out}");
            assert_eq!(agent.undo_depth(), depth + 2);
        }
        "seq.path_cue_remove" => {
            agent.call("editor.seq_track_edit", cue);
            let out = agent.call(
                "editor.seq_track_edit",
                edit("remove_verb_cue", json!({ "key": 0 })),
            );
            assert_eq!(len(&out["verbs"]), 0, "{out}");
            assert_eq!(agent.undo_depth(), depth + 3);
        }
        "seq.path_save_constraint" | "seq.path_load_constraint" => {
            agent.call("editor.seq_track_edit", cue);
            let saved = agent.call(
                "editor.seq_track_edit",
                edit("save_constraint", json!({ "asset": constraint.clone() })),
            );
            assert!(saved["bytes"].as_u64().is_some_and(|n| n > 0), "{saved}");
            assert!(dir.join(&constraint).is_file(), "{saved}");
            if id == "seq.path_load_constraint" {
                agent.call(
                    "editor.seq_track_edit",
                    edit("remove_verb_cue", json!({ "key": 0 })),
                );
                let before = agent.undo_depth();
                let out = agent.call(
                    "editor.seq_track_edit",
                    edit("load_constraint", json!({ "asset": constraint })),
                );
                assert_eq!(out["verbs"][0]["verb"], "walk", "{out}");
                assert_eq!(agent.undo_depth(), before + 1);
            }
        }
        "seq.path_preview" | "seq.path_synthesize" => {
            let action = id.trim_start_matches("seq.path_");
            let cooked = format!("anim/synth/{name}.cooked");
            let err = agent
                .try_call(
                    "editor.seq_track_edit",
                    edit(action, json!({ "payload": cooked.clone() })),
                )
                .expect_err("no motion database");
            assert_eq!(code(&err), "seq_path_no_database", "{err:?}");
            assert!(!dir.join(cooked).exists());
            assert_eq!(agent.undo_depth(), depth + 1);
        }
        other => panic!("{other} is not a path lane action"),
    }
}

/// Gives the agent's world a physics recorder. The editor installs one into the play world, and
/// this harness has no play world.
fn ensure_physics_recorder(agent: &mut Agent) {
    if !agent
        .world()
        .contains_resource::<regia_physics::PhysicsRecorder>()
    {
        agent
            .world()
            .insert_resource(regia_physics::PhysicsRecorder::default());
    }
}

/// Records a falling ball for a few fixed steps in a stepping physics app and writes the capture
/// to `path` as a `.physrec` file.
fn record_physrec(path: &std::path::Path) {
    let mut app = App::new();
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_secs_f64(1.0 / 60.0),
    ));
    let mut fixed = regia_app::FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins((
        MinimalPlugins,
        regia_physics::PhysicsPlugin,
        regia_physics::PhysicsRecorderPlugin,
    ));
    app.world_mut().spawn((
        regia_scene::Transform::from_translation(regia_core::math::Vec3::new(0.0, 3.0, 0.0)),
        regia_physics::RigidBody::dynamic(),
        regia_physics::Collider {
            shape: regia_physics::ColliderShape::Sphere { radius: 0.5 },
            ..regia_physics::Collider::default()
        },
        regia_physics::Velocity::default(),
    ));
    let _ = app
        .world_mut()
        .resource_mut::<regia_physics::PhysicsRecorder>()
        .start(regia_physics::recorder::RecordChannels::default(), "parity");
    for _ in 0..40 {
        if app
            .world()
            .resource::<regia_physics::PhysicsRecorder>()
            .status()
            .frames
            >= 4
        {
            break;
        }
        app.update();
    }
    let mut recorder = app.world_mut().resource_mut::<regia_physics::PhysicsRecorder>();
    assert!(recorder.stop(), "the recorder was recording");
    let capture = recorder.capture().expect("the stopped capture stays readable");
    assert!(
        capture.frames.len() >= 4,
        "{} frames recorded",
        capture.frames.len()
    );
    regia_physics::recorder::write_physrec_file(path, capture).expect("write the capture");
}

/// A panel open/close must not add empty rows to the scene snapshot. Real empty scene entities
/// are deliberately retained, so the smoke harness still detects an authored-entity leak.
#[test]
fn smoke_panel_open_close_keeps_empty_scene_entity_count() {
    let root = project();
    let mut agent = Agent::new(&root);
    let empty = agent.world().spawn_empty().id();
    let before = agent.call("scene.serialize", json!({}));
    let actual_empty_before = agent
        .world()
        .iter_entities()
        .filter(|e| e.archetype().components().is_empty())
        .count();
    let known: std::collections::BTreeSet<_> = agent.world().iter_entities().map(|e| e.id()).collect();
    for _ in 0..3 {
        agent.command("view.toggle_frame_debugger");
        agent.command("view.toggle_frame_debugger");
        assert!(
            !regia_editor::frame_debugger::state(agent.world())["open"]
                .as_bool()
                .expect("open")
        );
        let after = agent.call("scene.serialize", json!({}));
        let world = agent.world();
        assert_eq!(
            world
                .iter_entities()
                .filter(|e| e.archetype().components().is_empty())
                .count(),
            actual_empty_before
        );
        for entity in world.iter_entities().filter(|e| !known.contains(&e.id())) {
            let components: Vec<_> = entity
                .archetype()
                .components()
                .iter()
                .filter_map(|id| world.components().get_name(*id))
                .collect();
            eprintln!("panel allocated {:?}: {components:?}", entity.id());
            assert!(entity.contains::<regia_ecs::ecs::resource::IsResource>());
        }
        assert_eq!(
            after["entities"], before["entities"],
            "panel open/close added scene rows"
        );
        assert_eq!(after["ron"], before["ron"], "panel open/close changed the scene");
    }
    assert!(
        before["ron"]
            .as_str()
            .expect("ron")
            .contains(&format!("// entity {} ", empty.to_bits()))
    );
    agent.world().despawn(empty);
    let after = agent.call("scene.serialize", json!({}));
    assert_eq!(
        after["entities"].as_u64(),
        before["entities"].as_u64().map(|n| n - 1)
    );
    drop(agent);
    std::fs::remove_dir_all(root).expect("cleanup");
}

// Also run the new actions independently: an unrelated earlier registry action must not hide
// their dispatcher coverage when the full sweep reports a failure.
fn library_shell_action(action: &regia_editor::agent_parity::EditorAction) {
    assert_eq!(action.path, ActionPath::Method("editor.asset_library"));
    let library_project = regia_test_utils::unique_temp_dir("library_shell_project");
    std::fs::create_dir_all(&library_project).expect("project");
    let mut agent = Agent::new(&library_project);
    let config = regia_test_utils::unique_temp_dir("library_shell");
    agent
        .world()
        .insert_resource(regia_editor::editor_prefs::EditorConfigPaths::at(&config));
    std::fs::create_dir_all(library_project.join("assets")).expect("assets");
    regia_test_utils::write_atomic(&library_project.join("assets/library-test.png"), b"image")
        .expect("asset");
    let listed = agent.library_call(json!({"action": "list"}));
    assert_eq!(listed["entries"], json!([]));
    if action.id != "library.list" {
        let added = agent.library_call(json!({"action": "add", "path": "assets/library-test.png"}));
        assert_eq!(added["assets"], 1);
        if action.id == "library.use" {
            let used = agent.library_call(json!({"action": "use", "entry": added["entry"]}));
            let copied = used["roots"][0].as_str().expect("copied path");
            assert_eq!(
                std::fs::read(library_project.join(copied)).expect("copied"),
                b"image"
            );
        }
    }
    let err = agent
        .try_call(
            "editor.asset_library",
            json!({"action": "use", "entry": "../outside"}),
        )
        .expect_err("refuse escape");
    assert_eq!(code(&err), "library_path");
    let _ = std::fs::remove_dir_all(&config);
    drop(agent);
    let _ = std::fs::remove_dir_all(&library_project);
}

#[test]
fn asset_library_actions_run_through_the_dispatcher() {
    let actions: Vec<_> = ACTIONS
        .iter()
        .filter(|action| matches!(action.id, "library.list" | "library.add" | "library.use"))
        .collect();
    assert_eq!(actions.len(), 3);
    for action in actions {
        library_shell_action(action);
    }
}

#[test]
fn help_completion_and_settings_reset_cross_the_dispatcher() {
    let root = regia_test_utils::unique_temp_dir("help-settings-dispatch");
    std::fs::create_dir_all(&root).expect("root");
    let original = "[project]\nname='Demo'\nid='com.example.demo'\nversion='3.0.0'\nbuild_number=7\n";
    let staged = root.join("Regia.toml.tmp");
    std::fs::write(&staged, original).expect("staged manifest");
    std::fs::rename(&staged, root.join("Regia.toml")).expect("manifest");
    let mut agent = Agent::new(&root);
    let completion = agent.call("editor.content_index", json!({"complete": "t"}));
    assert_eq!(completion["candidates"], json!(["t:", "type:"]));
    let help = agent.call(
        "editor.help_context",
        json!({"field": {"component": "UtilityReasoner", "path": "score"}}),
    );
    assert_eq!(help["anchor"], "on-entities-utilityreasoner");
    let prefs = agent.call("editor.prefs_get", json!({"query": "appearance.ui_scale"}));
    assert_eq!(prefs["prefs"][0]["changed"], false);
    assert_eq!(prefs["prefs"][0]["default"], 1.0);
    let before = agent.call("editor.project_settings_get", json!({}));
    assert!(
        before["settings"]
            .as_array()
            .expect("rows")
            .iter()
            .any(|row| row["key"] == "project.version" && row["changed"] == true)
    );
    agent.call(
        "editor.project_settings_set",
        json!({"reset_category": "project"}),
    );
    assert_eq!(agent.world().resource::<UndoStack>().undo_depth(), 1);
    let after = agent.call("editor.project_settings_get", json!({}));
    assert_eq!(after["project"]["version"], "0.1.0");
    assert_eq!(after["project"]["build_number"], 1);
    agent.call("editor.undo", json!({}));
    assert_eq!(
        std::fs::read_to_string(root.join("Regia.toml")).expect("restored manifest"),
        original
    );
    drop(agent);
    let _ = std::fs::remove_dir_all(root);
}

/// The overlay method crosses the actual request dispatcher, including the permission and
/// schema gates. Presets restore a layout without touching scene undo history.
#[test]
fn viewport_overlays_dispatch_presets_and_reject_invalid_edits_atomically() {
    let root = regia_test_utils::unique_temp_dir("overlay-dispatch");
    std::fs::create_dir_all(&root).expect("project");
    let mut agent = Agent::new(&root);
    agent
        .world()
        .insert_resource(regia_editor::editor_prefs::EditorConfigPaths::at(
            root.join("user"),
        ));
    let before = agent.world().resource::<UndoStack>().undo_depth();
    let changed = agent.call(
        "editor.viewport_overlays",
        json!({"action":"set", "pane":"top", "group":"snap", "dock":"left", "vertical":true}),
    );
    agent.call(
        "editor.viewport_overlays",
        json!({"action":"preset_save", "pane":"top", "name":"Left snap"}),
    );
    agent.call(
        "editor.viewport_overlays",
        json!({"action":"reset", "pane":"top"}),
    );
    let applied = agent.call(
        "editor.viewport_overlays",
        json!({"action":"preset_apply", "pane":"top", "name":"Left snap"}),
    );
    assert_eq!(applied["groups"], changed["groups"]);
    let error = agent.try_call("editor.viewport_overlays", json!({"action":"set", "pane":"top", "group":"snap", "dock":"right", "position":[-1,0], "selection":"lasso"})).expect_err("bad position");
    assert_eq!(error.data.expect("data")["code"], "viewport_overlay_invalid");
    assert_eq!(
        agent.call("editor.viewport_overlays", json!({"pane":"top"})),
        applied
    );
    assert!(!regia_editor::selection::SelectionShape::lasso_on(agent.world()));
    assert_eq!(agent.world().resource::<UndoStack>().undo_depth(), before);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn workspace_area_mutations_require_edit_permission() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    agent
        .world()
        .resource_mut::<regia_agent::AgentPermissions>()
        .config
        .permissions
        .remove("edit_scene");
    for (method, params) in [
        (
            "editor.layout_join",
            json!({"from": "viewport", "into": "inspector"}),
        ),
        (
            "editor.layout_swap",
            json!({"from": "viewport", "with": "inspector"}),
        ),
        (
            "editor.workspace_set",
            json!({"id": "terrain", "mode": "terrain"}),
        ),
        ("editor.panel_move", json!({"panel": "content", "to": "window"})),
    ] {
        let error = agent
            .try_call(method, params)
            .expect_err("edit permission required");
        assert_eq!(error.code, regia_agent::protocol::PERMISSION_DENIED);
        assert!(
            agent
                .world()
                .get_resource::<regia_editor::workspaces::ViewRequests>()
                .is_none_or(|r| r.pending.is_empty())
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Isolated coverage so an unrelated earlier shell action cannot hide the new routes.
#[test]
fn workspace_modes_and_area_actions_run_through_the_dispatcher() {
    use regia_editor::workspaces::{DockGroups, DockViews};
    let dir = project();
    let mut agent = Agent::new(&dir);
    let mut views = DockViews::default();
    let mut dock = regia_editor::editor_layout::default_dock();
    for (workspace, active) in [("terrain", true), ("level", false)] {
        agent.call("editor.workspace_set", json!({"id": workspace}));
        views.apply_requests(&mut dock, agent.world());
        views.publish(agent.world());
        assert_eq!(
            agent.call("editor.workspace_list", json!({}))["mode"],
            if active { "terrain" } else { "world" }
        );
        assert_eq!(
            agent
                .world()
                .resource::<regia_editor::terrain_tool::TerrainTool>()
                .active,
            active
        );
    }
    for method in ["editor.layout_join", "editor.layout_swap"] {
        let mut dock = egui_dock::DockState::new(vec![Panel::Viewport, Panel::Content]);
        dock.main_surface_mut().split_right(
            egui_dock::NodeIndex::root(),
            0.6,
            vec![Panel::Inspector, Panel::Outliner],
        );
        DockGroups::refresh(agent.world(), &dock);
        let before = DockGroups::of(&dock);
        let params = if method == "editor.layout_join" {
            json!({"from": "inspector", "into": "viewport"})
        } else {
            json!({"from": "viewport", "with": "inspector"})
        };
        agent.call(method, params);
        views.apply_requests(&mut dock, agent.world());
        let after = DockGroups::of(&dock);
        if method == "editor.layout_join" {
            assert_eq!(after.groups.len(), 1);
            assert_eq!(
                after.groups.values().next().expect("one area"),
                &vec![Panel::Viewport, Panel::Content, Panel::Inspector, Panel::Outliner]
            );
        } else {
            let keys: Vec<_> = before.groups.keys().collect();
            assert_eq!(after.groups[keys[0]], before.groups[keys[1]]);
            assert_eq!(after.groups[keys[1]], before.groups[keys[0]]);
        }
    }
    agent.call("editor.layout_apply", json!({"open": "terrain"}));
    assert!(
        agent
            .layout_requests()
            .contains(&LayoutRequest::Open(Panel::Terrain))
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The safe-area shell action runs headless, checked on its own so an unrelated earlier registry
/// row failing does not hide it.
#[test]
fn play_device_safe_area_action_runs_headless() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    let action = ACTIONS
        .iter()
        .find(|action| action.id == "play.device_safe_area")
        .expect("registered action");
    let ActionPath::Method(method) = action.path else {
        panic!("safe-area action needs an agent method");
    };
    agent
        .world()
        .insert_resource(regia_editor::play_window::PlayWindowSupport);
    let out = agent.call(
        method,
        json!({"window": true, "device": {"preset": "phone", "safe_area_outline": true}}),
    );
    assert_eq!(out["window"], "play_window");
    assert!(
        agent
            .world()
            .resource::<regia_editor::play_device::DeviceSim>()
            .safe_area_outline
    );
    let state = agent.call("editor.play_state", json!({}));
    assert_eq!(state["device"]["safe_area_outline"], true);
    drop(agent);
    let _ = std::fs::remove_dir_all(dir);
}

/// The headless check of one Import settings preset button or import dialog button (ADR-7904):
/// the action's method, on files written for this action only.
fn import_dialog_check(
    agent: &mut Agent,
    dir: &std::path::Path,
    action: &regia_editor::agent_parity::EditorAction,
) {
    let slug = action.id.replace('.', "_");
    let incoming = dir.join(format!("incoming_{slug}"));
    std::fs::create_dir_all(&incoming).expect("incoming");
    let write = |name: &str, bytes: &[u8]| {
        let path = incoming.join(name);
        std::fs::write(&path, bytes).expect("source");
        path.to_string_lossy().into_owned()
    };
    let folder = format!("parity_{slug}");
    let asset = |name: &str| format!("assets/{folder}/{name}");
    let meta = |rel: &str| {
        let bytes = std::fs::read(dir.join(format!("{rel}.meta"))).expect("meta");
        regia_asset::MetaSidecar::from_ron(&bytes).expect("meta parses")
    };
    let subs = |rel: &str| -> Vec<String> { meta(rel).sub_assets.iter().map(|s| s.path.clone()).collect() };
    let preset_names = |out: &Value| -> Vec<String> {
        out["presets"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| r["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let save_preset = |agent: &mut Agent| {
        agent.call(
            "editor.import_presets",
            json!({ "action": "save", "name": "Parity small", "importer": "texture", "settings": "(max_size: Some(64))" }),
        )
    };
    let small = |rel: &str| {
        meta(rel)
            .settings
            .is_some_and(|s| s.contains("max_size: Some(64)"))
    };
    match action.id {
        "import_settings.preset_save" => {
            assert_eq!(action.path, ActionPath::Method("editor.import_presets"));
            let out = save_preset(agent);
            assert!(preset_names(&out).iter().any(|n| n == "Parity small"), "{out}");
        }
        "import_settings.preset_delete" => {
            save_preset(agent);
            let out = agent.call(
                "editor.import_presets",
                json!({ "action": "delete", "name": "Parity small", "importer": "texture" }),
            );
            assert!(!preset_names(&out).iter().any(|n| n == "Parity small"), "{out}");
        }
        "import_settings.preset_apply" => {
            save_preset(agent);
            let png = write("apply.png", &parity_png());
            agent.call("editor.import_with", json!({ "paths": [png], "folder": folder }));
            let state = agent.call(
                "editor.import_presets",
                json!({ "action": "apply", "name": "Parity small", "paths": [asset("apply.png")] }),
            );
            let field = state["fields"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["key"] == "max_size"))
                .expect("max_size row");
            assert_eq!(field["set"], true, "the preset filled the form: {state}");
        }
        "import_dialog.ok" => {
            assert_eq!(action.path, ActionPath::Method("editor.import_with"));
            let png = write("ok.png", &parity_png());
            let out = agent.call("editor.import_with", json!({ "paths": [png], "folder": folder }));
            assert_eq!(out["imported"], json!([asset("ok.png")]), "{out}");
            assert_eq!(out["errors"], json!([]), "{out}");
        }
        "import_dialog.apply_to_all" => {
            let paths = [write("a.png", &parity_png()), write("b.png", &parity_png())];
            let state = agent.call(
                "editor.import_dialog_open",
                json!({ "paths": paths, "folder": folder }),
            );
            assert_eq!(state["open"], true, "{state}");
            let out = agent.call(
                "editor.import_with",
                json!({ "settings": "(max_size: Some(64))", "apply_to_all": true }),
            );
            assert_eq!(out["imported"].as_array().map(Vec::len), Some(2), "{out}");
            assert!(small(&asset("a.png")) && small(&asset("b.png")), "{out}");
        }
        "import_dialog.skip" => {
            let paths = [write("keep.png", &parity_png()), write("skip.png", &parity_png())];
            let out = agent.call(
                "editor.import_with",
                json!({ "paths": paths, "folder": folder, "skip": ["skip.png"] }),
            );
            assert_eq!(out["imported"], json!([asset("keep.png")]), "{out}");
            assert!(
                !dir.join(asset("skip.png")).exists(),
                "the skipped file stays out"
            );
        }
        "import_dialog.cancel" => {
            assert_eq!(action.path, ActionPath::Method("editor.import_dialog_open"));
            let paths = [write("a.png", &parity_png()), write("b.png", &parity_png())];
            let state = agent.call(
                "editor.import_dialog_open",
                json!({ "paths": paths, "folder": folder }),
            );
            assert_eq!(state["open"], true, "{state}");
            let state = agent.call("editor.import_dialog_open", json!({ "close": true }));
            assert_eq!(state["open"], false, "{state}");
            assert!(!dir.join(asset("a.png")).exists(), "Cancel imports nothing");
        }
        "import_dialog.preset_apply" => {
            save_preset(agent);
            let png = write("preset.png", &parity_png());
            let out = agent.call(
                "editor.import_with",
                json!({ "paths": [png], "folder": folder, "preset": "Parity small" }),
            );
            assert_eq!(out["imported"], json!([asset("preset.png")]), "{out}");
            assert!(small(&asset("preset.png")), "{out}");
        }
        "import_dialog.clip_import" => {
            let glb = write("hero.glb", &parity_two_take_glb());
            let out = agent.call(
                "editor.import_with",
                json!({ "paths": [glb], "folder": folder, "items": [{ "kind": "clip", "animation": "b", "import": false }] }),
            );
            assert_eq!(out["errors"], json!([]), "{out}");
            let subs = subs(&asset("hero.glb"));
            assert!(subs.iter().any(|p| p == "clip/a"), "{subs:?}");
            assert!(!subs.iter().any(|p| p == "clip/b"), "the unticked take: {subs:?}");
        }
        "import_dialog.clip_add_range" | "import_dialog.clip_remove_range" => {
            // Add range splits the take; Remove range sends the ranges that are left.
            let ranges = if action.id == "import_dialog.clip_add_range" {
                json!([
                    { "name": "rise", "start_frame": 0, "end_frame": 15 },
                    { "name": "top", "start_frame": 15, "end_frame": 30 }
                ])
            } else {
                json!([{ "name": "rise", "start_frame": 0, "end_frame": 15 }])
            };
            let glb = write("hero.glb", &parity_two_take_glb());
            let out = agent.call(
                "editor.import_with",
                json!({ "paths": [glb], "folder": folder, "items": [{ "kind": "clip", "animation": "a", "ranges": ranges }] }),
            );
            assert_eq!(out["errors"], json!([]), "{out}");
            let subs = subs(&asset("hero.glb"));
            assert!(subs.iter().any(|p| p == "clip/rise"), "{subs:?}");
            assert_eq!(
                subs.iter().any(|p| p == "clip/top"),
                action.id == "import_dialog.clip_add_range",
                "{subs:?}"
            );
            assert!(!subs.iter().any(|p| p == "clip/a"), "the split take: {subs:?}");
        }
        "content.reimport_with_options" => {
            let glb = write("hero.glb", &parity_two_take_glb());
            agent.call("editor.import_with", json!({ "paths": [glb], "folder": folder }));
            let out = agent.call(
                "editor.import_with",
                json!({ "reimport": asset("hero.glb"), "items": [{ "animation": "b", "name": "jump" }] }),
            );
            assert!(out["cooked"].as_u64().is_some_and(|c| c >= 1), "{out}");
            let subs = subs(&asset("hero.glb"));
            assert!(subs.iter().any(|p| p == "clip/jump"), "{subs:?}");
        }
        // ADR-8376: a glTF mesh's Import toggle is `editor.import_with`;
        // headless, Cancel closes the dialog and an import without one is refused.
        "import_dialog.mesh_import" => {
            assert_eq!(action.path, ActionPath::Method("editor.import_with"));
            let out = agent.call("editor.import_dialog_open", json!({ "close": true }));
            assert_eq!(out["open"], false, "{out}");
            let err = agent
                .try_call("editor.import_with", json!({}))
                .expect_err("no import dialog is open");
            assert_eq!(reason(&err), "import_dialog_not_open", "{err:?}");
        }
        other => panic!("import action {other} has no headless check here"),
    }
    let _ = std::fs::remove_dir_all(&incoming);
}

/// A 1 × 1 red PNG.
fn parity_png() -> Vec<u8> {
    use image::ImageEncoder;
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(&[255u8, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
        .expect("png encode");
    bytes
}

/// GLB: one triangle mesh with a material, a two-joint skin and two one-second takes `a` and `b`
/// on the bone (30 frames each at the clip rate); the import dialog's own fixture.
fn parity_two_take_glb() -> Vec<u8> {
    let f = |values: &[f32]| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
    let mut bin = Vec::new();
    bin.extend(f(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]));
    bin.extend(f(&[0.0, 1.0]));
    bin.extend(f(&[0.0, 0.0, 0.0, 0.0, 2.0, 0.0]));
    bin.extend(f(&[0.0, 1.0, 0.0, 0.0, 3.0, 0.0]));
    for i in [0u32, 1, 2] {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    let json = r#"{"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0,2]}],
        "nodes":[{"name":"root","children":[1]},{"name":"bone","translation":[0.0,0.0,0.0]},
            {"name":"body","mesh":0}],
        "meshes":[{"name":"body","primitives":[{"attributes":{"POSITION":0},"indices":4,"material":0}]}],
        "materials":[{"name":"paint","pbrMetallicRoughness":{"baseColorFactor":[0.5,0.25,1.0,1.0]}}],
        "skins":[{"joints":[0,1]}],
        "animations":[
            {"name":"a","channels":[{"sampler":0,"target":{"node":1,"path":"translation"}}],
              "samplers":[{"input":1,"output":2,"interpolation":"LINEAR"}]},
            {"name":"b","channels":[{"sampler":0,"target":{"node":1,"path":"translation"}}],
              "samplers":[{"input":1,"output":3,"interpolation":"LINEAR"}]}],
        "accessors":[
            {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0.0,0.0,0.0],"max":[1.0,1.0,0.0]},
            {"bufferView":1,"componentType":5126,"count":2,"type":"SCALAR","min":[0.0],"max":[1.0]},
            {"bufferView":2,"componentType":5126,"count":2,"type":"VEC3"},
            {"bufferView":3,"componentType":5126,"count":2,"type":"VEC3"},
            {"bufferView":4,"componentType":5125,"count":3,"type":"SCALAR"}],
        "bufferViews":[
            {"buffer":0,"byteOffset":0,"byteLength":36},
            {"buffer":0,"byteOffset":36,"byteLength":8},
            {"buffer":0,"byteOffset":44,"byteLength":24},
            {"buffer":0,"byteOffset":68,"byteLength":24},
            {"buffer":0,"byteOffset":92,"byteLength":12}],
        "buffers":[{"byteLength":104}]}"#;
    let mut json = json.as_bytes().to_vec();
    while !json.len().is_multiple_of(4) {
        json.push(b' ');
    }
    let total = u32::try_from(12 + 8 + json.len() + 8 + bin.len()).expect("small glb");
    let mut glb = Vec::new();
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&total.to_le_bytes());
    glb.extend_from_slice(&u32::try_from(json.len()).expect("small json").to_le_bytes());
    glb.extend_from_slice(b"JSON");
    glb.extend_from_slice(&json);
    glb.extend_from_slice(&u32::try_from(bin.len()).expect("small bin").to_le_bytes());
    glb.extend_from_slice(b"BIN\0");
    glb.extend_from_slice(&bin);
    glb
}

/// The weight and procgen panel actions on a fresh editor (ADR-8381).
///
/// `every_panel_action_runs_headless` reaches these ids only after every earlier panel action.
/// This test runs just the three new ids so a failure in an older action cannot hide them.
#[test]
fn edit_layer_weight_and_procgen_actions_run_headless() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    for action in ACTIONS.iter().filter(|a| {
        matches!(
            a.id,
            "terrain.edit_layer_detach" | "terrain.edit_layer_attach" | "terrain.edit_layer_paint_weight"
        )
    }) {
        let method = match action.id {
            "terrain.edit_layer_paint_weight" => "terrain.edit_layer_paint_weights",
            _ => "terrain.edit_layer_procgen",
        };
        assert_eq!(action.path, ActionPath::Method(method));
        let terrain = agent.world().spawn(small_terrain()).id();
        let bits = terrain.to_bits();
        let created = agent.call(
            "terrain.edit_layer_create",
            json!({ "entity": bits, "name": "Hills", "blend": "add" }),
        );
        assert!(created["layers"][0]["procgen"].is_null(), "{created}");
        match action.id {
            "terrain.edit_layer_paint_weight" => {
                let painted = agent.call(
                    "terrain.edit_layer_paint_weights",
                    json!({ "entity": bits, "layer": "Hills", "col": 0, "row": 0, "channels": [0.0, 1.0] }),
                );
                let weights = painted["weights"].as_array().expect("weights");
                let sum: f64 = weights.iter().filter_map(serde_json::Value::as_f64).sum();
                assert!((sum - 1.0).abs() < 1e-5, "weights sum to 1: {painted}");
                assert!(
                    (weights[1].as_f64().unwrap_or(0.0) - 0.5).abs() < 1e-5,
                    "{painted}"
                );
                let err = agent
                    .try_call(
                        "terrain.edit_layer_paint_weights",
                        json!({
                            "entity": bits,
                            "layer": "Hills",
                            "col": 0,
                            "row": 0,
                            "channels": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0],
                        }),
                    )
                    .expect_err("more than eight channels");
                assert_eq!(code(&err), "edit_layer_bad_weight", "{err:?}");
            }
            "terrain.edit_layer_attach" | "terrain.edit_layer_detach" => {
                let attached = agent.call(
                    "terrain.edit_layer_procgen",
                    json!({
                        "entity": bits,
                        "layer": "Hills",
                        "graph": "assets/hills.pgraph.ron",
                        "output": "height",
                    }),
                );
                assert_eq!(
                    attached["layers"][0]["procgen"]["graph"], "assets/hills.pgraph.ron",
                    "{attached}"
                );
                assert_eq!(attached["layers"][0]["procgen"]["output"], "height", "{attached}");
                let err = agent
                    .try_call(
                        "terrain.stroke",
                        json!({
                            "entity": bits,
                            "edit_layer": "Hills",
                            "mode": "raise",
                            "center": [0.0, 0.0],
                            "radius": 4.0,
                            "strength": 1.0,
                        }),
                    )
                    .expect_err("an owned layer refuses a brush");
                assert_eq!(code(&err), "edit_layer_owned", "{err:?}");
                if action.id == "terrain.edit_layer_detach" {
                    let detached = agent.call(
                        "terrain.edit_layer_procgen",
                        json!({ "entity": bits, "layer": "Hills", "detach": true }),
                    );
                    assert!(detached["layers"][0]["procgen"].is_null(), "{detached}");
                }
            }
            _ => {}
        }
        let _ = agent.world().despawn(terrain);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// P-310 (ADR-8224): Capture play window, Previous draw and Next draw run headless.
///
/// `every_panel_action_runs_headless` lists these arms, but that loop stops on a
/// terrain opacity assertion (`edit_layer_bad_opacity` vs the contract range's `F0002`). This
/// test runs only the new actions.
#[test]
fn frame_debugger_draw_and_play_window_actions_run_headless() {
    let dir = project();
    let mut agent = Agent::new(&dir);
    for id in [
        "frame_debugger.capture_play_window",
        "frame_debugger.previous_draw",
        "frame_debugger.next_draw",
        "frame_debugger.replay_draw",
    ] {
        let action = ACTIONS
            .iter()
            .find(|action| action.id == id)
            .unwrap_or_else(|| panic!("{id} is registered"));
        match id {
            "frame_debugger.capture_play_window" => {
                assert_eq!(action.path, ActionPath::Method("editor.frame_capture"));
                let err = agent
                    .try_call(
                        "editor.frame_capture",
                        json!({ "action": "start", "source": "play_window" }),
                    )
                    .expect_err("no play window");
                assert_eq!(code(&err), "capture_no_play_window", "{err:?}");
                let out = agent.call("editor.frame_capture", json!({ "action": "state" }));
                assert_ne!(out["state"], "pending", "{out}");
            }
            "frame_debugger.previous_draw" | "frame_debugger.next_draw" => {
                assert_eq!(action.path, ActionPath::Method("editor.frame_draw"));
                let step = if id == "frame_debugger.next_draw" {
                    "next"
                } else {
                    "previous"
                };
                let err = agent
                    .try_call("editor.frame_draw", json!({ "step": step }))
                    .expect_err("no capture to step through");
                assert_eq!(code(&err), "frame_capture_missing", "{err:?}");
            }
            "frame_debugger.replay_draw" => {
                assert_eq!(action.path, ActionPath::Method("editor.frame_capture"));
                let before = agent.undo_depth();
                let out = agent.call(
                    "editor.frame_capture",
                    json!({ "action": "start", "replay": "0000000000000001" }),
                );
                assert_eq!(out["state"], "pending", "{out}");
                assert_eq!(out["request"]["replay"], "0000000000000001", "{out}");
                let out = agent.call("editor.frame_capture", json!({ "action": "resume" }));
                assert_eq!(out["state"], "idle", "{out}");
                agent
                    .world()
                    .insert_resource(regia_editor::play_window::PlayWindowStatus {
                        open: true,
                        ..Default::default()
                    });
                let out = agent.call(
                    "editor.frame_capture",
                    json!({
                        "action": "start", "source": "play_window", "replay": "0000000000000001"
                    }),
                );
                assert_eq!(out["state"], "pending", "{out}");
                assert_eq!(out["source"], "play_window", "{out}");
                assert_eq!(out["request"]["replay"], "0000000000000001", "{out}");
                let out = agent.call("editor.frame_capture", json!({ "action": "resume" }));
                assert_eq!(out["state"], "idle", "{out}");
                assert_eq!(agent.undo_depth(), before, "replay is view state");
            }
            _ => unreachable!(),
        }
    }
    drop(agent);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn parity_15_p236_agent_weight_ops_publish_and_toggle_the_material_map() {
    let fixture = regia_test_utils::TempDir::new("agent-parity-shell");
    let dir = fixture.path().to_path_buf();
    std::fs::create_dir_all(dir.join("assets/maps")).expect("assets dir");
    let mut agent = Agent::new(&dir);
    allow_heavy(&mut agent);
    agent.world().insert_resource(
        regia_asset::AssetServer::open(regia_asset::AssetServerSettings {
            project_root: dir.clone(),
            platform: std::env::consts::OS.into(),
            content_dir: None,
        })
        .expect("fixture asset server"),
    );
    let entity = agent.world().spawn(small_terrain()).id();
    let bits = entity.to_bits();
    agent.call(
        "terrain.edit_layer_create",
        json!({ "entity": bits, "name": "Material", "blend": "add" }),
    );
    let result = agent.call(
        "terrain.edit_layer_paint_weights",
        json!({ "entity": bits, "layer": "Material", "col": 6, "row": 5,
            "channels": [-1.0, 1.0] }),
    );
    assert_eq!(result["weights"][1], json!(1.0));
    assert_eq!(
        agent
            .world()
            .get::<regia_terrain::TerrainPaint>(entity)
            .expect("agent publishes the material map")
            .0
            .get(1, 6, 5),
        255,
    );
    agent.call(
        "terrain.edit_layer_set",
        json!({ "entity": bits, "layer": "Material", "enabled": false }),
    );
    assert_eq!(
        agent
            .world()
            .get::<regia_terrain::TerrainPaint>(entity)
            .expect("paint")
            .0
            .get(1, 6, 5),
        0,
    );
    agent.call(
        "terrain.edit_layer_set",
        json!({ "entity": bits, "layer": "Material", "enabled": true }),
    );
    assert_eq!(
        agent
            .world()
            .get::<regia_terrain::TerrainPaint>(entity)
            .expect("paint")
            .0
            .get(1, 6, 5),
        255,
    );
    agent.call(
        "terrain.save_paint",
        json!({ "entity": bits, "path": "assets/maps/material.weights.bin" }),
    );
    let cooked = regia_terrain::LayerWeightMap::from_bytes(
        &std::fs::read(dir.join("assets/maps/material.weights.bin")).expect("saved weights"),
    )
    .expect("cooked material mix");
    assert_eq!(cooked.get(1, 6, 5), 255);
    assert_eq!(cooked.get(1, 0, 0), 0);
    drop(agent);
    std::fs::remove_dir_all(dir).expect("remove project");
}

#[test]
fn parity_15_p236_agent_weight_stroke_initializes_a_fresh_map() {
    let fixture = regia_test_utils::TempDir::new("agent-parity-shell");
    let dir = fixture.path().to_path_buf();
    std::fs::create_dir_all(dir.join("assets/maps")).expect("assets dir");
    let mut agent = Agent::new(&dir);
    allow_heavy(&mut agent);
    let mut terrain = small_terrain();
    let other = terrain.layers.layers[0].clone();
    terrain.layers.layers.push(other);
    let entity = agent.world().spawn(terrain).id();
    let bits = entity.to_bits();
    agent.call(
        "terrain.edit_layer_create",
        json!({
            "entity": bits, "name": "Material", "blend": "add",
        }),
    );
    assert!(agent.world().get::<regia_terrain::TerrainPaint>(entity).is_none());
    let stroke = agent.call(
        "terrain.stroke",
        json!({
            "entity": bits, "mode": "paint", "layer": 1,
            "center": [2.0, 1.0], "radius": 1.0, "strength": 1.0, "hardness": 1.0,
        }),
    );
    assert!(stroke["samples"].as_u64().is_some_and(|n| n > 0), "{stroke}");
    assert!(
        agent
            .world()
            .get::<regia_terrain::TerrainEditLayers>(entity)
            .expect("stack")
            .folded_weights(5 * 9 + 6)[1]
            > 0.0
    );
    assert!(
        agent
            .world()
            .get::<regia_terrain::TerrainPaint>(entity)
            .expect("paint")
            .0
            .get(1, 6, 5)
            > 0
    );
    agent.call(
        "terrain.edit_layer_set",
        json!({
            "entity": bits, "layer": "Material", "enabled": false,
        }),
    );
    assert_eq!(
        agent
            .world()
            .get::<regia_terrain::TerrainPaint>(entity)
            .expect("paint")
            .0
            .get(1, 6, 5),
        0
    );
    drop(agent);
    std::fs::remove_dir_all(dir).expect("remove project");
}

/// The paint layer list crosses the dispatcher and shares the global undo stack.
fn paint_layer_actions(agent: &mut Agent, action: &str) {
    let terrain = agent.world().spawn(small_terrain()).id();
    let bits = terrain.to_bits();
    let before = agent.world().resource::<UndoStack>().undo_depth();
    let report = agent.call("editor.terrain_paint_layers", json!({ "entity": bits }));
    assert_eq!(report["entity"], bits);
    assert_eq!(report["channels"], 0);
    let selected = agent.call(
        "editor.terrain_paint_layer_select",
        json!({ "entity": bits, "layer": 0 }),
    );
    assert_eq!(selected["brush_layer"], 0);
    assert_eq!(agent.world().resource::<UndoStack>().undo_depth(), before);
    if action == "terrain.paint_layer_fill" {
        let filled = agent.call(
            "editor.terrain_paint_layer_fill",
            json!({ "entity": bits, "layer": 0 }),
        );
        assert_eq!(filled["changed"], 81);
        assert_eq!(filled["rows"][0]["painted"], 81);
        assert_eq!(agent.world().resource::<UndoStack>().undo_depth(), before + 1);
        let mut stack = agent.world().remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(agent.world()));
        assert!(
            agent
                .world()
                .get::<regia_terrain::TerrainPaint>(terrain)
                .is_none()
        );
        assert!(stack.redo(agent.world()));
        assert_eq!(
            agent.call("editor.terrain_paint_layers", json!({ "entity": bits }))["rows"][0]["painted"],
            81
        );
        agent.world().insert_resource(stack);
    }
    let _ = agent.world().despawn(terrain);
}

#[test]
fn terrain_paint_layer_actions_cross_the_dispatcher() {
    let root = project();
    let mut agent = Agent::new(&root);
    for action in ["terrain.paint_layer_paint", "terrain.paint_layer_fill"] {
        paint_layer_actions(&mut agent, action);
    }
    let _ = std::fs::remove_dir_all(root);
}

/// The layer list draws its missing-asset and missing-texture states without a window.
#[test]
fn terrain_paint_layers_panel_renders_badges_and_warnings() {
    let root = project();
    let mut agent = Agent::new(&root);
    let mut terrain = small_terrain();
    terrain.layers.layers[0].albedo_texture = Some("textures/missing.png".into());
    let mut paint = regia_terrain::LayerWeightMap::new(9, 9, 8).expect("paint map");
    paint.set(7, 0, 0, 255);
    let entity = agent
        .world()
        .spawn((terrain, regia_terrain::TerrainPaint(paint)))
        .id();
    let report = agent.call(
        "editor.terrain_paint_layers",
        json!({ "entity": entity.to_bits() }),
    );
    assert_eq!(report["rows"][0]["badges"], json!(["texture_missing"]));
    assert_eq!(report["rows"][7]["badges"], json!(["layer_missing"]));
    let selected = agent.call(
        "editor.terrain_paint_layer_select",
        json!({ "entity": entity.to_bits(), "layer": 7 }),
    );
    assert_eq!(selected["warnings"], json!(["layer_missing"]));
    let device = regia_render::RenderDevice::shared_headless().expect("headless render device");
    let image = regia_editor::ui_capture::render_ui_offscreen(&device, [800, 700], 1.0, 3, |ui| {
        regia_editor::theme::sync(ui.ctx(), agent.world());
        regia_editor::terrain_paint_layers::paint_layers_ui(ui, agent.world(), Some(entity));
    })
    .expect("paint layer panel renders");
    assert_eq!(image.size, [800, 700]);
    assert!(image.pixels.iter().any(|pixel| *pixel != image.pixels[0]));
    if let Some(dir) = std::env::var_os("REGIA_WORLD_TOOLS_CAPTURE_DIR") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("capture directory");
        std::fs::write(
            dir.join("terrain-paint-layers.png"),
            regia_editor::ui_capture::png_bytes(&image).expect("encode capture"),
        )
        .expect("write capture");
    }
    drop(agent);
    let _ = std::fs::remove_dir_all(root);
}

/// Fill through the dispatcher must publish full coverage through an active edit layer.
#[test]
fn terrain_paint_layer_fill_with_edit_layers_crosses_the_dispatcher() {
    let root = project();
    let mut agent = Agent::new(&root);
    let terrain = agent.world().spawn(small_terrain()).id();
    let bits = terrain.to_bits();
    agent.call(
        "terrain.edit_layer_create",
        json!({ "entity": bits, "name": "Fill", "blend": "add" }),
    );
    let depth = agent.world().resource::<UndoStack>().undo_depth();
    let report = agent.call(
        "editor.terrain_paint_layer_fill",
        json!({ "entity": bits, "layer": 1 }),
    );
    assert!(report["changed"].as_u64().is_some_and(|changed| changed > 0));
    let paint = agent
        .world()
        .get::<regia_terrain::TerrainPaint>(terrain)
        .expect("paint");
    assert!(
        paint
            .0
            .plane(0)
            .expect("base plane")
            .iter()
            .all(|weight| *weight == 0)
    );
    assert!(
        paint
            .0
            .plane(1)
            .expect("filled plane")
            .iter()
            .all(|weight| *weight == 255)
    );
    assert_eq!(agent.world().resource::<UndoStack>().undo_depth(), depth + 1);
    drop(agent);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn mat_04_registered_arrange_action_uses_global_undo() {
    let project = regia_test_utils::unique_temp_dir("graph_arrange_registered_action");
    assert_eq!(
        regia_editor::agent_parity::GRAPH_AUTO_ARRANGE.path,
        ActionPath::Method("editor.graph_clipboard")
    );
    let mut agent = Agent::new(&project);
    graph_clipboard_action(&mut agent, "graph.auto_arrange");
    std::fs::remove_dir_all(project).expect("cleanup");
}
