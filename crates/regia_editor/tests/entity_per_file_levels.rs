// SPDX-License-Identifier: MPL-2.0
//! Entity-per-file levels with readable entity filenames and git status integration (VCS-12,
//! ADR-14901).

use std::path::{Path, PathBuf};
use std::process::Command;

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::editor_prefs::EditorConfigPaths;
use regia_editor::level_io::{self, OpenLevel};
use regia_editor::selection::Selection;
use regia_editor::vcs;
use regia_scene::components::{EntityGuid, Name};
use regia_scene::level_dir::{self, ENTITY_FILE_SUFFIX, EntityNaming, HEADER_FILE, LEVEL_DIR_FORMAT_VERSION};
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};

struct EditorHarness {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl EditorHarness {
    fn new(project: &Path, config: &Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        app.insert_resource(EditorConfigPaths::at(config));
        app.insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(project.to_path_buf()),
        });
        let open = level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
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
        match self.try_call(method, params.clone()) {
            Ok(value) => value,
            Err(err) => panic!("{method} {params}: {err:?}"),
        }
    }

    fn find_entity_by_name(&mut self, target: &str) -> (Entity, regia_core::id::Guid) {
        let mut query = self.app.world_mut().query::<(Entity, &Name, &EntityGuid)>();
        query
            .iter(self.app.world())
            .find(|(_, name, _)| name.as_str() == target)
            .map(|(e, _, g)| (e, g.0))
            .unwrap_or_else(|| panic!("entity named `{target}` not found"))
    }
}

fn error_code(err: &RpcError) -> &str {
    err.data
        .as_ref()
        .and_then(|d| d.get("code").or_else(|| d.get("reason")))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn init_git_project(tag: &str) -> (PathBuf, PathBuf) {
    let root = unique_temp_dir(tag);
    let project = root.join("project");
    let config = root.join("config");
    std::fs::create_dir_all(project.join("assets/levels")).expect("mkdir levels");
    std::fs::create_dir_all(&config).expect("mkdir config");
    std::fs::write(project.join("Regia.toml"), "[project]\nname = \"Vcs12\"\n").expect("manifest");
    std::fs::write(project.join(".gitignore"), "build/\n/.regia\n").expect("gitignore");
    git(&project, &["init", "-q", "-b", "main"]);
    for (key, value) in [
        ("user.name", "Level Author"),
        ("user.email", "author@example.invalid"),
        ("commit.gpgsign", "false"),
        ("core.hooksPath", ".git/no-hooks"),
        ("core.autocrlf", "false"),
    ] {
        git(&project, &["config", key, value]);
    }
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "init"]);
    (root, project)
}

fn snapshot_tree_bytes(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).expect("relative").to_path_buf();
                let bytes = std::fs::read(&path).expect("read");
                out.push((rel, bytes));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// VCS-12 Done-when: a level saves in the one-file-per-entity layout with readable names,
/// round-trips byte for byte, git status names the changed entities, and per-entity VCS badges
/// reflect only the edited entity.
#[test]
fn vcs_12_level_saves_readable_entity_files_round_trips_and_git_status_names_changed_entities() {
    let (root, project) = init_git_project("vcs12-roundtrip-git");
    let config = root.join("config");
    let mut editor = EditorHarness::new(&project, &config);

    // Spawn two named entities, save as a single-file level, and commit it.
    let tower = editor.call(
        "editor.spawn",
        json!({ "name": "Guard Tower #1", "translation": [10.0, 0.0, 5.0] }),
    );
    let gate = editor.call(
        "editor.spawn",
        json!({ "name": "North Gate", "translation": [-4.0, 0.0, 2.0] }),
    );
    let tower_id = tower["entity"].as_u64().expect("tower entity id");
    let gate_id = gate["entity"].as_u64().expect("gate entity id");

    editor.call(
        "editor.save_level",
        json!({ "path": "assets/levels/arena.level.ron" }),
    );
    let meta_path = project.join("assets/levels/arena.level.ron.meta");
    std::fs::write(&meta_path, "(asset_id: \"00000000-0000-0000-0000-000000004242\")").expect("meta");
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "initial single-file level"]);

    // Convert to one-file-per-entity with readable names via the editor agent method.
    let converted = editor.call(
        "editor.level_storage_set",
        json!({ "mode": "dir_readable", "set_default": true }),
    );
    assert_eq!(converted["form"], "dir");
    assert_eq!(converted["entity_naming"], "readable");
    assert_eq!(converted["mode"], "dir_readable");
    assert_eq!(converted["changed"], true);
    assert_eq!(converted["default_mode"], "dir_readable");

    let level_dir = project.join("assets/levels/arena.level.d");
    assert!(level_dir.is_dir(), "directory level created");
    assert!(
        !project.join("assets/levels/arena.level.ron").exists(),
        "single-file form removed"
    );
    assert!(
        project.join("assets/levels/arena.level.d.meta").is_file() && !meta_path.exists(),
        ".meta sidecar followed the conversion"
    );
    assert_eq!(
        editor.app.world().resource::<OpenLevel>().path.as_deref(),
        Some(level_dir.as_path()),
        "open level path follows the converted directory"
    );

    // Header records v2 + Readable naming.
    let header_text = std::fs::read_to_string(level_dir.join(HEADER_FILE)).expect("header");
    let header = level_dir::parse_header(&level_dir.join(HEADER_FILE), &header_text).expect("parse header");
    assert_eq!(header.format_version, LEVEL_DIR_FORMAT_VERSION);
    assert_eq!(header.entity_naming, EntityNaming::Readable);

    // Entity files use `<slug>-<32hex>.entity.ron`.
    let (_, tower_guid) = editor.find_entity_by_name("Guard Tower #1");
    let (_, gate_guid) = editor.find_entity_by_name("North Gate");
    let tower_hex = level_dir::guid_hex(tower_guid);
    let gate_hex = level_dir::guid_hex(gate_guid);
    let expected_tower_rel = format!(
        "entities/{}/guard_tower_1-{tower_hex}{ENTITY_FILE_SUFFIX}",
        &tower_hex[..2]
    );
    let expected_gate_rel = format!(
        "entities/{}/north_gate-{gate_hex}{ENTITY_FILE_SUFFIX}",
        &gate_hex[..2]
    );
    assert!(
        level_dir.join(&expected_tower_rel).is_file(),
        "missing {expected_tower_rel}"
    );
    assert!(
        level_dir.join(&expected_gate_rel).is_file(),
        "missing {expected_gate_rel}"
    );

    // Commit the readable directory layout and snapshot exact bytes.
    git(&project, &["add", "-A"]);
    git(
        &project,
        &["commit", "-q", "-m", "switch arena to readable entity files"],
    );
    let committed_bytes = snapshot_tree_bytes(&level_dir);

    // Byte-for-byte round trip: re-save without edits, and reopen in a fresh editor + re-save.
    editor.call("editor.save_level", json!({}));
    assert_eq!(
        snapshot_tree_bytes(&level_dir),
        committed_bytes,
        "saving an unchanged readable level directory is byte-identical"
    );
    assert!(
        git(&project, &["status", "--porcelain"]).trim().is_empty(),
        "git status stays clean after unchanged save"
    );

    let mut reopened = EditorHarness::new(&project, &config);
    reopened.call(
        "editor.open_level",
        json!({ "path": "assets/levels/arena.level.d" }),
    );
    reopened.call("editor.save_level", json!({}));
    assert_eq!(
        snapshot_tree_bytes(&level_dir),
        committed_bytes,
        "reopen + save round-trips every file byte for byte"
    );
    assert!(
        git(&project, &["status", "--porcelain"]).trim().is_empty(),
        "git status stays clean after reopen + save"
    );

    // Also verify dir_readable -> file -> dir_readable round-trips byte for byte.
    reopened.call("editor.level_storage_set", json!({ "mode": "file" }));
    reopened.call("editor.level_storage_set", json!({ "mode": "dir_readable" }));
    assert_eq!(
        snapshot_tree_bytes(&level_dir),
        committed_bytes,
        "dir_readable -> file -> dir_readable is byte-for-byte identical"
    );
    assert!(
        git(&project, &["status", "--porcelain"]).trim().is_empty(),
        "git status stays clean after full file round-trip"
    );

    // Edit ONLY Guard Tower #1 and save.
    editor.call(
        "editor.set_transform",
        json!({ "entity": tower_id, "translation": [25.0, 1.0, 5.0] }),
    );
    editor.call("editor.save_level", json!({}));

    // Real git status names ONLY the changed entity file (with its readable name).
    let raw_status = git(&project, &["status", "--porcelain"]);
    let status_lines: Vec<&str> = raw_status.lines().collect();
    assert_eq!(
        status_lines.len(),
        1,
        "only the edited entity file changed in git status: {raw_status}"
    );
    assert!(
        status_lines[0].contains("guard_tower_1-"),
        "git status names the changed entity: {raw_status}"
    );
    assert!(
        !raw_status.contains("north_gate-") && !raw_status.contains("level.ron"),
        "untouched entity and level.ron stayed clean: {raw_status}"
    );

    // editor.level_storage reports the layout and the changed entity by name.
    let info = editor.call("editor.level_storage", json!({ "refresh_vcs": true }));
    assert_eq!(info["form"], "dir");
    assert_eq!(info["entity_naming"], "readable");
    assert_eq!(info["mode"], "dir_readable");
    assert_eq!(info["header_changed_in_vcs"], false);
    let changed = info["changed_entities"].as_array().expect("changed_entities");
    assert_eq!(changed.len(), 1, "one changed entity: {info}");
    assert_eq!(changed[0]["slug"], "guard_tower_1");
    assert_eq!(changed[0]["entity_name"], "Guard Tower #1");
    assert_eq!(changed[0]["guid"], tower_guid.to_string());
    assert_eq!(changed[0]["state"], "modified");

    // Outliner per-entity VCS revision cell marks ONLY the edited entity.
    let (tower_ent, _) = editor.find_entity_by_name("Guard Tower #1");
    let (gate_ent, _) = editor.find_entity_by_name("North Gate");
    assert_eq!(
        vcs::revision_cell(editor.app.world(), tower_ent).as_deref(),
        Some("modified"),
        "edited entity shows modified in Outliner revision column"
    );
    assert_eq!(
        vcs::revision_cell(editor.app.world(), gate_ent),
        None,
        "untouched entity stays clean in Outliner revision column"
    );

    // Renaming North Gate updates its readable filename and cleans up the old file.
    editor.call(
        "editor.outliner_rename",
        json!({
            "entity": gate_id,
            "name": "Main Gate",
        }),
    );
    editor.call("editor.save_level", json!({}));
    let expected_renamed_rel = format!(
        "entities/{}/main_gate-{gate_hex}{ENTITY_FILE_SUFFIX}",
        &gate_hex[..2]
    );
    assert!(level_dir.join(&expected_renamed_rel).is_file());
    assert!(!level_dir.join(&expected_gate_rel).exists());
    let rename_status = git(&project, &["status", "--porcelain"]);
    assert!(
        rename_status.contains("north_gate-") && rename_status.contains("main_gate-"),
        "git status shows the renamed entity files: {rename_status}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Two authors editing different entities on separate branches merge cleanly in git with zero
/// conflicts, preserving both edits.
#[test]
fn vcs_12_parallel_edits_to_different_entities_merge_without_conflict() {
    let (root, project) = init_git_project("vcs12-parallel-merge");
    let config = root.join("config");
    let mut editor = EditorHarness::new(&project, &config);

    let tower = editor.call(
        "editor.spawn",
        json!({ "name": "Watchtower", "translation": [0.0, 0.0, 0.0] }),
    );
    let bridge = editor.call(
        "editor.spawn",
        json!({ "name": "Stone Bridge", "translation": [10.0, 0.0, 0.0] }),
    );
    let _ = (tower, bridge);
    editor.call(
        "editor.save_level",
        json!({ "path": "assets/levels/valley.level.ron" }),
    );
    editor.call("editor.level_storage_set", json!({ "mode": "dir_readable" }));
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "base valley level"]);

    // Branch A edits Watchtower only.
    git(&project, &["checkout", "-q", "-b", "author-a"]);
    {
        let mut a = EditorHarness::new(&project, &config);
        a.call(
            "editor.open_level",
            json!({ "path": "assets/levels/valley.level.d" }),
        );
        let (ent, _) = a.find_entity_by_name("Watchtower");
        a.call(
            "editor.set_transform",
            json!({ "entity": ent.to_bits(), "translation": [3.0, 2.0, 1.0] }),
        );
        a.call("editor.save_level", json!({}));
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-q", "-m", "move Watchtower"]);
    }

    // Main (author B) edits Stone Bridge only.
    git(&project, &["checkout", "-q", "main"]);
    {
        let mut b = EditorHarness::new(&project, &config);
        b.call(
            "editor.open_level",
            json!({ "path": "assets/levels/valley.level.d" }),
        );
        let (ent, _) = b.find_entity_by_name("Stone Bridge");
        b.call(
            "editor.set_transform",
            json!({ "entity": ent.to_bits(), "translation": [20.0, 0.0, -5.0] }),
        );
        b.call("editor.save_level", json!({}));
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-q", "-m", "move Stone Bridge"]);
    }

    // Merge author-a into main: conflict-free!
    git(&project, &["merge", "--no-edit", "author-a"]);
    let (merged, report) =
        level_dir::read_level_dir(&project.join("assets/levels/valley.level.d")).expect("read merged");
    assert_eq!(merged.entities.len(), 2);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let watchtower_ron = merged
        .entities
        .iter()
        .find(|e| e.name.as_deref() == Some("Watchtower"))
        .expect("watchtower")
        .components
        .get("regia_scene::transform::Transform")
        .expect("transform")
        .get_ron();
    let bridge_ron = merged
        .entities
        .iter()
        .find(|e| e.name.as_deref() == Some("Stone Bridge"))
        .expect("bridge")
        .components
        .get("regia_scene::transform::Transform")
        .expect("transform")
        .get_ron();
    assert!(watchtower_ron.contains("3.0"), "{watchtower_ron}");
    assert!(bridge_ron.contains("20.0"), "{bridge_ron}");

    let _ = std::fs::remove_dir_all(&root);
}

/// Refusals and default preference behavior: dirty level refusal, invalid mode, path escape,
/// untitled level, and saving a fresh `.level.d` with `vcs.level_entity_files = dir_readable`.
#[test]
fn vcs_12_refusals_and_default_storage_preference() {
    let (root, project) = init_git_project("vcs12-refusals-pref");
    let config = root.join("config");
    let mut editor = EditorHarness::new(&project, &config);

    // Untitled level cannot convert without a path.
    let err = editor
        .try_call("editor.level_storage_set", json!({ "mode": "dir_readable" }))
        .expect_err("untitled");
    assert_eq!(error_code(&err), "level_untitled");

    // Invalid mode refused cleanly.
    let err = editor
        .try_call("editor.level_storage_set", json!({ "mode": "zip" }))
        .expect_err("bad mode");
    assert_eq!(error_code(&err), "invalid_mode");

    // Path outside project refused cleanly.
    let err = editor
        .try_call(
            "editor.level_storage_set",
            json!({ "path": "../outside.level.ron", "mode": "dir_readable" }),
        )
        .expect_err("escape");
    assert_eq!(error_code(&err), "path_outside_project");

    // Set default preference to `dir_readable` via editor.prefs_set and save a fresh `.level.d`.
    editor.call(
        "editor.prefs_set",
        json!({ "values": { "vcs.level_entity_files": "dir_readable" } }),
    );
    let spawned = editor.call(
        "editor.spawn",
        json!({ "name": "Lantern Post", "translation": [1.0, 2.0, 3.0] }),
    );
    let lantern_id = spawned["entity"].as_u64().expect("entity id");
    editor.call(
        "editor.save_level",
        json!({ "path": "assets/levels/courtyard.level.d" }),
    );
    let courtyard = project.join("assets/levels/courtyard.level.d");
    let header_text = std::fs::read_to_string(courtyard.join(HEADER_FILE)).expect("header");
    let header = level_dir::parse_header(&courtyard.join(HEADER_FILE), &header_text).expect("parse");
    assert_eq!(header.entity_naming, EntityNaming::Readable);
    let (_, guid) = editor.find_entity_by_name("Lantern Post");
    let hex = level_dir::guid_hex(guid);
    assert!(
        courtyard
            .join(format!(
                "entities/{}/lantern_post-{hex}{ENTITY_FILE_SUFFIX}",
                &hex[..2]
            ))
            .is_file(),
        "new .level.d honors vcs.level_entity_files = dir_readable"
    );

    // Dirty level refuses storage conversion and preserves disk layout.
    editor.call(
        "editor.set_transform",
        json!({ "entity": lantern_id, "translation": [9.0, 2.0, 3.0] }),
    );
    let err = editor
        .try_call("editor.level_storage_set", json!({ "mode": "file" }))
        .expect_err("dirty level refused");
    assert_eq!(error_code(&err), "level_dirty");
    assert!(courtyard.is_dir(), "directory untouched on dirty refusal");

    // Save, then switch dir_readable -> dir_guid and confirm bare-guid filenames.
    editor.call("editor.save_level", json!({}));
    let switched = editor.call("editor.level_storage_set", json!({ "mode": "dir_guid" }));
    assert_eq!(switched["entity_naming"], "guid");
    assert!(
        courtyard
            .join(format!("entities/{}/{hex}{ENTITY_FILE_SUFFIX}", &hex[..2]))
            .is_file()
    );
    assert!(
        !courtyard
            .join(format!(
                "entities/{}/lantern_post-{hex}{ENTITY_FILE_SUFFIX}",
                &hex[..2]
            ))
            .exists()
    );

    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Part B: Editor UI, keyboard walkthrough, AccessKit, and VCS panel tests
// ---------------------------------------------------------------------------

fn ui_raw(size: [f32; 2], time: f64, events: Vec<egui::Event>) -> egui::RawInput {
    let mut all = vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)];
    all.extend(events);
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(size[0], size[1]),
        )),
        events: all,
        time: Some(time),
        ..Default::default()
    }
}

fn ui_key(key: egui::Key, modifiers: egui::Modifiers) -> Vec<egui::Event> {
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

fn ui_frame(
    ctx: &egui::Context,
    time: &mut f64,
    size: [f32; 2],
    events: Vec<egui::Event>,
    mut draw: impl FnMut(&mut egui::Ui),
) -> egui::accesskit::TreeUpdate {
    ctx.enable_accesskit();
    *time += 0.05;
    let mut out = ctx.run_ui(ui_raw(size, *time, events), |ui| draw(ui));
    out.textures_delta.clear();
    out.platform_output
        .accesskit_update
        .expect("accesskit is enabled")
}

fn ui_focused_name(update: &egui::accesskit::TreeUpdate) -> Option<String> {
    update
        .nodes
        .iter()
        .find(|(id, _)| *id == update.focus)
        .and_then(|(_, node)| node.label().map(str::to_string))
}

fn ui_all_labels(update: &egui::accesskit::TreeUpdate) -> Vec<String> {
    update
        .nodes
        .iter()
        .filter_map(|(_, node)| node.label().map(str::to_string))
        .collect()
}

fn ui_tab_to(
    ctx: &egui::Context,
    time: &mut f64,
    size: [f32; 2],
    target: &str,
    limit: usize,
    mut draw: impl FnMut(&mut egui::Ui),
) -> egui::accesskit::TreeUpdate {
    let mut seen = Vec::new();
    for _ in 0..limit {
        ui_frame(
            ctx,
            time,
            size,
            ui_key(egui::Key::Tab, egui::Modifiers::NONE),
            &mut draw,
        );
        let update = ui_frame(ctx, time, size, vec![], &mut draw);
        let focused = ui_focused_name(&update);
        if focused.as_deref() == Some(target) {
            return update;
        }
        seen.push(focused.unwrap_or_default());
    }
    panic!("Tab never reached `{target}`; focus went through {seen:?}");
}

fn ui_press_key(
    ctx: &egui::Context,
    time: &mut f64,
    size: [f32; 2],
    key: egui::Key,
    mut draw: impl FnMut(&mut egui::Ui),
) -> egui::accesskit::TreeUpdate {
    ui_frame(ctx, time, size, ui_key(key, egui::Modifiers::NONE), &mut draw);
    ui_frame(ctx, time, size, vec![], &mut draw)
}

/// VCS-12 UI: World Settings exposes the Level storage picker (accessible + keyboard reachable),
/// converts `.level.ron` -> `.level.d/` without pushing an undo step, refuses dirty levels with an
/// inline Save and convert / Cancel prompt, and saves + converts cleanly when confirmed.
#[test]
fn vcs_12_ui_world_settings_converts_level_storage_and_handles_dirty_confirmation() {
    let (root, project) = init_git_project("vcs12-ui-world-settings");
    let config = root.join("config");
    let mut editor = EditorHarness::new(&project, &config);

    let tower = editor.call(
        "editor.spawn",
        json!({ "name": "Signal Tower", "translation": [2.0, 0.0, 4.0] }),
    );
    let tower_id = tower["entity"].as_u64().expect("entity id");
    editor.call(
        "editor.save_level",
        json!({ "path": "assets/levels/harbor.level.ron" }),
    );
    let undo_before = editor.app.world().resource::<UndoStack>().undo_depth();

    let ctx = egui::Context::default();
    let mut time = 0.0;
    let size = [900.0, 700.0];
    let world = editor.app.world_mut();

    // Audit our new Level Storage row directly: every interactive widget must be named.
    let row_ctx = egui::Context::default();
    let mut row_time = 0.0;
    ui_frame(&row_ctx, &mut row_time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::level_storage::level_storage_row(ui, world);
        });
    });
    let row_update = ui_frame(&row_ctx, &mut row_time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::level_storage::level_storage_row(ui, world);
        });
    });
    assert_eq!(
        regia_editor::a11y_audit::unnamed_widgets(&row_update),
        Vec::<String>::new(),
        "Level storage row must have no unnamed widgets"
    );

    // Settle initial World Settings draw.
    ui_frame(&ctx, &mut time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    ui_frame(&ctx, &mut time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });

    // Keyboard walkthrough: Tab to the Level storage combo, open it, pick readable entity files.
    ui_tab_to(&ctx, &mut time, size, "Level storage", 40, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    ui_tab_to(
        &ctx,
        &mut time,
        size,
        "One file per entity (readable names)",
        20,
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                regia_editor::world_settings::world_settings_panel(ui, world);
            });
        },
    );
    ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });

    let level_dir = project.join("assets/levels/harbor.level.d");
    assert!(level_dir.is_dir(), "converted to .level.d/ via World Settings");
    assert!(!project.join("assets/levels/harbor.level.ron").exists());
    assert_eq!(
        editor.app.world().resource::<UndoStack>().undo_depth(),
        undo_before,
        "storage layout conversion stays off the undo stack"
    );
    let header_text = std::fs::read_to_string(level_dir.join(HEADER_FILE)).expect("header");
    let header = level_dir::parse_header(&level_dir.join(HEADER_FILE), &header_text).expect("parse");
    assert_eq!(header.entity_naming, EntityNaming::Readable);

    // Make an unsaved edit, then try to convert back to single-file via World Settings.
    editor.call(
        "editor.set_transform",
        json!({ "entity": tower_id, "translation": [15.0, 3.0, 4.0] }),
    );
    assert!(editor.app.world().resource::<UndoStack>().is_dirty());

    let world = editor.app.world_mut();
    ui_tab_to(&ctx, &mut time, size, "Level storage", 250, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    ui_tab_to(&ctx, &mut time, size, "Single file (.level.ron)", 20, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    let prompt_update = ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    assert!(level_dir.is_dir(), "dirty level stays untouched until confirmed");
    let dirty_row_update = ui_frame(&row_ctx, &mut row_time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::level_storage::level_storage_row(ui, world);
        });
    });
    assert_eq!(
        regia_editor::a11y_audit::unnamed_widgets(&dirty_row_update),
        Vec::<String>::new(),
        "dirty confirmation prompt has no unnamed widgets"
    );
    let labels = ui_all_labels(&prompt_update);
    assert!(
        labels.iter().any(|l| l == "Save and convert"),
        "dirty prompt offers Save and convert: {labels:?}"
    );

    // Cancel keeps the directory form and closes the prompt.
    ui_tab_to(&ctx, &mut time, size, "Cancel", 250, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    let after_cancel = ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    assert!(level_dir.is_dir());
    assert!(
        !ui_all_labels(&after_cancel)
            .iter()
            .any(|l| l == "Save and convert"),
        "Cancel dismisses the prompt"
    );

    // Trigger again and confirm with Save and convert via keyboard.
    ui_tab_to(&ctx, &mut time, size, "Level storage", 250, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    ui_tab_to(&ctx, &mut time, size, "Single file (.level.ron)", 20, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    ui_tab_to(&ctx, &mut time, size, "Save and convert", 250, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });
    ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::world_settings::world_settings_panel(ui, world);
        });
    });

    let single_file = project.join("assets/levels/harbor.level.ron");
    assert!(single_file.is_file(), "Save and convert wrote .level.ron");
    assert!(!level_dir.exists(), "old .level.d/ removed after conversion");
    assert!(
        !editor.app.world().resource::<UndoStack>().is_dirty(),
        "Save and convert marks the level saved"
    );
    let saved_text = std::fs::read_to_string(&single_file).expect("read converted level");
    assert!(
        saved_text.contains("15.0"),
        "unsaved entity edit was preserved before conversion: {saved_text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// VCS-12 UI: Editor Preferences shows `vcs.level_entity_files` with localized readable choice
/// labels, updates the preference from the keyboard, and keeps AccessKit clean.
#[test]
fn vcs_12_ui_preferences_panel_sets_default_storage_mode() {
    let (root, project) = init_git_project("vcs12-ui-prefs");
    let config = root.join("config");
    let mut editor = EditorHarness::new(&project, &config);
    let world = editor.app.world_mut();
    world.insert_resource(regia_editor::prefs_panel::PrefsPanelState {
        query: "Default level storage".to_string(),
        ..Default::default()
    });

    let ctx = egui::Context::default();
    let mut time = 0.0;
    let size = [900.0, 600.0];
    ui_frame(&ctx, &mut time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::prefs_panel::preferences_panel(ui, world);
        });
    });
    let settled = ui_frame(&ctx, &mut time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::prefs_panel::preferences_panel(ui, world);
        });
    });
    assert_eq!(
        regia_editor::a11y_audit::unnamed_widgets(&settled),
        Vec::<String>::new(),
        "Preferences panel has no unnamed widgets"
    );

    // Tab to the Default level storage combo and select One file per entity (readable names).
    ui_tab_to(&ctx, &mut time, size, "Default level storage", 40, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::prefs_panel::preferences_panel(ui, world);
        });
    });
    let opened = ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::prefs_panel::preferences_panel(ui, world);
        });
    });
    let labels = ui_all_labels(&opened);
    assert!(
        labels.iter().any(|l| l == "One file per entity (readable names)"),
        "Preferences choice list shows localized readable labels: {labels:?}"
    );
    ui_tab_to(
        &ctx,
        &mut time,
        size,
        "One file per entity (readable names)",
        20,
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                regia_editor::prefs_panel::preferences_panel(ui, world);
            });
        },
    );
    ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            regia_editor::prefs_panel::preferences_panel(ui, world);
        });
    });

    assert_eq!(
        regia_editor::level_storage::default_storage_mode(world),
        regia_editor::level_storage::LevelStorageMode::DirReadable
    );
    assert_eq!(
        regia_editor::level_storage::default_save_level_filename(world),
        "untitled.level.d"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// VCS-12 UI: Revision Control panel displays changed `.entity.ron` rows by readable entity name
/// and level name, stages the underlying `.entity.ron` path from the keyboard, and virtualizes
/// large entity change lists cleanly.
#[test]
fn vcs_12_ui_revision_control_panel_shows_readable_entity_names_and_stages_via_keyboard() {
    let (root, project) = init_git_project("vcs12-ui-vcs-panel");
    let config = root.join("config");
    let mut editor = EditorHarness::new(&project, &config);

    let tower = editor.call(
        "editor.spawn",
        json!({ "name": "Guard Tower #1", "translation": [1.0, 0.0, 0.0] }),
    );
    let _gate = editor.call(
        "editor.spawn",
        json!({ "name": "North Gate", "translation": [5.0, 0.0, 0.0] }),
    );
    let tower_id = tower["entity"].as_u64().expect("entity id");
    editor.call(
        "editor.save_level",
        json!({ "path": "assets/levels/arena.level.ron" }),
    );
    editor.call("editor.level_storage_set", json!({ "mode": "dir_readable" }));
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "commit readable arena"]);

    // Edit only Guard Tower #1 and save.
    editor.call(
        "editor.set_transform",
        json!({ "entity": tower_id, "translation": [12.0, 0.0, 0.0] }),
    );
    editor.call("editor.save_level", json!({}));

    let world = editor.app.world_mut();
    vcs::refresh_now(world);
    let mut panel = vcs::panel::VcsPanel::default();
    panel.open = true;
    world.insert_resource(panel);

    let ctx = egui::Context::default();
    let mut time = 0.0;
    let size = [760.0, 960.0];
    ui_frame(&ctx, &mut time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| vcs::panel::draw_and_apply(ui, world));
    });
    let settled = ui_frame(&ctx, &mut time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| vcs::panel::draw_and_apply(ui, world));
    });
    assert_eq!(
        regia_editor::a11y_audit::unnamed_widgets(&settled),
        Vec::<String>::new(),
        "Revision Control panel has no unnamed widgets"
    );
    let labels = ui_all_labels(&settled);
    assert!(
        labels.iter().any(|l| l == "Guard Tower #1 (arena)"),
        "Revision Control row shows readable entity name + level: {labels:?}"
    );
    assert!(
        !labels.iter().any(|l| l.contains("North Gate")),
        "untouched sibling entity is not listed: {labels:?}"
    );

    // Stage the readable entity row using keyboard only (Tab -> Space -> Tab to Stage -> Enter).
    ui_tab_to(&ctx, &mut time, size, "Guard Tower #1 (arena)", 40, |ui| {
        egui::CentralPanel::default().show(ui, |ui| vcs::panel::draw_and_apply(ui, world));
    });
    ui_press_key(&ctx, &mut time, size, egui::Key::Space, |ui| {
        egui::CentralPanel::default().show(ui, |ui| vcs::panel::draw_and_apply(ui, world));
    });
    ui_tab_to(&ctx, &mut time, size, "Stage", 40, |ui| {
        egui::CentralPanel::default().show(ui, |ui| vcs::panel::draw_and_apply(ui, world));
    });
    ui_press_key(&ctx, &mut time, size, egui::Key::Enter, |ui| {
        egui::CentralPanel::default().show(ui, |ui| vcs::panel::draw_and_apply(ui, world));
    });

    let staged = git(&project, &["diff", "--cached", "--name-only"]);
    assert!(
        staged.contains("guard_tower_1-") && staged.trim().ends_with(ENTITY_FILE_SUFFIX),
        "staging the readable row staged the underlying .entity.ron file: {staged}"
    );

    // Virtualization check: 250 changed entity files render a bounded visible window.
    let mut synthetic_files = Vec::new();
    for i in 0..250_u128 {
        let guid = regia_core::id::Guid::from_u128(0xaa00_0000_0000_0000_0000_0000_0000_0000 + i + 1);
        let hex = level_dir::guid_hex(guid);
        synthetic_files.push(vcs::FileStatus {
            path: format!(
                "assets/levels/huge.level.d/entities/{}/prop_{i}-{hex}{ENTITY_FILE_SUFFIX}",
                &hex[..2]
            ),
            orig_path: None,
            staged: vcs::Change::Unmodified,
            unstaged: vcs::Change::Modified,
            kind: vcs::EntryKind::Tracked,
        });
    }
    let synthetic_state = vcs::VcsState::Ready(std::sync::Arc::new(vcs::RepoStatus {
        branch: Some("main".to_string()),
        detached: false,
        head: Some("deadbeef".to_string()),
        files: synthetic_files,
    }));
    let mut virt_panel = vcs::panel::VcsPanel::default();
    let virt_ctx = egui::Context::default();
    let mut virt_time = 0.0;
    let virt_update = ui_frame(&virt_ctx, &mut virt_time, [760.0, 960.0], vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            vcs::panel::panel_ui(ui, &mut virt_panel, Some(&synthetic_state));
        });
    });
    let rendered_props = ui_all_labels(&virt_update)
        .into_iter()
        .filter(|l| l.starts_with("prop_") && l.ends_with("(huge)"))
        .count();
    assert!(
        rendered_props > 0 && rendered_props < 60,
        "250 changed entities virtualized to visible window only (got {rendered_props})"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// VCS-12 UI: Outliner Revision column renders `"M"` only for the edited entity in a `.level.d/`
/// level, keeps AccessKit clean, and provides an entity-file tooltip.
#[test]
fn vcs_12_ui_outliner_revision_column_marks_only_edited_entity_and_has_entity_tooltip() {
    let (root, project) = init_git_project("vcs12-ui-outliner-rev");
    let config = root.join("config");
    let mut editor = EditorHarness::new(&project, &config);

    let tower = editor.call(
        "editor.spawn",
        json!({ "name": "Guard Tower #1", "translation": [0.0, 0.0, 0.0] }),
    );
    let _gate = editor.call(
        "editor.spawn",
        json!({ "name": "North Gate", "translation": [4.0, 0.0, 0.0] }),
    );
    let tower_id = tower["entity"].as_u64().expect("entity id");
    editor.call(
        "editor.save_level",
        json!({ "path": "assets/levels/fort.level.ron" }),
    );
    editor.call("editor.level_storage_set", json!({ "mode": "dir_readable" }));
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "commit fort"]);

    editor.call(
        "editor.set_transform",
        json!({ "entity": tower_id, "translation": [8.0, 0.0, 0.0] }),
    );
    editor.call("editor.save_level", json!({}));

    let (tower_ent, _) = editor.find_entity_by_name("Guard Tower #1");
    let (gate_ent, _) = editor.find_entity_by_name("North Gate");

    let world = editor.app.world_mut();
    vcs::refresh_now(world);
    {
        let mut view =
            world.get_resource_or_insert_with(regia_editor::outliner_columns::OutlinerViewState::default);
        view.trees
            .entry(regia_editor::outliner_columns::MAIN_TREE.to_string())
            .or_default()
            .set_shown(regia_editor::outliner_columns::Column::Revision, true);
    }

    assert_eq!(
        regia_editor::outliner_columns::cell_text(
            world,
            tower_ent,
            regia_editor::outliner_columns::Column::Revision
        ),
        "modified"
    );
    assert_eq!(
        regia_editor::outliner_columns::cell_text(
            world,
            gate_ent,
            regia_editor::outliner_columns::Column::Revision
        ),
        ""
    );
    let hover = regia_editor::outliner_prefab_source::revision_hover(world, tower_ent, "modified")
        .expect("hover text");
    assert!(
        hover.contains("entity file"),
        "per-entity level revision hover mentions entity file: {hover}"
    );

    let ctx = egui::Context::default();
    let mut time = 0.0;
    let size = [900.0, 600.0];
    regia_editor::visibility::mark_internal_entities(world);
    ui_frame(&ctx, &mut time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| regia_editor::outliner::outliner_panel(ui, world));
    });
    let update = ui_frame(&ctx, &mut time, size, vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| regia_editor::outliner::outliner_panel(ui, world));
    });
    assert_eq!(
        regia_editor::a11y_audit::unnamed_widgets(&update),
        Vec::<String>::new(),
        "Outliner with Revision column has no unnamed widgets"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A `.level.d` whose `level.ron` header is present but unreadable keeps its readable entity
/// layout across a save: the editor infers the naming from the existing `<slug>-…entity.ron`
/// file names instead of defaulting to bare-GUID names, so a save never flattens the directory
/// into a mixed, data-losing layout (ADR-15111). Corrupting the on-disk header after the level
/// has been loaded into the editor mirrors a mid-crash or partial external edit.
#[test]
fn vcs_12_corrupt_header_save_keeps_readable_entity_layout() {
    let (root, project) = init_git_project("vcs12-corrupt-header-save");
    let config = root.join("config");
    let mut editor = EditorHarness::new(&project, &config);

    // Spawn an entity (with a Transform) and save it as a readable one-file-per-entity level.
    let spawned = editor.call(
        "editor.spawn",
        json!({ "name": "Silo", "translation": [0.0, 0.0, 0.0] }),
    );
    let silo_id = spawned["entity"].as_u64().expect("spawned entity id");
    editor.call(
        "editor.save_level",
        json!({ "path": "assets/levels/harbor.level.ron" }),
    );
    editor.call("editor.level_storage_set", json!({ "mode": "dir_readable" }));
    let level_dir = project.join("assets/levels/harbor.level.d");
    let (_, g1) = editor.find_entity_by_name("Silo");

    // Corrupt the on-disk header after the level is in memory, then edit and save.
    std::fs::write(level_dir.join(HEADER_FILE), "not valid ron [[[[").expect("corrupt header");
    editor.call(
        "editor.set_transform",
        json!({ "entity": silo_id, "translation": [5.0, 0.0, 0.0] }),
    );
    editor.call("editor.save_level", json!({}));

    // The readable entity file survives and no bare-GUID duplicate (a mixed layout) appears.
    let hex = level_dir::guid_hex(g1);
    assert!(
        level_dir
            .join(format!("entities/{}/silo-{hex}{ENTITY_FILE_SUFFIX}", &hex[..2]))
            .is_file(),
        "readable entity file kept across the corrupt-header save"
    );
    assert!(
        !level_dir
            .join(format!("entities/{}/{hex}{ENTITY_FILE_SUFFIX}", &hex[..2]))
            .exists(),
        "no bare-GUID duplicate flattens the readable layout"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Writes a level of two records whose `props` member sits in a layer file; `dir` picks the form of
/// the level. Returns the level, the layer file and the guids the level reads as.
fn write_level_with_layer_file(levels: &Path, dir: bool) -> (PathBuf, PathBuf, Vec<regia_core::id::Guid>) {
    use regia_scene::layer_file::{layer_file_path, split_layers};
    let text = format!(
        "SceneFile(format_version: {}, entities: [
            (guid: \"00000000-0000-0000-0000-0000000000b2\", name: \"Yard\", components: {{}}),
            (guid: \"00000000-0000-0000-0000-0000000000c3\", name: \"Barrel\", components: {{
                \"regia_scene::layers::LayerMembership\": (layers: [\"props\"]) }}),
        ])",
        regia_scene::format::SCENE_FORMAT_VERSION
    );
    let scene = regia_scene::format::SceneFile::from_ron_str(&text).expect("scene");
    let (rest, layers) = split_layers(&scene, &std::collections::BTreeSet::from(["props".to_string()]));
    std::fs::create_dir_all(levels).expect("levels folder");
    let level = if dir {
        let level = levels.join("yard.level.d");
        level_dir::write_level_dir(&level, &rest).expect("level directory");
        level
    } else {
        let level = levels.join("yard.level.ron");
        std::fs::write(&level, rest.to_ron_string().expect("ron")).expect("level file");
        level
    };
    let layer = layer_file_path(&level, "props");
    std::fs::write(&layer, layers["props"].to_ron_string().expect("ron")).expect("layer file");
    let guids = stored_guids(&level);
    assert_eq!(guids.len(), 2);
    (level, layer, guids)
}

fn stored_guids(level: &Path) -> Vec<regia_core::id::Guid> {
    let scene = level_dir::read_level_as_stored(level).expect("the level reads");
    let mut guids: Vec<_> = scene.entities.iter().map(|e| e.guid).collect();
    guids.sort();
    guids
}

/// A conversion folds the layer files into its output and removes them with the source form: left
/// beside it, the next read would fold their records in a second time and refuse the level.
fn converts_with_its_layer_file(dir: bool, mode: &str, out: &str) {
    let root = unique_temp_dir("level-storage-layer-file");
    let project = root.join("project");
    let levels = project.join("assets/levels");
    let (level, layer, guids) = write_level_with_layer_file(&levels, dir);
    let mut editor = EditorHarness::new(&project, &root.join("config"));
    let rel = level.strip_prefix(&project).expect("inside").to_path_buf();
    let report = editor.call("editor.level_storage_set", json!({ "path": rel, "mode": mode }));
    assert_eq!(stored_guids(&levels.join(out)), guids);
    assert!(!layer.exists() && !level.exists());
    let deleted = report["deleted"].as_array().expect("deleted");
    assert!(
        deleted.contains(&json!("assets/levels/yard.props.layer.ron")),
        "{deleted:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_file_level_with_a_layer_file_converts_to_a_directory_that_reads() {
    converts_with_its_layer_file(false, "dir_readable", "yard.level.d");
}

#[test]
fn a_directory_level_with_a_layer_file_converts_to_a_file_that_reads() {
    converts_with_its_layer_file(true, "file", "yard.level.ron");
}
