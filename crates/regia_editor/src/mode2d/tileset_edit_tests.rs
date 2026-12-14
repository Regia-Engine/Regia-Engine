// SPDX-License-Identifier: MPL-2.0
use std::path::Path;

use regia_2d::tilemap::{FLIP_X_BIT, FLIP_Y_BIT};

use super::super::tileset_image::tests::sheet;
use super::*;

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

fn code(error: &RpcError) -> String {
    error
        .data
        .as_ref()
        .and_then(|d| d["mode2d_error"].as_str())
        .unwrap_or_default()
        .to_string()
}

fn save_png(path: &Path, image: &RgbaImage) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    image::RgbaImage::from_raw(image.width, image.height, image.rgba8.clone())
        .expect("buffer")
        .save(path)
        .expect("png");
}

/// A project with an 8x4 sheet of 16-pixel tiles and a new 4x4 map bound to it, open in the 2D
/// mode.
fn opened() -> (std::path::PathBuf, World) {
    let dir = regia_test_utils::unique_temp_dir("mode2d-tileset-edit");
    let plain = SliceGrid {
        tile_width: 16,
        tile_height: 16,
        margin: 0,
        spacing: 0,
    };
    save_png(
        &dir.join("assets/tiles/sheet.png"),
        &sheet(plain, 8, 4, &[], false),
    );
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
    .expect("creates the map");
    (dir, world)
}

fn doc_map(world: &World) -> TileMapAsset {
    world
        .resource::<Mode2d>()
        .doc
        .as_ref()
        .map(|d| d.map.clone())
        .expect("a map is open")
}

fn edit(world: &mut World, params: Value) -> Value {
    call(world, "editor.tileset_tile_edit", params).expect("edits")
}

#[test]
fn every_tile_field_round_trips_through_the_tilemap_file_with_undo() {
    let (dir, mut world) = opened();
    let loaded = doc_map(&world);
    let t = |op: &str| json!({ "tileset": "sheet", "tile": 9, "op": op });
    let with = |mut base: Value, extra: Value| {
        for (k, v) in extra.as_object().expect("object") {
            base[k] = v.clone();
        }
        base
    };
    edit(&mut world, with(t("class"), json!({ "value": "wall" })));
    edit(&mut world, with(t("collision"), json!({ "value": "one_way" })));
    let square = json!([[[0, 0], [16, 0], [16, 16], [0, 16]]]);
    edit(
        &mut world,
        with(t("shape"), json!({ "kind": "collision", "value": square })),
    );
    edit(
        &mut world,
        with(
            t("shape"),
            json!({ "kind": "navigation", "value": [[[0, 0], [8, 0], [8, 8]], [[8, 8], [16, 8], [16, 16]]] }),
        ),
    );
    edit(
        &mut world,
        with(
            t("shape"),
            json!({ "kind": "occlusion", "value": [[[0.5, 0.25], [15.5, 0.25], [8, 12.75]]] }),
        ),
    );
    edit(
        &mut world,
        with(t("property"), json!({ "key": "hp", "value": 5 })),
    );
    edit(
        &mut world,
        with(t("property"), json!({ "key": "speed", "value": 1.5 })),
    );
    edit(
        &mut world,
        with(
            t("property"),
            json!({ "key": "tint", "value": { "color": "#ff102030" } }),
        ),
    );
    edit(
        &mut world,
        with(
            t("property"),
            json!({ "key": "sound", "value": { "file": "step.ogg" } }),
        ),
    );
    edit(
        &mut world,
        with(t("property"), json!({ "key": "door", "value": { "object": 7 } })),
    );
    edit(
        &mut world,
        with(t("property"), json!({ "key": "lit", "value": true })),
    );
    edit(
        &mut world,
        with(t("property"), json!({ "key": "tag", "value": "stone" })),
    );
    edit(
        &mut world,
        with(
            t("animation_grid"),
            json!({ "count": 4, "duration_ms": 120, "columns": 2 }),
        ),
    );
    let out = edit(
        &mut world,
        with(t("alternatives"), json!({ "value": ["x", "xy"] })),
    );
    assert_eq!(out["undo_depth"], 14, "every edit is one undo entry");
    let tile = &out["tile"];
    assert_eq!(tile["class"], "wall");
    assert_eq!(tile["collision"], "one_way");
    assert_eq!(
        tile["shapes"]["collision"],
        json!([[[0.0, 0.0], [16.0, 0.0], [16.0, 16.0], [0.0, 16.0]]])
    );
    assert_eq!(tile["shapes"]["navigation"].as_array().map(Vec::len), Some(2));
    assert_eq!(tile["properties"]["tint"], json!({ "color": "#ff102030" }));
    assert!(
        tile["properties"].get("regia.collision_polygons").is_none(),
        "reserved keys stay hidden"
    );
    assert_eq!(
        tile["animation"],
        json!([
            { "tile": 9, "duration_ms": 120 },
            { "tile": 10, "duration_ms": 120 },
            { "tile": 17, "duration_ms": 120 },
            { "tile": 18, "duration_ms": 120 },
        ])
    );
    assert_eq!(
        tile["alternatives"][1]["gid"],
        json!(10 | FLIP_X_BIT | FLIP_Y_BIT)
    );
    let edited = doc_map(&world);
    let edited_tile = edited.tilesets[0].tile(9).expect("tile 9 has data").clone();

    call(&mut world, "editor.tilemap_save", json!({})).expect("saves");
    let file = dir.join("assets/maps/level.tilemap.ron");
    let text = std::fs::read_to_string(&file).expect("read");
    assert_eq!(
        text,
        edited.to_ron().expect("ron"),
        "the canonical writer's bytes"
    );
    let reread = TileMapAsset::from_ron(&text).expect("the saved map loads");
    let def = reread.tilesets[0].tile(9).expect("tile 9 is saved");
    assert_eq!(def, &edited_tile, "every field round-trips");
    assert_eq!(def.collision, TileCollision::OneWay);
    assert_eq!(
        tile_polygons(def, TileShapeKind::Occlusion).expect("decodes"),
        vec![vec![[0.5, 0.25], [15.5, 0.25], [8.0, 12.75]]]
    );
    assert_eq!(def.properties.get("door"), Some(&PropertyValue::Object(7)));
    assert_eq!(
        def.properties.get("sound"),
        Some(&PropertyValue::File("step.ogg".into()))
    );
    assert_eq!(tile_alternatives(def).expect("decodes").len(), 2);

    // Undo every edit: the tileset is the loaded one bit for bit; redo brings the last one back.
    for _ in 0..14 {
        assert!(crate::command::undo_world(&mut world));
    }
    assert_eq!(doc_map(&world), loaded);
    for _ in 0..14 {
        assert!(crate::command::redo_world(&mut world));
    }
    assert_eq!(doc_map(&world), edited);

    // Clearing removes the tile's entry; removing a shape and a property removes their keys.
    edit(
        &mut world,
        with(t("shape"), json!({ "kind": "collision", "value": [] })),
    );
    edit(&mut world, with(t("property_remove"), json!({ "key": "hp" })));
    let def = doc_map(&world).tilesets[0]
        .tile(9)
        .cloned()
        .expect("still has data");
    assert!(!def.properties.contains_key(tile_data::COLLISION_POLYGONS_KEY));
    assert!(!def.properties.contains_key("hp"));
    edit(&mut world, t("clear"));
    assert!(doc_map(&world).tilesets[0].tiles.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_tile_get_route_lists_tiles_with_data() {
    let (dir, mut world) = opened();
    edit(
        &mut world,
        json!({ "tileset": 0, "tile": 3, "op": "collision", "value": "solid" }),
    );
    edit(
        &mut world,
        json!({ "tileset": "sheet", "tile": 1, "op": "class", "value": "grass" }),
    );
    let all = call(
        &mut world,
        "editor.tileset_tile_get",
        json!({ "tileset": "sheet" }),
    )
    .expect("lists");
    let ids: Vec<u64> = all["tiles"]
        .as_array()
        .expect("list")
        .iter()
        .filter_map(|t| t["tile"].as_u64())
        .collect();
    assert_eq!(ids, vec![1, 3]);
    assert_eq!(all["tile_count"], 32);
    let one = call(
        &mut world,
        "editor.tileset_tile_get",
        json!({ "tileset": "sheet", "tile": 30 }),
    )
    .expect("a tile without data reads as blank");
    assert_eq!(one["tiles"][0]["collision"], "empty");
    assert_eq!(one["tiles"][0]["gid"], 31);
    assert_eq!(one["tiles"][0]["rect"], json!([96, 48, 16, 16]));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn tile_edits_refuse_bad_input_without_an_undo_entry() {
    let (dir, mut world) = opened();
    let bad_requests = [
        json!({ "tileset": "nope", "tile": 0, "op": "class", "value": "x" }),
        json!({ "tileset": 5, "tile": 0, "op": "class", "value": "x" }),
        json!({ "tileset": "sheet", "tile": 32, "op": "class", "value": "x" }),
        json!({ "tileset": "sheet", "tile": 0, "op": "spin" }),
        json!({ "tileset": "sheet", "tile": 0, "op": "collision", "value": "lava" }),
        json!({ "tileset": "sheet", "tile": 0, "op": "shape", "kind": "light", "value": [] }),
        json!({ "tileset": "sheet", "tile": 0, "op": "shape", "kind": "collision", "value": [[[0, 0], [1, 1]]] }),
        json!({ "tileset": "sheet", "tile": 0, "op": "property", "key": "regia.collision_polygons", "value": "0,0" }),
        json!({ "tileset": "sheet", "tile": 0, "op": "property", "key": "", "value": 1 }),
        json!({ "tileset": "sheet", "tile": 0, "op": "property", "key": "k", "value": [1] }),
        json!({ "tileset": "sheet", "tile": 0, "op": "animation", "value": [{ "tile": 40, "duration_ms": 10 }] }),
        json!({ "tileset": "sheet", "tile": 0, "op": "animation", "value": [{ "tile": 1, "duration_ms": 0 }] }),
        json!({ "tileset": "sheet", "tile": 7, "op": "animation_grid", "count": 2, "duration_ms": 10, "columns": 2 }),
        json!({ "tileset": "sheet", "tile": 0, "op": "alternatives", "value": ["x", "x"] }),
        json!({ "tileset": "sheet", "tile": 0, "op": "alternatives", "value": ["q"] }),
    ];
    for request in bad_requests {
        let err = call(&mut world, "editor.tileset_tile_edit", request.clone()).expect_err("refused");
        assert_eq!(code(&err), "mode2d_bad_params", "{request}: {err:?}");
    }
    assert_eq!(
        world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth),
        0
    );
    assert!(doc_map(&world).tilesets[0].tiles.is_empty());
    let mut empty = World::new();
    empty.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    crate::agent_ext::install(&mut empty);
    let err = call(
        &mut empty,
        "editor.tileset_tile_edit",
        json!({ "tileset": 0, "tile": 0, "op": "clear" }),
    )
    .expect_err("no map");
    assert_eq!(code(&err), "mode2d_no_map");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn animation_grid_reads_frames_across_then_down_the_atlas() {
    let (dir, world) = opened();
    let set = doc_map(&world).tilesets[0].clone();
    let tiles = |base, count, columns| {
        animation_grid(&set, base, count, 50, columns).map(|f| f.iter().map(|f| f.tile).collect::<Vec<_>>())
    };
    assert_eq!(tiles(2, 6, 3).expect("grid"), vec![2, 3, 4, 10, 11, 12]);
    assert_eq!(tiles(5, 3, 1).expect("column"), vec![5, 13, 21]);
    assert_eq!(tiles(0, 0, 1).expect("cleared"), Vec::<u32>::new());
    assert!(tiles(6, 2, 3).is_err(), "runs past the atlas row");
    assert!(tiles(26, 6, 3).is_err(), "runs past the last tile");
    assert!(tiles(0, 2, 0).is_err());
    assert!(animation_grid(&set, 0, 2, 0, 1).is_err());
    assert!(tiles(0, MAX_TILE_ANIMATION_FRAMES + 1, 1).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn coalescing_tile_edits_merge_until_the_stack_is_sealed() {
    let (dir, mut world) = opened();
    let shape = |size: f32| {
        TileOp::Shapes(
            TileShapeKind::Collision,
            vec![vec![[0.0, 0.0], [size, 0.0], [size, size]]],
        )
    };
    for size in [4.0, 8.0, 12.0] {
        edit_tile(&mut world, 0, 2, &shape(size), true).expect("drag step");
    }
    let depth = |world: &World| world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
    assert_eq!(depth(&world), 1, "a drag is one entry");
    world.resource_mut::<UndoStack>().seal();
    edit_tile(&mut world, 0, 2, &shape(16.0), true).expect("next drag");
    assert_eq!(depth(&world), 2);
    // Another tile does not merge into an open entry.
    edit_tile(&mut world, 0, 3, &shape(16.0), true).expect("other tile");
    assert_eq!(depth(&world), 3);
    assert!(crate::command::undo_world(&mut world));
    assert!(crate::command::undo_world(&mut world));
    let def = doc_map(&world).tilesets[0]
        .tile(2)
        .cloned()
        .expect("first drag kept");
    assert_eq!(
        tile_polygons(&def, TileShapeKind::Collision).expect("decodes")[0][1],
        [12.0, 0.0]
    );
    assert!(crate::command::undo_world(&mut world));
    assert!(doc_map(&world).tilesets[0].tiles.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_dropped_image_becomes_a_tileset_with_its_grid_and_empty_cells() {
    let (dir, mut world) = opened();
    let spaced = SliceGrid {
        tile_width: 16,
        tile_height: 16,
        margin: 1,
        spacing: 2,
    };
    save_png(
        &dir.join("assets/tiles/props.png"),
        &sheet(spaced, 4, 3, &[2, 10, 11], true),
    );
    let preview = call(
        &mut world,
        "editor.tileset_from_image",
        json!({ "image": "assets/tiles/props.png", "preview": true }),
    )
    .expect("previews");
    assert_eq!(preview["done"], Value::Null);
    assert_eq!(preview["margin"], 1);
    assert_eq!(preview["spacing"], 2);
    assert_eq!(preview["cells"], json!([4, 3]));
    assert_eq!(preview["empty"], json!([2, 10, 11]));
    assert_eq!(doc_map(&world).tilesets.len(), 1, "a preview edits nothing");

    let out = call(
        &mut world,
        "editor.tileset_from_image",
        json!({ "image": "assets/tiles/props.png", "trim": true }),
    )
    .expect("adds");
    assert_eq!(
        out["tileset"]["tile_count"], 10,
        "trailing empty cells are trimmed"
    );
    assert_eq!(out["empty"], json!([2]));
    assert_eq!(out["undo_depth"], 1);
    let map = doc_map(&world);
    let set = &map.tilesets[1];
    assert_eq!(
        (set.name.as_str(), set.image.as_str()),
        ("props", "../tiles/props.png")
    );
    assert_eq!(
        (set.margin, set.spacing, set.columns, set.first_gid),
        (1, 2, 4, 33)
    );
    assert_eq!(set.tile_rect(5), Some([19, 19, 16, 16]));

    // Given margin and spacing override the guess; the new tileset takes per-tile data.
    let out = call(
        &mut world,
        "editor.tileset_from_image",
        json!({ "image": "assets/tiles/props.png", "margin": 0, "spacing": 0, "replace": "props", "name": "flat" }),
    )
    .expect("replaces");
    assert_eq!(out["cells"], json!([4, 3]));
    assert_eq!(doc_map(&world).tilesets[1].name, "flat");
    edit(
        &mut world,
        json!({ "tileset": "flat", "tile": 4, "op": "collision", "value": "solid" }),
    );
    call(&mut world, "editor.tilemap_save", json!({})).expect("saves");
    let text = std::fs::read_to_string(dir.join("assets/maps/level.tilemap.ron")).expect("read");
    let reread = TileMapAsset::from_ron(&text).expect("loads");
    assert_eq!(
        reread.tilesets[1].tile(4).map(|t| t.collision),
        Some(TileCollision::Solid)
    );
    for _ in 0..3 {
        assert!(crate::command::undo_world(&mut world));
    }
    assert_eq!(
        doc_map(&world).tilesets.len(),
        1,
        "undo removes the image's tileset"
    );

    let err = call(
        &mut world,
        "editor.tileset_from_image",
        json!({ "image": "assets/tiles/missing.png" }),
    )
    .expect_err("missing");
    assert_eq!(code(&err), "mode2d_load_failed");
    let err = call(
        &mut world,
        "editor.tileset_from_image",
        json!({ "image": "assets/tiles/props.png", "tile_size": [80, 80] }),
    )
    .expect_err("no whole cell");
    assert_eq!(code(&err), "mode2d_bad_params");
    let _ = std::fs::remove_dir_all(dir);
}
