// SPDX-License-Identifier: MPL-2.0
//! Sprite sheet cutting: grid and island cuts, the frame strip, the atlas, the single undo entry,
//! the pixel-art preset and the refusals.

use std::path::{Path, PathBuf};

use regia_2d::atlas::AtlasSource;
use serde_json::json;

use super::*;
use crate::agent_ext::EditorProject;

/// Color of the cell at column `c`, row `r` of the 4×4 test sheet: every cell differs.
fn cell_color(c: u32, r: u32) -> [u8; 4] {
    [(c * 60) as u8, (r * 60) as u8, 200, 255]
}

/// A 64×64 sheet of 4×4 cells of 16×16. Each cell is a 12×14 opaque block of its own color with
/// a transparent border (2 px left and right, 1 px top, 1 px bottom), so islands cut it too.
fn sheet_4x4() -> Sheet {
    let mut rgba = vec![0u8; 64 * 64 * 4];
    for y in 0..64u32 {
        for x in 0..64u32 {
            let (lx, ly) = (x % 16, y % 16);
            if (2..14).contains(&lx) && (1..15).contains(&ly) {
                let i = ((y * 64 + x) * 4) as usize;
                rgba[i..i + 4].copy_from_slice(&cell_color(x / 16, y / 16));
            }
        }
    }
    Sheet {
        width: 64,
        height: 64,
        rgba,
    }
}

fn png_of(sheet: &Sheet) -> Vec<u8> {
    png_bytes(sheet.width, sheet.height, &sheet.rgba).expect("encode")
}

/// A scratch project holding `assets/hero.png` (the 4×4 sheet).
fn project(label: &str) -> (World, PathBuf) {
    let root = regia_test_utils::unique_temp_dir(label);
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    std::fs::write(root.join("assets/hero.png"), png_of(&sheet_4x4())).expect("sheet");
    let mut world = World::new();
    world.insert_resource(EditorProject {
        root: Some(root.clone()),
    });
    (world, root)
}

fn decode(path: &Path) -> Sheet {
    Sheet::decode(&std::fs::read(path).expect("read png")).expect("decode png")
}

fn undo_depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
}

#[test]
fn kib_camera_runtime_preview_sprite_clip_stores_fps() {
    let planned = plan(
        &sheet_4x4(),
        "assets/hero.png",
        &CutRequest {
            mode: CutMode::Grid {
                cell: [16, 16],
                padding: [0, 0],
                offset: [0, 0],
            },
            keep_empty: true,
            frames: Some(vec![0, 1, 2]),
            animation: Some("walk".into()),
            fps: 12.0,
        },
    )
    .expect("plan");
    let clip_file = planned
        .files
        .iter()
        .find(|(path, _)| path.ends_with(".spriteclip.data.ron"))
        .expect("the cut writes a sprite clip");
    let text = std::str::from_utf8(&clip_file.1).expect("clip text");
    assert!(
        text.contains("fps"),
        "the cut writes the animation frame rate into a sprite clip; files: {:?}",
        planned
            .files
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>()
    );
    let loaded = crate::sprite_clip_editor::clip_from_ron(text).expect("clip parses");
    assert_eq!(
        loaded.fps, 12.0,
        "the requested rate is stored, not only the rounded duration"
    );
    assert_eq!(loaded.frames.len(), 3);
    let stripped = text
        .lines()
        .filter(|line| !line.trim_start().starts_with("fps:"))
        .collect::<Vec<_>>()
        .join("\n");
    let old =
        crate::sprite_clip_editor::clip_from_ron(&stripped).expect("a clip that omits fps still parses");
    assert_eq!(
        old.fps, 0.0,
        "an omitted rate means playback uses the frame durations"
    );
}

fn reason(e: &RpcError) -> String {
    e.data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn cutting_a_4x4_sheet_makes_16_sprites_and_a_16_frame_animation_as_one_undo_step() {
    let (mut world, root) = project("sprite-cut-4x4");
    let out = sprite_cut(
        &mut world,
        &json!({ "path": "assets/hero.png", "cell": [16, 16] }),
    )
    .expect("cut");

    let sprites = out["sprites"].as_array().expect("sprites");
    assert_eq!(sprites.len(), 16, "one sprite per cell");
    assert_eq!(sprites[0]["name"], "hero_0");
    assert_eq!(
        sprites[5]["rect"],
        json!([16, 16, 16, 16]),
        "row-major: cell 5 is column 1, row 1"
    );
    assert_eq!(out["animation"]["name"], "hero_anim");
    assert_eq!(out["animation"]["frames"], 16, "one 16-frame animation");
    assert_eq!(out["animation"]["frame_size"], json!([16, 16]));
    assert_eq!(out["animation"]["row"], 0);
    assert_eq!(out["atlas"], "assets/hero.sprites.atlas.ron");
    assert_eq!(
        out["written"].as_array().map(Vec::len),
        Some(19),
        "16 sprites, the strip, the atlas, the sprite clip"
    );
    assert_eq!(undo_depth(&world), 1, "the whole cut is one undo entry");

    // Each sprite holds its cell's pixels.
    let five = decode(&root.join("assets/hero_sprites/hero_5.png"));
    assert_eq!((five.width, five.height), (16, 16));
    assert_eq!(
        five.rgba,
        sheet_4x4().crop(Cell {
            x: 16,
            y: 16,
            width: 16,
            height: 16
        })
    );
    // The strip lays the frames out left to right on one row.
    let strip = decode(&root.join("assets/hero_sprites/hero_anim.png"));
    assert_eq!((strip.width, strip.height), (256, 16));
    for frame in 0..16u32 {
        let i = ((8 * 256 + frame * 16 + 8) * 4) as usize;
        assert_eq!(
            &strip.rgba[i..i + 4],
            &cell_color(frame % 4, frame / 4),
            "frame {frame}"
        );
    }
    // The atlas lists every sprite and the strip with paths next to it.
    let text = std::fs::read_to_string(root.join("assets/hero.sprites.atlas.ron")).expect("atlas");
    let atlas = AtlasSource::from_ron(&text).expect("atlas parses");
    atlas.validate().expect("atlas is valid");
    assert_eq!(atlas.sprites.len(), 17);
    assert_eq!(atlas.sprites[3].image, "hero_sprites/hero_3.png");
    assert_eq!(atlas.sprites[16].name, "hero_anim");

    // Undo removes every file and the folder it made; the sheet stays.
    assert!(crate::command::undo_world(&mut world), "undo");
    assert!(
        !root.join("assets/hero_sprites").exists(),
        "the sprite folder is gone"
    );
    assert!(
        !root.join("assets/hero.sprites.atlas.ron").exists(),
        "the atlas is gone"
    );
    assert!(
        !root.join("assets/hero.spriteclip.data.ron").exists(),
        "the sprite clip is gone"
    );
    assert!(root.join("assets/hero.png").exists(), "the sheet stays");
    // Redo writes them back.
    assert!(crate::command::redo_world(&mut world), "redo");
    assert_eq!(decode(&root.join("assets/hero_sprites/hero_5.png")), five);
    assert_eq!(
        std::fs::read_to_string(root.join("assets/hero.sprites.atlas.ron")).expect("atlas"),
        text
    );
}

#[test]
fn undo_restores_a_file_the_cut_replaced() {
    let (mut world, root) = project("sprite-cut-replace");
    std::fs::write(root.join("assets/hero.sprites.atlas.ron"), "old atlas").expect("old");
    std::fs::create_dir_all(root.join("assets/hero_sprites")).expect("dir");
    std::fs::write(root.join("assets/hero_sprites/notes.txt"), "keep").expect("notes");
    sprite_cut(
        &mut world,
        &json!({ "path": "assets/hero.png", "cell": [32, 32], "animation": "" }),
    )
    .expect("cut");
    assert!(root.join("assets/hero_sprites/hero_3.png").exists());
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(
        std::fs::read_to_string(root.join("assets/hero.sprites.atlas.ron")).expect("atlas"),
        "old atlas",
        "the replaced atlas comes back"
    );
    assert!(!root.join("assets/hero_sprites/hero_0.png").exists());
    assert!(
        root.join("assets/hero_sprites/notes.txt").exists(),
        "a folder the cut did not make stays"
    );
}

#[test]
fn grid_cells_honor_padding_offset_and_whole_cells() {
    // 50 px wide, cells of 10 with a 5 px gap from x = 3: cells at 3, 18, 33 (48 would overrun).
    let cells = grid_cells(50, 10, [10, 10], [5, 0], [3, 0]).expect("cells");
    assert_eq!(cells.iter().map(|c| c.x).collect::<Vec<_>>(), [3, 18, 33]);
    assert!(cells.iter().all(|c| (c.y, c.width, c.height) == (0, 10, 10)));
    assert_eq!(
        grid_cells(8, 8, [0, 4], [0, 0], [0, 0]).map_err(|e| e.code),
        Err("sprite_cut_bad_grid")
    );
    assert_eq!(
        grid_cells(8, 8, [16, 16], [0, 0], [0, 0]).map_err(|e| e.code),
        Err("sprite_cut_no_cells")
    );
    assert_eq!(
        grid_cells(8, 8, [4, 4], [0, 0], [u32::MAX, 0]).map_err(|e| e.code),
        Err("sprite_cut_no_cells"),
        "an offset past the edge does not overflow"
    );
    assert_eq!(
        grid_cells(8192, 8192, [1, 1], [0, 0], [0, 0]).map_err(|e| e.code),
        Err("sprite_cut_too_many")
    );

    // Fully transparent grid cells are skipped unless kept.
    let mut sheet = sheet_4x4();
    // The top row of cells: 16 rows of 64 RGBA pixels.
    sheet.rgba[..64 * 16 * 4].fill(0);
    let request = CutRequest {
        mode: CutMode::Grid {
            cell: [16, 16],
            padding: [0, 0],
            offset: [0, 0],
        },
        ..CutRequest::default()
    };
    assert_eq!(
        plan(&sheet, "assets/hero.png", &request)
            .expect("plan")
            .cells
            .len(),
        12,
        "the empty top row is skipped"
    );
    let keep = CutRequest {
        keep_empty: true,
        ..request
    };
    assert_eq!(
        plan(&sheet, "assets/hero.png", &keep).expect("plan").cells.len(),
        16
    );
}

#[test]
fn islands_are_cut_in_reading_order() {
    // Three blobs: two side by side on top (the right one starts a little higher), one below.
    let mut sheet = Sheet {
        width: 20,
        height: 20,
        rgba: vec![0; 20 * 20 * 4],
    };
    let mut fill = |x0: u32, y0: u32, w: u32, h: u32| {
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let i = ((y * 20 + x) * 4) as usize;
                sheet.rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
    };
    fill(1, 3, 4, 4);
    fill(10, 2, 5, 3);
    fill(2, 12, 6, 5);
    // A diagonal neighbor joins the first blob (8-connected).
    let i = ((7 * 20 + 5) * 4) as usize;
    sheet.rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
    // A faint pixel under the threshold is background.
    let i = ((18 * 20 + 18) * 4) as usize;
    sheet.rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 8]);

    let cells = island_cells(&sheet, 8).expect("islands");
    assert_eq!(
        cells,
        [
            Cell {
                x: 1,
                y: 3,
                width: 5,
                height: 5
            },
            Cell {
                x: 10,
                y: 2,
                width: 5,
                height: 3
            },
            Cell {
                x: 2,
                y: 12,
                width: 6,
                height: 5
            },
        ],
        "rows top to bottom, each left to right"
    );
    assert_eq!(
        island_cells(&sheet, 0).expect("islands").len(),
        4,
        "threshold 0 keeps the faint pixel"
    );
    let empty = Sheet {
        width: 4,
        height: 4,
        rgba: vec![0; 64],
    };
    assert_eq!(
        island_cells(&empty, 0).map_err(|e| e.code),
        Err("sprite_cut_no_cells")
    );

    // Islands of different sizes share one frame size, bottom-centered.
    let request = CutRequest {
        mode: CutMode::Islands { alpha_threshold: 8 },
        animation: Some("walk".into()),
        frames: Some(vec![2, 0]),
        ..CutRequest::default()
    };
    let planned = plan(&sheet, "art/blobs.png", &request).expect("plan");
    let animation = planned.animation.expect("animation");
    assert_eq!(animation.frame_size, [6, 5]);
    assert_eq!(animation.frames, [2, 0]);
    assert_eq!(animation.image, "art/blobs_sprites/walk.png");
}

#[test]
fn the_pixel_art_preset_is_saved_and_stays_after_undo() {
    let (mut world, root) = project("sprite-cut-pixel-art");
    let out = sprite_cut(
        &mut world,
        &json!({ "path": "assets/hero.png", "cell": [16, 16], "pixel_art": true }),
    )
    .expect("cut");
    assert_eq!(out["preset"], PIXEL_ART_PRESET);
    let names = crate::import_presets::names(&root, crate::import_settings_panel::ImporterKind::Texture);
    assert!(
        names.iter().any(|n| n == PIXEL_ART_PRESET),
        "preset saved: {names:?}"
    );
    assert!(crate::command::undo_world(&mut world));
    let names = crate::import_presets::names(&root, crate::import_settings_panel::ImporterKind::Texture);
    assert!(
        names.iter().any(|n| n == PIXEL_ART_PRESET),
        "a project setting is not undone"
    );
}

#[test]
fn a_dry_run_writes_nothing() {
    let (mut world, root) = project("sprite-cut-dry");
    let out = sprite_cut(
        &mut world,
        &json!({ "path": "assets/hero.png", "cell": [16, 16], "dry_run": true, "pixel_art": true }),
    )
    .expect("cut");
    assert_eq!(out["sprites"].as_array().map(Vec::len), Some(16));
    assert_eq!(out["written"], json!([]));
    assert_eq!(out["preset"], Value::Null);
    assert!(!root.join("assets/hero_sprites").exists());
    assert_eq!(undo_depth(&world), 0);
}

#[test]
fn bad_requests_are_refused_with_a_reason() {
    let (mut world, root) = project("sprite-cut-refusals");
    let refused = |world: &mut World, params: Value| sprite_cut(world, &params).expect_err("refused");
    for (params, code) in [
        (
            json!({ "path": "../hero.png", "cell": [16, 16] }),
            "sprite_cut_bad_path",
        ),
        (
            json!({ "path": "/etc/hero.png", "cell": [16, 16] }),
            "sprite_cut_bad_path",
        ),
        (json!({ "path": "assets/hero.png" }), "sprite_cut_bad_grid"),
        (
            json!({ "path": "assets/hero.png", "mode": "slices" }),
            "sprite_cut_bad_mode",
        ),
        (
            json!({ "path": "assets/missing.png", "cell": [16, 16] }),
            "sprite_cut_unreadable",
        ),
        (
            json!({ "path": "assets/hero.png", "cell": [16, 16], "select": [16] }),
            "sprite_cut_bad_selection",
        ),
        (
            json!({ "path": "assets/hero.png", "cell": [16, 16], "select": [] }),
            "sprite_cut_bad_selection",
        ),
        (
            json!({ "path": "assets/hero.png", "cell": [16, 16], "fps": 0 }),
            "sprite_cut_bad_animation",
        ),
        (
            json!({ "path": "assets/hero.png", "cell": [16, 16], "animation": "a b" }),
            "sprite_cut_bad_animation",
        ),
        (
            json!({ "path": "assets/hero.png", "cell": [16, 16], "animation": "hero_3" }),
            "sprite_cut_bad_animation",
        ),
    ] {
        let e = refused(&mut world, params.clone());
        assert_eq!(reason(&e), code, "{params}: {}", e.message);
    }
    // Wrong-typed parameters are refused, never defaulted.
    for params in [
        json!({ "path": 3, "cell": [16, 16] }),
        json!({ "path": "assets/hero.png", "cell": [16] }),
        json!({ "path": "assets/hero.png", "cell": [16, -1] }),
        json!({ "path": "assets/hero.png", "cell": [16, 16], "padding": "2" }),
        json!({ "path": "assets/hero.png", "cell": [16, 16], "dry_run": "yes" }),
        json!({ "path": "assets/hero.png", "cell": [16, 16], "select": [1.5] }),
        json!({ "path": "assets/hero.png", "cell": [16, 16], "fps": "12" }),
        json!({ "path": "assets/hero.png", "mode": "islands", "alpha_threshold": 255 }),
    ] {
        let e = refused(&mut world, params.clone());
        assert_eq!(
            e.code,
            regia_agent::protocol::INVALID_PARAMS,
            "{params}: {}",
            e.message
        );
    }
    // A sheet that is not an image.
    std::fs::write(root.join("assets/text.png"), "not a png").expect("write");
    let e = refused(&mut world, json!({ "path": "assets/text.png", "cell": [4, 4] }));
    assert_eq!(reason(&e), "sprite_cut_unreadable");
    assert_eq!(undo_depth(&world), 0, "a refused cut leaves no undo entry");
    assert!(!root.join("assets/hero_sprites").exists());
}

#[test]
fn the_viewer_form_cuts_the_open_sheet() {
    assert_eq!(parse_frames(""), Ok(None));
    assert_eq!(
        parse_frames("0-3, 8, 6-4"),
        Ok(Some(vec![0, 1, 2, 3, 8, 6, 5, 4]))
    );
    assert!(parse_frames("1, x").is_err());
    assert!(parse_frames("0-99999").is_err());

    let (mut world, root) = project("sprite-cut-form");
    let form = SpriteCutForm {
        frames: "0-3".into(),
        ..SpriteCutForm::default()
    };
    let line = run_form(&mut world, "assets/hero.png", &form);
    assert!(line.contains("16") && line.contains("4"), "{line}");
    assert_eq!(
        decode(&root.join("assets/hero_sprites/hero_anim.png")).width,
        64,
        "a 4-frame strip"
    );
    assert_eq!(undo_depth(&world), 1);

    // The form draws in one frame without touching the world.
    let ctx = egui::Context::default();
    let mut form = SpriteCutForm::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| form_ui(ui, &mut form, 64, 64));
    out.textures_delta.clear();
    assert!(!form.requested);
}

#[test]
fn the_method_is_registered_and_answers_through_its_handler() {
    let (_, handler) = crate::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == "editor.sprite_cut")
        .expect("editor.sprite_cut is registered");
    let (mut world, root) = project("sprite-cut-handler");
    let out = handler(
        &mut world,
        &json!({ "path": "assets/hero.png", "cell": [16, 16], "dry_run": true }),
    )
    .expect("dry run");
    assert_eq!(out["sprites"].as_array().map(Vec::len), Some(16));
    assert_eq!(out["dry_run"], json!(true));
    assert!(!root.join("assets/hero_sprites").exists());
    assert_eq!(undo_depth(&world), 0);
}
