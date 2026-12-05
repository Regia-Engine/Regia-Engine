// SPDX-License-Identifier: MPL-2.0
//! Chunk size budgets in the editor (CT-27, ADR-8699), headless: `editor.content_chunks_set_budget`
//! writes `[content.budgets]` through the agent dispatcher, the Content Chunks budget is the CLI's
//! resolver over the same `Regia.toml`, an agent verifies it with `play.wait_until` and
//! `play.expect`, the write is one undo entry back to the exact bytes, and a read-only profile is
//! refused.
//!
//! The fixture is a cooked registry with sizes (no paks), so the budget measures `cooked` bytes.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use regia_agent::{AgentConfig, AgentPermissions, AgentPlugin, AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use regia_asset::AssetId;
use regia_asset::registry::{AssetRegistry, RegistryEntry, cache_registry_path};
use regia_asset_pipeline::chunk_budgets::{BudgetOverrides, BudgetPolicy};
use regia_core::id::Guid;
use regia_editor::command::UndoStack;
use serde_json::{Value, json};

const MANIFEST: &str = "# Hand-written; undo must give these bytes back.\n\
[project]\n\
name = \"budgets\"\n\
id = \"com.example.budgets\"\n\
version = \"1.0.0\"\n\
\n\
[cook.chunks.arena]\n\
include = [\"levels/arena/**\"]\n\
delivery = \"on_demand\"\n\
\n\
[content.budgets]\n\
measure = \"cooked\"\n\
max_size = \"1MiB\"\n";

fn id(n: u128) -> AssetId {
    AssetId(Guid::from_u128(n))
}

/// A project with a cooked registry (arena: 4,100 cooked bytes; base: 50) and [`MANIFEST`].
fn project(tag: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(&format!("chunk-budgets-{tag}"));
    let platform = regia_asset_pipeline::host_platform().to_string();
    let cache = regia_asset::cooked_cache_dir(&root, &platform);
    std::fs::create_dir_all(&cache).unwrap();
    let rec = |n, path: &str, deps: &[u128], size| RegistryEntry {
        id: id(n),
        path: format!("assets/{path}"),
        type_path: "regia_asset::CpuMesh".into(),
        dependencies: deps.iter().map(|d| id(*d)).collect(),
        tags: Default::default(),
        size,
    };
    AssetRegistry::from_entries([
        rec(1, "levels/arena/main.level.ron", &[2], 100),
        rec(2, "arena/rock.mesh", &[], 4_000),
        rec(3, "ui/hud.png", &[], 50),
    ])
    .write_to(&cache_registry_path(&cache))
    .unwrap();
    write_atomic(&root.join("Regia.toml"), MANIFEST);
    root
}

fn write_atomic(path: &Path, text: &str) {
    let tmp = path.with_extension("fixture-tmp");
    std::fs::write(&tmp, text).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

fn manifest(root: &Path) -> String {
    std::fs::read_to_string(root.join("Regia.toml")).unwrap()
}

/// An edit world with the editor's agent methods, the undo stack and the project.
fn edit_app(root: &Path, read_only: bool) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    app.add_plugins(AgentPlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<regia_editor::selection::Selection>()
        .init_resource::<regia_editor::viewport::EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>();
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
    app.finish_plugins();
    app.update();
    app.world_mut().insert_resource(AgentPermissions {
        config: AgentConfig {
            read_only,
            rate_limit_per_second: u32::MAX,
            heavy_rate_limit_per_second: u32::MAX,
            ..Default::default()
        },
        source: None,
    });
    app
}

/// Calls a method through the agent dispatcher (permissions apply); the error code on failure.
fn call(app: &mut App, method: &str, params: Value) -> Result<Value, String> {
    match call_local(app.world_mut(), method, params, None) {
        LocalReply::Done(result) => result.map_err(|e| {
            e.data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                .map_or_else(|| e.message.clone(), str::to_owned)
        }),
        LocalReply::Pending(_) => panic!("{method} answers in the call"),
    }
}

fn row(budget: &Value, chunk: &str) -> Value {
    budget["chunks"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == chunk).cloned())
        .unwrap_or_default()
}

#[test]
fn the_panel_budget_is_the_cli_resolver_over_the_same_manifest() {
    let root = project("parity");
    let host = regia_asset_pipeline::host_platform().to_string();
    let mut app = edit_app(&root, false);
    call(
        &mut app,
        "editor.content_chunks_set_budget",
        json!({ "chunk": "arena", "max_size": "8KiB" }),
    )
    .unwrap();
    call(
        &mut app,
        "editor.content_chunks_set_budget",
        json!({ "target": host, "max_size": 40, "max_total": "4150" }),
    )
    .unwrap();
    let state = call(&mut app, "editor.content_chunks_state", json!({})).unwrap();
    let budget = &state["budget"];
    let policy = BudgetPolicy::from_manifest_toml(&manifest(&root)).unwrap();
    let names = ["base".to_owned(), "arena".to_owned()];
    let resolved = policy.resolve(&host, &names, &BudgetOverrides::default());
    for chunk in &names {
        let limit = resolved.chunks[chunk];
        assert_eq!(
            row(budget, chunk)["limit"],
            json!({ "bytes": limit.bytes, "source": limit.source.label() }),
            "{chunk}"
        );
    }
    assert_eq!(row(budget, "arena")["limit"]["source"], "chunk");
    // base: 50 cooked bytes over the target's 40; the total 4,150 is exactly its limit.
    assert_eq!(row(budget, "base")["code"], "content_size_budget");
    assert_eq!(budget["total"]["bytes"], 4150);
    assert_eq!(budget["total"]["over"], false);
    assert_eq!(budget["measure"], "cooked");
    assert!(
        budget["measure_description"]
            .as_str()
            .unwrap()
            .contains("not a resident-memory or VRAM estimate")
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The agent workflow: set a budget, publish the panel's budget, wait on it with
/// `play.wait_until` and check it with `play.expect` (fixed frames, no sleeps).
#[test]
fn agents_verify_a_budget_with_wait_until_and_expect() {
    let root = project("agent-flow");
    let host = regia_asset_pipeline::host_platform().to_string();
    let mut app = edit_app(&root, false);
    let out = call(
        &mut app,
        "editor.content_chunks_set_budget",
        json!({ "target": host, "chunk": "arena", "max_size": 4099 }),
    )
    .unwrap();
    assert_eq!(out["saved"], true);
    let frame = app.world().resource::<Time>().frame_count();
    app.world_mut()
        .resource_mut::<regia_agent::AgentEventLog>()
        .push_host(frame, "content_budget", out["budget"].clone());
    let condition = json!({"all": [
        {"events_contain": {"kind": "content_budget", "contains": "target_chunk"}},
        {"events_contain": {"kind": "content_budget", "contains": "content_size_budget"}},
    ]});
    let pending = call_local(
        app.world_mut(),
        "play.wait_until",
        json!({"condition": condition, "timeout_ms": 10_000}),
        None,
    );
    for _ in 0..2 {
        app.update();
    }
    let response = match pending {
        LocalReply::Pending(receiver) => receiver.try_recv().expect("wait reply after fixed updates"),
        LocalReply::Done(other) => panic!("wait should defer: {other:?}"),
    };
    assert!(response.error.is_none(), "{response:?}");
    assert_eq!(
        response.result.as_ref().unwrap_or(&Value::Null)["satisfied"],
        true
    );
    match call_local(
        app.world_mut(),
        "play.expect",
        json!({"assertions": [{"name": "arena over its target + chunk budget", "condition": condition}]}),
        None,
    ) {
        LocalReply::Done(Ok(value)) => assert_eq!(value["pass"], true, "{value}"),
        LocalReply::Done(Err(e)) => panic!("expect: {e:?}"),
        LocalReply::Pending(_) => panic!("expect answers in the call"),
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_budget_write_is_one_undo_entry_to_the_exact_bytes() {
    let root = project("undo");
    let before = manifest(&root);
    let mut app = edit_app(&root, false);
    call(
        &mut app,
        "editor.content_chunks_set_budget",
        json!({ "chunk": "arena", "max_size": "8KiB" }),
    )
    .unwrap();
    let after = manifest(&root);
    assert!(after.contains("arena = \"8KiB\""), "{after}");
    let history = app.world().resource::<UndoStack>().history();
    assert_eq!(history.last().unwrap().documents, ["Regia.toml"]);
    assert!(regia_editor::command::undo_world(app.world_mut()));
    assert_eq!(manifest(&root), before, "undo gives back the exact bytes");
    let state = call(&mut app, "editor.content_chunks_state", json!({})).unwrap();
    assert_eq!(
        row(&state["budget"], "arena")["limit"]["source"],
        "project",
        "the panel recomputes after the undo"
    );
    // Removing the last key of a table removes the table.
    assert!(regia_editor::command::redo_world(app.world_mut()));
    call(
        &mut app,
        "editor.content_chunks_set_budget",
        json!({ "chunk": "arena", "max_size": null }),
    )
    .unwrap();
    let text = manifest(&root);
    assert!(
        !text.contains("8KiB") && !text.contains("budgets.chunks"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_read_only_profile_refuses_budget_writes() {
    let root = project("read-only");
    let before = manifest(&root);
    let mut app = edit_app(&root, true);
    assert_eq!(
        call(
            &mut app,
            "editor.content_chunks_set_budget",
            json!({ "max_size": "1KiB" })
        )
        .unwrap_err(),
        "F0012"
    );
    assert_eq!(manifest(&root), before, "nothing written");
    // Reading the budget still works.
    let state = call(&mut app, "editor.content_chunks_state", json!({})).unwrap();
    assert_eq!(state["budget"]["ok"], true);
    let _ = std::fs::remove_dir_all(&root);
}
