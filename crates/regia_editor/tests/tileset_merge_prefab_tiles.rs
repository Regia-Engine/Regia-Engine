// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for WLD-16 (atlas merge + cross-map tile ID remap table) and WLD-17 (prefab/scene
//! tile authoring, persistence, and undo in the 2D mode).

use std::path::Path;

use regia_2d::tilemap::{FLIP_DIAGONAL_BIT, FLIP_X_BIT, TileMapAsset};
use regia_agent::extension::AgentExtension;
use regia_agent::protocol::RpcError;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

fn agent_world(dir: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(dir.to_path_buf()),
    });
    regia_editor::agent_ext::install(&mut world);
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = world
        .resource::<AgentExtension>()
        .method(method)
        .unwrap_or_else(|| panic!("{method} is registered"));
    handler(world, &params)
}

fn write_solid_png(path: &Path, width: u32, height: u32, color: [u8; 4]) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..(width * height) {
        rgba.extend_from_slice(&color);
    }
    image::RgbaImage::from_raw(width, height, rgba)
        .expect("image buffer")
        .save(path)
        .expect("save png");
}

/// Cells of the open 2D document's first tile layer.
fn open_cells(world: &World) -> Vec<u32> {
    world
        .resource::<regia_editor::mode2d::Mode2d>()
        .doc
        .as_ref()
        .expect("a map is open")
        .map
        .tile_layer(0)
        .expect("tile layer")
        .data
        .clone()
}

#[test]
fn wld16_merge_atlases_and_remap_across_maps_with_undo() {
    let dir = regia_test_utils::unique_temp_dir("wld16-merge-remap");
    write_solid_png(&dir.join("assets/tiles/ground.png"), 32, 16, [40, 180, 60, 255]);
    write_solid_png(&dir.join("assets/tiles/props.png"), 32, 16, [200, 90, 40, 255]);

    let mut world = agent_world(&dir);
    call(
        &mut world,
        "editor.tilemap_new",
        json!({
            "path": "assets/maps/main.tilemap.ron",
            "size": [4, 4],
            "tile_size": [16, 16],
            "tilesets": [
                { "image": "assets/tiles/ground.png" },
                { "image": "assets/tiles/props.png" }
            ],
        }),
    )
    .expect("create main map");

    // Paint a tile from ground (gid 2, local 1) and a flipped tile from props (gid 4, local 1).
    call(&mut world, "editor.mode2d_set", json!({ "brush": { "tile": 2 } })).expect("pick ground tile");
    call(&mut world, "editor.tile_stroke", json!({ "cells": [[0, 0]] })).expect("paint ground");
    call(
        &mut world,
        "editor.mode2d_set",
        json!({ "brush": { "tile": 4, "flip": { "x": true } } }),
    )
    .expect("pick props tile");
    call(&mut world, "editor.tile_stroke", json!({ "cells": [[1, 0]] })).expect("paint props");
    call(
        &mut world,
        "editor.tileset_tile_edit",
        json!({ "tileset": "props", "tile": 1, "op": "class", "value": "crate" }),
    )
    .expect("set class on props tile 1");
    call(&mut world, "editor.tilemap_save", json!({})).expect("save main");

    // Create a second map on disk with the same tilesets and painted cells so we can test cross-map remap.
    let sibling_path = dir.join("assets/maps/sibling.tilemap.ron");
    let main_text = std::fs::read_to_string(dir.join("assets/maps/main.tilemap.ron")).expect("read main");
    std::fs::write(&sibling_path, &main_text).expect("write sibling");

    // Merge the two atlases into one atlas PNG (undoable).
    let merged = call(
        &mut world,
        "editor.tileset_merge",
        json!({
            "tilesets": ["ground", "props"],
            "name": "combined",
            "output_image": "assets/tiles/combined.png",
            "columns": 4,
            "remove_sources": true,
        }),
    )
    .expect("merge atlases");
    assert_eq!(merged["tileset"]["name"], "combined");
    assert_eq!(merged["tileset"]["tile_count"], 4);
    assert!(dir.join("assets/tiles/combined.png").is_file());

    // Undo restores both tilesets and original GIDs; redo reapplies the merged atlas.
    call(&mut world, "editor.undo", json!({})).expect("undo merge");
    let state_undone = call(&mut world, "editor.mode2d_get", json!({})).expect("get undone");
    assert_eq!(state_undone["map"]["tilesets"].as_array().expect("sets").len(), 2);

    call(&mut world, "editor.redo", json!({})).expect("redo merge");
    let state_redone = call(&mut world, "editor.mode2d_get", json!({})).expect("get redone");
    assert_eq!(state_redone["map"]["tilesets"].as_array().expect("sets").len(), 1);
    assert_eq!(state_redone["map"]["tilesets"][0]["name"], "combined");

    // Class metadata survived the merge onto local tile 3 (props local 1 -> combined local 3).
    let tile_info = call(
        &mut world,
        "editor.tileset_tile_get",
        json!({ "tileset": "combined", "tile": 3 }),
    )
    .expect("get merged tile");
    assert_eq!(tile_info["tiles"][0]["class"], "crate");

    // Cross-map remap table: swap gid 2 -> 1 and gid 4 -> 3 across both main and sibling in one undo step.
    let remap = call(
        &mut world,
        "editor.tileset_remap",
        json!({
            "entries": [
                { "from_gid": 2, "to_gid": 1 },
                { "from_gid": 4, "to_gid": 3 }
            ],
            "maps": ["assets/maps/main.tilemap.ron", "assets/maps/sibling.tilemap.ron"],
            "include_open_map": true,
        }),
    )
    .expect("remap across maps");
    assert_eq!(remap["total_cells"], 4);

    // Sibling on disk was updated atomically, preserving flip bits on cell (1, 0).
    let sibling_after =
        TileMapAsset::from_ron(&std::fs::read_to_string(&sibling_path).expect("read sibling after"))
            .expect("parse sibling after");
    assert_eq!(sibling_after.tile_layer(0).expect("layer").data[0], 1);
    assert_eq!(
        sibling_after.tile_layer(0).expect("layer").data[1],
        3 | FLIP_X_BIT
    );

    // The open map is remapped in memory in the same step.
    assert_eq!(open_cells(&world)[..2], [1, 3 | FLIP_X_BIT]);

    // One undo reverts BOTH the open map and the sibling file on disk.
    call(&mut world, "editor.undo", json!({})).expect("undo remap");
    let sibling_reverted =
        TileMapAsset::from_ron(&std::fs::read_to_string(&sibling_path).expect("read sibling reverted"))
            .expect("parse sibling reverted");
    assert_eq!(sibling_reverted.tile_layer(0).expect("layer").data[0], 2);
    assert_eq!(
        sibling_reverted.tile_layer(0).expect("layer").data[1],
        4 | FLIP_X_BIT
    );
    assert_eq!(
        open_cells(&world)[..2],
        [2, 4 | FLIP_X_BIT],
        "the open map's cells return to their pre-remap GIDs with the flip bit intact"
    );

    // One redo reapplies the remap to both.
    call(&mut world, "editor.redo", json!({})).expect("redo remap");
    assert_eq!(open_cells(&world)[..2], [1, 3 | FLIP_X_BIT]);
    let sibling_redone =
        TileMapAsset::from_ron(&std::fs::read_to_string(&sibling_path).expect("read sibling redone"))
            .expect("parse sibling redone");
    assert_eq!(
        sibling_redone.tile_layer(0).expect("layer").data[1],
        3 | FLIP_X_BIT
    );
}

#[test]
fn wld17_scene_tile_authoring_and_rotation_round_trips_with_undo() {
    let dir = regia_test_utils::unique_temp_dir("wld17-scene-tile-edit");
    write_solid_png(&dir.join("assets/tiles/sheet.png"), 32, 16, [120, 160, 220, 255]);
    std::fs::create_dir_all(dir.join("assets/maps/props")).expect("mkdir props");
    std::fs::write(dir.join("assets/maps/props/door.prefab.ron"), "()").expect("stub prefab");

    let mut world = agent_world(&dir);
    call(
        &mut world,
        "editor.tilemap_new",
        json!({
            "path": "assets/maps/level.tilemap.ron",
            "size": [4, 4],
            "tile_size": [16, 16],
            "tilesets": [{ "image": "assets/tiles/sheet.png" }],
        }),
    )
    .expect("create map");

    // Author a prefab/scene tile through editor.tileset_tile_edit (one undo step).
    let edited = call(
        &mut world,
        "editor.tileset_tile_edit",
        json!({
            "tileset": "sheet",
            "tile": 1,
            "op": "scene",
            "value": "props/door.prefab.ron",
        }),
    )
    .expect("assign scene tile");
    assert_eq!(edited["tile"]["scene"], "props/door.prefab.ron");

    // Paint it turned 90° clockwise (diagonal + X flip).
    call(
        &mut world,
        "editor.mode2d_set",
        json!({ "brush": { "tile": 2, "quarter_turns": 1, "mirrored": false } }),
    )
    .expect("set rotated brush");
    call(&mut world, "editor.tile_stroke", json!({ "cells": [[2, 1]] })).expect("paint scene tile");

    let listed = call(&mut world, "editor.tile_scene_tiles", json!({})).expect("list scene tiles");
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["tiles"][0]["scene"], "props/door.prefab.ron");
    assert_eq!(listed["tiles"][0]["quarter_turns"], 1);

    // Editing and clearing another field must NOT drop the scene-only tile.
    call(
        &mut world,
        "editor.tileset_tile_edit",
        json!({ "tileset": "sheet", "tile": 1, "op": "class", "value": "door" }),
    )
    .expect("set class");
    call(
        &mut world,
        "editor.tileset_tile_edit",
        json!({ "tileset": "sheet", "tile": 1, "op": "class", "value": "" }),
    )
    .expect("clear class");
    let got = call(
        &mut world,
        "editor.tileset_tile_get",
        json!({ "tileset": "sheet", "tile": 1 }),
    )
    .expect("get scene tile");
    assert_eq!(got["tiles"][0]["scene"], "props/door.prefab.ron");

    // Save and reload preserves the scene tile and its flip bits.
    call(&mut world, "editor.tilemap_save", json!({})).expect("save");
    let saved = TileMapAsset::from_ron(
        &std::fs::read_to_string(dir.join("assets/maps/level.tilemap.ron")).expect("read saved"),
    )
    .expect("parse saved");
    assert_eq!(
        saved.tile_layer(0).expect("layer").data[6],
        2 | FLIP_DIAGONAL_BIT | FLIP_X_BIT
    );
    assert_eq!(saved.scene_tiles().len(), 1);
    assert_eq!(saved.scene_tiles()[0].scene, "props/door.prefab.ron");

    // Clearing the scene is undoable and restores cleanly on undo.
    call(
        &mut world,
        "editor.tileset_tile_edit",
        json!({ "tileset": "sheet", "tile": 1, "op": "scene", "value": null }),
    )
    .expect("clear scene");
    assert_eq!(
        call(&mut world, "editor.tile_scene_tiles", json!({})).expect("empty")["count"],
        0
    );
    call(&mut world, "editor.undo", json!({})).expect("undo clear scene");
    assert_eq!(
        call(&mut world, "editor.tile_scene_tiles", json!({})).expect("restored")["count"],
        1
    );
}
