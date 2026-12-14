// SPDX-License-Identifier: MPL-2.0
//! The Content Browser's Unused and Recently opened filters and Delete unused (ADR-12785), through
//! the installed agent methods and the real panel: the Unused list is the orphan validator's
//! verdict, Delete unused asks first and is one undo step, and Recently opened lists the last
//! opened assets newest first.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_asset::AssetId;
use regia_asset::registry::{AssetRegistry, LoadedAssetRegistry, RegistryEntry, cache_registry_path};
use regia_ecs::prelude::*;
use regia_editor::content::{ContentBrowserState, content_browser_panel};
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is installed"));
    handler(world, &params)
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    regia_test_utils::write_atomic(path, bytes).expect("write");
}

fn entry(id: AssetId, path: &str, type_path: &str, dependencies: Vec<AssetId>) -> RegistryEntry {
    RegistryEntry {
        id,
        path: path.into(),
        type_path: type_path.into(),
        dependencies,
        tags: BTreeMap::new(),
        size: 1,
    }
}

/// A project with a scene root that references a rock mesh; an old mesh and a texture nothing
/// references; a cooked registry that records it.
fn project(name: &str) -> (PathBuf, World) {
    let root = regia_test_utils::unique_temp_dir(name);
    for rel in [
        "assets/maps/main.scene.ron",
        "assets/props/rock.glb",
        "assets/props/old.glb",
        "assets/tex/unused.png",
    ] {
        write(&root.join(rel), b"x");
    }
    write(
        &regia_asset::meta_path_for(&root.join("assets/props/old.glb")),
        b"(format_version: 1)",
    );
    let rock = AssetId::new_random();
    let registry = AssetRegistry::from_entries(vec![
        entry(
            AssetId::new_random(),
            "assets/maps/main.scene.ron",
            "regia_scene::Scene",
            vec![rock],
        ),
        entry(rock, "assets/props/rock.glb", "regia_render::Mesh", Vec::new()),
        entry(
            AssetId::new_random(),
            "assets/props/old.glb",
            "regia_render::Mesh",
            Vec::new(),
        ),
        entry(
            AssetId::new_random(),
            "assets/tex/unused.png",
            "regia_render::Texture",
            Vec::new(),
        ),
    ]);
    let cache = root.join(".regia/cache");
    std::fs::create_dir_all(&cache).expect("cache");
    registry.write_to(&cache_registry_path(&cache)).expect("registry");
    let loaded = LoadedAssetRegistry::load(&cache, None)
        .expect("the registry reads")
        .expect("a registry");

    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let mut world = std::mem::take(app.world_mut());
    let open = regia_editor::level_io::new_level(&mut world);
    world.insert_resource(open);
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    world.insert_resource(loaded);
    (root, world)
}

fn code_of(e: &regia_agent::protocol::RpcError) -> Option<String> {
    e.data
        .as_ref()
        .and_then(|d| d["code"].as_str())
        .map(str::to_owned)
}

/// The sorted `paths[].path` of a content index or filter reply.
fn paths_of(reply: &Value) -> Vec<String> {
    let mut listed: Vec<String> = reply["paths"]
        .as_array()
        .expect("paths")
        .iter()
        .map(|p| p["path"].as_str().unwrap_or_default().to_owned())
        .collect();
    listed.sort();
    listed
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("a list")
        .iter()
        .map(|v| v.as_str().expect("a string").to_owned())
        .collect()
}

/// Text drawn by one frame of the panel.
fn draw_once(world: &mut World, state: &mut ContentBrowserState, ctx: &egui::Context) -> String {
    fn walk(shape: &egui::Shape, out: &mut String) {
        match shape {
            egui::Shape::Text(text) => {
                out.push_str(text.galley.text());
                out.push('\n');
            }
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut open = world
        .remove_resource::<regia_editor::level_io::OpenLevel>()
        .expect("open level");
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 900.0),
        )),
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| content_browser_panel(ui, world, state, &mut open));
    });
    world.insert_resource(open);
    output.textures_delta.clear();
    let mut out = String::new();
    for clipped in &output.shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

/// Draws until the unused worker and the facts worker have delivered.
fn draw(world: &mut World, state: &mut ContentBrowserState, ctx: &egui::Context) -> String {
    let mut text = draw_once(world, state, ctx);
    for _ in 0..8 {
        let pending = world
            .get_resource::<regia_editor::content_unused::UnusedAssets>()
            .is_some_and(regia_editor::content_unused::UnusedAssets::pending)
            || world
                .get_resource::<regia_editor::content_index::ContentIndex>()
                .is_some_and(|index| index.facts_pending());
        if !pending {
            break;
        }
        // Block on the workers' own drains instead of sleeping.
        if world
            .get_resource::<regia_editor::content_unused::UnusedAssets>()
            .is_some_and(regia_editor::content_unused::UnusedAssets::pending)
        {
            regia_editor::content_unused::sync_unused(world, "is:unused", true);
        }
        if let Some(mut index) = world.get_resource_mut::<regia_editor::content_index::ContentIndex>() {
            index.finish_facts();
        }
        text = draw_once(world, state, ctx);
    }
    text
}

/// AST-06: the Unused filter lists exactly what the orphan validator (`orphaned_assets`) fails
/// over the same registry, through the agent and in the panel.
#[test]
fn unused_filter_matches_the_orphan_validator() {
    let (root, mut world) = project("content_unused_matches");
    let validated = call(
        &mut world,
        "editor.asset_validate",
        json!({ "source": "registry", "validators": ["orphaned_assets"] }),
    )
    .expect("validates");
    let mut orphans: Vec<String> = validated["results"]
        .as_array()
        .expect("rows")
        .iter()
        .filter(|row| row["validator"] == "orphaned_assets" && row["outcome"] == "fail")
        .map(|row| row["asset"].as_str().unwrap_or_default().to_owned())
        .collect();
    orphans.sort();
    assert_eq!(orphans, ["assets/props/old.glb", "assets/tex/unused.png"]);

    let out = call(&mut world, "editor.content_unused", json!({})).expect("unused");
    assert_eq!(strings(&out["paths"]), orphans, "{out}");
    assert_eq!(out["validator"], "orphaned_assets");
    let under = call(
        &mut world,
        "editor.content_unused",
        json!({ "folder": "assets/props" }),
    )
    .expect("unused in a folder");
    assert_eq!(strings(&under["paths"]), ["assets/props/old.glb"]);
    assert_eq!(
        under["runs"], out["runs"],
        "the same index generation reuses the answer"
    );

    // The same through the search word the panel's State chip adds.
    let filtered = call(
        &mut world,
        "editor.content_index",
        json!({ "search": "is:unused" }),
    )
    .expect("index");
    let listed = paths_of(&filtered);
    assert_eq!(listed, orphans);

    let ctx = egui::Context::default();
    let mut state = ContentBrowserState {
        project_root: Some(root.clone()),
        search: "is:unused".into(),
        ..Default::default()
    };
    let text = draw(&mut world, &mut state, &ctx);
    assert!(text.contains("old.glb"), "{text}");
    assert!(text.contains("unused.png"), "{text}");
    assert!(
        !text.contains("rock.glb"),
        "a referenced asset is not unused\n{text}"
    );
    assert!(text.contains("Delete unused… (2)"), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}

/// AST-06: Delete unused asks for a confirmation, deletes the assets and their `.meta` files as
/// one undo step, and undo writes them all back.
#[test]
fn delete_unused_confirms_and_undoes_in_one_step() {
    let (root, mut world) = project("content_unused_delete");
    let asked = call(&mut world, "editor.content_unused", json!({ "delete": true })).expect("asks");
    assert_eq!(asked["needs_confirmation"], true);
    assert!(
        root.join("assets/props/old.glb").is_file(),
        "nothing deleted before the confirmation"
    );

    let done = call(
        &mut world,
        "editor.content_unused",
        json!({ "delete": true, "confirm": true }),
    )
    .expect("deletes");
    assert_eq!(
        strings(&done["deleted"]),
        ["assets/props/old.glb", "assets/tex/unused.png"]
    );
    let old_meta = regia_asset::meta_path_for(&root.join("assets/props/old.glb"));
    assert!(!root.join("assets/props/old.glb").exists());
    assert!(!old_meta.exists(), "the .meta goes with its asset");
    assert!(!root.join("assets/tex/unused.png").exists());
    assert!(root.join("assets/props/rock.glb").is_file(), "a used asset stays");
    {
        let stack = world.resource::<regia_editor::command::UndoStack>();
        assert_eq!(stack.undo_depth(), 1, "one undo step for the whole delete");
        assert_eq!(stack.undo_descriptions(), ["Delete 2 unused assets"]);
    }
    // After the delete the list follows the files.
    let after = call(&mut world, "editor.content_unused", json!({})).expect("unused");
    assert_eq!(after["count"], 0, "{after}");

    assert!(regia_editor::command::undo_world(&mut world));
    assert!(root.join("assets/props/old.glb").is_file());
    assert_eq!(
        std::fs::read(&old_meta).expect("meta back"),
        b"(format_version: 1)"
    );
    assert!(root.join("assets/tex/unused.png").is_file());
    let back = call(&mut world, "editor.content_unused", json!({})).expect("unused");
    assert_eq!(back["count"], 2, "{back}");

    assert!(regia_editor::command::redo_world(&mut world));
    assert!(!root.join("assets/props/old.glb").exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// AST-06: Recently opened lists the last opened assets, newest first, and `is:recent` filters to
/// them.
#[test]
fn recent_filter_lists_the_last_opened_assets() {
    let (root, mut world) = project("content_unused_recent");
    let empty = call(&mut world, "editor.content_recent", json!({})).expect("recent");
    assert_eq!(strings(&empty["paths"]), Vec::<String>::new());
    for rel in [
        "assets/props/rock.glb",
        "assets/tex/unused.png",
        "assets/props/rock.glb",
    ] {
        regia_editor::asset_open::open(&mut world, rel).expect("opens");
    }
    assert!(
        regia_editor::asset_open::open(&mut world, "assets/props/missing.glb").is_err(),
        "a failed open is not recorded"
    );
    let out = call(&mut world, "editor.content_recent", json!({})).expect("recent");
    assert_eq!(
        strings(&out["paths"]),
        ["assets/props/rock.glb", "assets/tex/unused.png"]
    );
    let filtered = call(
        &mut world,
        "editor.content_index",
        json!({ "search": "is:recent" }),
    )
    .expect("index");
    let listed = paths_of(&filtered);
    assert_eq!(listed, ["assets/props/rock.glb", "assets/tex/unused.png"]);
    let _ = std::fs::remove_dir_all(&root);
}

/// AST-15: a saved search becomes a colored chip in the preferences; a click toggles it, a Ctrl
/// click shows only it, and the chip survives a preferences round trip.
#[test]
fn filter_chips_save_toggle_solo_and_persist() {
    let (root, mut world) = project("content_unused_chips");
    let saved = call(
        &mut world,
        "editor.content_chips",
        json!({ "action": "save", "name": "Meshes", "query": "type:mesh", "color": "warn" }),
    )
    .expect("saves");
    assert_eq!(saved["chips"][0]["name"], "Meshes");
    assert_eq!(saved["chips"][0]["on"], false);
    let bad = call(
        &mut world,
        "editor.content_chips",
        json!({ "action": "save", "name": "X", "query": "a", "color": "pink" }),
    )
    .expect_err("a color outside the theme tokens");
    assert_eq!(code_of(&bad), Some("chip_bad_color".to_owned()));

    // The chip lives in the user's preferences, and a fresh editor reads it back.
    let text = world
        .resource::<regia_editor::editor_prefs::EditorPreferences>()
        .to_text();
    let (prefs, _) = regia_editor::editor_prefs::EditorPreferences::from_text(&text).expect("prefs");
    let mut fresh = World::new();
    fresh.insert_resource(prefs);
    assert_eq!(regia_editor::content_chips::chips(&fresh)[0].query, "type:mesh");

    // Toggle: the chip's words join the search beside a built-in chip.
    call(
        &mut world,
        "editor.content_filter",
        json!({ "states": ["unused"] }),
    )
    .expect("state chip");
    let on = call(
        &mut world,
        "editor.content_chips",
        json!({ "action": "toggle", "name": "Meshes" }),
    )
    .expect("toggles");
    assert_eq!(on["chips"][0]["on"], true);
    assert_eq!(on["words"], "is:unused type:mesh");
    let filtered = call(&mut world, "editor.content_filter", json!({})).expect("filter");
    assert_eq!(
        strings(&filtered["paths"]),
        ["assets/props/old.glb"],
        "{filtered}"
    );

    // Solo: every other chip goes off.
    let solo = call(
        &mut world,
        "editor.content_chips",
        json!({ "action": "solo", "name": "Meshes" }),
    )
    .expect("solo");
    assert_eq!(solo["words"], "type:mesh");

    // The panel draws the chip beside the built-in chips.
    let ctx = egui::Context::default();
    let mut state = ContentBrowserState {
        project_root: Some(root.clone()),
        ..Default::default()
    };
    let text = draw(&mut world, &mut state, &ctx);
    assert!(text.contains("My chips:"), "{text}");
    assert!(text.contains("\u{25cf} Meshes"), "{text}");

    let off = call(
        &mut world,
        "editor.content_chips",
        json!({ "action": "toggle", "name": "Meshes" }),
    )
    .expect("toggles off");
    assert_eq!(off["words"], "");
    let gone = call(
        &mut world,
        "editor.content_chips",
        json!({ "action": "delete", "name": "Nope" }),
    )
    .expect_err("no such chip");
    assert_eq!(code_of(&gone), Some("chip_not_found".to_owned()));
    let _ = std::fs::remove_dir_all(&root);
}
