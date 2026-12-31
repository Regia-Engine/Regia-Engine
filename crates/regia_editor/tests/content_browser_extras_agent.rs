// SPDX-License-Identifier: MPL-2.0
//! End-to-end agent protocol acceptance tests for the Content Browser's Copy menu forms
//! (`editor.asset_copy`, `editor.asset_reference_resolve`), external opening
//! (`editor.open_external`), and nested colored collections (`editor.collection_edit` plus
//! v1-to-v2 migration, undo, and headless editor process dogfood; ADR-14936).
//!
//! Every call uses protocol strings through the registered `AgentExtension` or through
//! `regia-editor --headless --no-gpu` over JSON-RPC, so this test also compiles against a base
//! without the feature (where it fails).

use std::io::{BufRead, BufReader};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use regia_agent::client::{Client, ClientError};
use regia_agent::extension::AgentExtension;
use regia_agent::protocol::RpcError;
use regia_app::prelude::*;
use regia_asset::{AssetId, MetaSidecar, meta_path_for};
use regia_editor::agent_ext::EditorProject;
use regia_editor::editor_prefs::{EditorPreferences, PrefValue};
use regia_test_utils::process::{Running, wait_within};
use regia_test_utils::{unique_temp_dir, write_atomic};
use serde_json::{Value, json};

const HANG_BOUND: Duration = Duration::from_secs(600);

fn make_project(tag: &str) -> (PathBuf, String, String, String) {
    let root = unique_temp_dir(tag);
    std::fs::create_dir_all(root.join(".regia")).expect("regia dir");
    std::fs::create_dir_all(root.join("config")).expect("config dir");
    write_atomic(
        &root.join("Regia.toml"),
        b"[project]\nname = \"ContentExtras\"\nid = \"com.example.contentextras\"\n[agent]\nseat = \"drive\"\n",
    )
    .expect("manifest");
    write_atomic(
        &root.join(".regia/agent.toml"),
        b"permissions = [\"read\", \"edit_scene\", \"assets\", \"tools\", \"play\", \"build\"]\n",
    )
    .expect("agent.toml");
    for rel in [
        "assets/props/crate.glb",
        "assets/props/rock.glb",
        "assets/tex/moss.png",
        "assets/tex/bark.png",
    ] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("asset dirs");
        write_atomic(&path, b"placeholder").expect("asset file");
    }
    let crate_id = AssetId::new_random();
    let rock_id = AssetId::new_random();
    let moss_id = AssetId::new_random();
    for (rel, importer, id) in [
        ("assets/props/crate.glb", "gltf", crate_id),
        ("assets/props/rock.glb", "gltf", rock_id),
        ("assets/tex/moss.png", "png", moss_id),
    ] {
        let meta = MetaSidecar::new(importer, id);
        write_atomic(
            &meta_path_for(&root.join(rel)),
            meta.to_ron_string().expect("meta ron").as_bytes(),
        )
        .expect("meta file");
    }
    (
        root.canonicalize().expect("canonical"),
        crate_id.to_string(),
        rock_id.to_string(),
        moss_id.to_string(),
    )
}

fn world_in(root: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    world.insert_resource(EditorProject {
        root: Some(root.to_path_buf()),
    });
    regia_editor::agent_ext::install(&mut world);
    world
}

fn rpc_code(err: &RpcError) -> String {
    for key in ["reason", "collection_error", "code"] {
        if let Some(found) = err.data.as_ref().and_then(|d| d.get(key)).and_then(Value::as_str)
            && !found.is_empty()
        {
            return found.to_owned();
        }
    }
    err.message.clone()
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let Some((_, handler)) = extension.method(method) else {
        return Err(format!("{method} is not registered"));
    };
    handler(world, &params).map_err(|err| rpc_code(&err))
}

#[test]
fn asset_copy_forms_and_reference_resolve_over_agent_protocol() {
    let (root, crate_id, rock_id, moss_id) = make_project("edui054_copy_agent");
    let mut world = world_in(&root);

    // Unsorted 3-asset selection copies three lines in sorted path order.
    let copied = call(
        &mut world,
        "editor.asset_copy",
        json!({
            "paths": [
                "assets/tex/moss.png",
                "assets/props/rock.glb",
                "assets/props/crate.glb"
            ],
            "form": "project_path"
        }),
    )
    .expect("project_path copy");
    assert_eq!(copied["lines"], json!(3));
    assert_eq!(
        copied["text"],
        json!("assets/props/crate.glb\nassets/props/rock.glb\nassets/tex/moss.png")
    );

    let disk = call(
        &mut world,
        "editor.asset_copy",
        json!({ "paths": ["assets/tex/moss.png"], "form": "disk_path" }),
    )
    .expect("disk_path copy");
    let disk_text = disk["text"].as_str().expect("disk string");
    assert!(Path::new(disk_text).is_absolute(), "{disk_text}");
    assert!(
        disk_text.ends_with(&format!("tex{MAIN_SEPARATOR}moss.png")),
        "{disk_text}"
    );

    let ids = call(
        &mut world,
        "editor.asset_copy",
        json!({
            "paths": [
                "assets/tex/moss.png",
                "assets/props/crate.glb",
                "assets/props/rock.glb"
            ],
            "form": "id"
        }),
    )
    .expect("id copy");
    assert_eq!(ids["text"], json!(format!("{crate_id}\n{rock_id}\n{moss_id}")));

    let reference = call(
        &mut world,
        "editor.asset_copy",
        json!({ "paths": ["assets/tex/moss.png"], "form": "reference" }),
    )
    .expect("reference copy");
    let ref_text = reference["text"].as_str().expect("ref text").to_owned();
    assert_eq!(ref_text, format!("asset:{moss_id}"));

    // Folders offer project_path and disk_path only.
    assert_eq!(
        call(
            &mut world,
            "editor.asset_copy",
            json!({ "paths": ["assets/tex"], "form": "project_path" })
        )
        .expect("folder path")["text"],
        json!("assets/tex")
    );
    assert_eq!(
        call(
            &mut world,
            "editor.asset_copy",
            json!({ "paths": ["assets/tex"], "form": "reference" })
        ),
        Err("asset_copy_folder".to_owned())
    );
    assert_eq!(
        call(
            &mut world,
            "editor.asset_copy",
            json!({ "paths": ["assets/tex/bark.png"], "form": "id" })
        ),
        Err("asset_copy_no_id".to_owned())
    );

    // Reference resolves by id and refuses a mismatched kind.
    let resolved = call(
        &mut world,
        "editor.asset_reference_resolve",
        json!({ "text": ref_text, "filter": "texture" }),
    )
    .expect("resolve texture");
    assert_eq!(resolved["path"], json!("assets/tex/moss.png"));
    assert_eq!(resolved["by_id"], json!(true));
    assert_eq!(
        call(
            &mut world,
            "editor.asset_reference_resolve",
            json!({ "text": ref_text, "filter": "mesh" })
        ),
        Err("asset_reference_wrong_kind".to_owned())
    );

    // Moving the asset and its sidecar keeps the copied reference resolving by id.
    let from = root.join("assets/tex/moss.png");
    let to = root.join("assets/moved/lichen.png");
    std::fs::create_dir_all(to.parent().expect("parent")).expect("moved dir");
    std::fs::rename(meta_path_for(&from), meta_path_for(&to)).expect("move meta");
    std::fs::rename(&from, &to).expect("move asset");
    let after_move = call(
        &mut world,
        "editor.asset_reference_resolve",
        json!({ "text": ref_text, "filter": "texture" }),
    )
    .expect("resolve after move");
    assert_eq!(after_move["path"], json!("assets/moved/lichen.png"));
    assert_eq!(after_move["by_id"], json!(true));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_external_uses_preferences_and_refuses_bad_paths_over_agent_protocol() {
    let (root, _, _, _) = make_project("edui054_open_agent");
    let mut world = world_in(&root);

    let mut prefs = EditorPreferences::default();
    prefs
        .set(
            "content.terminal_command",
            &PrefValue::Text("foot -D {dir}".into()),
        )
        .expect("terminal pref");
    prefs
        .set(
            "content.external_programs",
            &PrefValue::Text("png=krita --new {file}".into()),
        )
        .expect("programs pref");
    world.insert_resource(prefs);

    let term = call(
        &mut world,
        "editor.open_external",
        json!({ "path": "assets/tex", "how": "terminal", "dry_run": true }),
    )
    .expect("terminal dry run");
    assert_eq!(term["how"], json!("terminal"));
    assert_eq!(term["launched"], json!(false));
    assert_eq!(term["command"][0], json!("foot"));
    assert!(
        term["command_line"]
            .as_str()
            .expect("command line")
            .contains("tex")
    );

    let prog = call(
        &mut world,
        "editor.open_external",
        json!({ "path": "assets/tex/moss.png", "how": "program", "dry_run": true }),
    )
    .expect("program dry run");
    assert_eq!(prog["how"], json!("program"));
    assert_eq!(prog["command"][0], json!("krita"));
    assert_eq!(prog["launched"], json!(false));

    let fm = call(
        &mut world,
        "editor.open_external",
        json!({ "path": "assets/tex/moss.png", "how": "file_manager", "dry_run": true }),
    )
    .expect("file_manager dry run");
    assert_eq!(fm["how"], json!("file_manager"));
    assert_eq!(fm["launched"], json!(false));

    assert_eq!(
        call(
            &mut world,
            "editor.open_external",
            json!({ "path": "../outside", "how": "terminal", "dry_run": true })
        ),
        Err("open_external_not_project".to_owned())
    );
    assert_eq!(
        call(
            &mut world,
            "editor.open_external",
            json!({ "path": "assets/missing.png", "how": "program", "dry_run": true })
        ),
        Err("open_external_missing".to_owned())
    );
    assert_eq!(
        call(
            &mut world,
            "editor.open_external",
            json!({ "path": "assets/tex", "how": "program", "dry_run": true })
        ),
        Err("open_external_not_file".to_owned())
    );

    // Both preferences are owner-only through the agent protocol.
    for key in ["content.terminal_command", "content.external_programs"] {
        let denied = call(&mut world, "editor.prefs_set", json!({ "values": { key: "sh" } }))
            .expect_err("owner-only pref");
        assert!(denied.contains("pref_owner_only"), "{key}: {denied}");
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn nested_colored_collections_and_v1_migration_over_agent_protocol() {
    let (root, _, _, _) = make_project("edui054_collections_agent");
    // Seed a legacy v1 shared collections file.
    write_atomic(
        &root.join("config/asset_collections.ron"),
        b"(format_version: 1, collections: [(name: \"Props\", assets: [\"assets/props/rock.glb\"])])\n",
    )
    .expect("v1 collections");

    let mut world = world_in(&root);

    let initial =
        call(&mut world, "editor.collection_list", json!({ "name": "Props" })).expect("list v1 Props");
    let props = &initial["collections"][0];
    assert_eq!(props["scope"], json!("shared"));
    assert_eq!(props["parent"], Value::Null);
    assert_eq!(props["color"], Value::Null);
    assert_eq!(props["include_children"], json!(true));

    // A child created without scope inherits its parent's scope ("shared").
    let child = call(
        &mut world,
        "editor.collection_create",
        json!({ "name": "Crates", "parent": "Props" }),
    )
    .expect("create child");
    assert_eq!(child["collections"][0]["scope"], json!("shared"));
    assert_eq!(child["collections"][0]["parent"], json!("Props"));

    call(
        &mut world,
        "editor.collection_add",
        json!({ "name": "Crates", "paths": ["assets/props/crate.glb"] }),
    )
    .expect("add crate");

    // Parent view includes child assets until include_children is toggled off.
    let with_kids =
        call(&mut world, "editor.collection_list", json!({ "name": "Props" })).expect("parent with kids");
    assert_eq!(with_kids["collections"][0]["count"], json!(2));

    let without_kids = call(
        &mut world,
        "editor.collection_edit",
        json!({ "name": "Props", "include_children": false }),
    )
    .expect("toggle off");
    assert_eq!(without_kids["collections"][0]["count"], json!(1));
    assert_eq!(without_kids["collections"][0]["include_children"], json!(false));

    let back_on = call(
        &mut world,
        "editor.collection_edit",
        json!({ "name": "Props", "include_children": true, "color": "signal" }),
    )
    .expect("toggle on and color");
    assert_eq!(back_on["collections"][0]["count"], json!(2));
    assert_eq!(back_on["collections"][0]["color"], json!("signal"));

    // Cycle and mixed-scope reparenting are refused.
    call(
        &mut world,
        "editor.collection_create",
        json!({ "name": "SmallCrates", "parent": "Crates" }),
    )
    .expect("grandchild");
    assert_eq!(
        call(
            &mut world,
            "editor.collection_edit",
            json!({ "name": "Props", "parent": "SmallCrates" })
        ),
        Err("collection_cycle".to_owned())
    );
    call(
        &mut world,
        "editor.collection_create",
        json!({ "name": "PersonalOnly", "scope": "personal" }),
    )
    .expect("personal");
    assert_eq!(
        call(
            &mut world,
            "editor.collection_edit",
            json!({ "name": "PersonalOnly", "parent": "Props" })
        ),
        Err("collection_mixed_scopes".to_owned())
    );

    // Deleting a middle parent moves its children up, and undo restores it.
    call(
        &mut world,
        "editor.collection_delete",
        json!({ "name": "Crates" }),
    )
    .expect("delete middle");
    let moved = call(
        &mut world,
        "editor.collection_list",
        json!({ "name": "SmallCrates" }),
    )
    .expect("grandchild after delete");
    assert_eq!(moved["collections"][0]["parent"], json!("Props"));

    call(&mut world, "editor.undo", json!({})).expect("undo delete");
    let restored = call(
        &mut world,
        "editor.collection_list",
        json!({ "name": "SmallCrates" }),
    )
    .expect("grandchild after undo");
    assert_eq!(restored["collections"][0]["parent"], json!("Crates"));

    // Shared file on disk was upgraded to format_version 2 and color persists on reload.
    let saved = std::fs::read_to_string(root.join("config/asset_collections.ron")).expect("saved");
    assert!(saved.contains("format_version: 2"), "{saved}");
    let mut fresh = world_in(&root);
    let reloaded =
        call(&mut fresh, "editor.collection_list", json!({ "name": "Props" })).expect("reloaded Props");
    assert_eq!(reloaded["collections"][0]["color"], json!("signal"));

    let _ = std::fs::remove_dir_all(&root);
}

struct HeadlessEditor {
    running: Running,
    lines: Receiver<String>,
}

impl HeadlessEditor {
    fn start(root: &Path) -> Self {
        let err = std::fs::File::create(root.join("editor.err")).expect("stderr log");
        let binary = std::env::var_os("REGIA_EDITOR_TEST_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_regia-editor").into());
        let mut child: Child = Command::new(binary)
            .args(["--headless", "--no-gpu"])
            .arg("--project")
            .arg(root)
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("config-home"))
            .env("XDG_DATA_HOME", root.join("data-home"))
            .env("APPDATA", root.join("appdata"))
            .env_remove("REGIA_AGENT_DIR")
            .env_remove("FERRITE_AGENT_DIR") // rename-keep
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(err))
            .spawn()
            .expect("spawn headless editor");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            running: Running(child),
            lines,
        }
    }

    fn wait_ready(&self, root: &Path) {
        loop {
            let line = self.lines.recv_timeout(HANG_BOUND).unwrap_or_else(|e| {
                let log = std::fs::read_to_string(root.join("editor.err")).unwrap_or_default();
                panic!("headless editor never printed ready ({e}); stderr:\n{log}");
            });
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && value["event"] == "ready"
            {
                return;
            }
        }
    }

    fn wait(&mut self) {
        let status = wait_within(&mut self.running.0, HANG_BOUND).expect("wait for editor");
        assert!(status.success(), "headless editor exited with {status}");
    }
}

fn client_call(client: &mut Client, method: &str, params: Value) -> Value {
    client
        .call(method, params)
        .unwrap_or_else(|e| panic!("{method}: {e}"))
}

#[test]
fn headless_editor_dogfood_copy_open_and_collections() {
    let (root, _, _, moss_id) = make_project("edui054_headless_dogfood");
    let mut editor = HeadlessEditor::start(&root);
    editor.wait_ready(&root);
    let mut client = Client::connect_project(&root).expect("connect to headless editor");
    client.set_read_timeout(Some(HANG_BOUND)).expect("timeout");

    // 1. Copy menu + reference resolve over JSON-RPC.
    let copied = client_call(
        &mut client,
        "editor.asset_copy",
        json!({ "paths": ["assets/tex/moss.png"], "form": "reference" }),
    );
    assert_eq!(copied["text"], json!(format!("asset:{moss_id}")));
    let resolved = client_call(
        &mut client,
        "editor.asset_reference_resolve",
        json!({ "text": format!("asset:{moss_id}"), "filter": "texture" }),
    );
    assert_eq!(resolved["path"], json!("assets/tex/moss.png"));
    assert_eq!(resolved["by_id"], json!(true));

    // 2. Open externally dry-run over JSON-RPC.
    let external = client_call(
        &mut client,
        "editor.open_external",
        json!({ "path": "assets/tex/moss.png", "how": "file_manager", "dry_run": true }),
    );
    assert_eq!(external["how"], json!("file_manager"));
    assert_eq!(external["launched"], json!(false));
    let outside = client.call(
        "editor.open_external",
        json!({ "path": "../secret", "how": "terminal", "dry_run": true }),
    );
    assert!(
        matches!(outside, Err(ClientError::Rpc(_))),
        "outside path refused: {outside:?}"
    );

    // 3. Nested colored collections + undo over JSON-RPC.
    client_call(
        &mut client,
        "editor.collection_create",
        json!({ "name": "Props", "scope": "shared" }),
    );
    client_call(
        &mut client,
        "editor.collection_create",
        json!({ "name": "Crates", "parent": "Props" }),
    );
    client_call(
        &mut client,
        "editor.collection_add",
        json!({ "name": "Crates", "paths": ["assets/props/crate.glb"] }),
    );
    let edited = client_call(
        &mut client,
        "editor.collection_edit",
        json!({ "name": "Props", "color": "warn", "include_children": true }),
    );
    assert_eq!(edited["collections"][0]["color"], json!("warn"));
    assert_eq!(edited["collections"][0]["count"], json!(1));

    let off = client_call(
        &mut client,
        "editor.collection_edit",
        json!({ "name": "Props", "include_children": false }),
    );
    assert_eq!(off["collections"][0]["count"], json!(0));

    client_call(&mut client, "editor.undo", json!({}));
    let after_undo = client_call(&mut client, "editor.collection_list", json!({ "name": "Props" }));
    assert_eq!(after_undo["collections"][0]["include_children"], json!(true));

    let _ = client.call("agent.shutdown", json!({}));
    drop(client);
    editor.wait();
    let _ = std::fs::remove_dir_all(&root);
}
