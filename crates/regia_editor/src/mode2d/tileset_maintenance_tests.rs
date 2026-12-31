// SPDX-License-Identifier: MPL-2.0
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_2d::stamp::Stamp;
use regia_2d::tilemap::{FLIP_DIAGONAL_BIT, FLIP_X_BIT, FLIP_Y_BIT, MapObject, ObjectLayer};

use super::*;

fn depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
}

/// Cells of the open document's first tile layer.
fn open_cells(world: &World) -> Vec<u32> {
    world
        .resource::<Mode2d>()
        .doc
        .as_ref()
        .expect("a map is open")
        .map
        .tile_layer(0)
        .expect("tile layer")
        .data
        .clone()
}

/// Cells of the first tile layer of the `.tilemap.ron` file at `path`.
fn file_cells(path: &Path) -> Vec<u32> {
    TileMapAsset::from_ron(&std::fs::read_to_string(path).expect("read map"))
        .expect("parse map")
        .tile_layer(0)
        .expect("tile layer")
        .data
        .clone()
}

/// A new 3x1 map bound to `a` then `b` (8-pixel tiles), opened in the 2D mode.
fn new_map(world: &mut World, path: &str, discard: bool) {
    call(
        world,
        "editor.tilemap_new",
        json!({
            "path": path,
            "size": [3, 1],
            "tile_size": [8, 8],
            "discard": discard,
            "tilesets": [
                { "image": "assets/tiles/a.png" },
                { "image": "assets/tiles/b.png" }
            ],
        }),
    )
    .expect("new map");
}

/// A project with the two 2-tile atlases `a` (red, green) and `b` (blue, yellow) and `map` open.
fn two_tileset_project(name: &str, map: &str) -> (PathBuf, World) {
    let dir = regia_test_utils::unique_temp_dir(name);
    write_tiled_png(
        &dir.join("assets/tiles/a.png"),
        2,
        1,
        8,
        &[[255, 0, 0, 255], [0, 255, 0, 255]],
    );
    write_tiled_png(
        &dir.join("assets/tiles/b.png"),
        2,
        1,
        8,
        &[[0, 0, 255, 255], [255, 255, 0, 255]],
    );
    let mut world = agent_world(&dir);
    new_map(&mut world, map, false);
    (dir, world)
}

/// Paints cell `x` of the open map's first row with the brush through `editor.tile_stroke`.
fn paint(world: &mut World, x: u64, gid: u32) {
    call(world, "editor.mode2d_set", json!({ "brush": { "tile": gid } })).expect("pick the brush");
    call(world, "editor.tile_stroke", json!({ "cells": [[x, 0]] })).expect("paint");
}

/// Sets one cell of the open map as a stroke would, without an undo entry, so that the next
/// `editor.undo` reaches the command before it.
fn set_cell(world: &mut World, x: usize, gid: u32) {
    let mut mode = world.resource_mut::<Mode2d>();
    let doc = mode.doc.as_mut().expect("a map is open");
    if let MapLayer::Tiles(layer) = &mut doc.map.layers[0] {
        layer.data[x] = gid;
    }
    doc.dirty = true;
}

/// Counts `WARN` events that carry a `path` field equal to the watched path. A minimal
/// `tracing` subscriber, so the test needs no extra dependency; it sees the events of the
/// thread it is set on.
struct PathWarns(Arc<AtomicUsize>, String);

struct RecordedPaths(Vec<String>);

impl tracing::field::Visit for RecordedPaths {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "path" {
            self.0.push(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "path" {
            self.0.push(format!("{value:?}"));
        }
    }
}

impl tracing::Subscriber for PathWarns {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut paths = RecordedPaths(Vec::new());
        event.record(&mut paths);
        if paths.0.iter().any(|path| path == &self.1) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

fn agent_world(dir: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.to_path_buf()),
    });
    crate::agent_ext::install(&mut world);
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = world
        .resource::<regia_agent::extension::AgentExtension>()
        .method(method)
        .unwrap_or_else(|| panic!("{method} is registered"));
    handler(world, &params)
}

fn error_code(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d["mode2d_error"].as_str())
        .unwrap_or_default()
        .to_string()
}

fn write_tiled_png(path: &Path, tiles_x: u32, tiles_y: u32, tile_size: u32, colors: &[[u8; 4]]) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let width = tiles_x * tile_size;
    let height = tiles_y * tile_size;
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let color = colors[(ty * tiles_x + tx) as usize];
            for py in 0..tile_size {
                for px in 0..tile_size {
                    let x = tx * tile_size + px;
                    let y = ty * tile_size + py;
                    let off = ((y * width + x) * 4) as usize;
                    rgba[off..off + 4].copy_from_slice(&color);
                }
            }
        }
    }
    image::RgbaImage::from_raw(width, height, rgba)
        .expect("rgba")
        .save(path)
        .expect("png");
}

#[test]
fn merge_preserves_pixels_metadata_animations_scene_and_flip_bits() {
    let dir = regia_test_utils::unique_temp_dir("mode2d-maint-merge");
    let a_colors = [[255, 0, 0, 255], [0, 0, 0, 0]]; // tile 0 red, tile 1 empty
    let b_colors = [[0, 255, 0, 255], [0, 0, 255, 255]]; // tile 0 green, tile 1 blue
    write_tiled_png(&dir.join("assets/tiles/a.png"), 2, 1, 8, &a_colors);
    write_tiled_png(&dir.join("assets/tiles/b.png"), 2, 1, 8, &b_colors);

    let mut world = agent_world(&dir);
    call(
        &mut world,
        "editor.tilemap_new",
        json!({
            "path": "assets/maps/world.tilemap.ron",
            "size": [4, 2],
            "tile_size": [8, 8],
            "tilesets": [
                { "image": "assets/tiles/a.png" },
                { "image": "assets/tiles/b.png" }
            ],
        }),
    )
    .expect("new map");

    // Author animation, polygon shape, and scene on tileset `b` tile 0 (gid 3).
    call(
        &mut world,
        "editor.tileset_tile_edit",
        json!({ "tileset": "b", "tile": 0, "op": "animation", "value": [{"tile": 0, "duration_ms": 100}, {"tile": 1, "duration_ms": 120}] }),
    )
    .expect("anim");
    call(
        &mut world,
        "editor.tileset_tile_edit",
        json!({ "tileset": "b", "tile": 0, "op": "scene", "value": "props/gate.prefab.ron" }),
    )
    .expect("scene");
    call(
        &mut world,
        "editor.tileset_tile_edit",
        json!({ "tileset": "b", "tile": 0, "op": "shape", "kind": "collision", "value": [[[0, 0], [8, 0], [8, 8]]] }),
    )
    .expect("shape");

    // Paint cell (0, 0) with a tile 0 (gid 1) and cell (1, 0) with b tile 0 rotated (gid 3 | diag | X).
    // Also add a tile object referencing b tile 1 (gid 4 | Y).
    {
        let mut mode = world.resource_mut::<Mode2d>();
        let doc = mode.doc.as_mut().expect("doc");
        if let MapLayer::Tiles(layer) = &mut doc.map.layers[0] {
            layer.data[0] = 1;
            layer.data[1] = 3 | FLIP_DIAGONAL_BIT | FLIP_X_BIT;
        }
        doc.map.layers.push(MapLayer::Objects(ObjectLayer {
            name: "objs".into(),
            visible: true,
            objects: vec![MapObject {
                id: 7,
                name: "banner".into(),
                class: String::new(),
                position: [16.0, 8.0],
                size: [8.0, 8.0],
                rotation: 0.0,
                shape: ObjectShape::Tile(4 | FLIP_Y_BIT),
                properties: Default::default(),
            }],
            properties: Default::default(),
        }));
    }

    // Preview does not write the PNG or push to undo.
    let preview = call(
        &mut world,
        "editor.tileset_merge",
        json!({
            "tilesets": ["a", "b"],
            "output_image": "assets/tiles/merged.png",
            "skip_empty": true,
            "preview": true,
        }),
    )
    .expect("preview");
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["tileset"]["tile_count"], 3);
    assert!(!dir.join("assets/tiles/merged.png").exists());

    // Execute merge with skip_empty: a[1] is dropped, so merged tiles are [a[0], b[0], b[1]] (gids 1, 2, 3).
    let applied = call(
        &mut world,
        "editor.tileset_merge",
        json!({
            "tilesets": ["a", "b"],
            "name": "atlas",
            "output_image": "assets/tiles/merged.png",
            "columns": 3,
            "skip_empty": true,
        }),
    )
    .expect("merge");
    assert_eq!(applied["tileset"]["tile_count"], 3);
    assert_eq!(applied["remapped_cells"], 1);
    assert_eq!(applied["remapped_objects"], 1);

    // Verify pixels in the combined PNG: col 0 = red, col 1 = green, col 2 = blue.
    let rgba = load_rgba(&dir.join("assets/tiles/merged.png")).expect("merged png");
    assert_eq!((rgba.width, rgba.height), (24, 8));
    let pixel = |x: u32, y: u32| -> [u8; 4] {
        let i = ((y * rgba.width + x) * 4) as usize;
        [
            rgba.rgba8[i],
            rgba.rgba8[i + 1],
            rgba.rgba8[i + 2],
            rgba.rgba8[i + 3],
        ]
    };
    assert_eq!(pixel(2, 2), [255, 0, 0, 255]);
    assert_eq!(pixel(10, 2), [0, 255, 0, 255]);
    assert_eq!(pixel(18, 2), [0, 0, 255, 255]);

    // Verify remapped layer cells, tile object, animation frames, scene, and collision shape.
    {
        let doc = world.resource::<Mode2d>().doc.as_ref().expect("doc");
        assert_eq!(doc.map.tilesets.len(), 1);
        let set = &doc.map.tilesets[0];
        let def = set.tile(1).expect("b[0] became local 1");
        assert_eq!(def.scene.as_deref(), Some("props/gate.prefab.ron"));
        assert_eq!(def.animation.len(), 2);
        assert_eq!(def.animation[0].tile, 1);
        assert_eq!(def.animation[1].tile, 2);
        assert_eq!(
            doc.map.tile_layer(0).expect("layer").data[1],
            2 | FLIP_DIAGONAL_BIT | FLIP_X_BIT
        );
        let MapLayer::Objects(objs) = &doc.map.layers[1] else {
            panic!("object layer");
        };
        assert_eq!(objs.objects[0].shape, ObjectShape::Tile(3 | FLIP_Y_BIT));
    }
}

#[test]
fn merge_refuses_an_existing_output_file_unless_overwrite_is_set() {
    let (dir, mut world) = two_tileset_project("mode2d-maint-merge-overwrite", "assets/maps/one.tilemap.ron");
    let out = dir.join("assets/tiles/merged.png");
    std::fs::write(&out, b"an older file that is not a PNG").expect("seed the output");

    // Refused without `overwrite`: the file, the map and the undo stack stay as they were.
    let err = call(
        &mut world,
        "editor.tileset_merge",
        json!({ "tilesets": ["a", "b"], "output_image": "assets/tiles/merged.png" }),
    )
    .expect_err("an existing output needs overwrite");
    assert_eq!(error_code(&err), "mode2d_bad_params");
    assert!(err.message.contains("already exists"), "{}", err.message);
    assert_eq!(
        std::fs::read(&out).expect("read output"),
        b"an older file that is not a PNG"
    );
    assert_eq!(depth(&world), 0);
    assert_eq!(
        world
            .resource::<Mode2d>()
            .doc
            .as_ref()
            .expect("doc")
            .map
            .tilesets
            .len(),
        2
    );

    // Allowed with it: the file is replaced by the merged atlas and the merge is one undo entry.
    let applied = call(
        &mut world,
        "editor.tileset_merge",
        json!({
            "tilesets": ["a", "b"],
            "output_image": "assets/tiles/merged.png",
            "overwrite": true,
            "columns": 4
        }),
    )
    .expect("overwrite merge");
    assert_eq!(applied["tileset"]["tile_count"], 4);
    assert!(load_rgba(&out).is_ok(), "the output is a PNG now");
    assert_eq!(depth(&world), 1);
    assert_eq!(
        world
            .resource::<Mode2d>()
            .doc
            .as_ref()
            .expect("doc")
            .map
            .tilesets
            .len(),
        1
    );
}

#[test]
fn merge_refuses_an_output_that_is_a_tileset_image_of_the_open_map() {
    let (dir, mut world) =
        two_tileset_project("mode2d-maint-merge-source-output", "assets/maps/one.tilemap.ron");
    let a = dir.join("assets/tiles/a.png");
    let b = dir.join("assets/tiles/b.png");
    let (a_bytes, b_bytes) = (
        std::fs::read(&a).expect("read a"),
        std::fs::read(&b).expect("read b"),
    );

    // The second source's own PNG is refused whatever `overwrite` says: the merge reads its
    // sources from that file, and undo restores the map, not files.
    for overwrite in [false, true] {
        let err = call(
            &mut world,
            "editor.tileset_merge",
            json!({
                "tilesets": ["a", "b"],
                "output_image": "assets/tiles/b.png",
                "overwrite": overwrite
            }),
        )
        .expect_err("a tileset image of the open map is not an output");
        assert_eq!(error_code(&err), "mode2d_bad_params");
        assert!(
            err.message.contains("tileset `b`"),
            "the refusal names the tileset, not the overwrite rule: {}",
            err.message
        );
    }

    // Both atlases, the map and the undo stack are untouched.
    assert_eq!(std::fs::read(&a).expect("read a"), a_bytes);
    assert_eq!(std::fs::read(&b).expect("read b"), b_bytes);
    assert_eq!(depth(&world), 0);
    assert_eq!(
        world
            .resource::<Mode2d>()
            .doc
            .as_ref()
            .expect("doc")
            .map
            .tilesets
            .len(),
        2
    );
}

#[test]
fn merge_skip_empty_keeps_the_bare_frames_of_an_animation() {
    let dir = regia_test_utils::unique_temp_dir("mode2d-maint-merge-animation-frames");
    // `a` has a bare, fully transparent second cell that no layer paints; `b` has one tile.
    write_tiled_png(
        &dir.join("assets/tiles/a.png"),
        2,
        1,
        8,
        &[[255, 0, 0, 255], [0, 0, 0, 0]],
    );
    write_tiled_png(&dir.join("assets/tiles/b.png"), 1, 1, 8, &[[0, 255, 0, 255]]);
    let mut world = agent_world(&dir);
    call(
        &mut world,
        "editor.tilemap_new",
        json!({
            "path": "assets/maps/one.tilemap.ron",
            "size": [3, 1],
            "tile_size": [8, 8],
            "tilesets": [
                { "image": "assets/tiles/a.png" },
                { "image": "assets/tiles/b.png" }
            ],
        }),
    )
    .expect("new map");
    call(
        &mut world,
        "editor.tileset_tile_edit",
        json!({
            "tileset": "a",
            "tile": 0,
            "op": "animation",
            "value": [{"tile": 0, "duration_ms": 100}, {"tile": 1, "duration_ms": 240}]
        }),
    )
    .expect("animation");

    let applied = call(
        &mut world,
        "editor.tileset_merge",
        json!({
            "tilesets": ["a", "b"],
            "output_image": "assets/tiles/merged.png",
            "skip_empty": true
        }),
    )
    .expect("merge");
    // The bare frame is packed between the two visible tiles instead of being dropped.
    assert_eq!(applied["tileset"]["tile_count"], 3);
    let animation = world.resource::<Mode2d>().doc.as_ref().expect("doc").map.tilesets[0]
        .tile(0)
        .expect("tile 0")
        .animation
        .clone();
    assert_eq!(
        animation,
        vec![
            TileFrame {
                tile: 0,
                duration_ms: 100
            },
            TileFrame {
                tile: 1,
                duration_ms: 240
            }
        ],
        "both frames and their durations survive the merge"
    );
}

#[test]
fn remap_swaps_simultaneously_and_handles_tileset_local_across_maps() {
    let dir = regia_test_utils::unique_temp_dir("mode2d-maint-remap");
    write_tiled_png(
        &dir.join("assets/tiles/a.png"),
        2,
        1,
        8,
        &[[255, 0, 0, 255], [0, 255, 0, 255]],
    );
    write_tiled_png(
        &dir.join("assets/tiles/b.png"),
        2,
        1,
        8,
        &[[0, 0, 255, 255], [255, 255, 0, 255]],
    );

    let mut world = agent_world(&dir);
    // Map 1: [a (first_gid=1), b (first_gid=3)]
    call(
        &mut world,
        "editor.tilemap_new",
        json!({
            "path": "assets/maps/one.tilemap.ron",
            "size": [3, 1],
            "tile_size": [8, 8],
            "tilesets": [
                { "image": "assets/tiles/a.png" },
                { "image": "assets/tiles/b.png" }
            ],
        }),
    )
    .expect("map one");
    // Map 2 (on disk): [b (first_gid=1), a (first_gid=3)] — reversed tileset order!
    let mut map_two = super::super::tilemap_new::new_tilemap(&super::super::tilemap_new::NewTilemap {
        size: [3, 1],
        tile_size: [8, 8],
        layer: "ground".into(),
        tilesets: vec![
            super::super::tilemap_new::resolve_source(
                &dir.join("assets/maps/two.tilemap.ron"),
                &super::super::tilemap_new::TilesetSource::Image {
                    path: dir.join("assets/tiles/b.png"),
                    tile_size: [8, 8],
                    name: Some("b".into()),
                },
            )
            .expect("b"),
            super::super::tilemap_new::resolve_source(
                &dir.join("assets/maps/two.tilemap.ron"),
                &super::super::tilemap_new::TilesetSource::Image {
                    path: dir.join("assets/tiles/a.png"),
                    tile_size: [8, 8],
                    name: Some("a".into()),
                },
            )
            .expect("a"),
        ],
    })
    .expect("build map two");
    if let MapLayer::Tiles(layer) = &mut map_two.layers[0] {
        // a[0] (gid 3), a[1] (gid 4 | FLIP_X), b[0] (gid 1)
        layer.data = vec![3, 4 | FLIP_X_BIT, 1];
    }
    let map_two_path = dir.join("assets/maps/two.tilemap.ron");
    std::fs::write(&map_two_path, map_two.to_ron().expect("ron")).expect("write two");

    // Paint map one: a[0] (gid 1), a[1] (gid 2 | FLIP_Y), b[0] (gid 3).
    {
        let mut mode = world.resource_mut::<Mode2d>();
        let doc = mode.doc.as_mut().expect("doc");
        if let MapLayer::Tiles(layer) = &mut doc.map.layers[0] {
            layer.data = vec![1, 2 | FLIP_Y_BIT, 3];
        }
    }

    // Simultaneous swap a[0] <-> a[1] and erase b[0] across BOTH maps by tileset name + local tile!
    let res = call(
        &mut world,
        "editor.tileset_remap",
        json!({
            "entries": [
                { "from_tileset": "a", "from_tile": 0, "to_tileset": "a", "to_tile": 1 },
                { "from_tileset": "a", "from_tile": 1, "to_tileset": "a", "to_tile": 0 },
                { "from_tileset": "b", "from_tile": 0, "erase": true }
            ],
            "maps": ["assets/maps/two.tilemap.ron"],
            "include_open_map": true,
        }),
    )
    .expect("cross-map swap");
    assert_eq!(res["total_cells"], 6);

    // Map one (open): [2, 1 | FLIP_Y, 0]
    let one_data = world
        .resource::<Mode2d>()
        .doc
        .as_ref()
        .expect("doc")
        .map
        .tile_layer(0)
        .expect("layer")
        .data
        .clone();
    assert_eq!(one_data, vec![2, 1 | FLIP_Y_BIT, 0]);

    // Map two (disk): [4, 3 | FLIP_X, 0]
    let two_after =
        TileMapAsset::from_ron(&std::fs::read_to_string(&map_two_path).expect("read")).expect("parse");
    assert_eq!(
        two_after.tile_layer(0).expect("layer").data,
        vec![4, 3 | FLIP_X_BIT, 0]
    );

    // Duplicate source is refused with mode2d_bad_params.
    let dup = call(
        &mut world,
        "editor.tileset_remap",
        json!({
            "entries": [
                { "from_gid": 1, "to_gid": 2 },
                { "from_gid": 1, "to_gid": 3 }
            ]
        }),
    )
    .expect_err("duplicate");
    assert_eq!(error_code(&dup), "mode2d_bad_params");
}

#[test]
fn remap_without_a_matching_cell_reports_no_done_and_pushes_nothing() {
    let (_dir, mut world) = two_tileset_project("mode2d-maint-remap-no-match", "assets/maps/one.tilemap.ron");
    // Only `b[0]` (gid 3) is painted, so the rule for gid 1 matches no cell.
    paint(&mut world, 0, 3);
    let depth_before = depth(&world);

    let res = call(
        &mut world,
        "editor.tileset_remap",
        json!({ "entries": [{ "from_gid": 1, "to_gid": 2 }] }),
    )
    .expect("a remap that matches nothing succeeds");
    assert_eq!(res["total_cells"], 0);
    assert_eq!(res["undo_depth"], depth_before);
    assert!(res["done"].is_null(), "done is null when nothing matched: {res}");
    assert_eq!(depth(&world), depth_before, "no undo entry is pushed");
    assert_eq!(open_cells(&world), vec![3, 0, 0]);
}

/// A map file name of 250 bytes. The map reads like any other file, but its staged temporary
/// sibling (`.<name>.tmp-<pid>-<seq>`) is longer than the 255-byte name limit of the supported
/// file systems, so staging it fails.
fn long_map_name() -> String {
    format!("{}.tilemap.ron", "m".repeat(237))
}

#[test]
fn remap_failed_file_write_changes_nothing_and_pushes_nothing() {
    let (dir, mut world) =
        two_tileset_project("mode2d-maint-remap-write-failure", "assets/maps/good.tilemap.ron");
    paint(&mut world, 0, 1);
    call(&mut world, "editor.tilemap_save", json!({})).expect("save the writable map");
    // The editor's own save stages a temporary sibling too, so the long-named map is laid out
    // beside the saved one directly: same tilesets, same painted cell.
    let long = format!("assets/maps/{}", long_map_name());
    std::fs::copy(dir.join("assets/maps/good.tilemap.ron"), dir.join(&long)).expect("long-named map");
    new_map(&mut world, "assets/maps/open.tilemap.ron", true);
    paint(&mut world, 0, 1);

    let good_path = dir.join("assets/maps/good.tilemap.ron");
    let long_path = dir.join(&long);
    let (good_before, long_before) = (
        std::fs::read(&good_path).expect("read good"),
        std::fs::read(&long_path).expect("read long"),
    );
    let depth_before = depth(&world);

    // `a[0]` (gid 1) is painted in all three maps and the open map is a target too; the
    // long-named map cannot be staged.
    let err = call(
        &mut world,
        "editor.tileset_remap",
        json!({
            "entries": [{ "from_gid": 1, "to_gid": 2 }],
            "maps": ["assets/maps/good.tilemap.ron", long],
            "include_open_map": true
        }),
    )
    .expect_err("a map file that cannot be staged fails the remap");
    assert_eq!(error_code(&err), "mode2d_save_failed");

    // The writable map is not replaced, the open map (a target with a cell to change) is not
    // edited and nothing is pushed.
    assert_eq!(std::fs::read(&good_path).expect("read good"), good_before);
    assert_eq!(std::fs::read(&long_path).expect("read long"), long_before);
    assert_eq!(open_cells(&world), vec![1, 0, 0]);
    assert_eq!(depth(&world), depth_before);

    // No staged file is left behind.
    let leftovers: Vec<String> = std::fs::read_dir(dir.join("assets/maps"))
        .expect("list maps")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Without the map that cannot be staged, the same call replaces the file and edits the open
    // map in one entry.
    std::fs::remove_file(&long_path).expect("remove the long-named map");
    let res = call(
        &mut world,
        "editor.tileset_remap",
        json!({
            "entries": [{ "from_gid": 1, "to_gid": 2 }],
            "maps": ["assets/maps/good.tilemap.ron"],
            "include_open_map": true
        }),
    )
    .expect("the remap runs");
    assert_eq!(res["total_cells"], 2);
    assert_eq!(file_cells(&good_path), vec![2, 0, 0]);
    assert_eq!(open_cells(&world), vec![2, 0, 0]);
    assert_eq!(depth(&world), depth_before + 1);
}

#[test]
fn remap_undo_leaves_alone_a_file_saved_after_the_remap() {
    let (dir, mut world) = two_tileset_project("mode2d-maint-remap-undo-guard", "assets/maps/a.tilemap.ron");
    let (a_rel, b_rel) = ("assets/maps/a.tilemap.ron", "assets/maps/b.tilemap.ron");
    let (a_path, b_path) = (dir.join(a_rel), dir.join(b_rel));
    new_map(&mut world, b_rel, true);
    paint(&mut world, 0, 1);
    call(&mut world, "editor.tilemap_save", json!({})).expect("save B");
    call(&mut world, "editor.mode2d_set", json!({ "map": a_rel })).expect("open A");
    paint(&mut world, 0, 1);
    call(&mut world, "editor.tilemap_save", json!({})).expect("save A");
    let a_before = std::fs::read_to_string(&a_path).expect("read A");

    // Open A, remap B: `a[0]` (gid 1) becomes `a[1]` (gid 2) in both.
    let res = call(
        &mut world,
        "editor.tileset_remap",
        json!({
            "entries": [{ "from_gid": 1, "to_gid": 2 }],
            "maps": [b_rel],
            "include_open_map": true
        }),
    )
    .expect("cross-map remap");
    assert_eq!(res["total_cells"], 2);
    assert_eq!(file_cells(&b_path), vec![2, 0, 0]);

    // Open B (A's remapped state is dropped), paint a second cell and save: B on disk no longer
    // holds what the remap wrote.
    call(
        &mut world,
        "editor.mode2d_set",
        json!({ "map": b_rel, "discard": true }),
    )
    .expect("open B");
    set_cell(&mut world, 1, 3);
    call(&mut world, "editor.tilemap_save", json!({})).expect("save B again");
    let b_saved = std::fs::read(&b_path).expect("read saved B");
    assert_eq!(file_cells(&b_path), vec![2, 3, 0]);

    // Undo the remap: B keeps its saved paint, the open document still shows it, and the skip is
    // reported in the log and in the Tileset maintenance section.
    let warns = Arc::new(AtomicUsize::new(0));
    let undone =
        tracing::subscriber::with_default(PathWarns(warns.clone(), b_path.display().to_string()), || {
            call(&mut world, "editor.undo", json!({}))
        })
        .expect("undo");
    assert_eq!(undone["undone"], true);
    assert_eq!(
        std::fs::read(&b_path).expect("read B after undo"),
        b_saved,
        "the later save survives the undo"
    );
    assert_eq!(open_cells(&world), vec![2, 3, 0]);
    assert!(!world.resource::<Mode2d>().doc.as_ref().expect("doc").dirty);
    assert_eq!(
        warns.load(Ordering::SeqCst),
        1,
        "the skipped file is reported once"
    );
    assert!(
        world
            .resource::<MaintenanceState>()
            .error
            .as_deref()
            .is_some_and(|error| error.contains("b.tilemap.ron") && error.contains("undo")),
        "{:?}",
        world.resource::<MaintenanceState>().error
    );

    // Redo leaves the saved file alone as well.
    call(&mut world, "editor.redo", json!({})).expect("redo");
    assert_eq!(std::fs::read(&b_path).expect("read B after redo"), b_saved);

    // A's file was never part of the remap: the open map changes in memory only.
    assert_eq!(std::fs::read_to_string(&a_path).expect("read A"), a_before);
}

// ---- Brush and stamp around a remap -----------------------------------------------------------

/// The 2D mode's brush, its stamp and the open document's first tile layer.
fn view_state(world: &World) -> (Brush2d, Option<Stamp>, Vec<u32>) {
    let mode = world.resource::<Mode2d>();
    (mode.brush.clone(), mode.stamp.clone(), open_cells(world))
}

/// Sets the brush and the stamp as a tile pick and a stamp copy would leave them.
fn set_view(world: &mut World, brush: u32, stamp: Option<&[u32]>) {
    let mut mode = world.resource_mut::<Mode2d>();
    mode.brush = Brush2d::Tile(brush);
    mode.stamp = stamp.map(|cells| Stamp::new(cells.len() as u32, 1, cells.to_vec()).expect("stamp"));
}

/// Replaces the cells of the open document's first tile layer.
fn set_cells(world: &mut World, cells: &[u32]) {
    let mut mode = world.resource_mut::<Mode2d>();
    let doc = mode.doc.as_mut().expect("a map is open");
    if let MapLayer::Tiles(layer) = &mut doc.map.layers[0] {
        layer.data = cells.to_vec();
    }
}

/// Whether the open document has unsaved edits.
fn open_dirty(world: &World) -> bool {
    world
        .resource::<Mode2d>()
        .doc
        .as_ref()
        .expect("a map is open")
        .dirty
}

/// The Tileset maintenance section's error line.
fn section_error(world: &World) -> Option<String> {
    world
        .get_resource::<MaintenanceState>()
        .and_then(|state| state.error.clone())
}

fn redo_depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::redo_depth)
}

/// A remap of `1 -> 2` across the open map A and the map file B, after a paint stroke in each:
/// A shows GID 2 with unsaved edits, B's file holds GID 2. Returns A's and B's paths.
fn remapped_a_and_b(name: &str) -> (PathBuf, PathBuf, World) {
    let (dir, mut world) = two_tileset_project(name, "assets/maps/a.tilemap.ron");
    let (a_rel, b_rel) = ("assets/maps/a.tilemap.ron", "assets/maps/b.tilemap.ron");
    let (a_path, b_path) = (dir.join(a_rel), dir.join(b_rel));
    new_map(&mut world, b_rel, true);
    paint(&mut world, 0, 1);
    call(&mut world, "editor.tilemap_save", json!({})).expect("save B");
    call(&mut world, "editor.mode2d_set", json!({ "map": a_rel })).expect("open A");
    paint(&mut world, 0, 1);
    call(&mut world, "editor.tilemap_save", json!({})).expect("save A");
    let res = call(
        &mut world,
        "editor.tileset_remap",
        json!({
            "entries": [{ "from_gid": 1, "to_gid": 2 }],
            "maps": [b_rel],
            "include_open_map": true
        }),
    )
    .expect("cross-map remap");
    assert_eq!(res["total_cells"], 2);
    assert_eq!(open_cells(&world), vec![2, 0, 0]);
    assert_eq!(file_cells(&b_path), vec![2, 0, 0]);
    (a_path, b_path, world)
}

#[test]
fn remap_undo_and_redo_update_the_open_map_of_the_file_they_restore() {
    let (_a_path, b_path, mut world) = remapped_a_and_b("mode2d-maint-remap-open-later");
    let b_rel = "assets/maps/b.tilemap.ron";

    // B is opened after the remap: it shows its file (GID 2) and is clean.
    call(
        &mut world,
        "editor.mode2d_set",
        json!({ "map": b_rel, "discard": true }),
    )
    .expect("open B");
    assert!(!open_dirty(&world));

    // Undo: B's file goes back to GID 1, and so does the open document. It stays clean, as
    // after a load: its file and its memory hold the same map, so a save writes nothing and the
    // undone remap is not saved back.
    let undone = call(&mut world, "editor.undo", json!({})).expect("undo");
    assert_eq!(undone["undone"], true);
    assert_eq!(file_cells(&b_path), vec![1, 0, 0]);
    assert_eq!(open_cells(&world), vec![1, 0, 0]);
    assert!(!open_dirty(&world), "the document shows what its file holds");
    assert_eq!(section_error(&world), None, "nothing was left alone");

    // Redo moves both forward again.
    call(&mut world, "editor.redo", json!({})).expect("redo");
    assert_eq!(file_cells(&b_path), vec![2, 0, 0]);
    assert_eq!(open_cells(&world), vec![2, 0, 0]);
    assert!(!open_dirty(&world));

    call(&mut world, "editor.undo", json!({})).expect("undo again");
    assert_eq!(file_cells(&b_path), vec![1, 0, 0]);
    assert_eq!(open_cells(&world), vec![1, 0, 0]);
    assert!(!open_dirty(&world));
}

/// Opens `rel` of the project of `map` under another spelling of the same path.
fn open_respelled(world: &mut World, map: &Path) -> PathBuf {
    let folder = map.parent().expect("folder");
    let respelled = folder.join("../maps").join(map.file_name().expect("file name"));
    assert_ne!(respelled, map);
    world
        .resource_mut::<Mode2d>()
        .load_map(&respelled, true)
        .expect("opens");
    respelled
}

/// A map that is open under another spelling of its path is still the open map: a remap step that
/// replaces its file shows the new content, and one that changes it in memory does not skip it.
#[test]
fn remap_steps_find_the_open_map_under_another_spelling() {
    let (a_path, b_path, mut world) = remapped_a_and_b("mode2d-maint-remap-respelled");
    open_respelled(&mut world, &b_path);
    call(&mut world, "editor.undo", json!({})).expect("undo");
    assert_eq!(file_cells(&b_path), vec![1, 0, 0]);
    assert_eq!(open_cells(&world), vec![1, 0, 0], "the open map shows its file");
    assert!(!open_dirty(&world));

    // A was the open map of the remap (its file still holds GID 1).
    open_respelled(&mut world, &a_path);
    assert_eq!(open_cells(&world), vec![1, 0, 0]);
    call(&mut world, "editor.redo", json!({})).expect("redo");
    assert_eq!(file_cells(&b_path), vec![2, 0, 0]);
    assert_eq!(open_cells(&world), vec![2, 0, 0], "the open map takes the step");
}

#[test]
fn remap_undo_keeps_the_file_of_an_open_map_with_unsaved_edits() {
    let (_a_path, b_path, mut world) = remapped_a_and_b("mode2d-maint-remap-open-dirty");
    call(
        &mut world,
        "editor.mode2d_set",
        json!({ "map": "assets/maps/b.tilemap.ron", "discard": true }),
    )
    .expect("open B");
    // A stroke that is not on the undo stack, so that the next undo reaches the remap.
    set_cell(&mut world, 1, 3);
    let b_bytes = std::fs::read(&b_path).expect("read B");

    // The file stays what the document was saved as: rewriting it under unsaved edits would
    // bring the undone remap back with the next save. The step runs, and the skip is reported.
    let warns = Arc::new(AtomicUsize::new(0));
    let undone =
        tracing::subscriber::with_default(PathWarns(warns.clone(), b_path.display().to_string()), || {
            call(&mut world, "editor.undo", json!({}))
        })
        .expect("undo");
    assert_eq!(undone["undone"], true);
    assert_eq!(
        std::fs::read(&b_path).expect("read B"),
        b_bytes,
        "the file is untouched"
    );
    assert_eq!(open_cells(&world), vec![2, 3, 0]);
    assert!(open_dirty(&world), "the unsaved stroke is still unsaved");
    assert_eq!(
        warns.load(Ordering::SeqCst),
        1,
        "the skipped file is reported once"
    );
    assert!(
        section_error(&world)
            .as_deref()
            .is_some_and(|error| error.contains("b.tilemap.ron") && error.contains("unsaved")),
        "{:?}",
        section_error(&world)
    );

    // Redo leaves the saved file alone as well.
    call(&mut world, "editor.redo", json!({})).expect("redo");
    assert_eq!(std::fs::read(&b_path).expect("read B"), b_bytes);
    assert_eq!(open_cells(&world), vec![2, 3, 0]);
}

#[test]
fn remap_undo_keeps_the_file_of_an_open_map_that_shows_another_state() {
    let (_a_path, b_path, mut world) = remapped_a_and_b("mode2d-maint-remap-open-stale");
    call(
        &mut world,
        "editor.mode2d_set",
        json!({ "map": "assets/maps/b.tilemap.ron", "discard": true }),
    )
    .expect("open B");
    let b_bytes = std::fs::read(&b_path).expect("read B");
    // The document no longer shows its file, without being marked edited (a document restored
    // from elsewhere): its cells differ from the bytes on disk.
    {
        let mut mode = world.resource_mut::<Mode2d>();
        let doc = mode.doc.as_mut().expect("a map is open");
        if let MapLayer::Tiles(layer) = &mut doc.map.layers[0] {
            layer.data[1] = 3;
        }
    }

    call(&mut world, "editor.undo", json!({})).expect("undo");
    assert_eq!(
        std::fs::read(&b_path).expect("read B"),
        b_bytes,
        "the file is untouched"
    );
    assert_eq!(open_cells(&world), vec![2, 3, 0]);
    assert!(
        section_error(&world)
            .as_deref()
            .is_some_and(|error| error.contains("b.tilemap.ron") && error.contains("no longer shows")),
        "{:?}",
        section_error(&world)
    );
}

#[test]
fn remap_undo_restores_the_brush_and_stamp_for_rules_that_are_not_invertible() {
    struct Case {
        name: &'static str,
        cells: Vec<u32>,
        brush: u32,
        stamp: Vec<u32>,
        rules: Value,
        /// Brush, stamp and cells after the remap (and after a redo).
        after: (u32, Vec<u32>, Vec<u32>),
    }
    let cases = [
        // A target that already existed: the stamp's flipped GID 2 and the cell that were that
        // tile before the remap are not the remapped ones.
        Case {
            name: "a target that already existed",
            cells: vec![1, 2 | FLIP_X_BIT, 0],
            brush: 1,
            stamp: vec![2 | FLIP_Y_BIT, 1],
            rules: json!([{ "from_gid": 1, "to_gid": 2 }]),
            after: (2, vec![2 | FLIP_Y_BIT, 2], vec![2, 2 | FLIP_X_BIT, 0]),
        },
        Case {
            name: "two sources sharing one target",
            cells: vec![1, 3, 0],
            brush: 3,
            stamp: vec![1, 3 | FLIP_X_BIT],
            rules: json!([{ "from_gid": 1, "to_gid": 4 }, { "from_gid": 3, "to_gid": 4 }]),
            after: (4, vec![4, 4 | FLIP_X_BIT], vec![4, 4, 0]),
        },
        // A rule that erases takes the brush's flip bits with it.
        Case {
            name: "a rule that erases",
            cells: vec![1, 0, 0],
            brush: 1 | FLIP_X_BIT,
            stamp: vec![1, 2],
            rules: json!([{ "from_gid": 1, "to_gid": 0 }]),
            after: (0, vec![0, 2], vec![0, 0, 0]),
        },
    ];
    for case in cases {
        let (_dir, mut world) =
            two_tileset_project("mode2d-maint-remap-brush", "assets/maps/one.tilemap.ron");
        set_cells(&mut world, &case.cells);
        set_view(&mut world, case.brush, Some(&case.stamp));
        let before = (
            Brush2d::Tile(case.brush),
            Some(stamp(&case.stamp)),
            case.cells.clone(),
        );
        let after = (
            Brush2d::Tile(case.after.0),
            Some(stamp(&case.after.1)),
            case.after.2.clone(),
        );
        call(
            &mut world,
            "editor.tileset_remap",
            json!({ "entries": case.rules }),
        )
        .expect("remap");
        assert_eq!(
            view_state(&world),
            after.clone(),
            "{}: after the remap",
            case.name
        );

        call(&mut world, "editor.undo", json!({})).expect("undo");
        assert_eq!(
            view_state(&world),
            before,
            "{}: the undo gives brush and stamp back",
            case.name
        );

        call(&mut world, "editor.redo", json!({})).expect("redo");
        assert_eq!(
            view_state(&world),
            after,
            "{}: the redo remaps them again",
            case.name
        );
    }
}

#[test]
fn remap_undo_leaves_a_brush_or_stamp_picked_after_the_remap_alone() {
    let (_dir, mut world) =
        two_tileset_project("mode2d-maint-remap-brush-guard", "assets/maps/one.tilemap.ron");
    set_cells(&mut world, &[1, 0, 0]);
    set_view(&mut world, 1, Some(&[1, 2]));
    call(
        &mut world,
        "editor.tileset_remap",
        json!({ "entries": [{ "from_gid": 1, "to_gid": 2 }] }),
    )
    .expect("remap");
    assert_eq!(
        view_state(&world),
        (Brush2d::Tile(2), Some(stamp(&[2, 2])), vec![2, 0, 0])
    );

    // Another tile is picked and another stamp copied after the remap: the undo restores the
    // cells and leaves both as they are.
    set_view(&mut world, 3, Some(&[3, 4]));
    call(&mut world, "editor.undo", json!({})).expect("undo");
    assert_eq!(
        view_state(&world),
        (Brush2d::Tile(3), Some(stamp(&[3, 4])), vec![1, 0, 0])
    );

    // Redo: the brush still shows the state the undo left (GID 1 before the remap), so it is
    // remapped again; the stamp is not the one the undo left and stays.
    set_view(&mut world, 1, Some(&[3, 4]));
    call(&mut world, "editor.redo", json!({})).expect("redo");
    assert_eq!(
        view_state(&world),
        (Brush2d::Tile(2), Some(stamp(&[3, 4])), vec![2, 0, 0])
    );
}

fn stamp(cells: &[u32]) -> Stamp {
    Stamp::new(cells.len() as u32, 1, cells.to_vec()).expect("stamp")
}

#[test]
fn write_png_atomic_rejects_an_image_whose_byte_count_overflows() {
    let dir = regia_test_utils::unique_temp_dir("mode2d-maint-png-overflow");
    let path = dir.join("assets/tiles/merged.png");
    // An empty buffer: the check runs on the dimensions alone and allocates nothing.
    let image = RgbaImage {
        width: u32::MAX,
        height: u32::MAX,
        rgba8: Vec::new(),
    };
    let err = write_png_atomic(&path, &image).expect_err("an image that cannot fit is a size mismatch");
    assert_eq!(err, Mode2dError::Save("merged RGBA buffer size mismatch".into()));
    assert!(!path.exists());
    let entries: Vec<_> = std::fs::read_dir(path.parent().expect("parent"))
        .expect("list the directory")
        .collect();
    assert!(entries.is_empty(), "no output and no temporary file: {entries:?}");
}

// ---- Failed steps ----------------------------------------------------------------------------

#[test]
fn remap_undo_whose_file_cannot_be_read_changes_nothing_and_keeps_the_entry() {
    let (_a_path, b_path, mut world) = remapped_a_and_b("mode2d-maint-remap-undo-read-failure");
    let (remap_depth, b_bytes) = (depth(&world), std::fs::read(&b_path).expect("read B"));

    // B is gone: its previous bytes cannot be looked up, so the undo cannot run.
    std::fs::remove_file(&b_path).expect("remove B");
    let undone = call(&mut world, "editor.undo", json!({})).expect("undo");
    assert_eq!(undone["undone"], false, "{undone}");
    assert_eq!(undone["refused"], "step_failed", "{undone}");
    assert!(
        undone["error"]
            .as_str()
            .is_some_and(|error| error.contains("b.tilemap.ron")),
        "{}",
        undone["error"]
    );
    assert_eq!(
        undone["remaining"], remap_depth,
        "the remap is still the next undo"
    );
    // The open map keeps the remap: files and memory stay on the same side.
    assert_eq!(open_cells(&world), vec![2, 0, 0]);
    assert!(open_dirty(&world));
    assert_eq!((depth(&world), redo_depth(&world)), (remap_depth, 0));
    assert!(
        section_error(&world)
            .as_deref()
            .is_some_and(|error| error.contains("undo") && error.contains("b.tilemap.ron")),
        "{:?}",
        section_error(&world)
    );

    // With the file back, the same undo runs.
    std::fs::write(&b_path, &b_bytes).expect("restore B");
    let undone = call(&mut world, "editor.undo", json!({})).expect("undo");
    assert_eq!(undone["undone"], true);
    assert_eq!(open_cells(&world), vec![1, 0, 0]);
    assert_eq!(file_cells(&b_path), vec![1, 0, 0]);
    assert_eq!((depth(&world), redo_depth(&world)), (remap_depth - 1, 1));
    // After the undo the file holds the bytes it had before the remap, which the redo expects.
    let b_before = std::fs::read(&b_path).expect("read B before the remap");

    // The redo side fails the same way, and keeps the entry on the redo side.
    std::fs::remove_file(&b_path).expect("remove B");
    let redone = call(&mut world, "editor.redo", json!({})).expect("redo");
    assert_eq!(redone["redone"], false, "{redone}");
    assert_eq!(redone["refused"], "step_failed", "{redone}");
    assert_eq!(open_cells(&world), vec![1, 0, 0]);
    assert_eq!((depth(&world), redo_depth(&world)), (remap_depth - 1, 1));

    std::fs::write(&b_path, &b_before).expect("restore B");
    let redone = call(&mut world, "editor.redo", json!({})).expect("redo");
    assert_eq!(redone["redone"], true, "{redone}");
    assert_eq!(open_cells(&world), vec![2, 0, 0]);
    assert_eq!(file_cells(&b_path), vec![2, 0, 0]);
}

#[test]
fn remaps_in_one_transaction_undo_together_or_not_at_all() {
    let (dir, mut world) = two_tileset_project("mode2d-maint-remap-group", "assets/maps/a.tilemap.ron");
    let (a_rel, b1_rel, b2_rel) = (
        "assets/maps/a.tilemap.ron",
        "assets/maps/b1.tilemap.ron",
        "assets/maps/b2.tilemap.ron",
    );
    let (b1_path, b2_path) = (dir.join(b1_rel), dir.join(b2_rel));
    for rel in [b1_rel, b2_rel] {
        new_map(&mut world, rel, true);
        paint(&mut world, 0, 1);
        call(&mut world, "editor.tilemap_save", json!({})).expect("save");
    }
    call(&mut world, "editor.mode2d_set", json!({ "map": a_rel })).expect("open A");
    paint(&mut world, 0, 1);
    call(&mut world, "editor.tilemap_save", json!({})).expect("save A");
    let depth_before = depth(&world);

    // Two remaps as one undo entry: the first reaches A and B1, the second only B2.
    // An agent request is running (the dispatcher sets this), so the remaps join the transaction.
    world.resource_mut::<UndoStack>().set_agent_request(true);
    world
        .resource_mut::<UndoStack>()
        .transaction_begin_agent("two remaps")
        .expect("begin");
    call(
        &mut world,
        "editor.tileset_remap",
        json!({ "entries": [{ "from_gid": 1, "to_gid": 2 }], "maps": [b1_rel], "include_open_map": true }),
    )
    .expect("remap one");
    call(
        &mut world,
        "editor.tileset_remap",
        json!({ "entries": [{ "from_gid": 1, "to_gid": 3 }], "maps": [b2_rel] }),
    )
    .expect("remap two");
    assert!(
        world
            .resource_mut::<UndoStack>()
            .transaction_commit()
            .expect("commit")
    );
    world.resource_mut::<UndoStack>().set_agent_request(false);
    assert_eq!(depth(&world), depth_before + 1, "both remaps are one entry");
    assert_eq!(open_cells(&world), vec![2, 0, 0]);
    assert_eq!(file_cells(&b1_path), vec![2, 0, 0]);
    assert_eq!(file_cells(&b2_path), vec![3, 0, 0]);
    let b1_bytes = std::fs::read(&b1_path).expect("read B1");

    // B1 cannot be read. The second remap's files are replaced first; the first remap then
    // fails, and the second one's files are put back: the whole entry stays applied.
    std::fs::remove_file(&b1_path).expect("remove B1");
    let undone = call(&mut world, "editor.undo", json!({})).expect("undo");
    assert_eq!(undone["undone"], false, "{undone}");
    assert_eq!(undone["refused"], "step_failed", "{undone}");
    assert_eq!(open_cells(&world), vec![2, 0, 0]);
    assert_eq!(
        file_cells(&b2_path),
        vec![3, 0, 0],
        "the second remap's file is back"
    );
    assert_eq!((depth(&world), redo_depth(&world)), (depth_before + 1, 0));
    let leftovers: Vec<String> = std::fs::read_dir(dir.join("assets/maps"))
        .expect("list maps")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "no staged copy is left behind: {leftovers:?}"
    );

    // With B1 back, the entry undoes and redoes as a whole.
    std::fs::write(&b1_path, &b1_bytes).expect("restore B1");
    let undone = call(&mut world, "editor.undo", json!({})).expect("undo");
    assert_eq!(undone["undone"], true, "{undone}");
    assert_eq!(open_cells(&world), vec![1, 0, 0]);
    assert_eq!(file_cells(&b1_path), vec![1, 0, 0]);
    assert_eq!(file_cells(&b2_path), vec![1, 0, 0]);
    assert_eq!((depth(&world), redo_depth(&world)), (depth_before, 1));
    call(&mut world, "editor.redo", json!({})).expect("redo");
    assert_eq!(open_cells(&world), vec![2, 0, 0]);
    assert_eq!(file_cells(&b1_path), vec![2, 0, 0]);
    assert_eq!(file_cells(&b2_path), vec![3, 0, 0]);
}

// ---- Disk transaction failure paths -----------------------------------------------------------

/// A file-system operation the fault points below can count and fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Read,
    Write,
    Rename,
}

thread_local! {
    /// The calls of one operation that fail, as an inclusive range counted per operation.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static FAIL_AT: Cell<Option<(Op, usize, usize)>> = const { Cell::new(None) };
    /// Calls of each operation since the last [`reset_faults`], in the order of [`Op`].
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static CALLS: Cell<[usize; 3]> = const { Cell::new([0; 3]) };
    /// A file and the number of its read that answers changed bytes: a save by another process
    /// between two reads of the transaction.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static CHANGE_AT_READ: RefCell<Option<(PathBuf, usize)>> = const { RefCell::new(None) };
}

fn reset_faults() {
    FAIL_AT.with(|fail| fail.set(None));
    CALLS.with(|calls| calls.set([0; 3]));
    CHANGE_AT_READ.with(|change| *change.borrow_mut() = None);
}

/// Calls of `op` since the last [`reset_faults`].
fn calls(op: Op) -> usize {
    CALLS.with(|calls| calls.get()[op as usize])
}

/// Makes calls `first..=last` of `op` fail.
fn fail_calls(op: Op, first: usize, last: usize) {
    FAIL_AT.with(|fail| fail.set(Some((op, first, last))));
}

/// Makes read number `read` (counted over every file) of `path` answer with its first byte
/// flipped.
fn change_at_read(path: &Path, read: usize) {
    CHANGE_AT_READ.with(|change| *change.borrow_mut() = Some((path.to_path_buf(), read)));
}

fn tracked<T>(op: Op, run: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    let count = CALLS.with(|calls| {
        let mut counts = calls.get();
        counts[op as usize] += 1;
        calls.set(counts);
        counts[op as usize]
    });
    let fail = FAIL_AT.with(|fail| {
        fail.get()
            .is_some_and(|(watched, first, last)| watched == op && (first..=last).contains(&count))
    });
    if fail {
        return Err(std::io::Error::other("injected failure"));
    }
    run()
}

/// The real file system behind the fault points above.
fn fault_ops() -> DiskOps {
    DiskOps {
        read: |path| {
            tracked(Op::Read, || {
                let mut bytes = std::fs::read(path)?;
                let reads = calls(Op::Read);
                let changed = CHANGE_AT_READ.with(|change| {
                    change
                        .borrow()
                        .as_ref()
                        .is_some_and(|(watched, at)| watched == path && *at == reads)
                });
                if changed {
                    bytes[0] ^= 1;
                }
                Ok(bytes)
            })
        },
        write: |path, bytes| tracked(Op::Write, || std::fs::write(path, bytes)),
        rename: |from, to| tracked(Op::Rename, || std::fs::rename(from, to)),
        remove: fs_remove,
    }
}

/// Two map files that hold their `before_ron`, and the deltas that replace them with their
/// `after_ron`.
fn two_disk_maps(name: &str) -> (PathBuf, Vec<DiskMapRemapDelta>) {
    let dir = regia_test_utils::unique_temp_dir(name);
    let mut deltas = Vec::new();
    for file in ["a.tilemap.ron", "b.tilemap.ron"] {
        let path = dir.join(file);
        std::fs::write(&path, format!("before {file}")).expect("seed the map");
        deltas.push(DiskMapRemapDelta {
            path: path.clone(),
            before_ron: format!("before {file}"),
            after_ron: format!("after {file}"),
        });
    }
    (dir, deltas)
}

/// The files of `dir` with their contents, temporary files named separately.
fn directory_state(dir: &Path) -> (Vec<(String, String)>, Vec<String>) {
    let mut files = Vec::new();
    let mut temporaries = Vec::new();
    for entry in std::fs::read_dir(dir).expect("list the directory").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(".tmp-") {
            temporaries.push(name);
        } else {
            files.push((name, std::fs::read_to_string(entry.path()).expect("read")));
        }
    }
    files.sort();
    (files, temporaries)
}

#[test]
fn a_read_that_fails_replaces_nothing_and_stages_nothing() {
    let (dir, deltas) = two_disk_maps("mode2d-maint-disk-read-failure");
    reset_faults();
    fail_calls(Op::Read, 2, 2);

    let err = run_disk_transaction(&deltas, false, ChangedFile::Refuse, None, &fault_ops())
        .expect_err("the second file cannot be read");
    assert!(matches!(err, Mode2dError::Load(_)), "{err}");
    assert!(err.to_string().contains("b.tilemap.ron"), "{err}");
    // Every file is read before any is staged: nothing was written and nothing replaced.
    assert_eq!((calls(Op::Write), calls(Op::Rename)), (0, 0));
    let (files, temporaries) = directory_state(&dir);
    assert_eq!(
        files,
        vec![
            ("a.tilemap.ron".to_string(), "before a.tilemap.ron".to_string()),
            ("b.tilemap.ron".to_string(), "before b.tilemap.ron".to_string())
        ]
    );
    assert!(temporaries.is_empty(), "{temporaries:?}");
}

#[test]
fn a_file_changed_after_its_read_is_refused_with_nothing_replaced_and_nothing_left() {
    let (dir, deltas) = two_disk_maps("mode2d-maint-disk-changed-after-read");
    reset_faults();
    // Reads are counted over both files: the third read is A's second one, the check right
    // before the renames, and it sees another process's save.
    change_at_read(&deltas[0].path, 3);

    let err = run_disk_transaction(&deltas, false, ChangedFile::Refuse, None, &fault_ops())
        .expect_err("a file that changed since its read is refused");
    assert!(matches!(err, Mode2dError::Load(_)), "{err}");
    assert!(err.to_string().contains("changed on disk"), "{err}");
    // Both files were staged (a replacement and a copy of the previous bytes each); the guard
    // removed them.
    assert_eq!((calls(Op::Write), calls(Op::Rename)), (4, 0));
    let (files, temporaries) = directory_state(&dir);
    assert_eq!(files.len(), 2);
    assert!(
        files.iter().all(|(_, text)| text.starts_with("before ")),
        "{files:?}"
    );
    assert!(temporaries.is_empty(), "{temporaries:?}");
}

#[test]
fn a_failed_backup_write_replaces_nothing_and_leaves_nothing_staged() {
    let (dir, deltas) = two_disk_maps("mode2d-maint-disk-backup-write-failure");
    reset_faults();
    // The fourth write is the copy of B's previous bytes; A's two files and B's replacement are
    // staged by then.
    fail_calls(Op::Write, 4, 4);

    let err = run_disk_transaction(&deltas, false, ChangedFile::Refuse, None, &fault_ops())
        .expect_err("a copy of the previous bytes that cannot be written fails the replace");
    assert!(matches!(err, Mode2dError::Save(_)), "{err}");
    assert_eq!(calls(Op::Rename), 0);
    let (files, temporaries) = directory_state(&dir);
    assert_eq!(files.len(), 2);
    assert!(
        files.iter().all(|(_, text)| text.starts_with("before ")),
        "{files:?}"
    );
    assert!(temporaries.is_empty(), "{temporaries:?}");
}

#[test]
fn a_failed_second_rename_puts_the_first_file_back() {
    let (dir, deltas) = two_disk_maps("mode2d-maint-disk-second-rename-failure");
    reset_faults();
    fail_calls(Op::Rename, 2, 2);

    let err = run_disk_transaction(&deltas, false, ChangedFile::Refuse, None, &fault_ops())
        .expect_err("the second rename fails");
    assert!(matches!(err, Mode2dError::Save(_)), "{err}");
    assert!(err.to_string().contains("b.tilemap.ron"), "{err}");
    assert!(err.to_string().contains("put back"), "{err}");
    // The third rename is the rollback: A's staged previous bytes go back onto A.
    assert_eq!(calls(Op::Rename), 3);
    let (files, temporaries) = directory_state(&dir);
    assert_eq!(
        files,
        vec![
            ("a.tilemap.ron".to_string(), "before a.tilemap.ron".to_string()),
            ("b.tilemap.ron".to_string(), "before b.tilemap.ron".to_string())
        ]
    );
    assert!(temporaries.is_empty(), "{temporaries:?}");
}

#[test]
fn a_rollback_that_fails_names_the_file_and_keeps_its_previous_bytes() {
    let (dir, deltas) = two_disk_maps("mode2d-maint-disk-rollback-failure");
    reset_faults();
    // The second rename fails, and so does the rollback that follows it.
    fail_calls(Op::Rename, 2, 3);

    let err = run_disk_transaction(&deltas, false, ChangedFile::Refuse, None, &fault_ops())
        .expect_err("the second rename fails");
    let message = err.to_string();
    assert!(message.contains("b.tilemap.ron"), "{message}");
    let put_back = format!("could not put back {}", dir.join("a.tilemap.ron").display());
    assert!(message.contains(&put_back), "{message}");
    assert!(message.contains("its previous bytes are in"), "{message}");
    let (files, temporaries) = directory_state(&dir);
    // A keeps the replacement (it could not be put back), B was never replaced, and exactly one
    // temporary file survives: the copy of A's previous bytes, which the error names.
    assert_eq!(
        files,
        vec![
            ("a.tilemap.ron".to_string(), "after a.tilemap.ron".to_string()),
            ("b.tilemap.ron".to_string(), "before b.tilemap.ron".to_string())
        ]
    );
    assert_eq!(temporaries.len(), 1, "{temporaries:?}");
    let kept = dir.join(&temporaries[0]);
    assert_eq!(
        std::fs::read_to_string(&kept).expect("read the kept copy"),
        "before a.tilemap.ron"
    );
    assert!(message.contains(&kept.display().to_string()), "{message}");
}

#[test]
fn a_prepared_replace_rolls_back_by_rename_until_it_commits() {
    let (dir, deltas) = two_disk_maps("mode2d-maint-disk-prepared");
    reset_faults();
    let (report, mut staged) = run_disk_transaction(&deltas, false, ChangedFile::Skip, None, &fault_ops())
        .expect("the replace runs");
    assert!(report.skipped.is_empty());
    assert_eq!(
        calls(Op::Write),
        4,
        "each file has a replacement and a copy of its previous bytes"
    );
    let (files, temporaries) = directory_state(&dir);
    assert_eq!(
        files,
        vec![
            ("a.tilemap.ron".to_string(), "after a.tilemap.ron".to_string()),
            ("b.tilemap.ron".to_string(), "after b.tilemap.ron".to_string())
        ]
    );
    assert_eq!(
        temporaries.len(),
        2,
        "the copies of the previous bytes stay staged: {temporaries:?}"
    );

    // Cancelling the prepared replace puts both files back without a single write.
    let writes_before = calls(Op::Write);
    assert!(staged.rollback().is_empty());
    assert_eq!(calls(Op::Write), writes_before);
    let (files, temporaries) = directory_state(&dir);
    assert_eq!(
        files,
        vec![
            ("a.tilemap.ron".to_string(), "before a.tilemap.ron".to_string()),
            ("b.tilemap.ron".to_string(), "before b.tilemap.ron".to_string())
        ]
    );
    assert!(temporaries.is_empty(), "{temporaries:?}");
    drop(staged);
}

#[test]
fn a_file_left_aside_at_the_read_does_not_shift_the_check_of_the_files_after_it() {
    let (dir, deltas) = two_disk_maps("mode2d-maint-disk-skip-first");
    // Another process saved A after the remap: A is left aside at the read, B is the only staged
    // file and must still be checked against, and replaced with, its own bytes.
    std::fs::write(&deltas[0].path, "saved a").expect("save A");
    reset_faults();

    let (report, staged) = run_disk_transaction(&deltas, false, ChangedFile::Skip, None, &fault_ops())
        .expect("the replace runs");
    let skipped: Vec<_> = report
        .skipped
        .iter()
        .map(|s| (s.path.clone(), s.reason))
        .collect();
    assert_eq!(skipped, vec![(deltas[0].path.clone(), SkipReason::ChangedOnDisk)]);
    drop(staged);
    let (files, temporaries) = directory_state(&dir);
    assert_eq!(
        files,
        vec![
            ("a.tilemap.ron".to_string(), "saved a".to_string()),
            ("b.tilemap.ron".to_string(), "after b.tilemap.ron".to_string())
        ]
    );
    assert!(temporaries.is_empty(), "{temporaries:?}");

    // The same layout under `Refuse` is refused at A's read, before anything is staged.
    reset_faults();
    let err = run_disk_transaction(&deltas, false, ChangedFile::Refuse, None, &fault_ops())
        .expect_err("a changed file is refused");
    assert!(err.to_string().contains("a.tilemap.ron"), "{err}");
    assert_eq!(calls(Op::Write), 0);
}

// ---- Numeric rules loaded from a merge --------------------------------------------------------

/// A map file with the given tileset images (by file name under `assets/tiles`, named like the
/// file stem) in that order and the given cells in its first layer.
fn map_file(dir: &Path, rel: &str, images: &[&str], cells: &[u32]) -> PathBuf {
    let path = dir.join(rel);
    let tilesets = images
        .iter()
        .map(|image| {
            let file = format!("assets/tiles/{image}.png");
            super::super::tilemap_new::resolve_source(
                &path,
                &super::super::tilemap_new::TilesetSource::Image {
                    path: dir.join(&file),
                    tile_size: [8, 8],
                    name: Some((*image).to_string()),
                },
            )
            .expect("tileset")
        })
        .collect();
    let mut map = super::super::tilemap_new::new_tilemap(&super::super::tilemap_new::NewTilemap {
        size: [cells.len() as u32, 1],
        tile_size: [8, 8],
        layer: "ground".into(),
        tilesets,
    })
    .expect("map");
    if let MapLayer::Tiles(layer) = &mut map.layers[0] {
        layer.data = cells.to_vec();
    }
    std::fs::write(&path, map.to_ron().expect("ron")).expect("write map");
    path
}

/// A project with the three 2-tile atlases `a` (red, transparent), `b` (blue, yellow) and
/// `c` (green, white), and the map `[a, b, c]` (3x1, one painted `a[0]`) open.
fn three_atlas_project(name: &str) -> (PathBuf, World) {
    let dir = regia_test_utils::unique_temp_dir(name);
    write_tiled_png(
        &dir.join("assets/tiles/a.png"),
        2,
        1,
        8,
        &[[255, 0, 0, 255], [0, 0, 0, 0]],
    );
    write_tiled_png(
        &dir.join("assets/tiles/b.png"),
        2,
        1,
        8,
        &[[0, 0, 255, 255], [255, 255, 0, 255]],
    );
    write_tiled_png(
        &dir.join("assets/tiles/c.png"),
        2,
        1,
        8,
        &[[0, 255, 0, 255], [255, 255, 255, 255]],
    );
    let mut world = agent_world(&dir);
    new_map_with(&mut world, "assets/maps/merged.tilemap.ron", &["a", "b", "c"]);
    paint(&mut world, 0, 1);
    (dir, world)
}

/// Opens a new 3x1 map bound to the named atlases of the project, like `editor.tilemap_new`.
fn new_map_with(world: &mut World, path: &str, names: &[&str]) {
    let images: Vec<Value> = names
        .iter()
        .map(|name| json!({ "image": format!("assets/tiles/{name}.png") }))
        .collect();
    call(
        world,
        "editor.tilemap_new",
        json!({ "path": path, "size": [3, 1], "tile_size": [8, 8], "tilesets": images, "discard": true }),
    )
    .expect("new map");
}

/// A map whose tilesets cover the source GIDs but not a target GID is refused; nothing changes.
#[test]
fn a_loaded_rule_whose_target_gid_is_missing_from_a_map_is_refused() {
    let (dir, mut world) = three_atlas_project("mode2d-maint-loaded-missing-target");
    // The atlas is appended (the source tilesets stay), so the merged tiles get GIDs 7 and up.
    // `a[1]` is transparent and unused: skipped, so `a[0]` becomes GID 7.
    let sibling = map_file(&dir, "assets/maps/sibling.tilemap.ron", &["a", "b"], &[1, 3, 0]);
    let sibling_before = std::fs::read(&sibling).expect("read sibling");
    let depth_before = depth(&world);
    let mut state = MaintenanceState {
        selected_sets: BTreeSet::from([0, 1, 2]),
        remove_sources: false,
        skip_empty: true,
        include_open_map: false,
        ..MaintenanceState::default()
    };
    apply_action(&mut world, &mut state, MaintAction::ApplyMerge);
    assert_eq!(state.error, None, "{:?}", state.error);
    apply_action(&mut world, &mut state, MaintAction::LoadMergeIntoRemap);
    let rules: Vec<String> = state
        .remap_rows
        .iter()
        .map(|row| format!("{}->{}", row.from_gid, row.to_gid))
        .collect();
    assert_eq!(
        rules,
        vec!["1->7", "3->8", "4->9", "5->10", "6->11"],
        "the loaded rules are numeric GIDs"
    );
    state
        .selected_maps
        .insert("assets/maps/sibling.tilemap.ron".into());

    apply_action(&mut world, &mut state, MaintAction::ApplyRemap);
    let error = state.error.as_deref().expect("the sibling is refused");
    assert!(
        error.contains("target GID 7 does not exist in the map"),
        "{error}"
    );
    assert_eq!(std::fs::read(&sibling).expect("read sibling"), sibling_before);
    assert_eq!(
        depth(&world),
        depth_before + 1,
        "only the merge reached the stack"
    );

    // The agent method answers with the same refusal and the documented code.
    let err = call(
        &mut world,
        "editor.tileset_remap",
        json!({
            "entries": [{ "from_gid": 1, "to_gid": 7 }],
            "maps": ["assets/maps/sibling.tilemap.ron"]
        }),
    )
    .expect_err("refused");
    assert_eq!(error_code(&err), "mode2d_bad_params");
    assert_eq!(std::fs::read(&sibling).expect("read sibling"), sibling_before);
}

/// The check is on GID numbers only: a map that covers the target numbers with another tileset
/// layout accepts the loaded rules, and the GIDs name other tiles there.
#[test]
fn a_loaded_rule_set_can_select_other_tiles_in_a_map_with_another_layout() {
    let (dir, mut world) = three_atlas_project("mode2d-maint-loaded-overlapping-target");
    // The sibling keeps the source tilesets in another order: there GID 1 is `c[0]`, 3 is `b[0]`
    // and 5 is `a[0]`.
    let sibling = map_file(
        &dir,
        "assets/maps/sibling.tilemap.ron",
        &["c", "b", "a"],
        &[5, 3, 1],
    );
    let mut state = MaintenanceState {
        selected_sets: BTreeSet::from([0, 1, 2]),
        skip_empty: true,
        include_open_map: false,
        ..MaintenanceState::default()
    };
    apply_action(&mut world, &mut state, MaintAction::ApplyMerge);
    assert_eq!(state.error, None, "{:?}", state.error);
    apply_action(&mut world, &mut state, MaintAction::LoadMergeIntoRemap);
    let rules: Vec<String> = state
        .remap_rows
        .iter()
        .map(|row| format!("{}->{}", row.from_gid, row.to_gid))
        .collect();
    assert_eq!(rules, vec!["1->1", "3->2", "4->3", "5->4", "6->5"]);
    state
        .selected_maps
        .insert("assets/maps/sibling.tilemap.ron".into());

    // In the merged map GID 4 is `c[0]` and GID 2 is `b[0]`; in the sibling they are `b[1]`
    // and `c[1]`. The numbers fit, so the remap runs.
    apply_action(&mut world, &mut state, MaintAction::ApplyRemap);
    assert_eq!(state.error, None, "{:?}", state.error);
    assert_eq!(file_cells(&sibling), vec![4, 2, 1]);
    let sibling_map =
        TileMapAsset::from_ron(&std::fs::read_to_string(&sibling).expect("read")).expect("parse");
    let tileset_of = |gid: u32| {
        sibling_map.tileset_for(gid).map_or_else(
            || "none".to_string(),
            |(index, _)| sibling_map.tilesets[index].name.clone(),
        )
    };
    assert_eq!(
        (tileset_of(4), tileset_of(2)),
        ("b".to_string(), "c".to_string()),
        "the targets name other tiles than in the merged map"
    );
}
