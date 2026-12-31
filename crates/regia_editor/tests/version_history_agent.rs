// SPDX-License-Identifier: MPL-2.0
//! Version history and project duplicate over the real agent dispatcher (ADR-7928,
//! `book/agents/editor-autosave.md` "Version history"): `editor.versions`,
//! `editor.version_preview`, `editor.version_restore` and `editor.duplicate_project`.

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::level_io;
use regia_editor::selection::Selection;
use regia_editor::viewport::{EditorCamera, ViewportSettings};
use serde_json::{Value, json};

struct Agent {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Agent {
    /// The editor's edit world with the agent plugin and an in-process inbox (as
    /// `agent_parity_shell` builds it).
    fn new(project: &std::path::Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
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

    fn names(&mut self) -> Vec<String> {
        let world = self.app.world_mut();
        let mut query = world.query::<&regia_scene::prelude::Name>();
        let mut out: Vec<String> = query.iter(world).map(|n| n.as_str().to_owned()).collect();
        out.sort();
        out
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

/// P-325 end to end: a save and an autosave each keep a version; the preview reads one; the
/// restore replaces the open level as one undo step that `editor.undo` reverts; the errors are the
/// documented codes.
#[test]
fn versions_preview_restore_and_undo_over_the_dispatcher() {
    let dir = regia_test_utils::unique_temp_dir("version-history-agent");
    std::fs::create_dir_all(dir.join("assets/maps")).expect("assets");
    std::fs::write(dir.join("Regia.toml"), "[project]\nname = \"History\"\n").expect("manifest");
    let mut agent = Agent::new(&dir);
    agent.call("editor.spawn", json!({ "name": "SavedRock" }));
    agent.call(
        "editor.save_level",
        json!({ "path": "assets/maps/main.level.ron" }),
    );
    agent.call("editor.spawn", json!({ "name": "AutosavedRock" }));
    agent.call("editor.autosave_now", json!({}));

    let listed = agent.call("editor.versions", json!({}));
    assert_eq!(listed["target"]["kind"], "level", "{listed}");
    assert_eq!(
        listed["target"]["original"], "assets/maps/main.level.ron",
        "{listed}"
    );
    let sources: Vec<&str> = listed["versions"]
        .as_array()
        .expect("versions")
        .iter()
        .filter_map(|v| v["source"].as_str())
        .collect();
    assert_eq!(sources, ["autosave", "save"], "{listed}");
    let saved_id = listed["versions"][1]["id"].as_str().expect("id").to_owned();

    let shown = agent.call("editor.version_preview", json!({ "id": saved_id }));
    assert_eq!(shown["entities"], json!(["SavedRock"]), "{shown}");
    assert_eq!(shown["source"], "save");

    let restored = agent.call("editor.version_restore", json!({ "id": saved_id }));
    assert_eq!(restored["restored"], json!(saved_id), "{restored}");
    assert_eq!(agent.names(), ["SavedRock"]);
    agent.call("editor.undo", json!({}));
    assert_eq!(
        agent.names(),
        ["AutosavedRock", "SavedRock"],
        "undo reverts the restore"
    );

    let err = agent
        .try_call(
            "editor.version_restore",
            json!({ "id": "0123456789abcdef/0000000000001-000000-save" }),
        )
        .expect_err("missing");
    assert_eq!(code(&err), "no_such_version");
    let err = agent
        .try_call("editor.version_preview", json!({}))
        .expect_err("no id");
    assert_eq!(code(&err), "invalid_version_id");
    let _ = std::fs::remove_dir_all(&dir);
}

/// P-327 end to end: `editor.duplicate_project` copies the sources beside the project and refuses
/// an existing folder and one inside the project.
#[test]
fn duplicate_project_over_the_dispatcher() {
    let dir = regia_test_utils::unique_temp_dir("version-history-duplicate");
    std::fs::create_dir_all(dir.join("assets/maps")).expect("assets");
    std::fs::create_dir_all(dir.join("target/debug")).expect("target");
    std::fs::write(dir.join("target/debug/out"), "x").expect("target file");
    std::fs::write(dir.join("Regia.toml"), "[project]\nname = \"Dup\"\n").expect("manifest");
    let mut agent = Agent::new(&dir);
    let name = format!("{}-copy", dir.file_name().and_then(|n| n.to_str()).expect("name"));
    let out = agent.call("editor.duplicate_project", json!({ "dest": name }));
    let copy = dir.with_file_name(&name);
    assert!(copy.join("Regia.toml").is_file(), "{out}");
    assert!(!copy.join("target").exists(), "{out}");
    assert!(
        out["skipped"]
            .as_array()
            .is_some_and(|s| s.contains(&json!("target/"))),
        "{out}"
    );
    let err = agent
        .try_call("editor.duplicate_project", json!({ "dest": name }))
        .expect_err("exists");
    assert_eq!(code(&err), "duplicate_dest_exists");
    let inside = dir.join("assets/copy").display().to_string();
    let err = agent
        .try_call("editor.duplicate_project", json!({ "dest": inside }))
        .expect_err("inside");
    assert_eq!(code(&err), "duplicate_dest_inside");
    let err = agent
        .try_call("editor.duplicate_project", json!({}))
        .expect_err("no dest");
    assert_eq!(code(&err), "invalid_dest");
    let _ = std::fs::remove_dir_all(&copy);
    let _ = std::fs::remove_dir_all(&dir);
}

/// P-327: opening an old project offers an upgrade with an archive backup enabled;
/// confirmation preserves the original sources before migrating and opening the project.
#[test]
fn parity_13_p327() {
    let dir = regia_test_utils::unique_temp_dir("parity-13-upgrade");
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    let manifest = "[project]\nname = \"Upgrade\"\nengine = \"0.6\"\n";
    std::fs::write(dir.join("Regia.toml"), manifest).expect("manifest");
    std::fs::write(dir.join("assets/readme.txt"), "original source").expect("source");
    let cue = "(version: 2, name: \"intro\", sounds: [])";
    std::fs::write(dir.join("assets/intro.cue.ron"), cue).expect("old cue");
    std::fs::create_dir_all(dir.join("target")).expect("build output");
    std::fs::write(dir.join("target/generated.bin"), b"excluded").expect("build output");
    let recent = regia_test_utils::unique_temp_dir("parity-13-recent");
    regia_editor::project::set_recent_file_for_tests(recent.join("recent.ron"));
    let canonical = dir.canonicalize().expect("canonical project root");
    let mut agent = Agent::new(&dir);
    agent.call("editor.spawn", json!({"name": "BeforeUpgrade"}));
    let prompt = agent.call("editor.open_project", json!({ "path": dir }));
    assert_eq!(
        prompt["upgrade_required"], true,
        "old projects must offer the upgrade prompt"
    );
    assert_eq!(prompt["backup"], true, "backup defaults on");
    assert_eq!(prompt["files"], 1, "the old cue is one migration document");
    let unchanged = json!({
        "entity": { "name": "BeforeUpgrade" },
        "component": "Transform", "path": "translation.x", "op": "eq", "value": 0.0,
    });
    assert_eq!(
        agent.call(
            "play.expect",
            json!({ "assertions": [{ "name": "upgrade offer preserves the edit world", "condition": unchanged }] }),
        )["pass"],
        true
    );
    assert_eq!(
        agent.call("play.wait_until", json!({ "condition": unchanged }))["satisfied"],
        true
    );
    assert!(
        agent.names().contains(&"BeforeUpgrade".to_string()),
        "offering the upgrade leaves the edit world intact"
    );
    assert!(
        !recent.join("recent.ron").exists(),
        "unconfirmed projects are not recorded as opened"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("Regia.toml")).expect("unchanged"),
        manifest
    );
    let opened = agent.call("editor.open_project", json!({ "path": dir, "upgrade": true }));
    assert_eq!(opened["root"], canonical.to_string_lossy().as_ref());
    assert!(
        !agent.names().contains(&"BeforeUpgrade".to_string()),
        "the confirmed open starts a fresh edit world"
    );
    let backup = std::path::PathBuf::from(opened["backup_archive"].as_str().expect("archive path"));
    assert!(backup.is_file(), "backup is an archive file");
    assert!(
        !backup.starts_with(&canonical),
        "backup lives outside the project"
    );
    let bytes = std::fs::read(&backup).expect("archive");
    assert_eq!(&bytes[257..263], b"ustar\0");
    let mut entries = std::collections::BTreeMap::new();
    let mut at = 0;
    while bytes[at..at + 512].iter().any(|b| *b != 0) {
        let header = &bytes[at..at + 512];
        let name = std::str::from_utf8(&header[..100])
            .expect("name")
            .trim_end_matches('\0');
        let size_text = std::str::from_utf8(&header[124..136])
            .expect("size")
            .trim_matches(['\0', ' ']);
        let size = usize::from_str_radix(size_text, 8).expect("octal size");
        at += 512;
        entries.insert(name.to_owned(), bytes[at..at + size].to_vec());
        at += size.div_ceil(512) * 512;
    }
    assert_eq!(
        entries.get("Regia.toml").expect("archived manifest"),
        manifest.as_bytes()
    );
    assert_eq!(
        entries.get("assets/readme.txt").expect("archived source"),
        b"original source"
    );
    assert_eq!(
        entries.get("assets/intro.cue.ron").expect("archived cue"),
        cue.as_bytes()
    );
    assert!(!entries.contains_key("target/generated.bin"));
    let upgraded_cue = std::fs::read_to_string(dir.join("assets/intro.cue.ron")).expect("upgraded cue");
    assert_eq!(
        regia_core::version::peek_ron_version(&upgraded_cue).expect("cue version"),
        regia::audio::CUE_VERSION
    );
    let migrated = std::fs::read_to_string(dir.join("Regia.toml")).expect("upgraded manifest");
    assert!(migrated.contains(&format!(
        "engine = \"{}\"",
        regia_core::engine_version::CURRENT.line()
    )));
    std::fs::remove_file(backup).expect("remove backup");
    std::fs::remove_dir_all(dir).expect("cleanup");
    if recent.exists() {
        std::fs::remove_dir_all(recent).expect("recent cleanup");
    }
}

#[test]
fn project_upgrade_cancel_opt_out_and_newer_engine_refusal() {
    let dir = regia_test_utils::unique_temp_dir("upgrade-choices");
    std::fs::create_dir_all(&dir).expect("project");
    let old = "[project]\nname = \"Choices\"\nengine = \"0.6\"\n";
    std::fs::write(dir.join("Regia.toml"), old).expect("manifest");
    let recent = regia_test_utils::unique_temp_dir("upgrade-choices-recent");
    regia_editor::project::set_recent_file_for_tests(recent.join("recent.ron"));
    let mut agent = Agent::new(&dir);
    assert_eq!(
        agent.call("editor.open_project", json!({"path": dir}))["backup"],
        true
    );
    assert_eq!(
        agent.call("editor.open_project", json!({"path": dir, "cancel": true}))["cancelled"],
        true
    );
    assert!(regia_editor::project_upgrade::prompt(agent.app.world()).is_none());
    assert_eq!(
        std::fs::read_to_string(dir.join("Regia.toml")).expect("not changed"),
        old
    );
    assert_eq!(
        agent.call("editor.open_project", json!({"path": dir}))["backup"],
        true
    );
    let opened = agent.call(
        "editor.open_project",
        json!({"path": dir, "upgrade": true, "backup": false}),
    );
    assert!(opened["backup_archive"].is_null());
    let newer = "[project]\nname = \"Newer\"\nengine = \"99.0\"\n";
    std::fs::write(dir.join("Regia.toml"), newer).expect("newer manifest");
    let err = agent
        .try_call("editor.open_project", json!({"path": dir, "upgrade": true}))
        .expect_err("no downgrade");
    assert_eq!(code(&err), "engine_too_old");
    assert_eq!(
        std::fs::read_to_string(dir.join("Regia.toml")).expect("not downgraded"),
        newer
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
    if recent.exists() {
        std::fs::remove_dir_all(recent).expect("recent cleanup");
    }
}

#[test]
fn project_upgrade_dialog_escape_keeps_sources_and_idle_uses_cached_plan() {
    let dir = regia_test_utils::unique_temp_dir("upgrade-keyboard");
    let moved = regia_test_utils::unique_temp_dir("upgrade-keyboard-moved");
    std::fs::create_dir_all(&dir).expect("project");
    let manifest = "[project]\nname = \"Keyboard\"\nengine = \"0.6\"\n";
    std::fs::write(dir.join("Regia.toml"), manifest).expect("manifest");
    let mut agent = Agent::new(&dir);
    assert_eq!(
        agent.call("editor.open_project", json!({"path": dir}))["upgrade_required"],
        true
    );
    // An idle modal continues to draw its cached plan even when the source folder moved.
    std::fs::remove_dir(&moved).expect("vacate unique destination");
    std::fs::rename(&dir, &moved).expect("move source away");
    let ctx = egui::Context::default();
    for _ in 0..3 {
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(regia_editor::project_upgrade::window(ui.ctx(), agent.app.world_mut()).is_none());
        });
        output.textures_delta.clear();
    }
    assert_eq!(
        regia_editor::project_upgrade::prompt(agent.app.world()).expect("pending")["backup"],
        true
    );
    let mut output = ctx.run_ui(
        egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: Some(egui::Key::Escape),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| {
            assert!(regia_editor::project_upgrade::window(ui.ctx(), agent.app.world_mut()).is_none());
        },
    );
    output.textures_delta.clear();
    assert!(regia_editor::project_upgrade::prompt(agent.app.world()).is_none());
    assert_eq!(
        std::fs::read_to_string(moved.join("Regia.toml")).expect("unchanged"),
        manifest
    );
    std::fs::remove_dir_all(moved).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn project_upgrade_archive_failure_prevents_manifest_changes() {
    let dir = regia_test_utils::unique_temp_dir("upgrade-archive-failure");
    std::fs::create_dir_all(dir.join("assets")).expect("project");
    let manifest = "[project]\nname = \"ArchiveFailure\"\nengine = \"0.6\"\n";
    std::fs::write(dir.join("Regia.toml"), manifest).expect("manifest");
    // This is a real Unix file name, rejected by the packager's portable archive path rule.
    std::fs::write(dir.join("assets/bad\\name.txt"), b"source").expect("nonportable source name");
    let mut agent = Agent::new(&dir);
    let err = agent
        .try_call("editor.open_project", json!({"path": dir, "upgrade": true}))
        .expect_err("archive refuses path");
    assert_eq!(code(&err), "backup_failed");
    assert_eq!(
        std::fs::read_to_string(dir.join("Regia.toml")).expect("unchanged"),
        manifest
    );
    assert!(!dir.join("Regia.toml.bak").exists(), "migrators never started");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn project_upgrade_prompt_renders_after_agent_request() {
    let dir = regia_test_utils::unique_temp_dir("upgrade-prompt-capture");
    std::fs::write(
        dir.join("Regia.toml"),
        "[project]\nname = \"Capture\"\nengine = \"0.6\"\n",
    )
    .expect("manifest");
    let mut agent = Agent::new(&dir);
    let prompt = agent.call("editor.open_project", json!({"path": dir}));
    assert_eq!(prompt["upgrade_required"], true);
    assert_eq!(prompt["backup"], true);
    let device = regia_test_utils::serial_gpu::serial_device().expect("headless device");
    // Fixed virtual frames advance past the modal's opening fade without sleeping.
    let image = regia_editor::anim::capture::render_ui_offscreen(&device, [960, 640], 16, |ui| {
        assert!(regia_editor::project_upgrade::window(ui.ctx(), agent.app.world_mut()).is_none());
    })
    .expect("capture the offered upgrade");
    assert_eq!(image.size, [960, 640]);
    assert!(
        image.pixels.iter().any(|pixel| *pixel != image.pixels[0]),
        "the rendered dialog is not blank"
    );
    if let Some(path) = std::env::var_os("REGIA_PARITY_13_CAPTURE") {
        let bytes = regia_editor::ui_capture::png_bytes(&image).expect("encode screenshot");
        regia_test_utils::write_atomic(std::path::Path::new(&path), &bytes).expect("publish screenshot");
    }
    agent.call("editor.open_project", json!({"path": dir, "cancel": true}));
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn project_upgrade_startup_cancel_returns_to_browser() {
    let dir = regia_test_utils::unique_temp_dir("upgrade-startup-cancel");
    let manifest = "[project]\nname = \"Startup\"\nengine = \"0.6\"\n";
    std::fs::write(dir.join("Regia.toml"), manifest).expect("manifest");
    let mut agent = Agent::new(&dir);
    let error = regia_editor::project_upgrade::open_initial_project(agent.app.world_mut(), &dir)
        .expect_err("confirmation");
    assert!(error.starts_with("upgrade_required:"));
    assert!(
        agent
            .app
            .world()
            .resource::<regia_editor::agent_ext::EditorProject>()
            .root
            .is_none(),
        "the startup root is provisional until confirmation"
    );
    agent.call("editor.open_project", json!({"path": dir, "cancel": true}));
    assert!(
        agent
            .app
            .world()
            .resource::<regia_editor::agent_ext::EditorProject>()
            .root
            .is_none()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("Regia.toml")).expect("unchanged"),
        manifest
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn project_upgrade_startup_refusal_does_not_adopt_the_provisional_root() {
    for newer_content in [false, true] {
        let dir = regia_test_utils::unique_temp_dir("upgrade-startup-refusal");
        let manifest = if newer_content {
            "[project]\nname = \"Newer content\"\nengine = \"0.6\"\n"
        } else {
            "[project]\nname = \"Newer engine\"\nengine = \"99.0\"\n"
        };
        std::fs::write(dir.join("Regia.toml"), manifest).expect("manifest");
        if newer_content {
            std::fs::create_dir(dir.join("assets")).expect("assets");
            std::fs::write(
                dir.join("assets/newer.cue.ron"),
                "(version: 9999, name: \"future\", sounds: [])",
            )
            .expect("newer content");
        }
        let mut agent = Agent::new(&dir);
        let error = regia_editor::project_upgrade::open_initial_project(agent.app.world_mut(), &dir)
            .expect_err("startup refused");
        assert!(error.starts_with(if newer_content {
            "format_newer:"
        } else {
            "engine_too_old:"
        }));
        assert!(
            agent
                .app
                .world()
                .resource::<regia_editor::agent_ext::EditorProject>()
                .root
                .is_none(),
            "a refused startup project must not become the adopted root"
        );
        assert!(regia_editor::project_upgrade::prompt(agent.app.world()).is_none());
        assert_eq!(
            std::fs::read_to_string(dir.join("Regia.toml")).expect("unchanged"),
            manifest
        );
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}

#[test]
fn project_upgrade_migration_failure_retains_published_archive() {
    let dir = regia_test_utils::unique_temp_dir("upgrade-failed-migration");
    let project = dir.join("project");
    std::fs::create_dir_all(project.join("assets")).expect("project");
    let manifest = "[project]\nname = \"Failure\"\nengine = \"0.6\"\n";
    // Cue migration only stamps the version, preserving its opaque payload. A layout
    // migration also requires a root, so this valid RON document genuinely fails that step.
    let layout = "(format_version: 1)";
    std::fs::write(project.join("Regia.toml"), manifest).expect("manifest");
    std::fs::write(project.join("assets/broken.editor_layout.ron"), layout).expect("invalid old layout");
    let mut agent = Agent::new(&project);
    let prompt = agent.call("editor.open_project", json!({"path": project}));
    assert_eq!(prompt["backup"], true);
    assert_eq!(
        prompt["files"], 1,
        "the invalid old layout is planned for migration"
    );
    let error = agent
        .try_call("editor.open_project", json!({"path": project, "upgrade": true}))
        .expect_err("layout migration fails");
    assert_eq!(code(&error), "project_upgrade_failed");
    let archives: Vec<_> = std::fs::read_dir(&dir)
        .expect("project parent")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "tar"))
        .collect();
    assert_eq!(archives.len(), 1, "completed archive survives migration failure");
    assert!(
        error.message.contains(
            archives[0]
                .canonicalize()
                .expect("canonical archive")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        std::fs::read_to_string(project.join("Regia.toml")).expect("manifest preserved"),
        manifest
    );
    assert_eq!(
        std::fs::read_to_string(project.join("assets/broken.editor_layout.ron")).expect("layout preserved"),
        layout
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn project_upgrade_newer_content_is_refused_before_backup() {
    let dir = regia_test_utils::unique_temp_dir("upgrade-newer-content");
    let project = dir.join("project");
    std::fs::create_dir_all(project.join("assets")).expect("project");
    let manifest = "[project]\nname = \"Newer content\"\nengine = \"0.6\"\n";
    std::fs::write(project.join("Regia.toml"), manifest).expect("manifest");
    std::fs::write(
        project.join("assets/newer.cue.ron"),
        "(version: 9999, name: \"future\", sounds: [])",
    )
    .expect("newer content");
    let mut agent = Agent::new(&project);
    for params in [
        json!({"path": project}),
        json!({"path": project, "upgrade": true}),
    ] {
        let error = agent
            .try_call("editor.open_project", params)
            .expect_err("no downgrade");
        assert_eq!(code(&error), "format_newer");
    }
    assert_eq!(
        std::fs::read_dir(&dir).expect("parent").count(),
        1,
        "no archive or staging directory"
    );
    assert_eq!(
        std::fs::read_to_string(project.join("Regia.toml")).expect("unchanged manifest"),
        manifest
    );
    assert!(regia_editor::project_upgrade::prompt(agent.app.world()).is_none());
    std::fs::remove_dir_all(dir).expect("cleanup");
}

/// Every entry under `dir`: a folder, or a file with its bytes.
fn project_tree(dir: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>> {
    let mut found = std::collections::BTreeMap::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("folder") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                found.insert(path.clone(), None);
                folders.push(path);
            } else {
                let bytes = std::fs::read(&path).expect("file");
                found.insert(path, Some(bytes));
            }
        }
    }
    found
}

/// The agent's own project is another folder, so only the open requests can touch `project`.
fn agent_beside(top: &std::path::Path) -> Agent {
    let home = top.join("agent-home");
    std::fs::create_dir_all(&home).expect("agent home");
    Agent::new(&home)
}

#[test]
fn project_upgrade_refusal_and_cancel_leave_the_folder_as_it_was() {
    let top = regia_test_utils::unique_temp_dir("upgrade-untouched");
    let mut agent = agent_beside(&top);
    for (name, engine, cue, refusal) in [
        ("newer-engine", "99.0", 1, Some("engine_too_old")),
        ("newer-content", "0.6", 9999, Some("format_newer")),
        ("cancelled", "0.6", 1, None),
    ] {
        let project = top.join(name);
        std::fs::create_dir_all(project.join("assets")).expect("project");
        std::fs::write(
            project.join("Regia.toml"),
            format!("[project]\nname = \"Untouched\"\nengine = \"{engine}\"\n"),
        )
        .expect("manifest");
        std::fs::write(
            project.join("assets/intro.cue.ron"),
            format!("(version: {cue}, name: \"intro\", sounds: [])"),
        )
        .expect("cue");
        let before = project_tree(&project);
        match (
            agent.try_call("editor.open_project", json!({"path": project})),
            refusal,
        ) {
            (Err(err), Some(refusal)) => {
                assert_eq!(code(&err), refusal, "{name}");
                assert!(before == project_tree(&project), "{name}: the open wrote");
                agent
                    .try_call("editor.open_project", json!({"path": project, "upgrade": true}))
                    .expect_err("a confirmed upgrade is refused too");
            }
            (Ok(prompt), None) => {
                assert_eq!(prompt["upgrade_required"], true, "{name}");
                assert_eq!(prompt["project_files"], json!(["Regia.toml"]), "{name}");
                agent.call("editor.open_project", json!({"path": project, "cancel": true}));
            }
            (other, _) => panic!("{name}: {other:?}"),
        }
        assert!(before == project_tree(&project), "{name}: the folder changed");
    }
    std::fs::remove_dir_all(top).expect("cleanup");
}

#[test]
fn project_upgrade_moves_the_state_folder_of_the_old_name() {
    let top = regia_test_utils::unique_temp_dir("upgrade-old-name");
    let recent = regia_test_utils::unique_temp_dir("upgrade-old-name-recent");
    regia_editor::project::set_recent_file_for_tests(recent.join("recent.ron"));
    let project = top.join("project");
    std::fs::create_dir_all(project.join(".ferrite")).expect("project");
    std::fs::write(
        project.join("Ferrite.toml"),
        "[project]\nname = \"Old name\"\nengine = \"0.6\"\n",
    )
    .expect("manifest");
    std::fs::write(project.join(".ferrite/notes.txt"), "kept").expect("state");
    let mut agent = agent_beside(&top);
    let prompt = agent.call("editor.open_project", json!({"path": project}));
    assert_eq!(
        prompt["project_files"],
        json!([".ferrite -> .regia", "Ferrite.toml -> Regia.toml", "Regia.toml"])
    );
    let opened = agent.call("editor.open_project", json!({"path": project, "upgrade": true}));
    assert!(opened["backup_archive"].is_string(), "{opened}");
    assert!(
        opened["release_notes"]
            .as_array()
            .is_some_and(|notes| !notes.is_empty()),
        "{opened}"
    );
    assert!(!project.join(".ferrite").exists(), "the old folder is gone");
    assert_eq!(
        std::fs::read_to_string(project.join(".regia/notes.txt")).expect("moved state"),
        "kept"
    );
    assert!(project.join("Regia.toml").is_file());
    drop(agent);
    std::fs::remove_dir_all(top).expect("cleanup");
    if recent.exists() {
        std::fs::remove_dir_all(recent).expect("recent cleanup");
    }
}

/// Engine dependencies this program cannot move refuse the upgrade with the command to run. The
/// moved ones are covered where the release tag can be chosen (`regia_project_upgrade`).
#[test]
fn project_upgrade_with_a_branch_pin_is_refused_with_the_command() {
    let top = regia_test_utils::unique_temp_dir("upgrade-branch-pin");
    let project = top.join("project");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(
        project.join("Regia.toml"),
        "[project]\nname = \"Branch\"\nengine = \"0.8\"\n",
    )
    .expect("manifest");
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"branch\"\n\n[dependencies]\n\
         regia = { git = \"https://github.com/Regia-Engine/Regia-Engine\", branch = \"main\" }\n",
    )
    .expect("cargo manifest");
    let mut agent = agent_beside(&top);
    let before = project_tree(&project);
    for params in [
        json!({"path": project}),
        json!({"path": project, "upgrade": true}),
    ] {
        let err = agent
            .try_call("editor.open_project", params)
            .expect_err("the lines cannot move");
        assert_eq!(code(&err), "engine_pin_unmovable");
        assert!(
            err.message.contains("regia upgrade-project --project"),
            "{}",
            err.message
        );
        assert!(before == project_tree(&project), "the folder changed");
    }
    assert!(regia_editor::project_upgrade::prompt(agent.app.world()).is_none());
    std::fs::remove_dir_all(top).expect("cleanup");
}
